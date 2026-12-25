//! The docs and the spec table have to agree. `script::COMMANDS` is the
//! source of truth, so a new command that nobody wrote up fails here rather
//! than shipping undocumented.

use ttmux::script::{COMMANDS, EXIT_CODES};

fn api_md() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/API.md")).unwrap()
}

#[test]
fn api_md_documents_every_command_and_every_flag() {
    let doc = api_md();
    for c in COMMANDS {
        let heading = format!("### {}\n", c.name);
        assert!(
            doc.contains(&heading),
            "API.md has no section for {}",
            c.name
        );
        for f in c.flags {
            assert!(
                doc.contains(f.long),
                "API.md does not mention {} of {}",
                f.long,
                c.name
            );
        }
    }
}

#[test]
fn api_md_lists_the_exit_codes_the_code_returns() {
    let doc = api_md();
    for (code, about) in EXIT_CODES {
        assert!(
            doc.contains(&format!("| {code} | {about} |")),
            "API.md is missing exit code {code}"
        );
    }
}

/// The script under a heading of the recipes, run by `sh` in the first pane
/// of a new session that has a second one. Returns `list-panes` of it all.
fn after_recipe(heading: &str) -> String {
    let doc = api_md();
    let script = doc
        .split(&format!("### {heading}\n\n```\n"))
        .nth(1)
        .unwrap();
    let script = script.split("```").next().unwrap();
    // The programs it names may not be here, and a pane closes with its own.
    let script = script
        .replace("npm run dev", "cat")
        .replace("tail -f log/dev.log", "cat")
        .replace("sleep 300", ":");

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("s");
    std::fs::write(dir.path().join("c"), "[general]\nshell = \"/bin/sh\"\n").unwrap();
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_ttmux"));
    let path = std::env::var("PATH").unwrap();
    let sh = |line: &str| {
        let out = std::process::Command::new("/bin/sh")
            .args(["-ec", line])
            .env(
                "PATH",
                format!("{}:{path}", bin.parent().unwrap().display()),
            )
            .env("TTMUX_CONFIG", dir.path().join("c"))
            .env("TTMUX_LOG", dir.path().join("log"))
            .env("TTMUX_SOCKET", &sock)
            .env("TTMUX", &sock)
            .env("TTMUX_PANE", "1")
            .env_remove("TTMUX_SESSION")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        (String::from_utf8_lossy(&out.stdout).to_string(), err)
    };
    sh("unset TTMUX TTMUX_PANE; ttmux new -d -s main; ttmux split-window -d");
    let (_, err) = sh(&script);
    let (panes, _) = sh("ttmux list-panes -a");
    sh("ttmux kill-session -t main");
    assert_eq!(err, "", "{heading}");
    panes
}

#[test]
fn the_recipes_do_what_they_say_from_inside_a_pane() {
    let panes = after_recipe("Set up a three-pane workspace in one script");
    let work = panes.lines().filter(|l| l.starts_with("2.")).count();
    assert_eq!(work, 3, "not three panes in the new window:\n{panes}");
    assert!(panes.contains("editor (active)"), "{panes}");

    let panes = after_recipe("Zoom one pane for a demo, then restore the layout");
    assert!(
        panes.contains("%2") && panes.contains("(active)"),
        "{panes}"
    );
}

#[test]
fn the_readme_points_at_the_reference() {
    let readme =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md")).unwrap();
    assert!(readme.contains("[API.md](API.md)"));
}
