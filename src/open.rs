//! Option-click on a file path: find the file and pick the command that
//! shows it, from `[open]` in the config.

use std::path::{Path, PathBuf};

use crate::config::Open;

/// The command when nothing matches and there is no `default`. `-+F` undoes a `-F` in `$LESS`,
/// which would quit at once on a short file and close the pane with it.
pub const FALLBACK: &str = "less -+F {}";

/// The path in a clicked word: without the quotes, brackets and punctuation
/// around it, and without a `:LINE` or `:LINE:COL` after it.
pub fn clean(word: &str) -> &str {
    let mut w = word
        .trim_start_matches(|c: char| "'\"`([<{".contains(c))
        .trim_end_matches(|c: char| "'\"`)]>},;!?.:".contains(c));
    for _ in 0..2 {
        match w.rsplit_once(':') {
            Some((head, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => w = head,
            _ => break,
        }
    }
    w
}

/// The file that `word` names, from `cwd`. A relative path that is not in
/// `cwd` is looked for in each parent, up to the root of the repository,
/// because agents print paths from the root while they work below it.
pub fn resolve(word: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let word = clean(word);
    if word.is_empty() {
        return None;
    }
    let path = match word.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|h| Path::new(&h).join(rest))?,
        None => PathBuf::from(word),
    };
    if path.is_absolute() {
        return path.is_file().then_some(path);
    }
    let mut dir = cwd?;
    loop {
        let p = dir.join(&path);
        if p.is_file() {
            return Some(p);
        }
        if dir.join(".git").exists() {
            return None;
        }
        dir = dir.parent()?;
    }
}

/// The key for files that no extension matches.
pub const DEFAULT: &str = "default";

/// How well `key`, a list of extensions like `.ts,.js`, fits the file
/// `name`: the length of the longest one it ends with, so `.test.ts` beats
/// `.ts`.
pub fn fit(key: &str, name: &str) -> Option<usize> {
    let name = name.to_ascii_lowercase();
    key.split(',')
        .map(str::trim)
        .filter(|e| e.len() > 1 && e.starts_with('.'))
        .filter(|e| name.ends_with(&e.to_ascii_lowercase()))
        .map(str::len)
        .max()
}

