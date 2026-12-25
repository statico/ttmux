//! End-to-end: run the real `ttmux` binary inside a pty, type at it, and read
//! back what it painted. This is the test that catches "it builds but the
//! screen is blank".

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};

struct Harness {
    _child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    parser: vt100::Parser,
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    sock: std::path::PathBuf,
    cfg: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl Harness {
    fn start(cols: u16, rows: u16) -> Harness {
        Harness::spawn(cols, rows, Some(""))
    }

    /// No config on disk, which is what puts the app on the welcome screen.
    fn start_first_run(cols: u16, rows: u16) -> Harness {
        Harness::spawn(cols, rows, None)
    }

    /// Starts with `toml` already on disk, for the config-driven tests.
    /// The config is on disk *before* the server starts: it reads the file
    /// once at startup, so writing it afterwards is a race.
    fn start_with_config(cols: u16, rows: u16, toml: &str) -> Harness {
        Harness::spawn(cols, rows, Some(toml))
    }

    /// Rewrites the config while ttmux is running. Hot reload is what turns
    /// this into a repaint.
    fn write_config(&self, toml: &str) {
        std::fs::write(&self.cfg, toml).unwrap();
    }

    fn spawn(cols: u16, rows: u16, config: Option<&str>) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();

        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_ttmux"));
        // A predictable shell and a throwaway config, so the test does not
        // depend on the developer's dotfiles.
        cmd.env("TERM", "xterm-256color");
        cmd.env("SHELL", "/bin/sh");
        cmd.env("PS1", "$ ");
        let cfg_path = dir.path().join("ttmux.toml");
        // An empty file is a default config, and its mere existence is what
        // tells the app this is not a first run. Without it every smoke test
        // would open on the keymap picker.
        if let Some(toml) = config {
            std::fs::write(&cfg_path, toml).unwrap();
        }
        cmd.env("TTMUX_CONFIG", &cfg_path);
        cmd.env("TTMUX_SESSION", "test");
        // `make check` run from inside ttmux must not look nested.
        cmd.env_remove("TTMUX");
        // Its own server, in its own directory: without this every test in
        // this file would attach to the same session and to the developer's.
        let sock = dir.path().join("ttmux.sock");
        cmd.env("TTMUX_SOCKET", &sock);
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });

        Harness {
            cfg: cfg_path,
            writer: pair.master.take_writer().unwrap(),
            master: pair.master,
            _child: child,
            parser: vt100::Parser::new(rows, cols, 0),
            rx,
            sock,
            _dir: dir,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
        self.writer.flush().unwrap();
    }

    fn screen(&self) -> String {
        self.parser.screen().contents()
    }

    /// Pump output until `f` matches the screen, or fail after 10s.
    fn wait_for(&mut self, what: &str, f: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            while let Ok(chunk) = self.rx.try_recv() {
                self.parser.process(&chunk);
            }
            if f(&self.screen()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for {what}; screen was:\n{}",
            self.screen()
        );
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self._child.kill();
        // Killing the client leaves the session server running -- that is the
        // point of it -- so the test has to end the session as well.
        if let Ok(mut sock) = std::os::unix::net::UnixStream::connect(&self.sock) {
            let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = ttmux::proto::write_msg(&mut sock, &ttmux::proto::ClientMsg::KillServer);
            let _ = sock.read_to_end(&mut Vec::new());
        }
    }
}

#[test]
fn it_starts_draws_a_pane_and_runs_a_command() {
    let mut h = Harness::start(80, 24);

    // A bordered pane and the status bar show up on their own.
    h.wait_for("the first pane border", |s| {
        s.contains('╭') && s.contains('╯')
    });
    h.wait_for("the status bar", |s| s.contains("test"));

    // The shell inside the pane is live. The quotes mean the echoed input
    // reads `t''tmux-ok`, so a match proves we are seeing real *output*, not
    // just the characters we typed.
    h.send(b"echo t''tmux-ok\r");
    h.wait_for("command output", |s| s.contains("ttmux-ok"));
}

#[test]
fn prefix_percent_splits_the_window() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));
    let before = h.screen().matches('╭').count();

    h.send(b"\x14v"); // ctrl+t v, vim vsplit
    h.wait_for("a second pane", |s| s.matches('╭').count() > before);

    // Both panes are live shells, and typing goes to the new one.
    h.send(b"echo new''-pane-ok\r");
    h.wait_for("output in the new pane", |s| s.contains("new-pane-ok"));
}

