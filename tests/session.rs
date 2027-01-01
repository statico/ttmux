//! End-to-end attach/detach against a real daemon.
//!
//! Every test gets its own `$TTMUX_SOCKET` and its own config under a
//! `tempfile` directory, and kills its server in `Drop`: a test that leaked a
//! daemon onto the machine, or touched the user's real sessions, would be a
//! defect in the test.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use ttmux::proto::{self, ClientMsg, ServerMsg};

const TIMEOUT: Duration = Duration::from_secs(10);

struct Session {
    _dir: TempDir,
    sock: PathBuf,
}

impl Session {
    fn start() -> Session {
        Session::start_with(Command::new(env!("CARGO_BIN_EXE_ttmux")))
    }

    /// `ttmux`, or something that runs it with the same arguments.
    fn start_with(mut ttmux: Command) -> Session {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s.sock");
        // An empty config: the app falls back to defaults rather than
        // reading whatever the developer running the tests has, and does not
        // open the first-run welcome over the keys a test sends.
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, "").unwrap();
        let status = ttmux
            .args(["new", "-d", "-s", "test"])
            .env("TTMUX_SOCKET", &sock)
            .env("TTMUX_CONFIG", &cfg)
            // A predictable shell, so the test does not depend on the
            // developer's dotfiles (#12).
            .env("SHELL", "/bin/sh")
            .env("PS1", "$ ")
            .env_remove("ENV")
            .status()
            .unwrap();
        assert!(status.success(), "ttmux new -d failed");
        let s = Session { _dir: dir, sock };
        assert!(s.live(), "server did not come up");
        s
    }

    fn live(&self) -> bool {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if proto::is_live(&self.sock) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn attach(&self, cols: u16, rows: u16) -> Client {
        let sock = UnixStream::connect(&self.sock).unwrap();
        sock.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut c = Client { sock };
        c.send(&ClientMsg::Hello {
            proto: proto::PROTOCOL,
            cols,
            rows,
            term: "xterm-256color".into(),
            colours: None,
            env: vec![],
        });
        match c.recv() {
            Some(ServerMsg::Welcome { proto: v, .. }) => assert_eq!(v, proto::PROTOCOL),
            other => panic!("expected Welcome, got {other:?}"),
        }
        c
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let Ok(mut sock) = UnixStream::connect(&self.sock) else {
            return;
        };
        let _ = sock.set_read_timeout(Some(TIMEOUT));
        let _ = proto::write_msg(&mut sock, &ClientMsg::KillServer);
        while let Ok(Some(_)) = proto::read_msg::<_, ServerMsg>(&mut sock) {}
    }
}

struct Client {
    sock: UnixStream,
}

impl Client {
    fn send(&mut self, msg: &ClientMsg) {
        proto::write_msg(&mut self.sock, msg).unwrap();
    }

    /// `None` at a clean EOF; panics if the server went quiet instead.
    fn recv(&mut self) -> Option<ServerMsg> {
        match proto::read_msg::<_, ServerMsg>(&mut self.sock) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => panic!("timed out waiting"),
            Err(e) => panic!("read: {e}"),
        }
    }

    /// Read until a frame paints something at or past `x`, which is how a
    /// test sees the session's width without a terminal.
    fn wait_for_column(&mut self, x: u16) {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if let Some(ServerMsg::Draw(cells)) = self.recv() {
                if cells.iter().any(|c| c.x >= x) {
                    return;
                }
            }
        }
        panic!("nothing was ever drawn at column {x}");
    }

    fn type_line(&mut self, line: &str) {
        use crossterm::event::{Event, KeyCode, KeyEvent};
        let keys = line.chars().map(KeyCode::Char).chain([KeyCode::Enter]);
        for k in keys {
            self.send(&ClientMsg::Input(Event::Key(KeyEvent::from(k))));
        }
    }

    fn wait_for_clear(&mut self) {
        // A clear waits behind every frame queued before it, and a busy
        // machine is slow to read those.
        let deadline = Instant::now() + TIMEOUT * 6;
        while Instant::now() < deadline {
            if matches!(self.recv(), Some(ServerMsg::Clear)) {
                return;
            }
        }
        panic!("no clear");
    }
}

