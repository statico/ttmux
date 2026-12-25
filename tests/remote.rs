//! `connect`: a second session's panes shown in the first, end to end.
//!
//! "ssh" here is a script that runs the remote command against the other
//! session's socket, so everything but the network is the real thing:
//! `ttmux proxy`, the mirror on the far server, and the link here.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use ttmux::proto::{self, ClientMsg, ServerMsg};

const TIMEOUT: Duration = Duration::from_secs(20);

struct Session {
    _dir: TempDir,
    sock: PathBuf,
    path: String,
}

impl Session {
    fn start(path: String) -> Session {
        Session::start_with(path, "")
    }

    fn start_with(path: String, config: &str) -> Session {
        let dir = tempfile::tempdir().unwrap();
        let s = Session {
            sock: dir.path().join("s.sock"),
            path,
            _dir: dir,
        };
        if !config.is_empty() {
            std::fs::write(s.sock.with_extension("toml"), config).unwrap();
        }
        assert!(s.run(&["new", "-d", "-s", "test"]).status.success());
        let deadline = Instant::now() + TIMEOUT;
        while !proto::is_live(&s.sock) {
            assert!(Instant::now() < deadline, "server did not come up");
            std::thread::sleep(Duration::from_millis(20));
        }
        s
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_ttmux"))
            .args(args)
            .env("TTMUX_SOCKET", &self.sock)
            .env("TTMUX_CONFIG", self.sock.with_extension("toml"))
            // A predictable shell, so the test does not depend on the
            // developer's dotfiles (#12).
            .env("SHELL", "/bin/sh")
            .env("PS1", "$ ")
            .env_remove("ENV")
            .env("TTMUX_LOG", self.sock.with_extension("log"))
            .env("PATH", &self.path)
            .env_remove("TTMUX")
            .output()
            .unwrap()
    }

    fn out(&self, args: &[&str]) -> String {
        String::from_utf8_lossy(&self.run(args).stdout).to_string()
    }

    #[track_caller]
    fn wait_for(&self, args: &[&str], want: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let got = self.out(args);
            if want(&got) {
                return got;
            }
            assert!(Instant::now() < deadline, "gave up on {args:?}: {got}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let Ok(mut sock) = std::os::unix::net::UnixStream::connect(&self.sock) else {
            return;
        };
        let _ = sock.set_read_timeout(Some(TIMEOUT));
        let _ = proto::write_msg(&mut sock, &ClientMsg::KillServer);
        while let Ok(Some(_)) = proto::read_msg::<_, ServerMsg>(&mut sock) {}
    }
}

