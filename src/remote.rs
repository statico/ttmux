//! Panes from a ttmux session on another host, shown in this one.
//!
//! `connect HOST` runs `ssh HOST ttmux proxy`, which relays stdio to the
//! socket of the session already running there. Nothing new listens on
//! either host: the only way in is ssh, as that user. Over the link the
//! remote server sends its tab tree and each pane's raw output (a replay
//! first, then every byte its program prints); this side runs those bytes
//! through its own parser, so a remote pane is an ordinary [`Pane`] whose
//! pty happens to be a pipe and whose keys go back over ssh.
//!
//! [`Pane`]: crate::pty::Pane

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child as Process, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Result};
use portable_pty::{Child, ChildKiller, ExitStatus, MasterPty, PtySize};

use crate::layout::PaneId;
use crate::proto::{self, ClientMsg, ServerMsg};

/// Printed by `ttmux proxy` before the first frame, so whatever a login
/// script prints on the way in is skipped rather than read as a frame.
const SENTINEL: &str = "ttmux-proxy-ready";

/// What a pane on another host needs to reach it: its id there, and the
/// link its keys and sizes go out on.
#[derive(Debug, Clone)]
pub struct Remote {
    pub host: String,
    pub id: PaneId,
    link: Sender<ClientMsg>,
    /// Shared by every pane on the link: whether it is connected right now.
    up: Arc<AtomicBool>,
}

impl Remote {
    pub fn up(&self) -> bool {
        self.up.load(Ordering::Relaxed)
    }

    /// Run a scripting command in the remote session. The answer is not
    /// waited for: what it changes comes back as a new tree.
    pub fn command(&self, argv: &[&str]) {
        let argv = argv.iter().map(|s| s.to_string()).collect();
        let _ = self.link.send(ClientMsg::Command { argv, pane: None });
    }

    /// Size the pane over there, which pins it to this side's size.
    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.link.send(ClientMsg::PaneResize {
            pane: self.id,
            cols,
            rows,
        });
    }

    pub fn target(&self) -> String {
        format!("%{}", self.id)
    }
}

/// The "pty" of a remote pane: output arrives on a socket pair the link
/// writes into, and input and sizes go out over the link.
#[derive(Debug)]
pub struct RemoteMaster {
    remote: Remote,
    out: UnixStream,
}

impl RemoteMaster {
    pub fn remote(&self) -> &Remote {
        &self.remote
    }
}

impl MasterPty for RemoteMaster {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        self.remote.resize(size.cols, size.rows);
        Ok(())
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        bail!("a remote pane has no local pty")
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
        Ok(Box::new(self.out.try_clone()?))
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
        Ok(Box::new(RemoteWriter(self.remote.clone())))
    }

    fn process_group_leader(&self) -> Option<libc::pid_t> {
        None
    }

    fn as_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        None
    }

    fn tty_name(&self) -> Option<PathBuf> {
        None
    }
}

struct RemoteWriter(Remote);

impl Write for RemoteWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Keys typed while the link is down are dropped, not queued up to
        // land in whatever is running there by the time it comes back.
        if self.0.up() {
            let _ = self.0.link.send(ClientMsg::PaneInput {
                pane: self.0.id,
                bytes: buf.to_vec(),
            });
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A remote pane's "process". Killing it does nothing: dropping a pane here,
/// as every exit of this server does, must not close the pane over there.
/// Closing one on purpose goes over the link as `kill-pane`.
#[derive(Debug, Clone)]
pub struct RemoteChild {
    /// Set once the pane is gone there, or this side gave up on the link.
    dead: Arc<AtomicBool>,
}

impl ChildKiller for RemoteChild {
    fn kill(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(self.clone())
    }
}

impl Child for RemoteChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Ok(self
            .dead
            .load(Ordering::Relaxed)
            .then(|| ExitStatus::with_exit_code(0)))
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        Ok(ExitStatus::with_exit_code(0))
    }

    fn process_id(&self) -> Option<u32> {
        None
    }
}