#[test]
fn the_help_overlay_opens_and_closes() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));

    h.send(b"\x14?"); // ctrl+t ?
    h.wait_for("the help overlay", |s| {
        s.contains("help") && s.contains("split")
    });

    h.send(b"\x1b"); // any key closes it
    h.wait_for("help to close", |s| !s.contains("any other key closes"));
}

#[test]
fn the_leader_key_shows_what_can_follow_it() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));

    h.send(b"\x14"); // ctrl+t, and nothing after it
    h.wait_for("the which-key popup", |s| {
        s.contains("ctrl+t") && s.contains("new-tab")
    });

    // The second chord still works: the popup is a hint, not a mode.
    h.send(b"c");
    h.wait_for("a second tab", |s| !s.contains("new-tab"));
}

#[test]
fn the_command_line_runs_a_scripting_command() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));

    h.send(b"\x14:"); // ctrl+t :
    h.wait_for("the command line", |s| {
        s.contains("send-keys  capture-pane")
    });
    h.send(b"spl\t"); // completion fills in the rest
    h.wait_for("the completed command", |s| s.contains("split-window"));
    h.send(b" -h\r");
    h.wait_for("a second pane", |s| s.matches('╭').count() > 1);
}

#[test]
fn a_pane_breaks_out_into_its_own_tab_and_joins_back() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));
    h.send(b"\x14v"); // two panes in one tab
    h.wait_for("a second pane", |s| s.matches('╭').count() > 1);

    h.send(b"\x14!"); // break-pane
    h.wait_for("a second tab", |s| {
        s.matches('╭').count() == 1 && s.contains("2:")
    });

    h.send(b"\x14@"); // join-pane asks which tab
    h.wait_for("the join prompt", |s| s.contains("Join pane into tab"));
    h.send(b"1\r");
    h.wait_for("both panes together again", |s| s.matches('╭').count() > 1);
}

#[test]
fn ctrl_and_a_digit_or_the_prefix_and_a_digit_go_to_a_tab() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));
    h.send(b"\x14v"); // tab 1 gets two panes, so it can be told apart
    h.wait_for("a second pane", |s| s.matches('╭').count() == 2);
    h.send(b"\x14c"); // tab 2 has one
    h.wait_for("a second tab", |s| s.matches('╭').count() == 1);

    h.send(b"\x1b[49;5u"); // ctrl+1 in the kitty keyboard protocol
    h.wait_for("tab 1", |s| s.matches('╭').count() == 2);
    h.send(b"\x142"); // ctrl+t 2
    h.wait_for("tab 2", |s| s.matches('╭').count() == 1);
}

#[test]
fn ctrl_shift_brackets_step_through_the_tabs() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));
    h.send(b"\x14v"); // tab 1 gets two panes, so it can be told apart
    h.wait_for("a second pane", |s| s.matches('╭').count() == 2);
    h.send(b"\x14c");
    h.wait_for("a second tab", |s| s.matches('╭').count() == 1);

    h.send(b"\x1b[91;6u"); // ctrl+shift+[ in the kitty keyboard protocol
    h.wait_for("tab 1", |s| s.matches('╭').count() == 2);
    h.send(b"\x1b[125;5u"); // ctrl+}, as a terminal that shifts it sends
    h.wait_for("tab 2", |s| s.matches('╭').count() == 1);
}

#[test]
fn ctrl_quote_finds_a_pane_by_name() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));
    h.send(b"\x14v"); // tab 1 gets two panes, so it can be told apart
    h.wait_for("a second pane", |s| s.matches('╭').count() == 2);
    h.send(b"\x14c");
    h.wait_for("a second tab", |s| s.matches('╭').count() == 1);

    h.send(b"\x1b[39;5u"); // ctrl+' in the kitty keyboard protocol
    h.wait_for("the switcher", |s| {
        s.contains("Jump to") && s.contains("1.2")
    });
    h.send(b"1.2\r");
    h.wait_for("tab 1", |s| s.matches('╭').count() == 2);
}

#[test]
fn the_settings_overlay_opens() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));

    h.send(b"\x14,"); // ctrl+t ,
    h.wait_for("the settings panel", |s| {
        s.contains("Appearance") && s.contains("General")
    });
}

#[test]
fn quitting_exits_cleanly() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));

    h.send(b"\x14Q"); // ctrl+t shift+q
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = h._child.try_wait() {
            assert!(status.success(), "ttmux exited with {status:?}");
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("ttmux did not exit after ctrl+t shift+q");
}