#[test]
fn attach_detach_reattach_keeps_the_session() {
    let s = Session::start();

    let mut a = s.attach(100, 40);
    a.wait_for_column(99);
    a.send(&ClientMsg::Detach);
    // The server says goodbye to this one client and closes it.
    loop {
        match a.recv() {
            Some(ServerMsg::Bye(_)) | None => break,
            Some(_) => {}
        }
    }
    drop(a);

    // The session outlives its last client: that is the whole point.
    assert!(proto::is_live(&s.sock));
    let mut b = s.attach(100, 40);
    b.wait_for_column(99);
}

#[test]
fn the_detach_key_detaches_only_the_client_that_pressed_it() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let s = Session::start();
    let mut a = s.attach(100, 40);
    a.wait_for_column(99);
    let mut b = s.attach(100, 40);
    b.wait_for_column(99);

    a.send(&ClientMsg::Input(Event::Key(KeyEvent::new(
        KeyCode::Char('t'),
        KeyModifiers::CONTROL,
    ))));
    a.send(&ClientMsg::Input(Event::Key(KeyEvent::from(
        KeyCode::Char('d'),
    ))));
    loop {
        match a.recv() {
            Some(ServerMsg::Bye(_)) | None => break,
            Some(_) => {}
        }
    }

    // `b` is still attached: it gets a fresh screen when it resizes.
    b.send(&ClientMsg::Input(Event::Resize(80, 30)));
    b.wait_for_clear();
}

#[test]
fn the_session_is_as_wide_as_its_narrowest_client() {
    let s = Session::start();
    let mut big = s.attach(100, 40);
    big.wait_for_column(99);

    let mut small = s.attach(60, 20);
    small.wait_for_column(59);

    // The big client is now painting a 60x20 session, not a 100x40 one. The
    // resize clears, and the frame after it is the whole screen at the new
    // size, so one frame is the whole assertion.
    big.wait_for_clear();
    let mut painted = 0;
    while painted == 0 {
        if let Some(ServerMsg::Draw(cells)) = big.recv() {
            for c in &cells {
                assert!(
                    c.x < 60 && c.y < 20,
                    "painted {},{} outside 60x20",
                    c.x,
                    c.y
                );
            }
            painted += cells.len();
        }
    }
    assert!(
        painted > 20,
        "only {painted} cells painted after the shrink"
    );

    // ...and losing the small client gives the width back.
    small.send(&ClientMsg::Detach);
    drop(small);
    big.wait_for_column(99);
}

#[test]
fn kill_server_takes_the_socket_with_it() {
    let s = Session::start();
    let mut a = s.attach(80, 24);
    a.send(&ClientMsg::KillServer);
    let deadline = Instant::now() + TIMEOUT;
    while proto::is_live(&s.sock) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!proto::is_live(&s.sock), "server outlived kill-server");
    assert!(!s.sock.exists(), "socket file was left behind");
}

/// Repaints the whole screen 20 times a second, `$n` times over. A client
/// that is not reading has a full socket buffer almost at once.
const CHURN: &str =
    "i=0; while [ $i -lt $n ]; do seq $i $((i+900)) | tr '\\n' ' '; sleep 0.05; i=$((i+1)); done";

