//! What makes a directory the one loom made: the random id of the area it lives in, its inode number and its birth
//! time. Device numbers and mount ids change across a reboot, so they are never part of it, and an inode number alone
//! is reused once its directory is gone.

use std::ffi::CStr;

use super::sys::{Dir, Time};
use crate::{Error, Result};

/// The random id written into an area when it is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AreaId(pub [u8; 16]);

/// An entry's identity. Equal identities are the same directory, wherever it has been renamed to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Identity {
    pub area: AreaId,
    pub ino: u64,
    pub birth: Time,
}

pub const IDENTITY_LEN: usize = 16 + 8 + 8 + 8;

impl Identity {
    /// The identity of `name` in `dir`, or `None` when nothing is there. A link is seen as itself.
    pub fn of(area: AreaId, dir: &Dir, name: &CStr) -> Result<Option<Identity>> {
        let Some(stat) = dir.stat_at(name).map_err(Error::io(format!("stat {name:?}")))? else { return Ok(None) };
        let birth = dir.birth_at(name).map_err(Error::io(format!("birth time of {name:?}")))?;
        let birth =
            birth.ok_or_else(|| Error::Refused(format!("the file system holding {name:?} records no birth time")))?;
        Ok(Some(Identity { area, ino: stat.ino, birth }))
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.area.0);
        out.extend_from_slice(&self.ino.to_be_bytes());
        out.extend_from_slice(&self.birth.sec.to_be_bytes());
        out.extend_from_slice(&self.birth.nsec.to_be_bytes());
    }

    pub fn decode(bytes: &[u8]) -> Result<Identity> {
        let bytes: &[u8; IDENTITY_LEN] =
            bytes.try_into().map_err(|_| Error::Refused(format!("an identity of {} bytes", bytes.len())))?;
        let word = |at: usize| <[u8; 8]>::try_from(&bytes[at..at + 8]).expect("eight bytes");
        Ok(Identity {
            area: AreaId(bytes[..16].try_into().expect("sixteen bytes")),
            ino: u64::from_be_bytes(word(16)),
            birth: Time { sec: i64::from_be_bytes(word(24)), nsec: i64::from_be_bytes(word(32)) },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identity_round_trips_and_a_short_one_is_refused() {
        let identity = Identity { area: AreaId([7; 16]), ino: 42, birth: Time { sec: -3, nsec: 999 } };
        let mut bytes = vec![];
        identity.encode(&mut bytes);
        assert_eq!(Identity::decode(&bytes).unwrap(), identity);
        assert!(Identity::decode(&bytes[1..]).is_err());
    }
}
