//! One pseudo-terminal per pane: child process, terminal emulator, scrollback.
//!
//! Output is read on a background thread into a channel; [`Pane::pump`] drains
//! that channel into the emulator and never blocks. Input goes the other way
//! through a thread and channel of its own, so [`Pane::send`] never does either.

use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use portable_pty::{Child, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtySize};

use crate::config::Config;
use crate::graphics::{self, Image, Piece, Scanner};
use crate::layout::PaneId;

const READ_BUF: usize = 64 * 1024;
/// Most bytes one `pump()` will feed the emulator, so a noisy pane can't
/// starve the UI.
const PUMP_BUDGET: usize = 4 * 1024 * 1024;
/// Once this much input waits for a program that is not reading it, more is
/// dropped, or one that only asks questions would grow the server for ever.
const MAX_UNSENT: usize = 16 * 1024 * 1024;
/// Images kept for the app to collect; past this the oldest is dropped. The
/// app takes them every frame, so this only bounds a pane that draws while
/// nobody is looking.
// ponytail: counted, not sized, so the worst case is this many times
// `graphics::MAX_SEQ`. Bound it by bytes if panes ever hold large images.
const MAX_PENDING_IMAGES: usize = 32;

/// Emulator callbacks: everything vt100 reports outside the screen grid.
#[derive(Default)]
struct Sink {
    title: String,
    bell: bool,
    /// Answers to the child's terminal queries, written back after each pump.
    replies: Vec<u8>,
    /// OSC 52 copies meant for the outer terminal.
    copies: Vec<u8>,
    /// Desktop notifications meant for the outer terminal.
    notices: Vec<u8>,
    /// DECSET 1004: the child wants `CSI I` and `CSI O` on focus changes.
    focus_events: bool,
    /// DECSCUSR shape, 0 being the terminal's default.
    cursor_shape: u16,
    /// DECSET 2026: when the child began a synchronized update.
    synced: Option<Instant>,
    /// The last OSC 52 copy, base64, for a child that asks to paste.
    clipboard: Vec<u8>,
    /// OSC 10 and 11 answers, `rgb:rrrr/gggg/bbbb`, when the outer terminal
    /// told us its colours.
    pub colours: Option<(String, String)>,
    /// Kitty keyboard flag stacks, main screen then alternate, as the spec
    /// keeps one per screen.
    kitty: [Vec<u8>; 2],
    /// xterm modifyOtherKeys level.
    modify_other_keys: u8,
    /// DECSET 2031: the child wants `CSI ? 997 ; n n` when the theme flips.
    theme_reports: bool,
    /// What the child says it is doing, with OSC 7501.
    reports: crate::agent::Reports,
    /// The child's progress bar (OSC 9;4), and when it last said so.
    progress: Option<(Progress, Instant)>,
    /// The prompt the shell last marked, until it runs a command.
    prompt: Option<Prompt>,
    /// The shell marks where a command starts too, so a mark that stands is
    /// one of a prompt that is still up.
    marks_commands: bool,
}

/// The line the cursor is on, counted as `scrolled_off` counts.
fn line_of_cursor(screen: &vt100::Screen) -> isize {
    screen.scrolled_off() as isize + screen.cursor_position().0 as isize
}

/// A shell prompt, as OSC 133 `A` marks it, or from where the shell turned
/// autowrap off to break its lines itself, as elvish does.
#[derive(Debug, Clone, Copy)]
struct Prompt {
    /// Where it starts, counted as `scrolled_off` counts.
    line: isize,
    /// How much of it the shell draws again after a resize.
    redraw: Redraw,
    /// Known from autowrap alone, which any program may turn off.
    unwrapped: bool,
    /// The process group in front when it was drawn, once `pump` has looked.
    owner: Option<Option<libc::pid_t>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Redraw {
    None,
    Last,
    All,
}

/// How long a progress report holds. Ghostty's own limit: a program that died
/// cannot clear its bar, so one that means it says so again.
const PROGRESS_TTL: Duration = Duration::from_secs(15);

/// A program's progress bar: the OSC 9;4 state (1 to 4) and percentage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub state: u8,
    pub percent: Option<u8>,
}

impl Progress {
    /// The sequence that draws it, for the outer terminal.
    pub fn bytes(self) -> Vec<u8> {
        let percent = self.percent.map_or(String::new(), |p| format!(";{p}"));
        format!("\x1b]9;4;{}{percent}\x1b\\", self.state).into_bytes()
    }

    /// The sequence that removes the bar.
    pub const CLEAR: &'static [u8] = b"\x1b]9;4;0\x1b\\";
}

/// The kitty keyboard flags ttmux honours: disambiguate (1) and report all
/// keys as escapes (8). Event types, alternates and text need the outer
/// terminal to report them, and a query answers with what is really on.
// ponytail: add 2, 4 and 16 when something needs key releases.
const KITTY_FLAGS: u8 = 1 | 8;

impl Sink {
    fn kitty_stack(&mut self, screen: &vt100::Screen) -> &mut Vec<u8> {
        &mut self.kitty[usize::from(screen.alternate_screen())]
    }
}

/// `CSI ? 997 ; n n`'s n for a background `rgb:rrrr/gggg/bbbb`: 1 dark, 2 light.
fn theme_of(colours: &Option<(String, String)>) -> Option<u8> {
    let bg = colours.as_ref()?.1.strip_prefix("rgb:")?;
    let mut parts = bg
        .split('/')
        .map(|h| u8::from_str_radix(h.get(..2)?, 16).ok());
    let (r, g, b) = (parts.next()??, parts.next()??, parts.next()??);
    let luma = 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b);
    Some(if luma < 128_000 { 1 } else { 2 })
}

/// The terminfo capabilities XTGETTCAP answers, `""` for a boolean.
fn termcap(name: &str) -> Option<&'static str> {
    Some(match name {
        "TN" => "ttmux",
        "Co" | "colors" => "256",
        "RGB" => "8/8/8",
        "Tc" => "",
        "Smulx" => "\\E[4:%p1%dm",
        "Setulc" => "\\E[58:2::%p1%{65536}%/%d:%p1%{256}%/%{255}%&%d:%p1%{255}%&%d%;m",
        "Ss" => "\\E[%p1%d q",
        "Se" => "\\E[2 q",
        "Ms" => "\\E]52;%p1%s;%p2%s\\007",
        "Sync" => "\\E[?2026%?%p1%{1}%-%tl%eh%;",
        _ => return None,
    })
}

fn unhex(hex: &[u8]) -> Option<String> {
    let bytes = hex
        .chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

fn to_hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02X}")).collect()
}

fn as_str(b: &[u8]) -> &str {
    std::str::from_utf8(b).unwrap_or_default()
}

fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= c.len() {
                ABC[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// Longest a synchronized update may hold the pane's frame, as tmux does,
/// so a child that dies mid-update does not freeze its pane.
const SYNC_TIMEOUT: Duration = Duration::from_secs(1);

/// DECRPM's answer for a DEC private mode: 1 set, 2 reset, 0 unknown.
fn mode_status(sink: &Sink, screen: &vt100::Screen, mode: u16) -> u8 {
    use vt100::{MouseProtocolEncoding as E, MouseProtocolMode as M};
    let on = match mode {
        1 => screen.application_cursor(),
        7 => screen.autowrap(),
        25 => !screen.hide_cursor(),
        47 | 1047 | 1049 => screen.alternate_screen(),
        9 => screen.mouse_protocol_mode() == M::Press,
        1000 => screen.mouse_protocol_mode() == M::PressRelease,
        1002 => screen.mouse_protocol_mode() == M::ButtonMotion,
        1003 => screen.mouse_protocol_mode() == M::AnyMotion,
        1005 => screen.mouse_protocol_encoding() == E::Utf8,
        1006 => screen.mouse_protocol_encoding() == E::Sgr,
        1004 => sink.focus_events,
        2004 => screen.bracketed_paste(),
        2026 => sink.synced.is_some(),
        2031 => sink.theme_reports,
        _ => return 0,
    };
    if on {
        1
    } else {
        2
    }
}

impl vt100::Callbacks for Sink {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bell = true;
    }
    /// A full reset (RIS) puts back the modes vt100 does not keep, and ends
    /// every program status record, as OSC 7501 asks. The title, clipboard
    /// and bytes still on their way out stay, as in xterm.
    fn reset(&mut self, _: &mut vt100::Screen) {
        self.focus_events = false;
        self.cursor_shape = 0;
        self.synced = None;
        self.kitty = Default::default();
        self.modify_other_keys = 0;
        self.theme_reports = false;
        self.reports = Default::default();
        self.progress = None;
        self.prompt = None;
        self.marks_commands = false;
    }
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        // A pane can put anything here; a TAB or other control character draws
        // at a width nobody agrees on and corrupts the status bar's tab row.
        self.title = String::from_utf8_lossy(title)
            .chars()
            .filter(|c| !c.is_control())
            .collect();
    }
    /// The queries a program blocks on, and the modes vt100 does not keep.
    /// fzf, for one, asks where the cursor is and draws nothing until it
    /// hears back; neovim and fish send a batch ending in DA1 and wait.
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        let mut reply = |r: String| self.replies.extend_from_slice(r.as_bytes());
        match (i1, i2, c) {
            (None, None, 'n') if first == 5 => reply("\x1b[0n".into()),
            (None, None, 'n') if first == 6 => {
                let (row, col) = screen.cursor_position();
                reply(format!("\x1b[{};{}R", row + 1, col + 1));
            }
            // VT220 with ANSI colour, what tmux answers too.
            (None, None, 'c') if first == 0 => reply("\x1b[?62;22;52c".into()),
            // DA2: a VT220, firmware 10, no ROM cartridge.
            (Some(b'>'), None, 'c') if first == 0 => reply("\x1b[>1;10;0c".into()),
            // XTVERSION: how neovim and yazi tell which terminal this is.
            (Some(b'>'), None, 'q') if first == 0 => {
                reply(format!("\x1bP>|ttmux {}\x1b\\", env!("CARGO_PKG_VERSION")))
            }
            // The text area in characters.
            (None, None, 't') if first == 18 => {
                let (rows, cols) = screen.size();
                reply(format!("\x1b[8;{rows};{cols}t"));
            }
            (Some(b'?'), Some(b'$'), 'p') => {
                let status = mode_status(self, screen, first);
                self.replies
                    .extend_from_slice(format!("\x1b[?{first};{status}$y").as_bytes());
            }
            // vt100 hands over the whole DECSET/DECRST once per mode it did
            // not know, so each pass sets every mode named, idempotently.
            (Some(b'?'), None, 'h' | 'l') => {
                let on = c == 'h';
                for mode in params.iter().filter_map(|p| p.first()) {
                    match mode {
                        1004 => self.focus_events = on,
                        2026 => self.synced = on.then(Instant::now),
                        2031 => self.theme_reports = on,
                        7 if on => {
                            self.prompt.take_if(|p| p.unwrapped);
                        }
                        7 if !screen.alternate_screen() => {
                            self.prompt.get_or_insert(Prompt {
                                line: line_of_cursor(screen),
                                redraw: Redraw::All,
                                unwrapped: true,
                                owner: None,
                            });
                        }
                        _ => {}
                    }
                }
            }
            (Some(b' '), None, 'q') => self.cursor_shape = first,
            // Kitty keyboard protocol: query, push, pop and set.
            (Some(b'?'), None, 'u') => {
                let flags = self.kitty_stack(screen).last().copied().unwrap_or(0);
                self.replies
                    .extend_from_slice(format!("\x1b[?{flags}u").as_bytes());
            }
            (Some(b'>'), None, 'u') => {
                let stack = self.kitty_stack(screen);
                // The spec lets a full stack forget its oldest entry.
                if stack.len() == 16 {
                    stack.remove(0);
                }
                stack.push(first as u8 & KITTY_FLAGS);
            }
            (Some(b'<'), None, 'u') => {
                let stack = self.kitty_stack(screen);
                stack.truncate(stack.len().saturating_sub(usize::from(first.max(1))));
            }
            (Some(b'='), None, 'u') => {
                let flags = first as u8 & KITTY_FLAGS;
                let mode = params.get(1).and_then(|p| p.first()).copied().unwrap_or(1);
                let stack = self.kitty_stack(screen);
                if stack.is_empty() {
                    stack.push(0);
                }
                let top = stack.last_mut().unwrap();
                *top = match mode {
                    1 => flags,
                    2 => *top | flags,
                    3 => *top & !flags,
                    _ => *top,
                };
            }
            (Some(b'>'), None, 'm') if first == 4 => {
                self.modify_other_keys = params
                    .get(1)
                    .and_then(|p| p.first())
                    .map_or(0, |n| *n as u8);
            }
            (Some(b'?'), None, 'n') if first == 996 => {
                if let Some(theme) = theme_of(&self.colours) {
                    self.replies
                        .extend_from_slice(format!("\x1b[?997;{theme}n").as_bytes());
                }
            }
            _ => {}
        }
    }

    /// XTGETTCAP: neovim asks for `Smulx` and `Setulc` before it draws
    /// undercurls, and for `Ms` before it trusts OSC 52.
    fn unhandled_dcs(&mut self, _: &mut vt100::Screen, i: &[u8], c: char, data: &[u8]) {
        if (i, c) != (b"+", 'q') {
            return;
        }
        for hex in data.split(|b| *b == b';') {
            let name = unhex(hex).unwrap_or_default();
            let reply = match termcap(&name) {
                Some("") => format!("\x1bP1+r{}\x1b\\", as_str(hex)),
                Some(v) => format!("\x1bP1+r{}={}\x1b\\", as_str(hex), to_hex(v)),
                None => format!("\x1bP0+r{}\x1b\\", as_str(hex)),
            };
            self.replies.extend_from_slice(reply.as_bytes());
        }
    }

    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, ty: &[u8], data: &[u8]) {
        self.clipboard = data.to_vec();
        self.copies.extend_from_slice(b"\x1b]52;");
        self.copies.extend_from_slice(ty);
        self.copies.push(b';');
        self.copies.extend_from_slice(data);
        self.copies.extend_from_slice(b"\x1b\\");
    }

    /// Answered from the last copy rather than the real clipboard: reading
    /// the outer one would need its reply routed back, and neovim otherwise
    /// waits on this.
    fn paste_from_clipboard(&mut self, _: &mut vt100::Screen, ty: &[u8]) {
        self.replies.extend_from_slice(b"\x1b]52;");
        self.replies.extend_from_slice(ty);
        self.replies.push(b';');
        self.replies.extend_from_slice(&self.clipboard);
        self.replies.extend_from_slice(b"\x1b\\");
    }

    fn unhandled_osc(&mut self, screen: &mut vt100::Screen, params: &[&[u8]], bel: bool) {
        let end: &str = if bel { "\x07" } else { "\x1b\\" };
        match params {
            // Colour queries: neovim picks light or dark from the answer.
            [n @ (b"10" | b"11"), b"?"] => {
                if let Some((fg, bg)) = &self.colours {
                    let colour = if *n == b"10" { fg } else { bg };
                    let n = std::str::from_utf8(n).unwrap_or_default();
                    self.replies
                        .extend_from_slice(format!("\x1b]{n};{colour}{end}").as_bytes());
                }
            }
            // Program status: answer the probe, keep the reports.
            [b"7501", b"?"] => self
                .replies
                .extend_from_slice(format!("\x1b]7501;?{end}").as_bytes()),
            [b"7501", body] => self.reports.apply(body),
            // A new shell prompt ends whatever the last command reported.
            [b"133", b"A", options @ ..] => {
                self.reports.prompt();
                self.progress = None;
                // `k=s` is the prompt for the next line of a command.
                if !screen.alternate_screen() && !options.contains(&&b"k=s"[..]) {
                    let has = |option: &[u8]| options.contains(&option);
                    self.prompt = Some(Prompt {
                        line: line_of_cursor(screen),
                        redraw: match () {
                            () if has(b"redraw=0") => Redraw::None,
                            () if has(b"redraw=last") => Redraw::Last,
                            () => Redraw::All,
                        },
                        unwrapped: false,
                        owner: None,
                    });
                }
            }
            [b"133", b"C", ..] => {
                self.prompt = None;
                self.marks_commands = true;
            }
            // A progress bar, not a notification. The outer terminal has one
            // bar for every pane, so the app picks whose to show.
            [b"9", b"4", state @ (b"0" | b"1" | b"2" | b"3" | b"4"), rest @ ..] => {
                let state = state[0] - b'0';
                let percent = rest
                    .first()
                    .and_then(|p| std::str::from_utf8(p).ok()?.parse::<u8>().ok())
                    .map(|p| p.min(100));
                self.progress = (state != 0).then(|| (Progress { state, percent }, Instant::now()));
            }
            // Desktop notifications go to the terminal that can show them.
            [b"9" | b"99" | b"777", ..] => {
                self.notices.extend_from_slice(b"\x1b]");
                self.notices.extend_from_slice(&params.join(&b';'));
                self.notices.extend_from_slice(b"\x1b\\");
            }
            _ => {}
        }
    }
}

/// One pane: the child, its pty, and the emulator the app draws from.
pub struct Pane {
    pub id: PaneId,
    pub cols: u16,
    pub rows: u16,
    /// Rows scrolled back; 0 = live.
    pub scroll: usize,
    /// Copy mode is on this pane: hold the view still even at the live
    /// bottom, so a selection does not slide out from under the pointer.
    pub frozen: bool,
    /// What to answer a graphics query with. The app keeps it in step with
    /// `general.passthrough-images`.
    pub images_supported: bool,
    /// `scrolled_off` as of the last pump, to see how far the text moved.
    seen_scrolled_off: usize,
    /// Sticky bell flag, cleared by the app.
    pub bell: bool,
    pub title_override: Option<String>,
    /// tmux's pane user options, `@name` to value, set by scripts.
    pub options: std::collections::BTreeMap<String, String>,
    /// Where the pane was started and what it was started with, which
    /// `respawn-pane` repeats.
    pub start_dir: Option<PathBuf>,
    pub start_command: Option<String>,

    parser: vt100::Parser<Sink>,
    scanner: Scanner,
    /// Graphics sequences captured since the app last took them.
    images: RefCell<Vec<Image>>,
    rx: Receiver<Vec<u8>>,
    master: Box<dyn MasterPty + Send>,
    /// To the thread that writes to the child. See [`Pane::send`].
    input: Sender<Vec<u8>>,
    /// Bytes given to `input` and not yet written.
    unsent: Arc<AtomicUsize>,
    child: RefCell<Box<dyn Child + Send + Sync>>,
    exit: Cell<Option<u32>>,
    /// `kill` already waited: signalling the group again could hit a pid the
    /// kernel has since handed to someone else.
    reaped: Cell<bool>,
    /// Write side failed; stop writing. Reads still drain.
    disconnected: bool,
    /// Fallback title: the program's basename.
    name: String,
    /// Set when this pane's program runs on another host. See
    /// [`crate::remote`].
    pub remote: Option<crate::remote::Remote>,
    /// Keep a copy of every byte the program prints in `tapped`, for a
    /// mirror on another host to replay.
    pub tap: bool,
    pub tapped: Vec<u8>,
}