/// A directory holding `ssh`, which runs its last argument with `sh` against
/// `remote`'s socket, and `ttmux`, this build.
fn fake_ssh(dir: &Path, remote: &Path) -> String {
    let ssh = dir.join("ssh");
    std::fs::write(
        &ssh,
        format!(
            "#!/bin/sh\nfor a; do last=$a; done\nTTMUX_SOCKET='{}' exec sh -c \"$last\"\n",
            remote.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ttmux"), dir.join("ttmux")).unwrap();
    format!("{}:{}", dir.display(), std::env::var("PATH").unwrap())
}

#[test]
fn a_remote_pane_shows_its_output_here_and_takes_keys_from_here() {
    let path = std::env::var("PATH").unwrap();
    let far = Session::start(path);
    let bin = tempfile::tempdir().unwrap();
    let near = Session::start(fake_ssh(bin.path(), &far.sock));

    assert!(near.run(&["connect", "farhost"]).status.success());
    near.wait_for(&["list-windows"], |w| w.lines().count() == 2);
    let id = near
        .out(&["list-panes", "-a", "-F", "#{window} #{id}"])
        .lines()
        .find_map(|l| l.strip_prefix("2 ").map(str::to_string))
        .expect("no pane in the remote window");

    // Keys typed here run over there, and what it prints comes back.
    assert!(near
        .run(&["send-keys", "-t", &id, "echo hi-$((6*7))", "Enter"])
        .status
        .success());
    far.wait_for(&["capture-pane"], |s| s.contains("hi-42"));
    near.wait_for(&["capture-pane", "-t", &id], |s| s.contains("hi-42"));

    // A split here is a split there, and so is a close.
    assert!(near.run(&["split-window", "-t", &id]).status.success());
    far.wait_for(&["list-panes"], |p| p.lines().count() == 2);
    let panes = near.wait_for(&["list-panes", "-a", "-F", "#{window} #{id}"], |p| {
        p.lines().filter(|l| l.starts_with("2 ")).count() == 2
    });
    let new = panes
        .lines()
        .filter_map(|l| l.strip_prefix("2 "))
        .find(|p| *p != id)
        .unwrap()
        .to_string();
    assert!(near.run(&["kill-pane", "-t", &new]).status.success());
    far.wait_for(&["list-panes"], |p| p.lines().count() == 1);

    // Letting go leaves the pane running over there.
    assert!(near.run(&["disconnect", "farhost"]).status.success());
    near.wait_for(&["list-windows"], |w| w.lines().count() == 1);
    assert!(far.out(&["list-panes"]).contains("%1"));
}

#[test]
fn a_remote_tab_with_more_panes_than_fit_loses_none_of_them() {
    let path = std::env::var("PATH").unwrap();
    let far = Session::start(path);
    let bin = tempfile::tempdir().unwrap();
    let near = Session::start(fake_ssh(bin.path(), &far.sock));
    // Split evenly, so that all of them fit over there.
    for (panes, side) in [(1, "-h"), (2, "-v"), (4, "-h"), (8, "-v")] {
        for pane in 1..=panes {
            let target = format!("%{pane}");
            assert!(far
                .run(&["split-window", side, "-t", &target])
                .status
                .success());
        }
    }

    assert!(near.run(&["connect", "farhost"]).status.success());
    near.wait_for(&["list-panes", "-a"], |p| p.lines().count() == 17);
}

#[test]
fn a_link_that_worked_keeps_trying_when_the_far_session_goes_away() {
    let path = std::env::var("PATH").unwrap();
    let far = Session::start(path);
    let bin = tempfile::tempdir().unwrap();
    let near = Session::start(fake_ssh(bin.path(), &far.sock));

    assert!(near.run(&["connect", "farhost"]).status.success());
    near.wait_for(&["list-windows"], |w| w.lines().count() == 2);
    drop(far);

    // The drop, then a retry that finds nothing there: still a drop, not the
    // end, so the tab stays (struck through) for when it comes back.
    let log = near.sock.with_extension("log");
    let deadline = Instant::now() + TIMEOUT;
    while std::fs::read_to_string(&log)
        .unwrap_or_default()
        .matches("farhost: ")
        .count()
        < 3
    {
        assert!(Instant::now() < deadline, "no retries in the log");
        std::thread::sleep(Duration::from_millis(100));
    }
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(!log.contains("giving up"), "{log}");
    assert_eq!(near.out(&["list-windows"]).lines().count(), 2);
}

#[test]
fn a_name_given_here_to_a_remote_tab_outlasts_a_change_over_there() {
    let path = std::env::var("PATH").unwrap();
    let far = Session::start(path);
    let bin = tempfile::tempdir().unwrap();
    let near = Session::start(fake_ssh(bin.path(), &far.sock));

    assert!(near.run(&["connect", "farhost"]).status.success());
    near.wait_for(&["list-windows"], |w| w.lines().count() == 2);
    assert!(near
        .run(&["rename-window", "-t", "2", "build"])
        .status
        .success());
    assert!(far.run(&["split-window"]).status.success());
    let tabs = near.wait_for(&["list-windows"], |w| w.contains("(2 panes)"));
    assert!(tabs.contains("2: build"), "{tabs}");

    // A new name given over there still shows here.
    assert!(far.run(&["rename-window", "deploy"]).status.success());
    near.wait_for(&["list-windows"], |w| w.contains("2: deploy"));
}

#[test]
fn an_upgrade_here_connects_again() {
    let path = std::env::var("PATH").unwrap();
    let far = Session::start(path);
    let bin = tempfile::tempdir().unwrap();
    let near = Session::start(fake_ssh(bin.path(), &far.sock));

    assert!(near.run(&["connect", "farhost"]).status.success());
    near.wait_for(&["list-windows"], |w| w.lines().count() == 2);
    assert!(near.run(&["upgrade"]).status.success());
    near.wait_for(&["list-windows"], |w| w.lines().count() == 2);
    near.wait_for(&["list-panes", "-a"], |p| p.lines().count() == 2);

    // And the other side's upgrade is only a drop.
    assert!(far.run(&["upgrade"]).status.success());
    let id = near
        .out(&["list-panes", "-a", "-F", "#{window} #{id}"])
        .lines()
        .find_map(|l| l.strip_prefix("2 ").map(str::to_string))
        .expect("no pane in the remote window");
    let log = near.sock.with_extension("log");
    let deadline = Instant::now() + TIMEOUT;
    while std::fs::read_to_string(&log)
        .unwrap_or_default()
        .matches("farhost: connected")
        .count()
        < 3
    {
        assert!(Instant::now() < deadline, "no reconnect in the log");
        std::thread::sleep(Duration::from_millis(50));
    }
    near.run(&["send-keys", "-t", &id, "echo hi-$((6*7))", "Enter"]);
    near.wait_for(&["capture-pane", "-t", &id], |s| s.contains("hi-42"));
}

#[test]
fn opening_a_file_from_a_remote_pane_opens_it_over_there() {
    let path = std::env::var("PATH").unwrap();
    let far = Session::start_with(path, "[open.commands]\n\".md\" = \"cat {}; sleep 60\"\n");
    let bin = tempfile::tempdir().unwrap();
    let near = Session::start(fake_ssh(bin.path(), &far.sock));
    let docs = tempfile::tempdir().unwrap();
    std::fs::write(docs.path().join("plan.md"), "opened-there\n").unwrap();

    assert!(near.run(&["connect", "farhost"]).status.success());
    near.wait_for(&["list-windows"], |w| w.lines().count() == 2);
    let id = near
        .out(&["list-panes", "-a", "-F", "#{window} #{id}"])
        .lines()
        .find_map(|l| l.strip_prefix("2 ").map(str::to_string))
        .expect("no pane in the remote window");
    let cd = format!("cd '{}'", docs.path().display());
    assert!(near
        .run(&["send-keys", "-t", &id, &cd, "Enter"])
        .status
        .success());
    far.wait_for(&["list-panes", "-F", "#{pane_current_path}"], |p| {
        p.contains(&*docs.path().file_name().unwrap().to_string_lossy())
    });

    // The path means a file over there, found from that pane's directory,
    // and the far server's own [open] picks what shows it.
    assert!(near
        .run(&["open-file", "-t", &id, "plan.md"])
        .status
        .success());
    let panes = far.wait_for(&["list-panes", "-F", "#{pane_id}=#{@opened-from}"], |p| {
        p.contains("=%1")
    });
    let viewer = panes.lines().find_map(|l| l.strip_suffix("=%1")).unwrap();
    far.wait_for(&["capture-pane", "-t", viewer], |s| {
        s.contains("opened-there")
    });
}

#[test]
fn a_split_while_the_link_is_coming_back_does_not_break_it() {
    let path = std::env::var("PATH").unwrap();
    let far = Session::start(path);
    let bin = tempfile::tempdir().unwrap();
    let near = Session::start(fake_ssh(bin.path(), &far.sock));

    assert!(near.run(&["connect", "farhost"]).status.success());
    near.wait_for(&["list-windows"], |w| w.lines().count() == 2);
    let id = near
        .out(&["list-panes", "-a", "-F", "#{window} #{id}"])
        .lines()
        .find_map(|l| l.strip_prefix("2 ").map(str::to_string))
        .expect("no pane in the remote window");

    // From here on ssh takes a while to get through, and says it has begun.
    let ssh = bin.path().join("ssh");
    let dialing = bin.path().join("dialing");
    let script = std::fs::read_to_string(&ssh).unwrap().replacen(
        "\n",
        &format!("\ntouch '{}'; sleep 2\n", dialing.display()),
        1,
    );
    std::fs::write(&ssh, script).unwrap();
    assert!(far.run(&["upgrade"]).status.success());
    let deadline = Instant::now() + TIMEOUT;
    while !dialing.exists() {
        assert!(Instant::now() < deadline, "no reconnect");
        std::thread::sleep(Duration::from_millis(20));
    }
    near.run(&["split-window", "-t", &id]);

    let log = near.sock.with_extension("log");
    let log = loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.matches("farhost: connected").count() == 2 {
            break text;
        }
        assert!(Instant::now() < deadline, "never came back: {text}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(log.matches("retrying").count(), 1, "{log}");
}
