//! The attached view: a terminal, a socket, and nothing else.
//!
//! The client owns no panes. It ships local events to the server and paints
//! what comes back, so killing it -- or losing the ssh session under it --
//! costs nothing but the view.

use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::style::Print;
use crossterm::terminal;
use crossterm::{execute, queue};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::buffer::Cell;

use crate::config::Config;
use crate::proto::{self, ClientMsg, ServerMsg};

/// Long enough for a just-forked server to have bound its socket, short
/// enough that a genuinely dead session is not a hang. Bounded, not a spin.
const CONNECT_TRIES: u32 = 50;
const CONNECT_WAIT: Duration = Duration::from_millis(20);

// ------------------------------------------------------- terminal guard

/// Saved before raw mode so a signal handler can put the terminal back
/// without calling anything that takes a lock.
static ORIG_TERMIOS: OnceLock<libc::termios> = OnceLock::new();

/// Kitty keyboard flags popped, bracketed paste and focus reports off, default cursor shape, mouse reporting off, alternate screen off, window title back, cursor on
/// -- the same modes `restore` turns off, spelled out so the signal handler
/// can emit them with a bare `write(2)`.
const RESET: &[u8] =
    b"\x1b[<u\x1b[?2004l\x1b[?1004l\x1b[0 q\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1049l\x1b[23;2t\x1b[?25h";

/// A client that exits leaving raw mode on and the alternate screen up hands
/// the user a dead shell, so the teardown hangs off `Drop` and runs on every
/// path out: normal return, `?`, and unwinding panic alike.
struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        restore();
    }
}

fn setup(cfg: &Config) -> Result<()> {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut t) == 0 {
            let _ = ORIG_TERMIOS.set(t);
        }
        // Through a fn pointer, not straight from the fn item: casting the
        // item to an integer is its own clippy lint.
        let handler: extern "C" fn(i32) = on_signal;
        for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
            libc::signal(sig, handler as libc::sighandler_t);
        }
    }
    terminal::enable_raw_mode()?;
    let mut out = io::stdout();
    let entered = (|| -> io::Result<()> {
        // Save the window title, which follows the focused pane from here on.
        execute!(out, Print("\x1b[22;2t"), terminal::EnterAlternateScreen)?;
        // Kitty keyboard disambiguation, so shift+enter and friends arrive
        // distinct and a pane that asks can be told. Ignored where unknown.
        execute!(
            out,
            event::PushKeyboardEnhancementFlags(
                event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            )
        )?;
        if cfg.general.mouse {
            execute!(out, event::EnableMouseCapture)?;
        }
        execute!(out, event::EnableBracketedPaste, event::EnableFocusChange)
    })();
    if entered.is_err() {
        restore();
    }
    Ok(entered?)
}

fn restore() {
    let mut out = io::stdout();
    let _ = execute!(
        out,
        event::PopKeyboardEnhancementFlags,
        event::DisableBracketedPaste,
        event::DisableFocusChange,
        event::DisableMouseCapture,
        crossterm::cursor::SetCursorStyle::DefaultUserShape,
        terminal::LeaveAlternateScreen,
        Print("\x1b[23;2t"),
        Show
    );
    let _ = terminal::disable_raw_mode();
    let _ = out.flush();
}

/// Async-signal-safe teardown: `tcsetattr` and `write` only, then `_exit`.
/// A SIGTERM or a closed ssh session must not leave the terminal in raw mode.
extern "C" fn on_signal(sig: i32) {
    unsafe {
        if let Some(t) = ORIG_TERMIOS.get() {
            libc::tcsetattr(0, libc::TCSANOW, t);
        }
        libc::write(1, RESET.as_ptr().cast(), RESET.len());
        libc::_exit(128 + sig);
    }
}

