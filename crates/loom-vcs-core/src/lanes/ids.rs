//! Identifiers of the lane layer.
//!
//! Copies and generations are numbered from one counter kept with the lanes, so a number is never reused, even after
//! a crash. Changes, commits, trees and operations are named by the history, and their bytes mean nothing here.

use std::fmt;

use crate::{Error, Result};

/// The longest content identifier the lane format accepts. A history's identifiers are hashes, far shorter than this.
pub const MAX_CONTENT_ID_LEN: usize = 64;

macro_rules! counted_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub u64);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

counted_id!(
    /// A working copy.
    CopyId
);
counted_id!(
    /// A generation: a whole tree of a copy, built privately and never changed by loom once published. The same
    /// number names its build directory, its slot and its place while it is reclaimed.
    GenId
);

macro_rules! content_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Box<[u8]>);

        impl $name {
            /// Wraps a history's identifier, refusing an empty one or one longer than [`MAX_CONTENT_ID_LEN`].
            pub fn new(bytes: &[u8]) -> Result<Self> {
                if bytes.is_empty() || bytes.len() > MAX_CONTENT_ID_LEN {
                    return Err(Error::Refused(format!(
                        "{} of {} bytes (1 to {MAX_CONTENT_ID_LEN} allowed)",
                        stringify!($name),
                        bytes.len()
                    )));
                }
                Ok(Self(bytes.into()))
            }

            pub fn as_bytes(&self) -> &[u8] {
                &self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), hex(&self.0))
            }
        }
    };
}

content_id!(
    /// A change: what a copy follows while its commits are rewritten.
    ChangeId
);
content_id!(
    /// A commit of a change.
    CommitId
);
content_id!(
    /// A tree in the store.
    TreeId
);
content_id!(
    /// An operation in the history's log.
    OpId
);

/// One boot of the machine. A process cannot outlive the boot it started in, which is what the boot proof rests on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BootId(pub [u8; 16]);

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