/// A pane the link has just heard of, ready for the app to build.
pub struct NewPane {
    pub id: PaneId,
    pub cols: u16,
    pub rows: u16,
    pub master: RemoteMaster,
    pub child: RemoteChild,
}

pub enum LinkEvent {
    /// The remote tabs, each a label and its panes, and the panes in them
    /// this side has not seen before. A pane that has left the tree is
    /// already marked dead.
    Tree(Vec<(String, Vec<PaneId>)>, Vec<NewPane>),
    /// Lost, and retrying; the panes stay, marked offline.
    Down(String),
    /// Given up for good; every pane is dead.
    Fatal(String),
}

/// One `connect HOST`: a thread that keeps ssh running until dropped.
pub struct Link {
    pub host: String,
    pub events: Receiver<LinkEvent>,
    /// The name each remote pane's tab had in the last tree.
    pub labels: HashMap<PaneId, String>,
    stop: Arc<AtomicBool>,
    ssh: Arc<Mutex<Option<Process>>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(p) = self.ssh.lock().unwrap().as_mut() {
            let _ = p.kill();
        }
    }
}

/// Refuse anything ssh could read as an option or a config directive: a
/// host is letters, digits and `.-_@:[]`, and never starts with `-`.
/// (CVE-2023-51385 was a hostname with shell in it reaching `%h`.)
pub fn check_host(host: &str) -> Result<()> {
    let ok = !host.is_empty()
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_@:[]".contains(c));
    if !ok {
        bail!("not a host name: {host:?}");
    }
    Ok(())
}

impl Link {
    /// `known` says the link has worked before, so no failure ends it.
    pub fn connect(host: &str, known: bool) -> Result<Link> {
        check_host(host)?;
        let (events_tx, events) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let ssh = Arc::new(Mutex::new(None));
        let link = Link {
            host: host.to_string(),
            events,
            labels: HashMap::new(),
            stop: stop.clone(),
            ssh: ssh.clone(),
        };
        let host = host.to_string();
        std::thread::spawn(move || run(host, known, events_tx, stop, ssh));
        Ok(link)
    }
}

fn ssh_command(host: &str) -> Command {
    let mut cmd = Command::new("ssh");
    // No tty, no escape character, no agent or X forwarding, no prompts,
    // no forwards from ssh_config, no LocalCommand, no shared master whose
    // forwards we do not control; and a dead link is noticed within ~45s.
    cmd.args(["-T", "-e", "none", "-a", "-x"]);
    for o in [
        "BatchMode=yes",
        "ClearAllForwardings=yes",
        "PermitLocalCommand=no",
        "ControlMaster=no",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
    ] {
        cmd.args(["-o", o]);
    }
    // ponytail: a non-interactive ssh shell misses PATH set in .zprofile and
    // the like, so the usual install places are tried too. A setting for
    // the remote command, when someone's ttmux lives elsewhere.
    let remote = "PATH=\"$PATH:$HOME/.cargo/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin\" exec ttmux proxy";
    cmd.args(["--", host, remote]);
    cmd
}

