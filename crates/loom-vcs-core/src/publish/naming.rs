//! A change's branch name: chosen once, at its first publish, from its description's title and its id, and kept for
//! its life. A fresh branch for the same change adds a number.

use crate::lanes::ids::ChangeId;

/// Longest part of a name taken from the description's title.
const MAX_SLUG: usize = 40;
/// Letters of the change id a name carries, so changes with the same title never share a name.
const ID_LETTERS: usize = 8;

/// A change id as people see it: each half-byte as a letter from `z` down to `k`, so an id never reads as a commit's
/// hex.
pub fn letters(change: &ChangeId) -> String {
    let letter = |nibble: u8| char::from(b'z' - nibble);
    change.as_bytes().iter().flat_map(|byte| [letter(byte >> 4), letter(byte & 0xf)]).collect()
}

/// The change id [`letters`] wrote, or `None` when `text` is not one.
pub fn from_letters(text: &str) -> Option<ChangeId> {
    let nibble = |c: u8| (b'k'..=b'z').contains(&c).then(|| b'z' - c);
    let bytes: Option<Vec<u8>> =
        text.as_bytes().chunks(2).map(|pair| Some(nibble(*pair.first()?)? << 4 | nibble(*pair.get(1)?)?)).collect();
    ChangeId::new(&bytes?).ok()
}

/// The name a change's branch gets at its first publish: its title's words, then the start of its id.
pub(crate) fn first_name(change: &ChangeId, description: &str) -> String {
    let id: String = letters(change).chars().take(ID_LETTERS).collect();
    format!("{}-{id}", slug(description))
}

/// A fresh name for a change whose branch `current` can no longer be used: `current`'s first name with the lowest
/// number from 2 that `taken` does not hold.
pub(crate) fn renewed_name(current: &str, taken: impl Fn(&str) -> bool) -> String {
    let first = match current.rsplit_once('-') {
        Some((first, n)) if n.parse::<u32>().is_ok_and(|n| n >= 2) && taken(first) => first,
        _ => current,
    };
    (2u32..).map(|n| format!("{first}-{n}")).find(|name| !taken(name)).expect("a free number")
}

/// The first line of a description as lowercase ASCII words joined by `-`: what every host and shell takes in a branch
/// name.
fn slug(description: &str) -> String {
    let title = description.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    if slug.len() > MAX_SLUG {
        let cut = slug[..MAX_SLUG].rfind('-').filter(|at| *at > 0).unwrap_or(MAX_SLUG);
        slug.truncate(cut);
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() { "change".to_string() } else { slug.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(bytes: &[u8]) -> ChangeId {
        ChangeId::new(bytes).unwrap()
    }

    #[test]
    fn an_id_reads_as_letters_never_as_hex() {
        let id = change(&[0x00, 0x1f, 0xa5]);
        assert_eq!(letters(&id), "zzykpu");
        assert_eq!(from_letters("zzykpu"), Some(id));
        for text in ["", "zzy", "zzyj", "ZZ", "a1"] {
            assert_eq!(from_letters(text), None, "{text}");
        }
    }

    #[test]
    fn a_name_is_the_title_s_words_and_the_id_s_start() {
        let id = change(&[0x12, 0x34, 0x56, 0x78, 0x9a]);
        assert_eq!(first_name(&id, "Fix the Parser: don't crash!\n\nBody"), "fix-the-parser-don-t-crash-yxwvutsr");
        assert_eq!(first_name(&id, "\n  \n"), "change-yxwvutsr");
        assert_eq!(first_name(&id, "日本語 only"), "only-yxwvutsr");
        let long = first_name(&id, &"word ".repeat(30));
        assert!(long.len() <= MAX_SLUG + 1 + ID_LETTERS && !long.contains("--"), "{long}");
    }

    #[test]
    fn a_fresh_name_counts_up_from_the_first_and_skips_names_taken() {
        let taken = |names: &'static [&'static str]| move |name: &str| names.contains(&name);
        assert_eq!(renewed_name("fix-abc", taken(&["fix-abc"])), "fix-abc-2");
        assert_eq!(renewed_name("fix-abc-2", taken(&["fix-abc", "fix-abc-2"])), "fix-abc-3");
        assert_eq!(renewed_name("v-2", taken(&["v-2"])), "v-2-2", "a title ending in a number is not a renewal");
    }
}
