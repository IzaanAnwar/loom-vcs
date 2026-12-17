//! Path rules for working copies: names that must never be written into a working copy, recorded from one, or
//! published, because a git client (or the agent's tools) would treat them as a repository's own metadata or because
//! the file system would merge them with another name.
//!
//! The rules follow git's own checks (`verify_path`, `is_hfs_dotgit`, `is_ntfs_dotgit`) and widen them: they apply on
//! every platform, since a tree written on Linux is checked out on a Mac or Windows machine later. Materializing refuses
//! such a path, a snapshot skips and reports it, and publishing refuses the change.

use std::collections::HashMap;

use unicode_normalization::UnicodeNormalization as _;

/// Why a path is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Empty, `.` or `..`.
    NotAName,
    /// A name a git client reads as `.git`, in any spelling a file system folds to it.
    Git,
    /// A code point HFS+ and APFS ignore when comparing names.
    Ignorable(char),
    /// A device name or character Windows cannot hold in a file name.
    Windows,
    /// Not valid UTF-8, so no case or normalization rule can be checked.
    NotUtf8,
}

/// A refused path: which component and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub path: String,
    pub component: String,
    pub reason: Refusal,
}

/// Code points HFS+ and APFS drop when comparing names (git's list for `is_hfs_dotgit`).
fn ignorable(c: char) -> bool {
    matches!(c, '\u{200C}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{206A}'..='\u{206F}' | '\u{FEFF}')
}

/// Whether a lowercased name with ignorable code points removed is `.git` to some file system: exactly `.git`, `.git`
/// followed only by dots and spaces (NTFS drops them), `.git:` with a stream name (NTFS alternate data streams), or
/// the 8.3 short name `git~1` with the same trailing forms.
fn is_git(folded: &str) -> bool {
    let rest = if let Some(r) = folded.strip_prefix(".git") {
        r
    } else if let Some(r) = folded.strip_prefix("git~1") {
        r
    } else {
        return false;
    };
    rest.chars().all(|c| c == '.' || c == ' ') || rest.starts_with(':')
}

fn windows_bad(name: &str) -> bool {
    if name.ends_with('.') || name.ends_with(' ') {
        return true;
    }
    if name.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\') || (c as u32) < 32) {
        return true;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ').to_ascii_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul" | "conin$" | "conout$")
        || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && matches!(stem.get(3..), Some("\u{b9}") | Some("\u{b2}") | Some("\u{b3}")))
}

/// Checks one path component.
pub fn check_component(name: &[u8]) -> Result<(), Refusal> {
    if name.is_empty() || name == b"." || name == b".." {
        return Err(Refusal::NotAName);
    }
    let Ok(name) = std::str::from_utf8(name) else { return Err(Refusal::NotUtf8) };
    let folded: String = name.chars().filter(|c| !ignorable(*c)).collect::<String>().to_lowercase();
    if is_git(&folded) {
        return Err(Refusal::Git);
    }
    if let Some(c) = name.chars().find(|c| ignorable(*c)) {
        return Err(Refusal::Ignorable(c));
    }
    if windows_bad(name) {
        return Err(Refusal::Windows);
    }
    Ok(())
}

/// Checks a `/`-separated path relative to the working copy root.
pub fn check_path(path: &[u8]) -> Result<(), Refused> {
    for component in path.split(|b| *b == b'/') {
        if let Err(reason) = check_component(component) {
            return Err(Refused {
                path: String::from_utf8_lossy(path).into_owned(),
                component: String::from_utf8_lossy(component).into_owned(),
                reason,
            });
        }
    }
    Ok(())
}

/// The key two names share when a case-insensitive, normalization-insensitive volume (APFS and HFS+ by default, NTFS)
/// would store them as one.
pub fn fold_key(path: &str) -> String {
    path.nfd().collect::<String>().to_lowercase().nfc().collect()
}

/// Pairs of paths that a case-insensitive volume would merge, each pair once, in input order.
pub fn collisions<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<(String, String)> {
    let mut seen: HashMap<String, &'a str> = HashMap::new();
    let mut out = vec![];
    for p in paths {
        match seen.get(&fold_key(p)) {
            Some(first) if *first != p => out.push(((*first).to_string(), p.to_string())),
            Some(_) => {}
            None => {
                seen.insert(fold_key(p), p);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_spelling_of_git_is_refused() {
        for name in [
            ".git",
            ".GIT",
            ".Git",
            ".git.",
            ".git ",
            ".git. . ",
            ".git::$INDEX_ALLOCATION",
            ".git:stream",
            "git~1",
            "GIT~1",
            "git~1.",
            ".g\u{200C}it",
            "\u{FEFF}.git",
            ".gi\u{206F}t",
        ] {
            assert_eq!(check_component(name.as_bytes()), Err(Refusal::Git), "{name:?}");
        }
    }

    #[test]
    fn ordinary_names_pass_even_when_they_start_like_git() {
        for name in
            [".gitignore", ".gitattributes", ".github", ".git-blame-ignore-revs", "git", "gitx", "git~2", "a.git"]
        {
            assert_eq!(check_component(name.as_bytes()), Ok(()), "{name:?}");
        }
    }

    #[test]
    fn names_with_ignorable_code_points_and_windows_names_are_refused() {
        assert_eq!(check_component("a\u{200D}b".as_bytes()), Err(Refusal::Ignorable('\u{200D}')));
        for name in
            ["CON", "con.txt", "Nul", "aux.tar.gz", "COM1", "lpt9.log", "com\u{b9}", "a:b", "x?", "tail.", "tail "]
        {
            assert_eq!(check_component(name.as_bytes()), Err(Refusal::Windows), "{name:?}");
        }
        for name in ["console", "com10", "lpt", "auxiliary.rs", "nul_ok"] {
            assert_eq!(check_component(name.as_bytes()), Ok(()), "{name:?}");
        }
        assert_eq!(check_component(b""), Err(Refusal::NotAName));
        assert_eq!(check_component(b".."), Err(Refusal::NotAName));
        assert_eq!(check_component(b"\xff\xfe"), Err(Refusal::NotUtf8));
    }

    #[test]
    fn a_path_is_refused_by_its_first_bad_component() {
        assert_eq!(check_path(b"src/lib.rs"), Ok(()));
        let r = check_path(b"vendor/.GIT/config").unwrap_err();
        assert_eq!((r.component.as_str(), r.reason), (".GIT", Refusal::Git));
        let r = check_path(b"a//b").unwrap_err();
        assert_eq!(r.reason, Refusal::NotAName);
    }

    #[test]
    fn names_a_case_and_normalization_insensitive_volume_merges_are_found() {
        let found = collisions(["README.md", "src/a.rs", "readme.MD", "caf\u{e9}", "cafe\u{301}", "src/b.rs"]);
        assert_eq!(
            found,
            vec![
                ("README.md".to_string(), "readme.MD".to_string()),
                ("caf\u{e9}".to_string(), "cafe\u{301}".to_string())
            ]
        );
        assert!(collisions(["a", "b", "a"]).is_empty(), "the same path twice is not a collision");
    }
}