/// The link thread: connect, relay, and on a drop wait and go again.
fn run(
    host: String,
    known: bool,
    events: Sender<LinkEvent>,
    stop: Arc<AtomicBool>,
    ssh: Arc<Mutex<Option<Process>>>,
) {
    let (link_tx, link_rx) = mpsc::channel::<ClientMsg>();
    let up = Arc::new(AtomicBool::new(false));
    // One writer for the life of the link, so a pane's handle stays good
    // across reconnects; between connections there is nowhere to write.
    let stdin: Arc<Mutex<Option<ChildStdin>>> = Arc::default();
    {
        let stdin = stdin.clone();
        std::thread::spawn(move || {
            for msg in link_rx {
                if let Some(w) = stdin.lock().unwrap().as_mut() {
                    let _ = proto::write_msg(w, &msg);
                }
            }
        });
    }
    let mut panes: HashMap<PaneId, (UnixStream, Arc<AtomicBool>)> = HashMap::new();
    let mut backoff = Duration::from_secs(1);
    // Once the link has worked, nothing is fatal: the far side going away
    // for a restart or an upgrade, or ssh failing for a while, is a drop.
    let mut ever = known;
    let fatal = loop {
        if stop.load(Ordering::SeqCst) {
            break None;
        }
        let s = Session {
            host: &host,
            events: &events,
            link: &link_tx,
            up: &up,
            panes: &mut panes,
        };
        let (why, fatal, got_tree) = s.run(&ssh, &stdin);
        ever |= got_tree;
        let fatal = fatal && !ever;
        up.store(false, Ordering::Relaxed);
        if let Some(p) = ssh.lock().unwrap().take().as_mut() {
            let _ = p.kill();
            let _ = p.wait();
        }
        *stdin.lock().unwrap() = None;
        if fatal || stop.load(Ordering::SeqCst) {
            break fatal.then_some(why);
        }
        if got_tree {
            backoff = Duration::from_secs(1);
        }
        let down = format!("{host}: {why}; retrying in {}s", backoff.as_secs());
        crate::log(&down);
        if events.send(LinkEvent::Down(down)).is_err() {
            break None;
        }
        let until = std::time::Instant::now() + backoff;
        while std::time::Instant::now() < until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(100));
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    };
    for (_, dead) in panes.values() {
        dead.store(true, Ordering::Relaxed);
    }
    if let Some(why) = fatal {
        crate::log(format!("{host}: {why}; giving up"));
        let _ = events.send(LinkEvent::Fatal(format!("{host}: {why}")));
    }
}

struct Session<'a> {
    host: &'a str,
    events: &'a Sender<LinkEvent>,
    link: &'a Sender<ClientMsg>,
    up: &'a Arc<AtomicBool>,
    panes: &'a mut HashMap<PaneId, (UnixStream, Arc<AtomicBool>)>,
}

impl Session<'_> {
    /// One ssh connection, start to end: why it ended, whether that is
    /// final, and whether it got as far as a tree.
    fn run(
        self,
        ssh: &Mutex<Option<Process>>,
        stdin: &Mutex<Option<ChildStdin>>,
    ) -> (String, bool, bool) {
        let mut child = match ssh_command(self.host)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return (format!("ssh: {e}"), true, false),
        };
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let mut mine = child.stdin.take().unwrap();
        *ssh.lock().unwrap() = Some(child);
        // The last thing ssh said, which is the reason when it fails.
        let said = Arc::new(Mutex::new(String::new()));
        {
            let said = said.clone();
            let host = self.host.to_string();
            std::thread::spawn(move || {
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    crate::trace(|| format!("{host} ssh: {line}"));
                    if !line.trim().is_empty() {
                        *said.lock().unwrap() = line.trim().to_string();
                    }
                }
            });
        }
        let ended = |default: &str| {
            // stderr is read on its own thread; give it a moment to catch up.
            std::thread::sleep(Duration::from_millis(100));
            let s = said.lock().unwrap().clone();
            if s.is_empty() {
                default.to_string()
            } else {
                s
            }
        };

        let mut r = BufReader::new(out);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let why = ended("ssh exited");
                    // Asked for a password or a host key: retrying will not
                    // answer it, a terminal will.
                    let fatal = why.contains("Permission denied")
                        || why.contains("Host key verification failed")
                        || why.contains("command not found");
                    let why = if fatal {
                        format!("{why} (run `ssh {}` once by hand)", self.host)
                    } else {
                        why
                    };
                    return (why, fatal, false);
                }
                Ok(_) if line.trim_end() == SENTINEL => break,
                Ok(_) => {}
            }
        }
        // The far server takes the first message for a handshake, so nothing
        // the panes send may go ahead of this one.
        let hello = ClientMsg::Mirror {
            proto: proto::PROTOCOL,
        };
        let _ = proto::write_msg(&mut mine, &hello);
        *stdin.lock().unwrap() = Some(mine);

        let mut got_tree = false;
        loop {
            match proto::read_msg::<_, ServerMsg>(&mut r) {
                Ok(Some(ServerMsg::Tree(tabs))) => {
                    if !got_tree {
                        crate::log(format!("{}: connected", self.host));
                    }
                    crate::trace(|| format!("{} tree: {tabs:?}", self.host));
                    got_tree = true;
                    self.up.store(true, Ordering::Relaxed);
                    let mut new = vec![];
                    let mut seen = vec![];
                    let tabs = tabs
                        .into_iter()
                        .map(|(label, ps)| {
                            let ids = ps.iter().map(|p| p.0).collect();
                            for (id, cols, rows) in ps {
                                seen.push(id);
                                if self.panes.contains_key(&id) {
                                    continue;
                                }
                                let Ok((mine, theirs)) = UnixStream::pair() else {
                                    continue;
                                };
                                let dead = Arc::new(AtomicBool::new(false));
                                self.panes.insert(id, (mine, dead.clone()));
                                let remote = Remote {
                                    host: self.host.to_string(),
                                    id,
                                    link: self.link.clone(),
                                    up: self.up.clone(),
                                };
                                new.push(NewPane {
                                    id,
                                    cols,
                                    rows,
                                    master: RemoteMaster {
                                        remote,
                                        out: theirs,
                                    },
                                    child: RemoteChild { dead },
                                });
                            }
                            (label, ids)
                        })
                        .collect();
                    self.panes.retain(|id, (_, dead)| {
                        let keep = seen.contains(id);
                        if !keep {
                            crate::log(format!("{}: pane {id} gone there", self.host));
                            dead.store(true, Ordering::Relaxed);
                        }
                        keep
                    });
                    if self.events.send(LinkEvent::Tree(tabs, new)).is_err() {
                        return ("closed".into(), true, got_tree);
                    }
                }
                Ok(Some(ServerMsg::PaneOutput { pane, bytes })) => {
                    if let Some((s, _)) = self.panes.get_mut(&pane) {
                        let _ = s.write_all(&bytes);
                    }
                }
                Ok(Some(ServerMsg::Error(e))) => return (e, true, got_tree),
                Ok(Some(ServerMsg::Bye(e))) => return (e, false, got_tree),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    // An older ttmux there drops a `Mirror` it cannot read.
                    let why = if got_tree {
                        ended("connection lost")
                    } else {
                        "no answer from ttmux there (it needs this version: `ttmux upgrade` it)"
                            .into()
                    };
                    return (why, !got_tree, got_tree);
                }
            }
        }
    }
}