/// Print a real session. `cargo test --test smoke -- --ignored --nocapture`.
#[test]
#[ignore = "visual aid, not an assertion"]
fn snapshot() {
    let mut h = Harness::start(100, 28);
    h.wait_for("the first pane", |s| s.contains('╭'));
    h.send(b"\x14%");
    h.wait_for("a second pane", |s| s.matches('╭').count() > 1);
    h.send(b"\x14s"); // ctrl+t s, vim split
    h.wait_for("a third pane", |s| s.matches('╭').count() > 2);
    h.send(b"echo hello from t''tmux\r");
    h.wait_for("output", |s| s.contains("hello from ttmux"));
    println!("{}", h.screen());
}

/// SGR (1006) mouse report: press/drag/release at 1-based (col, row).
fn mouse(button: u8, col: u16, row: u16, release: bool) -> Vec<u8> {
    format!(
        "\x1b[<{};{};{}{}",
        button,
        col + 1,
        row + 1,
        if release { 'm' } else { 'M' }
    )
    .into_bytes()
}

#[test]
fn clicking_a_pane_moves_focus_and_dragging_a_divider_resizes() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));
    h.send(b"\x14%"); // split right; focus moves to the right-hand pane
    h.wait_for("a second pane", |s| s.matches('╭').count() > 1);

    // The divider between the two panes sits at column 39/40. Grab it and drag
    // it left; the left pane's top border must get shorter.
    let width_of_first_pane = |s: &str| s.lines().next().unwrap_or("").find('╮').unwrap_or(0);
    let before = width_of_first_pane(&h.screen());
    h.send(&mouse(0, 39, 10, false));
    h.send(&mouse(32, 25, 10, false)); // drag (button 0 + 32)
    h.send(&mouse(0, 25, 10, true));
    h.wait_for("the divider to move left", |s| {
        width_of_first_pane(s) < before
    });

    // Clicking inside the left pane focuses it: type and the text lands there.
    h.send(&mouse(0, 5, 5, false));
    h.send(&mouse(0, 5, 5, true));
    h.send(b"echo left''-pane-ok\r");
    h.wait_for("output in the left pane", |s| {
        let line = s
            .lines()
            .find(|l| l.contains("left-pane-ok"))
            .unwrap_or_default();
        // It must appear to the left of the divider, i.e. in the first pane.
        line.find("left-pane-ok").unwrap_or(usize::MAX) < 25
    });
}

#[test]
fn dragging_a_tile_by_its_title_snaps_it_into_another_pane() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));
    h.send(b"\x14%"); // split right: two panes side by side
    h.wait_for("a second pane", |s| s.matches('╭').count() > 1);
    let tops_on_row0 = |s: &str| s.lines().next().unwrap_or("").matches('╭').count();
    h.wait_for("two panes on the top row", |s| tops_on_row0(s) == 2);

    // Grab the right-hand pane by its title and drop it on the bottom half of
    // the left one. The columns become stacked rows, so the top row of the
    // screen ends up with a single pane on it.
    h.send(&mouse(0, 41, 0, false));
    h.send(&mouse(32, 20, 20, false));
    h.send(&mouse(0, 20, 20, true));
    h.wait_for("the panes to stack", |s| {
        tops_on_row0(s) == 1 && s.matches('╭').count() == 2
    });
}

#[test]
fn free_mode_lets_a_pane_be_dragged_around() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));
    h.send(b"\x14%");
    h.wait_for("a second pane", |s| s.matches('╭').count() > 1);

    h.send(b"\x14f"); // float the focused pane
    h.wait_for("free/floating layout", |s| s.matches('╭').count() > 1);

    // Grab the floating pane's top border and drag it down two rows.
    let top_borders = |s: &str| {
        s.lines()
            .enumerate()
            .filter(|(_, l)| l.contains('╭'))
            .map(|(i, _)| i)
            .collect::<Vec<_>>()
    };
    // The float is drawn last, so its top border is the lowest one on screen.
    let before = top_borders(&h.screen());
    let grab = *before.last().unwrap() as u16;
    h.send(&mouse(0, 60, grab, false));
    h.send(&mouse(32, 60, grab + 3, false));
    h.send(&mouse(0, 60, grab + 3, true));
    h.wait_for("the float to move", |s| {
        top_borders(s).last() == Some(&(grab as usize + 3))
    });
}

