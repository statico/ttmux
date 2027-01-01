//! The application: terminal setup, the event loop, and action dispatch.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc::{SyncSender, TrySendError};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use crossterm::{cursor::MoveTo, execute, queue, style::Print, terminal};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::buffer::Buffer;
use ratatui::layout::Position;
use ratatui::style::{Color, Modifier, Style};
use ratatui::Terminal;

use std::os::fd::OwnedFd;

use crate::action::{Action, Dir, ALL_ACTIONS};
use crate::agent::{AgentState, Watcher};
use crate::cmdline::{CmdLine, Outcome as CmdOutcome};
use crate::config::{Bar, BorderStyle, Config};
use crate::graphics::{self, Image};
use crate::input::{encode_key, encode_mouse, Keys, Resolution};
use crate::layout::{Layout, Mode, PaneId, Preset, Rect};
use crate::line_edit::LineEdit;
use crate::migrate::{PaneSnap, Snapshot, TabSnap};
use crate::proto::{ServerMsg, Tree};
use crate::pty::{Pane, Progress};
use crate::remote::{Link, LinkEvent};
use crate::render;
use crate::script::{Cmd, Win};
use crate::settings_ui::{Outcome, Settings};
use crate::status;
use crate::widget;

/// How long a transient status message stays up.
const MESSAGE_TTL: Duration = Duration::from_secs(4);
/// Event-loop tick while something is happening. The loop cannot wait on the
/// terminal and on the panes at once, so this bounds how long a keystroke and
/// the program's answer to it each sit unnoticed.
const TICK_BUSY: Duration = Duration::from_millis(1);
/// The tick once everything has been quiet, where a wakeup is only battery.
const TICK_IDLE: Duration = Duration::from_millis(16);
/// How long after the last keystroke or byte the loop stays on the fast tick.
const BUSY_FOR: Duration = Duration::from_millis(400);
/// How often a copy-mode drag held past a pane's edge scrolls a line, tmux's
/// rate.
const DRAG_SCROLL_EVERY: Duration = Duration::from_millis(50);
/// The longest time between the two presses of a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// How often to repeat the progress bar that is showing.
const PROGRESS_AGAIN: Duration = Duration::from_secs(5);
/// The least time between two agent bells passed to the outer terminal.
const RING_GAP: Duration = Duration::from_secs(3);

/// How long each frame of a busy tab's spinner stays up.
const SPIN_FRAME: Duration = Duration::from_millis(100);
/// How often the starfield bar effect repaints its twinkle.
const STAR_FRAME: Duration = Duration::from_millis(150);

/// One scripted command waiting for the app thread, with the channel its
/// answer goes back on.
pub struct ScriptJob {
    pub cmd: Cmd,
    /// The pane the script was run from, if any. A command with no target
    /// acts on it rather than on the focused pane.
    pub caller: Option<PaneId>,
    pub reply: std::sync::mpsc::SyncSender<Result<String, String>>,
}

/// Where a running `App` gets its input and where out-of-band bytes go.
pub trait Host {
    /// Wait up to `timeout` for one event. `Ok(None)` means the timeout
    /// elapsed; `Err` means the source is gone and the loop should end.
    fn poll(&mut self, timeout: Duration) -> Result<Option<Event>>;
    /// Bytes for the attached terminal verbatim -- inline-image replays and
    /// the bell. These cannot go through the cell buffer.
    fn passthrough(&mut self, bytes: &[u8]) -> Result<()>;
    /// Scripted commands that have arrived since the last call. Only the
    /// session server has a socket for them, so the default is none.
    fn commands(&mut self) -> Vec<ScriptJob> {
        Vec::new()
    }
    /// The outer terminal's (foreground, background) as `rgb:` specs, when a
    /// client newly reported them.
    fn colours(&mut self) -> Option<(String, String)> {
        None
    }
    /// Environment a client newly brought with it, for panes spawned from
    /// here on. See `general.update_environment`.
    fn env(&mut self) -> Option<Vec<(String, String)>> {
        None
    }
    /// Requests to hand this session to another server, each wanting one
    /// snapshot and the panes' ptys. See [`crate::migrate`].
    fn handovers(&mut self) -> Vec<Handover> {
        Vec::new()
    }
    /// Sessions on other hosts mirroring this one. See [`crate::remote`].
    fn mirrors(&mut self) -> Vec<MirrorEvent> {
        Vec::new()
    }
}

/// What `ttmux proxy` on behalf of another host's session asks of this one.
pub enum MirrorEvent {
    Open(u64, SyncSender<ServerMsg>),
    Close(u64),
    Input(PaneId, Vec<u8>),
    Resize(PaneId, u16, u16),
}

/// Another host's session showing this one's panes.
struct Mirror {
    id: u64,
    tx: SyncSender<ServerMsg>,
    /// The tree it was last sent, and the panes it has had a replay of.
    tree: Tree,
    sent: HashSet<PaneId>,
}

/// One mirror's share of a pass: new output, then a new tree if the tabs
/// changed, then a replay of each pane it has not seen.
fn feed(
    m: &mut Mirror,
    tree: &Tree,
    out: &[(PaneId, Vec<u8>)],
    replays: &HashMap<PaneId, Vec<u8>>,
) -> Result<(), TrySendError<ServerMsg>> {
    for (id, bytes) in out {
        if m.sent.contains(id) {
            m.tx.try_send(ServerMsg::PaneOutput {
                pane: *id,
                bytes: bytes.clone(),
            })?;
        }
    }
    if m.tree != *tree {
        m.tx.try_send(ServerMsg::Tree(tree.clone()))?;
        m.tree = tree.clone();
        m.sent
            .retain(|id| tree.iter().any(|(_, ps)| ps.iter().any(|p| p.0 == *id)));
    }
    for (id, bytes) in replays {
        if !m.sent.contains(id) {
            m.tx.try_send(ServerMsg::PaneOutput {
                pane: *id,
                bytes: bytes.clone(),
            })?;
            m.sent.insert(*id);
        }
    }
    Ok(())
}

/// One `ttmux upgrade` waiting for the session to be packed up.
pub struct Handover {
    pub reply: std::sync::mpsc::SyncSender<Result<(Snapshot, Vec<OwnedFd>), String>>,
}

/// The local terminal: crossterm's event queue and this process's stdout.
pub struct LocalHost;

impl Host for LocalHost {
    fn poll(&mut self, timeout: Duration) -> Result<Option<Event>> {
        if event::poll(timeout)? {
            Ok(Some(event::read()?))
        } else {
            Ok(None)
        }
    }

    fn passthrough(&mut self, bytes: &[u8]) -> Result<()> {
        let mut out = io::stdout();
        out.write_all(bytes)?;
        out.flush()?;
        Ok(())
    }
}

/// Why `main_loop` returned. The driver decides what that costs the session:
/// `Quit` ends it and kills every pane; `Detached` leaves the panes running
/// and only drops this view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Quit,
    Detached,
}

// ------------------------------------------------------------------ state

struct Slot {
    pane: Pane,
    watcher: Watcher,
    state: AgentState,
    /// Graphics the pane has emitted. A program draws an image once, so ttmux
    /// has to keep the sequence and re-emit it every frame.
    images: Vec<Image>,
}

struct Tab {
    name: String,
    layout: Layout,
    focus: PaneId,
    /// The pane focused before `focus`, for `last-pane` and for directional
    /// moves to come back the way they went.
    last: Option<PaneId>,
    /// Set when the user has renamed it, so it stops tracking the pane title.
    renamed: bool,
}

/// One line of the `choose-pane` list. A tab with one pane is one row that
/// names the pane; a split tab gets a row of its own, then one per pane.
#[derive(Debug, Clone)]
struct SwitchRow {
    tab: usize,
    pane: Option<PaneId>,
    /// What is drawn.
    text: String,
    /// What the query matches: the text, plus the tab's name for a pane row.
    find: String,
}

enum Overlay {
    None,
    Help {
        scroll: usize,
    },
    Settings(Settings),
    Palette {
        query: LineEdit,
        sel: usize,
    },
    /// `choose-pane`: every tab and pane, taken when it opened.
    Switch {
        query: LineEdit,
        sel: usize,
        rows: Vec<SwitchRow>,
    },
    Prompt {
        label: String,
        input: LineEdit,
        target: Rename,
    },
    Welcome(crate::onboarding::Welcome),
    Command(CmdLine),
}

/// Pretty JSON with a trailing newline, so a script can pipe it straight
/// into `jq` and a human reading it gets a line break.
/// One `-F` line per row.
fn formatted(format: &str, rows: &[serde_json::Value]) -> String {
    rows.iter()
        .map(|r| crate::script::format_row(format, r) + "\n")
        .collect()
}

/// Ask securityd for a login-keychain item that does not exist. "Not found"
/// means the keychain was reachable, which is the question; -25308 means it
/// refused to unlock because this audit session cannot prompt.
fn keychain_probe() -> String {
    // With a deadline: if the keychain is locked *and* macOS can prompt,
    // `security` waits for a human, and this runs on the app thread.
    let mut child = match std::process::Command::new("security")
        .args(["find-generic-password", "-l", "__ttmux_probe__"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return format!("could not run `security`: {e}"),
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while let Ok(None) = child.try_wait() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return "no answer in 3s: securityd is waiting on something".into();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let Ok(out) = child.wait_with_output() else {
        return "could not read `security`".into();
    };
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("-25308") || err.contains("interaction is not allowed") {
        "REFUSED (errSecInteractionNotAllowed): this session cannot unlock the login keychain"
            .into()
    } else {
        "reachable".into()
    }
}

fn json_line(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default() + "\n"
}

/// The TOML value a `set-option` argument means, for an option that is not
/// text. A shell has only strings, so the type comes from what the word looks
/// like.
fn parse_scalar(word: &str) -> toml::Value {
    if let Ok(b) = word.parse::<bool>() {
        return toml::Value::Boolean(b);
    }
    if let Ok(i) = word.parse::<i64>() {
        return toml::Value::Integer(i);
    }
    if let Ok(f) = word.parse::<f64>() {
        return toml::Value::Float(f);
    }
    toml::Value::String(word.to_string())
}

/// tmux's copy mode on one pane. Lines count from the first row the pane ever
/// scrolled off, so output arriving underneath leaves a position on its text.
/// `Pane::frozen` holds the view there to match.
struct Copy {
    pane: PaneId,
    cursor: (isize, u16),
    /// Where the selection began; `None` until one is started.
    anchor: Option<(isize, u16)>,
    /// Begun by a drag, so letting go copies and leaves.
    mouse: bool,
    /// Where a drag pointer is held above or below the pane, and when the
    /// view last stepped toward it. The view keeps scrolling while it stays
    /// there, as tmux does, though the terminal sends nothing more.
    edge: Option<(u16, u16, Instant)>,
}

/// Where a pane dragged onto the status bar would go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabDrop {
    /// Into this tab, next to its focused pane.
    Into(usize),
    /// Into a new tab of its own, at this position.
    New(usize),
}

/// What a rename prompt is about to name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rename {
    /// The tab holding this pane: its number can change under the prompt.
    Tab(PaneId),
    Pane(PaneId),
    /// Not a rename: the number of the tab to move this pane into. It shares
    /// the prompt because the prompt is just "ask for one line".
    JoinTo(PaneId),
    /// Not a rename either: a host to show the panes of. See `connect`.
    Connect,
}

pub struct App {
    cfg: Config,
    cfg_path: PathBuf,
    /// The pane the running scripted command came from, for the length of
    /// that command. See [`App::script_from`].
    caller: Option<PaneId>,
    widgets: widget::Runner,
    keys: Keys,
    tabs: Vec<Tab>,
    tab: usize,
    /// Where `last-tab` goes back to, tmux's `last-window`.
    last_tab: Option<usize>,
    slots: HashMap<PaneId, Slot>,
    next_id: PaneId,
    overlay: Overlay,
    /// Lines run on the `:` line, oldest first, so Up recalls across opens.
    cmd_history: Vec<String>,
    message: Option<(String, Instant)>,
    /// Hitboxes published by the last status draw, for mouse clicks. Both
    /// rows can list tabs, so the row is part of the box.
    tab_hits: Vec<(usize, u16, std::ops::Range<u16>)>,
    /// The tab held down by the mouse, which a drag moves along the bar.
    tab_grab: Option<usize>,
    /// Hitboxes of the pane titles in the last frame.
    title_hits: Vec<(PaneId, u16, std::ops::Range<u16>)>,
    /// The title or tab last pressed, for a second press to rename.
    title_click: Option<(Rename, Instant)>,
    area: Rect,
    session: String,
    /// Whether the last frame emitted any graphics, so a frame with none
    /// still issues one delete pass to wipe what the last one placed.
    drew_graphics: bool,
    /// The cursor shape last sent to the outer terminal.
    cursor_shape: u16,
    /// The window title last sent to the outer terminal.
    host_title: Option<String>,
    /// Whether the terminals attached now were last told to report the mouse.
    mouse: bool,
    /// The pane last told it has focus, `None` while the outer terminal is
    /// in the background.
    focus_told: Option<PaneId>,
    /// Whether the outer terminal window has focus.
    host_focused: bool,
    /// The outer terminal's colours, for panes that ask with OSC 10 and 11.
    colours: Option<(String, String)>,
    /// Environment from the client that attached most recently, applied to
    /// every pane spawned after it. A server outlives the terminal that
    /// started it, and `SSH_AUTH_SOCK` does not survive that. `None` is a
    /// name that client did not have, so a pane must not have it either.
    env: Vec<(String, Option<String>)>,
    /// The macOS identity warning is shown once, not every attach.
    warned_mac: bool,
    copy: Option<Copy>,
    /// What copy mode last copied, for `paste-buffer`.
    paste_buffer: String,
    /// When an agent last rang the outer terminal's bell.
    last_ring: Option<Instant>,
    /// The progress bar the outer terminal was last told to show, and when.
    progress: Option<(Progress, Instant)>,
    /// Sessions on other hosts showing this one, and the panes they have
    /// sized: those follow the mirror, not this session's layout.
    mirrors: Vec<Mirror>,
    pinned: HashSet<PaneId>,
    /// Hosts whose panes are shown here, each with its pane ids there
    /// mapped to the ones here.
    links: Vec<(Link, HashMap<PaneId, PaneId>)>,
    /// Set by the `quit` action: tear the session down, panes included.
    pub quit: bool,
    /// Set by the `detach` action: end this view only, panes keep running.
    pub detached: bool,
}

// ------------------------------------------------------------------ entry

pub fn run() -> Result<()> {
    let path = crate::config::config_path();
    let loaded = Config::load(&path);
    let cfg = loaded.unwrap_or_else(|e| {
        eprintln!("ttmux: {}: {e}; using defaults", path.display());
        Config::default()
    });

    let mut term = setup(&cfg)?;
    // Always restore the terminal, even on a panic, or the user is left with a
    // dead raw-mode shell.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore();
        hook(info);
    }));

    let result = (|| {
        let size = term.size()?;
        let mut app = App::new(cfg, path, Rect::new(0, 0, size.width, size.height))?;
        app.main_loop(&mut term, &mut LocalHost)?;
        Ok(())
    })();
    restore()?;
    result
}

fn setup(cfg: &Config) -> Result<Terminal<CrosstermBackend<io::Stdout>>> {
    terminal::enable_raw_mode()?;
    enter(cfg).inspect_err(|_| {
        let _ = restore();
    })
}

fn enter(cfg: &Config) -> Result<Terminal<CrosstermBackend<io::Stdout>>> {
    let mut out = io::stdout();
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
    execute!(out, event::EnableBracketedPaste, event::EnableFocusChange)?;
    Ok(Terminal::new(CrosstermBackend::new(out))?)
}

fn restore() -> Result<()> {
    let mut out = io::stdout();
    let _ = execute!(
        out,
        event::PopKeyboardEnhancementFlags,
        event::DisableBracketedPaste,
        event::DisableFocusChange,
        event::DisableMouseCapture,
        crossterm::cursor::SetCursorStyle::DefaultUserShape,
        terminal::LeaveAlternateScreen,
        Print("\x1b[23;2t")
    );
    terminal::disable_raw_mode()?;
    let _ = out.flush();
    Ok(())
}

// ------------------------------------------------------------------- app

impl App {
    pub fn new(cfg: Config, cfg_path: PathBuf, area: Rect) -> Result<App> {
        // No config file means nobody has chosen a keymap yet, so offer the
        // choice before the first keystroke lands on a default they did not
        // pick. Answering it writes the file, which is what retires this.
        let first_run = !cfg_path.exists();
        let mut app = App::empty(cfg, cfg_path, area);
        app.new_tab(None)?;
        if first_run {
            app.overlay = Overlay::Welcome(crate::onboarding::Welcome::new());
        }
        Ok(app)
    }

    /// An app with no tabs and no panes: what `new` and what a handover both
    /// start from.
    fn empty(cfg: Config, cfg_path: PathBuf, area: Rect) -> App {
        crate::DEBUG.store(cfg.general.debug, std::sync::atomic::Ordering::Relaxed);
        let keys = Keys::new(&cfg);
        let mut app = App {
            keys,
            widgets: widget::Runner::default(),
            mouse: cfg.general.mouse,
            cfg,
            cfg_path,
            tabs: vec![],
            tab: 0,
            last_tab: None,
            slots: HashMap::new(),
            next_id: 1,
            overlay: Overlay::None,
            cmd_history: vec![],
            message: None,
            tab_hits: vec![],
            tab_grab: None,
            title_hits: vec![],
            title_click: None,
            area,
            session: std::env::var("TTMUX_SESSION").unwrap_or_else(|_| "main".into()),
            caller: None,
            drew_graphics: false,
            cursor_shape: 0,
            host_title: None,
            focus_told: None,
            host_focused: true,
            colours: None,
            env: vec![],
            warned_mac: false,
            copy: None,
            paste_buffer: String::new(),
            last_ring: None,
            progress: None,
            mirrors: vec![],
            pinned: HashSet::new(),
            links: vec![],
            quit: false,
            detached: false,
        };
        // Not just on reload: a widget that is in the config at startup has
        // to run too.
        app.widgets.reload(&app.cfg.status.widgets);
        app.note_bad_key();
        app
    }

    // ---------------------------------------------------------- geometry

    /// The rect panes live in: everything the status rows do not take.
    fn body(&self) -> Rect {
        let a = self.area;
        let top = self.header_rect().is_some() as u16;
        let bottom = self.footer_rect().is_some() as u16;
        Rect::new(a.x, a.y + top, a.w, a.h - top - bottom)
    }

    /// The two status rows, either, both or neither.
    ///
    /// A row is only given away if a pane still has a line to live on, so a
    /// two-row terminal keeps its pane instead of becoming all status bar.
    fn header_rect(&self) -> Option<Rect> {
        let a = self.area;
        (self.cfg.status.header.enabled && a.h >= 2).then(|| Rect::new(a.x, a.y, a.w, 1))
    }

    fn footer_rect(&self) -> Option<Rect> {
        let a = self.area;
        let room = if self.cfg.status.header.enabled { 3 } else { 2 };
        (self.cfg.status.footer.enabled && a.h >= room)
            .then(|| Rect::new(a.x, a.y + a.h - 1, a.w, 1))
    }

    /// Each enabled row with the widget list it draws, top first.
    fn status_rows(&self) -> Vec<(Rect, &Bar)> {
        [
            self.header_rect().map(|r| (r, &self.cfg.status.header)),
            self.footer_rect().map(|r| (r, &self.cfg.status.footer)),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// A pane's tile split into the rect the border is drawn on and the rect
    /// its screen is drawn in. `inner` is also what the pty is sized to, so
    /// these must come from one place or the content is clipped and the mouse
    /// coordinates are off.
    fn frame(&self, id: PaneId, outer: Rect) -> (Rect, Rect) {
        (outer.shrink(self.cfg.appearance.gap), self.inner(id, outer))
    }

    /// The drawable interior of a pane: outer rect minus gap and border.
    fn inner(&self, id: PaneId, outer: Rect) -> Rect {
        let outer = outer.shrink(self.cfg.appearance.gap);
        match self.cfg.appearance.border_style {
            BorderStyle::None => outer,
            // A divider costs the pane only the sides it draws one on, so a
            // pane against the edge of the screen keeps those rows.
            BorderStyle::Divider if !self.tabs[self.tab].layout.is_floating(id) => {
                let (left, top) = self.divider_sides(outer);
                Rect::new(
                    outer.x + left as u16,
                    outer.y + top as u16,
                    outer.w.saturating_sub(left as u16),
                    outer.h.saturating_sub(top as u16),
                )
            }
            _ => outer.shrink(1),
        }
    }

    /// Which sides of a pane face another pane rather than the edge of the
    /// tab, and so carry its share of the dividers.
    fn divider_sides(&self, outer: Rect) -> (bool, bool) {
        let area = self.tabs[self.tab].layout.area();
        (outer.x > area.x, outer.y > area.y)
    }

    /// Focus a pane in the current tab. A zoomed pane hides every other pane,
    /// so moving focus off it must unzoom, or keystrokes go to something the
    /// user cannot see.
    fn set_focus(&mut self, id: PaneId) {
        let t = self.tab_mut();
        if t.focus != id {
            t.last = Some(t.focus);
        }
        t.focus = id;
        if t.layout.zoomed.is_some_and(|z| z != id) {
            t.layout.set_zoom(None);
            self.sync_sizes();
        }
    }

    /// Send focus-out and focus-in to the panes that asked (DECSET 1004)
    /// whenever the pane with focus changes, whatever changed it: a key, a
    /// click, a script, a closed pane or the outer window losing focus.
    fn tell_focus(&mut self) {
        let now = (self.host_focused && !self.tabs.is_empty()).then(|| self.focus());
        if now == self.focus_told {
            return;
        }
        for (id, focused) in [(self.focus_told, false), (now, true)] {
            if let Some(s) = id.and_then(|id| self.slots.get_mut(&id)) {
                s.pane.focus_changed(focused);
            }
        }
        self.focus_told = now;
    }

    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.tab]
    }

    fn focus(&self) -> PaneId {
        self.tabs[self.tab].focus
    }

