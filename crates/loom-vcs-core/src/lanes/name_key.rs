//! The key that keeps two copies from sharing a name, and the names a copy may have.
//!
//! Volumes differ in what they treat as the same name: APFS and NTFS by default ignore case, and APFS also ignores the
//! Unicode normalization form. The key folds both, so two names that either volume would confuse get one key. Folding
//! more than one volume needs only refuses a few more names; folding less would let two copies land on one directory.
//! Case is folded with Unicode's full case folding, not lowercased, because lowercasing leaves letters such as final
//! sigma and sharp s apart from their other cases.
//!
//! A name Windows cannot hold as written is refused, not folded: a device name such as `CON` or `com1.txt`, which
//! opens the device, the characters `: < > " | ? *`, where `x:y` names a stream of `x` on NTFS, and a trailing dot or
//! space, which Windows drops, so `notes.` would be the directory `notes`.

use unicase::UniCase;
use unicode_normalization::UnicodeNormalization as _;

use crate::{Error, Result};

/// The longest copy name accepted, in bytes. Directory names longer than this fail on common volumes anyway.
pub const MAX_NAME_LEN: usize = 255;
/// The longest key stored, in bytes. Folding can lengthen a name: `U+0130` (two bytes) folds to `i` and a combining
/// dot (three bytes). Three times the name limit leaves room for the names within it, and `NameKey::of` refuses any
/// whose key is longer still before the name is claimed, so every stored key reads back.
pub const MAX_KEY_LEN: usize = 3 * MAX_NAME_LEN;

/// A copy name folded for comparison.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NameKey(String);

impl NameKey {
    /// Folds a copy name, refusing one that is empty, too long, not a single plain path component, or one Windows
    /// cannot hold as written.
    pub fn of(name: &str) -> Result<Self> {
        check_component(name, MAX_NAME_LEN)?;
        Self::from_folded(caseless(name))
    }

    /// A key decoded from the lane format, which was folded when it was written. `of` ends here too, so a key it
    /// accepts is one this accepts.
    pub(super) fn from_folded(folded: String) -> Result<Self> {
        check_component(&folded, MAX_KEY_LEN)?;
        Ok(Self(folded))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Unicode's canonical caseless form: full case folding between canonical decompositions, so names that differ only
/// in case or normalization fold alike. It is recomposed, so equal keys are equal bytes.
fn caseless(name: &str) -> String {
    let decomposed: String = name.nfd().collect();
    UniCase::new(decomposed).to_folded_case().nfc().collect()
}

/// Characters no Windows file name holds, beside control characters.
const RESERVED: [char; 9] = ['/', '\\', ':', '<', '>', '"', '|', '?', '*'];

fn check_component(name: &str, max_len: usize) -> Result<()> {
    let plain = !name.is_empty()
        && name.len() <= max_len
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|c| RESERVED.contains(&c) || c.is_control())
        && !is_device(name);
    if plain {
        Ok(())
    } else {
        Err(Error::Refused(format!("copy name {name:?} is not one plain path component every volume holds")))
    }
}

/// Whether Windows opens a device for this name: a reserved name in any case, with or without an extension.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end_matches(' ').to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let Some(number) = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT")) else { return false };
    let mut chars = number.chars();
    matches!((chars.next(), chars.next()), (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None))
}

#[cfg(test)]
mod tests {
    use super::NameKey;

    fn key(name: &str) -> String {
        NameKey::of(name).expect("a valid name").as_str().to_owned()
    }

    #[test]
    fn names_a_volume_would_confuse_share_a_key() {
        assert_eq!(key("Feature"), key("feature"));
        assert_eq!(key("caf\u{e9}"), key("cafe\u{301}"));
        assert_eq!(key("CAF\u{c9}"), key("cafe\u{301}"));
    }

    #[test]
    fn every_case_of_a_letter_shares_one_key() {
        assert_eq!(key("\u{3a3}"), key("\u{3c3}"), "capital and small sigma");
        assert_eq!(key("\u{3a3}"), key("\u{3c2}"), "capital and final sigma");
        assert_eq!(key("STRASSE"), key("stra\u{df}e"));
    }

    #[test]
    fn a_name_whose_key_is_longer_than_the_name_reads_back() {
        let name = "\u{130}".repeat(86);
        let folded = key(&name);
        assert!(folded.len() > super::MAX_NAME_LEN, "the key is {} bytes", folded.len());
        assert_eq!(NameKey::from_folded(folded.clone()).expect("a stored key reads back").as_str(), folded);
    }

    #[test]
    fn different_names_keep_different_keys() {
        assert_ne!(key("a"), key("b"));
        assert_ne!(key("a.b"), key("ab"));
    }

    #[test]
    fn a_name_that_is_not_one_plain_component_is_refused() {
        for bad in ["", ".", "..", "a/b", "a\\b", "a\nb", "...", " ", &"x".repeat(256)] {
            assert!(NameKey::of(bad).is_err(), "{bad:?} was accepted");
        }
    }

    /// A name claimed in the store must become a directory of its own on every volume the store may sit on.
    #[test]
    fn a_name_windows_cannot_hold_as_written_is_refused() {
        let bad = [
            "notes.",
            "notes ",
            "notes. ",
            "CON",
            "con",
            "Nul.txt",
            "aux.tar.gz",
            "prn .md",
            "COM1",
            "com9.log",
            "LPT1",
            "lpt0",
            "COM\u{b9}",
            "a:b",
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "a\tb",
            "a\u{7f}b",
        ];
        for name in bad {
            assert!(NameKey::of(name).is_err(), "{name:?} was accepted");
        }
        for name in ["console", "com10", "lpt", "nul-check", "auxiliary.txt", ".hidden", "a.b", "con-x"] {
            assert!(NameKey::of(name).is_ok(), "{name:?} was refused");
        }
    }
}