#[test]
fn a_script_types_into_a_pane_and_lists_what_it_finds() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('\u{256d}'));

    // Same socket and session the running server is on, which is all a
    // script inside a pane inherits from its environment.
    let run_from = |h: &Harness, pane: Option<&str>, args: &[&str]| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"));
        cmd.args(args)
            .env("TTMUX_CONFIG", &h.cfg)
            .env("TTMUX_SOCKET", &h.sock)
            .env("TTMUX", &h.sock)
            .env("TTMUX_SESSION", "test")
            .env_remove("TTMUX_PANE");
        if let Some(p) = pane {
            cmd.env("TTMUX_PANE", p);
        }
        let out = cmd.output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        )
    };
    let run = |h: &Harness, args: &[&str]| run_from(h, None, args);

    let (ok, out) = run(&h, &["list-panes"]);
    assert!(
        ok && out.lines().count() == 1 && out.contains("(active)"),
        "{out:?}"
    );

    // The keys land in the shell, which means they went down the same path a
    // keystroke does: `Enter` is a key name, the rest is text.
    let (ok, _) = run(&h, &["send-keys", "echo scripted-ok", "Enter"]);
    assert!(ok);
    h.wait_for("the scripted command's output", |s| {
        s.matches("scripted-ok").count() > 1
    });

    // The new pane's id comes back, so a script can target it at once.
    let (ok, out) = run(&h, &["split-window"]);
    assert!(ok && out == "%2", "{out:?}");
    h.wait_for("a second pane", |s| s.matches('\u{256d}').count() > 1);
    let (ok, out) = run(&h, &["list-panes"]);
    assert!(ok && out.lines().count() == 2, "{out:?}");

    // Focus is on %2 now, but a script run from inside %1 acts on %1, as
    // tmux reads $TMUX_PANE: the user clicking elsewhere must not redirect
    // an agent's capture of its own pane.
    let (ok, out) = run_from(&h, Some("1"), &["capture-pane"]);
    assert!(ok && out.contains("scripted-ok"), "{out:?}");
    let (ok, out) = run_from(&h, Some("2"), &["capture-pane"]);
    assert!(ok && !out.contains("scripted-ok"), "{out:?}");
    // An explicit target still wins over the caller's own pane.
    let (ok, out) = run_from(&h, Some("2"), &["capture-pane", "-t", "%1"]);
    assert!(ok && out.contains("scripted-ok"), "{out:?}");

    let (ok, _) = run(&h, &["rename-window", "scripted"]);
    assert!(ok);
    h.wait_for("the new window name", |s| s.contains("scripted"));

    // A command runs in the new pane instead of a shell, and a window is
    // reachable by the name it was given.
    let (ok, out) = run(&h, &["split-window", "-h", "echo cmd-ran; sleep 30"]);
    assert!(ok && out == "%3", "{out:?}");
    h.wait_for("the command's output", |s| s.contains("cmd-ran"));
    let (ok, _) = run(&h, &["select-window", "-t", "scripted"]);
    assert!(ok);
    let (ok, _) = run(&h, &["select-window", "-t", "nope"]);
    assert!(!ok);
    let (ok, out) = run(
        &h,
        &["list-windows", "-F", "#{window_index}:#{window_name}"],
    );
    assert!(ok && out == "1:scripted", "{out:?}");

    // A target that is not there is an error, not a silent hit on another
    // pane.
    let (ok, _) = run(&h, &["send-keys", "-t", "%99", "x"]);
    assert!(!ok);
}

#[test]
fn a_pane_of_another_session_is_not_the_caller_here() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('\u{256d}'));
    let run = |inside: &std::ffi::OsStr, args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"))
            .args(args)
            .env("TTMUX_CONFIG", &h.cfg)
            .env("TTMUX_SOCKET", &h.sock)
            .env("TTMUX", inside)
            .env("TTMUX_PANE", "1")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let here = h.sock.as_os_str();
    assert_eq!(run(here, &["split-window"]), "%2\n");
    // %1 is a pane of the other session, and here it is one nobody named.
    run("/tmp/elsewhere.sock".as_ref(), &["rename-pane", "far"]);
    run(here, &["rename-pane", "near"]);
    let panes = run(here, &["list-panes", "-F", "#{pane_id} #{pane_title}"]);
    assert_eq!(panes, "%1 near\n%2 far\n");
}

#[test]
fn commands_started_together_can_all_make_the_socket_directory() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let all: Vec<_> = (0..8)
            .map(|_| {
                std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"))
                    .arg("list-panes")
                    .env("XDG_RUNTIME_DIR", dir.path())
                    .env_remove("TTMUX_SOCKET")
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for one in all {
            let out = one.wait_with_output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(3), "not just no session: {err}");
        }
    }
}