/// Typed extensions as a key: `md, Markdown` is `.md,.markdown`.
pub fn extensions(text: &str) -> String {
    if text.trim() == DEFAULT {
        return DEFAULT.into();
    }
    text.split([',', ' '])
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .map(|e| format!(".{e}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The shell command that opens `path`: the best-fitting extension wins,
/// then `default`. `{}` is the quoted path; with no `{}`, the path goes on
/// the end.
pub fn command_for(cfg: &Open, path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let template = cfg
        .commands
        .iter()
        .filter_map(|(k, c)| fit(k, &name).map(|n| (n, c)))
        .max_by_key(|(n, _)| *n)
        .map(|(_, c)| c)
        .or(cfg.commands.get(DEFAULT))
        .map_or(FALLBACK, |c| c.as_str());
    let path = path.to_string_lossy();
    let q = quote(&path);
    // Quotes right around `{}` would undo ours, and let a file name run
    // commands.
    let template = template.replace("\"{}\"", "{}").replace("'{}'", "{}");
    if !template.contains("{}") {
        return format!("{template} {q}");
    }
    // Deeper in a quoted string no quoting of ours is sure to hold. A plain
    // path needs none there, and any other opens in `less`.
    // ponytail: counts quotes, so an odd apostrophe means `less` too often.
    let even = |c: char, i: usize| template[..i].matches(c).count() % 2 == 0;
    if template
        .match_indices("{}")
        .all(|(i, _)| even('"', i) && even('\'', i))
    {
        return template.replace("{}", &q);
    }
    if path
        .chars()
        .all(|c| c.is_alphanumeric() || "/._-+@%,:=".contains(c))
    {
        return template.replace("{}", &path);
    }
    FALLBACK.replace("{}", &q)
}

/// `'…'` for `sh`. The path came from a pane's output, so it is untrusted.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_loses_what_surrounds_the_path() {
        assert_eq!(clean("`docs/plan.md`"), "docs/plan.md");
        assert_eq!(clean("(src/app.rs:2730:9)."), "src/app.rs");
        assert_eq!(clean("'notes.md',"), "notes.md");
        assert_eq!(clean("README.md:"), "README.md");
        assert_eq!(clean("Makefile"), "Makefile");
    }

    #[test]
    fn extensions_match_the_end_of_the_name() {
        assert_eq!(fit(".md", "plan.md"), Some(3));
        assert_eq!(fit(".md", "PLAN.MD"), Some(3));
        assert_eq!(fit(".md", "plan.mdx"), None);
        assert_eq!(fit(".ts,.js", "app.js"), Some(3));
        assert_eq!(fit(".ts, .test.ts", "a.test.ts"), Some(8));
        assert_eq!(fit(DEFAULT, "a.md"), None);
        assert_eq!(extensions("md, .Markdown"), ".md,.markdown");
        assert_eq!(extensions("ts js"), ".ts,.js");
        assert_eq!(extensions(" default "), DEFAULT);
    }

    #[test]
    fn the_best_fitting_extension_picks_the_command() {
        let cfg = Open {
            commands: [
                ("default", "cat"),
                (".md", "glow -p {}"),
                (".ts,.js", "vim -R {}"),
                (".test.ts", "bat {}"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into(),
            ..Default::default()
        };
        assert_eq!(command_for(&cfg, Path::new("/d/a.md")), "glow -p '/d/a.md'");
        assert_eq!(command_for(&cfg, Path::new("/d/a.ts")), "vim -R '/d/a.ts'");
        assert_eq!(
            command_for(&cfg, Path::new("/d/a.test.ts")),
            "bat '/d/a.test.ts'"
        );
        assert_eq!(command_for(&cfg, Path::new("/d/a.rs")), "cat '/d/a.rs'");
        let none = Open {
            commands: Default::default(),
            ..Default::default()
        };
        assert_eq!(
            command_for(&none, Path::new("/d/it's.txt")),
            r"less -+F '/d/it'\''s.txt'"
        );
    }

    #[test]
    fn a_path_cannot_run_a_command_whatever_quotes_the_template_has() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        for name in [
            "$(touch ran)",
            "`touch ran`",
            "'; touch ran; '",
            "\"; touch ran; \"",
        ] {
            let path = Path::new("/d").join(format!("a b{name}.md"));
            for template in [
                "\"{}\"",
                "'{}'",
                "{}",
                "\"--file={}\"",
                "\"$(echo {})\"",
                "{} \"{} x\"",
            ] {
                let cfg = Open {
                    commands: [(".md".to_string(), format!("printf %s {template}"))].into(),
                    ..Default::default()
                };
                let command = command_for(&cfg, &path);
                let out = std::process::Command::new("sh")
                    .args(["-c", &command])
                    .env("LESS", "")
                    .stdin(std::process::Stdio::null())
                    .current_dir(dir.path())
                    .output()
                    .unwrap();
                assert!(!ran.exists(), "{command}");
                if template.len() < 5 {
                    let shown = String::from_utf8_lossy(&out.stdout);
                    assert_eq!(shown, path.to_string_lossy(), "{command}");
                }
            }
        }
    }

    #[test]
    fn a_relative_path_is_found_up_to_the_repository_root() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let sub = repo.join("src/deep");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        std::fs::create_dir(repo.join("docs")).unwrap();
        std::fs::write(repo.join("docs/plan.md"), "").unwrap();
        std::fs::write(root.path().join("outside.md"), "").unwrap();

        assert_eq!(
            resolve("`docs/plan.md`", Some(&sub)),
            Some(repo.join("docs/plan.md"))
        );
        assert_eq!(
            resolve("outside.md", Some(&sub)),
            None,
            "past the repo root"
        );
        assert_eq!(resolve("docs", Some(&repo)), None, "a directory");
        let abs = repo.join("docs/plan.md");
        assert_eq!(resolve(&abs.to_string_lossy(), None), Some(abs));
    }
}
