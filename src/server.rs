//! The session server: an `App` running with no terminal of its own.
//!
//! The server owns the ptys and the `App`; clients are only viewers. That is
//! what makes detaching free: a client can come and go, or be replaced by a
//! newer build, without the session noticing. `ttmux upgrade` goes further
//! and moves the session itself into a new server -- see [`crate::migrate`].

use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use crossterm::event::Event;
use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::{Buffer, Cell, CellDiffOption, CellWidth};
use ratatui::layout::{Position, Size};
use ratatui::style::Style;
use ratatui::Terminal;

use crate::app::{App, Exit, Handover, Host, MirrorEvent, ScriptJob};
use crate::config::Config;
use crate::layout::{PaneId, Rect};
use crate::migrate;
use crate::proto::{self, ClientMsg, ServerMsg, WireCell};
use crate::script;

/// What the session is sized to before anyone attaches, and what it keeps
/// when the last client leaves: a detached session has to be *some* size.
const DEFAULT_SIZE: (u16, u16) = (80, 24);

/// Frames a client may fall behind before it is skipped until it catches up.
/// The app thread must never block on a socket -- one peer that stopped
/// reading would freeze the session for everyone -- so every client gets a
/// queue and its own writer.
const QUEUE: usize = 256;

/// Only the writer threads ever block on a socket, and this bounds how long
/// one of them lingers on a peer that has stopped reading entirely.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// A client that connects and says nothing keeps a thread; the handshake is
/// one small frame, so anything slower than this is not a real client.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

// ------------------------------------------------------------------- hub

struct Client {
    id: u64,
    tx: SyncSender<ServerMsg>,
    cols: u16,
    rows: u16,
    /// Its queue filled, so frames are skipped until the writer has drained
    /// it and sent a whole repaint in their place.
    behind: bool,
    /// The last cursor shape there was for it. The app sends one only when it
    /// changes, so the repaint has to bring it.
    shape: ServerMsg,
}

struct State {
    clients: Vec<Client>,
    size: (u16, u16),
    /// The last painted frame, so a client attaching mid-session gets a full
    /// repaint without asking the app to redraw.
    screen: Buffer,
    cursor: Option<(u16, u16)>,
    next_id: u64,
    /// Held so shutdown can wait for the last frame to reach the wire. A
    /// writer killed mid-frame hands its client a truncated one, which the
    /// client reports as an error rather than as the session ending.
    writers: Vec<thread::JoinHandle<()>>,
}

impl State {
    /// A finished thread keeps its stack until its handle goes, so the ones
    /// whose clients have left go here.
    fn keep_writer(&mut self, writer: thread::JoinHandle<()>) {
        self.writers.retain(|w| !w.is_finished());
        self.writers.push(writer);
    }
}

/// Everything the client threads, the backend and the host share.
struct Hub {
    state: Mutex<State>,
    /// Input for the app, tagged with the client it came from, if any.
    events: Sender<(Option<u64>, Event)>,
    /// Scripted commands on their way to the app thread, which picks them up
    /// on its next pass round the loop.
    jobs: Sender<ScriptJob>,
    /// The server is on its way out.
    kill: AtomicBool,
    /// Colours the last client to say hello reported, for the app to take.
    colours: Mutex<Option<(String, String)>>,
    /// Environment the last client to say hello brought, for the app to take.
    env: Mutex<Option<Vec<(String, String)>>>,
    /// `ttmux upgrade` requests waiting on the app thread to pack up.
    handovers: Mutex<Vec<Handover>>,
    /// Mirrors on other hosts coming, going, typing and resizing.
    mirrors: Sender<MirrorEvent>,
}

/// Set while the panes are being handed to a new server. Then nothing here
/// may kill them -- not shutdown, not `kill-server`, not a panic. A static,
/// because the panic hook has no `Hub`.
static HANDING_OVER: AtomicBool = AtomicBool::new(false);

impl Hub {
    fn broadcast(&self, msg: &ServerMsg) {
        let mut st = self.state.lock().unwrap();
        self.broadcast_locked(&mut st, msg);
    }