impl Pane {
    /// Spawn the configured shell in a new pty, or `command` through it, as
    /// tmux runs `split-window CMD` with `$SHELL -c`.
    pub fn spawn(
        id: PaneId,
        cfg: &Config,
        cwd: Option<PathBuf>,
        command: Option<&str>,
        cols: u16,
        rows: u16,
        env: &[(String, Option<String>)],
    ) -> anyhow::Result<Pane> {
        let shell = if !cfg.general.shell.is_empty() {
            cfg.general.shell.clone()
        } else {
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())
        };
        let mut cmd = CommandBuilder::new(&shell);
        match command {
            Some(c) => cmd.args(["-c", c]),
            None => cmd.args(&cfg.general.shell_args),
        }
        // The first pane has none to follow. Without a directory the crate
        // picks `$HOME`; tmux picks the one it was started in.
        let cwd = cwd.or_else(|| std::env::current_dir().ok());
        if let Some(dir) = &cwd {
            cmd.cwd(dir);
        }
        cmd.env("TERM", "xterm-256color");
        // Every colour a pane emits reaches the outer terminal as 24-bit, so
        // say so: without it a program downgrades to the 16 ANSI colours and
        // paints, say, a badge as reverse video.
        cmd.env("COLORTERM", "truecolor");
        // The server sets `TTMUX` to its socket and panes inherit it; only
        // `--no-daemon` has no socket to name.
        if std::env::var_os("TTMUX").is_none() {
            cmd.env("TTMUX", "1");
        }
        cmd.env("TTMUX_PANE", id.to_string());
        // Last, so a client's `SSH_AUTH_SOCK` wins over the stale one this
        // server was started with. See `general.update_environment`.
        for (k, v) in env {
            match v {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            }
        }
        // The pane closes when its command ends, so a `-F` in `$LESS` would
        // close it at once on a short file: `glow -p` and `less` both.
        if command.is_some() {
            let less = match env.iter().find(|(k, _)| k == "LESS") {
                Some((_, v)) => v.clone(),
                None => std::env::var("LESS").ok(),
            };
            cmd.env(
                "LESS",
                format!("{} -+F", less.unwrap_or_default()).trim_start(),
            );
        }
        let mut pane = Pane::spawn_cmd(id, cmd, cfg.general.scrollback, cols, rows)?;
        pane.start_dir = cwd;
        pane.start_command = command.map(String::from);
        Ok(pane)
    }

    /// Test/headless constructor: runs `cmd` instead of the shell.
    pub fn spawn_cmd(
        id: PaneId,
        cmd: CommandBuilder,
        scrollback: usize,
        cols: u16,
        rows: u16,
    ) -> anyhow::Result<Pane> {
        // vt100's grid does `rows - 1`, so a zero size underflows u16.
        let (cols, rows) = (cols.max(1), rows.max(1));
        let name = cmd.get_argv().first().map_or_else(String::new, |p| {
            PathBuf::from(p)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });

        let pair = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty")?;
        let child = pair.slave.spawn_command(cmd).context("spawn")?;
        // Drop our copy of the slave so the reader sees EOF when the child exits.
        drop(pair.slave);

        let parser = vt100::Parser::new_with_callbacks(rows, cols, scrollback, Sink::default());
        Pane::assemble(id, name, parser, pair.master, child)
    }

    /// A pane around a master and its child, however they were come by: the
    /// reader thread and every field's starting value.
    fn assemble(
        id: PaneId,
        name: String,
        parser: vt100::Parser<Sink>,
        master: Box<dyn MasterPty + Send>,
        child: Box<dyn Child + Send + Sync>,
    ) -> anyhow::Result<Pane> {
        let mut writer = master.take_writer().context("pty writer")?;
        let mut reader = master.try_clone_reader().context("pty reader")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; READ_BUF];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let (input, queue) = mpsc::channel::<Vec<u8>>();
        let unsent = Arc::new(AtomicUsize::new(0));
        let left = unsent.clone();
        std::thread::spawn(move || {
            for bytes in queue {
                if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                    break;
                }
                left.fetch_sub(bytes.len(), Ordering::Relaxed);
            }
        });
        let (rows, cols) = parser.screen().size();
        Ok(Pane {
            id,
            cols,
            rows,
            scroll: 0,
            frozen: false,
            // An adopted parser has had the replay through it already.
            seen_scrolled_off: parser.screen().scrolled_off(),
            bell: false,
            title_override: None,
            options: Default::default(),
            start_dir: None,
            start_command: None,
            parser,
            scanner: Scanner::new(),
            images: RefCell::new(Vec::new()),
            images_supported: true,
            rx,
            master,
            input,
            unsent,
            child: RefCell::new(child),
            exit: Cell::new(None),
            reaped: Cell::new(false),
            disconnected: false,
            name,
            remote: None,
            tap: false,
            tapped: vec![],
        })
    }

    /// Resize both the emulator and the child's pty. A new width wraps long
    /// lines again. Each (line, column) in `points`, counted as `scrolled_off`
    /// counts, moves with its text, and so does a view that is not live. The
    /// prompt is cut, for the shell to draw again, unless `rewrap_prompt`.
    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        rewrap_prompt: bool,
        points: &mut [(isize, u16)],
    ) {
        if (cols, rows) == (self.cols, self.rows) || cols == 0 || rows == 0 {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let was = self.scrolled_off() as isize;
        let prompt = if rewrap_prompt {
            None
        } else {
            self.prompt_start()
        };
        let mark = self.parser.callbacks().prompt.map_or(0, |p| p.line);
        let mut moving = points.to_vec();
        moving.extend([(mark, 0), (was - self.scroll as isize, 0)]);
        let screen = self.parser.screen_mut();
        screen.resize(rows, cols, prompt, &mut moving);
        let now = screen.scrolled_off() as isize;
        let alternate = screen.alternate_screen();
        let (top, _) = moving.pop().unwrap_or_default();
        let (mark, _) = moving.pop().unwrap_or_default();
        if let Some(prompt) = &mut self.parser.callbacks_mut().prompt {
            prompt.line = mark;
        }
        if alternate {
            // These are on a screen that is cut, not wrapped again.
            for point in points {
                *point = (point.0 + now - was, point.1.min(cols - 1));
            }
        } else {
            points.copy_from_slice(&moving);
            if self.scroll > 0 || self.frozen {
                self.scroll = (now - top).max(0) as usize;
            }
        }
        self.seen_scrolled_off = now as usize;
        self.follow_text();
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    /// Rows that scrolled off carry the text up with them. A view that is not
    /// live -- scrolled back, or held by copy mode -- follows its text
    /// instead, so what is being read or selected stays where it was.
    fn follow_text(&mut self) {
        let now = self.parser.screen().scrolled_off();
        // Down only on a reset (RIS), which takes the history with it.
        let moved = now.saturating_sub(self.seen_scrolled_off);
        self.seen_scrolled_off = now;
        if self.scroll > 0 || self.frozen {
            self.scroll += moved;
        }
        self.parser.screen_mut().set_scrollback(self.scroll);
        self.scroll = self.parser.screen().scrollback();
    }

    /// Write bytes to the child, in order, without waiting for it: a pty
    /// holds little, and a write to one whose program is not reading blocks
    /// until it does. After an I/O error, writes stop; the already-buffered
    /// output still drains through [`Pane::pump`].
    pub fn send(&mut self, bytes: &[u8]) {
        if self.disconnected || self.unsent.load(Ordering::Relaxed) >= MAX_UNSENT {
            return;
        }
        self.unsent.fetch_add(bytes.len(), Ordering::Relaxed);
        // The thread, and its end of the channel, go at the first error.
        self.disconnected = self.input.send(bytes.to_vec()).is_err();
    }

    /// Feed pending child output into the emulator. True if anything changed.
    pub fn pump(&mut self) -> bool {
        let mut got = 0usize;
        while got < PUMP_BUDGET {
            match self.rx.try_recv() {
                // try_recv reports Disconnected only once the queue is empty,
                // so breaking on any error still hands over every byte the
                // reader managed to send before it died.
                Err(_) => break,
                Ok(chunk) => {
                    got += chunk.len();
                    if self.tap {
                        self.tapped.extend_from_slice(&chunk);
                    }
                    for piece in self.scanner.feed(&chunk) {
                        match piece {
                            Piece::Plain(bytes) => {
                                self.parser.process(&bytes);
                            }
                            // The cursor is wherever the preceding plain bytes
                            // left it, which is where the image belongs.
                            // Anything but drawing is dropped, not replayed.
                            // Answered here, not passed out: see
                            // `graphics::query_reply`.
                            Piece::Image(bytes) => {
                                if let Some(reply) =
                                    graphics::query_reply(&bytes, self.images_supported)
                                {
                                    // A remote pane's own server answered.
                                    if self.remote.is_none() {
                                        self.send(&reply);
                                    }
                                    continue;
                                }
                                if !graphics::is_safe(&bytes) {
                                    continue;
                                }
                                let (row, col) = self.parser.screen().cursor_position();
                                let mut pending = self.images.borrow_mut();
                                graphics::hold(&mut pending, Image { row, col, bytes });
                                if pending.len() > MAX_PENDING_IMAGES {
                                    pending.remove(0);
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(held) = self.scanner.overdue() {
            got += held.len();
            self.parser.process(&held);
        }
        if got == 0 {
            return false;
        }
        let replies = std::mem::take(&mut self.parser.callbacks_mut().replies);
        // A remote pane's program already had its answers from the server it
        // runs under; a second set would arrive as typing.
        if !replies.is_empty() && self.remote.is_none() {
            self.send(&replies);
        }
        let sink = self.parser.callbacks_mut();
        if let Some(prompt) = &mut sink.prompt {
            prompt
                .owner
                .get_or_insert_with(|| self.master.process_group_leader());
        }
        if sink.synced.is_some_and(|t| t.elapsed() >= SYNC_TIMEOUT) {
            sink.synced = None;
        }
        let holding = sink.synced.is_some();
        if std::mem::take(&mut self.parser.callbacks_mut().bell) {
            self.bell = true;
        }
        self.follow_text();
        // Mid synchronized update the screen is half drawn; the update's end
        // is the change worth a frame.
        !holding
    }

    /// Bytes for the outer terminal since the last call: OSC 52 copies and
    /// desktop notifications, each only when allowed. The rest is discarded.
    pub fn take_host_bytes(&mut self, clipboard: bool, notifications: bool) -> Vec<u8> {
        let sink = self.parser.callbacks_mut();
        let copies = std::mem::take(&mut sink.copies);
        let notices = std::mem::take(&mut sink.notices);
        let mut out = if clipboard { copies } else { vec![] };
        if notifications {
            out.extend(notices);
        }
        out
    }

    /// The DECSCUSR cursor shape the child asked for, 0 for the default.
    pub fn cursor_shape(&self) -> u16 {
        self.parser.callbacks().cursor_shape
    }

    /// Tell the child it gained or lost focus, if it asked to hear.
    pub fn focus_changed(&mut self, focused: bool) {
        if self.parser.callbacks().focus_events {
            self.send(if focused { b"\x1b[I" } else { b"\x1b[O" });
        }
    }

    /// The outer terminal's foreground and background, for OSC 10 and 11.
    /// A child that set DECSET 2031 hears when that flips it light or dark.
    pub fn set_colours(&mut self, colours: Option<(String, String)>) {
        let sink = self.parser.callbacks_mut();
        let was = theme_of(&sink.colours);
        sink.colours = colours;
        let now = theme_of(&sink.colours);
        match now {
            Some(n) if sink.theme_reports && now != was => {
                self.send(format!("\x1b[?997;{n}n").as_bytes());
            }
            _ => {}
        }
    }

    /// How the child asked keys to be encoded, for the screen it is on.
    pub fn keyboard(&self) -> crate::input::Keyboard {
        let sink = self.parser.callbacks();
        let screen = self.parser.screen();
        crate::input::Keyboard {
            kitty: sink.kitty[usize::from(screen.alternate_screen())]
                .last()
                .copied()
                .unwrap_or(0),
            modify_other_keys: sink.modify_other_keys,
        }
    }

    /// Graphics sequences captured since the last call, oldest first; the
    /// pane keeps none of them. Cells are the cursor position at capture
    /// time, so scrolling since then makes them stale. A pane that captured
    /// more than `MAX_PENDING_IMAGES` between calls has silently lost the
    /// oldest, so calling every frame is not optional.
    pub fn take_images(&self) -> Vec<Image> {
        std::mem::take(&mut self.images.borrow_mut())
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// What the child reported with OSC 7501, if it reported anything.
    pub fn reported(&self) -> Option<crate::agent::AgentState> {
        self.parser.callbacks().reports.state()
    }

    #[cfg(test)]
    pub fn set_progress(&mut self, p: Progress) {
        self.parser.callbacks_mut().progress = Some((p, Instant::now()));
    }

    /// The child's progress bar, while it is fresh and the child still runs.
    pub fn progress(&self) -> Option<Progress> {
        let (p, at) = self.parser.callbacks().progress?;
        (at.elapsed() < PROGRESS_TTL && !self.is_dead() && !self.at_prompt()).then_some(p)
    }

    /// The title, then the progress and message the child reported, if any.
    /// A pane kept after its program exited says so instead.
    pub fn border_title(&self) -> String {
        let title = self.title();
        if let Some(code) = self.exit_status() {
            return format!("{title} · exited {code}");
        }
        match self.parser.callbacks().reports.note() {
            Some(note) => format!("{title} · {note}"),
            None => title,
        }
    }

    /// Override, else the emulator's OSC title, else the program name.
    pub fn title(&self) -> String {
        if let Some(t) = &self.title_override {
            return t.clone();
        }
        let osc = &self.parser.callbacks().title;
        if !osc.is_empty() {
            return osc.clone();
        }
        self.name.clone()
    }

    /// The program the pane was started with, used as its title until it
    /// says otherwise.
    pub fn program(&self) -> &str {
        &self.name
    }

    /// The child's working directory, for opening new panes in the same place.
    pub fn cwd(&self) -> Option<PathBuf> {
        cwd_of(self.pid()?)
    }

    /// The child's process id, `None` once it has been reaped.
    pub fn pid(&self) -> Option<u32> {
        self.child.borrow().process_id()
    }

    /// Whether this is a shell with nothing running in the foreground. Never
    /// true of a pane started with a command, or of one on another host.
    pub fn at_prompt(&self) -> bool {
        self.start_command.is_none() && self.child_in_front()
    }

    fn child_in_front(&self) -> bool {
        self.master
            .process_group_leader()
            .is_some_and(|pg| self.pid() == Some(pg as u32))
    }

    /// The line where the prompt that is up now starts, if the shell draws it
    /// again after a resize. A shell that does not mark its prompts, or that
    /// is out of sight behind an ssh, is taken to have one of a single line, and
    /// a row above it that fills the width.
    fn prompt_start(&mut self) -> Option<isize> {
        if self.parser.screen().alternate_screen() {
            return None;
        }
        let sink = self.parser.callbacks();
        let ends = sink.marks_commands;
        // One that something since gone drew says nothing about what is here.
        let mark = sink.prompt.filter(|p| {
            p.owner == Some(self.master.process_group_leader())
                && match p.unwrapped {
                    true => self.at_prompt(),
                    false => ends || self.child_in_front(),
                }
        });
        match mark {
            Some(p) if p.redraw == Redraw::All => return Some(p.line),
            Some(p) if p.redraw == Redraw::None => return None,
            None if !self.at_prompt() && (self.remote.is_none() || ends) => return None,
            _ => {}
        }
        // The live rows, whatever the view is scrolled to.
        self.parser.screen_mut().set_scrollback(0);
        let screen = self.parser.screen();
        let mut row = screen.cursor_position().0;
        while row > 0 && screen.row_wrapped(row - 1) {
            row -= 1;
        }
        // A row that fills the width right above is likely a first line drawn
        // to fit, with a ruler or the time on the right.
        let last = screen.size().1 - 1;
        let full = |row| screen.cell(row, last).is_some_and(|c| c.has_contents());
        if mark.is_none() && row > 0 && full(row - 1) {
            row -= 1;
        }
        Some(screen.scrolled_off() as isize + row as isize)
    }

    pub fn is_dead(&self) -> bool {
        self.exit_status().is_some()
    }

    pub fn exit_status(&self) -> Option<u32> {
        if let Some(code) = self.exit.get() {
            return Some(code);
        }
        if let Ok(Some(st)) = self.child.borrow_mut().try_wait() {
            self.exit.set(Some(st.exit_code()));
        }
        self.exit.get()
    }

    /// Negative scrolls back into history, positive returns toward live.
    pub fn scroll_by(&mut self, delta: isize) {
        self.scroll = (self.scroll as isize - delta).max(0) as usize;
        self.parser.screen_mut().set_scrollback(self.scroll);
        // vt100 clamps to the real history length; mirror what it settled on.
        self.scroll = self.parser.screen().scrollback();
    }

    /// Scroll as little as brings `line` into view, line 0 being the top of
    /// the live screen and history negative. Returns the nearest line in view.
    pub fn show_line(&mut self, line: isize) -> isize {
        let last = self.rows as isize - 1;
        let top = -(self.scroll as isize);
        self.scroll_by(line - line.clamp(top, top + last));
        let top = -(self.scroll as isize);
        line.clamp(top, top + last)
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll = 0;
        self.parser.screen_mut().set_scrollback(0);
    }

    /// The pane's text, for `capture-pane`. The last `history` lines of
    /// scrollback come first: one line per step back, because a screenful at a
    /// time would double up wherever that is not a whole number of screens.
    pub fn dump(&mut self, history: usize) -> String {
        let mut lines: Vec<String> = vec![];
        if history > 0 {
            self.parser.screen_mut().set_scrollback(usize::MAX);
            let oldest = self.parser.screen().scrollback();
            for at in (1..=oldest.min(history)).rev() {
                self.parser.screen_mut().set_scrollback(at);
                if let Some(row) = self.parser.screen().rows(0, self.cols).next() {
                    lines.push(row);
                }
            }
            // The history ends where the live screen begins, whatever the
            // view is scrolled to.
            self.parser.screen_mut().set_scrollback(0);
        }
        lines.extend(self.parser.screen().rows(0, self.cols));
        self.parser.screen_mut().set_scrollback(self.scroll);
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    /// Rows that have left the top of the screen, the origin copy mode counts
    /// its lines from.
    pub fn scrolled_off(&self) -> usize {
        self.parser.screen().scrolled_off()
    }

    /// The text from `from` to `to` inclusive, each a (line, column) where
    /// line 0 is the top of the live screen and history is negative. A row
    /// that wrapped joins the next without a newline.
    pub fn text_between(&mut self, from: (isize, u16), to: (isize, u16)) -> String {
        let (from, to) = if from <= to { (from, to) } else { (to, from) };
        let mut out = String::new();
        // Lines that have fallen out of the history since the selection began
        // are gone; asking for them would repeat the oldest one.
        self.parser.screen_mut().set_scrollback(usize::MAX);
        let oldest = -(self.parser.screen().scrollback() as isize);
        for line in from.0.max(oldest)..=to.0 {
            let back = (-line).max(0) as usize;
            self.parser.screen_mut().set_scrollback(back);
            let row = (line + back as isize) as u16;
            let end = if line == to.0 { to.1 + 1 } else { self.cols };
            let screen = self.parser.screen();
            let start = match from.1 {
                _ if line != from.0 => 0,
                // The second half of a wide character: take all of it.
                c if screen
                    .cell(row, c)
                    .is_some_and(|c| c.is_wide_continuation()) =>
                {
                    c - 1
                }
                c => c,
            };
            let text = screen
                .rows(start, end.saturating_sub(start))
                .nth(row.into())
                .unwrap_or_default();
            if line == to.0 || screen.row_wrapped(row) {
                out.push_str(&text);
            } else {
                out.push_str(text.trim_end());
                out.push('\n');
            }
        }
        self.parser.screen_mut().set_scrollback(self.scroll);
        out
    }

    /// The first character of each cell on `line`, counted as in
    /// [`Pane::text_between`], with a blank for an empty cell and the wide
    /// character again for its second half; and whether the row wraps into
    /// the next. `None` past either end of the history and screen.
    pub fn line_chars(&mut self, line: isize) -> Option<(Vec<char>, bool)> {
        if line >= self.rows as isize {
            return None;
        }
        self.parser.screen_mut().set_scrollback(usize::MAX);
        let oldest = self.parser.screen().scrollback() as isize;
        let back = (-line).max(0) as usize;
        let out = (line >= -oldest).then(|| {
            self.parser.screen_mut().set_scrollback(back);
            let row = (line + back as isize) as u16;
            let screen = self.parser.screen();
            let mut chars: Vec<char> = vec![];
            for col in 0..self.cols {
                let cell = screen.cell(row, col);
                let c = match (cell, chars.last()) {
                    (Some(cell), Some(prev)) if cell.is_wide_continuation() => *prev,
                    (Some(cell), _) => cell.contents().chars().next().unwrap_or(' '),
                    (None, _) => ' ',
                };
                chars.push(c);
            }
            (chars, screen.row_wrapped(row))
        });
        self.parser.screen_mut().set_scrollback(self.scroll);
        out
    }

    /// Send `text` to the outer terminal's clipboard with OSC 52, through the
    /// same queue as a program's own copies, so `general.clipboard` gates both.
    pub fn copy_to_host(&mut self, text: &str) {
        let sink = self.parser.callbacks_mut();
        sink.copies.extend_from_slice(b"\x1b]52;c;");
        sink.copies
            .extend_from_slice(base64(text.as_bytes()).as_bytes());
        sink.copies.extend_from_slice(b"\x1b\\");
    }

    /// Recent plain text from the screen, for agent detection.
    pub fn tail(&self, lines: usize) -> String {
        let screen = self.parser.screen();
        let rows: Vec<String> = screen
            .rows(0, self.cols)
            .filter(|r| !r.trim().is_empty())
            .collect();
        let start = rows.len().saturating_sub(lines);
        rows[start..].join("\n")
    }

    /// Kill the child and everything it left behind, then reap it.
    pub fn kill(&mut self) {
        if self.reaped.get() {
            return;
        }
        self.reaped.set(true);
        let mut child = self.child.borrow_mut();
        // portable_pty setsid()s before exec, so the child's pid is also its
        // process group id.
        // 0 is *this* process's group and 1 is launchd/init: a snapshot
        // that lost a pid must not turn into a signal aimed at us.
        #[cfg(unix)]
        let pg = child
            .process_id()
            .map(|p| p as libc::pid_t)
            .filter(|pg| *pg > 1);
        // A shell with job control puts `cmd &` in a process group of its
        // own, which no signal to the shell's group reaches. What every
        // process in the pane's session shares is the pty as its controlling
        // terminal. This runs first because when the shell, the session
        // leader, dies, Linux takes that terminal away from the rest. Not
        // pkill: macOS pkill has no `-s`, and its `-t` matches nothing.
        //
        // ponytail: shells out to ps; a /proc walk plus a sysctl for macOS
        // is the alternative, and it is a lot of code for a path that runs
        // once per pane at exit.
        #[cfg(unix)]
        if let Some(tty) = self.master.tty_name() {
            let tty = tty.strip_prefix("/dev").unwrap_or(&tty).to_owned();
            let out = std::process::Command::new("ps")
                .arg("-o")
                .arg("pid=")
                .arg("-t")
                .arg(&tty)
                .stderr(std::process::Stdio::null())
                .output();
            let pids = out.map(|o| o.stdout).unwrap_or_default();
            for pid in String::from_utf8_lossy(&pids).split_whitespace() {
                // Never 0 or 1: those signal this process's group, or init.
                if let Ok(pid @ 2..) = pid.parse::<libc::pid_t>() {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
        }
        let _ = child.kill();
        // A grandchild that outlives the shell keeps the pty slave open, so
        // the reader thread would sit in read() forever holding the fd.
        #[cfg(unix)]
        if let Some(pg) = pg {
            unsafe { libc::killpg(pg, libc::SIGKILL) };
        }
        // Nothing else waits on this child once the app drops the pane, and
        // Child's Drop doesn't reap: without this it stays <defunct>.
        if let Ok(st) = child.wait() {
            self.exit.set(Some(st.exit_code()));
        }
    }
}

impl Drop for Pane {
    /// Quitting drops panes without calling `kill`, and closing the master is
    /// not enough: a backgrounded grandchild ignores the hangup and outlives
    /// the app. Reap the group here so every exit path is covered.
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(target_os = "linux")]
fn cwd_of(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "macos")]
fn cwd_of(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut info as *mut libc::proc_vnodepathinfo).cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // vip_path is a flattened [c_char; MAXPATHLEN], NUL-terminated.
    let raw = &info.pvi_cdir.vip_path;
    let bytes: Vec<u8> = raw
        .iter()
        .flatten()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    if bytes.is_empty() {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&bytes)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cwd_of(_pid: u32) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn sh(script: &str) -> CommandBuilder {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", script]);
        // From `/`, as a sandbox that hides the parent directories makes
        // bash print a getcwd warning over the first rows.
        cmd.cwd("/");
        cmd.env("TERM", "xterm-256color");
        cmd
    }

    fn pane(script: &str, cols: u16, rows: u16) -> Pane {
        Pane::spawn_cmd(1, sh(script), 1000, cols, rows).unwrap()
    }

    /// Pump until `f` holds or 5s pass. Returns whether it held.
    #[test]
    fn a_shell_is_at_its_prompt_until_it_runs_something() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-i");
        let mut p = Pane::spawn_cmd(1, cmd, 100, 80, 24).unwrap();
        assert!(pump_until(&mut p, |p| p.at_prompt()));
        // Not before the job is up: a ctrl-C while the shell is still starting
        // it can be lost. The echo of the command does not say 42.
        p.send(b"sh -c 'echo $((40+2)); sleep 60'\n");
        assert!(pump_until(&mut p, |p| p.screen().contents().contains("42")));
        assert!(!p.at_prompt());
        p.send(b"\x03");
        assert!(pump_until(&mut p, |p| p.at_prompt()));
        p.start_command = Some("claude".into());
        assert!(!p.at_prompt());
    }

    fn pump_until(p: &mut Pane, f: impl Fn(&Pane) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            p.pump();
            if f(p) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn output_reaches_the_screen() {
        let mut p = pane("printf hello", 40, 10);
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("hello")));
    }

    #[test]
    fn exit_status_is_reported() {
        let mut p = pane("exit 3", 40, 10);
        assert!(pump_until(&mut p, |p| p.exit_status().is_some()));
        assert!(p.is_dead());
        assert_eq!(p.exit_status(), Some(3));
    }

    #[test]
    fn send_reaches_the_child() {
        let mut p = pane("read x; printf 'got:%s' \"$x\"", 40, 10);
        // Wait for the child to be up before typing at it.
        std::thread::sleep(Duration::from_millis(100));
        p.send(b"abc\n");
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("got:abc")));
    }

    #[test]
    fn a_paste_to_a_program_that_is_not_reading_does_not_block() {
        // Far more than a pty holds. `send` runs on the app's one thread, so
        // waiting here for the program would freeze every other pane.
        let mut p = pane(
            "stty raw -echo; printf ready; sleep 2; printf 'got:%s' $(head -c 200000 | wc -c)",
            40,
            10,
        );
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("ready")));
        let started = Instant::now();
        p.send(&b"0123456789".repeat(20_000));
        assert!(started.elapsed() < Duration::from_secs(1), "send blocked");
        // And it is all there once the program gets round to it.
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("got:200000")));
    }

    #[test]
    fn resize_changes_the_emulator_size() {
        let mut p = pane("printf hi; sleep 1", 40, 10);
        assert!(pump_until(&mut p, |p| p.screen().contents().contains("hi")));
        p.resize(60, 20, false, &mut []);
        assert_eq!(p.screen().size(), (20, 60));
        assert_eq!((p.cols, p.rows), (60, 20));
    }

    #[test]
    fn a_view_scrolled_back_keeps_its_text_through_a_new_width() {
        // Every line takes two rows at 20 columns, and one at 40.
        let mut p = pane(
            "i=101; while [ $i -le 160 ]; do echo line$i-abcdefghijklmnopqrstu; i=$((i+1)); done; sleep 60",
            40,
            10,
        );
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("line160")));
        p.scroll_by(-20);
        let top = |p: &Pane| p.screen().rows(0, 11).next().unwrap();
        let was = top(&p);
        for cols in [20, 30, 20, 40] {
            p.resize(cols, 10, false, &mut []);
            // What scrolls off next must not pull the view along either.
            p.pump();
            assert_eq!(top(&p)[..7], was[..7], "{cols} columns");
        }
        assert_eq!(p.scroll, 20);
        // A live view stays live.
        p.scroll_to_bottom();
        p.resize(20, 10, false, &mut []);
        assert_eq!(p.scroll, 0);
    }

    /// The rows of a pane that printed a long line, `mark`, and a prompt of a
    /// ruler and a line with the time on the right, once it is 10 wide.
    fn prompt_at_10(mark: &str, after: &str, rewrap: bool, command: bool) -> Vec<String> {
        let mut p = pane(
            &format!(
                "printf 'abcdefghijklmnop\\r\\n{mark}------------------\\r\\n$ abc       12:00{after}'; sleep 60"
            ),
            20,
            7,
        );
        p.start_command = command.then(String::new);
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("12:00")));
        p.resize(10, 7, rewrap, &mut []);
        let rows = p.screen().rows(0, 10).map(|r| r.trim_end().to_string());
        rows.filter(|r| !r.is_empty()).collect()
    }

    #[test]
    fn a_new_width_leaves_the_prompt_for_the_shell_to_draw_again() {
        const A: &str = "\\033]133;A\\007";
        let text = ["abcdefghij", "klmnop"];
        let whole = [&text[..], &["----------", "$ abc"]].concat();
        let line = [&text[..], &["----------", "--------", "$ abc"]].concat();
        let none = [&line[..], &["  12:00"]].concat();
        // The shell marks where its prompt starts, or only the line that the
        // cursor is on is known to be one.
        assert_eq!(prompt_at_10(A, "", false, false), whole);
        assert_eq!(prompt_at_10("", "", false, false), line);
        // tmux's way, on request.
        assert_eq!(prompt_at_10(A, "", true, false), none);
        // A program that is not a shell has no prompt, unless it says so.
        assert_eq!(prompt_at_10("", "", false, true), none);
        assert_eq!(prompt_at_10(A, "", false, true), whole);
        // What the shell says it draws again, as kitty and Ghostty have it.
        let (no, last) = (
            A.replace("A", "A;redraw=0"),
            A.replace("A", "A;redraw=last"),
        );
        assert_eq!(prompt_at_10(&no, "", false, false), none);
        assert_eq!(prompt_at_10(&last, "", false, false), line);
        // The next line of a command being typed is not a new prompt.
        let second = A.replace("A", "A;k=s");
        assert_eq!(prompt_at_10(&second, "", false, false), line);
        // elvish marks nothing, but wraps nothing either while it reads a line,
        // so its rows do not say that they are one drawing.
        let (off, on) = ("\\033[?7l", "\\033[?7h");
        assert_eq!(prompt_at_10(off, "", false, false), whole);
        assert_eq!(prompt_at_10(off, on, false, false), line);
        assert_eq!(prompt_at_10(off, "", false, true), none);
        assert_eq!(prompt_at_10(&format!("{A}{off}"), on, false, false), whole);
        // Once the command runs, its prompt is text like any other.
        let ran = "\\r\\n\\033]133;C\\007";
        assert_eq!(prompt_at_10(A, ran, false, false), none);
    }

    #[test]
    fn a_full_row_over_an_unmarked_prompt_is_part_of_it() {
        // A ruler, or a first line with something at its right end. Wrapped,
        // it leaves one row behind at every step of a divider drag.
        let mut p = pane(
            "printf 'abcdefghijklmnopqrst\\r\\n--------------------\\r\\n$ '; sleep 60",
            20,
            7,
        );
        assert!(pump_until(&mut p, |p| p.screen().contents().contains("$ ")));
        for cols in [15, 10, 20] {
            p.resize(cols, 7, false, &mut []);
        }
        assert_eq!(
            p.screen().contents(),
            "abcdefghijklmnopqrst\n----------\n$ "
        );
    }

    #[test]
    fn a_prompt_mark_moves_with_its_text_and_ends_with_its_program() {
        let mut p = pane(
            "printf 'abcdefghijklmnop\\r\\n\\033]133;A\\007------------------\\r\\n$ '; sleep 60",
            20,
            7,
        );
        assert!(pump_until(&mut p, |p| p.screen().contents().contains("$ ")));
        for cols in [10, 6, 20, 5] {
            p.resize(cols, 7, false, &mut []);
        }
        // Cut at every width, and never wrapped.
        assert_eq!(p.screen().contents(), "abcdefghijklmnop\n-----\n$ ",);

        // An ssh that marked its prompt and is gone leaves no prompt behind.
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-i");
        cmd.env("PS1", "$ ");
        let mut p = Pane::spawn_cmd(1, cmd, 100, 40, 10).unwrap();
        assert!(pump_until(&mut p, |p| p.at_prompt()));
        p.send(b"sh -c 'printf \"\\033]133;C\\007\\033]133;A\\007far\"; sleep 0.3; echo; echo abcdefghijklmnopqrst'\n");
        assert!(pump_until(&mut p, |p| p.at_prompt()
            && p.screen().contents().contains("\nabcdefghijklmnopqrst\n")));
        p.resize(10, 10, false, &mut []);
        assert!(p.screen().contents().contains("\nabcdefghijklmnopqrst\n"));
    }

    #[test]
    fn scrollback_moves_the_view() {
        let mut p = pane(
            "i=1; while [ $i -le 200 ]; do echo line$i; i=$((i+1)); done",
            40,
            10,
        );
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("line200")));
        let live = p.screen().contents();
        p.scroll_by(-5);
        assert_eq!(p.scroll, 5);
        assert_ne!(p.screen().contents(), live);
        p.scroll_to_bottom();
        assert_eq!(p.screen().contents(), live);
    }

    #[test]
    fn copy_mode_text_spans_history_and_screen() {
        let mut p = pane(
            "i=1; while [ $i -le 30 ]; do echo line$i; i=$((i+1)); done",
            40,
            10,
        );
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("line30")));
        let top = (0..10)
            .find(|&r| p.screen().rows(0, 40).nth(r).unwrap() == "line22")
            .unwrap() as isize;
        // Two lines above the screen, through the first on it, part-way in.
        assert_eq!(p.text_between((top - 2, 4), (top, 4)), "20\nline21\nline2");
        assert_eq!(p.text_between((top, 1), (top - 1, 0)), "line21\nli");
        assert_eq!(p.scroll, 0);
        assert_eq!(base64(b"hi there"), "aGkgdGhlcmU=");
        assert_eq!(base64(b"ab"), "YWI=");
    }

    #[test]
    fn tail_returns_the_last_lines() {
        let mut p = pane("printf 'a\\nb\\nc\\nd\\n'", 40, 10);
        assert!(pump_until(&mut p, |p| p.screen().contents().contains('d')));
        let t = p.tail(3);
        assert_eq!(
            t.lines().map(str::trim).collect::<Vec<_>>(),
            ["b", "c", "d"]
        );
    }

    #[test]
    fn osc_sets_the_title() {
        let mut p = pane("printf '\\033]0;mytitle\\007'", 40, 10);
        assert!(pump_until(&mut p, |p| p.title() == "mytitle"));
    }

    #[test]
    fn a_title_keeps_its_semicolons() {
        // What a shell that titles the pane after its command line sends.
        let mut p = pane("printf '\\033]0;make; make test\\007'", 40, 10);
        assert!(pump_until(&mut p, |p| p.title() != "sh"), "title dropped");
        assert_eq!(p.title(), "make; make test");
        let mut p = pane("printf '\\033]2;a;b;;c\\033\\\\'", 40, 10);
        assert!(pump_until(&mut p, |p| p.title() == "a;b;;c"));
    }

    #[test]
    fn a_pane_advertises_truecolor() {
        let mut cfg = Config::default();
        cfg.general.shell = "/bin/sh".into();
        cfg.general.shell_args = vec!["-c".into(), "printf %s \"$COLORTERM\"".into()];
        let mut p = Pane::spawn(1, &cfg, None, None, 40, 4, &[]).unwrap();
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("truecolor")));
    }

    #[test]
    fn a_graphics_query_is_answered_here_and_not_passed_on() {
        // Asks, then prints what came back with the escapes made visible.
        let mut p = pane(
            "printf '\\033_Ga=q,i=31,s=1,v=1,f=24;AAAA\\033\\\\';              head -c 18 | tr -d '\\033\\\\'",
            40,
            6,
        );
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("_Gi=31;OK")));
        assert!(p.take_images().is_empty(), "the query went to the terminal");
    }

    #[test]
    fn a_reset_after_scrolling_does_not_panic() {
        let mut p = pane(
            "seq 1 50; sleep 0.3; printf '\\033c'; echo after''-reset",
            20,
            5,
        );
        assert!(pump_until(&mut p, |p| p.screen().contents().contains("50")));
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("after-reset")));
    }

    #[test]
    fn scrolled_off_never_goes_down_into_the_alternate_screen() {
        let mut p = vt100::Parser::new(4, 10, 100);
        p.process("1\r\n2\r\n3\r\n4\r\n5\r\n6".as_bytes());
        let before = p.screen().scrolled_off();
        assert!(before > 0);
        p.process(b"\x1b[?1049h");
        assert!(p.screen().scrolled_off() >= before);
    }

    #[test]
    fn a_name_the_last_client_did_not_have_is_gone_from_a_new_pane() {
        let mut cfg = Config::default();
        cfg.general.shell = "/bin/sh".into();
        cfg.general.shell_args = vec!["-c".into(), "printf '[%s|%s]' \"$HOME\" \"$A\"".into()];
        let env = [("HOME".into(), None), ("A".into(), Some("b".into()))];
        let mut p = Pane::spawn(1, &cfg, None, None, 40, 4, &env).unwrap();
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("[|b]")));
    }

    #[test]
    fn a_command_pane_keeps_less_from_quitting_on_a_short_file() {
        let mut cfg = Config::default();
        cfg.general.shell = "/bin/sh".into();
        let env = [("LESS".into(), Some("-FRi".into()))];
        let mut p =
            Pane::spawn(1, &cfg, None, Some("printf '[%s]' \"$LESS\""), 40, 4, &env).unwrap();
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("[-FRi -+F]")));
    }

    #[test]
    fn a_manual_name_outlives_the_title_the_program_sets() {
        let mut p = pane("printf '\\033]0;vim\\007'", 40, 10);
        assert!(pump_until(&mut p, |p| p.title() == "vim"));
        p.title_override = Some("logs".into());
        assert_eq!(p.title(), "logs");
    }

    #[test]
    fn osc_title_drops_control_characters() {
        // C0 never survives the OSC parser; a C1 (here U+0085) does.
        let mut p = pane("printf '\\033]0;a\\302\\205b\\007'", 40, 10);
        assert!(pump_until(&mut p, |p| p.title() == "ab"));
    }

    #[test]
    fn a_graphics_sequence_is_captured_at_the_cursor_it_started_on() {
        // "ab" on row 1, then a kitty APC, then "cd" where the APC was: the
        // sequence never reaches vt100, and its cell is where "cd" begins.
        let mut p = pane("printf 'x\\nab\\033_Ga=T;PAYLOAD\\033\\\\cd'", 40, 10);
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("abcd")));
        let imgs = p.take_images();
        assert_eq!(imgs.len(), 1);
        assert_eq!((imgs[0].row, imgs[0].col), (1, 2));
        assert_eq!(imgs[0].bytes, b"\x1b_Ga=T;PAYLOAD\x1b\\");
        // Taking clears them.
        assert!(p.take_images().is_empty());
        // And no part of the payload landed on the screen.
        assert!(!p.screen().contents().contains("PAYLOAD"));
    }

    #[test]
    fn a_kitty_image_sent_then_placed_at_one_cell_keeps_both_parts() {
        let mut p = pane(
            "printf '\\033_Ga=t,i=1;AAAA\\033\\\\\\033_Ga=p,i=1\\033\\\\done'",
            40,
            10,
        );
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("done")));
        let imgs: Vec<_> = p.take_images().into_iter().map(|i| i.bytes).collect();
        assert_eq!(
            imgs,
            [
                &b"\x1b_Ga=t,i=1;AAAA\x1b\\"[..],
                &b"\x1b_Ga=p,i=1\x1b\\"[..]
            ]
        );
    }

    #[test]
    fn a_kitty_image_cut_short_does_not_hide_the_prompt() {
        // ctrl-C on `kitten icat`: the chunk stops half way, and what comes
        // next is not the rest of it but the shell's prompt.
        let mut p = pane(
            "printf '\\033_Ga=T,m=1;AAAA\\033\\\\\\033_Gm=1;BBBB\\033[1mprompt$ '; read x; \
             printf '\\033_Ga=T;CCCC\\033\\\\'; sleep 60",
            40,
            10,
        );
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("prompt$")));
        // Nor does it cost the next image.
        p.send(b"\n");
        assert!(pump_until(&mut p, |p| !p.images.borrow().is_empty()));
        assert_eq!(p.take_images()[0].bytes, b"\x1b_Ga=T;CCCC\x1b\\");
    }

    #[test]
    fn an_animated_kitty_image_shows_its_first_frame() {
        // As `kitten icat` sends a GIF: the image, more frames, then "run".
        let mut p = pane(
            "printf '\\033_Ga=T,i=1;AA\\033\\\\\\033_Ga=f,i=1;BB\\033\\\\\\033_Ga=a,i=1,s=3\\033\\\\done'",
            40,
            10,
        );
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("done")));
        let imgs: Vec<_> = p.take_images().into_iter().map(|i| i.bytes).collect();
        assert_eq!(imgs, [b"\x1b_Ga=T,i=1;AA\x1b\\"]);
    }

    #[test]
    fn hvp_moves_the_cursor_the_way_cup_does() {
        // Upstream vt100 implements only CUP and drops HVP, so mpv's
        // `--vo=tct` frames, which move with `f`, paint as one wrapping stream.
        let mut p = pane("printf '\\033[3;5fX\\033[0;1fY'", 40, 10);
        assert!(pump_until(&mut p, |p| p.screen().contents().contains('X')));
        assert_eq!(p.screen().cell(2, 4).map(|c| c.contents()), Some("X"));
        // A row or column of 0 means 1, same as for CUP.
        assert_eq!(p.screen().cell(0, 0).map(|c| c.contents()), Some("Y"));
    }

    #[test]
    fn zero_size_does_not_underflow() {
        let p = Pane::spawn_cmd(1, sh("exit 0"), 100, 0, 0).unwrap();
        assert_eq!(p.screen().size(), (1, 1));
    }

    #[test]
    fn a_dead_write_side_still_drains_output() {
        let mut p = pane("printf hello", 40, 10);
        // What send() does on a write error; it must not gate the drain.
        p.disconnected = true;
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("hello")));
    }

    #[test]
    fn pending_images_stop_at_the_cap_by_dropping_the_oldest() {
        let mut p = pane(
            "i=0; while [ $i -lt 40 ]; do printf '\\033_Gn=%s;\\033\\\\x' $i; \
             i=$((i+1)); done; printf done",
            40,
            10,
        );
        assert!(pump_until(&mut p, |p| p
            .screen()
            .contents()
            .contains("done")));
        let imgs = p.take_images();
        assert_eq!(imgs.len(), MAX_PENDING_IMAGES);
        assert_eq!(imgs[0].bytes, b"\x1b_Gn=8;\x1b\\");
        assert_eq!(imgs[MAX_PENDING_IMAGES - 1].bytes, b"\x1b_Gn=39;\x1b\\");
    }

    /// Both assertions share one pty on purpose: as two tests they each open
    /// a pty and roughly 30% of macOS runs failed with "failed to openpty".
    /// Do not split them apart again.
    #[test]
    fn kill_reaps_the_child_and_its_group() {
        // First a job as a shell with job control starts it: a process group
        // of its own, so no signal to the shell's group reaches it, and deaf
        // to the SIGHUP the shell passes on to its jobs as it dies.
        // Then the shell ignores SIGHUP (so the kill escalates to SIGKILL,
        // the path that never waits) and leaves a grandchild holding the pty
        // slave.
        let mut p = pane(
            "set -m; (trap '' HUP; exec sleep 31) & echo \"job=$!\"; set +m; \
             trap '' HUP; (sleep 30) & printf 'up'; wait",
            40,
            10,
        );
        assert!(pump_until(&mut p, |p| p.screen().contents().contains("up")));
        let job: libc::pid_t = p
            .screen()
            .contents()
            .split("job=")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .expect("the job's pid");
        // setsid() in the spawn makes the child's pid its process group id.
        let pid = p.child.borrow().process_id().unwrap() as libc::pid_t;
        p.kill();

        let mut st = 0;
        // ECHILD (-1) means already reaped; 0 would mean a live child or a
        // <defunct> one still waiting for someone to collect it.
        assert_eq!(
            unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) },
            -1,
            "child was not reaped"
        );
        // A grandchild that outlives the shell keeps the pty slave open, so the
        // reader thread never sees EOF and its fd leaks for the whole session.
        let deadline = Instant::now() + Duration::from_secs(5);
        while unsafe { libc::killpg(pid, 0) } == 0 {
            assert!(Instant::now() < deadline, "process group survived kill()");
            std::thread::sleep(Duration::from_millis(10));
        }
        while unsafe { libc::kill(job, 0) } == 0 {
            assert!(Instant::now() < deadline, "the job survived kill()");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn kill_reaches_the_jobs_of_an_adopted_pane() {
        // As `ttmux upgrade` does it: the shell, its pty and a job in a
        // process group of its own pass to a server that did not start them.
        let mut old = pane(
            "set -m; (trap '' HUP; exec sleep 32) & echo \"job=$!\"; printf 'up'; wait",
            40,
            10,
        );
        assert!(pump_until(&mut old, |p| p
            .screen()
            .contents()
            .contains("up")));
        let (pid, fd, replay) = old.handover().unwrap();
        let snap = crate::migrate::PaneSnap {
            pid,
            replay,
            cols: 40,
            rows: 10,
            ..Default::default()
        };
        let mut p = Pane::adopt(&snap, fd, 100).unwrap();
        let job: libc::pid_t = p
            .screen()
            .contents()
            .split("job=")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .expect("the job's pid");
        // The old server exits without touching its panes.
        std::mem::forget(old);
        // This process is still the shell's parent, so only reaping it here
        // makes its pid go away, as launchd or init would.
        p.kill();
        unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(job, 0) } == 0 {
            if Instant::now() > deadline {
                unsafe { libc::kill(job, libc::SIGKILL) };
                panic!("the job survived kill()");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn cursor_and_status_queries_are_answered() {
        let mut p = vt100::Parser::new_with_callbacks(10, 20, 0, Sink::default());
        p.process(b"\x1b[3;5H\x1b[6n\x1b[5n\x1b[c\x1b[?6n");
        assert_eq!(p.callbacks().replies, b"\x1b[3;5R\x1b[0n\x1b[?62;22;52c");
    }

    #[test]
    fn a_cursor_waiting_to_wrap_is_reported_in_the_last_column() {
        let mut p = vt100::Parser::new_with_callbacks(4, 5, 0, Sink::default());
        p.process(b"abcde\x1b[6n");
        assert_eq!(p.callbacks().replies, b"\x1b[1;5R");
        // Where the app draws the cursor, too: past the edge it is not drawn.
        assert_eq!(p.screen().cursor_position(), (0, 4));
        p.process(b"f");
        assert_eq!(p.screen().contents(), "abcdef");
    }

    #[test]
    fn modes_vt100_ignores_are_tracked_and_reported() {
        let mut p = vt100::Parser::new_with_callbacks(10, 20, 0, Sink::default());
        p.process(b"\x1b[?1004;2004h\x1b[?1004$p\x1b[?2004$p\x1b[?2026$p\x1b[?7777$p");
        assert!(p.callbacks().focus_events);
        assert_eq!(
            String::from_utf8_lossy(&p.callbacks().replies),
            "\x1b[?1004;1$y\x1b[?2004;1$y\x1b[?2026;2$y\x1b[?7777;0$y"
        );
        p.callbacks_mut().replies.clear();
        p.process(b"\x1b[?1004l\x1b[5 q\x1b[>c\x1b[>q\x1b[18t");
        assert!(!p.callbacks().focus_events);
        assert_eq!(p.callbacks().cursor_shape, 5);
        let r = String::from_utf8_lossy(&p.callbacks().replies).to_string();
        assert!(r.starts_with("\x1b[>1;10;0c\x1bP>|ttmux "), "{r:?}");
        assert!(r.ends_with("\x1b\\\x1b[8;10;20t"), "{r:?}");
    }

    #[test]
    fn kitty_keyboard_stacks_are_per_screen_and_queries_see_them() {
        let mut p = vt100::Parser::new_with_callbacks(10, 20, 0, Sink::default());
        // Push 1, then 31 of which only 1|8 is honoured; query; pop one.
        p.process(b"\x1b[>1u\x1b[>31u\x1b[?u\x1b[<u\x1b[?u");
        assert_eq!(p.callbacks().replies, b"\x1b[?9u\x1b[?1u");
        p.callbacks_mut().replies.clear();
        // The alternate screen starts clean; `=` sets, ORs and clears there.
        p.process(b"\x1b[?1049h\x1b[?u\x1b[=8u\x1b[=1;2u\x1b[=8;3u\x1b[?u");
        assert_eq!(p.callbacks().replies, b"\x1b[?0u\x1b[?1u");
        p.callbacks_mut().replies.clear();
        // Leaving it finds the main screen's stack as it was.
        p.process(b"\x1b[?1049l\x1b[?u\x1b[<5u\x1b[?u\x1b[>4;2m");
        assert_eq!(p.callbacks().replies, b"\x1b[?1u\x1b[?0u");
        assert_eq!(p.callbacks().modify_other_keys, 2);
        p.process(b"\x1b[>4m");
        assert_eq!(p.callbacks().modify_other_keys, 0);
    }

    #[test]
    fn xtgettcap_answers_known_names_and_refuses_the_rest() {
        let mut p = vt100::Parser::new_with_callbacks(10, 20, 0, Sink::default());
        // "Tc", "Co" and "xx", hex encoded.
        p.process(b"\x1bP+q5463;436F;7878\x1b\\");
        assert_eq!(
            String::from_utf8_lossy(&p.callbacks().replies),
            "\x1bP1+r5463\x1b\\\x1bP1+r436F=323536\x1b\\\x1bP0+r7878\x1b\\"
        );
        assert_eq!(termcap("Se"), Some("\\E[2 q"));
    }

    #[test]
    fn an_osc_that_does_not_end_is_dropped() {
        let mut p = vt100::Parser::new_with_callbacks(10, 20, 0, Sink::default());
        p.process(b"\x1b]2;");
        for _ in 0..40 {
            p.process(&[b'A'; 1024 * 1024]);
        }
        p.process(b"\x07shown");
        assert_eq!(p.callbacks().title.len(), 0, "all of it was kept");
        assert_eq!(p.screen().contents(), "shown");
        p.process(b"\x1b]2;next\x07");
        assert_eq!(p.callbacks().title, "next");
        // Nor does a long wait in plain text count towards the limit.
        for _ in 0..20 {
            p.process(&b"\x1b[?25l\x1b[?25h".repeat(90_000));
        }
        p.process(b"\rfine!");
        assert_eq!(p.screen().contents(), "fine!");
    }

    #[test]
    fn theme_queries_answer_from_the_background() {
        assert_eq!(
            theme_of(&Some(("".into(), "rgb:1a1a/1b1b/2626".into()))),
            Some(1)
        );
        assert_eq!(
            theme_of(&Some(("".into(), "rgb:fafa/f8f8/f0f0".into()))),
            Some(2)
        );
        assert_eq!(theme_of(&None), None);
        let mut p = vt100::Parser::new_with_callbacks(10, 20, 0, Sink::default());
        p.process(b"\x1b[?996n");
        assert!(p.callbacks().replies.is_empty(), "unknown until told");
        p.callbacks_mut().colours = Some(("rgb:0/0/0".into(), "rgb:ffff/ffff/ffff".into()));
        p.process(b"\x1b[?996n\x1b[?2031h\x1b[?2031$p");
        assert_eq!(p.callbacks().replies, b"\x1b[?997;2n\x1b[?2031;1$y");
    }

    #[test]
    fn program_status_is_kept_and_probed() {
        let mut p = vt100::Parser::new_with_callbacks(10, 20, 0, Sink::default());
        p.process(b"\x1b]7501;?\x07\x1b]7501;state=working\x1b\\");
        assert_eq!(p.callbacks().replies, b"\x1b]7501;?\x07");
        assert_eq!(
            p.callbacks().reports.state(),
            Some(crate::agent::AgentState::Busy)
        );
        p.process(b"\x1b]133;A\x07");
        assert_eq!(p.callbacks().reports.state(), None);
        p.process(b"\x1b]7501;state=done\x07\x1bc");
        assert_eq!(p.callbacks().reports.state(), None, "RIS clears them");
    }

    #[test]
    fn a_full_reset_puts_back_the_modes_vt100_does_not_keep() {
        let mut p = vt100::Parser::new_with_callbacks(10, 20, 0, Sink::default());
        p.process(b"\x1b]2;t\x07\x1b[?1004;2026;2031h\x1b[5 q\x1b[>1u\x1b[>4;2m\x1bc");
        let s = p.callbacks();
        assert!(!s.focus_events && !s.theme_reports && s.synced.is_none());
        assert_eq!((s.cursor_shape, s.modify_other_keys), (0, 0));
        assert!(s.kitty.iter().all(Vec::is_empty));
        assert_eq!(s.title, "t", "the title survives, as in xterm");
    }

    #[test]
    fn progress_is_kept_apart_from_notifications() {
        let mut p = vt100::Parser::new_with_callbacks(10, 20, 0, Sink::default());
        let now = |p: &vt100::Parser<Sink>| p.callbacks().progress.map(|(p, _)| p);
        p.process(b"\x1b]9;4;1;40\x07");
        let bar = now(&p).expect("a bar");
        assert_eq!(bar.bytes(), b"\x1b]9;4;1;40\x1b\\");
        p.process(b"\x1b]9;4;3\x07");
        assert_eq!(now(&p).unwrap().bytes(), b"\x1b]9;4;3\x1b\\");
        p.process(b"\x1b]9;4;0\x07");
        assert_eq!(now(&p), None);
        p.process(b"\x1b]9;4;3\x07\x1b]133;A\x07");
        assert_eq!(now(&p), None, "a new prompt ends it");
        assert!(p.callbacks().notices.is_empty());
        p.process(b"\x1b]9;hello\x07");
        assert_eq!(p.callbacks().notices, b"\x1b]9;hello\x1b\\");
    }

    #[test]
    fn clipboard_notifications_and_colours_reach_the_right_side() {
        let mut p = vt100::Parser::new_with_callbacks(10, 20, 0, Sink::default());
        p.process(b"\x1b]52;c;aGk=\x07\x1b]777;notify;done;ok\x07\x1b]11;?\x07");
        assert_eq!(p.callbacks().copies, b"\x1b]52;c;aGk=\x1b\\");
        assert_eq!(p.callbacks().notices, b"\x1b]777;notify;done;ok\x1b\\");
        assert!(p.callbacks().replies.is_empty(), "no colours known yet");
        p.callbacks_mut().colours =
            Some(("rgb:ffff/ffff/ffff".into(), "rgb:0000/0000/0000".into()));
        p.process(b"\x1b]11;?\x07\x1b]52;c;?\x07");
        assert_eq!(
            String::from_utf8_lossy(&p.callbacks().replies),
            "\x1b]11;rgb:0000/0000/0000\x07\x1b]52;c;aGk=\x1b\\"
        );
    }
}

// ----------------------------------------------------- handover

/// A pty master that arrived over a socket rather than from `openpty`.
///
/// The pty itself does not care who holds its master: the shell's session and
/// controlling terminal were fixed when it was spawned and are not affected
/// by this end changing hands. All that matters is that *someone* holds the
/// master at every instant, or the kernel hangs the shell up.
#[derive(Debug)]
struct AdoptedMaster {
    fd: OwnedFd,
}

impl MasterPty for AdoptedMaster {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        let ws = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: size.pixel_width,
            ws_ypixel: size.pixel_height,
        };
        if unsafe { libc::ioctl(self.fd.as_raw_fd(), libc::TIOCSWINSZ, &ws) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(self.fd.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(PtySize {
            rows: ws.ws_row,
            cols: ws.ws_col,
            pixel_width: ws.ws_xpixel,
            pixel_height: ws.ws_ypixel,
        })
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
        Ok(Box::new(std::fs::File::from(self.fd.try_clone()?)))
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
        Ok(Box::new(std::fs::File::from(self.fd.try_clone()?)))
    }

    fn process_group_leader(&self) -> Option<libc::pid_t> {
        match unsafe { libc::tcgetpgrp(self.fd.as_raw_fd()) } {
            -1 => None,
            pg => Some(pg),
        }
    }

    fn as_raw_fd(&self) -> Option<RawFd> {
        Some(self.fd.as_raw_fd())
    }

    /// `Pane::kill` finds the pane's background jobs by it.
    fn tty_name(&self) -> Option<PathBuf> {
        pts_name(self.fd.as_raw_fd())
    }
}

/// The path of the slave that belongs to a pty master. Not `ptsname`, which
/// answers in a buffer every thread shares: what is on this tty gets killed.
fn pts_name(master: RawFd) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // The size TIOCPTYGNAME writes, and plenty for `/dev/pts/N`.
    let mut buf = [0 as libc::c_char; 128];
    #[cfg(target_os = "macos")]
    let err = unsafe { libc::ioctl(master, libc::TIOCPTYGNAME.into(), buf.as_mut_ptr()) };
    #[cfg(not(target_os = "macos"))]
    let err = unsafe { libc::ptsname_r(master, buf.as_mut_ptr(), buf.len()) };
    if err != 0 {
        return None;
    }
    let name = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes())))
}

