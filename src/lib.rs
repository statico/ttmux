//! ttmux — a modern terminal multiplexer.
pub mod action;
pub mod agent;
pub mod app;
pub mod client;
pub mod cmdline;
pub mod color_picker;
pub mod config;
pub mod graphics;
pub mod input;
pub mod layout;
pub mod line_edit;
pub mod mac;
pub mod migrate;
pub mod onboarding;
pub mod open;
pub mod proto;
pub mod pty;
pub mod remote;
pub mod render;
pub mod script;
pub mod server;
pub mod settings_ui;
pub mod status;
pub mod whichkey;
pub mod widget;

use std::sync::atomic::{AtomicBool, Ordering};

/// On once the daemon's stderr is its log file. Off in `--no-daemon`, where
/// stderr is the screen.
pub static LOG: AtomicBool = AtomicBool::new(false);
/// `general.debug`, for threads that have no `App` to ask.
pub static DEBUG: AtomicBool = AtomicBool::new(false);

/// `print!`, which panics when the reader has left: `ttmux ls | head -1`.
pub fn say(text: impl std::fmt::Display) {
    use std::io::Write;
    if let Err(e) = write!(std::io::stdout(), "{text}") {
        assert!(e.kind() == std::io::ErrorKind::BrokenPipe, "stdout: {e}");
    }
}

/// A line in the session log, stamped with the UTC time of day.
pub fn log(msg: impl std::fmt::Display) {
    if LOG.load(Ordering::Relaxed) {
        let s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
            % 86_400;
        eprintln!("{:02}:{:02}:{:02}Z {msg}", s / 3600, s / 60 % 60, s % 60);
    }
}

/// `log`, while `general.debug` is on.
pub fn trace(msg: impl FnOnce() -> String) {
    if DEBUG.load(Ordering::Relaxed) {
        log(msg());
    }
}
