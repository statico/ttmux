//! Option-click on a file path: find the file and pick the command that
//! shows it, from `[open]` in the config.

use std::path::{Path, PathBuf};

use crate::config::Open;

/// The command when no pattern matches. `-+F` undoes a `-F` in `$LESS`,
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

/// The shell command that opens `path`: the longest pattern that matches the
/// file's name wins, and `{}` is the quoted path. With no `{}`, the path goes
/// on the end.
pub fn command_for(cfg: &Open, path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let template = cfg
        .commands
        .iter()
        .filter(|(pat, _)| glob(pat, &name))
        .max_by_key(|(pat, _)| pat.len())
        .map_or(FALLBACK, |(_, cmd)| cmd.as_str());
    let q = quote(&path.to_string_lossy());
    if template.contains("{}") {
        template.replace("{}", &q)
    } else {
        format!("{template} {q}")
    }
}

/// `'…'` for `sh`. The path came from a pane's output, so it is untrusted.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A shell glob with `*`, `?` and one `{a,b}` group.
pub fn glob(pat: &str, name: &str) -> bool {
    if let (Some(open), Some(close)) = (pat.find('{'), pat.find('}')) {
        if open < close {
            let (head, tail) = (&pat[..open], &pat[close + 1..]);
            return pat[open + 1..close]
                .split(',')
                .any(|alt| glob(&format!("{head}{alt}{tail}"), name));
        }
    }
    wild(pat.as_bytes(), name.as_bytes())
}

fn wild(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, _) => s.is_empty(),
        (Some(b'*'), _) => wild(&p[1..], s) || (!s.is_empty() && wild(p, &s[1..])),
        (Some(b'?'), Some(_)) => wild(&p[1..], &s[1..]),
        (Some(a), Some(b)) if a == b => wild(&p[1..], &s[1..]),
        _ => false,
    }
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
    fn patterns_take_stars_and_one_brace_group() {
        assert!(glob("*.md", "plan.md"));
        assert!(!glob("*.md", "plan.mdx"));
        assert!(glob("*.{js,ts}", "app.ts"));
        assert!(!glob("*.{js,ts}", "app.rs"));
        assert!(glob("*", "Makefile"));
        assert!(glob("Makefile", "Makefile"));
        assert!(glob("?.c", "a.c"));
    }

    #[test]
    fn the_longest_matching_pattern_picks_the_command() {
        let cfg = Open {
            commands: [
                ("*", "cat"),
                ("*.md", "glow -p {}"),
                ("*.{js,ts}", "vim -R {}"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into(),
            ..Default::default()
        };
        assert_eq!(command_for(&cfg, Path::new("/d/a.md")), "glow -p '/d/a.md'");
        assert_eq!(command_for(&cfg, Path::new("/d/a.ts")), "vim -R '/d/a.ts'");
        assert_eq!(command_for(&cfg, Path::new("/d/a.rs")), "cat '/d/a.rs'");
        assert_eq!(
            command_for(&Open::default(), Path::new("/d/it's.txt")),
            r"less -+F '/d/it'\''s.txt'"
        );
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