/// Ask the terminal for its foreground and background (OSC 10 and 11), so a
/// pane asking the same gets a true answer. Neovim picks light or dark from
/// it. The second answer is true for a terminal known to lack the kitty
/// keyboard protocol, and the third is what the user typed meanwhile. DA1 goes
/// last because every terminal answers it: its reply means the others are in or
/// never coming, so nothing arrives late to be read as keys.
// ponytail: asked once per attach; a theme switched mid-session goes stale,
// as it does in tmux.
fn probe_terminal() -> (Option<(String, String)>, bool, Vec<KeyEvent>) {
    let mut out = io::stdout();
    let asked = out
        .write_all(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[?u\x1b[c")
        .and_then(|()| out.flush());
    if asked.is_err() {
        return (None, false, vec![]);
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut got = Vec::new();
    while !da1_answered(&got) {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as i32;
        let mut pfd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        if left == 0 || unsafe { libc::poll(&mut pfd, 1, left) } <= 0 {
            break;
        }
        let mut buf = [0u8; 256];
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
        got.extend_from_slice(&buf[..n as usize]);
    }
    let no_kitty = da1_answered(&got) && !has_kitty(&got);
    (parse_colours(&got), no_kitty, typed(&got))
}

/// The keys among a terminal's replies, named as crossterm names them.
// ponytail: plain keys only; an arrow or a paste in that half second is lost.
fn typed(b: &[u8]) -> Vec<KeyEvent> {
    let s = String::from_utf8_lossy(b);
    let mut chars = s.chars();
    let mut keys = vec![];
    while let Some(c) = chars.next() {
        let ctrl = |base: u8| {
            let c = KeyCode::Char((c as u8 + base) as char);
            KeyEvent::new(c, KeyModifiers::CONTROL)
        };
        keys.push(match c {
            // A reply: OSC up to its BEL or ST, CSI up to its final byte.
            '\x1b' => {
                match chars.next() {
                    Some(']') if chars.find(|c| matches!(c, '\x07' | '\x1b')) == Some('\x1b') => {
                        chars.next();
                    }
                    Some('[') => {
                        chars.find(|c| ('@'..='~').contains(c));
                    }
                    _ => {}
                }
                continue;
            }
            '\r' => KeyCode::Enter.into(),
            '\t' => KeyCode::Tab.into(),
            '\x7f' => KeyCode::Backspace.into(),
            '\0' => ctrl(b' '),
            '\x01'..='\x1a' => ctrl(b'a' - 1),
            '\x1c'..='\x1f' => ctrl(b'4' - 0x1c),
            c => KeyCode::Char(c).into(),
        });
    }
    keys
}

/// Whether a `CSI ? flags u` reply is in there, with the flag `setup` pushed.
fn has_kitty(b: &[u8]) -> bool {
    String::from_utf8_lossy(b)
        .split("\x1b[?")
        .filter_map(|r| r.split_once('u')?.0.parse::<u8>().ok())
        .any(|flags| flags & 1 != 0)
}

/// Without the kitty protocol, ctrl+\, ctrl+], ctrl+^ and ctrl+_ arrive as the
/// bytes 0x1c to 0x1f, and crossterm calls those ctrl+4 to ctrl+7. Here those
/// name tabs, so the keys go up under the names people press them by.
fn name_control_byte(ev: Event) -> Event {
    match ev {
        Event::Key(mut k) if k.modifiers.contains(KeyModifiers::CONTROL) => {
            k.code = match k.code {
                KeyCode::Char('4') => KeyCode::Char('\\'),
                KeyCode::Char('5') => KeyCode::Char(']'),
                KeyCode::Char('6') => KeyCode::Char('^'),
                KeyCode::Char('7') => KeyCode::Char('_'),
                code => code,
            };
            Event::Key(k)
        }
        ev => ev,
    }
}

fn da1_answered(b: &[u8]) -> bool {
    let s = String::from_utf8_lossy(b);
    s.split("\x1b[?").skip(1).any(|r| {
        r.trim_start_matches(|c: char| c.is_ascii_digit() || c == ';')
            .starts_with('c')
    })
}

/// The `rgb:` specs out of a terminal's OSC 10 and 11 replies, BEL or ST ended.
fn parse_colours(b: &[u8]) -> Option<(String, String)> {
    let s = String::from_utf8_lossy(b);
    let spec = |n: u8| {
        let rest = s.split(&format!("\x1b]{n};")).nth(1)?;
        let spec = rest.split(['\x1b', '\x07']).next()?;
        spec.starts_with("rgb:").then(|| spec.to_string())
    };
    Some((spec(10)?, spec(11)?))
}

// -------------------------------------------------------------- attaching

fn connect(path: &Path, tries: u32) -> Result<UnixStream> {
    let mut last = None;
    for _ in 0..tries {
        match UnixStream::connect(path) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
        thread::sleep(CONNECT_WAIT);
    }
    Err(last.unwrap_or_else(|| io::Error::other("no attempt"))).context("connect")
}

/// Attach to `session`, starting a server for it first if `create` is set.
pub fn attach(session: &str, create: bool) -> Result<()> {
    let path = proto::socket_path(session)?;
    let mut sock = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(_) if create => {
            crate::server::spawn(session)?;
            connect(&path, CONNECT_TRIES)?
        }
        Err(e) => {
            return Err(e).with_context(|| format!("no server for session {session:?}"));
        }
    };

    let cfg = Config::load(&crate::config::config_path()).unwrap_or_default();
    setup(&cfg)?;
    let _guard = Guard;
    let (colours, no_kitty, typed) = probe_terminal();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        hook(info);
    }));

    // Only now: nothing hears of a resize until `event::read` is running, and
    // the probe can take half a second.
    let (cols, rows) = terminal::size().context("terminal size")?;
    proto::write_msg(
        &mut sock,
        &ClientMsg::Hello {
            proto: proto::PROTOCOL,
            cols,
            rows,
            term: std::env::var("TERM").unwrap_or_default(),
            colours,
            env: cfg
                .general
                .update_environment
                .iter()
                .filter_map(|k| Some((k.clone(), std::env::var(k).ok()?)))
                .collect(),
        },
    )?;

    let named = move |ev| if no_kitty { name_control_byte(ev) } else { ev };
    for key in typed {
        proto::write_msg(&mut sock, &ClientMsg::Input(named(Event::Key(key))))?;
    }

    // Local events go up on their own thread; this one only paints. The
    // thread dies with the process, which is why it is never joined.
    //
    // `event::read` parses what the terminal sends as keys, mouse and paste.
    // It knows nothing of the *answers* a terminal gives to queries, so an
    // answer that arrives here is read as an Escape key and its letters, and
    // typed into a pane. Anything ttmux passes out to the terminal must
    // therefore be a sequence the terminal never replies to; a query from a
    // pane is answered in ttmux instead. See `graphics::query_reply`.
    let mut up = sock.try_clone()?;
    thread::spawn(move || loop {
        match event::read() {
            Ok(ev) => {
                if proto::write_msg(&mut up, &ClientMsg::Input(named(ev))).is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
    });

    paint_loop(&mut sock)
}

fn paint_loop(sock: &mut UnixStream) -> Result<()> {
    let mut back = CrosstermBackend::new(io::stdout());
    let mut greeted = false;
    loop {
        let Some(msg) = proto::read_msg::<_, ServerMsg>(sock)? else {
            return Ok(());
        };
        match msg {
            ServerMsg::Welcome { proto: v, .. } => {
                if v != proto::PROTOCOL {
                    bail!(
                        "server speaks protocol {v}, this client speaks {}",
                        proto::PROTOCOL
                    );
                }
                greeted = true;
            }
            // Before the greeting too: a version mismatch is said this way.
            ServerMsg::Error(e) => bail!("{e}"),
            _ if !greeted => bail!("server did not say hello"),
            ServerMsg::Draw(cells) => {
                let cells: Vec<(u16, u16, Cell)> = cells
                    .into_iter()
                    .map(|c| {
                        let mut cell = Cell::EMPTY;
                        cell.set_symbol(&c.symbol).set_style(c.style);
                        (c.x, c.y, cell)
                    })
                    .collect();
                back.draw(cells.iter().map(|(x, y, c)| (*x, *y, c)))?;
                paint_underlines(&mut io::stdout(), &cells)?;
                Backend::flush(&mut back)?;
            }
            // Only ever sent to another server, mid-handover or to a mirror.
            ServerMsg::Handover(_) | ServerMsg::Tree(_) | ServerMsg::PaneOutput { .. } => {}
            ServerMsg::Clear => back.clear()?,
            ServerMsg::Cursor(pos) => {
                let mut out = io::stdout();
                match pos {
                    Some((x, y)) => queue!(out, MoveTo(x, y), Show)?,
                    None => queue!(out, Hide)?,
                }
                out.flush()?;
            }
            // Verbatim, after the frame and at the cursor the server left:
            // inline images are placed by the terminal, not by the cell grid.
            ServerMsg::Passthrough(bytes) => {
                let mut out = io::stdout();
                out.write_all(&bytes)?;
                out.flush()?;
            }
            ServerMsg::Bye(_) => return Ok(()),
            // Only a one-shot command connection gets one of these, and it
            // never runs the paint loop.
            ServerMsg::Reply { .. } => {}
        }
    }
}

/// Repaint the cells whose underline ratatui cannot express (curly, double,
/// dotted, dashed) over what the backend just drew as a plain underline.
/// Neovim and helix mark diagnostics this way.
// ponytail: only the client does this; `--no-daemon` shows a plain underline.
fn paint_underlines(out: &mut impl Write, cells: &[(u16, u16, Cell)]) -> io::Result<()> {
    use crossterm::style::{Attribute, PrintStyledContent, StyledContent};
    use ratatui::backend::IntoCrossterm;
    for (x, y, cell) in cells {
        let Some(n) = crate::render::underline_style(cell.modifier) else {
            continue;
        };
        let mut style = ratatui::style::Style::new()
            .fg(cell.fg)
            .bg(cell.bg)
            .underline_color(cell.underline_color)
            .add_modifier(cell.modifier)
            .into_crossterm();
        style.attributes.set(match n {
            2 => Attribute::DoubleUnderlined,
            3 => Attribute::Undercurled,
            4 => Attribute::Underdotted,
            _ => Attribute::Underdashed,
        });
        queue!(
            out,
            MoveTo(*x, *y),
            PrintStyledContent(StyledContent::new(style, cell.symbol()))
        )?;
    }
    Ok(())
}

/// Run one scripting command against `session` and hand back the exit status
/// and what to print.
pub fn command(session: &str, argv: &[String]) -> Result<(u8, String)> {
    // The pane this shell runs in, so a script acts on itself by default, the
    // way tmux reads $TMUX_PANE. Outside ttmux there is none.
    let pane = std::env::var("TTMUX_PANE")
        .ok()
        .and_then(|p| p.parse().ok());
    let path = proto::socket_path(session)?;
    // Another session has its own pane with that number. `TTMUX` is the
    // socket of the session the shell is in, or no path without a server.
    let elsewhere = std::env::var_os("TTMUX")
        .map(std::path::PathBuf::from)
        .is_some_and(|inside| inside.is_absolute() && inside != path);
    let pane = pane.filter(|_| !elsewhere);
    // No session is its own exit code: a script can tell "nothing running"
    // from "the command failed" without reading the message.
    let Ok(mut sock) = UnixStream::connect(&path) else {
        return Ok((
            crate::script::EXIT_NO_SESSION,
            format!("no server for session {session:?}"),
        ));
    };
    proto::write_msg(
        &mut sock,
        &ClientMsg::Command {
            argv: argv.to_vec(),
            pane,
        },
    )?;
    let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
    match proto::read_msg::<_, ServerMsg>(&mut sock)? {
        Some(ServerMsg::Reply { code, text }) => Ok((code, text)),
        Some(ServerMsg::Error(e)) => Ok((crate::script::EXIT_ERROR, e)),
        _ => bail!("session {session:?} did not answer"),
    }
}

/// Ask the server for `session` to shut down, and wait until it has.
pub fn kill(session: &str) -> Result<()> {
    let path = proto::socket_path(session)?;
    let mut sock =
        UnixStream::connect(&path).with_context(|| format!("no server for session {session:?}"))?;
    proto::write_msg(&mut sock, &ClientMsg::KillServer)?;
    // The server closes the socket on its way out, so EOF means "gone" and
    // `kill-session` is honest about having finished.
    let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
    while let Ok(Some(_)) = proto::read_msg::<_, ServerMsg>(&mut sock) {}
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_that_turns_the_client_away_gets_to_say_why() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        // How a server answers the hello of another protocol version.
        let why = "client speaks protocol 1, this server speaks 2";
        proto::write_msg(&mut server, &ServerMsg::Error(why.into())).unwrap();
        assert_eq!(paint_loop(&mut client).unwrap_err().to_string(), why);
    }

    #[test]
    fn colour_replies_are_read_either_way_they_end() {
        let reply = b"\x1b]10;rgb:c0c0/caca/f5f5\x07\x1b]11;rgb:1a1a/1b1b/2626\x1b\\\x1b[?62;22c";
        assert!(da1_answered(reply));
        assert!(!da1_answered(&reply[..reply.len() - 1]));
        assert_eq!(
            parse_colours(reply),
            Some(("rgb:c0c0/caca/f5f5".into(), "rgb:1a1a/1b1b/2626".into()))
        );
        assert_eq!(
            parse_colours(b"\x1b[?62;22c"),
            None,
            "a terminal that did not say"
        );
    }
}
