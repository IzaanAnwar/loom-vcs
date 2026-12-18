//! The key that keeps two copies from sharing a name.
//!
//! Volumes differ in what they treat as the same name: APFS and NTFS by default ignore case, APFS also ignores the
//! Unicode normalization form, and Windows drops trailing dots and spaces. The key folds all of these, so two names
//! that any of those volumes would confuse get one key. Folding more than one volume needs only refuses a few more
//! names; folding less would let two copies land on one directory.

use unicode_normalization::UnicodeNormalization as _;

use crate::{Error, Result};

/// The longest copy name accepted, in bytes. Directory names longer than this fail on common volumes anyway.
pub const MAX_NAME_LEN: usize = 255;

/// A copy name folded for comparison.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NameKey(String);

impl NameKey {
    /// Folds a copy name, refusing one that is empty, too long, or not a single plain path component.
    pub fn of(name: &str) -> Result<Self> {
        check_component(name)?;
        let trimmed = name.trim_end_matches(['.', ' ']);
        if trimmed.is_empty() {
            return Err(Error::Refused(format!("copy name {name:?} is only dots and spaces")));
        }
        let folded: String = trimmed.nfc().flat_map(char::to_lowercase).collect::<String>().nfc().collect();
        Ok(Self(folded))
    }

    /// A key decoded from the lane format, which was folded when it was written.
    pub(super) fn from_folded(folded: String) -> Result<Self> {
        check_component(&folded)?;
        Ok(Self(folded))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn check_component(name: &str) -> Result<()> {
    let plain = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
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