    /// Never blocks: a client whose queue is full falls behind, and misses
    /// frames until its writer catches it up with a repaint. A stall on a
    /// slow link is not a dead client; one whose writer gave up is gone.
    fn broadcast_locked(&self, st: &mut State, msg: &ServerMsg) {
        let before = st.clients.len();
        let shape = matches!(msg, ServerMsg::Passthrough(b) if b.ends_with(b" q"));
        st.clients.retain_mut(|c| {
            if shape {
                c.shape = msg.clone();
            }
            if c.behind {
                return true;
            }
            match c.tx.try_send(msg.clone()) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    c.behind = true;
                    true
                }
                Err(TrySendError::Disconnected(_)) => false,
            }
        });
        if st.clients.len() != before {
            self.resize_locked(st);
        }
    }

    /// For a writer that has drained its queue: if its client fell behind,
    /// the repaint that replaces every frame it missed. Taken under the lock
    /// and with the client put back in step, so frames painted from here on
    /// queue up behind it.
    fn catch_up(&self, id: u64) -> Option<[ServerMsg; 4]> {
        let mut st = self.state.lock().unwrap();
        let c = st.clients.iter_mut().find(|c| c.id == id && c.behind)?;
        c.behind = false;
        let shape = c.shape.clone();
        Some([
            ServerMsg::Clear,
            ServerMsg::Draw(snapshot(&st.screen)),
            ServerMsg::Cursor(st.cursor),
            shape,
        ])
    }

    /// tmux's rule: the session is as big as its smallest viewer, so every
    /// attached client sees a whole frame instead of a clipped one. With
    /// nobody attached the geometry is simply kept.
    fn resize_locked(&self, st: &mut State) {
        let Some(size) = st
            .clients
            .iter()
            .map(|c| (c.cols, c.rows))
            .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
        else {
            return;
        };
        if size != st.size {
            st.size = size;
            // The app only learns about geometry through its event stream.
            let _ = self.events.send((None, Event::Resize(size.0, size.1)));
        }
    }

    fn drop_client(&self, id: u64) {
        let mut st = self.state.lock().unwrap();
        st.clients.retain(|c| c.id != id);
        self.resize_locked(&mut st);
    }

    /// Say goodbye to one client. Dropping its sender ends its writer, which
    /// closes the socket.
    fn detach(&self, id: u64) {
        let mut st = self.state.lock().unwrap();
        if let Some(c) = st.clients.iter().find(|c| c.id == id) {
            let _ = c.tx.try_send(ServerMsg::Bye("detached".into()));
        }
        st.clients.retain(|c| c.id != id);
        self.resize_locked(&mut st);
    }

    fn detach_all(&self, reason: &str) {
        let mut st = self.state.lock().unwrap();
        let bye = ServerMsg::Bye(reason.to_string());
        for c in st.clients.iter() {
            let _ = c.tx.try_send(bye.clone());
        }
        // Dropping the senders ends the writer threads once they have drained.
        st.clients.clear();
    }
}

// --------------------------------------------------------------- backend

/// Turns what ratatui already diffed into wire frames. There is no frame
/// format of our own here: ratatui computes the diff, this only ships it.
struct WireBackend {
    hub: Arc<Hub>,
    cursor: Position,
}

fn cell_style(cell: &Cell) -> Style {
    Style::new()
        .fg(cell.fg)
        .bg(cell.bg)
        .underline_color(cell.underline_color)
        .add_modifier(cell.modifier)
}