    /// Push the current geometry down to the ptys. Cheap no-op when unchanged.
    fn sync_sizes(&mut self) {
        let geo = self.tabs[self.tab].layout.geometry();
        for (id, outer) in geo {
            if self.pinned.contains(&id) {
                continue;
            }
            let r = self.inner(id, outer);
            if let Some(slot) = self.slots.get_mut(&id) {
                let (cols, rows) = (r.w.max(1), r.h.max(1));
                if slot.pane.cols != cols || slot.pane.rows != rows {
                    let copy = self.copy.as_mut().filter(|c| c.pane == id);
                    let mut points = vec![];
                    if let Some(c) = &copy {
                        points.push(c.cursor);
                        points.extend(c.anchor);
                    }
                    let rewrap = self.cfg.general.rewrap_prompt;
                    slot.pane.resize(cols, rows, rewrap, &mut points);
                    // Reflow moves every line, so the cells the standing
                    // images were captured at no longer mean anything.
                    slot.images.clear();
                    if let Some(c) = copy {
                        let base = slot.pane.scrolled_off() as isize;
                        let line = slot.pane.show_line(points[0].0 - base);
                        c.cursor = (base + line, points[0].1);
                        c.anchor = points.get(1).copied();
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------- panes

    /// Start pane `id`, already placed in this tab's layout, at the size it
    /// shows at: a program that lays out once, like `glow`, never sees a
    /// resize.
    fn spawn_pane(
        &mut self,
        id: PaneId,
        cwd: Option<PathBuf>,
        command: Option<&str>,
    ) -> Result<()> {
        let r = self.tabs[self.tab]
            .layout
            .rect_of(id)
            .map_or(Rect::new(0, 0, 80, 24), |o| self.inner(id, o));
        let pane = self.start_pane(id, cwd, command, r.w.max(1), r.h.max(1))?;
        self.slots.insert(
            id,
            Slot {
                pane,
                watcher: Watcher::new(),
                state: AgentState::Idle,
                images: vec![],
            },
        );
        Ok(())
    }

    fn start_pane(
        &self,
        id: PaneId,
        cwd: Option<PathBuf>,
        command: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<Pane> {
        let mut pane = Pane::spawn(id, &self.cfg, cwd, command, cols, rows, &self.env)?;
        pane.set_colours(self.colours.clone());
        Ok(pane)
    }

    /// Start a pane's program again in the same place, as tmux's
    /// `respawn-pane`: the id, the tile and the @options stay.
    fn respawn_pane(&mut self, id: PaneId, kill: bool, command: Option<String>) -> Result<()> {
        let old = &self.slots.get(&id).context("no such pane")?.pane;
        if !kill && !old.is_dead() {
            bail!("%{id} is still running; -k kills it first");
        }
        let cwd = old.start_dir.clone().or_else(|| old.cwd());
        let command = command.or_else(|| old.start_command.clone());
        let mut pane = self.start_pane(id, cwd, command.as_deref(), old.cols, old.rows)?;
        let slot = self.slots.get_mut(&id).context("no such pane")?;
        pane.options = std::mem::take(&mut slot.pane.options);
        pane.title_override = slot.pane.title_override.take();
        // Dropping the old pane kills what is left of it.
        *slot = Slot {
            pane,
            watcher: Watcher::new(),
            state: AgentState::Idle,
            images: vec![],
        };
        Ok(())
    }

    // ---------------------------------------------------------- handover

    /// Pack this session up for another server: see [`crate::migrate`].
    ///
    /// Nothing is changed here. If the handover falls through, this app keeps
    /// running with every pane exactly as it was; the duplicated descriptors
    /// are simply dropped.
    pub fn handover(&mut self) -> Result<(Snapshot, Vec<OwnedFd>)> {
        let mut panes = vec![];
        let mut fds = vec![];
        let ids: Vec<PaneId> = self.slots.keys().copied().collect();
        for id in ids {
            let Some(slot) = self.slots.get_mut(&id) else {
                continue;
            };
            // A pane whose shell has already gone has nothing to hand over.
            // Leaving it out of the snapshot is enough: the new server prunes
            // any layout entry with no pane behind it. Its pid is no use
            // either -- the kernel is free to hand that number to someone
            // else the moment it is reaped.
            // ponytail: a remote pane has no pty to pass on; the new server
            // connects to its host again, and its tab comes back at the end
            // of the list. Pass the tab's place on if that order matters.
            if slot.pane.is_dead() || slot.pane.remote.is_some() {
                continue;
            }
            // Any other failure ends the handover. Dropping the pane from the
            // snapshot would leave its shell with no master at all once this
            // server exits, which is a hangup and a lost job.
            let (pid, fd, replay) = slot
                .pane
                .handover()
                .with_context(|| format!("packing pane {id}"))?;
            panes.push(PaneSnap {
                id,
                pid,
                cols: slot.pane.cols,
                rows: slot.pane.rows,
                name: slot.pane.program().to_string(),
                title_override: slot.pane.title_override.clone(),
                options: slot.pane.options.clone(),
                start_dir: slot.pane.start_dir.clone(),
                start_command: slot.pane.start_command.clone(),
                replay,
            });
            fds.push(fd);
        }
        let tabs = self
            .tabs
            .iter()
            .map(|t| TabSnap {
                name: t.name.clone(),
                renamed: t.renamed,
                focus: t.focus,
                layout: t.layout.clone(),
            })
            .collect();
        let snap = Snapshot {
            version: env!("CARGO_PKG_VERSION").to_string(),
            session: self.session.clone(),
            tab: self.tab,
            next_id: self.next_id,
            cols: self.area.w,
            rows: self.area.h,
            tabs,
            panes,
            hosts: self.links.iter().map(|(l, _)| l.host.clone()).collect(),
        };
        Ok((snap, fds))
    }

    /// The other half: a session that another server was running.
    ///
    /// Anything unrecognised is dropped rather than refused -- the sending
    /// server may be any older version, and losing a float's exact rect is
    /// better than losing the shells.
    /// Never fails: by the time it is called the ptys are already here, and
    /// an error return would drop them all. A pane that cannot be rebuilt
    /// (out of file descriptors, say) is dropped alone, and its shell gets a
    /// hangup.
    pub fn adopt(
        cfg: Config,
        cfg_path: PathBuf,
        area: Rect,
        snap: Snapshot,
        fds: Vec<OwnedFd>,
    ) -> App {
        let mut app = App::empty(cfg, cfg_path, area);
        for (p, fd) in snap.panes.into_iter().zip(fds) {
            let pane = match Pane::adopt(&p, fd, app.cfg.general.scrollback) {
                Ok(pane) => pane,
                Err(e) => {
                    eprintln!("dropping pane {}: {e:#}", p.id);
                    continue;
                }
            };
            app.slots.insert(
                p.id,
                Slot {
                    pane,
                    watcher: Watcher::new(),
                    state: AgentState::Idle,
                    images: vec![],
                },
            );
            if let Some(slot) = app.slots.get_mut(&p.id) {
                slot.pane.title_override = p.title_override;
                slot.pane.options = p.options;
                slot.pane.start_dir = p.start_dir;
                slot.pane.start_command = p.start_command;
            }
        }
        // The active tab's index once the tabs before it that did not make it
        // are gone.
        let mut active = 0;
        for (i, t) in snap.tabs.into_iter().enumerate() {
            let mut layout = t.layout;
            // Panes that did not make it -- one whose shell had already
            // exited, say -- would otherwise be tiles with nothing behind
            // them: invisible, unfocusable and unkillable.
            for id in layout.ids() {
                if !app.slots.contains_key(&id) {
                    layout.remove(id);
                }
            }
            if layout.ids().is_empty() {
                continue;
            }
            let focus = if app.slots.contains_key(&t.focus) {
                t.focus
            } else {
                layout.ids()[0]
            };
            if i <= snap.tab {
                active = app.tabs.len();
            }
            app.tabs.push(Tab {
                name: t.name,
                layout,
                focus,
                last: None,
                renamed: t.renamed,
            });
        }
        // Before any pane is spawned, or a fresh one could be given the id of
        // an adopted pane and evict it -- which would kill its shell.
        app.next_id = snap
            .next_id
            .max(app.slots.keys().copied().max().unwrap_or(0) + 1);
        // A handover that arrives with nothing left running is still a
        // session: give it the one pane a new session would have had.
        if app.tabs.is_empty() {
            if let Err(e) = app.new_tab(None) {
                eprintln!("adopted an empty session and could not start a shell: {e:#}");
            }
        }
        app.tab = active;
        app.sync_sizes();
        for host in snap.hosts {
            match Link::connect(&host, true) {
                Ok(link) => app.links.push((link, HashMap::new())),
                Err(e) => app.note(format!("{host}: {e:#}")),
            }
        }
        app
    }

    fn focused_cwd(&self) -> Option<PathBuf> {
        self.slots.get(&self.focus()).and_then(|s| s.pane.cwd())
    }

    /// Split the focused pane. `None` when there was no room, which a key
    /// press notes and a script reports as an error.
    fn split(&mut self, dir: Dir, command: Option<&str>) -> Result<Option<PaneId>> {
        // A remote pane splits over there; the new pane comes back in the
        // next tree and lands next to it.
        if let Some(r) = self
            .slots
            .get(&self.focus())
            .and_then(|s| s.pane.remote.clone())
        {
            let mut argv = vec!["split-window", "-t"];
            let t = r.target();
            argv.push(&t);
            if matches!(dir, Dir::Left | Dir::Right) {
                argv.push("-h");
            }
            if let Some(c) = command {
                argv.push(c);
            }
            r.command(&argv);
            return Ok(None);
        }
        self.split_here(Some(dir), command, false)
    }

    /// `split` for a pane on this server. A `dir` of `None` splits along
    /// the pane's longer side.
    fn split_here(
        &mut self,
        dir: Option<Dir>,
        command: Option<&str>,
        float: bool,
    ) -> Result<Option<PaneId>> {
        let cwd = self.focused_cwd();
        let near = self.focus();
        let id = self.next_id;
        self.next_id += 1;
        let t = self.tab_mut();
        if !t.layout.insert(id, Some(near), dir) {
            self.note("no room to split");
            return Ok(None);
        }
        if float {
            t.layout.toggle_float(id);
        }
        if let Err(e) = self.spawn_pane(id, cwd, command) {
            self.tab_mut().layout.remove(id);
            return Err(e);
        }
        let t = self.tab_mut();
        // Only now that there is a pane to show: a refused split must leave
        // the zoom, or the pane is drawn small with its program still large.
        t.layout.set_zoom(None);
        t.last = Some(t.focus);
        t.focus = id;
        self.sync_sizes();
        Ok(Some(id))
    }

    /// Show the file that `word` names beside pane `id`, with the command
    /// that `[open]` picks for it; see [`crate::open`]. The pane that opens is
    /// marked, and the next file from the same pane replaces what it shows.
    /// A remote pane asks its own server, which finds the file there and
    /// picks the command from its own config.
    fn open_file(&mut self, id: PaneId, word: &str) -> Result<String> {
        let pane = &self.slots.get(&id).context("no such pane")?.pane;
        if let Some(r) = pane.remote.clone() {
            r.command(&["open-file", "-t", &r.target(), word]);
            return Ok(String::new());
        }
        let Some(path) = crate::open::resolve(word, pane.cwd().as_deref()) else {
            bail!("no file {word}");
        };
        let command = crate::open::command_for(&self.cfg.open, &path);
        let from = format!("%{id}");
        let tab = self.tab_of(id)?;
        self.select_tab(tab);
        let shown = self.tabs[tab].layout.ids().into_iter().find(|v| {
            self.slots
                .get(v)
                .is_some_and(|s| s.pane.options.get("@opened-from") == Some(&from))
        });
        if let Some(v) = shown {
            self.respawn_pane(v, true, Some(command))?;
            self.set_focus(v);
            return Ok(format!("%{v}"));
        }
        self.set_focus(id);
        use crate::config::Placement::*;
        let placement = self.cfg.open.placement;
        let dir = match placement {
            Smart | Float => None,
            Right => Some(Dir::Right),
            Left => Some(Dir::Left),
            Down => Some(Dir::Down),
            Up => Some(Dir::Up),
        };
        let Some(v) = self.split_here(dir, Some(&command), placement == Float)? else {
            bail!("no room beside %{id}");
        };
        if let Some(s) = self.slots.get_mut(&v) {
            s.pane.options.insert("@opened-from".into(), from);
        }
        Ok(format!("%{v}"))
    }

    /// The word under (x, y) in pane `id`, joined across rows that wrapped.
    fn word_at(&mut self, id: PaneId, x: u16, y: u16) -> Option<String> {
        let inner = self.inner(id, self.tabs[self.tab].layout.rect_of(id)?);
        if !inner.contains(x, y) {
            return None;
        }
        let pane = &mut self.slots.get_mut(&id)?.pane;
        // Line 0 is the top of the live screen, history is negative.
        let line = (y - inner.y) as isize - pane.scroll as isize;
        let (mut chars, _) = pane.line_chars(line)?;
        let mut at = (x - inner.x) as usize;
        // Rows before that wrapped into this one, then rows this wraps into.
        let mut up = line - 1;
        while let Some((before, true)) = pane.line_chars(up) {
            at += before.len();
            chars.splice(0..0, before);
            up -= 1;
        }
        let mut down = line;
        while let Some((_, true)) = pane.line_chars(down) {
            down += 1;
            let Some((next, _)) = pane.line_chars(down) else {
                break;
            };
            chars.extend(next);
        }
        if chars.get(at).is_none_or(|c| c.is_whitespace()) {
            return None;
        }
        let start = chars[..at]
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(0, |i| i + 1);
        let end = chars[at..]
            .iter()
            .position(|c| c.is_whitespace())
            .map_or(chars.len(), |i| at + i);
        // `chars` has a wide character twice and no combining marks, so take
        // the text itself from the cells.
        let cols = pane.cols as usize;
        let cell = |i: usize| (up + 1 + (i / cols) as isize, (i % cols) as u16);
        Some(pane.text_between(cell(start), cell(end - 1)))
    }

    /// Option-click: open the file under the pointer. False, with nothing
    /// done, when there is none, so the click goes on as a plain one.
    fn open_click(&mut self, x: u16, y: u16) -> bool {
        let Some(id) = self.tabs[self.tab].layout.pane_at(x, y) else {
            return false;
        };
        let Some(word) = self.word_at(id, x, y) else {
            crate::trace(|| format!("open: no word at {x},{y}"));
            return false;
        };
        let remote = self.slots.get(&id).is_some_and(|s| s.pane.remote.is_some());
        // The far server says nothing back, so only send what looks like a path.
        let word = crate::open::clean(&word).to_string();
        if remote && !word.contains(['/', '.']) {
            return false;
        }
        match self.open_file(id, &word) {
            Ok(_) => true,
            Err(e) => {
                crate::trace(|| format!("open {word}: {e}"));
                false
            }
        }
    }

    fn close_pane(&mut self, id: PaneId) {
        if let Some(mut slot) = self.slots.remove(&id) {
            close_remote(&slot.pane);
            slot.pane.kill();
        }
        // `slots` is global but layouts are per tab: a pane that exits in a
        // background tab must be removed from *that* tab's layout, or the tab
        // keeps an id with no process and can never empty out.
        let Some(ti) = self.tabs.iter().position(|t| t.layout.ids().contains(&id)) else {
            return;
        };
        let t = &mut self.tabs[ti];
        let next = t.layout.next(id).filter(|n| *n != id);
        t.layout.remove(id);
        if t.focus == id {
            t.focus = next
                .or_else(|| t.layout.ids().first().copied())
                .unwrap_or(0);
        }
        if t.layout.zoomed == Some(id) {
            t.layout.set_zoom(None);
        }
        if t.layout.is_empty() {
            self.close_tab_at(ti);
        } else {
            self.sync_sizes();
        }
    }

    /// Reap panes whose child exited.
    fn reap(&mut self) {
        if self.cfg.general.remain_on_exit {
            return;
        }
        let dead: Vec<PaneId> = self
            .slots
            .iter()
            .filter(|(_, s)| s.pane.is_dead())
            .map(|(id, _)| *id)
            .collect();
        for id in dead {
            self.close_pane(id);
        }
    }

    // -------------------------------------------------------------- tabs

    fn new_tab(&mut self, command: Option<&str>) -> Result<()> {
        let cwd = if self.tabs.is_empty() {
            None
        } else {
            self.focused_cwd()
        };
        let id = self.next_id;
        self.next_id += 1;
        let mut layout = Layout::new(self.body());
        if self.cfg.general.free_mode {
            layout.set_mode(Mode::Free);
        }
        layout.insert(id, None, None);
        self.tabs.push(Tab {
            name: format!("{}", self.tabs.len() + 1),
            layout,
            focus: id,
            last: None,
            renamed: false,
        });
        let before = self.tab;
        self.tab = self.tabs.len() - 1;
        if let Err(e) = self.spawn_pane(id, cwd, command) {
            self.tabs.pop();
            self.tab = before;
            return Err(e);
        }
        // `last-tab` goes back to where this was opened from.
        if self.tab != before {
            self.last_tab = Some(before);
        }
        self.sync_sizes();
        Ok(())
    }

    fn close_tab(&mut self) {
        self.close_tab_at(self.tab);
    }

    fn close_tab_at(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        for id in self.tabs[i].layout.ids() {
            if let Some(mut slot) = self.slots.remove(&id) {
                close_remote(&slot.pane);
                slot.pane.kill();
            }
        }
        self.tabs.remove(i);
        self.tabs_renumbered();
        if self.tabs.is_empty() {
            self.quit = true;
            return;
        }
        if self.tab >= i {
            self.tab = self.tab.saturating_sub(1).min(self.tabs.len() - 1);
        }
        self.relayout();
    }

    /// The last tab and the one the mouse holds are remembered by position,
    /// and the positions just changed what they hold. Forget both rather than
    /// act on an arbitrary tab.
    fn tabs_renumbered(&mut self) {
        self.last_tab = None;
        self.tab_grab = None;
    }

    fn select_tab(&mut self, i: usize) {
        if i < self.tabs.len() && i != self.tab {
            self.last_tab = Some(self.tab);
            self.tab = i;
            self.relayout();
        }
    }

    fn relayout(&mut self) {
        let body = self.body();
        for t in &mut self.tabs {
            t.layout.set_area(body);
        }
        self.sync_sizes();
    }

    // ---------------------------------------------------------- dispatch

    pub(crate) fn note(&mut self, msg: impl Into<String>) {
        self.message = Some((msg.into(), Instant::now()));
    }

    /// Name the first line of `[keys]` that binds nothing, if there is one.
    fn note_bad_key(&mut self) {
        if let Some(e) = self.cfg.keymap().1.first() {
            self.note(format!("config: {e}"));
        }
    }

    // ----------------------------------------------------------- remote

    /// Show the panes of the session on `host`. See [`crate::remote`].
    fn connect(&mut self, host: &str) -> Result<()> {
        if self.links.iter().any(|(l, _)| l.host == host) {
            bail!("already connected to {host}");
        }
        self.links
            .push((Link::connect(host, false)?, HashMap::new()));
        self.note(format!("connecting to {host}"));
        Ok(())
    }

    /// Stop showing `host`. Its panes go from here; over there they run on.
    fn disconnect(&mut self, host: &str) -> Result<()> {
        let i = self
            .links
            .iter()
            .position(|(l, _)| l.host == host)
            .with_context(|| format!("not connected to {host}"))?;
        // The link thread marks every pane dead on its way out, and `reap`
        // takes them.
        self.links.remove(i);
        Ok(())
    }

    /// What the links have heard. True if anything changed.
    fn poll_links(&mut self) -> bool {
        let mut changed = false;
        let mut i = 0;
        while i < self.links.len() {
            let evs: Vec<LinkEvent> = self.links[i].0.events.try_iter().collect();
            let mut fatal = false;
            for ev in evs {
                changed = true;
                match ev {
                    LinkEvent::Down(why) => self.note(why),
                    LinkEvent::Fatal(why) => {
                        self.note(why);
                        fatal = true;
                    }
                    LinkEvent::Tree(tabs, new) => self.on_tree(i, tabs, new),
                }
            }
            if fatal {
                self.links.remove(i);
            } else {
                i += 1;
            }
        }
        changed
    }

    /// Build the panes a link has just heard of and put every one in the
    /// tab that holds its remote tab-mates, or a new tab.
    fn on_tree(
        &mut self,
        i: usize,
        tabs: Vec<(String, Vec<PaneId>)>,
        new: Vec<crate::remote::NewPane>,
    ) {
        let host = self.links[i].0.host.clone();
        for np in new {
            let id = self.next_id;
            self.next_id += 1;
            let rid = np.id;
            match Pane::remote(id, np, self.cfg.general.scrollback) {
                Ok(pane) => {
                    self.slots.insert(
                        id,
                        Slot {
                            pane,
                            watcher: Watcher::new(),
                            state: AgentState::Idle,
                            images: vec![],
                        },
                    );
                    self.links[i].1.insert(rid, id);
                }
                Err(e) => self.note(format!("{host}: {e:#}")),
            }
        }
        let slots = &self.slots;
        self.links[i].1.retain(|_, id| slots.contains_key(id));
        let map = self.links[i].1.clone();
        let heard = std::mem::take(&mut self.links[i].0.labels);
        for (label, rids) in tabs {
            // A tree comes for every change there, a resize included. Only a
            // new name in it counts, or it would undo a name given here.
            let old = rids.iter().any(|r| heard.get(r) == Some(&label));
            for r in &rids {
                self.links[i].0.labels.insert(*r, label.clone());
            }
            let ids: Vec<PaneId> = rids.iter().filter_map(|r| map.get(r).copied()).collect();
            let Some(&first) = ids.first() else {
                continue;
            };
            let ti = match self
                .tabs
                .iter()
                .position(|t| ids.iter().any(|id| t.layout.ids().contains(id)))
            {
                Some(ti) => ti,
                None => {
                    let mut layout = Layout::new(self.body());
                    if self.cfg.general.free_mode {
                        layout.set_mode(Mode::Free);
                    }
                    layout.insert(first, None, None);
                    self.tabs.push(Tab {
                        name: format!("{}", self.tabs.len() + 1),
                        layout,
                        focus: first,
                        last: None,
                        renamed: false,
                    });
                    self.tabs.len() - 1
                }
            };
            let t = &mut self.tabs[ti];
            if !old && !label.is_empty() {
                t.renamed = true;
                t.name = label;
            }
            for id in ids {
                if !self.tabs.iter().any(|t| t.layout.ids().contains(&id)) {
                    let near = self.tabs[ti].focus;
                    // ponytail: the local layout is this side's own; the
                    // remote split's direction and ratio are not carried.
                    let layout = &mut self.tabs[ti].layout;
                    let others = layout.ids();
                    // With no room there, beside any other that has some: a
                    // pane in no tab is one nobody can see or close. If none
                    // has, the next tree tries again.
                    if !std::iter::once(near)
                        .chain(others)
                        .any(|near| layout.insert(id, Some(near), None))
                    {
                        self.note(format!("{host}: no room to show every pane"));
                    }
                }
            }
        }
        // A fresh connection is a fresh mirror there, which has not heard
        // what size anything is here.
        for id in map.values() {
            if let Some(s) = self.slots.get(id) {
                if let Some(r) = &s.pane.remote {
                    r.resize(s.pane.cols, s.pane.rows);
                }
            }
        }
        self.sync_sizes();
    }

    fn on_mirror(&mut self, ev: MirrorEvent) {
        match ev {
            MirrorEvent::Open(id, tx) => {
                crate::log(format!("mirror {id} open"));
                self.mirrors.push(Mirror {
                    id,
                    tx,
                    tree: vec![],
                    sent: HashSet::new(),
                })
            }
            MirrorEvent::Close(id) => {
                crate::log(format!("mirror {id} closed"));
                self.mirrors.retain(|m| m.id != id);
                if self.mirrors.is_empty() {
                    // ponytail: one set of pins for every mirror; per-mirror
                    // pins if two hosts ever mirror one session at once.
                    self.pinned.clear();
                    for s in self.slots.values_mut() {
                        s.pane.tap = false;
                        s.pane.tapped.clear();
                    }
                    self.relayout();
                }
            }
            MirrorEvent::Input(id, bytes) => {
                if let Some(s) = self.slots.get_mut(&id) {
                    if s.pane.remote.is_none() {
                        s.pane.send(&bytes);
                    }
                }
            }
            MirrorEvent::Resize(id, cols, rows) => {
                if let Some(s) = self.slots.get_mut(&id) {
                    if s.pane.remote.is_none() {
                        self.pinned.insert(id);
                        let rewrap = self.cfg.general.rewrap_prompt;
                        s.pane.resize(cols, rows, rewrap, &mut []);
                        s.images.clear();
                    }
                }
            }
        }
    }

    /// Send every mirror what changed since the last pass.
    fn feed_mirrors(&mut self) {
        if self.mirrors.is_empty() {
            return;
        }
        // Panes that are themselves remote are left out, so two hosts that
        // connect to each other do not echo forever.
        let mut tree: Tree = vec![];
        for t in &self.tabs {
            let panes: Vec<_> = t
                .layout
                .ids()
                .into_iter()
                .filter_map(|id| {
                    let p = &self.slots.get(&id)?.pane;
                    p.remote.is_none().then_some((id, p.cols, p.rows))
                })
                .collect();
            if !panes.is_empty() {
                // Only a name given by hand: an unnamed tab is numbered and
                // titled here like any other.
                tree.push((
                    if t.renamed {
                        t.name.clone()
                    } else {
                        String::new()
                    },
                    panes,
                ));
            }
        }
        let mut out = vec![];
        for (id, s) in self.slots.iter_mut() {
            if s.pane.remote.is_none() {
                s.pane.tap = true;
                if !s.pane.tapped.is_empty() {
                    out.push((*id, std::mem::take(&mut s.pane.tapped)));
                }
            }
        }
        let mut replays = HashMap::new();
        for (_, ps) in &tree {
            for &(id, ..) in ps {
                if self.mirrors.iter().any(|m| !m.sent.contains(&id)) {
                    if let Some(s) = self.slots.get_mut(&id) {
                        // Reset first: a replay can land on a pane that has
                        // already drawn, after a reconnect or a full queue.
                        let mut bytes = b"\x1bc".to_vec();
                        bytes.extend(s.pane.replay());
                        replays.insert(id, bytes);
                    }
                }
            }
        }
        self.mirrors
            .retain_mut(|m| match feed(m, &tree, &out, &replays) {
                Ok(()) => true,
                // ponytail: a mirror that falls behind loses what it missed
                // and gets every pane replayed, rather than a queue per pane.
                Err(TrySendError::Full(_)) => {
                    m.tree.clear();
                    m.sent.clear();
                    true
                }
                Err(TrySendError::Disconnected(_)) => false,
            });
    }

    /// Run one scripted command, from `ttmux send-keys` and friends. The
    /// string is what the caller prints: empty for a command that only acts.
    /// A missing pane target means the focused pane.
    pub fn script(&mut self, cmd: Cmd) -> Result<String> {
        self.script_from(cmd, None)
    }

    /// The same, run from inside `caller`: a command with no `-t` acts on
    /// that pane, as tmux reads `$TMUX_PANE`, so a script is not at the mercy
    /// of where the user has clicked since. A caller that has since closed
    /// falls back to the focused pane.
    pub fn script_from(&mut self, cmd: Cmd, caller: Option<PaneId>) -> Result<String> {
        self.caller = caller.filter(|id| self.slots.contains_key(id));
        let out = self.script_inner(cmd);
        self.caller = None;
        out
    }

    fn script_inner(&mut self, cmd: Cmd) -> Result<String> {
        match cmd {
            Cmd::Run(action) => {
                self.dispatch(action)?;
                Ok(String::new())
            }
            Cmd::SendKeys { target, keys } => {
                let id = self.pane_or_focus(target)?;
                for ev in keys {
                    let Some(s) = self.slots.get_mut(&id) else {
                        break;
                    };
                    // Same path a keystroke takes, so application cursor mode
                    // and the jump back to the live view both still apply.
                    s.pane.scroll_to_bottom();
                    let app_cursor = s.pane.screen().application_cursor();
                    let bytes = encode_key(ev, app_cursor, s.pane.keyboard());
                    if !bytes.is_empty() {
                        s.pane.send(&bytes);
                    }
                }
                Ok(String::new())
            }
            Cmd::CapturePane { target, history } => {
                let id = self.pane_or_focus(target)?;
                let Some(s) = self.slots.get_mut(&id) else {
                    bail!("no pane %{id}");
                };
                // `-S -N`: only the last N lines of scrollback above the
                // screen, so a poll for new output is not the whole history.
                Ok(s.pane.dump(match history {
                    None => 0,
                    Some(n) => n.unwrap_or(usize::MAX),
                }))
            }
            Cmd::Split {
                target,
                dir,
                command,
                detached,
            } => {
                let id = self.pane_or_focus(target)?;
                let tab = self.tab_of(id)?;
                let was = (self.tab, self.last_tab);
                let focus_was = (self.tabs[tab].focus, self.tabs[tab].last);
                self.select_tab(tab);
                self.set_focus(id);
                let new = self.split(dir, command.as_deref());
                // Split over there; its id there means nothing here.
                let remote = self.slots.get(&id).is_some_and(|s| s.pane.remote.is_some());
                // With no new pane to show, the view stays too.
                if detached || !(remote || matches!(new, Ok(Some(_)))) {
                    (self.tabs[tab].focus, self.tabs[tab].last) = focus_was;
                    if self.tab != was.0 {
                        (self.tab, self.last_tab) = (was.0, was.1);
                        self.relayout();
                    }
                }
                // The new pane's id, so a script can target it without a
                // trip through list-panes.
                match new? {
                    Some(new) => Ok(format!("%{new}")),
                    None if remote => Ok(String::new()),
                    None => bail!("no room to split %{id}"),
                }
            }
            Cmd::SelectWhere { key, value } => {
                let id = self
                    .tabs
                    .iter()
                    .flat_map(|t| t.layout.ids())
                    .find(|id| {
                        self.slots
                            .get(id)
                            .is_some_and(|s| s.pane.options.get(&key) == Some(&value))
                    })
                    .ok_or_else(|| anyhow::anyhow!("no pane has {key}={value}"))?;
                self.script_inner(Cmd::SelectPane(id))
            }
            Cmd::SelectPane(id) => {
                let tab = self.tab_of(id)?;
                self.select_tab(tab);
                self.set_focus(id);
                Ok(String::new())
            }
            Cmd::ZoomPane { target } => {
                // tmux zooms the pane you name, so the focus follows it: a
                // zoomed pane nobody is typing into is not what was asked for.
                let id = self.pane_or_focus(target)?;
                let tab = self.tab_of(id)?;
                self.select_tab(tab);
                self.set_focus(id);
                self.dispatch(Action::ToggleZoom)?;
                Ok(String::new())
            }
            Cmd::ResizePane { target, dir, n } => {
                let id = self.pane_or_focus(target)?;
                let tab = self.tab_of(id)?;
                self.tabs[tab].layout.resize(id, dir, n);
                self.sync_sizes();
                Ok(String::new())
            }
            Cmd::SwapPane { src, dst } => {
                let a = self.pane_or_focus(src)?;
                let b = self.pane_or_focus(Some(dst))?;
                let ta = self.tab_of(a)?;
                let tb = self.tab_of(b)?;
                if ta != tb {
                    bail!("%{a} and %{b} are in different windows; use join-pane");
                }
                if !self.tabs[ta].layout.swap(a, b) {
                    bail!("cannot swap %{a} with %{b}");
                }
                self.sync_sizes();
                Ok(String::new())
            }
            Cmd::JoinPane {
                src,
                window,
                horizontal,
            } => {
                let id = self.pane_or_focus(src)?;
                let to = self.window_or_current(window.as_ref())?;
                self.move_pane_to_tab(id, to, horizontal)?;
                Ok(String::new())
            }
            Cmd::BreakPane(target) => {
                let id = self.pane_or_focus(target)?;
                self.break_pane(id)?;
                Ok(format!("{}", self.tab + 1))
            }
            Cmd::RenamePane { target, name } => {
                let id = self.pane_or_focus(target)?;
                if let Some(s) = self.slots.get_mut(&id) {
                    s.pane.title_override = Some(name);
                }
                Ok(String::new())
            }
            Cmd::KillPane(target) => {
                let id = self.pane_or_focus(target)?;
                self.close_pane(id);
                Ok(String::new())
            }
            Cmd::Connect(host) => self.connect(&host).map(|()| String::new()),
            Cmd::Disconnect(host) => self.disconnect(&host).map(|()| String::new()),
            Cmd::ListPanes { all, json, format } => Ok(self.list_panes(all, json, format)),
            Cmd::NewWindow {
                name,
                command,
                detached,
            } => {
                let was = (self.tab, self.last_tab);
                self.new_tab(command.as_deref())?;
                let i = self.tab;
                if let Some(name) = name {
                    self.tabs[i].name = name;
                    self.tabs[i].renamed = true;
                }
                if detached {
                    (self.tab, self.last_tab) = was;
                    self.relayout();
                }
                Ok(format!("{}", i + 1))
            }
            Cmd::SelectWindow(n) => {
                let i = self.window_index(&n)?;
                self.select_tab(i);
                Ok(String::new())
            }
            Cmd::RenameWindow { target, name } => {
                let i = self.window_or_current(target.as_ref())?;
                self.tabs[i].name = name;
                self.tabs[i].renamed = true;
                Ok(String::new())
            }
            Cmd::SwapWindow { src, dst } => {
                let a = self.window_or_current(src.as_ref())?;
                let b = self.window_index(&dst)?;
                self.tabs.swap(a, b);
                // The user is still looking at the same panes, so follow the
                // tab they were on rather than the number it used to have.
                self.tab = match self.tab {
                    t if t == a => b,
                    t if t == b => a,
                    t => t,
                };
                self.tabs_renumbered();
                self.relayout();
                Ok(String::new())
            }
            Cmd::MoveWindow { src, dst } => {
                let from = self.window_or_current(src.as_ref())?;
                let to = self.window_index(&dst)?;
                let t = self.tabs.remove(from);
                self.tabs.insert(to, t);
                self.tab = match self.tab {
                    t if t == from => to,
                    t => {
                        // Everything between the two ends slides one place.
                        let mut t = t;
                        if from < t {
                            t -= 1;
                        }
                        if to <= t {
                            t += 1;
                        }
                        t
                    }
                };
                self.tabs_renumbered();
                self.relayout();
                Ok(String::new())
            }
            Cmd::KillWindow(target) => {
                let i = self.window_or_current(target.as_ref())?;
                self.close_tab_at(i);
                Ok(String::new())
            }
            Cmd::ListWindows { json, format } => Ok(self.list_windows(json, format)),
            Cmd::ListSessions { json } => Ok(self.list_sessions(json)),
            Cmd::Doctor => Ok(self.doctor()),
            Cmd::Display(text) => {
                self.note(text);
                Ok(String::new())
            }
            Cmd::ShowOptions { key, json } => self.show_options(key.as_deref(), json),
            Cmd::OpenFile { target, path } => {
                let id = self.pane_or_focus(target)?;
                self.open_file(id, &path)
            }
            Cmd::RespawnPane {
                target,
                kill,
                command,
            } => {
                let id = self.pane_or_focus(target)?;
                self.respawn_pane(id, kill, command)?;
                Ok(String::new())
            }
            Cmd::SetPaneOption { target, key, value } => {
                let id = self.pane_or_focus(target)?;
                let options = &mut self
                    .slots
                    .get_mut(&id)
                    .ok_or_else(|| anyhow::anyhow!("no pane %{id}"))?
                    .pane
                    .options;
                match value {
                    Some(v) => options.insert(key, v),
                    None => options.remove(&key),
                };
                Ok(String::new())
            }
            Cmd::SetOption { key, value } => {
                self.set_option(&key, &value)?;
                Ok(String::new())
            }
            Cmd::ListKeys { json } => Ok(self.list_keys(json)),
            Cmd::ListCommands { json } => Ok(if json {
                crate::script::commands_json()
            } else {
                crate::script::usage()
            }),
        }
    }

    // ------------------------------------------------- scripted listings

    fn list_panes(&self, all: bool, json: bool, format: Option<String>) -> String {
        let tabs: Vec<usize> = if all {
            (0..self.tabs.len()).collect()
        } else {
            vec![self.window_or_current(None).unwrap_or(self.tab)]
        };
        let mut rows = vec![];
        for ti in tabs {
            let t = &self.tabs[ti];
            // Not `geometry()`, which leaves out the panes a zoom hides.
            for id in t.layout.ids() {
                let rect = t.layout.rect_of(id).unwrap_or_default();
                let title = self
                    .slots
                    .get(&id)
                    .map(|s| s.pane.title())
                    .unwrap_or_default();
                rows.push((ti + 1, id, rect, title, t.focus == id && ti == self.tab));
            }
        }
        if json || format.is_some() {
            let panes: Vec<serde_json::Value> = rows
                .iter()
                .map(|(w, id, r, title, active)| {
                    let pane = self.slots.get(id).map(|s| &s.pane);
                    serde_json::json!({
                        "id": format!("%{id}"),
                        "window": w,
                        "window_name": self.tab_label(w - 1, &self.tabs[w - 1]),
                        "window_active": w - 1 == self.tab,
                        "width": r.w,
                        "height": r.h,
                        "title": title,
                        "active": active,
                        "pid": pane.and_then(Pane::pid),
                        "cwd": pane.and_then(Pane::cwd),
                        "options": pane.map(|p| p.options.clone()).unwrap_or_default(),
                        "dead": pane.is_some_and(Pane::is_dead),
                    })
                })
                .collect();
            return match format {
                Some(f) => formatted(&f, &panes),
                None => json_line(&serde_json::json!({ "panes": panes })),
            };
        }
        let mut out = String::new();
        for (w, id, r, title, active) in rows {
            let active = if active { " (active)" } else { "" };
            let win = if all { format!("{w}.") } else { String::new() };
            let _ = writeln!(out, "{win}%{id}: [{}x{}] {title}{active}", r.w, r.h);
        }
        out
    }

    fn list_windows(&self, json: bool, format: Option<String>) -> String {
        if json || format.is_some() {
            let windows: Vec<serde_json::Value> = self
                .tabs
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    serde_json::json!({
                        "index": i + 1,
                        "name": self.tab_label(i, t),
                        "panes": t.layout.ids().len(),
                        "active": i == self.tab,
                        "zoomed": t.layout.zoomed.is_some(),
                    })
                })
                .collect();
            return match format {
                Some(f) => formatted(&f, &windows),
                None => json_line(&serde_json::json!({ "windows": windows })),
            };
        }
        let mut out = String::new();
        for (i, t) in self.tabs.iter().enumerate() {
            let panes = t.layout.ids().len();
            let active = if i == self.tab { " (active)" } else { "" };
            let _ = writeln!(
                out,
                "{}: {} ({panes} panes){active}",
                i + 1,
                self.tab_label(i, t)
            );
        }
        out
    }

    fn list_sessions(&self, json: bool) -> String {
        crate::proto::sessions_report(json, Some(&self.session))
    }

    /// What this session looks like to macOS, and whether that is the reason
    /// something is being refused. The report is from the *server*, because
    /// the server's identity is the one every pane inherits.
    fn doctor(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "ttmux {} serving {:?}",
            env!("CARGO_PKG_VERSION"),
            self.session
        );
        if let Some(line) = crate::mac::line() {
            let _ = writeln!(out, "{line}");
            let _ = writeln!(out, "keychain: {}", keychain_probe());
        }
        match crate::mac::complaint() {
            Some(why) => {
                let _ = writeln!(out, "\nproblem: {why}");
            }
            None => {
                let _ = writeln!(out, "\nno macOS identity problem found");
            }
        }
        out
    }

    fn list_keys(&self, json: bool) -> String {
        let (map, _errors) = self.cfg.keymap();
        if json {
            let keys: Vec<serde_json::Value> = map
                .iter()
                .map(|(b, a)| serde_json::json!({"key": b.to_string(), "action": a.to_string()}))
                .collect();
            return json_line(&serde_json::json!({ "keys": keys }));
        }
        let mut out = String::new();
        for (b, a) in &map {
            let _ = writeln!(out, "{b:<16} {a}");
        }
        out
    }

    /// The config as TOML, or one dotted key of it. Reading the live config
    /// rather than the file, so it answers for what is running.
    fn show_options(&self, key: Option<&str>, json: bool) -> Result<String> {
        let all = toml::Value::try_from(&self.cfg)?;
        let Some(key) = key else {
            return Ok(if json {
                json_line(&serde_json::to_value(&self.cfg)?)
            } else {
                toml::to_string_pretty(&self.cfg)?
            });
        };
        // A binding is one name however many dots it has, the same way
        // `set_option` writes it.
        let path: Vec<&str> = match key.strip_prefix("keys.") {
            Some(chord) => vec!["keys", chord],
            None => key.split('.').collect(),
        };
        let mut cur = &all;
        for part in path {
            cur = cur
                .get(part)
                .ok_or_else(|| anyhow::anyhow!("no such option: {key}"))?;
        }
        Ok(match cur {
            _ if json => json_line(&serde_json::to_value(cur)?),
            toml::Value::String(s) => s.clone(),
            other => other.to_string(),
        })
    }

    /// Write one dotted key into the config file. The file is the config, so
    /// a scripted change survives a restart.
    fn set_option(&mut self, key: &str, value: &str) -> Result<()> {
        // Only a missing file means the defaults. One that is there but cannot
        // be read would be written over with them.
        let text = match std::fs::read_to_string(&self.cfg_path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => bail!("{}: {e}", self.cfg_path.display()),
        };
        let mut doc: toml::Value = if text.trim().is_empty() {
            toml::Value::try_from(Config::default())?
        } else {
            toml::from_str(&text)?
        };
        // A binding is one name however many dots it has: `keys.ctrl+b .`
        // is the chord `ctrl+b .`, not a path three levels deep.
        let binding = key.strip_prefix("keys.");
        let (last, path) = match binding {
            Some(chord) => (chord, vec!["keys"]),
            None => {
                let mut parts: Vec<&str> = key.split('.').collect();
                let last = parts.pop().expect("split never yields nothing");
                (last, parts)
            }
        };
        // `keys` takes any name the user invents; everything else must be a
        // real option, so a typo is an error and not a dead setting. Real
        // means known to this build: a config written by an older ttmux
        // lacks the options added since.
        let defaults = toml::Value::try_from(Config::default())?;
        let section = path.iter().try_fold(&defaults, |v, p| v.get(p));
        // Text stays text, though the word looks like a number: `42` is a
        // colour too.
        let value = match section.and_then(|t| t.get(last)) {
            Some(toml::Value::String(_)) => value.into(),
            None if binding.is_some() => value.into(),
            Some(_) => parse_scalar(value),
            None => bail!("no such option: {key}"),
        };
        let mut cur = &mut doc;
        for part in path {
            // A hand-written config need not have every section in it.
            cur = cur
                .as_table_mut()
                .and_then(|t| {
                    t.entry(part)
                        .or_insert_with(|| toml::Value::Table(Default::default()));
                    t.get_mut(part)
                })
                .ok_or_else(|| anyhow::anyhow!("no such option: {key}"))?;
        }
        let table = cur
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("no such option: {key}"))?;
        table.insert(last.to_string(), value);
        let text = toml::to_string_pretty(&doc)?;
        // Parsed before it is written: a bad value must not leave a config
        // on disk that ttmux cannot start from.
        let cfg: Config = toml::from_str(&text)?;
        crate::config::write_private(&self.cfg_path, &text)?;
        self.apply_config(cfg);
        Ok(())
    }

    /// Move `id` into another tab's layout, splitting that tab's focused pane.
    fn move_pane_to_tab(&mut self, id: PaneId, to: usize, horizontal: bool) -> Result<()> {
        let from = self.tab_of(id)?;
        if from == to {
            bail!("%{id} is already in window {}", to + 1);
        }
        let near = self.tabs[to].focus;
        let dir = if horizontal { Dir::Right } else { Dir::Down };
        if !self.tabs[to].layout.insert(id, Some(near), Some(dir)) {
            bail!("no room in window {}", to + 1);
        }
        let tabs = self.tabs.len();
        self.detach_pane(from, id);
        // `detach_pane` can close the tab it emptied, which shifts every
        // index after it, so the destination is found again by its contents.
        let to = self.tab_of(id)?;
        if self.tab != to && self.tabs.len() == tabs {
            self.last_tab = Some(self.tab);
        }
        // Follow the pane, the way tmux's join-pane selects the destination.
        // `close_tab_at` may also have moved `self.tab` off the source.
        self.tab = to;
        self.tabs[to].last = Some(near);
        self.tabs[to].focus = id;
        // A zoom there would hide the pane that just arrived, and typing
        // would go to a pane nothing is drawing.
        self.tabs[to].layout.set_zoom(None);
        self.relayout();
        Ok(())
    }

    /// Move `id` out into a window of its own.
    fn break_pane(&mut self, id: PaneId) -> Result<()> {
        let from = self.tab_of(id)?;
        if self.tabs[from].layout.ids().len() == 1 {
            bail!("%{id} is the only pane in its window");
        }
        let mut layout = Layout::new(self.body());
        if self.cfg.general.free_mode {
            layout.set_mode(Mode::Free);
        }
        layout.insert(id, None, None);
        self.tabs.push(Tab {
            name: format!("{}", self.tabs.len() + 1),
            layout,
            focus: id,
            last: None,
            renamed: false,
        });
        self.detach_pane(from, id);
        self.last_tab = Some(self.tab);
        // `detach_pane` can close the tab it emptied, which shifts every
        // index after it, so the new tab is found by its contents.
        self.tab = self
            .tabs
            .iter()
            .position(|t| t.layout.ids() == [id])
            .unwrap_or(self.tabs.len() - 1);
        self.relayout();
        Ok(())
    }

    /// Take a pane out of one tab's layout without killing it. The pane keeps
    /// running, which is what makes moving it possible at all.
    fn detach_pane(&mut self, tab: usize, id: PaneId) {
        let t = &mut self.tabs[tab];
        let next = t.layout.next(id).filter(|n| *n != id);
        t.layout.remove(id);
        if t.focus == id {
            t.focus = next
                .or_else(|| t.layout.ids().first().copied())
                .unwrap_or(0);
        }
        if t.layout.is_empty() {
            self.close_tab_at(tab);
        }
    }

    /// A named pane, or the focused one. A script that names a pane that has
    /// exited must hear about it rather than typing into another one.
    fn pane_or_focus(&self, target: Option<PaneId>) -> Result<PaneId> {
        match target.or(self.caller) {
            None => Ok(self.focus()),
            Some(id) if self.slots.contains_key(&id) => Ok(id),
            Some(id) => bail!("no pane %{id}"),
        }
    }

    fn tab_of(&self, id: PaneId) -> Result<usize> {
        self.tabs
            .iter()
            .position(|t| t.layout.ids().contains(&id))
            .ok_or_else(|| anyhow::anyhow!("no pane %{id}"))
    }

    /// Windows are numbered from 1 on the status bar, so a script counts
    /// them the way the screen does, or names one as `new-window -n` did.
    fn window_index(&self, w: &Win) -> Result<usize> {
        match w {
            // No such number may still be a name, as in tmux.
            Win::Index(n) => match n.checked_sub(1) {
                Some(i) if i < self.tabs.len() => Ok(i),
                _ => self
                    .window_index(&Win::Name(n.to_string()))
                    .map_err(|_| anyhow::anyhow!("no window {n}")),
            },
            Win::Name(name) => self
                .tabs
                .iter()
                .position(|t| t.name == *name)
                .ok_or_else(|| anyhow::anyhow!("no window named {name}")),
        }
    }

    /// A named window, or the one the caller's pane is in, or the one in
    /// view: `pane_or_focus` for windows. A script that kills "its" window
    /// must not kill the one the user has switched to.
    fn window_or_current(&self, target: Option<&Win>) -> Result<usize> {
        match (target, self.caller) {
            (Some(w), _) => self.window_index(w),
            (None, Some(id)) => self.tab_of(id),
            (None, None) => Ok(self.tab),
        }
    }

    fn dispatch(&mut self, action: Action) -> Result<()> {
        use Action::*;
        match action {
            Split(d) => {
                self.split(d, None)?;
            }
            ClosePane => {
                let id = self.focus();
                self.close_pane(id);
            }
            Focus(d) => {
                let id = self.focus();
                let t = &self.tabs[self.tab];
                if let Some(n) = t.layout.neighbor(id, d, t.last) {
                    self.set_focus(n);
                }
            }
            LastPane => {
                let t = &self.tabs[self.tab];
                if let Some(n) = t.last.filter(|n| t.layout.ids().contains(n)) {
                    self.set_focus(n);
                }
            }
            FocusNext | FocusPrev => {
                let id = self.focus();
                let t = self.tab_mut();
                let n = if action == FocusNext {
                    t.layout.next(id)
                } else {
                    t.layout.prev(id)
                };
                if let Some(n) = n {
                    self.set_focus(n);
                }
            }
            Resize(d, n) => {
                let id = self.focus();
                self.tab_mut().layout.resize(id, d, n);
                self.sync_sizes();
            }
            MovePane(d, n) => {
                let id = self.focus();
                self.tab_mut().layout.move_pane(id, d, n);
                self.sync_sizes();
            }
            SwapNext => {
                let id = self.focus();
                self.tab_mut().layout.swap_next(id);
                self.sync_sizes();
            }
            BreakPane => {
                let id = self.focus();
                if let Err(e) = self.break_pane(id) {
                    self.note(format!("{e:#}"));
                }
            }
            JoinPane => {
                if self.tabs.len() < 2 {
                    self.note("only one tab");
                } else {
                    self.overlay = Overlay::Prompt {
                        label: format!("Join pane into tab (1-{})", self.tabs.len()),
                        input: LineEdit::default(),
                        target: Rename::JoinTo(self.focus()),
                    }
                }
            }
            ToggleLayoutMode => {
                let t = self.tab_mut();
                let m = match t.layout.mode {
                    Mode::Tiling => Mode::Free,
                    Mode::Free => Mode::Tiling,
                };
                t.layout.set_mode(m);
                self.sync_sizes();
                let label = match m {
                    Mode::Tiling => "tiling",
                    Mode::Free => "free",
                };
                self.note(format!("{label} mode"));
            }
            SetPreset(p) => {
                self.tab_mut().layout.set_preset(p);
                self.sync_sizes();
                self.note(p.as_str());
            }
            NextPreset => {
                let t = self.tab_mut();
                let p = match t.layout.preset {
                    Preset::EvenHorizontal => Preset::EvenVertical,
                    Preset::EvenVertical => Preset::MainVertical,
                    Preset::MainVertical => Preset::MainHorizontal,
                    Preset::MainHorizontal | Preset::Tree => Preset::EvenHorizontal,
                };
                t.layout.set_preset(p);
                self.sync_sizes();
                self.note(format!("{p:?}"));
            }
            ToggleZoom => {
                let id = self.focus();
                let t = self.tab_mut();
                let z = if t.layout.zoomed == Some(id) {
                    None
                } else {
                    Some(id)
                };
                t.layout.set_zoom(z);
                self.sync_sizes();
            }
            ToggleFloat => {
                let id = self.focus();
                self.tab_mut().layout.toggle_float(id);
                self.sync_sizes();
            }
            NewTab => self.new_tab(None)?,
            CloseTab => self.close_tab(),
            NextTab => {
                let n = (self.tab + 1) % self.tabs.len();
                self.select_tab(n);
            }
            PrevTab => {
                let n = (self.tab + self.tabs.len() - 1) % self.tabs.len();
                self.select_tab(n);
            }
            SelectTab(i) => self.select_tab(i.saturating_sub(1)),
            LastTab => {
                if let Some(i) = self.last_tab {
                    self.select_tab(i);
                }
            }
            Connect => {
                self.overlay = Overlay::Prompt {
                    label: "Connect to host".into(),
                    input: LineEdit::new(String::new()),
                    target: Rename::Connect,
                }
            }
            RenameTab => {
                self.overlay = Overlay::Prompt {
                    label: "Rename tab".into(),
                    input: LineEdit::new(self.tabs[self.tab].name.clone()),
                    target: Rename::Tab(self.focus()),
                }
            }
            MoveTab(d) => {
                let to = match d {
                    Dir::Left | Dir::Up => self.tab.checked_sub(1),
                    Dir::Right | Dir::Down => {
                        (self.tab + 1 < self.tabs.len()).then_some(self.tab + 1)
                    }
                };
                if let Some(to) = to {
                    self.tabs.swap(self.tab, to);
                    self.tabs_renumbered();
                    self.tab = to;
                }
            }
            RenamePane => {
                let id = self.focus();
                let now = self
                    .slots
                    .get(&id)
                    .map(|s| s.pane.title())
                    .unwrap_or_default();
                self.overlay = Overlay::Prompt {
                    label: "Rename pane".into(),
                    input: LineEdit::new(now),
                    target: Rename::Pane(id),
                }
            }
            ScrollUp(n) => self.scroll(self.focus(), -(n as isize)),
            ScrollDown(n) => self.scroll(self.focus(), n as isize),
            ScrollTop => self.scroll(self.focus(), -1_000_000),
            ScrollBottom => self.scroll(self.focus(), 1_000_000),
            CopyMode if !self.cfg.general.copy_mode => self.scroll(self.focus(), -10),
            CopyMode => {
                let id = self.focus();
                self.leave_copy_mode_elsewhere(id);
                if let Some(s) = self.slots.get_mut(&id) {
                    // Scrolled back, the program's cursor is off the view;
                    // start at the top left of what is on screen instead.
                    let line = match s.pane.scroll {
                        0 => s.pane.screen().cursor_position().0 as isize,
                        back => -(back as isize),
                    };
                    let col = if s.pane.scroll == 0 {
                        s.pane.screen().cursor_position().1
                    } else {
                        0
                    };
                    s.pane.frozen = true;
                    self.copy = Some(Copy {
                        pane: id,
                        cursor: (s.pane.scrolled_off() as isize + line, col),
                        anchor: None,
                        mouse: false,
                        edge: None,
                    });
                    self.note("copy mode: v selects, y copies, q leaves");
                }
            }
            PasteBuffer if !self.cfg.general.copy_mode => {
                self.note("paste-buffer needs general.copy-mode = true")
            }
            PasteBuffer => {
                let text = self.paste_buffer.clone();
                self.paste(&text);
            }
            ToggleSettings => {
                self.overlay = match self.overlay {
                    Overlay::Settings(_) => Overlay::None,
                    _ => Overlay::Settings(Settings::new()),
                }
            }
            ToggleHelp => {
                self.overlay = match self.overlay {
                    Overlay::Help { .. } => Overlay::None,
                    _ => Overlay::Help { scroll: 0 },
                }
            }
            CommandPalette => {
                self.overlay = Overlay::Palette {
                    query: LineEdit::default(),
                    sel: 0,
                }
            }
            ChoosePane => {
                let rows = self.switch_rows();
                let here = (self.tab, Some(self.focus()));
                let sel = rows
                    .iter()
                    .position(|r| (r.tab, r.pane) == here || (r.tab == here.0 && r.pane.is_none()))
                    .unwrap_or(0);
                self.overlay = Overlay::Switch {
                    query: LineEdit::default(),
                    sel,
                    rows,
                }
            }
            CommandLine => self.overlay = Overlay::Command(CmdLine::new(self.cmd_history.clone())),
            NextAlert => match self.next_alert() {
                Some((tab, id)) => {
                    self.select_tab(tab);
                    self.set_focus(id);
                    self.relayout();
                }
                None => self.note("no panes waiting"),
            },
            ReloadConfig => match Config::load(&self.cfg_path.clone()) {
                Ok(c) => {
                    self.apply_config(c);
                    self.note("config reloaded");
                    self.note_bad_key();
                }
                Err(e) => self.note(format!("config: {e}")),
            },
            SendPrefix => {
                if let Some(c) = self.cfg.prefixes().first() {
                    self.type_into_pane(KeyEvent::new(c.code, c.mods));
                }
            }
            Quit => self.quit = true,
            Detach => self.detached = true,
            Command(line) => self.run_line(&line),
            Nop => {}
        }
        Ok(())
    }

    fn apply_config(&mut self, cfg: Config) {
        // Agent states are only refreshed while agents are enabled, so clear
        // them here or the last alert stays lit forever.
        if !cfg.agents.enabled {
            for slot in self.slots.values_mut() {
                slot.state = AgentState::Idle;
                slot.watcher = Watcher::default();
            }
        }
        crate::DEBUG.store(cfg.general.debug, std::sync::atomic::Ordering::Relaxed);
        self.cfg = cfg;
        self.keys.reload(&self.cfg);
        self.widgets.reload(&self.cfg.status.widgets);
        self.relayout();
    }

    /// What every named custom widget last printed.
    ///
    /// Only the names a row actually lists are collected: a widget defined
    /// but not placed still runs, and this keeps it out of the frame.
    fn widget_output(&self) -> BTreeMap<String, String> {
        self.cfg
            .status
            .widgets
            .keys()
            .filter_map(|n| self.widgets.output(n).map(|out| (n.clone(), out)))
            .collect()
    }

    fn scroll(&mut self, id: PaneId, delta: isize) {
        if let Some(s) = self.slots.get_mut(&id) {
            let was = s.pane.scroll as isize;
            s.pane.scroll_by(delta);
            // The copy cursor stays on its row of the view, as in tmux.
            if let Some(c) = self.copy.as_mut().filter(|c| c.pane == id) {
                c.cursor.0 += was - s.pane.scroll as isize;
            }
        }
    }

    /// The next pane, in tab then layout order, that wants attention.
    fn next_alert(&self) -> Option<(usize, PaneId)> {
        let order: Vec<(usize, PaneId)> = self
            .tabs
            .iter()
            .enumerate()
            .flat_map(|(ti, t)| t.layout.ids().into_iter().map(move |id| (ti, id)))
            .collect();
        let here = order
            .iter()
            .position(|(ti, id)| *ti == self.tab && *id == self.focus())
            .unwrap_or(0);
        (1..=order.len())
            .map(|k| order[(here + k) % order.len()])
            .find(|(_, id)| self.slots.get(id).is_some_and(|s| s.state.is_alert()))
    }

    // ------------------------------------------------------------- input

    /// True if the frame has to be repainted. A key that goes straight to a
    /// pane changes nothing ttmux draws; the program's echo does, and
    /// repainting for both is a whole wasted frame per keystroke.
    fn on_key(&mut self, ev: KeyEvent) -> Result<bool> {
        if ev.kind == KeyEventKind::Release {
            return Ok(false);
        }
        // Overlays swallow keys first, with emacs's list keys read as the
        // arrows so every menu walks the same way.
        let ev = if matches!(self.overlay, Overlay::None) {
            ev
        } else {
            emacs_arrows(ev)
        };
        match &mut self.overlay {
            Overlay::Help { scroll } => {
                let max = help_max_scroll(&self.cfg, self.area);
                match ev.code {
                    KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(max),
                    KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                    KeyCode::PageDown => *scroll = (*scroll + 10).min(max),
                    _ => self.overlay = Overlay::None,
                }
                return Ok(true);
            }
            Overlay::Settings(s) => {
                let out = s.on_key(ev, &mut self.cfg);
                return self.after_settings(out).map(|_| true);
            }
            Overlay::Palette { .. } => return self.palette_key(ev).map(|_| true),
            Overlay::Switch { .. } => return self.switch_key(ev).map(|_| true),
            Overlay::Prompt { .. } => return self.prompt_key(ev).map(|_| true),
            Overlay::Command(c) => {
                let out = c.key(ev);
                return self.after_command_line(out).map(|_| true);
            }
            Overlay::Welcome(w) => {
                let out = w.on_key(ev, &mut self.cfg);
                return self.after_welcome(out).map(|_| true);
            }
            Overlay::None => {}
        }

        match self.keys.resolve(ev) {
            Resolution::Action(a) => self.dispatch(a).map(|_| true),
            Resolution::Passthrough
                if self.copy.as_ref().is_some_and(|c| c.pane == self.focus()) =>
            {
                self.copy_key(ev);
                Ok(true)
            }
            // The status bar shows that a prefix is held.
            Resolution::Pending => Ok(true),
            Resolution::Passthrough => Ok(self.type_into_pane(ev)),
        }
    }

    /// A key in copy mode, with vi's keys as tmux's `mode-keys vi` has them.
    fn copy_key(&mut self, ev: KeyEvent) {
        let Some(c) = self.copy.as_mut() else { return };
        let Some(s) = self.slots.get_mut(&c.pane) else {
            self.copy = None;
            return;
        };
        let (rows, cols) = s.pane.screen().size();
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        let half = (rows / 2).max(1) as isize;
        let base = s.pane.scrolled_off() as isize;
        let (mut line, mut col) = (c.cursor.0 - base, c.cursor.1);
        match ev.code {
            KeyCode::Char('h') | KeyCode::Left => col = col.saturating_sub(1),
            KeyCode::Char('l') | KeyCode::Right => col = (col + 1).min(cols.saturating_sub(1)),
            KeyCode::Char('k') | KeyCode::Up => line -= 1,
            KeyCode::Char('j') | KeyCode::Down => line += 1,
            KeyCode::Char('u') if ctrl => line -= half,
            KeyCode::Char('d') if ctrl => line += half,
            KeyCode::PageUp => line -= rows as isize,
            KeyCode::PageDown => line += rows as isize,
            KeyCode::Char('0') | KeyCode::Home => col = 0,
            KeyCode::Char('$') | KeyCode::End => col = cols.saturating_sub(1),
            KeyCode::Char('g') => line = isize::MIN / 2,
            KeyCode::Char('G') => line = rows as isize - 1,
            KeyCode::Char(k @ ('w' | 'b' | 'e')) => {
                (line, col) = word_motion(&mut s.pane, (line, col), k);
            }
            KeyCode::Char('v') | KeyCode::Char(' ') => {
                c.anchor = if c.anchor.is_some() {
                    None
                } else {
                    Some(c.cursor)
                };
                return;
            }
            // Leaving the pane's own key handling out: in copy mode the keys
            // are copy mode's, as in tmux.
            KeyCode::Char('y') | KeyCode::Enter => return self.copy_selection(),
            KeyCode::Char('q') | KeyCode::Esc => return self.leave_copy_mode(),
            _ => return,
        }
        // Moving past the top or bottom of the view scrolls it; vt100 clamps
        // at the ends of history, and the cursor stops with it.
        c.cursor = (base + s.pane.show_line(line), col);
    }

    /// Copy what is selected into the paste buffer and the outer clipboard,
    /// then leave copy mode.
    fn copy_selection(&mut self) {
        if let Some(c) = &self.copy {
            if let (Some(anchor), Some(s)) = (c.anchor, self.slots.get_mut(&c.pane)) {
                let base = s.pane.scrolled_off() as isize;
                let text = s
                    .pane
                    .text_between((anchor.0 - base, anchor.1), (c.cursor.0 - base, c.cursor.1));
                s.pane.copy_to_host(&text);
                self.paste_buffer = text;
            }
        }
        self.leave_copy_mode();
    }

    /// Starting copy mode in one pane ends it in any other, or that one would
    /// stay frozen with nothing left to thaw it.
    fn leave_copy_mode_elsewhere(&mut self, pane: PaneId) {
        if self.copy.as_ref().is_some_and(|c| c.pane != pane) {
            self.leave_copy_mode();
        }
    }

    fn leave_copy_mode(&mut self) {
        if let Some(c) = self.copy.take() {
            if let Some(s) = self.slots.get_mut(&c.pane) {
                s.pane.frozen = false;
                // The keyboard walks into history, so leaving returns to the
                // live view; a drag never left it.
                if !c.mouse {
                    s.pane.scroll_to_bottom();
                }
            }
        }
    }

    /// Text pasted into the terminal. It goes where typing would, so an open
    /// overlay gets it rather than the pane underneath, less the control
    /// characters: a newline there would be Enter. An overlay with no field
    /// to type in drops it, as its letters are commands. True if the frame
    /// is dirty.
    fn on_paste(&mut self, text: &str) -> Result<bool> {
        let field = match &self.overlay {
            // Like typing: what lands on the screen is the pane's echo, and
            // that marks the frame dirty on its own.
            Overlay::None => {
                self.paste(text);
                return Ok(false);
            }
            Overlay::Settings(s) => s.typing(),
            Overlay::Help { .. } | Overlay::Welcome(_) => false,
            _ => true,
        };
        if field {
            for c in text.chars().filter(|c| !c.is_control()) {
                self.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))?;
            }
        }
        Ok(true)
    }

