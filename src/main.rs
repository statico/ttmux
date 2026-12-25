use std::process::ExitCode;

use anyhow::{bail, Result};
use ttmux::script::{self, Cmd};

const USAGE: &str = "\
ttmux — a modern terminal multiplexer

usage: ttmux [options] [command]

commands:
    (none)                attach to the default session, creating it
    new [-d] [-s NAME]    create a session (-d: do not attach)
    attach [-t NAME]      attach to a session (aliases: a, at)
    ls                    list sessions
    kill-session -t NAME  end a session and its panes
    kill-server           end every session
    upgrade [-t NAME]     move a session into a server started from this
                          terminal: picks up a new build, and restores the
                          keychain and permission prompts on macOS

options:
    -c, --config <path>   use this config file instead of the default
        --no-daemon       run in this process, no server (for debugging)
        --print-config    write the default config to stdout and exit
        --where           print the config path and exit
    -h, --help            show this message
    -V, --version         show the version

As in tmux, a command can be shortened to any part of its start that
names only one: `ttmux att`, `ttmux kill-ses -t work`.

Everything else is configured from inside ttmux: press ctrl+t ,.

Scripting commands act on the session named by $TTMUX_SESSION, which every
pane already has set:
";

/// The session `ttmux` with no `-t` means. `$TTMUX_SESSION` is what the app
/// itself already uses for the name it shows, so the two must agree.
fn default_session() -> String {
    std::env::var("TTMUX_SESSION").unwrap_or_else(|_| "main".into())
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            // `{e:#}` so the cause chain shows: "bind <path>" alone is not a
            // diagnosis.
            eprintln!("ttmux: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    let mut no_daemon = false;
    let mut verb = None;
    let mut rest: Vec<String> = vec![];

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                ttmux::say(format_args!("{USAGE}\n{}", script::usage()));
                return Ok(ExitCode::SUCCESS);
            }
            "-V" | "--version" => {
                ttmux::say(concat!("ttmux ", env!("CARGO_PKG_VERSION"), "\n"));
                return Ok(ExitCode::SUCCESS);
            }
            "--where" => {
                ttmux::say(format_args!("{}\n", ttmux::config::config_path().display()));
                return Ok(ExitCode::SUCCESS);
            }
            "--print-config" => {
                let cfg = ttmux::config::Config::default();
                ttmux::say(toml::to_string_pretty(&cfg)?);
                return Ok(ExitCode::SUCCESS);
            }
            "--no-daemon" => no_daemon = true,
            // The app reads the path from the environment, so this just sets
            // it before startup.
            "-c" | "--config" => match args.next() {
                Some(p) => std::env::set_var("TTMUX_CONFIG", p),
                None => bail!("{arg} needs a path"),
            },
            other if other.starts_with('-') => {
                eprintln!("ttmux: unknown option {other}\n\n{USAGE}");
                return Ok(ExitCode::from(script::EXIT_USAGE));
            }
            other => {
                verb = Some(other.to_string());
                rest.extend(args);
                break;
            }
        }
    }

    if no_daemon {
        ttmux::app::run()?;
        return Ok(ExitCode::SUCCESS);
    }

    // Bare `ttmux` creates the session it attaches to; a spelled-out
    // `attach` does not, so a typo in `-t` is an error and not a new session.
    let create = verb.is_none();
    let verb = match verb.as_deref().map(expand_verb) {
        Some(Err(e)) => {
            eprintln!("ttmux: {e}");
            return Ok(ExitCode::from(script::EXIT_USAGE));
        }
        Some(Ok(v)) => v,
        None => "attach".into(),
    };
    // Asking what `kill-server` does must not do it.
    let ours = ["new", "attach", "a", "at"].contains(&verb.as_str())
        || SESSION_COMMANDS.contains(&verb.as_str());
    if ours && rest.iter().any(|a| a == "-h" || a == "--help") {
        ttmux::say(format_args!("{USAGE}\n{}", script::usage()));
        return Ok(ExitCode::SUCCESS);
    }
    match verb.as_str() {
        "new" | "new-session" => {
            let name = target(&rest, &["-s", "-t"])?.unwrap_or_else(default_session);
            if rest.iter().any(|a| a == "-d") {
                ttmux::server::spawn(&name)?;
            } else {
                check_nesting(&name)?;
                ttmux::client::attach(&name, true)?;
            }
        }
        "attach" | "attach-session" | "a" | "at" => {
            let name = target(&rest, &["-t", "-s"])?.unwrap_or_else(default_session);
            check_nesting(&name)?;
            ttmux::client::attach(&name, create)?;
        }
        "kill-session" => {
            let name = target(&rest, &["-t", "-s"])?
                .ok_or_else(|| anyhow::anyhow!("kill-session needs -t NAME"))?;
            ttmux::client::kill(&name)?;
        }
        "upgrade" => {
            let name = target(&rest, &["-t", "-s"])?.unwrap_or_else(default_session);
            ttmux::migrate::upgrade(&name)?;
        }
        // Hidden: what `connect` runs on the far side of ssh.
        "proxy" => ttmux::remote::proxy()?,
        "kill-server" => {
            // It ends them all, so a name given to it is a mistake.
            target(&rest, &[])?;
            for (name, path) in ttmux::proto::list_sessions() {
                if ttmux::proto::is_live(&path) {
                    ttmux::client::kill(&name)?;
                }
            }
            ttmux::proto::cleanup_stale();
        }
        // Scripting: hand the words to the session and print what it says.
        // The verbs and their arguments are tmux's, so `-t` here names a
        // pane or a window, not a session.
        other if script::is_command(other) => {
            return Ok(script_command(other, rest));
        }
        other => {
            eprintln!(
                "ttmux: unknown command {other}\n\n{USAGE}\n{}",
                script::usage()
            );
            return Ok(ExitCode::from(script::EXIT_USAGE));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The commands `main` runs itself; the scripting ones are in `script`.
const SESSION_COMMANDS: &[&str] = &[
    "new-session",
    "attach-session",
    "kill-session",
    "kill-server",
    "upgrade",
];

/// tmux's rule: a command may be cut down to any start of its name that
/// names no other command, so `att` is `attach-session`. A name or an alias
/// spelled out in full always wins, which is how `a` and `ls` stay short.
fn expand_verb(verb: &str) -> Result<String, String> {
    let exact = ["new", "attach", "a", "at"].contains(&verb)
        || SESSION_COMMANDS.contains(&verb)
        || script::is_command(verb);
    if exact {
        return Ok(verb.into());
    }
    let mut hits: Vec<&str> = SESSION_COMMANDS
        .iter()
        .copied()
        .chain(script::COMMANDS.iter().map(|c| c.name))
        .filter(|n| n.starts_with(verb))
        .collect();
    // Second, so that `mov` stays `move-window` beside `move-pane`. An alias
    // with no dash in it is a short form already.
    if hits.is_empty() {
        let long = script::ALIASES.iter().map(|(a, _, _)| *a);
        hits.extend(long.filter(|a| a.contains('-') && a.starts_with(verb)));
    }
    hits.sort();
    hits.dedup();
    match hits[..] {
        [one] => Ok(one.into()),
        // Left as typed, for the "unknown command" message and the usage.
        [] => Ok(verb.into()),
        _ => Err(format!(
            "ambiguous command: {verb}, could be: {}",
            hits.join(", ")
        )),
    }
}

/// tmux's rule: no attaching from inside a pane. Into its own session the
/// view shows itself in a pane, and as the smallest client it shrinks the
/// session it is drawing, for ever; `unset TTMUX` does not excuse that one.
fn check_nesting(session: &str) -> Result<()> {
    let Some(inside) = std::env::var_os("TTMUX").filter(|v| !v.is_empty()) else {
        return Ok(());
    };
    if std::path::Path::new(&inside) == ttmux::proto::socket_path(session)? {
        bail!("already inside session {session}; attaching would draw it inside itself");
    }
    bail!("sessions should be nested with care, unset TTMUX to force");
}

/// Run one scripting command and print the answer. Two of them never need a
/// session: `--help` is documentation, and `list-commands` is how an agent
/// learns the API before anything is running.
fn script_command(verb: &str, rest: Vec<String>) -> ExitCode {
    // `-h` is `--horizontal` to split-window and join-pane, so it only means
    // help where the command does not claim it. Past the first word that is
    // no flag it belongs to the value: `new-window df -h`.
    let short_h = script::has_flag(verb, "-h");
    if rest[..script::leading_flags(verb, &rest)]
        .iter()
        .any(|a| a == "--help" || (a == "-h" && !short_h))
    {
        if let Some(text) = script::help(verb) {
            ttmux::say(text);
            return ExitCode::SUCCESS;
        }
    }
    // Parsed here as well as in the session, so a typo is a usage error
    // whether or not anything is running, and never costs a round trip.
    match script::parse(verb, &rest) {
        Err(e) => {
            eprintln!("ttmux: {e:#}");
            return ExitCode::from(script::EXIT_USAGE);
        }
        // Listing the sessions must work when none is running: "is anything
        // up?" is the question you ask before attaching.
        Ok(Cmd::ListSessions { json }) => {
            ttmux::proto::cleanup_stale();
            let here = std::env::var("TTMUX_SESSION").ok();
            ttmux::say(ttmux::proto::sessions_report(json, here.as_deref()));
            return ExitCode::SUCCESS;
        }
        Ok(Cmd::ListCommands { json: true }) => {
            ttmux::say(script::commands_json());
            return ExitCode::SUCCESS;
        }
        Ok(Cmd::ListCommands { json: false }) => {
            ttmux::say(script::usage());
            return ExitCode::SUCCESS;
        }
        Ok(_) => {}
    }

    let argv: Vec<String> = std::iter::once(verb.to_string()).chain(rest).collect();
    let (code, text) = match ttmux::client::command(&default_session(), &argv) {
        Ok(r) => r,
        Err(e) => (script::EXIT_ERROR, format!("{e:#}")),
    };
    if !text.is_empty() {
        if code == script::EXIT_OK {
            ttmux::say(ends_with_newline(text));
        } else {
            eprintln!("ttmux: {}", text.trim_end());
        }
    }
    ExitCode::from(code)
}

/// Listings already end in a newline; a one-line answer does not.
fn ends_with_newline(mut text: String) -> String {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// The session name a verb was given, e.g. `-t work`. `-d` is a flag, not a
/// name, so it is skipped rather than rejected.
fn target(rest: &[String], names: &[&str]) -> Result<Option<String>> {
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        if names.contains(&arg.as_str()) {
            return match it.next() {
                Some(name) => Ok(Some(name.clone())),
                None => bail!("{arg} needs a session name"),
            };
        }
        if arg != "-d" {
            bail!("unexpected argument {arg}\n\n{USAGE}");
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::expand_verb;

    #[test]
    fn a_unique_start_of_a_command_is_that_command() {
        assert_eq!(expand_verb("att").unwrap(), "attach-session");
        assert_eq!(expand_verb("kill-ses").unwrap(), "kill-session");
        assert_eq!(expand_verb("upg").unwrap(), "upgrade");
        assert_eq!(expand_verb("split-w").unwrap(), "split-window");
        // Spelled-out names and aliases are never expanded.
        assert_eq!(expand_verb("a").unwrap(), "a");
        assert_eq!(expand_verb("ls").unwrap(), "ls");
        assert_eq!(expand_verb("new").unwrap(), "new");
        assert_eq!(expand_verb("bogus").unwrap(), "bogus");
    }

    #[test]
    fn tmuxs_other_names_can_be_shortened_too() {
        assert_eq!(expand_verb("last-w").unwrap(), "last-window");
        assert_eq!(expand_verb("next-w").unwrap(), "next-window");
        assert_eq!(expand_verb("previous").unwrap(), "previous-window");
        assert_eq!(expand_verb("move-p").unwrap(), "move-pane");
        // They never make a start ambiguous that was not.
        assert_eq!(expand_verb("mov").unwrap(), "move-window");
    }

    #[test]
    fn an_ambiguous_start_names_the_candidates() {
        let e = expand_verb("kill-s").unwrap_err();
        assert!(
            e.contains("kill-server") && e.contains("kill-session"),
            "{e}"
        );
    }
}