#[test]
fn attaching_from_inside_a_pane_is_refused() {
    let sock = "/tmp/ttmux-nest-test.sock";
    let run = |inside: &str, args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"))
            .args(args)
            .env("TTMUX_CONFIG", "/tmp/ttmux-cli-test.toml")
            .env("TTMUX_SOCKET", sock)
            .env("TTMUX", inside)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?} from {inside}");
        String::from_utf8(out.stderr).unwrap()
    };
    // Inside the very session: refused, and unsetting TTMUX is not offered.
    let err = run(sock, &["attach", "-t", "x"]);
    assert!(err.contains("inside itself"), "{err}");
    // Inside another one: refused the tmux way.
    for args in [&["attach", "-t", "x"][..], &["new", "-s", "x"], &[]] {
        let err = run("/tmp/elsewhere.sock", args);
        assert!(err.contains("unset TTMUX"), "{args:?}: {err}");
    }
}

#[test]
fn a_help_flag_after_a_double_dash_is_for_the_command_being_run() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"))
        .args(["new-window", "--", "less", "--help"])
        .env("TTMUX_CONFIG", "/tmp/ttmux-cli-test.toml")
        .env("TTMUX_SOCKET", "/tmp/ttmux-cli-test-nobody.sock")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert_eq!(out.status.code(), Some(3), "printed ttmux's help: {text}");
}

#[test]
fn a_help_flag_inside_a_value_is_part_of_the_value() {
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"))
            .args(args)
            .env("TTMUX_CONFIG", "/tmp/ttmux-cli-test.toml")
            .env("TTMUX_SOCKET", "/tmp/ttmux-cli-test-nobody.sock")
            .output()
            .unwrap()
            .status
            .code()
    };
    // Exit 3 is "no session": the command got as far as looking for one.
    for args in [
        &[
            "set-option",
            "keys.ctrl+t |",
            "command",
            "split-window",
            "-h",
        ][..],
        &["new-window", "df", "-h"],
        &["send-keys", "-t", "%1", "ls", "Space", "-h", "Enter"],
    ] {
        assert_eq!(run(args), Some(3), "{args:?} printed help");
    }
    // In front of the value it still asks for help.
    assert_eq!(run(&["new-window", "-d", "-h"]), Some(0));
    assert_eq!(run(&["split-window", "-t", "%1", "--help"]), Some(0));
}

#[test]

fn help_for_a_session_command_does_not_run_it() {
    for args in [
        &["kill-session", "-t", "test", "--help"][..],
        &["upgrade", "--help"],
        &["attach", "-h"],
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"))
            .args(args)
            .env("TTMUX_CONFIG", "/tmp/ttmux-cli-test.toml")
            .env("TTMUX_SOCKET", "/tmp/ttmux-cli-test-nobody.sock")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("upgrade [-t NAME]"), "{args:?}: {out:?}");
        assert!(out.status.success(), "{args:?}: {out:?}");
    }
}

#[test]
fn kill_server_refuses_a_session_name() {
    // An empty directory of sessions, so there is nothing to end here.
    let dir = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"))
        .args(["kill-server", "-t", "work"])
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("TTMUX_SOCKET", dir.path().join("nobody"))
        .env("TTMUX_CONFIG", "/dev/null")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unexpected argument -t"), "{out:?}");
    assert!(!out.status.success());
}

#[test]
fn the_cli_answers_without_a_terminal() {
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"))
            .args(args)
            .env("TTMUX_CONFIG", "/tmp/ttmux-cli-test.toml")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).to_string(),
        )
    };

    let (ok, out) = run(&["--version"]);
    assert!(
        ok && out == format!("ttmux {}\n", env!("CARGO_PKG_VERSION")),
        "{out:?}"
    );

    let (ok, out) = run(&["--help"]);
    assert!(ok && out.contains("ctrl+t ,"), "{out:?}");

    let (ok, out) = run(&["--where"]);
    assert!(ok && out.trim() == "/tmp/ttmux-cli-test.toml", "{out:?}");

    // The dumped config is the real default config, and it parses back.
    let (ok, out) = run(&["--print-config"]);
    assert!(ok);
    let parsed: ttmux::config::Config = toml::from_str(&out).unwrap();
    assert_eq!(parsed, ttmux::config::Config::default());

    assert!(!run(&["--nonsense"]).0, "an unknown flag must fail");

    // A usage mistake is exit 2 whether or not a session is up, so a script
    // can tell a typo from "nothing running" without reading stderr.
    let code = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"))
            .args(args)
            .env("TTMUX_CONFIG", "/tmp/ttmux-cli-test.toml")
            .env("TTMUX_SOCKET", "/tmp/ttmux-cli-test-nobody.sock")
            .output()
            .unwrap()
            .status
            .code()
    };
    assert_eq!(code(&["kill-pane", "--oops"]), Some(2));
    assert_eq!(code(&["not-a-command"]), Some(2));
    assert_eq!(code(&["kill-pane"]), Some(3), "no session listening");
    let (ok, out) = run(&["list-commands", "--json"]);
    assert!(ok && out.contains("\"aliases\""), "{out:?}");
}

