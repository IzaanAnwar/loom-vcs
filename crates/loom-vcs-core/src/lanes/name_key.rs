//! The key that keeps two copies from sharing a name.
//!
//! Volumes differ in what they treat as the same name: APFS and NTFS by default ignore case, APFS also ignores the
//! Unicode normalization form, and Windows drops trailing dots and spaces. The key folds all of these, so two names
//! that any of those volumes would confuse get one key. Folding more than one volume needs only refuses a few more
//! names; folding less would let two copies land on one directory. Case is folded with Unicode's full case folding,
//! not lowercased, because lowercasing leaves letters such as final sigma and sharp s apart from their other cases.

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
    /// Folds a copy name, refusing one that is empty, too long, or not a single plain path component.
    pub fn of(name: &str) -> Result<Self> {
        check_component(name, MAX_NAME_LEN)?;
        let trimmed = name.trim_end_matches(['.', ' ']);
        if trimmed.is_empty() {
            return Err(Error::Refused(format!("copy name {name:?} is only dots and spaces")));
        }
        Self::from_folded(caseless(trimmed))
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

fn check_component(name: &str, max_len: usize) -> Result<()> {
    let plain = !name.is_empty()
        && name.len() <= max_len
        && name != "."
        && name != ".."
        && !name.chars().any(|c| c == '/' || c == '\\' || c.is_control());
    if plain { Ok(()) } else { Err(Error::Refused(format!("copy name {name:?} is not one plain path component"))) }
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
        assert_eq!(key("notes. "), key("notes"));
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
}