/// A shell this process did not spawn, so `wait` is not available: it is
/// watched with signal 0 instead, and its exit status is unknowable.
#[derive(Debug, Clone)]
struct AdoptedChild {
    pid: libc::pid_t,
    /// Once it is gone the pid must never be signalled again: the kernel is
    /// free to hand that number to somebody else.
    gone: Arc<AtomicBool>,
}

impl AdoptedChild {
    fn alive(&self) -> bool {
        if self.gone.load(Ordering::Relaxed) {
            return false;
        }
        if unsafe { libc::kill(self.pid, 0) } == 0 {
            return true;
        }
        // EPERM means alive but not ours; only ESRCH means gone.
        let gone = std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if gone {
            self.gone.store(true, Ordering::Relaxed);
        }
        !gone
    }
}

impl ChildKiller for AdoptedChild {
    fn kill(&mut self) -> std::io::Result<()> {
        if self.alive() {
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(self.clone())
    }
}

impl Child for AdoptedChild {
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        // An adopted shell is reaped by launchd, not by us, so there is no
        // status to collect: "it ended" is all this can ever say.
        Ok((!self.alive()).then(|| ExitStatus::with_exit_code(0)))
    }

    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        // Bounded: `alive` calls anything but ESRCH alive, so a pid that has
        // been recycled by a process this user cannot signal would otherwise
        // spin here for ever -- inside `Drop`, on the app thread.
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ExitStatus::with_exit_code(0))
    }

    fn process_id(&self) -> Option<u32> {
        // `None` once it is gone, which is what stops `Pane::kill` from
        // signalling a recycled pid.
        self.alive().then_some(self.pid as u32)
    }
}