impl Backend for WireBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut st = self.hub.state.lock().unwrap();
        let mut cells = Vec::new();
        for (x, y, cell) in content {
            if let Some(slot) = st.screen.cell_mut((x, y)) {
                *slot = cell.clone();
            }
            // Skipped cells belong to whatever drew over them (wide glyphs,
            // images); a backend must leave them alone.
            if cell.diff_option != CellDiffOption::Skip {
                cells.push(WireCell {
                    x,
                    y,
                    symbol: cell.symbol().to_string(),
                    style: cell_style(cell),
                });
            }
        }
        if !cells.is_empty() {
            self.hub.broadcast_locked(&mut st, &ServerMsg::Draw(cells));
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        let mut st = self.hub.state.lock().unwrap();
        st.cursor = None;
        self.hub.broadcast_locked(&mut st, &ServerMsg::Cursor(None));
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        // `set_cursor_position` always follows, and that is what is sent.
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.cursor)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.cursor = position.into();
        let pos = (self.cursor.x, self.cursor.y);
        let mut st = self.hub.state.lock().unwrap();
        st.cursor = Some(pos);
        self.hub
            .broadcast_locked(&mut st, &ServerMsg::Cursor(Some(pos)));
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, _clear_type: ClearType) -> io::Result<()> {
        let mut st = self.hub.state.lock().unwrap();
        let (w, h) = st.size;
        st.screen = Buffer::empty(ratatui::layout::Rect::new(0, 0, w, h));
        self.hub.broadcast_locked(&mut st, &ServerMsg::Clear);
        Ok(())
    }

    fn size(&self) -> io::Result<Size> {
        let (w, h) = self.hub.state.lock().unwrap().size;
        Ok(Size::new(w, h))
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        Ok(WindowSize {
            columns_rows: self.size()?,
            // Nobody here knows the client's cell size, and no caller needs it.
            pixels: Size::new(0, 0),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ------------------------------------------------------------------ host

struct ServerHost {
    hub: Arc<Hub>,
    rx: Receiver<(Option<u64>, Event)>,
    jobs: Receiver<ScriptJob>,
    mirrors: Receiver<MirrorEvent>,
    /// The client behind the event `poll` last returned. The app checks for
    /// a detach right after handling each event, so this is who asked.
    from: Option<u64>,
}

impl Host for ServerHost {
    fn poll(&mut self, timeout: Duration) -> Result<Option<Event>> {
        // An error here ends `main_loop`, so it is reserved for the one case
        // that should: `kill-server`. Clients coming and going are not it.
        if self.hub.kill.load(Ordering::SeqCst) {
            bail!("kill-server");
        }
        match self.rx.recv_timeout(timeout) {
            Ok((from, e)) => {
                self.from = from;
                Ok(Some(e))
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("event channel closed"),
        }
    }

    fn passthrough(&mut self, bytes: &[u8]) -> Result<()> {
        self.hub.broadcast(&ServerMsg::Passthrough(bytes.to_vec()));
        Ok(())
    }

    fn commands(&mut self) -> Vec<ScriptJob> {
        let jobs: Vec<_> = self.jobs.try_iter().collect();
        if !jobs.is_empty() {
            // A scripted `detach` belongs to no one client.
            self.from = None;
        }
        jobs
    }

    fn colours(&mut self) -> Option<(String, String)> {
        self.hub.colours.lock().unwrap().take()
    }

    fn env(&mut self) -> Option<Vec<(String, String)>> {
        self.hub.env.lock().unwrap().take()
    }

    fn handovers(&mut self) -> Vec<Handover> {
        std::mem::take(&mut *self.hub.handovers.lock().unwrap())
    }

    fn mirrors(&mut self) -> Vec<MirrorEvent> {
        self.mirrors.try_iter().collect()
    }
}

// --------------------------------------------------------------- clients

fn accept_loop(listener: UnixListener, hub: Arc<Hub>) {
    for stream in listener.incoming() {
        // Out of files, or a caller that has already hung up. Either passes,
        // and a server that stopped listening could never be reached again.
        let Ok(stream) = stream else {
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        let hub = hub.clone();
        thread::spawn(move || client_thread(stream, hub));
    }
}

/// A client's socket, which waits out a client that has stopped reading.
///
/// A terminal that stalls is not gone, and giving up on it part way through a
/// frame leaves it a truncated one. Its queue fills meanwhile, and `catch_up`
/// has the rest. Only a server on its way out gives up, after one write
/// timeout: shutdown joins the writers, and must not wait on a stuck client.
struct Patient {
    sock: UnixStream,
    hub: Arc<Hub>,
}

impl Write for Patient {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match self.sock.write(buf) {
                Err(e)
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                        && !self.hub.kill.load(Ordering::SeqCst) => {}
                done => return done,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sock.flush()
    }
}

fn client_thread(stream: UnixStream, hub: Arc<Hub>) {
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let _ = stream.set_read_timeout(Some(HELLO_TIMEOUT));
    let mut rd = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut out = stream;

    let (cols, rows, env) = match proto::read_msg::<_, ClientMsg>(&mut rd) {
        Ok(Some(ClientMsg::Hello {
            proto: v,
            cols,
            rows,
            colours,
            env,
            ..
        })) => {
            if colours.is_some() {
                *hub.colours.lock().unwrap() = colours;
            }
            if v != proto::PROTOCOL {
                let why = format!(
                    "client speaks protocol {v}, this server speaks {}",
                    proto::PROTOCOL
                );
                let _ = proto::write_msg(&mut out, &ServerMsg::Error(why.clone()));
                let _ = proto::write_msg(&mut out, &ServerMsg::Bye(why));
                return;
            }
            (cols.max(1), rows.max(1), env)
        }
        // `kill-server` is a one-shot command, not a view: it does not need
        // a terminal and so never says hello.
        Ok(Some(ClientMsg::KillServer)) => {
            hub.kill.store(true, Ordering::SeqCst);
            park();
        }
        // Also one-shot: a script hands over a command, reads the answer and
        // leaves. It never becomes a viewer, so it never resizes the session.
        Ok(Some(ClientMsg::Command { argv, pane })) => {
            let (code, text) = run_command(&hub, argv, pane);
            let _ = proto::write_msg(&mut out, &ServerMsg::Reply { code, text });
            return;
        }
        // Frozen: the one question any version may ask any other.
        Ok(Some(ClientMsg::Version)) => {
            let _ = proto::write_msg(
                &mut out,
                &ServerMsg::Welcome {
                    proto: proto::PROTOCOL,
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    pid: std::process::id(),
                },
            );
            return;
        }
        // A newly forked server asking for the session. If it gets it, this
        // process is finished -- see `hand_over`.
        Ok(Some(ClientMsg::Adopt)) => {
            hand_over(&hub, &mut out);
            return;
        }
        // `ttmux proxy` on behalf of a session on another host. See
        // [`crate::remote`].
        Ok(Some(ClientMsg::Mirror { proto: v })) => {
            mirror(rd, out, &hub, v);
            return;
        }
        _ => return,
    };
    let _ = rd.set_read_timeout(None);
    // How often a writer stuck on a client that is not reading looks up to
    // see whether the server is exiting. See `Patient`.
    let _ = out.set_write_timeout(Some(Duration::from_secs(2)));

    let (tx, rx) = mpsc::sync_channel(QUEUE);
    let id = {
        let mut st = hub.state.lock().unwrap();
        let id = st.next_id;
        st.next_id += 1;
        // Queued under the lock, so anything the app paints from here on
        // lands behind the snapshot rather than under it.
        for msg in [
            ServerMsg::Welcome {
                proto: proto::PROTOCOL,
                version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
            },
            ServerMsg::Clear,
            ServerMsg::Draw(snapshot(&st.screen)),
            ServerMsg::Cursor(st.cursor),
        ] {
            let _ = tx.try_send(msg);
        }
        st.clients.push(Client {
            id,
            tx,
            cols,
            rows,
            behind: false,
            shape: ServerMsg::Passthrough(vec![]),
        });
        hub.resize_locked(&mut st);
        id
    };
    // Only now that the client is listening: this is also how the app learns
    // that there is a new one to send the cursor's shape to.
    *hub.env.lock().unwrap() = Some(env);
    {
        let inner = hub.clone();
        let mut out = Patient {
            sock: out,
            hub: hub.clone(),
        };
        let writer = thread::spawn(move || {
            let mut send = |msg: &ServerMsg| match proto::write_msg(&mut out, msg) {
                // Too big to send is checked before anything is written:
                // lose the message, not the client.
                Err(e) if e.kind() == ErrorKind::InvalidData => true,
                Err(e) => {
                    crate::log(format!("client {id} dropped: {e}"));
                    false
                }
                Ok(()) => true,
            };
            'write: loop {
                let msg = match rx.try_recv() {
                    Ok(msg) => msg,
                    Err(mpsc::TryRecvError::Disconnected) => break,
                    // Drained. A client that fell behind can only have filled
                    // its queue, so this is where it catches up.
                    Err(mpsc::TryRecvError::Empty) => {
                        if let Some(repaint) = inner.catch_up(id) {
                            for msg in &repaint {
                                if !send(msg) {
                                    break 'write;
                                }
                            }
                            continue;
                        }
                        match rx.recv() {
                            Ok(msg) => msg,
                            Err(_) => break,
                        }
                    }
                };
                // On the way out only the goodbye matters. Shutdown joins
                // this thread, and must not wait for a slow link to take
                // every frame it is behind.
                if inner.kill.load(Ordering::SeqCst) && !matches!(msg, ServerMsg::Bye(_)) {
                    continue;
                }
                if !send(&msg) {
                    break;
                }
            }
            inner.drop_client(id);
            // The reader holds the socket open too. Close it, so a client
            // this server has stopped writing to hears so, and does not sit
            // on its last frame with its keys still going to the panes.
            let _ = out.sock.shutdown(std::net::Shutdown::Both);
        });
        hub.state.lock().unwrap().keep_writer(writer);
    }

    loop {
        match proto::read_msg::<_, ClientMsg>(&mut rd) {
            Ok(Some(ClientMsg::Input(Event::Resize(w, h)))) => {
                // A client's resize is that client's size, not the session's;
                // the session follows the minimum, which `resize_locked` sends
                // on to the app as its own `Event::Resize`.
                let mut st = hub.state.lock().unwrap();
                if let Some(c) = st.clients.iter_mut().find(|c| c.id == id) {
                    c.cols = w.max(1);
                    c.rows = h.max(1);
                }
                hub.resize_locked(&mut st);
            }
            Ok(Some(ClientMsg::Input(ev))) => {
                let _ = hub.events.send((Some(id), ev));
            }
            Ok(Some(ClientMsg::Detach)) => {
                hub.detach(id);
                break;
            }
            Ok(Some(ClientMsg::Hello { .. }))
            | Ok(Some(ClientMsg::Version))
            | Ok(Some(ClientMsg::Adopt))
            | Ok(Some(ClientMsg::Adopted))
            | Ok(Some(ClientMsg::Mirror { .. }))
            | Ok(Some(ClientMsg::PaneInput { .. }))
            | Ok(Some(ClientMsg::PaneResize { .. })) => {}
            Ok(Some(ClientMsg::KillServer)) => {
                hub.kill.store(true, Ordering::SeqCst);
                park();
            }
            Ok(Some(ClientMsg::Command { argv, pane })) => {
                let (code, text) = run_command(&hub, argv, pane);
                let st = hub.state.lock().unwrap();
                if let Some(c) = st.clients.iter().find(|c| c.id == id) {
                    let _ = c.tx.try_send(ServerMsg::Reply { code, text });
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    hub.drop_client(id);
}

/// Serve a session on another host: the app sends it the tab tree and every
/// pane's output, and it sends keys, sizes and commands back. It is never a
/// viewer, so it never sizes the session.
fn mirror(mut rd: UnixStream, mut out: UnixStream, hub: &Hub, v: u32) {
    if v != proto::PROTOCOL {
        let why = format!(
            "this side speaks protocol {v}, the other {}",
            proto::PROTOCOL
        );
        let _ = proto::write_msg(&mut out, &ServerMsg::Error(why));
        return;
    }
    let _ = rd.set_read_timeout(None);
    let (tx, rx) = mpsc::sync_channel(QUEUE);
    let id = {
        let mut st = hub.state.lock().unwrap();
        st.next_id += 1;
        st.next_id - 1
    };
    if hub.mirrors.send(MirrorEvent::Open(id, tx)).is_err() {
        return;
    }
    let writer = thread::spawn(move || {
        for msg in rx {
            if proto::write_msg(&mut out, &msg).is_err() {
                break;
            }
        }
        let _ = out.shutdown(std::net::Shutdown::Both);
    });
    loop {
        let ev = match proto::read_msg::<_, ClientMsg>(&mut rd) {
            Ok(Some(ClientMsg::PaneInput { pane, bytes })) => MirrorEvent::Input(pane, bytes),
            Ok(Some(ClientMsg::PaneResize { pane, cols, rows })) => {
                MirrorEvent::Resize(pane, cols.max(1), rows.max(1))
            }
            Ok(Some(ClientMsg::Command { argv, .. })) => {
                run_command(hub, argv, None);
                continue;
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        };
        if hub.mirrors.send(ev).is_err() {
            break;
        }
    }
    // The app drops its sender on this, which ends the writer.
    let _ = hub.mirrors.send(MirrorEvent::Close(id));
    let _ = rd.shutdown(std::net::Shutdown::Both);
    hub.state.lock().unwrap().keep_writer(writer);
}

/// Parse one scripted command and run it on the app thread, waiting for the
/// answer. Parse errors never reach the app: they are the script's mistake.
fn run_command(hub: &Hub, argv: Vec<String>, caller: Option<PaneId>) -> (u8, String) {
    let Some((verb, args)) = argv.split_first() else {
        return (script::EXIT_USAGE, "no command".into());
    };
    let cmd = match script::parse(verb, args) {
        Ok(c) => c,
        Err(e) => return (script::EXIT_USAGE, format!("{e:#}")),
    };
    let (tx, rx) = mpsc::sync_channel(1);
    if hub
        .jobs
        .send(ScriptJob {
            cmd,
            caller,
            reply: tx,
        })
        .is_err()
    {
        return (script::EXIT_ERROR, "session is shutting down".into());
    }
    // The app answers within a tick; a longer wait means it is wedged, and a
    // script that hangs forever is worse than one that reports it.
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(text)) => (script::EXIT_OK, text),
        Ok(Err(e)) => (script::EXIT_ERROR, e),
        Err(_) => (script::EXIT_ERROR, "session did not answer".into()),
    }
}

/// Hold a connection open until the process exits, so that the peer's EOF
/// means "the session is gone" and `kill-session` can wait for it honestly.
fn park() -> ! {
    loop {
        thread::sleep(Duration::from_millis(50));
    }
}

/// Every non-blank cell of the last frame. The client has just been told to
/// clear, so blanks are already correct and not worth the bytes.
fn snapshot(screen: &Buffer) -> Vec<WireCell> {
    let area = screen.area;
    let mut out = Vec::new();
    for y in area.top()..area.bottom() {
        let mut covered = 0;
        for x in area.left()..area.right() {
            let Some(cell) = screen.cell((x, y)) else {
                continue;
            };
            // Under the right half of a wide glyph. ratatui never sends that
            // cell, so what is stored there is from some older frame.
            if x < covered {
                continue;
            }
            covered = x.saturating_add(cell.cell_width());
            if cell.diff_option == CellDiffOption::Skip || cell == &Cell::EMPTY {
                continue;
            }
            out.push(WireCell {
                x,
                y,
                symbol: cell.symbol().to_string(),
                style: cell_style(cell),
            });
        }
    }
    out
}

/// Give the session away and stop being it.
///
/// The app thread does the packing, because it is the only thread that may
/// touch the panes. If anything at all goes wrong the answer is to say so and
/// carry on serving: the session is still here and still whole.
fn hand_over(hub: &Hub, out: &mut UnixStream) {
    // Two at once would duplicate every pty into two servers, both of them
    // reading it and both of them armed to kill the shell.
    if HANDING_OVER.swap(true, Ordering::SeqCst) {
        let _ = proto::write_msg(
            out,
            &ServerMsg::Error("a handover is already running".into()),
        );
        return;
    }
    let (tx, rx) = mpsc::sync_channel(1);
    hub.handovers.lock().unwrap().push(Handover { reply: tx });
    let packed = rx
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|_| Err("session did not respond".into()));
    let (snap, fds) = match packed {
        Ok(packed) => packed,
        Err(e) => {
            HANDING_OVER.store(false, Ordering::SeqCst);
            let _ = proto::write_msg(out, &ServerMsg::Error(e));
            return;
        }
    };
    // ponytail: if this side's wait for the confirmation times out (120s:
    // a machine asleep, a SIGSTOP) after the new server has renamed over the
    // socket, this server keeps shells nobody can reach. Closing that means
    // a two-phase commit between the two servers.
    if let Err(e) = migrate::give(out, &snap, &fds) {
        // Nothing more goes down this socket: a failed `give` may have left
        // half a frame on it, and another frame behind that is just noise the
        // far end would try to parse as a session.
        eprintln!("handover failed, keeping the session: {e:#}");
        HANDING_OVER.store(false, Ordering::SeqCst);
        return;
    }
    eprintln!("handed {} panes over; leaving them running", fds.len());
    // Best effort: waiting for the writers to send this would also keep the
    // reader threads here eating pane output the new server never sees.
    hub.detach_all("upgraded -- reattach with `ttmux attach`");
    // Every pane belongs to the new server now. Returning would drop the app,
    // which kills them, so nothing here may run a destructor ever again.
    unsafe { libc::_exit(0) }
}

// ------------------------------------------------------------ daemonising

/// Start a server for `session` and return once its socket will accept
/// connections. Does nothing if one is already running.
pub fn spawn(session: &str) -> Result<()> {
    spawn_at(session, None)
}

/// Start a server for `session` that takes the session over from the one
/// already running at `from`, and return once it has.
///
/// Forked from the caller, so it inherits whatever identity the caller has --
/// which is the entire point of [`crate::migrate`].
pub fn spawn_adopting(session: &str, from: &Path) -> Result<()> {
    spawn_at(session, Some(from))
}

fn spawn_at(session: &str, adopt: Option<&Path>) -> Result<()> {
    let path = proto::socket_path(session)?;
    // One start at a time from here to `bind`: two that both found nobody
    // home would each unlink the other's socket, and the loser's server could
    // never be reached again.
    let starting = path.parent().and_then(|d| fs::File::open(d).ok());
    if let Some(d) = &starting {
        unsafe { libc::flock(d.as_raw_fd(), libc::LOCK_EX) };
    }
    if adopt.is_none() && proto::is_live(&path) {
        return Ok(());
    }
    // While adopting, the real path is still the running server's: bind
    // beside it and move over it once the session is safely here.
    let bind = match adopt {
        Some(_) => migrate::pending_path(&path),
        None => path.clone(),
    };
    // A crashed server leaves the file behind; bind would fail on it.
    let _ = fs::remove_file(&bind);
    // Bound in the *parent*, before the fork: the caller attaches the moment
    // this returns, and the kernel queues connections on a listening socket
    // whether or not the child has reached `accept` yet. Binding in the child
    // would mean racing it, and a bind error would have nowhere to be printed.
    let listener = UnixListener::bind(&bind).with_context(|| format!("bind {}", bind.display()))?;
    let _ = fs::set_permissions(&bind, fs::Permissions::from_mode(0o600));
    // Before the fork, or the server would hold it for as long as it lives.
    drop(starting);
    // The app reads the session name from the environment. `TTMUX` is how a
    // pane knows it is inside this session, as `$TMUX` is for tmux.
    std::env::set_var("TTMUX_SESSION", session);
    std::env::set_var("TTMUX", &path);

    // fork, setsid, fork again: the first fork leaves the shell's job control,
    // setsid drops the controlling terminal (or the shell's SIGHUP on exit
    // takes the session with it), and the second fork makes the daemon a
    // non-session-leader so it can never acquire a controlling terminal again.
    match unsafe { libc::fork() } {
        -1 => bail!("fork: {}", io::Error::last_os_error()),
        0 => {}
        pid => {
            drop(listener);
            // The intermediate child exits at once; reap it so the caller is
            // not left with a zombie for the rest of its life.
            let mut status = 0;
            unsafe { libc::waitpid(pid, &mut status, 0) };
            return Ok(());
        }
    }
    unsafe { libc::setsid() };
    match unsafe { libc::fork() } {
        0 => {}
        _ => unsafe { libc::_exit(0) },
    }
    redirect_stdio(&log_path(session));
    no_unwinding();
    let adopt = adopt.map(|from| Adoption {
        from: from.to_path_buf(),
        pending: bind,
        path: path.clone(),
    });
    let code = i32::from(serve(listener, &path, adopt).is_err());
    unsafe { libc::_exit(code) }
}

/// What a forked server needs to take a session over: who has it, where this
/// server's socket is now, and where it belongs once the session is here.
struct Adoption {
    from: PathBuf,
    pending: PathBuf,
    path: PathBuf,
}

/// During a handover, turn a panic into an immediate exit.
///
/// Unwinding out of the app thread drops the `App`, and dropping an `App`
/// signals every pane's process group -- shells that now belong to another
/// server. The hook runs *before* the unwind, so no destructor runs. At any
/// other time a panic unwinds as it always did.
fn no_unwinding() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        if HANDING_OVER.load(Ordering::SeqCst) {
            unsafe { libc::_exit(101) }
        }
    }));
}

/// Where the daemon's stderr goes. `$TTMUX_LOG` overrides it.
pub fn log_path(session: &str) -> PathBuf {
    if let Some(p) = std::env::var_os("TTMUX_LOG") {
        return PathBuf::from(p);
    }
    proto::socket_dir()
        .unwrap_or_else(|_| std::env::temp_dir())
        .join(format!("{session}.log"))
}

/// stdio still points at the user's terminal until this runs, and the daemon
/// writing to it would scribble over the client's screen.
///
/// stderr goes to a file rather than to /dev/null: a panic in a detached
/// session is otherwise completely silent, which leaves a crash with no
/// evidence at all.
fn redirect_stdio(log: &Path) {
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            libc::dup2(null, 0);
            libc::dup2(null, 1);
            if null > 2 {
                libc::close(null);
            }
        }
        let Ok(c) = std::ffi::CString::new(log.as_os_str().as_bytes()) else {
            return;
        };
        let fd = libc::open(
            c.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
            0o600,
        );
        if fd < 0 {
            if null >= 0 {
                libc::dup2(null, 2);
            }
            return;
        }
        libc::dup2(fd, 2);
        if fd > 2 {
            libc::close(fd);
        }
    }
    crate::LOG.store(true, std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "--- ttmux {} started, pid {}",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    );
}