/// `ttmux proxy`, run by ssh on the remote host: relay stdio to this user's
/// session socket. The socket is never exposed any other way.
pub fn proxy() -> Result<()> {
    // Raw fds: std's stdout is line-buffered, and frames are not lines.
    let mut stdout = unsafe { std::fs::File::from_raw_fd(1) };
    let mut stdin = unsafe { std::fs::File::from_raw_fd(0) };
    stdout.write_all(format!("\n{SENTINEL}\n").as_bytes())?;
    let session = std::env::var("TTMUX_SESSION").unwrap_or_else(|_| "main".into());
    let path = proto::socket_path(&session)?;
    let mut sock = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(_) => {
            let why = format!("no ttmux session {session:?} running there");
            proto::write_msg(&mut stdout, &ServerMsg::Error(why))?;
            return Ok(());
        }
    };
    let mut up = sock.try_clone()?;
    // `dyn` on purpose: on Linux, io::copy between these concrete types
    // uses splice(2), and a splice blocked on the socket holds the pipe's
    // lock, so the far end cannot read the sentinel already in it and never
    // sends the `Mirror` the socket is waiting for.
    std::thread::spawn(move || {
        let _ = io::copy(&mut stdin as &mut dyn Read, &mut up as &mut dyn Write);
        let _ = up.shutdown(std::net::Shutdown::Write);
    });
    let _ = io::copy(&mut sock as &mut dyn Read, &mut stdout as &mut dyn Write);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_host;

    #[test]
    fn a_host_cannot_smuggle_options_or_shell() {
        for ok in ["macmini", "me@box.local", "10.0.0.2", "[::1]", "a-b_c"] {
            assert!(check_host(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-oProxyCommand=x", "a b", "a;b", "$(x)", "a`b`", "h\nx"] {
            assert!(check_host(bad).is_err(), "{bad:?}");
        }
    }
}