#[test]
fn a_reader_that_stops_early_is_not_a_crash() {
    for args in [
        &["--print-config"][..],
        &["--help"],
        &["list-commands"],
        &["split-window", "--help"],
    ] {
        // `ttmux ... | true`, without the race to be first.
        let (out, reader) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(reader);
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_ttmux"))
            .args(args)
            .stdout(std::os::fd::OwnedFd::from(out))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "{args:?}: {} {err}", run.status);
    }
}

#[test]
fn ctrl_backslash_reaches_the_pane_from_a_terminal_without_the_kitty_protocol() {
    let mut h = Harness::start(80, 24);
    // Answer the query every terminal answers, and not the kitty one.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = vec![];
    while !seen.windows(3).any(|w| w == b"\x1b[c") {
        assert!(Instant::now() < deadline, "the terminal was never asked");
        if let Ok(chunk) = h.rx.recv_timeout(Duration::from_millis(20)) {
            h.parser.process(&chunk);
            seen.extend(chunk);
        }
    }
    h.send(b"\x1b[?62;22c");
    h.wait_for("the first pane", |s| s.contains('╭'));
    h.send(b"stty -isig; echo rea''dy; cat -v\r");
    h.wait_for("cat", |s| s.contains("ready"));

    // The bytes for ctrl+\, ctrl+], ctrl+^ and ctrl+_, which crossterm
    // reads as ctrl+4 to ctrl+7: the keys that go to those tabs.
    h.send(b"<\x1c\x1d\x1e\x1f>\r");
    h.wait_for("the control keys", |s| s.contains("<^\\^]^^^_>"));
}

#[test]
fn keys_typed_while_the_terminal_is_being_asked_reach_the_pane() {
    let mut h = Harness::start(80, 24);
    // Hold the answer back until the terminal is asked.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = vec![];
    while !seen.windows(3).any(|w| w == b"\x1b[c") {
        assert!(Instant::now() < deadline, "the terminal was never asked");
        if let Ok(chunk) = h.rx.recv_timeout(Duration::from_millis(20)) {
            h.parser.process(&chunk);
            seen.extend(chunk);
        }
    }
    // A slow link: the user types on, before and after the answer.
    h.send(b"stty -isig; echo ty''ped");
    h.send(b"\x1b]11;rgb:1a1a/1b1b/2626\x1b\\\x1b[?62;22c-ahead; cat -v\r");
    h.wait_for("the typed line", |s| s.contains("typed-ahead"));
    // The answer still says that this terminal has no kitty protocol.
    h.send(b"<\x1c>\r");
    h.wait_for("the control key", |s| s.contains("<^\\>"));
}