/// Run the session until it quits. Consumes the already-bound listener.
fn serve(listener: UnixListener, path: &Path, adopt: Option<Adoption>) -> Result<()> {
    let pending = adopt.as_ref().map(|a| a.pending.clone());
    let result = run(listener, adopt);
    // Whichever socket this process is on. Until the rename it is still the
    // pending one, and `path` belongs to the server that still has the
    // session; after it, the pending name is gone and `path` is ours.
    // An old server stopped mid-handover may already have been renamed
    // over: `path` is then the new server's.
    if !HANDING_OVER.load(Ordering::SeqCst) {
        let _ = fs::remove_file(match pending {
            Some(pending) if pending.exists() => pending,
            _ => path.to_path_buf(),
        });
    }
    result
}

fn run(listener: UnixListener, adopt: Option<Adoption>) -> Result<()> {
    let cfg_path = crate::config::config_path();
    let (cfg, bad) = match Config::load(&cfg_path) {
        Ok(cfg) => (cfg, None),
        Err(e) => {
            eprintln!("ttmux: {}: {e}; using defaults", cfg_path.display());
            (Config::default(), Some(format!("config: {e}")))
        }
    };
    // Everything the other server has to say happens here, before a single
    // pane is replayed: it is holding the session open until this returns,
    // and both processes are reading the same ptys until it lets go.
    let taken = match &adopt {
        None => None,
        Some(a) => {
            let (snap, fds, mut sock) = migrate::take(&a.from)?;
            // Take the name over before saying so: the old server exits on
            // the word, and a client attaching in between must find a server
            // here. The listener is already bound, so connections queue.
            fs::rename(&a.pending, &a.path)
                .with_context(|| format!("take over {}", a.path.display()))?;
            // The old server exits on this.
            proto::write_msg(&mut sock, &ClientMsg::Adopted)?;
            Some((snap, fds))
        }
    };
    // An adopted session keeps the size it had: laying it out at 80x24 first
    // would truncate every pane's replay before a client ever attached.
    let (w, h) = match &taken {
        Some((snap, _)) if snap.cols > 0 && snap.rows > 0 => (snap.cols, snap.rows),
        _ => DEFAULT_SIZE,
    };
    let (tx, rx) = mpsc::channel();
    let (jobs_tx, jobs_rx) = mpsc::channel();
    let (mirrors_tx, mirrors_rx) = mpsc::channel();
    let hub = Arc::new(Hub {
        state: Mutex::new(State {
            clients: vec![],
            size: (w, h),
            screen: Buffer::empty(ratatui::layout::Rect::new(0, 0, w, h)),
            cursor: None,
            next_id: 1,
            writers: vec![],
        }),
        jobs: jobs_tx,
        events: tx,
        kill: AtomicBool::new(false),
        colours: Mutex::new(None),
        env: Mutex::new(None),
        handovers: Mutex::new(vec![]),
        mirrors: mirrors_tx,
    });

    let area = Rect::new(0, 0, w, h);
    let mut app = match taken {
        None => App::new(cfg, cfg_path, area)?,
        Some((snap, fds)) => App::adopt(cfg, cfg_path, area, snap, fds),
    };
    // Else a typo loses every setting without a word.
    if let Some(e) = bad {
        app.note(e);
    }
    let mut term = Terminal::new(WireBackend {
        hub: hub.clone(),
        cursor: Position::new(0, 0),
    })?;
    let mut host = ServerHost {
        hub: hub.clone(),
        rx,
        jobs: jobs_rx,
        mirrors: mirrors_rx,
        from: None,
    };
    {
        let hub = hub.clone();
        thread::spawn(move || accept_loop(listener, hub));
    }

    let result = (|| -> Result<()> {
        loop {
            let exit = app.main_loop(&mut term, &mut host)?;
            if exit == Exit::Quit || hub.kill.load(Ordering::SeqCst) {
                return Ok(());
            }
            // The app detached. Only the client that pressed the key leaves;
            // a scripted detach has no client, so it sends everyone away.
            // The session itself keeps running, which is the whole point.
            match host.from.take() {
                Some(id) => hub.detach(id),
                None => hub.detach_all("detached"),
            }
            app.detached = false;
        }
    })();

    // Dropping the app kills every pane and its process group -- which is
    // right for a session that is ending, and fatal for one that has just
    // been handed to another server.
    if HANDING_OVER.load(Ordering::SeqCst) {
        std::mem::forget(app);
    } else {
        drop(app);
    }
    // Also when the session ended by itself: it tells the writers to stop
    // waiting on clients that are not reading.
    hub.kill.store(true, Ordering::SeqCst);
    hub.detach_all("server exiting");
    // `detach_all` dropped every sender, so each writer ends once it has
    // drained. Joining outside the lock, because the writers take it on the
    // way out.
    let writers = std::mem::take(&mut hub.state.lock().unwrap().writers);
    for w in writers {
        let _ = w.join();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_whose_queue_fills_is_caught_up_not_dropped() {
        let (events, _events_rx) = mpsc::channel();
        let (jobs, _jobs_rx) = mpsc::channel();
        let hub = Hub {
            state: Mutex::new(State {
                clients: vec![],
                size: (2, 1),
                screen: Buffer::empty(ratatui::layout::Rect::new(0, 0, 2, 1)),
                cursor: Some((1, 0)),
                next_id: 2,
                writers: vec![],
            }),
            events,
            jobs,
            kill: AtomicBool::new(false),
            colours: Mutex::new(None),
            env: Mutex::new(None),
            handovers: Mutex::new(vec![]),
            mirrors: mpsc::channel().0,
        };
        let (tx, rx) = mpsc::sync_channel(1);
        hub.state.lock().unwrap().clients.push(Client {
            id: 1,
            tx,
            cols: 2,
            rows: 1,
            behind: false,
            shape: ServerMsg::Passthrough(vec![]),
        });

        // A stalled link: frames pile up past the queue.
        for _ in 0..3 {
            hub.broadcast(&ServerMsg::Clear);
        }
        assert!(
            hub.state.lock().unwrap().clients[0].behind,
            "still attached"
        );
        assert!(matches!(rx.try_recv(), Ok(ServerMsg::Clear)));
        assert!(rx.try_recv().is_err(), "frames behind are skipped");

        // Neovim enters insert mode meanwhile, and says so only once.
        hub.broadcast(&ServerMsg::Passthrough(b"\x1b[6 q".to_vec()));

        // Drained: the writer gets one repaint, then frames flow again.
        let repaint = hub.catch_up(1).expect("a repaint for the missed frames");
        assert!(
            repaint
                .iter()
                .any(|m| matches!(m, ServerMsg::Passthrough(b) if b == b"\x1b[6 q")),
            "the cursor keeps the shape it had"
        );
        assert!(matches!(repaint[2], ServerMsg::Cursor(Some((1, 0)))));
        assert!(hub.catch_up(1).is_none());
        hub.broadcast(&ServerMsg::Clear);
        assert!(matches!(rx.try_recv(), Ok(ServerMsg::Clear)));

        // A writer that gave up is a client gone.
        drop(rx);
        hub.broadcast(&ServerMsg::Clear);
        assert!(hub.state.lock().unwrap().clients.is_empty());
    }

    #[test]
    fn a_new_client_does_not_see_what_a_wide_glyph_covered() {
        let hub = Arc::new(Hub {
            state: Mutex::new(State {
                clients: vec![],
                size: (4, 1),
                screen: Buffer::empty(ratatui::layout::Rect::new(0, 0, 4, 1)),
                cursor: None,
                next_id: 1,
                writers: vec![],
            }),
            events: mpsc::channel().0,
            jobs: mpsc::channel().0,
            kill: AtomicBool::new(false),
            colours: Mutex::new(None),
            env: Mutex::new(None),
            handovers: Mutex::new(vec![]),
            mirrors: mpsc::channel().0,
        });
        let mut term = Terminal::new(WireBackend {
            hub: hub.clone(),
            cursor: Position::ORIGIN,
        })
        .unwrap();
        for line in [["a", "b", "c", "d"], ["世", "", "c", "d"]] {
            term.draw(|f| {
                for (x, s) in (0..).zip(line) {
                    crate::render::put_cell(f.buffer_mut(), x, 0, s, Style::new());
                }
            })
            .unwrap();
        }

        // The cells go to a terminal in order, and the glyph moves its
        // cursor two columns: a leftover `b` would push `c` and `d` along.
        let screen = &hub.state.lock().unwrap().screen;
        let row: String = snapshot(screen).into_iter().map(|c| c.symbol).collect();
        assert_eq!(row, "世cd");
    }

    #[test]
    fn a_client_that_left_leaves_no_writer_behind() {
        let hub = Arc::new(Hub {
            state: Mutex::new(State {
                clients: vec![],
                size: (4, 1),
                screen: Buffer::empty(ratatui::layout::Rect::new(0, 0, 4, 1)),
                cursor: None,
                next_id: 1,
                writers: vec![],
            }),
            events: mpsc::channel().0,
            jobs: mpsc::channel().0,
            kill: AtomicBool::new(false),
            colours: Mutex::new(None),
            env: Mutex::new(None),
            handovers: Mutex::new(vec![]),
            mirrors: mpsc::channel().0,
        });
        for _ in 0..5 {
            let (mut client, server) = UnixStream::pair().unwrap();
            let hello = ClientMsg::Hello {
                proto: proto::PROTOCOL,
                cols: 4,
                rows: 1,
                term: String::new(),
                colours: None,
                env: vec![],
            };
            proto::write_msg(&mut client, &hello).unwrap();
            drop(client);
            client_thread(server, hub.clone());
            // Its writer hears of it a moment later.
            thread::sleep(Duration::from_millis(50));
        }
        let writers = hub.state.lock().unwrap().writers.len();
        assert_eq!(writers, 1, "kept the threads of clients long gone");
    }
}