    /// Type `text` into the focused pane as a paste.
    fn paste(&mut self, text: &str) {
        let id = self.focus();
        if let Some(s) = self.slots.get_mut(&id) {
            // Only a guest that set DECSET 2004 parses the
            // brackets; to anything else they are literal text.
            let bracket = s.pane.screen().bracketed_paste();
            if bracket {
                s.pane.send(b"\x1b[200~");
            }
            // A pasted end marker would end the paste early and
            // run the rest as typed commands.
            s.pane.send(text.replace("\x1b[201~", "").as_bytes());
            if bracket {
                s.pane.send(b"\x1b[201~");
            }
        }
    }

    /// Write a key to the focused pane as a terminal would. True if the view
    /// moved, which only happens when the pane was scrolled back.
    fn type_into_pane(&mut self, ev: KeyEvent) -> bool {
        let id = self.focus();
        let Some(s) = self.slots.get_mut(&id) else {
            return false;
        };
        // Typing anywhere jumps back to the live view, like a real terminal.
        let scrolled = s.pane.scroll != 0;
        s.pane.scroll_to_bottom();
        let app_cursor = s.pane.screen().application_cursor();
        let bytes = encode_key(ev, app_cursor, s.pane.keyboard());
        if !bytes.is_empty() {
            s.pane.send(&bytes);
        }
        scrolled
    }