#[test]
fn quitting_takes_the_shells_and_their_children_with_it() {
    // Quitting drops every `Pane` without going through `close_pane`, so this
    // is the one path where nothing explicitly kills the process group. A
    // backgrounded grandchild is the thing that survives if it regresses.
    let marker = "ttmux-orphan-probe-4311";
    // An odd duration, because the probe is `pgrep -f` and a plain `sleep
    // 300` matches anyone else's sleep on the machine as well as ours.
    let secs = "43110";
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));
    // `set -m` is what a shell with job control does, and it is the hard
    // case: the background job gets a process group of its own, so killing
    // the shell's group never reaches it. Linux shells do this on a tty.
    h.send(format!("set -m; sleep {secs} & echo {marker}-up\n").as_bytes());
    h.wait_for("the backgrounded child", |s| {
        s.contains(&format!("{marker}-up"))
    });

    h.send(b"\x14Q");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "ttmux did not exit after ctrl+t shift+q"
        );
        if matches!(h._child.try_wait(), Ok(Some(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // The shell reaps its own background job on exit, so give it a moment
    // rather than racing it. The deadline is generous because a loaded CI
    // runner takes seconds to get round to it, and the loop leaves early.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = std::process::Command::new("pgrep")
            .args(["-f", &format!("sleep {secs}")])
            .output()
            .unwrap();
        let hits = String::from_utf8_lossy(&out.stdout);
        if hits.trim().is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "sleep survived ttmux exiting: pids {}",
            hits.trim()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_help_overlay_hides_the_pane_behind_it() {
    // The real end-to-end check for bleed-through: fill the pane with a
    // distinctive word, open help over it, and require that word to be gone
    // from every row the overlay covers.
    let marker = "BLEEDMARKER";
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('╭'));
    h.send(format!("for i in 1 2 3 4 5 6 7 8 9 10 11 12; do echo {marker}; done\n").as_bytes());
    h.wait_for("the pane to fill", |s| s.matches(marker).count() >= 12);

    h.send(b"\x14?"); // ctrl+t ?
    h.wait_for("the help overlay", |s| s.contains("any other key closes"));

    // Only assert on the rows the overlay actually covers: from its title row
    // to its bottom border. Outside that the pane is supposed to show.
    let lines: Vec<String> = h.screen().lines().map(str::to_string).collect();
    let top = lines
        .iter()
        .position(|l| l.contains("help"))
        .expect("overlay title row");
    let bottom = lines[top..]
        .iter()
        .position(|l| l.contains('╰'))
        .expect("overlay bottom border")
        + top;
    assert!(bottom > top + 2, "overlay looks too small to test");
    for (y, line) in lines.iter().enumerate().take(bottom + 1).skip(top) {
        let covered: String = line.chars().skip(6).take(68).collect();
        assert!(
            !covered.contains(marker),
            "help let the pane through on row {y}: {line:?}"
        );
    }
}

#[test]
fn a_first_run_offers_the_keymap_picker_and_then_gets_out_of_the_way() {
    let mut h = Harness::start_first_run(80, 24);
    h.wait_for("the welcome panel", |s| {
        s.contains("Welcome to ttmux") && s.contains("Modern")
    });
    // It says the choice is not permanent, which is the whole point of
    // showing it before anyone has learned a key.
    h.wait_for("the reassurance", |s| s.contains("changed later"));

    // Pick stock tmux, and the closing screen names that preset's keys.
    h.send(b"2");
    h.wait_for("the closing screen", |s| {
        s.contains("You're ready to go") && s.contains("ctrl+b")
    });

    h.send(b"\r");
    h.wait_for("the picker to get out of the way", |s| {
        !s.contains("You're ready to go") && s.contains('\u{256d}')
    });

    // The preset it wrote is live: ctrl+b % splits, ctrl+t does nothing.
    h.send(b"\x02%");
    h.wait_for("a second pane", |s| s.matches('\u{256d}').count() >= 2);
}

/// A program that positions its cursor with HVP (`CSI … f`) rather than CUP
/// (`CSI … H`) must land where it asked. mpv's `--vo=tct` repositions with `f`
/// once per row of every frame; with those moves dropped the frame paints as
/// one long wrapping stream that scrolls the pane, and two half-frames end up
/// on screen at once.
#[test]
fn a_pane_honours_hvp_cursor_positioning() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('\u{256d}'));

    // What tct does, minus the colour: home, then one absolute move per row.
    // Rows 3..=6 of the pane, each with a marker wide enough that a wrapping
    // stream would visibly run them together.
    let x = "x".repeat(68);
    h.send(
        format!(
            "clear; for i in 3 4 5 6; do printf '\\033[%d;3fR%d{x}' $i $i; done; \
             printf '\\033[9;3fDO''NE'\r"
        )
        .as_bytes(),
    );
    h.wait_for("the last write", |s| s.contains("DONE"));

    // The pane's interior starts at (1, 1) of the screen and the escape's row
    // is 1-based, so `CSI N;3f` lands on screen row N and screen column 3.
    let lines: Vec<String> = h.screen().lines().map(str::to_string).collect();
    // Columns, not byte offsets: the border glyph is three bytes wide.
    let at = |row: &str, col: usize, s: &str| {
        row.chars().skip(col).take(s.chars().count()).eq(s.chars())
    };
    for (i, line) in lines.iter().enumerate().take(7).skip(3) {
        assert!(
            at(line, 3, &format!("R{i}")),
            "row {i} did not land at column 3:\n{}",
            h.screen()
        );
    }
    assert!(at(&lines[9], 3, "DONE"), "{}", h.screen());
    // Nothing wrapped into the rows in between.
    assert!(
        lines[7..9]
            .iter()
            .all(|l| l.trim_matches(|c| c == '\u{2502}' || c == ' ').is_empty()),
        "content wrapped past its row:\n{}",
        h.screen()
    );
}