impl Pane {
    /// Everything the new server needs to keep this pane: the pty master, and
    /// escape codes that rebuild what is on it.
    ///
    /// Takes `&mut self` because draining what has arrived but not yet been
    /// drawn is part of the picture -- the bytes are in this process's
    /// channel, not in the kernel, and would otherwise be lost.
    pub fn handover(&mut self) -> anyhow::Result<(u32, OwnedFd, Vec<u8>)> {
        let pid = self
            .child
            .borrow()
            .process_id()
            .context("pane has no process")?;
        let fd = self.master.as_raw_fd().context("pane has no pty")?;
        // Duplicated before anything is closed, so the master is held by one
        // process or the other without a gap. A gap would hang up the shell.
        // Close-on-exec, or a widget command spawned before this process
        // exits would inherit every pane's master.
        let dup = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }
            .try_clone_to_owned()
            .context("dup pty")?;
        // ponytail: the reader thread here keeps reading until this process
        // exits, so output from this drain to that exit is lost, and a cut
        // can land mid escape sequence. The window is the fd passing plus the
        // new server's parse of the snapshot. Closing it means a shutdown
        // channel per pane.
        //
        // Bounded, not `while self.pump()`: a pane running `yes` is never
        // drained, and looping until it is would hang the app thread.
        for _ in 0..8 {
            if !self.pump() {
                break;
            }
        }
        Ok((pid, dup, self.replay()))
    }

    /// Escape codes that reproduce this pane: scrollback as plain lines, then
    /// the live screen with its colours and modes.
    ///
    /// The scrollback loses its formatting on the way through, which is the
    /// trade for it surviving at all: the alternative is a row-by-row dump of
    /// ten thousand lines of attributes.
    pub(crate) fn replay(&mut self) -> Vec<u8> {
        let mut out: Vec<u8> = vec![];
        let history = self.parser.screen().history();
        for line in &history {
            out.extend_from_slice(line.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        if !history.is_empty() {
            // Those lines land on the screen first and only scroll into the
            // history as more arrive. The cursor is on the last row, so one
            // newline fewer than a screenful pushes the last of them off.
            out.extend(std::iter::repeat_n(b'\n', usize::from(self.rows) - 1));
        }
        // Kitty keyboard flags are a stack per screen: the primary's is
        // pushed before any switch, the alternate's after it.
        let kitty = self.parser.callbacks().kitty.clone();
        for flags in &kitty[0] {
            out.extend_from_slice(format!("\x1b[>{flags}u").as_bytes());
        }
        // A pane in the alternate screen (vim, less, top) must be restored
        // onto the alternate grid, or its next `?1049l` would restore a grid
        // it never left and paint the shell's prompt into the leftovers.
        //
        // ponytail: what the primary grid *showed* underneath is lost, and
        // so are the saved cursor and the charset; carrying them means
        // dumping a second grid and more of vt100's private state.
        let alt = self.parser.screen().alternate_screen();
        if alt {
            out.extend_from_slice(b"\x1b[?1049h");
            for flags in &kitty[1] {
                out.extend_from_slice(format!("\x1b[>{flags}u").as_bytes());
            }
        }
        // The live screen, not whatever is scrolled back to -- or frozen in
        // copy mode -- right now.
        let here = self.parser.screen().scrollback();
        self.parser.screen_mut().set_scrollback(0);
        out.extend_from_slice(&self.parser.screen().state_formatted());
        // A pinned footer (apt's progress bar) is a scroll region. Set after
        // the screen, whose row-to-row newlines would scroll inside it, and
        // then put back the cursor that setting one homes.
        let (top, bottom) = self.parser.screen().scroll_region();
        if (top, bottom) != (0, self.rows - 1) {
            let (row, col) = self.parser.screen().cursor_position();
            out.extend_from_slice(
                format!(
                    "\x1b[{};{}r\x1b[{};{}H",
                    top + 1,
                    bottom + 1,
                    row + 1,
                    col + 1
                )
                .as_bytes(),
            );
        }
        self.parser.screen_mut().set_scrollback(here);
        // What the child negotiated about *input*, which the screen dump does
        // not carry: a program already in one of these modes will never ask
        // again.
        let sink = self.parser.callbacks();
        if sink.modify_other_keys != 0 {
            out.extend_from_slice(format!("\x1b[>4;{}m", sink.modify_other_keys).as_bytes());
        }
        if sink.focus_events {
            out.extend_from_slice(b"\x1b[?1004h");
        }
        if sink.theme_reports {
            out.extend_from_slice(b"\x1b[?2031h");
        }
        if sink.cursor_shape != 0 {
            out.extend_from_slice(format!("\x1b[{} q", sink.cursor_shape).as_bytes());
        }
        if !sink.title.is_empty() {
            out.extend_from_slice(format!("\x1b]2;{}\x07", sink.title).as_bytes());
        }
        out
    }

    /// A pane whose program runs on another host. See [`crate::remote`].
    pub fn remote(
        id: PaneId,
        np: crate::remote::NewPane,
        scrollback: usize,
    ) -> anyhow::Result<Pane> {
        let (cols, rows) = (np.cols.max(1), np.rows.max(1));
        let parser = vt100::Parser::new_with_callbacks(rows, cols, scrollback, Sink::default());
        let remote = np.master.remote().clone();
        let mut pane = Pane::assemble(
            id,
            remote.host.clone(),
            parser,
            Box::new(np.master),
            Box::new(np.child),
        )?;
        pane.remote = Some(remote);
        Ok(pane)
    }

    /// Rebuild a pane around a pty master handed over by another server.
    pub fn adopt(
        snap: &crate::migrate::PaneSnap,
        fd: OwnedFd,
        scrollback: usize,
    ) -> anyhow::Result<Pane> {
        if snap.pid <= 1 {
            anyhow::bail!("pane {} arrived without a pid", snap.id);
        }
        let (cols, rows) = (snap.cols.max(1), snap.rows.max(1));
        let mut parser = vt100::Parser::new_with_callbacks(rows, cols, scrollback, Sink::default());
        parser.process(&snap.replay);
        // The replay is this pane's own past, not new output: anything it
        // emitted -- a title, a clipboard copy, a bell -- has already been
        // acted on once.
        parser.callbacks_mut().copies.clear();
        parser.callbacks_mut().notices.clear();
        parser.callbacks_mut().progress = None;
        let child = AdoptedChild {
            pid: snap.pid as libc::pid_t,
            gone: Arc::new(AtomicBool::new(false)),
        };
        Pane::assemble(
            snap.id,
            snap.name.clone(),
            parser,
            Box::new(AdoptedMaster { fd }),
            Box::new(child),
        )
    }
}
