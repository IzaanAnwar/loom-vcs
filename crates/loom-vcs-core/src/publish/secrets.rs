//! What must never leave the machine in a published change: files that hold logins by their name, and lines a change
//! adds that hold a credential in a format its issuer uses.
//!
//! Only lines the change adds are read, so a secret already on the base never stops a change that does not touch it.
//! Formats are matched by their fixed prefix and length, which keeps false alarms rare; a generic "password = ..." is
//! not judged.

use super::FileChange;

/// Why a file may not be published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Finding {
    pub path: String,
    pub what: &'static str,
}

/// File names that hold logins whatever their content.
const NEVER: &[&str] = &[
    ".git-credentials",
    ".netrc",
    "_netrc",
    ".pgpass",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "id_ecdsa_sk",
    "id_ed25519_sk",
];
/// Extensions of key stores.
const KEY_STORES: &[&str] = &["p12", "pfx", "jks", "keystore"];
/// `.env` files meant to be committed: templates with placeholders.
const ENV_TEMPLATES: &[&str] = &[".env.example", ".env.sample", ".env.template", ".env.dist"];

/// A token format: a fixed prefix, then at least `min` characters of `alphabet`.
struct Format {
    what: &'static str,
    prefix: &'static str,
    min: usize,
    alphabet: fn(u8) -> bool,
}

fn alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}
fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
fn dashed(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}
fn upper(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}

const FORMATS: &[Format] = &[
    Format { what: "a GitHub token", prefix: "ghp_", min: 36, alphabet: alnum },
    Format { what: "a GitHub token", prefix: "gho_", min: 36, alphabet: alnum },
    Format { what: "a GitHub token", prefix: "ghu_", min: 36, alphabet: alnum },
    Format { what: "a GitHub token", prefix: "ghs_", min: 36, alphabet: alnum },
    Format { what: "a GitHub token", prefix: "ghr_", min: 36, alphabet: alnum },
    Format { what: "a GitHub token", prefix: "github_pat_", min: 22, alphabet: word },
    Format { what: "a GitLab token", prefix: "glpat-", min: 20, alphabet: dashed },
    Format { what: "an AWS access key", prefix: "AKIA", min: 16, alphabet: upper },
    Format { what: "an AWS access key", prefix: "ASIA", min: 16, alphabet: upper },
    Format { what: "a Slack token", prefix: "xoxb-", min: 10, alphabet: dashed },
    Format { what: "a Slack token", prefix: "xoxp-", min: 10, alphabet: dashed },
    Format { what: "a Slack token", prefix: "xoxa-", min: 10, alphabet: dashed },
    Format { what: "a Stripe live key", prefix: "sk_live_", min: 16, alphabet: alnum },
    Format { what: "a Stripe live key", prefix: "rk_live_", min: 16, alphabet: alnum },
    Format { what: "a Google API key", prefix: "AIza", min: 35, alphabet: dashed },
    Format { what: "an npm token", prefix: "npm_", min: 36, alphabet: alnum },
];

/// The first reason `change` may not be published, if any.
pub(crate) fn scan(change: &FileChange) -> Option<Finding> {
    let after = change.after.as_deref()?;
    let found = |what| Some(Finding { path: change.path.clone(), what });
    if let Some(what) = by_name(&change.path) {
        return found(what);
    }
    if after.contains(&0) {
        return None;
    }
    let before: std::collections::HashSet<&[u8]> =
        change.before.as_deref().map(|b| b.split(|c| *c == b'\n').collect()).unwrap_or_default();
    after.split(|c| *c == b'\n').filter(|line| !before.contains(line)).find_map(in_line).and_then(found)
}

fn by_name(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    if (lower == ".env" || lower.starts_with(".env.")) && !ENV_TEMPLATES.contains(&lower.as_str()) {
        return Some("an environment file, which holds secrets");
    }
    if NEVER.contains(&name) {
        return Some("a file that holds logins or private keys");
    }
    let extension = lower.rsplit_once('.').map(|(_, ext)| ext);
    extension.filter(|ext| KEY_STORES.contains(ext)).map(|_| "a key store")
}

fn in_line(line: &[u8]) -> Option<&'static str> {
    if contains(line, b"-----BEGIN") && contains(line, b"PRIVATE KEY-----") {
        return Some("a private key");
    }
    FORMATS.iter().find(|format| holds(line, format)).map(|format| format.what)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

/// Whether `line` holds the format as a token of its own: not inside a longer word.
fn holds(line: &[u8], format: &Format) -> bool {
    let prefix = format.prefix.as_bytes();
    (0..line.len().saturating_sub(prefix.len() - 1)).filter(|at| line[*at..].starts_with(prefix)).any(|at| {
        let starts_word = at == 0 || !dashed(line[at - 1]);
        let body = line[at + prefix.len()..].iter().take_while(|b| (format.alphabet)(**b)).count();
        starts_word && body >= format.min
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test credentials are put together at run time, so no source file holds one.
    fn fake(prefix: &str, body: &str, times: usize) -> String {
        format!("{prefix}{}", body.repeat(times))
    }

    fn added(path: &str, after: &str) -> FileChange {
        FileChange { path: path.into(), before: None, after: Some(after.as_bytes().to_vec()) }
    }

    #[test]
    fn files_named_for_logins_are_refused_whatever_they_hold() {
        for path in [".env", "app/.env.local", "id_ed25519", "x/.git-credentials", "certs/a.P12", ".netrc"] {
            assert!(scan(&added(path, "nothing")).is_some(), "{path}");
        }
        for path in [".env.example", "id_ed25519.pub", "env.rs", "docs/netrc.md"] {
            assert_eq!(scan(&added(path, "nothing")), None, "{path}");
        }
    }

    #[test]
    fn a_credential_in_an_added_line_is_found_by_its_format() {
        let token = fake(&["gh", "p_"].concat(), "a1", 18);
        let key = fake(&["AK", "IA"].concat(), "Q", 16);
        let private = ["-----BEGIN OPENSSH ", "PRIVATE KEY-----"].concat();
        for (text, what) in [
            (format!("let t = \"{token}\";"), "a GitHub token"),
            (format!("aws_access_key_id={key}"), "an AWS access key"),
            (private, "a private key"),
        ] {
            let finding = scan(&added("src/a.rs", &format!("fn x() {{}}\n{text}\n"))).unwrap();
            assert_eq!((finding.path.as_str(), finding.what), ("src/a.rs", what), "{text}");
        }
    }

    #[test]
    fn near_misses_lines_already_on_the_base_and_binary_files_are_not_judged() {
        let short = fake(&["gh", "p_"].concat(), "a", 10);
        let inside = fake(&["xgh", "p_"].concat(), "a", 40);
        let file = format!("{short}\n{inside}\nAKIA lowercase\n");
        assert_eq!(scan(&added("a.txt", &file)), None);
        let old = fake(&["gh", "p_"].concat(), "b", 36);
        let change = FileChange {
            path: "a.txt".into(),
            before: Some(format!("{old}\n").into_bytes()),
            after: Some(format!("{old}\nnew line\n").into_bytes()),
        };
        assert_eq!(scan(&change), None);
        let mut binary = fake(&["gh", "p_"].concat(), "c", 36).into_bytes();
        binary.push(0);
        assert_eq!(scan(&FileChange { path: "b.bin".into(), before: None, after: Some(binary) }), None);
        let deleted = FileChange { path: ".env".into(), before: Some(b"x".to_vec()), after: None };
        assert_eq!(scan(&deleted), None, "deleting a secret is always allowed");
    }
}
