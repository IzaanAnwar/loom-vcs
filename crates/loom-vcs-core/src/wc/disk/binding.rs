//! The directory backend's bindings, which lane code holds without reading: a copy's place, a generation's identity,
//! and an entry loom did not make with the area path it was found at.

use std::path::PathBuf;

use super::identity::{IDENTITY_LEN, Identity};
use crate::lanes::lane::{BackendKind, Binding};
use crate::{Error, Result};

/// The format version of every binding below.
const VERSION: u16 = 1;
const PLACE: u8 = b'P';
const GENERATION: u8 = b'G';
const FOREIGN: u8 = b'F';
/// The longest path a binding holds.
const MAX_PATH: usize = 4096;

/// Where a copy lives: its name inside a parent directory, and its private area on the same mount.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    pub parent: PathBuf,
    pub name: String,
    pub area: PathBuf,
}

/// An entry of a copy's area, or the copy's name, as a binding names it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Entry {
    /// One of loom's generations, found by identity wherever it now is.
    Generation(Identity),
    /// Something loom did not make, at a path relative to the area, or at the copy's name.
    Foreign { identity: Identity, at: String },
}

/// The `at` of a foreign entry found at the copy's name: no path in the area starts with `@`.
pub const AT_NAME: &str = "@name";

impl Place {
    pub fn binding(&self) -> Binding {
        let mut bytes = vec![PLACE];
        for part in
            [self.parent.as_os_str().as_encoded_bytes(), self.name.as_bytes(), self.area.as_os_str().as_encoded_bytes()]
        {
            put(&mut bytes, part);
        }
        binding(bytes)
    }

    pub fn of(binding: &Binding) -> Result<Place> {
        let mut reader = Reader(payload(binding, PLACE)?);
        let parent = path(reader.take()?)?;
        let name = String::from_utf8(reader.take()?.to_vec()).map_err(|_| refused(binding))?;
        let area = path(reader.take()?)?;
        reader.end()?;
        Ok(Place { parent, name, area })
    }
}

impl Entry {
    pub fn binding(&self) -> Binding {
        let mut bytes = vec![];
        match self {
            Entry::Generation(identity) => {
                bytes.push(GENERATION);
                identity.encode(&mut bytes);
            }
            Entry::Foreign { identity, at } => {
                bytes.push(FOREIGN);
                identity.encode(&mut bytes);
                put(&mut bytes, at.as_bytes());
            }
        }
        binding(bytes)
    }

    pub fn of(binding: &Binding) -> Result<Entry> {
        if let Ok(bytes) = payload(binding, GENERATION) {
            return Ok(Entry::Generation(Identity::decode(bytes)?));
        }
        let bytes = payload(binding, FOREIGN)?;
        let (identity, rest) = bytes.split_at_checked(IDENTITY_LEN).ok_or_else(|| refused(binding))?;
        let mut reader = Reader(rest);
        let at = String::from_utf8(reader.take()?.to_vec()).map_err(|_| refused(binding))?;
        reader.end()?;
        Ok(Entry::Foreign { identity: Identity::decode(identity)?, at })
    }
}

/// The identity a binding names, whether it binds one of loom's generations or an entry found in an area.
pub fn identity_of(binding: &Binding) -> Result<Identity> {
    match Entry::of(binding)? {
        Entry::Generation(identity) | Entry::Foreign { identity, .. } => Ok(identity),
    }
}

fn binding(bytes: Vec<u8>) -> Binding {
    Binding { backend: BackendKind::Directory, version: VERSION, bytes: bytes.into_boxed_slice() }
}

fn payload(binding: &Binding, tag: u8) -> Result<&[u8]> {
    match (binding.backend, binding.version, binding.bytes.split_first()) {
        (BackendKind::Directory, VERSION, Some((first, rest))) if *first == tag => Ok(rest),
        _ => Err(refused(binding)),
    }
}

fn refused(binding: &Binding) -> Error {
    Error::Refused(format!("{binding:?} is not a directory binding of this version"))
}

fn path(bytes: &[u8]) -> Result<PathBuf> {
    let text = std::str::from_utf8(bytes).map_err(|_| Error::Refused("a place's path is not UTF-8".into()))?;
    let path = PathBuf::from(text);
    if !path.is_absolute() {
        return Err(Error::Refused(format!("{text:?} is not an absolute path")));
    }
    Ok(path)
}

fn put(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self) -> Result<&'a [u8]> {
        let short = || Error::Refused("a binding ends early".into());
        let (len, rest) = self.0.split_first_chunk::<4>().ok_or_else(short)?;
        let len = u32::from_be_bytes(*len) as usize;
        if len > MAX_PATH {
            return Err(Error::Refused(format!("a binding names a path of {len} bytes")));
        }
        let (value, rest) = rest.split_at_checked(len).ok_or_else(short)?;
        self.0 = rest;
        Ok(value)
    }

    fn end(&self) -> Result<()> {
        if self.0.is_empty() { Ok(()) } else { Err(Error::Refused("a binding has trailing bytes".into())) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wc::disk::identity::AreaId;
    use crate::wc::disk::sys::Time;

    #[test]
    fn places_and_entries_round_trip_and_mixed_up_bindings_are_refused() {
        let place = Place { parent: "/copies".into(), name: "main".into(), area: "/store/wc/1".into() };
        assert_eq!(Place::of(&place.binding()).unwrap(), place);
        let identity = Identity { area: AreaId([1; 16]), ino: 9, birth: Time { sec: 5, nsec: 6 } };
        let entries = [Entry::Generation(identity), Entry::Foreign { identity, at: "slots/3".into() }];
        for entry in entries {
            assert_eq!(Entry::of(&entry.binding()).unwrap(), entry);
            assert!(Place::of(&entry.binding()).is_err());
        }
        assert!(Entry::of(&place.binding()).is_err());
        assert_eq!(identity_of(&Entry::Foreign { identity, at: "x".into() }.binding()).unwrap(), identity);
        assert_eq!(identity_of(&Entry::Generation(identity).binding()).unwrap(), identity);
    }

    #[test]
    fn a_relative_or_truncated_place_is_refused() {
        let place = Place { parent: "copies".into(), name: "main".into(), area: "/a".into() };
        assert!(Place::of(&place.binding()).is_err());
        let mut binding = Place { parent: "/c".into(), name: "m".into(), area: "/a".into() }.binding();
        binding.bytes = binding.bytes[..binding.bytes.len() - 1].into();
        assert!(Place::of(&binding).is_err());
    }
}