#[test]
fn a_client_that_stops_reading_for_a_while_is_kept() {
    use crossterm::event::Event;
    let s = Session::start();
    let mut c = s.attach(200, 50);
    c.wait_for_column(199);
    c.type_line(&format!("n=100000; {CHURN}"));

    // A stalled terminal. Longer than any write timeout on the server.
    std::thread::sleep(Duration::from_secs(6));

    // Every frame is whole, including the one the stall cut in two...
    let mut repaints = 0;
    while repaints < 10 {
        match c.recv() {
            // The echo of the typed line is small frames; skip those.
            Some(ServerMsg::Draw(cells)) if cells.len() > 1000 => repaints += 1,
            Some(_) => {}
            None => panic!("the server hung up"),
        }
    }
    // ...and the session still listens to this client.
    c.send(&ClientMsg::Input(Event::Resize(80, 30)));
    c.wait_for_clear();
}

#[test]
fn a_client_that_stopped_reading_does_not_keep_the_server_alive() {
    let s = Session::start();
    let mut c = s.attach(200, 50);
    c.wait_for_column(199);
    // The shell exits by itself, so this is the session ending rather than
    // `kill-server`.
    c.type_line(&format!("n=40; {CHURN}; exit"));

    let deadline = Instant::now() + TIMEOUT;
    while s.sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!s.sock.exists(), "server waited on a client that is stuck");
    drop(c);
}

#[test]
fn a_client_on_a_slow_link_does_not_keep_the_server_alive() {
    let s = Session::start();
    let mut c = s.attach(200, 50);
    c.wait_for_column(199);
    c.type_line(&format!("n=100000; {CHURN}"));
    // Past the echo of that line. It is many small frames, and a socket full
    // of those takes a client this slow longer than the deadline.
    while !matches!(c.recv(), Some(ServerMsg::Draw(cells)) if cells.len() > 1000) {}
    // Long enough for its queue to fill.
    std::thread::sleep(Duration::from_secs(6));

    let mut kill = UnixStream::connect(&s.sock).unwrap();
    proto::write_msg(&mut kill, &ClientMsg::KillServer).unwrap();
    // It still reads, a frame now and then, so no write to it times out.
    let deadline = Instant::now() + Duration::from_secs(10);
    while s.sock.exists() && Instant::now() < deadline {
        c.recv();
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(!s.sock.exists(), "server waited for the whole queue");
}

#[test]
fn a_split_that_cannot_start_a_shell_keeps_the_session() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let s = Session::start();
    let mut c = s.attach(100, 40);
    c.wait_for_column(99);

    // The shell goes away under a running session: a typo in the config, or
    // an upgrade that moved it.
    std::fs::write(
        s.sock.with_file_name("config.toml"),
        "[general]\nshell = \"/nonexistent/sh\"\n",
    )
    .unwrap();
    let mut script = UnixStream::connect(&s.sock).unwrap();
    script.set_read_timeout(Some(TIMEOUT)).unwrap();
    let reload = ClientMsg::Command {
        argv: vec!["run".into(), "reload-config".into()],
        pane: None,
    };
    proto::write_msg(&mut script, &reload).unwrap();
    proto::read_msg::<_, ServerMsg>(&mut script).unwrap();

    c.send(&ClientMsg::Input(Event::Key(KeyEvent::new(
        KeyCode::Char('t'),
        KeyModifiers::CONTROL,
    ))));
    c.send(&ClientMsg::Input(Event::Key(KeyEvent::from(
        KeyCode::Char('v'),
    ))));

    // The pane that was there is still there, and still listens.
    let proof = s.sock.with_file_name("proof");
    c.type_line(&format!("touch {}", proof.display()));
    let deadline = Instant::now() + TIMEOUT;
    while !proof.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(proof.exists(), "a failed split ended the session");
}

#[test]
fn running_out_of_files_does_not_shut_the_door_for_good() {
    let mut sh = Command::new("sh");
    sh.args(["-c", "ulimit -n 40; exec \"$0\" \"$@\""])
        .arg(env!("CARGO_BIN_EXE_ttmux"));
    let s = Session::start_with(sh);
    drop(s.attach(80, 24));

    // More callers than the server has files for, then they all leave.
    let crowd: Vec<_> = (0..40)
        .filter_map(|_| UnixStream::connect(&s.sock).ok())
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    drop(crowd);
    std::thread::sleep(Duration::from_millis(500));

    assert!(
        UnixStream::connect(&s.sock).is_ok(),
        "nobody can attach to this session again"
    );
    s.attach(100, 40).wait_for_column(99);
}