/// A footer with one custom widget in it and nothing else to get in the way.
fn widget_config(command: &str, interval: u64) -> String {
    format!(
        r#"
[status.footer]
enabled = true
left = ["probe"]
center = []
right = []

[status.widgets.probe]
command = "{command}"
interval = {interval}
"#
    )
}

#[test]
fn a_config_that_does_not_parse_is_reported_at_the_start() {
    let mut h = Harness::start_with_config(80, 24, "[general]\nmouse = false\nshell = /bin/sh\n");
    h.wait_for("the config error", |s| {
        s.contains("config: TOML parse error at line 3")
    });
}

#[test]
fn a_custom_widget_shows_what_its_command_printed() {
    let mut h = Harness::start_with_config(80, 24, &widget_config("echo wid''get-ok", 60));
    h.wait_for("the widget's output in the bar", |s| {
        s.contains("widget-ok")
    });
}

#[test]
fn a_custom_widget_honours_tmux_colour_markup() {
    // The markup must not reach the screen as literal text; only `hot` does.
    let mut h = Harness::start_with_config(
        80,
        24,
        &widget_config("echo '#[fg=red,bold]h''ot#[default]'", 60),
    );
    h.wait_for("the styled output", |s| s.contains("hot"));
    assert!(
        !h.screen().contains("fg=red"),
        "markup was painted literally:\n{}",
        h.screen()
    );
}

#[test]
fn a_config_changed_on_disk_waits_for_a_reload() {
    let mut h = Harness::start_with_config(80, 24, &widget_config("echo be''fore", 60));
    h.wait_for("the first version", |s| s.contains("before"));

    // The file can run commands, so whatever wrote it must not get them run
    // behind the user's back; tmux also waits for `source-file`.
    h.write_config(&widget_config("echo af''ter", 60));
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert!(h.screen().contains("before"), "reloaded on its own");

    h.send(b"\x14r"); // ctrl+t r
    h.wait_for("the reloaded version", |s| s.contains("after"));
}

#[test]
fn a_widget_re_runs_on_its_interval() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("n");
    std::fs::write(&f, "1").unwrap();
    let cmd = format!(
        "cat {0}; awk '{{print $1+1}}' {0} > {0}.new; mv {0}.new {0}",
        f.display()
    );
    let mut h = Harness::start_with_config(80, 24, &widget_config(&cmd, 1));

    // The count it starts at is whatever the run took, so the assertion is
    // that the bar changes on its own, not that it shows any one number.
    h.wait_for("the first run", |s| {
        footer(s).chars().any(|c| c.is_ascii_digit())
    });
    let first = footer(&h.screen());
    h.wait_for("a later run", |s| footer(s) != first);
}

/// The status bar, which is the bottom line of the screen.
fn footer(screen: &str) -> String {
    screen
        .lines()
        .next_back()
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[test]
fn a_window_resized_while_the_terminal_is_being_asked_is_filled() {
    let mut h = Harness::start(80, 24);
    // Hold the answer back until the terminal is asked.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = vec![];
    while !seen.windows(3).any(|w| w == b"\x1b[c") {
        assert!(Instant::now() < deadline, "the terminal was never asked");
        if let Ok(chunk) = h.rx.recv_timeout(Duration::from_millis(20)) {
            h.parser.process(&chunk);
            seen.extend(chunk);
        }
    }
    let size = PtySize {
        rows: 30,
        cols: 100,
        pixel_width: 0,
        pixel_height: 0,
    };
    h.master.resize(size).unwrap();
    h.parser.screen_mut().set_size(30, 100);
    h.send(b"\x1b[?62;22c");
    h.wait_for("the status bar on the last row", |s| {
        s.lines().nth(29).is_some_and(|l| l.contains("test"))
    });
}

#[test]
fn a_cursor_position_query_is_answered_without_another_key() {
    let mut h = Harness::start(80, 24);
    h.wait_for("the first pane", |s| s.contains('\u{256d}'));

    // What fzf does before drawing: ask where the cursor is and block on the
    // reply. No key follows, so only ttmux can end the wait.
    h.send(
        b"clear; printf '\\033[2;4H\\033[6n'; stty raw -echo; \
          r=$(dd bs=6 count=1 2>/dev/null); stty sane; \
          echo \"Q$(printf %s \"$r\" | tr -d '\\033')Q\"\r",
    );
    h.wait_for("the reply", |s| s.contains("Q[2;4RQ"));
}