    fn after_settings(&mut self, out: Outcome) -> Result<()> {
        match out {
            Outcome::Continue => {}
            Outcome::Close => self.overlay = Overlay::None,
            // A change is saved as it is made; a preview waits for its end.
            Outcome::Apply | Outcome::Save => {
                let cfg = self.cfg.clone();
                self.apply_config(cfg);
                if let Overlay::Settings(s) = &mut self.overlay {
                    if !s.editing() {
                        let result = match s.unsaved(&self.cfg) {
                            Some(before) => self.cfg.save_changes(before, &self.cfg_path),
                            None => Ok(()),
                        };
                        s.saved(match result {
                            Ok(()) => Ok(format!("saved {}", tilde(&self.cfg_path))),
                            Err(e) => Err(format!("save failed: {e}")),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// The picker writes the config itself: the file's absence is what put
    /// the overlay on screen, so creating it is how the choice sticks.
    fn after_welcome(&mut self, out: crate::onboarding::Outcome) -> Result<()> {
        use crate::onboarding::Outcome as W;
        match out {
            W::Continue => {}
            W::Done => self.overlay = Overlay::None,
            W::Save => {
                let cfg = self.cfg.clone();
                self.apply_config(cfg);
                if let Err(e) = self.cfg.save(&self.cfg_path) {
                    self.note(format!("save failed: {e}"));
                }
            }
        }
        Ok(())
    }

    fn palette_matches(query: &str) -> Vec<&'static Action> {
        fuzzy_filter(query, ALL_ACTIONS.iter().map(|a| (a, a.to_string())))
    }

    /// Every tab and pane in tab order, then the layout's pane order.
    fn switch_rows(&self) -> Vec<SwitchRow> {
        let mut rows = vec![];
        for (ti, t) in self.tabs.iter().enumerate() {
            let ids = t.layout.ids();
            let pane = |id: PaneId| {
                let Some(s) = self.slots.get(&id) else {
                    return String::new();
                };
                let cwd = s.pane.cwd().map(|p| tilde(&p)).unwrap_or_default();
                format!("{}  {cwd}", s.pane.title())
            };
            let label = self.tab_label(ti, t);
            if let [id] = ids[..] {
                let text = format!("{label}  {}", pane(id));
                rows.push(SwitchRow {
                    tab: ti,
                    pane: Some(id),
                    find: text.clone(),
                    text,
                });
                continue;
            }
            rows.push(SwitchRow {
                tab: ti,
                pane: None,
                text: format!("{label}  {} panes", ids.len()),
                find: label.clone(),
            });
            for (pi, id) in ids.into_iter().enumerate() {
                let text = format!("   {}.{}  {}", ti + 1, pi + 1, pane(id));
                rows.push(SwitchRow {
                    tab: ti,
                    pane: Some(id),
                    find: format!("{label} {text}"),
                    text,
                });
            }
        }
        rows
    }

    fn switch_key(&mut self, ev: KeyEvent) -> Result<()> {
        let Overlay::Switch { query, sel, rows } = &mut self.overlay else {
            return Ok(());
        };
        if query.key(ev) {
            *sel = 0;
            return Ok(());
        }
        let hits = || fuzzy_filter(query.text(), rows.iter().map(|r| (r, r.find.clone())));
        match ev.code {
            KeyCode::Esc => self.overlay = Overlay::None,
            KeyCode::Up => *sel = sel.saturating_sub(1),
            KeyCode::Down => *sel = (*sel + 1).min(hits().len().saturating_sub(1)),
            KeyCode::Enter => {
                let to = hits()
                    .get((*sel).min(hits().len().saturating_sub(1)))
                    .map(|r| (r.tab, r.pane));
                // The rows are as old as the list, and a pane or a tab may
                // have closed since. So a pick is found by its panes, not by
                // the number its tab had.
                let ids: Vec<PaneId> = rows
                    .iter()
                    .filter(|r| {
                        to.is_some_and(|(tab, p)| r.tab == tab && (p.is_none() || r.pane == p))
                    })
                    .filter_map(|r| r.pane)
                    .collect();
                self.overlay = Overlay::None;
                let found = ids
                    .iter()
                    .find_map(|id| Some((self.tab_of(*id).ok()?, *id)));
                if let (Some((_, pane)), Some((tab, id))) = (to, found) {
                    self.select_tab(tab);
                    if pane.is_some() {
                        self.set_focus(id);
                    }
                    self.relayout();
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn palette_key(&mut self, ev: KeyEvent) -> Result<()> {
        let Overlay::Palette { query, sel } = &mut self.overlay else {
            return Ok(());
        };
        // The field gets first refusal; it leaves Enter, Esc and the arrows.
        if query.key(ev) {
            *sel = 0;
            return Ok(());
        }
        match ev.code {
            KeyCode::Esc => self.overlay = Overlay::None,
            KeyCode::Up => *sel = sel.saturating_sub(1),
            // Clamped here, not only when drawn, so Up after overshooting
            // the end moves at once.
            KeyCode::Down => {
                *sel = (*sel + 1).min(Self::palette_matches(query.text()).len().saturating_sub(1))
            }
            KeyCode::Enter => {
                let hits = Self::palette_matches(query.text());
                let action = hits.get((*sel).min(hits.len().saturating_sub(1))).copied();
                self.overlay = Overlay::None;
                if let Some(a) = action {
                    self.dispatch(a.clone())?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn prompt_key(&mut self, ev: KeyEvent) -> Result<()> {
        let Overlay::Prompt { input, target, .. } = &mut self.overlay else {
            return Ok(());
        };
        if input.key(ev) {
            return Ok(());
        }
        match ev.code {
            KeyCode::Esc => self.overlay = Overlay::None,
            KeyCode::Enter => {
                let name = input.text().to_string();
                let target = *target;
                self.overlay = Overlay::None;
                if name.is_empty() {
                    return Ok(());
                }
                match target {
                    Rename::Tab(id) => match self.tab_of(id) {
                        Ok(tab) => {
                            let t = &mut self.tabs[tab];
                            t.name = name;
                            // Sticky: an escape sequence from a program must
                            // not take a name back off the user.
                            t.renamed = true;
                        }
                        Err(e) => self.note(format!("{e:#}")),
                    },
                    Rename::Pane(id) => {
                        if let Some(s) = self.slots.get_mut(&id) {
                            s.pane.title_override = Some(name);
                        }
                    }
                    Rename::JoinTo(id) => match name.trim().parse::<usize>() {
                        Ok(n) if n >= 1 && n <= self.tabs.len() && n - 1 != self.tab => {
                            if let Err(e) = self.move_pane_to_tab(id, n - 1, false) {
                                self.note(format!("{e:#}"));
                            }
                        }
                        _ => self.note(format!("no tab {name}")),
                    },
                    Rename::Connect => {
                        if let Err(e) = self.connect(name.trim()) {
                            self.note(format!("{e:#}"));
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// What the `:` line asked for. A command runs through the same parser
    /// and the same `script` as one typed in a shell, so the two cannot drift.
    fn after_command_line(&mut self, out: CmdOutcome) -> Result<()> {
        let line = match out {
            CmdOutcome::Stay => return Ok(()),
            CmdOutcome::Cancel => {
                self.overlay = Overlay::None;
                return Ok(());
            }
            CmdOutcome::Run(line) => line,
        };
        self.overlay = Overlay::None;
        self.cmd_history.push(line.clone());
        self.run_line(&line);
        Ok(())
    }

    /// Run one scripting command line, and note what it printed or why it
    /// failed, as the `:` prompt and the `command` action do.
    fn run_line(&mut self, line: &str) {
        let words = crate::script::split(line);
        let Some((verb, args)) = words.split_first() else {
            return;
        };
        let caller = self.caller;
        match crate::script::parse(verb, args).and_then(|c| self.script_from(c, caller)) {
            Ok(text) if text.is_empty() => {}
            Ok(text) => self.note(text.lines().next().unwrap_or_default().to_string()),
            Err(e) => self.note(format!("{e:#}")),
        }
    }

    /// Move the grabbed tab `g` to the tab under (x, y). It moves only once
    /// the pointer would still be on it afterwards, so tabs of different
    /// widths do not swap back and forth under a still pointer.
    fn drag_tab(&mut self, g: usize, x: u16, y: u16) {
        let on_row = |i: usize| {
            self.tab_hits
                .iter()
                .find(|(t, row, _)| *t == i && *row == y)
                .map(|(_, _, r)| r.clone())
        };
        let (Some(held), Some((to, over))) = (
            on_row(g),
            self.tab_hits
                .iter()
                .find(|(_, row, r)| *row == y && r.contains(&x))
                .map(|(i, _, r)| (*i, r.clone())),
        ) else {
            return;
        };
        let w = held.end - held.start;
        let lands = if to > g {
            x >= over.end.saturating_sub(w)
        } else {
            x < over.start + w
        };
        if to == g || !lands || g.max(to) >= self.tabs.len() {
            return;
        }
        let t = self.tabs.remove(g);
        self.tabs.insert(to, t);
        // As with `move-tab`: `last_tab` names a position.
        self.last_tab = None;
        self.tab = to;
        self.tab_grab = Some(to);
    }

    /// What a double click at (x, y) renames: the tab or the pane whose title
    /// the last frame drew there.
    fn title_at(&self, x: u16, y: u16) -> Option<Rename> {
        let at = |row: u16, r: &std::ops::Range<u16>| row == y && r.contains(&x);
        if let Some((i, ..)) = self.tab_hits.iter().find(|(_, row, r)| at(*row, r)) {
            return self.tabs.get(*i).map(|t| Rename::Tab(t.focus));
        }
        // A float can cover the title of the pane under it.
        let id = self.tabs[self.tab].layout.pane_at(x, y)?;
        self.title_hits
            .iter()
            .any(|(p, row, r)| *p == id && at(*row, r))
            .then_some(Rename::Pane(id))
    }

    /// What letting go of the dragged pane at (x, y) would do, when that is
    /// on a status row that lists tabs.
    fn tab_drop(&self, x: u16, y: u16) -> Option<TabDrop> {
        let layout = &self.tabs[self.tab].layout;
        layout.dragged_pane()?;
        let mut tabs = self.tab_hits.iter().filter(|(_, row, _)| *row == y);
        let (first, _, start) = tabs.clone().next()?;
        let (last, ..) = tabs.clone().next_back()?;
        let drop = match tabs.find(|(_, _, r)| r.contains(&x)) {
            // A label is padded with a space at each end. Those belong to the
            // gap, so that there is one to aim at between two tabs.
            Some((i, _, r)) if x == r.start => TabDrop::New(*i),
            Some((i, _, r)) if x + 1 == r.end => TabDrop::New(i + 1),
            Some((i, ..)) => TabDrop::Into(*i),
            None if x < start.start => TabDrop::New(*first),
            None => TabDrop::New(last + 1),
        };
        // The hitboxes are the last frame's, and a tab may have closed since.
        let moves = match drop {
            TabDrop::Into(i) => i != self.tab && i < self.tabs.len(),
            TabDrop::New(i) => layout.ids().len() > 1 && i <= self.tabs.len(),
        };
        moves.then_some(drop)
    }

    fn drop_pane(&mut self, id: PaneId, to: TabDrop) -> Result<()> {
        match to {
            TabDrop::Into(i) => self.move_pane_to_tab(id, i, false),
            TabDrop::New(i) => {
                self.break_pane(id)?;
                let t = self.tabs.remove(self.tab);
                self.tabs.insert(i, t);
                self.tab = i;
                // The tabs from `i` on have moved up one.
                self.last_tab = self.last_tab.map(|l| l + usize::from(l >= i));
                Ok(())
            }
        }
    }

    fn on_mouse(&mut self, ev: MouseEvent) -> Result<()> {
        // A key can leave the tab a drag began on, which then never hears of
        // the release.
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if i != self.tab {
                t.layout.drag_cancel();
            }
        }
        if !self.cfg.general.mouse {
            return Ok(());
        }
        let (x, y) = (ev.column, ev.row);

        // An open overlay has the mouse as it has the keys: a click that moved
        // the focus under it would point Enter at another pane. Only what was
        // held before it opened still moves, and can be let go.
        let held = self.tab_grab.is_some()
            || self.tabs[self.tab].layout.dragging()
            || self.copy.as_ref().is_some_and(|c| c.mouse);
        if !held || !matches!(ev.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_)) {
            match &mut self.overlay {
                Overlay::None => {}
                Overlay::Settings(s) => {
                    let area = overlay_rect(self.area);
                    let out = s.on_mouse(ev, area, &mut self.cfg);
                    return self.after_settings(out);
                }
                _ => return Ok(()),
            }
        }

        // A title that moves, or is let go of elsewhere, was not clicked.
        let off = |c: &(Rename, Instant)| self.title_at(x, y) != Some(c.0);
        if matches!(ev.kind, MouseEventKind::Drag(_))
            || matches!(ev.kind, MouseEventKind::Up(_))
                && self.title_click.as_ref().is_some_and(off)
        {
            self.title_click = None;
        }

        // A held tab follows the pointer along the bar until let go,
        // wherever the pointer wanders.
        if let Some(g) = self.tab_grab {
            match ev.kind {
                MouseEventKind::Drag(_) => self.drag_tab(g, x, y),
                MouseEventKind::Up(_) => self.tab_grab = None,
                _ => {}
            }
            return Ok(());
        }

        if let MouseEventKind::Down(MouseButton::Left) = ev.kind {
            let title = self.title_at(x, y);
            match (title, self.title_click.take()) {
                (Some(t), Some((last, at))) if t == last && at.elapsed() < DOUBLE_CLICK => {
                    // The first press put the focus on it.
                    return self.dispatch(match t {
                        Rename::Pane(_) => Action::RenamePane,
                        _ => Action::RenameTab,
                    });
                }
                _ => self.title_click = title.map(|t| (t, Instant::now())),
            }
        }

        // Status rows: press a tab to select and grab it. A drag or a release
        // here belongs to whatever was pressed, which may be a pane.
        if !matches!(ev.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_))
            && self.status_rows().iter().any(|(r, _)| r.contains(x, y))
        {
            if let MouseEventKind::Down(MouseButton::Left) = ev.kind {
                if let Some(i) = self
                    .tab_hits
                    .iter()
                    .find(|(_, row, r)| *row == y && r.contains(&x))
                    .map(|(i, _, _)| *i)
                {
                    self.select_tab(i);
                    self.tab_grab = Some(i);
                }
            }
            return Ok(());
        }

        match ev.kind {
            MouseEventKind::Down(MouseButton::Left)
                if ev.modifiers.contains(KeyModifiers::ALT) && self.open_click(x, y) => {}
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(id) = self.tabs[self.tab].layout.pane_at(x, y) {
                    self.set_focus(id);
                    self.tab_mut().layout.raise(id);
                }
                self.tab_mut().layout.gap = self.cfg.appearance.gap;
                let mut grabbed = self.tab_mut().layout.drag_start(x, y);
                // With no title row, a tile's first row is its program's.
                let layout = &self.tabs[self.tab].layout;
                if let Some((id, _)) = layout.dragged_pane() {
                    let inner = layout.rect_of(id).map(|r| self.inner(id, r));
                    if !layout.is_floating(id) && inner.is_some_and(|r| r.contains(x, y)) {
                        self.tab_mut().layout.drag_end();
                        grabbed = false;
                    }
                }
                if grabbed {
                    self.sync_sizes();
                } else if let Some(at) = self.copy_point(x, y, false) {
                    let pane = self.focus();
                    self.leave_copy_mode_elsewhere(pane);
                    if let Some(s) = self.slots.get_mut(&pane) {
                        s.pane.frozen = true;
                    }
                    self.copy = Some(Copy {
                        pane,
                        cursor: at,
                        anchor: Some(at),
                        mouse: true,
                        edge: None,
                    });
                } else {
                    self.forward_mouse(ev);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.tabs[self.tab].layout.dragging() {
                    self.tab_mut().layout.drag_to(x, y);
                    self.sync_sizes();
                } else if self.copy.as_ref().is_some_and(|c| c.mouse) {
                    self.drag_copy(x, y);
                } else {
                    self.forward_mouse(ev);
                }
            }
            MouseEventKind::Up(_) => {
                if self.tabs[self.tab].layout.dragging() {
                    let held = self.tabs[self.tab].layout.dragged_pane();
                    let drop = self.tab_drop(x, y);
                    self.tab_mut().layout.drag_end();
                    self.sync_sizes();
                    if let (Some((id, _)), Some(to)) = (held, drop) {
                        if let Err(e) = self.drop_pane(id, to) {
                            self.note(format!("{e:#}"));
                        }
                    }
                } else if self.copy.as_ref().is_some_and(|c| c.mouse) {
                    // A click without a drag selects nothing worth copying.
                    if self
                        .copy
                        .as_ref()
                        .is_some_and(|c| c.anchor != Some(c.cursor))
                    {
                        self.copy_selection();
                    } else {
                        self.leave_copy_mode();
                    }
                } else {
                    self.forward_mouse(ev);
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let over = self.tabs[self.tab].layout.pane_at(x, y);
                let wants = over
                    .and_then(|id| self.slots.get(&id))
                    .is_some_and(|s| wants_mouse(s.pane.screen()));
                if wants {
                    self.forward_mouse(ev);
                } else if let Some(id) = over {
                    let delta = if ev.kind == MouseEventKind::ScrollUp {
                        -3
                    } else {
                        3
                    };
                    self.scroll(id, delta);
                }
            }
            MouseEventKind::Moved if self.cfg.general.focus_follows_mouse => {
                if let Some(id) = self.tabs[self.tab].layout.pane_at(x, y) {
                    self.set_focus(id);
                }
                self.forward_mouse(ev);
            }
            _ => self.forward_mouse(ev),
        }
        Ok(())
    }

    /// Move a copy-mode drag to (x, y). Above or below the pane, the view
    /// scrolls one line toward the pointer, and the selection follows onto
    /// the line that comes into view.
    fn drag_copy(&mut self, x: u16, y: u16) {
        let id = self.focus();
        let Some(inner) = self.tabs[self.tab]
            .layout
            .rect_of(id)
            .map(|r| self.inner(id, r))
        else {
            return;
        };
        let dir = if y < inner.y {
            -1
        } else if y >= inner.bottom() {
            1
        } else {
            0
        };
        if dir != 0 {
            if let Some(s) = self.slots.get_mut(&id) {
                s.pane.scroll_by(dir);
            }
        }
        let at = self.copy_point(x, y, true);
        if let Some(c) = self.copy.as_mut() {
            if let Some(at) = at {
                c.cursor = at;
            }
            c.edge = (dir != 0).then(|| (x, y, Instant::now()));
        }
    }

    /// The repeat of a drag held past the pane's edge. True when it moved.
    fn drag_scroll(&mut self) -> bool {
        let Some((x, y, t)) = self.copy.as_ref().filter(|c| c.mouse).and_then(|c| c.edge) else {
            return false;
        };
        if t.elapsed() < DRAG_SCROLL_EVERY {
            return false;
        }
        self.drag_copy(x, y);
        true
    }

    /// Where a copy-mode drag at (x, y) lands in the focused pane, when copy
    /// mode is on and the program there has not taken the mouse. `clamp` keeps
    /// a drag that leaves the pane on its edge.
    fn copy_point(&self, x: u16, y: u16, clamp: bool) -> Option<(isize, u16)> {
        if !self.cfg.general.copy_mode {
            return None;
        }
        let id = self.focus();
        let s = self.slots.get(&id)?;
        if wants_mouse(s.pane.screen()) {
            return None;
        }
        let inner = self.inner(id, self.tabs[self.tab].layout.rect_of(id)?);
        if inner.w == 0 || inner.h == 0 || (!clamp && !inner.contains(x, y)) {
            return None;
        }
        let col = x.clamp(inner.x, inner.right() - 1) - inner.x;
        let row = y.clamp(inner.y, inner.bottom() - 1) - inner.y;
        let line = s.pane.scrolled_off() as isize + row as isize - s.pane.scroll as isize;
        Some((line, col))
    }

    /// Send a mouse event to the pane under the pointer, if it asked for one.
    fn forward_mouse(&mut self, ev: MouseEvent) {
        let Some(id) = self.tabs[self.tab].layout.pane_at(ev.column, ev.row) else {
            return;
        };
        let Some(outer) = self.tabs[self.tab].layout.rect_of(id) else {
            return;
        };
        let inner = self.inner(id, outer);
        if !inner.contains(ev.column, ev.row) {
            return;
        }
        if let Some(s) = self.slots.get_mut(&id) {
            let sc = s.pane.screen();
            let (mode, encoding) = (sc.mouse_protocol_mode(), sc.mouse_protocol_encoding());
            if let Some(bytes) =
                encode_mouse(ev, ev.column - inner.x, ev.row - inner.y, mode, encoding)
            {
                s.pane.send(&bytes);
            }
        }
    }

    // ------------------------------------------------------------- loop

    pub fn main_loop<B: Backend>(
        &mut self,
        term: &mut Terminal<B>,
        host: &mut dyn Host,
    ) -> Result<Exit>
    where
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        let mut dirty = true;
        let mut last_tick = Instant::now();
        let mut last_busy = Instant::now();
        let mut last_spin = None;
        let mut last_star = None;
        loop {
            if let Some(e) = self.exit() {
                self.clear_progress(host);
                return Ok(e);
            }
            // A dead event source is not a crash: the panes are untouched and
            // only this view ends, which is exactly what detaching means.
            let tick = if last_busy.elapsed() < BUSY_FOR {
                TICK_BUSY
            } else {
                TICK_IDLE
            };
            let ev = match host.poll(tick) {
                Ok(ev) => ev,
                Err(_) => return Ok(Exit::Detached),
            };
            if let Some(ev) = ev {
                dirty |= match ev {
                    // An action that failed is worth a note, never the
                    // session: every pane would go with it.
                    Event::Key(k) => self.on_key(k).unwrap_or_else(|e| {
                        self.note(format!("{e:#}"));
                        true
                    }),
                    Event::Mouse(m) => {
                        if let Err(e) = self.on_mouse(m) {
                            self.note(format!("{e:#}"));
                        }
                        true
                    }
                    Event::Paste(text) => self.on_paste(&text).unwrap_or_else(|e| {
                        self.note(format!("{e:#}"));
                        true
                    }),
                    Event::Resize(w, h) => {
                        self.area = Rect::new(0, 0, w, h);
                        self.relayout();
                        true
                    }
                    Event::FocusGained | Event::FocusLost => {
                        self.host_focused = matches!(ev, Event::FocusGained);
                        false
                    }
                };
                last_busy = Instant::now();
            }

            for job in host.commands() {
                let out = self
                    .script_from(job.cmd, job.caller)
                    .map_err(|e| format!("{e:#}"));
                let _ = job.reply.try_send(out);
                dirty = true;
                last_busy = Instant::now();
            }

            if let Some(colours) = host.colours() {
                self.colours = Some(colours);
                for s in self.slots.values_mut() {
                    s.pane.set_colours(self.colours.clone());
                }
            }

            if let Some(env) = host.env() {
                // A client has just attached and does not know the shape: no
                // program can ask for this one, so the next draw sends it.
                self.cursor_shape = u16::MAX;
                self.host_title = None;
                dirty = true;
                // Filtered here, against this session's own config: a client
                // is not the authority on what a pane's environment may be.
                self.env = self
                    .cfg
                    .general
                    .update_environment
                    .iter()
                    .map(|k| {
                        let v = env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
                        (k.clone(), v)
                    })
                    .collect();
                // Someone is looking at the status bar: the one moment this
                // is worth saying, and only once.
                if !self.warned_mac && crate::mac::complaint().is_some() {
                    self.warned_mac = true;
                    self.note("macOS: this session cannot reach the keychain or permission prompts; `ttmux doctor` explains");
                }
            }

            for want in host.handovers() {
                let _ = want
                    .reply
                    .try_send(self.handover().map_err(|e| format!("{e:#}")));
            }

            for ev in host.mirrors() {
                self.on_mirror(ev);
            }
            dirty |= self.poll_links();

            let mut output = false;
            let ids: Vec<PaneId> = self.slots.keys().copied().collect();
            for id in ids {
                if let Some(s) = self.slots.get_mut(&id) {
                    if s.pane.pump() {
                        output = true;
                    }
                    let g = &self.cfg.general;
                    let bytes = s.pane.take_host_bytes(g.clipboard, g.notifications);
                    if !bytes.is_empty() {
                        host.passthrough(&bytes)?;
                    }
                }
            }
            self.feed_mirrors();
            self.tell_focus();
            if output {
                dirty = true;
                last_busy = Instant::now();
            }
            // The clock widget and the agent busy->idle grace timer both move
            // on their own, so redraw at least once a second regardless of I/O.
            let second = last_tick.elapsed() >= Duration::from_secs(1);
            if second {
                last_tick = Instant::now();
                dirty = true;
            }
            if output || second {
                self.update_agents(host)?;
            }
            self.show_progress(host)?;
            if second {
                self.widgets.tick();
            }
            self.reap();
            if let Some(e) = self.exit() {
                self.clear_progress(host);
                return Ok(e);
            }
            dirty |= self.drag_scroll();

            let spin = self.spin_frame();
            if spin != last_spin {
                last_spin = spin;
                dirty = true;
            }
            let star = self.star_frame();
            if star != last_star {
                last_star = star;
                dirty = true;
            }

            if self
                .message
                .as_ref()
                .is_some_and(|(_, t)| t.elapsed() > MESSAGE_TTL)
            {
                self.message = None;
                dirty = true;
            }

            if dirty {
                self.draw(term, host)?;
                dirty = false;
            }
        }
    }

    /// Whether the loop is over, and on whose terms.
    fn exit(&self) -> Option<Exit> {
        match (self.quit, self.detached) {
            (true, _) => Some(Exit::Quit),
            (_, true) => Some(Exit::Detached),
            _ => None,
        }
    }

    fn update_agents(&mut self, host: &mut dyn Host) -> Result<()> {
        if !self.cfg.agents.enabled {
            return Ok(());
        }
        let bell_on = self.cfg.agents.bell_on_attention;
        let mut ring = false;
        let cfg = self.cfg.agents.clone();
        // At a shell prompt nothing is busy, whatever the last command left
        // on the screen: cargo's "Running ..." stays there for good.
        let prompt_cfg = crate::config::Agents {
            busy_patterns: vec![],
            ..cfg.clone()
        };
        for slot in self.slots.values_mut() {
            let title = slot.pane.title();
            let tail = slot.pane.tail(6);
            let bell = std::mem::take(&mut slot.pane.bell);
            slot.state = match slot.pane.reported() {
                Some(state) => slot.watcher.report(state, bell),
                None => {
                    let cfg = if slot.pane.at_prompt() {
                        &prompt_cfg
                    } else {
                        &cfg
                    };
                    slot.watcher.update(cfg, &title, &tail, bell)
                }
            };
            // A program drawing a progress bar is busy, whatever it prints.
            if slot.state == AgentState::Idle && slot.pane.progress().is_some() {
                slot.state = AgentState::Busy;
            }
            if slot.watcher.take_alert() && bell_on {
                ring = true;
            }
        }
        // A program can flip its own state as fast as it likes with OSC 7501,
        // so the bell rings at most once a few seconds.
        if ring && self.last_ring.is_none_or(|t| t.elapsed() >= RING_GAP) {
            self.last_ring = Some(Instant::now());
            // Pass the bell through to the outer terminal so the OS notifies.
            host.passthrough(b"\x07")?;
        }
        Ok(())
    }

    /// The progress bar to show: the active tab's, the focused pane first, and
    /// only while the tab's own mark says busy.
    fn wanted_progress(&self) -> Option<Progress> {
        if !self.cfg.general.progress_bar {
            return None;
        }
        let tab = self.tabs.get(self.tab)?;
        std::iter::once(tab.focus)
            .chain(tab.layout.ids())
            .filter_map(|id| self.slots.get(&id))
            .filter(|s| !self.cfg.agents.enabled || s.state == AgentState::Busy)
            .find_map(|s| s.pane.progress())
    }

    /// Keep the outer terminal's one progress bar on the active tab.
    fn show_progress(&mut self, host: &mut dyn Host) -> Result<()> {
        let want = self.wanted_progress();
        // Said again now and then: Ghostty drops a bar it has not heard of
        // for 15s, and a client that just attached has not heard at all.
        let current = match (want, self.progress) {
            (Some(w), Some((shown, at))) => w == shown && at.elapsed() < PROGRESS_AGAIN,
            (None, None) => true,
            _ => false,
        };
        if !current {
            match want {
                Some(p) => host.passthrough(&p.bytes())?,
                None => host.passthrough(Progress::CLEAR)?,
            }
            self.progress = want.map(|p| (p, Instant::now()));
        }
        Ok(())
    }

    /// Take the bar down before a client leaves: nothing else would.
    fn clear_progress(&mut self, host: &mut dyn Host) {
        if self.progress.take().is_some() {
            let _ = host.passthrough(Progress::CLEAR);
        }
    }

    // ------------------------------------------------------------ render

    pub fn draw<B: Backend>(&mut self, term: &mut Terminal<B>, host: &mut dyn Host) -> Result<()>
    where
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        // The backend can change size between the resize event and this
        // frame: with a server, a client's resize reaches the backend at
        // once, while `self.area` only moves when the app drains the event.
        // ratatui sizes the buffer from the backend, so drawing against a
        // stale `self.area` puts the status row outside it.
        let size = term.size()?;
        if (size.width, size.height) != (self.area.w, self.area.h) {
            self.area = Rect::new(0, 0, size.width, size.height);
            self.relayout();
        }

        // Snapshot what the closure needs; `draw` borrows `self` mutably.
        let body = self.body();
        if self.tabs.is_empty() {
            return Ok(());
        }
        let mut cursor: Option<(u16, u16)> = None;
        let mut hits = vec![];
        let mut titles = vec![];
        let mut places: Vec<(PaneId, Rect)> = vec![];

        // The cell diff and the image replay are two separate writes, so the
        // host can paint between them and tear. Both tuios and OpenTUI wrap
        // the frame in DECSET 2026 and neither probes for support first:
        // tuios records that querying is what made it unreliable, since a
        // host over SSH or Apple Terminal never answers, and an unknown DEC
        // private mode is ignored anyway.
        host.passthrough(b"\x1b[?2026h")?;
        term.draw(|f| {
            // A second client can resize between the check above and here.
            // Painting geometry that was computed for another size is what
            // indexes past the buffer, so skip the frame; the resize event
            // behind it marks the app dirty and the next one lands right.
            if f.area() != ratatui::layout::Rect::from(self.area) {
                return;
            }
            let buf = f.buffer_mut();
            buf.set_style(body.into(), Style::default());
            let focus = self.tabs[self.tab].focus;
            let zoomed = self.tabs[self.tab].layout.zoomed.is_some();

            for (id, outer) in self.tabs[self.tab].layout.geometry() {
                let Some(slot) = self.slots.get(&id) else {
                    continue;
                };
                let (framed, inner) = self.frame(id, outer);
                let floating = self.tabs[self.tab].layout.is_floating(id);
                if floating && self.cfg.appearance.float_shadow {
                    render::draw_shadow(buf, framed);
                }
                let focused = id == focus;
                // A float has no neighbours to share a line with, so it keeps
                // a box even in divider mode, or it reads as part of the pane
                // underneath it.
                if self.cfg.appearance.border_style == BorderStyle::Divider && !floating {
                    let (left, top) = self.divider_sides(framed);
                    render::draw_divider(
                        buf,
                        framed,
                        left,
                        top,
                        focused,
                        slot.state.is_alert(),
                        &self.cfg.appearance,
                    );
                } else {
                    let mut ap = self.cfg.appearance.clone();
                    if ap.border_style == BorderStyle::Divider {
                        ap.border_style = BorderStyle::Square;
                    }
                    let title = render::draw_border(
                        buf,
                        framed,
                        &self.pane_label(slot),
                        focused,
                        slot.state.is_alert(),
                        zoomed && focused,
                        &ap,
                    );
                    titles.extend(title.map(|(row, cols)| (id, row, cols)));
                }
                render::draw_screen(
                    buf,
                    inner,
                    slot.pane.screen(),
                    self.cfg.appearance.dim_unfocused && !focused,
                );
                places.push((id, inner));
                if let Some(c) = self.copy.as_ref().filter(|c| c.pane == id) {
                    draw_selection(buf, inner, &slot.pane, c);
                }
                if focused {
                    let sc = slot.pane.screen();
                    if !sc.hide_cursor() && slot.pane.scroll == 0 {
                        let (row, col) = sc.cursor_position();
                        let (cx, cy) = (inner.x + col, inner.y + row);
                        if inner.contains(cx, cy) {
                            cursor = Some((cx, cy));
                        }
                    }
                }
            }

            if let Some((_, _, half)) = self.tabs[self.tab].layout.snap_target() {
                render::draw_snap_preview(buf, half, self.cfg.status.accent.into());
            }

            let rows = self.status_rows();
            if !rows.is_empty() {
                let tabs: Vec<(String, bool)> = self
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let label = self.tab_label(i, t);
                        let label = match self.tab_spinner(t) {
                            Some(f) => format!("{f} {label}"),
                            None => label,
                        };
                        (label, i == self.tab)
                    })
                    .collect();
                // A remote host's tabs, while its link is down.
                let offline: Vec<bool> = self
                    .tabs
                    .iter()
                    .map(|t| {
                        t.layout.ids().iter().any(|id| {
                            self.slots
                                .get(id)
                                .and_then(|s| s.pane.remote.as_ref())
                                .is_some_and(|r| !r.up())
                        })
                    })
                    .collect();
                let panes: Vec<(String, AgentState)> = self.tabs[self.tab]
                    .layout
                    .ids()
                    .iter()
                    .filter_map(|id| self.slots.get(id).map(|s| (s.pane.title(), s.state)))
                    .collect();
                let alerts = self.slots.values().filter(|s| s.state.is_alert()).count();
                let custom = self.widget_output();
                let drop = self.tabs[self.tab]
                    .layout
                    .dragged_pane()
                    .and_then(|(_, (x, y))| Some((self.tab_drop(x, y)?, y)));
                let ctx = status::Ctx {
                    session: &self.session,
                    mode: match self.tabs[self.tab].layout.mode {
                        Mode::Tiling => "tiling",
                        Mode::Free => "free",
                    },
                    zoomed,
                    tabs: &tabs,
                    offline: &offline,
                    panes: &panes,
                    alerts,
                    message: self.message.as_ref().map(|(m, _)| m.as_str()),
                    pending_prefix: self.keys.pending(),
                    grabbed: match drop {
                        Some((TabDrop::Into(i), _)) => Some(i),
                        _ => self.tab_grab,
                    },
                    custom: &custom,
                };
                for (r, bar) in rows {
                    hits.extend(
                        status::draw(buf, r, &self.cfg.status, bar, &ctx)
                            .into_iter()
                            .map(|(i, cols)| (i, r.y, cols)),
                    );
                }
                // Where a dragged pane would become a tab of its own.
                if let Some((TabDrop::New(at), y)) = drop {
                    let on = |i: usize| hits.iter().find(|(t, row, _)| *t == i && *row == y);
                    let x = on(at).map(|(_, _, r)| r.start).or_else(|| {
                        let (_, _, r) = on(at.checked_sub(1)?)?;
                        Some(r.end - 1)
                    });
                    if let Some(x) = x {
                        let st = &self.cfg.status;
                        let style = Style::new().fg(st.accent.0).bg(st.bg.0);
                        render::put_cell(buf, x, y, "|", style.add_modifier(Modifier::BOLD));
                    }
                }
            }

            match &self.overlay {
                Overlay::None => {}
                Overlay::Help { scroll } => {
                    draw_help(buf, overlay_rect(self.area), &self.cfg, *scroll);
                    cursor = None;
                }
                Overlay::Settings(s) => {
                    s.draw(buf, overlay_rect(self.area), &self.cfg);
                    cursor = None;
                }
                Overlay::Palette { query, sel } => {
                    draw_palette(buf, overlay_rect(self.area), query, *sel, &self.cfg);
                    cursor = None;
                }
                Overlay::Switch { query, sel, rows } => {
                    let hits: Vec<String> =
                        fuzzy_filter(query.text(), rows.iter().map(|r| (r, r.find.clone())))
                            .iter()
                            .map(|r| r.text.clone())
                            .collect();
                    let title = "Jump to";
                    let hint = "type to filter, ↑↓ to select, Enter to go, Esc to cancel";
                    let rect = overlay_rect(self.area);
                    draw_list(buf, rect, (title, hint), query, &hits, *sel, &self.cfg);
                    cursor = None;
                }
                Overlay::Welcome(w) => {
                    let rect = overlay_rect(self.area);
                    let inner = modal(buf, rect, w.title(), w.hint(), &self.cfg);
                    w.draw(buf, inner, &self.cfg);
                }
                Overlay::Prompt { label, input, .. } => {
                    draw_prompt(buf, self.area, label, input, &self.cfg);
                    cursor = None;
                }
                Overlay::Command(c) => {
                    c.draw(buf, self.area, &self.cfg);
                    cursor = None;
                }
            }

            // The which-key popup: a prefix is held, so show what can follow
            // it rather than making the binding a memory test.
            if self.cfg.general.which_key {
                if let Some(prefix) = self.keys.pending_prefix() {
                    crate::whichkey::draw(buf, self.area, prefix, &self.cfg);
                }
            }

            // An overlay owns the screen, but graphics sit in a layer above
            // every cell, so an image would float on top of it.
            if !matches!(self.overlay, Overlay::None | Overlay::Command(_)) {
                places.clear();
            }

            if let Some((x, y)) = cursor {
                f.set_cursor_position(Position::new(x, y));
            }
        })?;
        let replayed = self.replay_images(&places, host);
        // The focused pane's cursor shape: a bar in neovim's insert mode.
        let shape = self
            .slots
            .get(&self.focus())
            .map_or(0, |s| s.pane.cursor_shape());
        if shape != self.cursor_shape {
            host.passthrough(format!("\x1b[{shape} q").as_bytes())?;
            self.cursor_shape = shape;
        }
        // The focused pane's title. Without one the window keeps the command
        // that started ttmux, and Ghostty puts that on every notification.
        let title: Option<String> = self
            .slots
            .get(&self.focus())
            .map(|s| s.pane.title().replace(char::is_control, ""));
        if title.is_some() && title != self.host_title {
            let text = title.as_deref().unwrap_or_default();
            host.passthrough(format!("\x1b]2;{text}\x1b\\").as_bytes())?;
            self.host_title = title;
        }
        // Mouse capture is a terminal mode, not a flag we can read back later:
        // toggling `general.mouse` has to actually turn it on or off now, and
        // through the host, as a server has no terminal of its own.
        if self.cfg.general.mouse != self.mouse {
            self.mouse = self.cfg.general.mouse;
            let mut out = Vec::new();
            if self.mouse {
                execute!(out, event::EnableMouseCapture)?;
            } else {
                execute!(out, event::DisableMouseCapture)?;
            }
            host.passthrough(&out)?;
        }
        host.passthrough(b"\x1b[?2026l")?;
        replayed?;
        self.tab_hits = hits;
        self.title_hits = titles;
        Ok(())
    }

    /// Re-emit captured graphics after the frame.
    ///
    /// Terminals draw images into their own layer at the real cursor, not
    /// into ratatui's buffer, so this has to run once `term.draw` has
    /// finished painting or the next diff simply covers them.
    ///
    /// Everything held here goes out again on *every* frame, which is what
    /// keeps an image on screen. So only sequences that draw may be held: one
    /// that asks the terminal something would be asked again on each frame,
    /// and each answer arrives as input in the pane that asked.
    fn replay_images(&mut self, places: &[(PaneId, Rect)], host: &mut dyn Host) -> Result<()> {
        for slot in self.slots.values_mut() {
            slot.pane.images_supported = self.cfg.general.passthrough_images;
            let new = slot.pane.take_images();
            if !self.cfg.general.passthrough_images {
                continue;
            }
            merge_images(&mut slot.images, new);
            // Scrolling back makes the recorded cell meaningless: the image
            // belongs to a line that is no longer where it was.
            if slot.pane.scroll != 0 {
                slot.images.clear();
            }
            let cols = slot.pane.cols;
            slot.images.retain(|i| i.col < cols);
        }
        let pending = self.slots.values().any(|s| !s.images.is_empty());
        if !pending && !self.drew_graphics {
            return Ok(());
        }
        // Kitty keeps a placement until told to drop it; iTerm2 and sixel
        // images are cell content, which the repaint above already erased.
        // Each placement moves the host cursor, so save it first: the
        // position `term.draw` just set has to survive the replay. From the
        // kitty placement path in tuios.
        let mut out: Vec<u8> = b"\x1b7\x1b_Ga=d\x1b\\".to_vec();
        let mut drew = false;
        for (id, inner) in places {
            let Some(slot) = self.slots.get(id) else {
                continue;
            };
            for img in &slot.images {
                let x = inner.x + img.col;
                if x >= inner.right() {
                    continue;
                }
                // tuios: an image placed past the last row makes the host
                // scroll to make room, and the next frame places at the same
                // now-scrolled cell, duplicating for ever. Clamp into the
                // pane and the screen, so the overflow is clipped by the
                // host rather than the whole image being hidden.
                let y = (inner.y + img.row)
                    .min(inner.bottom().saturating_sub(1))
                    .min(self.area.h.saturating_sub(1));
                queue!(out, MoveTo(x, y))?;
                out.write_all(&img.bytes)?;
                drew = true;
            }
        }
        out.extend_from_slice(b"\x1b8");
        host.passthrough(&out)?;
        self.drew_graphics = drew;
        Ok(())
    }

    /// The spinner frame showing now, while any agent is busy.
    fn spin_frame(&self) -> Option<usize> {
        let frames = self.cfg.agents.busy_spinner.frames();
        if frames.is_empty() || !self.slots.values().any(|s| s.state == AgentState::Busy) {
            return None;
        }
        // From the wall clock, so every busy tab turns in step without a
        // counter to keep.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Some((t.as_millis() / SPIN_FRAME.as_millis()) as usize % frames.len())
    }

    /// The starfield's frame, while a status row is showing it.
    fn star_frame(&self) -> Option<u128> {
        let s = &self.cfg.status;
        if s.effect != crate::config::BarEffect::Starfield
            || !(s.header.enabled || s.footer.enabled)
        {
            return None;
        }
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Some(t.as_millis() / STAR_FRAME.as_millis())
    }

    /// The spinner for a tab with a busy agent in it. ttmux turns it, not
    /// the agent: one in a background tab has been told it lost focus, and
    /// Claude Code, for one, stops animating its title then.
    fn tab_spinner(&self, t: &Tab) -> Option<&'static str> {
        let busy = t.layout.ids().iter().any(|id| {
            self.slots
                .get(id)
                .is_some_and(|s| s.state == AgentState::Busy)
        });
        let frame = self.spin_frame().filter(|_| busy)?;
        Some(self.cfg.agents.busy_spinner.frames()[frame])
    }

    /// A pane's border title, behind the mark for what its agent is doing. A
    /// busy pane turns in step with its tab.
    fn pane_label(&self, slot: &Slot) -> String {
        let mark = match slot.state {
            AgentState::Busy => self.spin_frame().map_or(AgentState::Busy.glyph(), |f| {
                self.cfg.agents.busy_spinner.frames()[f]
            }),
            state => state.glyph(),
        };
        let title = slot.pane.border_title();
        if mark.is_empty() {
            title
        } else {
            format!("{mark} {title}")
        }
    }

    /// A tab shows the program's own title only while it has one pane: with
    /// a split, that title belongs to a pane, and the tab keeps its number.
    /// A tab the user named keeps that name either way.
    fn tab_label(&self, i: usize, t: &Tab) -> String {
        if t.renamed {
            return t.name.clone();
        }
        let title = if t.layout.ids().len() == 1 {
            self.slots
                .get(&t.focus)
                .map(|s| s.pane.title())
                .unwrap_or_default()
        } else {
            String::new()
        };
        if title.is_empty() {
            format!("{}", i + 1)
        } else {
            format!("{}:{}", i + 1, title)
        }
    }
}

/// Closing a remote pane on purpose closes it over there too. A dead one is
/// gone there already, or this side has given up on the link.
fn close_remote(pane: &Pane) {
    if let Some(r) = &pane.remote {
        if !pane.is_dead() {
            r.command(&["kill-pane", "-t", &r.target()]);
        }
    }
}

/// Does this pane want raw mouse events (vim, htop, a TUI) rather than ttmux
/// handling the click itself?
/// Reverse the selection, or just the cursor before one is started, over the
/// pane drawn at `inner`.
fn draw_selection(buf: &mut Buffer, inner: Rect, pane: &Pane, c: &Copy) {
    let (from, to) = match c.anchor {
        Some(a) if a <= c.cursor => (a, c.cursor),
        Some(a) => (c.cursor, a),
        None => (c.cursor, c.cursor),
    };
    let base = pane.scrolled_off() as isize;
    for row in 0..inner.h {
        let line = base + row as isize - pane.scroll as isize;
        if line < from.0 || line > to.0 {
            continue;
        }
        let start = if line == from.0 { from.1 } else { 0 };
        let end = if line == to.0 {
            to.1
        } else {
            inner.w.saturating_sub(1)
        };
        for col in start..=end.min(inner.w.saturating_sub(1)) {
            if let Some(cell) = buf.cell_mut((inner.x + col, inner.y + row)) {
                cell.modifier.toggle(Modifier::REVERSED);
            }
        }
    }
}

fn wants_mouse(screen: &vt100::Screen) -> bool {
    screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None
}

// ------------------------------------------------------------- overlays

fn overlay_rect(area: Rect) -> Rect {
    let w = area.w.saturating_sub(8).clamp(20, 90);
    let h = area.h.saturating_sub(4).clamp(8, 30);
    Rect::new(
        area.x + (area.w.saturating_sub(w)) / 2,
        area.y + (area.h.saturating_sub(h)) / 2,
        w.min(area.w),
        h.min(area.h),
    )
}

/// A drop shadow twice as wide as it is deep.
///
/// Terminal cells are about twice as tall as they are wide, so a one-cell L
/// reads lopsided. The second pass is the same L one column further out;
/// the union is a two-column right edge and a one-row bottom, all of it
/// outside `rect`.
fn shadow(buf: &mut Buffer, rect: Rect) {
    render::draw_shadow(buf, rect);
    render::draw_shadow(
        buf,
        Rect {
            w: rect.w.saturating_add(1),
            ..rect
        },
    );
}

/// The modal ground: a few steps off the bar background, so a modal reads as
/// lifted off the panes rather than as one more window.
///
/// Dark themes go up and light ones go down, which keeps the contrast with
/// `status.fg` in the direction it already had. A palette colour has no
/// arithmetic to do and leans on the border and the shadow instead.
///
/// Public because anything drawing inside a modal has to paint on the same
/// ground: [`crate::settings_ui::put`] resets each cell it writes.
pub fn modal_bg(cfg: &Config) -> Color {
    const STEP: u8 = 20;
    match cfg.status.bg.into() {
        Color::Rgb(r, g, b) => {
            let up = u16::from(r) + u16::from(g) + u16::from(b) < 384;
            let f = |v: u8| {
                if up {
                    v.saturating_add(STEP)
                } else {
                    v.saturating_sub(STEP)
                }
            };
            Color::Rgb(f(r), f(g), f(b))
        }
        other => other,
    }
}

/// The content rect inside the modal chrome, hint row already taken out.
///
/// `modal` and `Settings::on_mouse` both need it, so where a click lands and
/// where a row was drawn cannot drift apart.
pub fn modal_content(rect: Rect) -> Rect {
    let mut inner = modal_box(rect);
    // The hint is the first thing to go: content outranks it.
    if inner.h > 1 {
        inner.h -= 1;
    }
    inner
}

/// Everything inside the border, hint row included.
///
/// Text flush against the border is hard to read, so this is inset one cell
/// at the sides and one row under the title chip.
fn modal_box(rect: Rect) -> Rect {
    let mut b = rect.shrink(1);
    if b.w > 2 {
        b.x += 1;
        b.w -= 2;
    }
    if b.h > 2 {
        b.y += 1;
        b.h -= 1;
    }
    b
}

/// The chrome every modal wears: shadow, raised ground, heavy accent border,
/// a title chip and a dim hint on the bottom row. Returns the content rect.
///
/// One function so help, settings, the palette, the prompt, the welcome and
/// the colour picker cannot drift into six different looks.
pub fn modal(buf: &mut Buffer, rect: Rect, title: &str, hint: &str, cfg: &Config) -> Rect {
    let inner = modal_content(rect);
    if rect.w == 0 || rect.h == 0 {
        return inner;
    }
    let fg: Color = cfg.status.fg.into();
    let bg = modal_bg(cfg);
    shadow(buf, rect);
    render::clear(buf, rect, Style::default().bg(bg).fg(fg));
    render::draw_border(
        buf,
        rect,
        "",
        true,
        false,
        false,
        // Heavy glyphs: an overlay is a different kind of thing from a pane,
        // and the doubled stroke says so even when the accent colour does not.
        &crate::config::Appearance {
            border_focused: cfg.status.accent,
            border_style: crate::config::BorderStyle::Heavy,
            ..cfg.appearance.clone()
        },
    );

    // The title as a filled chip rather than accent text on the rule: it is
    // the one thing on screen that has to be found without looking for it.
    if !title.is_empty() && rect.w > 6 {
        crate::settings_ui::put(
            buf,
            rect.x + 2,
            rect.y,
            &format!("  {title}  "),
            rect.w - 4,
            Style::default()
                .bg(cfg.status.accent.into())
                .fg(cfg.status.bg.into())
                .add_modifier(Modifier::BOLD),
        );
    }

    if !hint.is_empty() && inner.h < modal_box(rect).h {
        let dim = Style::default().bg(bg).fg(fg).add_modifier(Modifier::DIM);
        let key = Style::default()
            .bg(bg)
            .fg(cfg.status.accent.into())
            .add_modifier(Modifier::BOLD);
        let mut x = inner.x;
        for (i, (k, rest)) in hint_parts(hint).into_iter().enumerate() {
            let gap = if i == 0 { "" } else { "   " };
            for (text, style) in [(gap, dim), (k, key), (rest, dim)] {
                let room = inner.right().saturating_sub(x);
                crate::settings_ui::put(buf, x, inner.bottom(), text, room, style);
                x = x.saturating_add(text.chars().count() as u16);
            }
        }
    }
    inner
}

/// A hint split into its phrases, each as (key, the rest): "Esc to close"
/// gives ("Esc", " to close"), so the keys can be lit like a keycap legend.
/// A phrase that is all words, like "any other key cancels", has no key.
fn hint_parts(hint: &str) -> Vec<(&str, &str)> {
    hint.split(", ")
        .map(|p| match p.split_once(" to ") {
            Some((k, _))
                if !k
                    .split_whitespace()
                    .any(|w| w.len() >= 3 && w.chars().all(|c| c.is_ascii_lowercase())) =>
            {
                (k, &p[k.len()..])
            }
            _ => ("", p),
        })
        .collect()
}

/// The help screen's rows: the keymap, with the tab digits folded.
fn help_rows(cfg: &Config) -> Vec<(String, String)> {
    let (map, _) = cfg.keymap();
    crate::config::fold_tab_digits(
        map.iter()
            .map(|(b, a)| (b.to_string(), a.to_string()))
            .collect(),
    )
}

fn draw_help(buf: &mut Buffer, rect: Rect, cfg: &Config, scroll: usize) {
    let map = help_rows(cfg);
    // The keymap is longer than any screen is tall, so the help scrolls
    // rather than quietly hiding the bindings past the bottom.
    let rows = modal_content(rect).h as usize;
    let hint = format!(
        "↑↓ to scroll, any other key closes, {}–{} of {}",
        (scroll + 1).min(map.len()),
        (scroll + rows).min(map.len()),
        map.len()
    );
    let inner = modal(buf, rect, "Help", &hint, cfg);
    let bg = Style::default().bg(modal_bg(cfg));
    let style = bg.fg(cfg.status.fg.into());
    let accent = bg.fg(cfg.status.accent.into()).add_modifier(Modifier::BOLD);
    // Keys right-aligned against the actions, as in the which-key popup, so
    // both columns read from the same edge.
    const KEYS: usize = 20;
    for (i, (binding, action)) in map.iter().skip(scroll).enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.y + inner.h {
            break;
        }
        let b = format!("{binding:>KEYS$}");
        crate::settings_ui::put(buf, inner.x, y, &b, inner.w, accent);
        crate::settings_ui::put(
            buf,
            inner.x + KEYS as u16 + 3,
            y,
            action,
            inner.w.saturating_sub(KEYS as u16 + 3),
            style,
        );
    }
}

/// How far `help` can scroll: the last page still fills the box.
fn help_max_scroll(cfg: &Config, area: Rect) -> usize {
    let rows = modal_content(overlay_rect(area)).h as usize;
    help_rows(cfg).len().saturating_sub(rows)
}

fn draw_palette(buf: &mut Buffer, rect: Rect, query: &LineEdit, sel: usize, cfg: &Config) {
    let hits: Vec<String> = App::palette_matches(query.text())
        .iter()
        .map(|a| a.to_string())
        .collect();
    let hint = "type to filter, ↑↓ to select, Enter to run, Esc to cancel";
    draw_list(buf, rect, ("Commands", hint), query, &hits, sel, cfg);
}

/// `path` with the home directory written as `~`.
fn tilde(path: &std::path::Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.and_then(|h| path.strip_prefix(h).ok().map(PathBuf::from)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// A filter field over a list, as the palette and `choose-pane` draw it.
fn draw_list(
    buf: &mut Buffer,
    rect: Rect,
    (title, hint): (&str, &str),
    query: &LineEdit,
    items: &[String],
    sel: usize,
    cfg: &Config,
) {
    let inner = modal(buf, rect, title, hint, cfg);
    // As in draw_prompt: no interior, so set_stringn would write outside it.
    if inner.w == 0 || inner.h == 0 {
        return;
    }
    let style = Style::default().fg(cfg.status.fg.into());
    let sel_style = Style::default()
        .fg(cfg.status.bg.into())
        .bg(cfg.status.accent.into());
    buf.set_stringn(
        inner.x,
        inner.y,
        format!("> {}", query.text()),
        inner.w as usize,
        Style::default()
            .fg(cfg.status.accent.into())
            .add_modifier(Modifier::BOLD),
    );
    query.draw_caret(buf, inner.x + 2, inner.y, inner.right());
    let sel = sel.min(items.len().saturating_sub(1));
    // Scroll just far enough to keep the selection on screen.
    let room = inner.h.saturating_sub(2).max(1) as usize;
    let first = (sel + 1).saturating_sub(room);
    for (i, a) in items.iter().enumerate().skip(first) {
        let y = inner.y + 2 + (i - first) as u16;
        if y >= inner.y + inner.h {
            break;
        }
        let s = if i == sel { sel_style } else { style };
        let line = format!(" {:<width$}", a, width = inner.w as usize - 1);
        buf.set_stringn(inner.x, y, line, inner.w as usize, s);
    }
}

/// The items whose text has every letter of `query` in order, any case,
/// best first; ties keep the order they came in. An empty query keeps all.
fn fuzzy_filter<T>(query: &str, items: impl Iterator<Item = (T, String)>) -> Vec<T> {
    let mut hits: Vec<(i32, T)> = items
        .filter_map(|(t, text)| fuzzy_score(query, &text).map(|s| (s, t)))
        .collect();
    hits.sort_by_key(|(s, _)| -s);
    hits.into_iter().map(|(_, t)| t).collect()
}

/// `None` unless every letter of `query` is in `text` in order. A letter
/// that follows the one before it, or starts a word, scores more than one
/// found after a gap. The best of all the ways the letters line up wins.
fn fuzzy_score(query: &str, text: &str) -> Option<i32> {
    let low = |c: char| c.to_lowercase().next().unwrap_or(c);
    let q: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(low)
        .collect();
    let t: Vec<char> = text.chars().collect();
    let start = |k: usize| {
        if k == 0 || !t[k - 1].is_alphanumeric() {
            3
        } else {
            0
        }
    };
    let Some((first, rest)) = q.split_first() else {
        return Some(0);
    };
    // at[k]: the best score so far with the latest query letter on t[k].
    let mut at: Vec<Option<i32>> = (0..t.len())
        .map(|k| (low(t[k]) == *first).then(|| 1 + start(k)))
        .collect();
    for &c in rest {
        let mut gap = None; // best of at[..k - 1]
        let mut next = vec![None; t.len()];
        for k in 0..t.len() {
            if k >= 2 {
                gap = gap.max(at[k - 2]);
            }
            if low(t[k]) == c {
                let run = k.checked_sub(1).and_then(|p| at[p]).map(|s| s + 4);
                next[k] = run.max(gap).map(|s| s + 1 + start(k));
            }
        }
        at = next;
    }
    at.into_iter().flatten().max()
}

fn draw_prompt(buf: &mut Buffer, area: Rect, label: &str, input: &LineEdit, cfg: &Config) {
    let w = area.w.min(60);
    // Five rows: border, the field, a blank, the hint, border.
    let h = 5.min(area.h);
    let rect = Rect::new(
        area.x + (area.w - w) / 2,
        area.y + area.h.saturating_sub(h) / 2,
        w,
        h,
    );
    let inner = modal(buf, rect, label, "Enter to confirm, Esc to cancel", cfg);
    // A 1-row area leaves the border with no interior; set_stringn would then
    // write outside the buffer.
    if inner.h == 0 {
        return;
    }
    buf.set_stringn(
        inner.x,
        inner.y,
        input.text(),
        inner.w as usize,
        Style::default().fg(cfg.status.fg.into()),
    );
    input.draw_caret(buf, inner.x, inner.y, inner.right());
}

/// ctrl+n and ctrl+p as Down and Up, ctrl+g as Esc. Text fields have no use
/// for these, so every list in an overlay gets them for free.
fn emacs_arrows(ev: KeyEvent) -> KeyEvent {
    if ev.modifiers != KeyModifiers::CONTROL {
        return ev;
    }
    let code = match ev.code {
        KeyCode::Char('n') => KeyCode::Down,
        KeyCode::Char('p') => KeyCode::Up,
        KeyCode::Char('g') => KeyCode::Esc,
        _ => return ev,
    };
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// Fold freshly captured images into the standing set for a pane.
fn merge_images(standing: &mut Vec<Image>, new: Vec<Image>) {
    for image in new {
        graphics::hold(standing, image);
    }
}

// ------------------------------------------------------------- tests

/// vi's three kinds of character: 0 blank, 1 punctuation, 2 word.
fn char_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' || !c.is_ascii() {
        2
    } else {
        1
    }
}

/// A position in a pane's text that steps a cell at a time, through
/// history and across rows, reading each row once. A row that did not wrap
/// ends in an extra blank, so a word never runs on into the next line.
struct Walk<'a> {
    pane: &'a mut Pane,
    line: isize,
    col: usize,
    row: Vec<u8>,
}

impl Walk<'_> {
    fn load(&mut self, line: isize) -> bool {
        let Some((chars, wrapped)) = self.pane.line_chars(line) else {
            return false;
        };
        self.row = chars.into_iter().map(char_class).collect();
        if !wrapped {
            self.row.push(0);
        }
        self.line = line;
        true
    }

    fn class(&self) -> u8 {
        self.row[self.col]
    }

    fn step(&mut self, forward: bool) -> bool {
        if forward && self.col + 1 < self.row.len() {
            self.col += 1;
        } else if !forward && self.col > 0 {
            self.col -= 1;
        } else if self.load(self.line + if forward { 1 } else { -1 }) {
            self.col = if forward { 0 } else { self.row.len() - 1 };
        } else {
            return false;
        }
        true
    }

    /// Step past every cell of class `c`. False if the text ran out first.
    fn skip(&mut self, c: u8, forward: bool) -> bool {
        while self.class() == c {
            if !self.step(forward) {
                return false;
            }
        }
        true
    }

    /// Move to the last cell of the run under the walk, that way.
    fn end_of_run(&mut self, forward: bool) {
        let c = self.class();
        while self.step(forward) {
            if self.class() != c {
                self.step(!forward);
                break;
            }
        }
    }
}

/// vi's `w`, `b` and `e` from `at`, a (line, column) as copy mode counts
/// them. With no word that way the cursor stays where it is.
fn word_motion(pane: &mut Pane, at: (isize, u16), key: char) -> (isize, u16) {
    let mut w = Walk {
        pane,
        line: at.0,
        col: at.1 as usize,
        row: vec![],
    };
    if !w.load(at.0) || w.col >= w.row.len() {
        return at;
    }
    let found = match key {
        'w' => {
            let c = w.class();
            (c == 0 || w.skip(c, true)) && w.skip(0, true)
        }
        'e' => w.step(true) && w.skip(0, true),
        _ => w.step(false) && w.skip(0, false),
    };
    if !found {
        return at;
    }
    if key != 'w' {
        w.end_of_run(key == 'e');
    }
    (w.line, w.col as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{General, TitlePosition};
    use crossterm::event::KeyModifiers;
    use ratatui::backend::TestBackend;

    /// A `Host` with a scripted event queue: an empty queue is a gone source,
    /// which is how these tests end a `main_loop` without a real terminal.
    #[derive(Default)]
    struct FakeHost {
        events: std::collections::VecDeque<Event>,
        out: Vec<u8>,
        polls: usize,
    }

    impl FakeHost {
        fn with(events: Vec<Event>) -> FakeHost {
            FakeHost {
                events: events.into(),
                ..Default::default()
            }
        }
    }

    impl Host for FakeHost {
        fn poll(&mut self, _timeout: Duration) -> Result<Option<Event>> {
            self.polls += 1;
            self.events
                .pop_front()
                .map(Some)
                .ok_or_else(|| anyhow::anyhow!("source gone"))
        }

        fn passthrough(&mut self, bytes: &[u8]) -> Result<()> {
            self.out.extend_from_slice(bytes);
            Ok(())
        }
    }

    fn key(c: char, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), mods))
    }

    /// An app with one tab and one pane. `cat` is a cheap child that stays
    /// alive without writing anything, so nothing races with the assertions.
    fn app() -> App {
        let cfg = Config {
            general: General {
                shell: "/bin/cat".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        App::new(cfg, PathBuf::from("/dev/null"), Rect::new(0, 0, 80, 24)).expect("spawn app")
    }

    fn img(row: u16, col: u16, tag: u8) -> Image {
        Image {
            row,
            col,
            bytes: vec![tag],
        }
    }

    #[test]
    fn a_redrawn_image_replaces_the_one_at_that_cell() {
        let mut standing = vec![];
        for tag in 0..20 {
            merge_images(&mut standing, vec![img(3, 4, tag)]);
        }
        assert_eq!(standing.len(), 1, "one cell accumulated {standing:?}");
        assert_eq!(standing[0].bytes, vec![19], "kept a stale image");

        // A different cell is a different placement, not a replacement.
        merge_images(&mut standing, vec![img(3, 5, 99)]);
        assert_eq!(standing.len(), 2);
    }

    #[test]
    fn a_kitty_image_is_kept_with_the_placement_that_draws_it() {
        let kitty = |row, keys: &str| Image {
            row,
            col: 0,
            bytes: format!("\x1b_G{keys}\x1b\\").into_bytes(),
        };
        let held = |new: &[Image]| {
            let mut standing = vec![];
            // One pump at a time, as frames arrive.
            for i in new {
                merge_images(&mut standing, vec![i.clone()]);
            }
            standing
        };
        // Both images sent from one cell, then placed: one there, one below.
        let (send1, send2) = (kitty(0, "a=t,i=1;AA"), kitty(0, "i=2;BB"));
        let (place1, place2) = (kitty(0, "a=p,i=1"), kitty(5, "a=p,i=2"));
        let all = [send1, send2.clone(), place1, place2.clone()];
        assert_eq!(held(&all), all);
        // A new image under the same id replaces the old one.
        let again = kitty(3, "a=t,i=2;CC");
        assert_eq!(
            held(&[send2, again.clone(), place2.clone()]),
            [again, place2]
        );
        // Images that nothing places do not pile up.
        let many: Vec<Image> = (0..100)
            .map(|n| kitty(0, &format!("a=t,i={n};AA")))
            .collect();
        assert!(held(&many).len() < 20);
    }

    #[test]
    fn a_tab_that_closes_under_its_rename_prompt_does_not_name_another() {
        let mut a = app();
        a.dispatch(Action::NewTab).unwrap();
        let dies = a.focus();
        a.dispatch(Action::RenameTab).unwrap();
        a.close_pane(dies);
        a.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
            .unwrap();
        a.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert!(!a.tabs[0].renamed, "named {:?}", a.tabs[0].name);
    }

    #[test]
    fn a_missing_config_opens_the_welcome_and_answering_it_writes_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ttmux.toml");
        let cfg = Config {
            general: General {
                shell: "/bin/cat".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut a = App::new(cfg, path.clone(), Rect::new(0, 0, 80, 24)).unwrap();
        assert!(matches!(a.overlay, Overlay::Welcome(_)));

        // Pick the tmux preset, then dismiss the closing screen.
        a.on_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(a.cfg.general.keys_preset, crate::config::KeysPreset::Tmux);
        assert!(path.exists(), "the choice was not written");
        a.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert!(matches!(a.overlay, Overlay::None));

        // The written file is what suppresses the picker next launch.
        let again = App::new(Config::load(&path).unwrap(), path, Rect::new(0, 0, 80, 24)).unwrap();
        assert!(matches!(again.overlay, Overlay::None));
    }

    #[test]
    fn the_rename_prompt_takes_readline_keys() {
        let mut a = app();
        a.tab_mut().name = "old name".into();
        a.dispatch(Action::RenameTab).unwrap();
        // Ctrl-A then Ctrl-K: go to the front and wipe the rest.
        a.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .unwrap();
        a.on_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL))
            .unwrap();
        for c in "new".chars() {
            a.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                .unwrap();
        }
        a.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(a.tabs[a.tab].name, "new");
    }

    #[test]
    fn ctrl_n_and_ctrl_p_walk_the_palette_and_ctrl_g_closes_it() {
        let mut a = app();
        a.dispatch(Action::CommandPalette).unwrap();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        for c in "nnnp".chars() {
            a.on_key(ctrl(c)).unwrap();
        }
        assert!(matches!(a.overlay, Overlay::Palette { sel: 2, .. }));
        for _ in 0..1000 {
            a.on_key(ctrl('n')).unwrap();
        }
        a.on_key(ctrl('p')).unwrap();
        let Overlay::Palette { sel, .. } = a.overlay else {
            panic!()
        };
        assert_eq!(sel, App::palette_matches("").len() - 2);
        a.on_key(ctrl('g')).unwrap();
        assert!(matches!(a.overlay, Overlay::None));
    }

    #[test]
    fn fuzzy_score_wants_every_letter_in_order_and_ranks_runs_first() {
        assert!(fuzzy_score("nt", "new-tab").is_some());
        assert!(fuzzy_score("NT", "new-tab").is_some());
        assert!(fuzzy_score("tn", "new-tab").is_none());
        assert_eq!(fuzzy_score("", "anything"), Some(0));
        let hits = fuzzy_filter(
            "tab",
            ["split down", "next-tab", "t-a-b"]
                .into_iter()
                .map(|s| (s, s.into())),
        );
        assert_eq!(hits, ["next-tab", "t-a-b"]);
    }

    #[test]
    fn choose_pane_lists_the_tree_and_jumps_to_the_pick() {
        let mut a = app();
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        a.dispatch(Action::NewTab).unwrap();
        a.tabs[0].name = "logs".into();
        a.tabs[0].renamed = true;
        let target = a.tabs[0].layout.ids()[1];

        a.dispatch(Action::ChoosePane).unwrap();
        let Overlay::Switch { rows, sel, .. } = &a.overlay else {
            panic!()
        };
        // Tab 1's own row, its two panes, then tab 2 as one row.
        let shape: Vec<_> = rows.iter().map(|r| (r.tab, r.pane.is_some())).collect();
        assert_eq!(shape, [(0, false), (0, true), (0, true), (1, true)]);
        assert!(rows[2].text.starts_with("   1.2  "), "{:?}", rows[2].text);
        assert_eq!(*sel, 3, "opens on the pane you are in");

        // The tab's name finds its panes; "1.2" picks the second.
        for c in "logs1.2".chars() {
            a.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                .unwrap();
        }
        a.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert!(matches!(a.overlay, Overlay::None));
        assert_eq!(a.tab, 0);
        assert_eq!(a.focus(), target);
        assert_eq!(a.last_tab, Some(1), "last-tab comes back here");
    }

    #[test]
    fn choose_pane_finds_its_pick_after_an_earlier_tab_closed() {
        // The row of a tab with two panes, then the row of its first pane.
        for (row, name) in [(2, "tab"), (3, "pane")] {
            let mut a = app();
            a.dispatch(Action::NewTab).unwrap();
            a.dispatch(Action::NewTab).unwrap();
            a.dispatch(Action::Split(Dir::Right)).unwrap();
            a.dispatch(Action::NewTab).unwrap();
            let want = a.tabs[2].layout.ids();

            a.dispatch(Action::ChoosePane).unwrap();
            let Overlay::Switch { sel, .. } = &mut a.overlay else {
                panic!()
            };
            *sel = row;
            // The shell in tab 1 exits while the list is open.
            let gone = a.tabs[0].focus;
            a.close_pane(gone);
            a.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            assert_eq!(a.tabs[a.tab].layout.ids(), want, "picked the {name}");
            assert!(want.contains(&a.focus()), "typing goes to no pane here");
        }
    }

    #[test]
    fn choose_pane_ignores_a_pick_that_has_exited() {
        let mut a = app();
        let gone = a.focus();
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        let left = a.focus();
        a.dispatch(Action::ChoosePane).unwrap();
        let Overlay::Switch { sel, .. } = &mut a.overlay else {
            panic!()
        };
        *sel = 1;
        a.close_pane(gone);
        a.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(a.focus(), left, "typing goes to a pane that is gone");
    }

    #[test]
    fn the_rename_pane_prompt_names_the_pane_not_the_tab() {
        let mut a = app();
        a.dispatch(Action::RenamePane).unwrap();
        // The prompt starts on the current title, so clear it first.
        a.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
            .unwrap();
        for c in "logs".chars() {
            a.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                .unwrap();
        }
        a.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        let id = a.focus();
        // An override is what outlasts an escape sequence from the program.
        assert_eq!(a.slots[&id].pane.title_override.as_deref(), Some("logs"));
        assert!(!a.tabs[0].renamed);
    }

    #[test]
    fn the_progress_bar_follows_the_active_busy_tab() {
        let mut a = app();
        let id = a.focus();
        let bar = Progress {
            state: 3,
            percent: None,
        };
        let pane = &mut a.slots.get_mut(&id).unwrap().pane;
        pane.set_progress(bar);
        assert_eq!(pane.progress(), None, "a shell at its prompt");
        pane.start_command = Some("cat".into());
        assert_eq!(a.wanted_progress(), None, "the tab is not busy");
        let mut host = FakeHost::default();
        a.update_agents(&mut host).unwrap();
        assert_eq!(a.slots[&id].state, AgentState::Busy, "progress is busy");
        assert_eq!(a.wanted_progress(), Some(bar));
        a.cfg.general.progress_bar = false;
        assert_eq!(a.wanted_progress(), None, "turned off");
        a.cfg.general.progress_bar = true;
        a.dispatch(Action::NewTab).unwrap();
        assert_eq!(a.wanted_progress(), None, "a background tab");
    }

    #[test]
    fn a_settings_change_is_on_disk_before_esc() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app();
        a.cfg_path = dir.path().join("ttmux.toml");
        a.overlay = Overlay::Settings(Settings::new());
        let press = |a: &mut App, code| {
            a.on_key(KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
        };
        press(&mut a, KeyCode::Right);
        press(&mut a, KeyCode::Down);
        press(&mut a, KeyCode::Down);
        press(&mut a, KeyCode::Enter); // mouse
        assert!(!Config::load(&a.cfg_path).unwrap().general.mouse);
        press(&mut a, KeyCode::Esc);
        assert!(
            matches!(a.overlay, Overlay::Settings(_)),
            "back to the list"
        );
        press(&mut a, KeyCode::Esc);
        assert!(matches!(a.overlay, Overlay::None));
    }

    #[test]
    fn a_busy_tab_spins_until_the_spinner_is_turned_off() {
        let mut a = app();
        let id = a.focus();
        assert_eq!(a.tab_spinner(&a.tabs[0]), None);
        a.slots.get_mut(&id).unwrap().state = AgentState::Busy;
        let f = a.tab_spinner(&a.tabs[0]).expect("a busy tab spins");
        assert!(a.cfg.agents.busy_spinner.frames().contains(&f));
        a.cfg.agents.busy_spinner = crate::config::BusySpinner::None;
        assert_eq!(a.tab_spinner(&a.tabs[0]), None);
    }

    #[test]
    fn each_pane_border_carries_its_own_mark() {
        let mut a = app();
        let id = a.focus();
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        let other = a.focus();
        let label = |a: &App, id| a.pane_label(&a.slots[&id]);
        let title = a.slots[&id].pane.border_title();
        for (state, mark) in [(AgentState::Attention, "●"), (AgentState::Done, "✓")] {
            a.slots.get_mut(&id).unwrap().state = state;
            assert_eq!(label(&a, id), format!("{mark} {title}"));
        }
        assert_eq!(label(&a, other), a.slots[&other].pane.border_title());
        a.slots.get_mut(&id).unwrap().state = AgentState::Busy;
        let l = label(&a, id);
        assert!(a
            .cfg
            .agents
            .busy_spinner
            .frames()
            .iter()
            .any(|f| l == format!("{f} {title}")));
        a.cfg.agents.busy_spinner = crate::config::BusySpinner::None;
        assert_eq!(label(&a, id), format!("◐ {title}"));
    }

    #[test]
    fn a_pane_title_names_the_tab_only_while_the_tab_has_one_pane() {
        let mut a = app();
        let id = a.focus();
        a.slots.get_mut(&id).unwrap().pane.title_override = Some("vim".into());
        assert_eq!(a.tab_label(0, &a.tabs[0]), "1:vim");

        a.dispatch(Action::Split(Dir::Right)).unwrap();
        // The title belongs to a pane now, so the tab keeps its number.
        assert_eq!(a.tab_label(0, &a.tabs[0]), "1");
    }

    #[test]
    fn typing_into_a_pane_asks_for_no_repaint_but_a_command_does() {
        let mut a = app();
        // A wasted frame per keystroke is what this costs when it regresses.
        assert!(
            !a.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
                .unwrap(),
            "a key bound to nothing goes to the pane"
        );
        assert!(
            a.on_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
                .unwrap(),
            "the prefix shows in the status bar"
        );
    }

    #[test]
    fn a_gap_leaves_the_title_where_the_mouse_can_grab_it() {
        let press = MouseEventKind::Down(MouseButton::Left);
        for gap in [0, 1, 2] {
            let mut a = app();
            a.cfg.appearance.gap = gap;
            a.dispatch(Action::Split(Dir::Right)).unwrap();
            let id = a.focus();
            // The title is on the border, and the border is inside the gap.
            let title = |a: &App| a.frame(id, a.tabs[0].layout.rect_of(id).unwrap()).0;
            let r = title(&a);
            mouse_at(&mut a, press, r.x + 3, r.y);
            assert!(a.tabs[0].layout.dragged_pane().is_some(), "tile, gap {gap}");
            mouse_at(&mut a, RELEASE, r.x + 3, r.y);

            a.dispatch(Action::ToggleFloat).unwrap();
            let r = title(&a);
            mouse_at(&mut a, press, r.x + 3, r.y);
            assert!(
                a.tabs[0].layout.dragged_pane().is_some(),
                "float, gap {gap}"
            );
            mouse_at(&mut a, RELEASE, r.x + 3, r.y);

            // And its corner resizes it.
            mouse_at(&mut a, press, r.right() - 1, r.bottom() - 1);
            assert!(a.tabs[0].layout.dragging(), "corner, gap {gap}");
        }
    }

    #[test]
    fn frame_and_inner_agree() {
        let mut a = app();
        let id = a.focus();
        let tile = Rect::new(0, 0, 20, 10);

        a.cfg.appearance.gap = 1;
        let (framed, inner) = a.frame(id, tile);
        assert_eq!(framed, Rect::new(1, 1, 18, 8));
        assert_eq!(inner, Rect::new(2, 2, 16, 6));
        assert_eq!(inner, a.inner(id, tile));

        a.cfg.appearance.gap = 0;
        let (framed, inner) = a.frame(id, tile);
        assert_eq!(framed, tile);
        assert_eq!(inner, Rect::new(1, 1, 18, 8));
        assert_eq!(inner, a.inner(id, tile));

        a.cfg.appearance.gap = 1;
        a.cfg.appearance.border_style = BorderStyle::None;
        let (framed, inner) = a.frame(id, tile);
        assert_eq!(framed, Rect::new(1, 1, 18, 8));
        assert_eq!(inner, Rect::new(1, 1, 18, 8));
        assert_eq!(inner, a.inner(id, tile));
    }

    #[test]
    fn a_divider_costs_a_pane_only_the_sides_that_face_another_pane() {
        let mut a = app();
        a.cfg.appearance.border_style = BorderStyle::Divider;
        let left = a.focus();
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        let right = a.focus();

        let rect = |id| a.tabs[a.tab].layout.rect_of(id).unwrap();
        // The left pane touches the edge of the tab on three sides and keeps
        // every cell; the right pane pays for the one line between them.
        assert_eq!(a.inner(left, rect(left)), rect(left));
        let r = rect(right);
        assert_eq!(a.inner(right, r), Rect::new(r.x + 1, r.y, r.w - 1, r.h));
    }

    #[test]
    fn close_pane_finds_the_owning_tab() {
        let mut a = app();
        a.new_tab(None).unwrap();
        a.new_tab(None).unwrap();
        let tab0_pane = a.tabs[0].layout.ids()[0];
        let tab1_pane = a.tabs[1].layout.ids()[0];
        a.select_tab(0);

        // Removing a later tab must not shift the selection.
        a.close_tab_at(2);
        assert_eq!(a.tab, 0);
        assert_eq!(a.tabs.len(), 2);

        a.close_pane(tab1_pane);
        assert_eq!(a.tabs.len(), 1);
        assert_eq!(a.tabs[0].layout.ids(), vec![tab0_pane]);
        assert_eq!(a.tabs[0].focus, tab0_pane);
        assert!(a.tab < a.tabs.len());
        for t in &a.tabs {
            for id in t.layout.ids() {
                assert!(a.slots.contains_key(&id), "orphan pane {id} in a layout");
            }
        }
    }

    /// Run one scripting command, as the CLI would.
    fn run(a: &mut App, line: &str) -> Result<String> {
        let words: Vec<String> = line.split_whitespace().map(String::from).collect();
        a.script(crate::script::parse(&words[0], &words[1..])?)
    }

    #[test]
    fn every_set_option_example_in_the_help_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app();
        a.cfg_path = dir.path().join("ttmux.toml");
        let help = crate::script::COMMANDS.iter().flat_map(|c| c.examples);
        // The ones with a quoted value or a pane of their own need a shell.
        let plain = |e: &&&str| e.contains(" set-option ") && !e.contains(['\'', '"', '%']);
        for e in help.filter(plain) {
            let line = e.strip_prefix("ttmux ").unwrap();
            run(&mut a, line).unwrap_or_else(|err| panic!("{e}: {err}"));
        }
    }

    #[test]
    fn a_detached_split_or_window_leaves_focus_alone() {
        let mut a = app();
        let first = a.focus();
        let out = run(&mut a, "split-window -d -h").unwrap();
        assert_eq!(a.tabs[0].layout.ids().len(), 2);
        assert_eq!(a.focus(), first);
        assert_ne!(out, format!("%{first}"));

        run(&mut a, "new-window -d").unwrap();
        assert_eq!(a.tabs.len(), 2);
        assert_eq!(a.tab, 0);
        assert_eq!(a.focus(), first);

        // Splitting a pane in another window neither moves there nor
        // changes which pane that window has focused.
        let other = a.tabs[1].focus;
        run(&mut a, &format!("split-window -d -t %{other}")).unwrap();
        assert_eq!((a.tab, a.focus()), (0, first));
        assert_eq!(a.tabs[1].focus, other);
        assert_eq!(a.tabs[1].layout.ids().len(), 2);

        // Without -d the new pane takes focus, as before.
        let out = run(&mut a, "split-window").unwrap();
        assert_eq!(format!("%{}", a.focus()), out);
    }

    #[test]
    fn a_window_named_with_a_number_is_found_by_it() {
        let mut a = app();
        run(&mut a, "new-window -d -n 404").unwrap();
        run(&mut a, "new-window -d -n 1").unwrap();
        run(&mut a, "select-window -t 404").unwrap();
        assert_eq!(a.tab, 1);
        // A window's own number comes first.
        run(&mut a, "select-window -t 1").unwrap();
        assert_eq!(a.tab, 0);
        assert!(run(&mut a, "select-window -t 9").is_err());
    }

    #[test]
    fn last_window_goes_back_from_a_window_just_opened() {
        let mut a = app();
        let first = a.focus();
        run(&mut a, "new-window").unwrap();
        run(&mut a, "last-window").unwrap();
        assert_eq!(a.focus(), first, "stayed on the new window");
        // Back again, and a window opened behind the view changes nothing.
        run(&mut a, "new-window -d").unwrap();
        run(&mut a, "last-window").unwrap();
        assert_eq!(a.tab, 1);
    }

    #[test]
    fn focus_comes_back_to_the_pane_it_left() {
        // The layout from issue #3: one tall pane left, two stacked right.
        let mut a = app();
        let left = a.focus();
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        let tr = a.focus();
        a.dispatch(Action::Split(Dir::Down)).unwrap();
        let br = a.focus();
        for from in [br, tr, br] {
            a.set_focus(from);
            a.dispatch(Action::Focus(Dir::Left)).unwrap();
            assert_eq!(a.focus(), left);
            a.dispatch(Action::Focus(Dir::Right)).unwrap();
            assert_eq!(a.focus(), from);
        }
        a.dispatch(Action::LastPane).unwrap();
        assert_eq!(a.focus(), left);
        a.dispatch(Action::LastPane).unwrap();
        assert_eq!(a.focus(), br);
        // A closed pane is not somewhere to go back to.
        a.close_pane(left);
        a.dispatch(Action::LastPane).unwrap();
        assert_eq!(a.focus(), br);
    }

    #[test]
    fn moving_focus_off_a_zoomed_pane_unzooms() {
        let mut a = app();
        let first = a.focus();
        a.split(Dir::Right, None).unwrap();
        let second = a.focus();
        assert_ne!(first, second);

        a.tab_mut().layout.set_zoom(Some(first));
        a.set_focus(second);
        assert_eq!(a.tabs[0].layout.zoomed, None);
        assert_eq!(a.focus(), second);

        a.tab_mut().layout.set_zoom(Some(first));
        a.set_focus(first);
        assert_eq!(a.tabs[0].layout.zoomed, Some(first));
    }

    #[test]
    fn a_split_refused_while_zoomed_leaves_the_pane_the_size_it_is_drawn() {
        let mut a = app();
        while a.split(Dir::Down, None).unwrap().is_some() {}
        let id = a.focus();
        a.dispatch(Action::ToggleZoom).unwrap();
        a.dispatch(Action::Split(Dir::Down)).unwrap();
        let drawn = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap());
        let pane = &a.slots[&id].pane;
        assert_eq!((pane.cols, pane.rows), (drawn.w, drawn.h));
        assert_eq!(a.tabs[0].layout.zoomed, Some(id), "nothing was split");
    }

    #[test]
    fn disabling_agents_clears_their_state() {
        let mut a = app();
        for slot in a.slots.values_mut() {
            slot.state = AgentState::Attention;
        }
        let mut cfg = a.cfg.clone();
        cfg.agents.enabled = false;
        a.apply_config(cfg);
        assert!(a.slots.values().all(|s| s.state == AgentState::Idle));
    }

    #[test]
    fn prompt_survives_a_short_area() {
        let cfg = Config::default();
        for h in [1, 2, 3, 4, 5] {
            let area = Rect::new(0, 0, 20, h);
            let mut buf = Buffer::empty(area.into());
            draw_prompt(&mut buf, area, "rename", &LineEdit::new("x"), &cfg);
        }
    }

    #[test]
    fn the_prompt_cursor_does_not_push_the_text_along() {
        // A caret glyph took a column, so ctrl+a looked like it put a space
        // in front of the name.
        let cfg = Config::default();
        let area = Rect::new(0, 0, 40, 5);
        let draw = |input: &LineEdit| {
            let mut buf = Buffer::empty(area.into());
            draw_prompt(&mut buf, area, "rename", input, &cfg);
            buf
        };
        let mut input = LineEdit::new("xyz");
        let at_end = draw(&input);
        input.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        let at_front = draw(&input);
        let text = |buf: &Buffer| -> Vec<String> {
            buf.content()
                .iter()
                .map(|c| c.symbol().to_string())
                .collect()
        };
        assert_eq!(text(&at_front), text(&at_end));
        let reversed = |buf: &Buffer| -> Vec<String> {
            buf.content()
                .iter()
                .filter(|c| c.modifier.contains(Modifier::REVERSED))
                .map(|c| c.symbol().to_string())
                .collect()
        };
        assert_eq!(reversed(&at_front), ["x"]);
        assert_eq!(reversed(&at_end), [" "]);
    }

    #[test]
    fn each_modal_says_how_to_leave_it() {
        // Every modal is a dead end without its hint: nothing else on screen
        // says which key gets out.
        let cfg = Config::default();
        let area = Rect::new(0, 0, 80, 24);
        let read = |buf: &Buffer| -> String { buf.content().iter().map(|c| c.symbol()).collect() };

        let mut buf = Buffer::empty(area.into());
        draw_help(&mut buf, overlay_rect(area), &cfg, 0);
        assert!(read(&buf).contains("any other key closes"), "help");

        let mut buf = Buffer::empty(area.into());
        draw_palette(&mut buf, overlay_rect(area), &LineEdit::default(), 0, &cfg);
        assert!(read(&buf).contains("Enter to run"), "palette");

        let mut buf = Buffer::empty(area.into());
        draw_prompt(&mut buf, area, "rename tab", &LineEdit::new("x"), &cfg);
        assert!(read(&buf).contains("Esc to cancel"), "prompt");

        let mut buf = Buffer::empty(area.into());
        Settings::new().draw(&mut buf, overlay_rect(area), &cfg);
        let text = read(&buf);
        assert!(text.contains("Esc to close"), "settings");
        assert_eq!(text.matches("Esc to close").count(), 1, "stacked hints");

        let mut buf = Buffer::empty(area.into());
        let w = crate::onboarding::Welcome::new();
        let inner = modal(&mut buf, overlay_rect(area), w.title(), w.hint(), &cfg);
        w.draw(&mut buf, inner, &cfg);
        let text = read(&buf);
        assert!(text.contains("Enter to confirm"), "welcome");
        assert_eq!(text.matches("Enter to confirm").count(), 1, "stacked hints");
    }

    #[test]
    fn palette_survives_a_zero_width_panel() {
        let cfg = Config::default();
        let area = Rect::new(0, 0, 2, 5);
        let mut buf = Buffer::empty(area.into());
        draw_palette(&mut buf, overlay_rect(area), &LineEdit::default(), 0, &cfg);
    }

    #[test]
    fn overlays_hide_the_panes_behind_them() {
        // Overlays are painted over panes already in the buffer, so every cell
        // inside one must be overwritten -- restyling alone leaves the pane's
        // text showing through the overlay's gaps.
        let cfg = Config::default();
        let area = Rect::new(0, 0, 80, 24);
        let rect = overlay_rect(area);
        let filled = || {
            let mut buf = Buffer::empty(area.into());
            for y in area.y..area.bottom() {
                for x in area.x..area.right() {
                    buf.cell_mut((x, y)).unwrap().set_symbol("X");
                }
            }
            buf
        };
        let assert_opaque = |buf: &Buffer, name: &str| {
            for y in rect.y..rect.bottom() {
                for x in rect.x..rect.right() {
                    let sym = buf.cell((x, y)).unwrap().symbol();
                    assert_ne!(sym, "X", "{name} leaked the pane at {x},{y}");
                }
            }
        };

        let mut buf = filled();
        draw_help(&mut buf, rect, &cfg, 0);
        assert_opaque(&buf, "help");

        let mut buf = filled();
        draw_palette(&mut buf, rect, &LineEdit::default(), 0, &cfg);
        assert_opaque(&buf, "palette");

        let mut buf = filled();
        Settings::new().draw(&mut buf, rect, &cfg);
        assert_opaque(&buf, "settings");
    }

    #[test]
    fn a_click_with_an_overlay_open_does_not_reach_the_panes_under_it() {
        for open in [
            Action::CommandPalette,
            Action::ChoosePane,
            Action::RenamePane,
            Action::CommandLine,
            Action::ToggleHelp,
        ] {
            let mut a = app();
            a.dispatch(Action::Split(Dir::Right)).unwrap();
            let id = a.focus();
            let name = open.to_string();
            a.dispatch(open).unwrap();
            mouse_at(&mut a, MouseEventKind::Down(MouseButton::Left), 5, 10);
            mouse_at(&mut a, RELEASE, 5, 10);
            assert_eq!(a.focus(), id, "{name}: Enter would act on another pane");
        }
    }

    #[test]
    fn a_pane_held_when_an_overlay_opens_can_still_be_let_go() {
        for open in [Action::ToggleSettings, Action::CommandPalette] {
            let (mut a, ..) = app_holding_a_pane();
            a.dispatch(open).unwrap();
            mouse_at(&mut a, RELEASE, 60, 10);
            assert!(!a.tabs[0].layout.dragging());
        }
    }

    #[test]
    fn overlays_use_a_heavy_border_whatever_the_panes_use() {
        // The doubled stroke is what tells an overlay apart from a pane, so it
        // must not follow the configured pane border style.
        let mut cfg = Config::default();
        cfg.appearance.border_style = crate::config::BorderStyle::Curved;
        let area = Rect::new(0, 0, 80, 24);
        let rect = overlay_rect(area);
        let corner = |buf: &Buffer| buf.cell((rect.x, rect.y)).unwrap().symbol().to_string();

        let mut buf = Buffer::empty(area.into());
        draw_help(&mut buf, rect, &cfg, 0);
        assert_eq!(corner(&buf), "\u{250f}", "help");

        let mut buf = Buffer::empty(area.into());
        Settings::new().draw(&mut buf, rect, &cfg);
        assert_eq!(corner(&buf), "\u{250f}", "settings");
    }

    #[test]
    fn detach_is_an_action_and_exits_without_quitting() {
        assert_eq!("detach".parse(), Ok(Action::Detach));
        assert_eq!(Action::Detach.to_string(), "detach");
        assert!(ALL_ACTIONS.contains(&Action::Detach));

        let mut a = app();
        a.dispatch(Action::Detach).unwrap();
        assert_eq!(a.exit(), Some(Exit::Detached));
        assert!(!a.quit, "detach must not tear the session down");

        let mut a = app();
        a.dispatch(Action::Quit).unwrap();
        assert_eq!(a.exit(), Some(Exit::Quit));
    }

    #[test]
    fn joining_the_last_pane_of_a_window_does_not_land_on_a_gone_tab() {
        // The source window empties and is removed, so every index above it
        // shifts. Three windows, because with two the arithmetic lands on
        // the right answer by accident.
        let mut a = app();
        a.dispatch(Action::NewTab).unwrap();
        a.dispatch(Action::NewTab).unwrap();
        a.select_tab(1);
        assert_eq!(a.tabs.len(), 3);
        let id = a.focus();

        a.move_pane_to_tab(id, 2, false).unwrap();
        assert_eq!(a.tabs.len(), 2, "the emptied window is gone");
        assert_eq!(a.tab, 1, "the view follows the pane, not the hole");
        assert_eq!(a.tabs[1].focus, id);
        assert!(a.tabs[1].layout.ids().contains(&id));
    }

    #[test]
    fn a_pane_joining_a_zoomed_window_is_visible_when_it_lands() {
        let mut a = app();
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        a.dispatch(Action::NewTab).unwrap();
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        a.dispatch(Action::ToggleZoom).unwrap();
        assert!(a.tabs[1].layout.zoomed.is_some());

        a.select_tab(0);
        let id = a.focus();
        a.move_pane_to_tab(id, 1, false).unwrap();
        assert_eq!(a.tabs[1].layout.zoomed, None, "zoom would hide the arrival");
        assert_eq!(a.tabs[1].focus, id);
    }

    #[test]
    fn last_pane_goes_back_from_a_pane_that_joined_the_window() {
        let mut a = app();
        let id = a.focus();
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        a.dispatch(Action::NewTab).unwrap();
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        a.dispatch(Action::Split(Dir::Down)).unwrap();
        let was = a.focus();
        a.move_pane_to_tab(id, 1, false).unwrap();
        a.dispatch(Action::LastPane).unwrap();
        assert_eq!(a.focus(), was);
    }

    #[test]
    fn a_window_command_with_no_target_acts_on_the_window_it_runs_in() {
        let mut a = app();
        let script = a.focus();
        // The user opens another window while a script runs in the first.
        a.new_tab(None).unwrap();
        let watched = a.focus();
        let from_script = |a: &mut App, line: &str| {
            let words: Vec<String> = line.split_whitespace().map(String::from).collect();
            let cmd = crate::script::parse(&words[0], &words[1..]).unwrap();
            a.script_from(cmd, Some(script)).unwrap()
        };

        from_script(&mut a, "rename-window build");
        assert_eq!(a.tabs[0].name, "build");
        assert_ne!(a.tabs[1].name, "build", "renamed the window in view");
        let panes = from_script(&mut a, "list-panes -F #{pane_id}");
        assert_eq!(panes.trim(), format!("%{script}"));
        from_script(&mut a, "move-window -t 2");
        assert_eq!(a.tabs[1].name, "build");
        from_script(&mut a, "swap-window -t 1");
        assert_eq!(a.tabs[0].name, "build");
        assert_eq!(a.focus(), watched, "the view stays where it was");
    }

    #[test]
    fn join_pane_from_a_script_joins_the_window_it_runs_in() {
        let mut a = app();
        let script = a.focus();
        run(&mut a, "new-window -d").unwrap();
        let moved = a.tabs[1].focus;
        // The user opens another window while the script runs in the first.
        run(&mut a, "new-window").unwrap();
        let join = Cmd::JoinPane {
            src: Some(moved),
            window: None,
            horizontal: false,
        };
        a.script_from(join, Some(script)).unwrap();
        assert_eq!(a.tab_of(moved).unwrap(), a.tab_of(script).unwrap());
    }

    #[test]
    fn kill_window_from_a_script_kills_the_window_it_runs_in() {
        let mut a = app();
        let script = a.focus();
        a.new_tab(None).unwrap();
        let watched = a.focus();
        a.script_from(Cmd::KillWindow(None), Some(script)).unwrap();
        assert!(a.slots.contains_key(&watched), "killed the window in view");
        assert!(!a.slots.contains_key(&script));
    }

    #[test]
    fn set_option_gives_a_text_option_text_whatever_the_word_looks_like() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app();
        a.cfg_path = dir.path().join("ttmux.toml");
        // A colour by its number in the palette, as tmux writes them.
        a.set_option("appearance.border-focused", "42").unwrap();
        assert_eq!(
            a.show_options(Some("appearance.border-focused"), false)
                .unwrap(),
            "42"
        );
        a.set_option("general.scrollback", "42").unwrap();
        assert_eq!(a.cfg.general.scrollback, 42);
    }

    #[test]
    fn set_option_writes_a_binding_whose_name_has_a_dot_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ttmux.toml");
        std::fs::write(&path, "[general]\nmouse = true\n").unwrap();
        let mut a = app();
        a.cfg_path = path.clone();
        // No `[keys]` section on disk, and the chord itself holds a dot.
        a.set_option("keys.ctrl+b .", "rename-tab").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let cfg: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.keys.get("ctrl+b ."), Some(&"rename-tab".to_string()));
        assert!(a.set_option("general.nonsense", "1").is_err());
        // Missing from the file, as it is from one an older ttmux wrote.
        a.set_option("general.debug", "true").unwrap();
        assert!(a.cfg.general.debug);
        // Written and read back by the same spelling.
        assert_eq!(
            a.show_options(Some("keys.ctrl+b ."), false).unwrap(),
            "rename-tab"
        );
    }

    #[test]
    fn set_option_leaves_a_config_it_cannot_read_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ttmux.toml");
        // A comment saved as Latin-1, so the file is not UTF-8.
        let text = b"# caf\xe9\n[keys]\n\"ctrl+b x\" = \"new-tab\"\n";
        std::fs::write(&path, text).unwrap();
        let mut a = app();
        a.cfg_path = path.clone();
        assert!(a.set_option("general.mouse", "false").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), text, "the bindings are gone");
    }

    #[test]
    fn list_panes_can_print_the_window_a_pane_is_in() {
        let mut a = app();
        run(&mut a, "rename-window build").unwrap();
        run(&mut a, "split-window").unwrap();
        run(&mut a, "new-window -d -n logs").unwrap();
        let out = run(
            &mut a,
            "list-panes -a -F #{window_index}:#{window_name}:#{window_active}",
        );
        assert_eq!(out.unwrap(), "1:build:1\n1:build:1\n2:logs:0\n");
    }

    #[test]
    fn show_options_prints_json_for_one_key_too() {
        let a = app();
        let out = a.show_options(Some("general.mouse"), true).unwrap();
        assert_eq!(out.trim(), "true");
        let out = a.show_options(Some("general.shell"), true).unwrap();
        assert_eq!(out.trim(), "\"/bin/cat\"", "JSON strings keep their quotes");
        assert_eq!(
            a.show_options(Some("general.shell"), false).unwrap(),
            "/bin/cat"
        );
    }

    #[test]
    fn a_paste_goes_to_the_open_overlay_and_not_the_pane_under_it() {
        let mut a = app();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut paste = |a: &mut App| {
            let mut host = FakeHost::with(vec![Event::Paste("logs\n".into())]);
            a.main_loop(&mut term, &mut host).unwrap();
        };

        a.dispatch(Action::CommandLine).unwrap();
        paste(&mut a);
        let Overlay::Command(c) = &a.overlay else {
            panic!("the paste closed the command line");
        };
        assert_eq!(c.line(), "logs");

        // No field to type into, and these letters are not keys to act on.
        a.overlay = Overlay::Settings(Settings::new());
        paste(&mut a);
        assert!(matches!(a.overlay, Overlay::Settings(_)));
        a.overlay = Overlay::Help { scroll: 0 };
        paste(&mut a);
        assert!(matches!(a.overlay, Overlay::Help { .. }));

        // The pty echoes in order, so once this shows, so would a paste.
        let id = a.focus();
        a.slots.get_mut(&id).unwrap().pane.send(b"marker");
        let text = |a: &App| a.slots[&id].pane.screen().contents();
        assert!(pump_until(&mut a, |a| text(a).contains("marker")));
        assert!(!text(&a).contains("logs"), "typed into the hidden pane");
    }

    #[test]
    fn a_split_that_finds_no_room_leaves_the_view_alone() {
        let mut a = app();
        let first = a.focus();
        run(&mut a, "new-window").unwrap();
        let here = (a.tab, a.focus());
        while run(&mut a, &format!("split-window -d -t %{first}")).is_ok() {}
        run(&mut a, &format!("split-window -t %{first}")).unwrap_err();
        assert_eq!((a.tab, a.focus()), here);
    }

    #[test]
    fn a_scripted_host_drives_the_loop_with_no_terminal() {
        let mut a = app();
        // The backend is the authority on size, so a resize event only means
        // anything if the terminal behind it really did change.
        let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
        // The default keymap: ctrl+t is the prefix, shift+Q quits.
        let mut host = FakeHost::with(vec![
            Event::Resize(60, 20),
            Event::Paste("hello".into()),
            key('t', KeyModifiers::CONTROL),
            key('Q', KeyModifiers::SHIFT),
            // Never reached: the quit above ends the loop first.
            key('x', KeyModifiers::NONE),
        ]);

        assert_eq!(a.main_loop(&mut term, &mut host).unwrap(), Exit::Quit);
        assert_eq!(a.area, Rect::new(0, 0, 60, 20), "resize reached the app");
        assert_eq!(host.events.len(), 1, "loop stopped at the quit key");
        // Something was actually painted through the backend.
        let painted = term
            .backend()
            .buffer()
            .content()
            .iter()
            .any(|c| c.symbol() != " ");
        assert!(painted);
    }

    #[test]
    fn a_message_shows_in_a_bar_without_the_message_widget() {
        let mut a = app();
        let mut bars = |header, footer: &[&str]| {
            a.cfg.status.header.enabled = header;
            a.cfg.status.footer.enabled = !footer.is_empty();
            a.cfg.status.footer.right = footer.iter().map(|w| w.to_string()).collect();
            a.run_line("display-message 'tests passed'");
            let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
            a.draw(&mut term, &mut FakeHost::default()).unwrap();
            let screen = term.backend().to_string();
            let rows = screen.lines().enumerate();
            let on = rows.filter(|(_, l)| l.contains("tests passed"));
            on.map(|(y, _)| y).collect::<Vec<_>>()
        };
        assert_eq!(bars(false, &["agents", "time"]), [23], "the default");
        assert_eq!(bars(true, &["time"]), [23], "both rows");
        assert_eq!(bars(true, &[]), [0], "the header alone");
        assert_eq!(bars(true, &["message"]), [23], "a row with the widget");
    }

    #[test]
    fn a_selection_that_starts_on_half_a_wide_character_copies_all_of_it() {
        let mut a = app_running("printf '日本語'; sleep 60");
        assert!(pump_until(&mut a, |a| a.slots[&a.focus()]
            .pane
            .screen()
            .contents()
            .contains("語")));
        let id = a.focus();
        let pane = &mut a.slots.get_mut(&id).unwrap().pane;
        assert_eq!(pane.text_between((0, 3), (0, 5)), "本語");
        assert_eq!(pane.text_between((0, 0), (0, 2)), "日本");
    }

    #[test]
    fn a_backend_that_shrank_behind_the_app_does_not_draw_past_the_buffer() {
        let mut a = app();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut host = FakeHost::default();
        a.draw(&mut term, &mut host).unwrap();
        // A server's backend follows its narrowest client the moment that
        // client resizes, while the app only learns on the event it has not
        // drained yet. Drawing the old geometry into the new buffer is what
        // put the status row outside it.
        term.backend_mut().resize(40, 8);
        a.draw(&mut term, &mut host).unwrap();
        assert_eq!((a.area.w, a.area.h), (40, 8));
    }

    #[test]
    fn dragging_a_tab_along_the_bar_reorders_the_tabs() {
        let mut a = app();
        for _ in 0..2 {
            a.dispatch(Action::NewTab).unwrap();
        }
        for (t, n) in a.tabs.iter_mut().zip(["a", "bbbbbbbb", "c"]) {
            t.name = n.into();
            t.renamed = true;
        }
        let names = |a: &App| a.tabs.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut host = FakeHost::default();
        a.draw(&mut term, &mut host).unwrap();
        let hit = |a: &App, i: usize| a.tab_hits.iter().find(|h| h.0 == i).cloned().unwrap();
        let (_, row, r) = hit(&a, 0);
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        a.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), r.start))
            .unwrap();
        assert_eq!((a.tab, a.tab_grab), (0, Some(0)));
        a.draw(&mut term, &mut host).unwrap();

        // Just onto the wide tab's left edge: "a" would not be under the
        // pointer after a swap, so it stays.
        let wide = hit(&a, 1).2;
        a.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), wide.start))
            .unwrap();
        assert_eq!(names(&a), ["a", "bbbbbbbb", "c"]);

        a.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), wide.end - 1))
            .unwrap();
        assert_eq!(names(&a), ["bbbbbbbb", "a", "c"]);
        a.draw(&mut term, &mut host).unwrap();
        // Off the bar the grab holds, and nothing reaches the panes.
        a.on_mouse(MouseEvent {
            row: 5,
            ..mouse(MouseEventKind::Drag(MouseButton::Left), 0)
        })
        .unwrap();
        let last = hit(&a, 2).2;
        a.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), last.end - 1))
            .unwrap();
        assert_eq!(names(&a), ["bbbbbbbb", "c", "a"]);
        assert_eq!(a.tab, 2);
        a.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), last.end - 1))
            .unwrap();
        assert_eq!(a.tab_grab, None);
    }

    #[test]
    fn a_held_tab_is_not_swapped_for_another_when_one_closes() {
        let (mut a, mut term, _) = app_holding_a_pane();
        mouse_at(&mut a, RELEASE, 40, 10);
        let (_, row, r) = a.tab_hits[1].clone();
        mouse_at(
            &mut a,
            MouseEventKind::Down(MouseButton::Left),
            r.start,
            row,
        );
        // Both programs in "aa" exit.
        a.close_tab_at(0);
        a.draw(&mut term, &mut FakeHost::default()).unwrap();
        let x = a.tab_hits[0].2.start;
        mouse_at(&mut a, MouseEventKind::Drag(MouseButton::Left), x, row);
        assert_eq!(tab_names(&a), ["bb", "cc"], "\"bb\" is held, over itself");
    }

    /// Tabs "aa", "bb" and "cc" with two panes in the first, and the focused
    /// pane of the two held by its title.
    fn app_holding_a_pane() -> (App, Terminal<TestBackend>, PaneId) {
        let mut a = app();
        a.dispatch(Action::NewTab).unwrap();
        a.dispatch(Action::NewTab).unwrap();
        a.select_tab(0);
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        for (t, n) in a.tabs.iter_mut().zip(["aa", "bb", "cc"]) {
            t.name = n.into();
            t.renamed = true;
        }
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        a.draw(&mut term, &mut FakeHost::default()).unwrap();
        let id = a.focus();
        let r = a.tabs[0].layout.rect_of(id).unwrap();
        mouse_at(
            &mut a,
            MouseEventKind::Down(MouseButton::Left),
            r.x + 2,
            r.y,
        );
        assert!(a.tabs[0].layout.dragging());
        (a, term, id)
    }

    fn mouse_at(a: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        a.on_mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
        .unwrap();
    }

    /// Drag the held pane to (x, y), and return that row as it is drawn.
    fn hover(a: &mut App, term: &mut Terminal<TestBackend>, x: u16, y: u16) -> String {
        mouse_at(a, MouseEventKind::Drag(MouseButton::Left), x, y);
        a.draw(term, &mut FakeHost::default()).unwrap();
        let buf = term.backend().buffer();
        (0..80).map(|x| buf[(x, y)].symbol()).collect()
    }

    fn tab_names(a: &App) -> Vec<&str> {
        a.tabs.iter().map(|t| t.name.as_str()).collect()
    }

    const RELEASE: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

    #[test]
    fn letting_go_of_a_pane_on_its_own_tab_ends_the_drag_and_moves_nothing() {
        let (mut a, _, id) = app_holding_a_pane();
        let (_, row, r) = a.tab_hits[0].clone();
        mouse_at(&mut a, RELEASE, r.start + 1, row);
        assert!(!a.tabs[0].layout.dragging());
        assert_eq!(a.tabs[0].layout.ids().len(), 2);
        assert_eq!((a.tab, a.focus()), (0, id));
    }

    #[test]
    fn last_tab_goes_back_after_every_way_to_change_tabs() {
        // Tab 1 has two panes and tab 2 one, with tab 2 the last one used.
        let start = || {
            let mut a = app();
            a.dispatch(Action::Split(Dir::Right)).unwrap();
            a.dispatch(Action::NewTab).unwrap();
            a.select_tab(0);
            a
        };
        for line in [
            "new-window",
            "break-pane",
            "join-pane -s %1 -t 2",
            "run next-alert",
        ] {
            let mut a = start();
            a.slots.get_mut(&3).unwrap().state = AgentState::Attention;
            run(&mut a, line).unwrap();
            assert_ne!(a.tab, 0, "{line} did not change tabs");
            a.dispatch(Action::LastTab).unwrap();
            assert_eq!(a.tab, 0, "last-tab after {line}");
        }

        // One made in the background is not a visit.
        let mut a = start();
        run(&mut a, "new-window -d").unwrap();
        a.dispatch(Action::LastTab).unwrap();
        assert_eq!(a.tab, 1);
    }

    #[test]
    fn a_pane_held_when_its_tab_is_left_is_not_held_on_the_way_back() {
        let (mut a, mut term, _) = app_holding_a_pane();
        hover(&mut a, &mut term, 5, 10);
        a.dispatch(Action::NextTab).unwrap();
        mouse_at(&mut a, RELEASE, 5, 10);
        a.dispatch(Action::PrevTab).unwrap();
        assert_eq!(a.tabs[0].layout.snap_target(), None);
        let was = a.tabs[0].layout.geometry();
        // Any release would drop it.
        mouse_at(&mut a, MouseEventKind::Down(MouseButton::Right), 5, 10);
        mouse_at(&mut a, MouseEventKind::Up(MouseButton::Right), 5, 10);
        assert_eq!(a.tabs[0].layout.geometry(), was);
    }

    #[test]
    fn last_tab_goes_back_after_a_pane_is_dropped_between_tabs() {
        let (mut a, _, _) = app_holding_a_pane();
        let (_, row, r) = a.tab_hits[0].clone();
        mouse_at(&mut a, RELEASE, r.start, row);
        assert_eq!((a.tab, tab_names(&a)[1]), (0, "aa"));
        a.dispatch(Action::LastTab).unwrap();
        assert_eq!(tab_names(&a)[a.tab], "aa");
    }

    #[test]
    fn a_copy_drag_let_go_over_the_status_bar_still_copies() {
        let mut a = app_running("echo hello; sleep 60");
        a.cfg.general.copy_mode = true;
        let row = a.status_rows()[0].0.y;
        let id = a.focus();
        let inner = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap());
        mouse_at(
            &mut a,
            MouseEventKind::Down(MouseButton::Left),
            inner.x,
            inner.y + 1,
        );
        assert!(a.copy.is_some());
        mouse_at(&mut a, RELEASE, inner.x, row);
        assert!(a.copy.is_none());
    }

    #[test]
    fn a_pane_dropped_on_a_tab_moves_into_it() {
        let (mut a, mut term, id) = app_holding_a_pane();
        let (_, row, r) = a.tab_hits[1].clone();
        hover(&mut a, &mut term, r.start + 1, row);
        let lit = |x: u16| {
            term.backend().buffer()[(x, row)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED)
        };
        assert!(lit(r.start + 1), "the tab under the pointer is marked");
        assert!(!lit(a.tab_hits[2].2.start + 1), "and no other tab is");

        mouse_at(&mut a, RELEASE, r.start + 1, row);
        assert!(a.tabs[1].layout.ids().contains(&id));
        assert_eq!(a.tabs[0].layout.ids().len(), 1);
        assert_eq!((a.tab, a.focus()), (1, id));
        assert!(a.tabs.iter().all(|t| !t.layout.dragging()));
    }

    #[test]
    fn a_pane_dropped_between_two_tabs_becomes_a_tab_there() {
        // Both cells of the gap, one from each tab's padding, mean the same.
        for side in [0, 1] {
            let (mut a, mut term, id) = app_holding_a_pane();
            let (_, row, r) = a.tab_hits[1].clone();
            let x = r.start - side;
            let bar = hover(&mut a, &mut term, x, row);
            assert!(bar.contains(" aa |bb  cc "), "{bar:?}");

            mouse_at(&mut a, RELEASE, x, row);
            assert_eq!(a.tabs.len(), 4);
            assert_eq!(a.tabs[1].layout.ids(), [id]);
            assert_eq!((tab_names(&a)[0], tab_names(&a)[2]), ("aa", "bb"));
            assert_eq!((a.tab, a.focus()), (1, id));
        }
    }

    #[test]
    fn a_pane_dropped_past_the_tabs_becomes_the_last_tab() {
        let (mut a, mut term, id) = app_holding_a_pane();
        let (_, row, r) = a.tab_hits[2].clone();
        let bar = hover(&mut a, &mut term, r.end + 1, row);
        assert!(bar.contains(" aa  bb  cc|"), "{bar:?}");
        mouse_at(&mut a, RELEASE, r.end + 1, row);
        assert_eq!(a.tabs[3].layout.ids(), [id]);
        assert_eq!(a.tab, 3);
    }

    #[test]
    fn a_tabs_only_pane_has_no_new_tab_to_go_to_but_can_join_another() {
        let (mut a, mut term, _) = app_holding_a_pane();
        mouse_at(&mut a, RELEASE, 40, 10);
        a.select_tab(1);
        a.draw(&mut term, &mut FakeHost::default()).unwrap();
        let id = a.focus();
        let r = a.tabs[1].layout.rect_of(id).unwrap();
        let press = MouseEventKind::Down(MouseButton::Left);

        mouse_at(&mut a, press, r.x + 2, r.y);
        let (_, row, last) = a.tab_hits[2].clone();
        let bar = hover(&mut a, &mut term, last.end + 1, row);
        assert!(bar.contains(" aa  bb  cc "), "{bar:?}");
        mouse_at(&mut a, RELEASE, last.end + 1, row);
        assert_eq!(tab_names(&a), ["aa", "bb", "cc"]);

        mouse_at(&mut a, press, r.x + 2, r.y);
        mouse_at(&mut a, RELEASE, last.start + 1, row);
        assert_eq!(tab_names(&a), ["aa", "cc"]);
        assert_eq!((a.tab, a.focus()), (1, id));
    }

    #[test]
    fn docking_a_float_while_it_is_dragged_ends_the_drag() {
        for toggle in [Action::ToggleFloat, Action::ToggleLayoutMode] {
            let mut a = app();
            a.dispatch(Action::Split(Dir::Right)).unwrap();
            a.dispatch(toggle.clone()).unwrap();
            let id = a.focus();
            let r = a.tabs[0].layout.rect_of(id).unwrap();
            let press = MouseEventKind::Down(MouseButton::Left);
            mouse_at(&mut a, press, r.x + 3, r.y);
            a.dispatch(toggle).unwrap();
            mouse_at(&mut a, MouseEventKind::Drag(MouseButton::Left), 20, 5);
            mouse_at(&mut a, RELEASE, 20, 5);

            // It is a tile again, so its divider has to move.
            let w = a.tabs[0].layout.rect_of(id).unwrap().w;
            a.dispatch(Action::Resize(Dir::Left, 5)).unwrap();
            assert_eq!(a.tabs[0].layout.rect_of(id).unwrap().w, w + 5);
        }
    }

    #[test]
    fn a_floating_pane_can_be_dropped_on_a_tab_too() {
        let (mut a, _, id) = app_holding_a_pane();
        mouse_at(&mut a, RELEASE, 40, 10);
        a.dispatch(Action::ToggleLayoutMode).unwrap();
        a.set_focus(id);
        a.tab_mut().layout.raise(id);
        let r = a.tabs[0].layout.rect_of(id).unwrap();
        mouse_at(
            &mut a,
            MouseEventKind::Down(MouseButton::Left),
            r.x + 2,
            r.y,
        );
        let (_, row, tab) = a.tab_hits[2].clone();
        mouse_at(&mut a, RELEASE, tab.start + 1, row);
        assert!(a.tabs[2].layout.ids().contains(&id));
        assert_eq!(a.tab, 2);
    }

    /// ratatui refreshes the column after a wide character it replaces, so one
    /// in the last cell of the screen makes it index past the buffer.
    #[test]
    fn a_wide_character_at_the_end_of_the_command_line_does_not_panic() {
        let mut a = app();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        a.dispatch(Action::CommandLine).unwrap();
        // The colon and 78 letters leave one column on the bottom row.
        for c in "a".repeat(78).chars().chain(['日']) {
            a.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                .unwrap();
        }
        a.draw(&mut term, &mut FakeHost::default()).unwrap();
        a.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
            .unwrap();
        a.draw(&mut term, &mut FakeHost::default()).unwrap();
        let row = |x| term.backend().buffer()[(x, 23)].symbol().to_string();
        assert_eq!((row(78), row(79)), ("a".into(), " ".into()));
    }

    #[test]
    fn a_gone_host_detaches_rather_than_erroring() {
        let mut a = app();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut host = FakeHost::default();
        assert_eq!(a.main_loop(&mut term, &mut host).unwrap(), Exit::Detached);
    }

    /// An app whose single pane runs `cmd` under `sh`, for tests that need
    /// the guest to set a mode of its own.
    fn app_running(cmd: &str) -> App {
        let cfg = Config {
            general: General {
                // From `/`, as a sandbox that hides the parent directories
                // makes bash print a getcwd warning over the first rows.
                // Not `env -C`, which macOS 14 lacks.
                shell: "/usr/bin/perl".into(),
                shell_args: ["-e", "chdir '/' or die; exec @ARGV", "/bin/sh", "-c", cmd]
                    .map(Into::into)
                    .to_vec(),
                ..Default::default()
            },
            ..Default::default()
        };
        App::new(cfg, PathBuf::from("/dev/null"), Rect::new(0, 0, 80, 24)).expect("spawn app")
    }

    /// Pump the focused pane until `f` holds, or give up after a second.
    fn pump_until(a: &mut App, f: impl Fn(&App) -> bool) -> bool {
        let id = a.focus();
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            a.slots.get_mut(&id).unwrap().pane.pump();
            if f(a) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        f(a)
    }

    #[test]
    fn capture_pane_with_a_line_count_takes_only_that_much_history() {
        let mut a = app_running("seq 1 100; printf '\\033[H\\033[2Jprompt'; sleep 60");
        assert!(pump_until(&mut a, |a| a.slots[&a.focus()]
            .pane
            .screen()
            .contents()
            .contains("prompt")));
        // The screen under the prompt is blank, which is not more history.
        let out = run(&mut a, "capture-pane -S -2").unwrap();
        assert_eq!(out.lines().count(), 3, "{out}");
        let all = run(&mut a, "capture-pane -S -").unwrap();
        let out = run(&mut a, &format!("capture-pane -S -{}", usize::MAX)).unwrap();
        assert_eq!(out, all);
    }

    #[test]
    fn a_swap_while_zoomed_keeps_the_focused_pane_on_screen() {
        for line in ["run swap-next", "swap-pane -s %1 -t %2"] {
            let mut a = app();
            a.dispatch(Action::Split(Dir::Right)).unwrap();
            run(&mut a, "select-pane -t %1").unwrap();
            a.dispatch(Action::ToggleZoom).unwrap();
            run(&mut a, line).unwrap();
            let shown: Vec<PaneId> = a.tabs[0].layout.geometry().iter().map(|g| g.0).collect();
            assert!(
                shown.contains(&a.focus()),
                "{line}: typing goes to %{} but the screen shows {shown:?}",
                a.focus()
            );
        }
    }

    #[test]
    fn a_paste_is_bracketed_only_when_the_guest_enabled_2004() {
        // The pty echoes what ttmux writes to it, escapes included (as `^[`),
        // so the pane's own screen shows exactly what was sent. The guest
        // only has to stay alive and, in the second case, ask for 2004.
        for (cmd, want) in [
            ("sleep 60", false),
            ("printf '\\033[?2004h'; sleep 60", true),
        ] {
            let mut a = app_running(cmd);
            assert!(
                pump_until(&mut a, |a| a.slots[&a.focus()]
                    .pane
                    .screen()
                    .bracketed_paste()
                    == want),
                "guest never reached bracketed_paste()=={want}"
            );

            let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
            let mut host = FakeHost::with(vec![Event::Paste("hello".into())]);
            assert_eq!(a.main_loop(&mut term, &mut host).unwrap(), Exit::Detached);
            assert!(
                pump_until(&mut a, |a| a.slots[&a.focus()]
                    .pane
                    .screen()
                    .contents()
                    .contains("hello")),
                "the paste never reached the guest"
            );
            let seen = a.slots[&a.focus()].pane.screen().contents();
            for slot in a.slots.values_mut() {
                slot.pane.kill();
            }
            assert_eq!(
                seen.contains("200~"),
                want,
                "guest with 2004={want} saw {seen:?}"
            );
        }
    }

    #[test]
    fn the_lists_survive_a_terminal_too_small_for_their_box() {
        for open in [Action::CommandPalette, Action::ChoosePane] {
            let mut a = app();
            a.dispatch(open).unwrap();
            for (w, h) in [(80, 3), (80, 2), (80, 1), (1, 1)] {
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                a.draw(&mut term, &mut FakeHost::default()).unwrap();
            }
        }
    }

    #[test]
    fn focus_follows_mouse_still_tells_the_program_where_the_pointer_is() {
        let mut a = app_running("stty -echo; printf '\\033[?1003h\\033[?1006hok'; cat -v");
        a.cfg.general.focus_follows_mouse = true;
        assert!(pump_until(&mut a, |a| {
            wants_mouse(a.slots[&a.focus()].pane.screen())
        }));
        mouse_at(&mut a, MouseEventKind::Moved, 5, 5);
        a.slots.get_mut(&1).unwrap().pane.send(b"\n");
        assert!(
            pump_until(&mut a, |a| {
                a.slots[&a.focus()]
                    .pane
                    .screen()
                    .contents()
                    .contains("[<35;")
            }),
            "the program never heard of the pointer moving"
        );
    }

    #[test]
    fn a_key_that_cannot_be_bound_is_reported_at_the_start_and_on_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ttmux.toml");
        let text = "[general]\nshell = \"/bin/cat\"\n[keys]\n\"ctrl+t y\" = \"nosuch\"\n";
        std::fs::write(&path, text).unwrap();
        let cfg = Config::load(&path).unwrap();
        let mut a = App::new(cfg, path, Rect::new(0, 0, 80, 24)).unwrap();
        for when in ["start", "reload"] {
            let (msg, _) = a.message.take().unwrap_or((String::new(), Instant::now()));
            assert!(msg.contains("ctrl+t y"), "{when}: {msg:?}");
            a.dispatch(Action::ReloadConfig).unwrap();
        }
    }

    #[test]
    fn the_frame_is_wrapped_in_synchronized_output() {
        let mut a = app();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut host = FakeHost::default();
        a.draw(&mut term, &mut host).unwrap();
        assert!(
            host.out.starts_with(b"\x1b[?2026h") && host.out.ends_with(b"\x1b[?2026l"),
            "frame not wrapped: {:?}",
            String::from_utf8_lossy(&host.out)
        );
    }

    #[test]
    fn turning_the_mouse_off_and_on_reaches_the_attached_terminal() {
        let mut a = app();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut host = FakeHost::default();
        for (mouse, mode) in [(false, "\x1b[?1000l"), (true, "\x1b[?1000h")] {
            let mut cfg = a.cfg.clone();
            cfg.general.mouse = mouse;
            a.apply_config(cfg);
            host.out.clear();
            a.draw(&mut term, &mut host).unwrap();
            let sent = |h: &FakeHost, s| String::from_utf8_lossy(&h.out).contains(s);
            assert!(sent(&host, mode), "mouse = {mouse} was not sent");
            // Once, not with every frame.
            host.out.clear();
            a.draw(&mut term, &mut host).unwrap();
            assert!(!sent(&host, "\x1b[?1000"));
        }
    }

    #[test]
    fn an_image_past_the_pane_bottom_is_clipped_not_dropped() {
        let mut a = app();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut host = FakeHost::default();

        let id = a.focus();
        let inner = a.inner(id, a.tabs[a.tab].layout.rect_of(id).unwrap());
        a.slots.get_mut(&id).unwrap().images.push(Image {
            row: inner.h + 5,
            col: 0,
            bytes: b"PAYLOAD".to_vec(),
        });
        a.draw(&mut term, &mut host).unwrap();

        let out = String::from_utf8_lossy(&host.out).into_owned();
        assert!(out.contains("PAYLOAD"), "overflowing image was dropped");
        let last = format!("\x1b[{};{}H", inner.bottom(), inner.x + 1);
        assert!(out.contains(&last), "not clamped to the last row: {out:?}");
        // The host cursor the frame set has to survive the replay.
        assert!(out.contains('\u{1b}') && out.contains("\x1b7") && out.contains("\x1b8"));
    }

    fn click(a: &mut App, x: u16, y: u16) {
        mouse_at(a, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(a, RELEASE, x, y);
    }

    fn renaming(a: &App) -> Option<Rename> {
        match &a.overlay {
            Overlay::Prompt { target, .. } => Some(*target),
            _ => None,
        }
    }

    #[test]
    fn a_double_click_on_a_pane_title_opens_its_rename_prompt() {
        for (zoomed, float, at) in [
            (false, false, TitlePosition::Top),
            (false, false, TitlePosition::Bottom),
            (false, true, TitlePosition::Top),
            (true, false, TitlePosition::Top),
        ] {
            let what = format!("zoomed {zoomed}, float {float}, {at:?}");
            let mut a = app();
            a.cfg.appearance.title_position = at;
            a.dispatch(Action::Split(Dir::Right)).unwrap();
            let id = a.focus();
            if float {
                a.dispatch(Action::ToggleFloat).unwrap();
            }
            if zoomed {
                a.dispatch(Action::ToggleZoom).unwrap();
            }
            let title = "a title much longer than twelve";
            a.slots.get_mut(&id).unwrap().pane.title_override = Some(title.into());
            let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
            a.draw(&mut term, &mut FakeHost::default()).unwrap();
            if !zoomed {
                a.dispatch(Action::Focus(Dir::Left)).unwrap();
                assert_ne!(a.focus(), id, "{what}");
            }
            let r = a.tabs[0].layout.rect_of(id).unwrap();
            let y = match at {
                TitlePosition::Bottom => r.bottom() - 1,
                _ => r.y,
            };
            // Past the part of a title that a drag can grab.
            let x = r.x + 20;
            click(&mut a, x, y);
            assert_eq!(renaming(&a), None, "{what}: one click only focuses");
            click(&mut a, x, y);
            assert_eq!(renaming(&a), Some(Rename::Pane(id)), "{what}");
            assert_eq!(a.focus(), id, "{what}");
            assert!(!a.tabs[0].layout.dragging(), "{what}: the pane is held");
        }
    }

    #[test]
    fn a_double_click_on_a_tab_opens_its_rename_prompt() {
        let (mut a, _, _) = app_holding_a_pane();
        mouse_at(&mut a, RELEASE, 40, 10);
        let (_, row, r) = a.tab_hits[1].clone();
        click(&mut a, r.start + 1, row);
        assert_eq!((a.tab, renaming(&a)), (1, None));
        click(&mut a, r.start + 1, row);
        assert_eq!(renaming(&a), Some(Rename::Tab(a.focus())));
        assert_eq!((a.tab, a.tab_grab), (1, None));
    }

    #[test]
    fn two_clicks_that_are_not_a_double_click_rename_nothing() {
        let (mut a, _, _) = app_holding_a_pane();
        mouse_at(&mut a, RELEASE, 40, 10);
        let (_, row, one) = a.tab_hits[1].clone();
        let two = a.tab_hits[2].2.start + 1;
        let one = one.start + 1;

        click(&mut a, one, row);
        click(&mut a, two, row);
        assert_eq!(renaming(&a), None, "two tabs");

        click(&mut a, 5, 10);
        click(&mut a, two, row);
        assert_eq!(renaming(&a), None, "a click in a pane between them");

        click(&mut a, one, row);
        std::thread::sleep(DOUBLE_CLICK);
        click(&mut a, one, row);
        assert_eq!(renaming(&a), None, "too slow");

        // The tab is dragged away and back, then pressed again.
        click(&mut a, two, row);
        mouse_at(&mut a, MouseEventKind::Down(MouseButton::Left), one, row);
        mouse_at(&mut a, MouseEventKind::Drag(MouseButton::Left), one, row);
        mouse_at(&mut a, RELEASE, one, row);
        click(&mut a, one, row);
        assert_eq!(renaming(&a), None, "a drag, then a click");

        // The rest of a pane's top line is not its title.
        a.select_tab(0);
        let r = a.tabs[0].layout.rect_of(a.focus()).unwrap();
        click(&mut a, r.right() - 3, r.y);
        click(&mut a, r.right() - 3, r.y);
        assert_eq!(renaming(&a), None, "the line past the title");
    }

    #[test]
    fn a_click_on_the_first_row_reaches_the_program_when_there_is_no_title() {
        for style in [BorderStyle::None, BorderStyle::Divider] {
            let mut a = app_running("stty -echo; printf '\\033[?1000h\\033[?1006hok'; cat -v");
            a.cfg.appearance.border_style = style;
            a.sync_sizes();
            assert!(pump_until(&mut a, |a| {
                wants_mouse(a.slots[&a.focus()].pane.screen())
            }));
            let id = a.focus();
            let top = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap()).y;
            mouse_at(&mut a, MouseEventKind::Down(MouseButton::Left), 5, top);
            mouse_at(&mut a, RELEASE, 5, top);
            a.slots.get_mut(&id).unwrap().pane.send(b"\n");
            assert!(
                pump_until(&mut a, |a| {
                    let text = a.slots[&id].pane.screen().contents();
                    text.contains("[<0;6;1M") && text.contains("[<0;6;1m")
                }),
                "{style:?}: the program never heard of the click"
            );
        }
    }

    #[test]
    fn images_and_the_bell_go_to_the_host_not_stdout() {
        let mut a = app();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut host = FakeHost::default();

        let id = a.focus();
        a.slots.get_mut(&id).unwrap().images.push(Image {
            row: 0,
            col: 0,
            bytes: b"\x1b_Gf=100;PAYLOAD\x1b\\".to_vec(),
        });
        a.draw(&mut term, &mut host).unwrap();
        assert!(
            host.out.windows(7).any(|w| w == b"PAYLOAD"),
            "image replay did not reach the host"
        );

        host.out.clear();
        // A pane bell is an attention trigger, and attention rings once.
        a.slots.get_mut(&id).unwrap().pane.bell = true;
        a.update_agents(&mut host).unwrap();
        assert!(host.out.contains(&0x07), "bell did not reach the host");

        // Out of attention and straight back in: too soon to ring again.
        host.out.clear();
        a.update_agents(&mut host).unwrap();
        a.slots.get_mut(&id).unwrap().pane.bell = true;
        a.update_agents(&mut host).unwrap();
        assert_eq!(a.slots[&id].state, AgentState::Attention);
        assert!(host.out.is_empty(), "a flapping agent rang twice");
    }

    #[test]
    fn copy_mode_keeps_its_selection_on_the_text_the_pane_prints_over() {
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let mut a = app_running(
            "printf 'one\\ntwo\\n'; sleep 0.4; i=1; \
             while [ $i -le 40 ]; do echo pad$i; i=$((i+1)); done; sleep 60",
        );
        a.cfg.general.copy_mode = true;
        assert!(pump_until(&mut a, |a| a.slots[&a.focus()]
            .pane
            .screen()
            .contents()
            .contains("two")));

        // Select the two lines, then let the pane print past them.
        a.dispatch(Action::CopyMode).unwrap();
        for c in "kkvjll".chars() {
            a.on_key(key(c)).unwrap();
        }
        // The frozen view no longer shows what the pane is printing, so wait
        // on the rows leaving the top of the screen instead.
        assert!(pump_until(&mut a, |a| a.slots[&a.focus()]
            .pane
            .scrolled_off()
            >= 10));
        let id = a.focus();
        assert!(
            a.slots[&id].pane.scroll > 0,
            "the view followed the output instead of holding still"
        );
        a.on_key(key('y')).unwrap();
        assert_eq!(a.paste_buffer, "one\ntwo");
        assert!(!a.slots[&id].pane.frozen, "the pane stayed frozen");
        assert_eq!(a.slots[&id].pane.scroll, 0, "leaving did not return live");
    }

    #[test]
    fn copy_mode_copies_by_keys_and_by_drag_only_when_on() {
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let mut a = app_running("printf 'one\\ntwo\\n'; sleep 60");
        // Wait for the newline after "two" too: the keys below count from
        // the cursor, and it sits at the end of "two" until that arrives.
        assert!(pump_until(&mut a, |a| {
            let screen = a.slots[&a.focus()].pane.screen();
            screen.contents().contains("two") && screen.cursor_position() == (2, 0)
        }));
        let id = a.focus();
        let inner = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap());
        let mouse = |kind, dx| MouseEvent {
            kind,
            column: inner.x + dx,
            row: inner.y,
            modifiers: KeyModifiers::NONE,
        };

        // Off: a drag is the pane's, and copy-mode is just scrollback.
        a.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0))
            .unwrap();
        assert!(a.copy.is_none());
        a.dispatch(Action::CopyMode).unwrap();
        assert!(a.copy.is_none());

        a.cfg.general.copy_mode = true;
        a.dispatch(Action::CopyMode).unwrap();
        for c in "kkvjlly".chars() {
            a.on_key(key(c)).unwrap();
        }
        assert!(a.copy.is_none());
        assert_eq!(a.paste_buffer, "one\ntwo");
        let host = a
            .slots
            .get_mut(&id)
            .unwrap()
            .pane
            .take_host_bytes(true, false);
        assert_eq!(host, b"\x1b]52;c;b25lCnR3bw==\x1b\\");

        a.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0))
            .unwrap();
        a.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 1))
            .unwrap();
        a.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 1))
            .unwrap();
        assert!(a.copy.is_none());
        assert_eq!(a.paste_buffer, "on");
    }

    #[test]
    fn a_pane_starts_at_the_size_it_shows_at() {
        // `glow` lays out once, so the size it starts with is the one it keeps.
        let mut a = app_running("sleep 60");
        let id = a.next_id;
        a.next_id += 1;
        assert!(a.tab_mut().layout.insert(id, None, Some(Dir::Right)));
        a.spawn_pane(id, None, None).unwrap();
        let inner = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap());
        let pane = &a.slots[&id].pane;
        assert_eq!((pane.cols, pane.rows), (inner.w, inner.h));
    }

    #[test]
    fn an_option_click_on_a_name_from_ls_opens_that_file() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["alpha.md", "beta.txt", "gamma.rs"] {
            std::fs::write(dir.path().join(f), "").unwrap();
        }
        let d = dir.path().to_string_lossy();
        let mut a = app_running(&format!("seq 200; cd '{d}' && ls; sleep 60"));
        let id = a.focus();
        assert!(pump_until(&mut a, |a| a.slots[&id]
            .pane
            .screen()
            .contents()
            .contains("gamma.rs")));
        let inner = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap());
        let text = a.slots[&id].pane.screen().contents();
        let (row, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("beta.txt"))
            .unwrap();
        let (x, y) = (
            inner.x + line.find("beta.txt").unwrap() as u16 + 1,
            inner.y + row as u16,
        );
        a.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::ALT,
        })
        .unwrap();
        let opened: Vec<_> = a
            .slots
            .values()
            .filter_map(|s| s.pane.start_command.clone())
            .filter(|c| c.contains("beta.txt"))
            .collect();
        assert_eq!(opened.len(), 1, "{text:?} {opened:?}");
    }

    #[test]
    fn an_option_click_opens_a_name_with_wide_or_combining_characters() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["日本.md", "cafe\u{301}.md"] {
            std::fs::write(dir.path().join(f), "").unwrap();
            let d = dir.path().to_string_lossy();
            let mut a = app_running(&format!("cd '{d}' && echo {f} ok; sleep 60"));
            let id = a.focus();
            assert!(pump_until(&mut a, |a| a.slots[&id]
                .pane
                .screen()
                .contents()
                .contains("ok")));
            let inner = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap());
            a.on_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: inner.x + 1,
                row: inner.y,
                modifiers: KeyModifiers::ALT,
            })
            .unwrap();
            let opened = |s: &Slot| s.pane.start_command.as_ref().is_some_and(|c| c.contains(f));
            assert!(a.slots.values().any(opened), "{f}");
        }
    }

    #[test]
    fn an_option_click_on_a_path_opens_it_beside_the_pane_and_reuses_that_pane() {
        let dir = tempfile::tempdir().unwrap();
        let (a_md, b_rs) = (dir.path().join("a.md"), dir.path().join("b.rs"));
        std::fs::write(&a_md, "").unwrap();
        std::fs::write(&b_rs, "").unwrap();
        let (a_s, b_s) = (a_md.to_string_lossy(), b_rs.to_string_lossy());
        let mut a = app_running(&format!("printf '`{a_s}`\\nsee {b_s}:12.\\n'; sleep 60"));
        a.cfg
            .open
            .commands
            .insert(".md".into(), "sleep 60 #".into());
        // Below, so the long temporary paths keep the width they were printed at.
        a.cfg.open.placement = crate::config::Placement::Down;
        let id = a.focus();
        assert!(pump_until(&mut a, |a| a.slots[&id]
            .pane
            .screen()
            .contents()
            .contains(".rs")));
        // Found again before each click: the split narrows the pane.
        let at = |a: &App, needle: &str| {
            let inner = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap());
            let text = a.slots[&id].pane.screen().contents();
            let (row, line) = text
                .lines()
                .enumerate()
                .find(|(_, l)| l.contains(needle))
                .unwrap();
            (
                inner.x + line.find(needle).unwrap() as u16 + 2,
                inner.y + row as u16,
            )
        };
        let click = |a: &mut App, (x, y): (u16, u16), modifiers| {
            a.on_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers,
            })
            .unwrap();
            a.on_mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: x,
                row: y,
                modifiers,
            })
            .unwrap();
        };
        let viewers = |a: &App| -> Vec<PaneId> {
            let from = format!("%{id}");
            a.tabs[0]
                .layout
                .ids()
                .into_iter()
                .filter(|v| a.slots[v].pane.options.get("@opened-from") == Some(&from))
                .collect()
        };

        let p = at(&a, "a.md");
        click(&mut a, p, KeyModifiers::NONE);
        assert!(viewers(&a).is_empty(), "a plain click opened something");

        let p = at(&a, "a.md");
        click(&mut a, p, KeyModifiers::ALT);
        let [v] = viewers(&a)[..] else {
            panic!("no viewer")
        };
        let want = format!("sleep 60 # '{a_s}'");
        assert_eq!(
            a.slots[&v].pane.start_command.as_deref(),
            Some(want.as_str())
        );
        assert_eq!(a.focus(), v);
        let rect = |p| a.tabs[0].layout.rect_of(p).unwrap();
        assert!(rect(v).y > rect(id).y, "not below");

        let p = at(&a, "b.rs");
        click(&mut a, p, KeyModifiers::ALT);
        assert_eq!(viewers(&a), [v], "the second file got a pane of its own");
        let want = format!("less -+F '{b_s}'");
        assert_eq!(
            a.slots[&v].pane.start_command.as_deref(),
            Some(want.as_str())
        );
    }

    #[test]
    fn open_file_can_float_and_needs_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.txt");
        std::fs::write(&file, "").unwrap();
        let mut a = app_running("sleep 60");
        a.cfg.open.placement = crate::config::Placement::Float;
        let id = a.focus();
        assert!(a.open_file(id, "/no/such/file.md").is_err());
        let v: PaneId = a.open_file(id, &file.to_string_lossy()).unwrap()[1..]
            .parse()
            .unwrap();
        assert!(a.tabs[0].layout.is_floating(v));
    }

    #[test]
    fn copy_mode_drag_past_the_top_scrolls_the_view_and_keeps_scrolling() {
        let mut a = app_running("seq 1 100; sleep 60");
        a.cfg.general.copy_mode = true;
        assert!(pump_until(&mut a, |a| a.slots[&a.focus()]
            .pane
            .screen()
            .contents()
            .contains("100")));
        let id = a.focus();
        let inner = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap());
        assert!(inner.y > 0, "the test drags onto the row above the pane");
        let top = a.slots[&id]
            .pane
            .screen()
            .contents()
            .lines()
            .next()
            .unwrap()
            .to_string();
        let first: u32 = top.trim().parse().unwrap();
        let mouse = |kind, row| MouseEvent {
            kind,
            column: inner.x,
            row,
            modifiers: KeyModifiers::NONE,
        };

        a.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), inner.y + 1))
            .unwrap();
        // Off the top: one line per motion, as the terminal reports it...
        a.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), inner.y - 1))
            .unwrap();
        assert_eq!(a.slots[&id].pane.scroll, 1);
        // ...and more while the pointer is held there and nothing arrives.
        assert!(!a.drag_scroll(), "too soon for the repeat");
        std::thread::sleep(DRAG_SCROLL_EVERY);
        assert!(a.drag_scroll());
        assert_eq!(a.slots[&id].pane.scroll, 2);

        a.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), inner.y - 1))
            .unwrap();
        assert!(a.copy.is_none());
        // From two lines above the old top down to the cell the drag began
        // on, the first digit of that row.
        let want = format!("{}\n{}\n{}\n{}", first - 2, first - 1, first, first + 1);
        assert_eq!(a.paste_buffer, want[..want.len() - 1]);
    }

    #[test]
    fn a_scrolled_pane_copies_what_it_shows_after_it_gets_shorter() {
        let mut a = app_running("seq 1 100; sleep 60");
        a.cfg.general.copy_mode = true;
        assert!(pump_until(&mut a, |a| a.slots[&a.focus()]
            .pane
            .screen()
            .contents()
            .contains("100")));
        let id = a.focus();
        a.dispatch(Action::ScrollUp(30)).unwrap();
        run(&mut a, "split-window -v -d").unwrap();
        let inner = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap());
        let screen = a.slots[&id].pane.screen().contents();
        let shown = screen.lines().next().unwrap().to_string();

        let left = MouseButton::Left;
        mouse_at(&mut a, MouseEventKind::Down(left), inner.x, inner.y);
        mouse_at(&mut a, MouseEventKind::Drag(left), inner.x + 9, inner.y);
        mouse_at(&mut a, RELEASE, inner.x + 9, inner.y);
        assert_eq!(a.paste_buffer.trim_end(), shown);
    }

    #[test]

    fn the_copy_cursor_stays_in_a_view_that_the_wheel_or_a_key_scrolls() {
        let mut a = app_running("seq 1 100; sleep 60");
        a.cfg.general.copy_mode = true;
        assert!(pump_until(&mut a, |a| a.slots[&a.focus()]
            .pane
            .screen()
            .contents()
            .contains("100")));
        let id = a.focus();
        let inner = a.inner(id, a.tabs[0].layout.rect_of(id).unwrap());
        // The row of the view that the cursor is on.
        let row = |a: &App| {
            let p = &a.slots[&id].pane;
            a.copy.as_ref().unwrap().cursor.0 - p.scrolled_off() as isize + p.scroll as isize
        };
        a.dispatch(Action::CopyMode).unwrap();
        let start = row(&a);
        a.on_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: inner.x,
            row: inner.y,
            modifiers: KeyModifiers::NONE,
        })
        .unwrap();
        assert_eq!((a.slots[&id].pane.scroll, row(&a)), (3, start));
        a.dispatch(Action::ScrollUp(5)).unwrap();
        assert_eq!((a.slots[&id].pane.scroll, row(&a)), (8, start));
        // The next key moves the cursor from there, and not the view.
        a.on_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!((a.slots[&id].pane.scroll, row(&a)), (8, start - 1));
        a.dispatch(Action::ScrollBottom).unwrap();
        assert_eq!((a.slots[&id].pane.scroll, row(&a)), (0, start - 1));
    }

    #[test]
    fn the_copy_cursor_stays_in_a_pane_that_gets_narrower() {
        let mut a = app();
        a.cfg.general.copy_mode = true;
        a.dispatch(Action::CopyMode).unwrap();
        a.on_key(KeyEvent::new(KeyCode::Char('$'), KeyModifiers::NONE))
            .unwrap();
        a.area = Rect::new(0, 0, 40, 24);
        a.relayout();
        let cols = a.slots[&a.focus()].pane.screen().size().1;
        assert_eq!(a.copy.as_ref().unwrap().cursor.1, cols - 1);

        let mut term = Terminal::new(TestBackend::new(40, 24)).unwrap();
        a.draw(&mut term, &mut FakeHost::default()).unwrap();
        let shown = term.backend().buffer().content().iter();
        let body = shown.take(40 * 23);
        let cursors = body.filter(|c| c.modifier.contains(Modifier::REVERSED));
        assert_eq!(cursors.count(), 1, "the cursor is not drawn");
    }

    #[test]
    fn a_selection_stays_on_its_text_when_the_pane_changes_width() {
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let mut a = app_running(
            "for i in 1 2 3 4 5 6 7 8 9; do printf 'row%d-%050d\\n' $i 0; done; \
             echo here is the selected text; sleep 60",
        );
        a.cfg.general.copy_mode = true;
        let id = a.focus();
        assert!(pump_until(&mut a, |a| a.slots[&id]
            .pane
            .screen()
            .contents()
            .contains("selected text")));
        a.dispatch(Action::CopyMode).unwrap();
        // From the start of `selected` to the end of `text`.
        for c in "kwwwvee".chars() {
            a.on_key(key(c)).unwrap();
        }
        // Narrower, where the text is far below what was the top of the view;
        // back; and through a width where the line wraps.
        for (w, h) in [(24, 12), (80, 24), (18, 12), (60, 24)] {
            a.area = Rect::new(0, 0, w, h);
            a.relayout();
            let line = a.copy.as_ref().unwrap().cursor.0;
            let p = &a.slots[&id].pane;
            let row = line - p.scrolled_off() as isize + p.scroll as isize;
            assert!((0..p.rows as isize).contains(&row), "{w}: out of view");
        }
        a.on_key(key('y')).unwrap();
        assert_eq!(a.paste_buffer, "selected text");
    }

    #[test]
    fn copy_mode_moves_by_vi_words_across_lines() {
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let mut a = app_running("printf 'foo.bar  baz\\nqux\\n'; sleep 60");
        assert!(pump_until(&mut a, |a| a.slots[&a.focus()]
            .pane
            .screen()
            .contents()
            .contains("qux")));
        a.cfg.general.copy_mode = true;
        a.dispatch(Action::CopyMode).unwrap();
        a.on_key(key('g')).unwrap();
        a.on_key(key('0')).unwrap();
        let mut at = vec![];
        for c in "wwwwwbebbbbe".chars() {
            a.on_key(key(c)).unwrap();
            at.push(a.copy.as_ref().unwrap().cursor);
        }
        assert_eq!(
            at,
            [
                (0, 3),  // w: onto the punctuation
                (0, 4),  // w: onto `bar`
                (0, 9),  // w: over the blanks to `baz`
                (1, 0),  // w: on to the next line
                (1, 0),  // w: no word after `qux`, so it stays
                (0, 9),  // b: back over the line break
                (0, 11), // e: the end of `baz`
                (0, 9),  // b
                (0, 4),  // b
                (0, 3),  // b
                (0, 0),  // b
                (0, 2),  // e: the end of `foo`
            ]
        );
        // A selection made with them copies what they cover.
        for c in "0vwey".chars() {
            a.on_key(key(c)).unwrap();
        }
        assert_eq!(a.paste_buffer, "foo.bar");
    }

    #[test]
    fn remain_on_exit_keeps_a_dead_pane_for_respawn() {
        let mut a = app_running("exit 3");
        a.cfg.general.remain_on_exit = true;
        let id = a.focus();
        assert!(pump_until(&mut a, |a| a.slots[&id].pane.is_dead()));
        a.reap();
        assert!(a.slots.contains_key(&id));
        assert!(a.slots[&id].pane.border_title().ends_with("exited 3"));
        let out = run(&mut a, "list-panes --json").unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["panes"][0]["dead"], true);

        // The test shell is perl, which would take `-c` as a syntax check.
        a.cfg.general.shell = "/bin/sh".into();
        run(&mut a, "respawn-pane sleep 60").unwrap();
        assert_eq!(a.focus(), id);
        assert!(!a.slots[&id].pane.is_dead());
        let err = run(&mut a, "respawn-pane").unwrap_err();
        assert!(err.to_string().contains("still running"), "{err}");
        run(&mut a, "respawn-pane -k").unwrap();
        assert_eq!(a.slots[&id].pane.start_command.as_deref(), Some("sleep 60"));
    }

    #[test]
    fn list_panes_gives_each_pane_its_pid_and_directory() {
        let mut a = app_running("sleep 60");
        let id = a.focus();
        let pid = a.slots[&id].pane.pid().unwrap();
        // The test shell starts in `/` once perl has run its chdir.
        assert!(pump_until(&mut a, |a| a.slots[&id].pane.cwd()
            == Some(PathBuf::from("/"))));
        let out = run(&mut a, "list-panes -F #{pane_pid}:#{pane_current_path}").unwrap();
        assert_eq!(out.trim(), format!("{pid}:/"));
        let out = run(&mut a, "list-panes --json").unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["panes"][0]["pid"], pid);
        assert_eq!(v["panes"][0]["cwd"], "/");
    }

    #[test]
    fn list_panes_lists_the_panes_a_zoom_hides() {
        let mut a = app();
        run(&mut a, "split-window -h").unwrap();
        run(&mut a, "resize-pane -Z").unwrap();
        assert_eq!(run(&mut a, "list-panes").unwrap().lines().count(), 2);
    }

    #[test]
    fn a_pane_option_shows_in_list_panes_and_closes_with_the_pane() {
        let mut a = app();
        let first = a.focus();
        run(&mut a, "split-window").unwrap();
        run(&mut a, &format!("set-option -p -t %{first} @slot 3")).unwrap();
        run(&mut a, "set-option -p @slot 4").unwrap();
        run(&mut a, "set-option -p @gone x").unwrap();
        run(&mut a, "set-option -p -u @gone").unwrap();
        let out = run(&mut a, "list-panes -F #{pane_id}=#{@slot}#{@gone}").unwrap();
        assert_eq!(out.trim(), format!("%{first}=3\n%{}=4", a.focus()));
        let out = run(&mut a, "list-panes --json").unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["panes"][0]["options"], serde_json::json!({"@slot": "3"}));
        assert!(run(&mut a, "set-option -p -t %99 @slot 1").is_err());
    }

    #[test]
    fn a_key_can_jump_to_a_pane_by_its_option_at_press_time() {
        let mut a = app();
        a.cfg
            .keys
            .insert("alt+3".into(), "command select-pane --where @slot=3".into());
        a.keys.reload(&a.cfg);
        let alt3 = KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT);
        // No pane has the slot yet: the key notes why and moves nothing.
        let first = a.focus();
        a.on_key(alt3).unwrap();
        assert_eq!(a.focus(), first);

        run(&mut a, "set-option -p @slot 3").unwrap();
        run(&mut a, "new-window").unwrap();
        run(&mut a, "split-window").unwrap();
        a.on_key(alt3).unwrap();
        assert_eq!((a.tab, a.focus()), (0, first));

        // The binding found the pane when pressed, not when it was bound.
        a.slots.get_mut(&first).unwrap().pane.options.clear();
        let other = a.tabs[1].focus;
        run(&mut a, &format!("set-option -p -t %{other} @slot 3")).unwrap();
        a.on_key(alt3).unwrap();
        assert_eq!((a.tab, a.focus()), (1, other));
    }

    #[test]
    fn copy_mode_in_a_second_pane_thaws_the_first() {
        let mut a = app_running("sleep 60");
        a.cfg.general.copy_mode = true;
        let first = a.focus();
        a.dispatch(Action::CopyMode).unwrap();
        a.dispatch(Action::Split(Dir::Right)).unwrap();
        assert_ne!(a.focus(), first);
        a.dispatch(Action::CopyMode).unwrap();
        assert!(!a.slots[&first].pane.frozen, "the first pane stayed frozen");
    }
}