/// A terminal that restores its windows runs `ttmux` in all of them at once.
#[test]
fn starting_a_session_many_times_at_once_makes_one_server() {
    for _ in 0..10 {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, "").unwrap();
        let starts: Vec<_> = (0..8)
            .map(|_| {
                Command::new(env!("CARGO_BIN_EXE_ttmux"))
                    .args(["new", "-d", "-s", "test"])
                    .env("TTMUX_SOCKET", dir.path().join("s.sock"))
                    .env("TTMUX_CONFIG", &cfg)
                    .env("TTMUX_LOG", &log)
                    .env("SHELL", "/bin/sh")
                    .env_remove("ENV")
                    .spawn()
                    .unwrap()
            })
            .collect();
        let failed = starts
            .into_iter()
            .filter_map(|mut c| (!c.wait().unwrap().success()).then_some(()))
            .count();
        // The daemons write the log, and may still be getting there.
        let deadline = Instant::now() + TIMEOUT;
        while !log.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        let text = std::fs::read_to_string(&log).unwrap();
        let pids: Vec<i32> = text
            .lines()
            .filter_map(|l| l.split_once("started, pid ")?.1.parse().ok())
            .collect();
        // By pid: a server that lost its socket cannot be asked to stop.
        for &pid in &pids {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        assert_eq!((pids.len(), failed), (1, 0), "(servers, failed starts)");
    }
}

#[test]
fn a_session_starts_in_the_directory_ttmux_was_run_from() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let mut ttmux = Command::new(env!("CARGO_BIN_EXE_ttmux"));
    ttmux.current_dir(&dir);
    let s = Session::start_with(ttmux);
    let out = Command::new(env!("CARGO_BIN_EXE_ttmux"))
        .args(["list-panes", "-F", "#{pane_current_path}"])
        .env("TTMUX_SOCKET", &s.sock)
        .env("TTMUX_CONFIG", "/dev/null")
        .output()
        .unwrap();
    let got = String::from_utf8_lossy(&out.stdout);
    assert_eq!(got.trim_end(), dir.to_string_lossy());
}

#[test]
fn a_new_client_gets_the_cursor_shape_the_program_asked_for() {
    fn wait_for_bar(c: &mut Client) {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if let Some(ServerMsg::Passthrough(b)) = c.recv() {
                if b == b"\x1b[6 q" {
                    return;
                }
            }
        }
        panic!("the cursor never became a bar");
    }
    let s = Session::start();
    let mut a = s.attach(100, 40);
    a.wait_for_column(99);
    // As neovim does on entering insert mode.
    a.type_line("printf '\\033[6 q'");
    wait_for_bar(&mut a);
    a.send(&ClientMsg::Detach);
    drop(a);

    // Same size, so nothing else about the screen has to change.
    let mut b = s.attach(100, 40);
    wait_for_bar(&mut b);
}

#[test]
fn a_new_client_gets_the_title_of_the_focused_pane() {
    fn wait_for_title(c: &mut Client) {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if let Some(ServerMsg::Passthrough(b)) = c.recv() {
                if b == b"\x1b]2;fix the parser\x1b\\" {
                    return;
                }
            }
        }
        panic!("the title never reached the terminal");
    }
    let s = Session::start();
    let mut a = s.attach(100, 40);
    a.wait_for_column(99);
    a.type_line("printf '\\033]2;fix the parser\\007'");
    wait_for_title(&mut a);
    a.send(&ClientMsg::Detach);
    drop(a);

    // Same title as before, which this terminal has not heard.
    let mut b = s.attach(100, 40);
    wait_for_title(&mut b);
}
