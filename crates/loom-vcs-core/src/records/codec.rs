//! Records' bytes: a format version, then length-prefixed fields. Decoding treats its input as untrusted: lengths are
//! bounded before anything is allocated, and leftover bytes are an error.

use crate::lanes::ids::{ChangeId, CommitId};
use crate::{Error, Result};

/// Bumped when a record's fields change; a reader refuses versions it does not know rather than guess.
pub const VERSION: u8 = 1;

/// The longest field a reader accepts. Records hold ids and branch names; this bounds a corrupt length.
const MAX_FIELD_LEN: usize = 1 << 12;

/// Builds a record field by field. A field over the limit is remembered rather than written, and `finish` refuses the
/// record, so encoders chain their fields and fail once, at the end.
pub struct Writer {
    out: Vec<u8>,
    too_long: Option<usize>,
}

impl Writer {
    pub fn new() -> Self {
        Self { out: vec![VERSION], too_long: None }
    }

    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.out.push(v);
        self
    }

    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.out.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        if v.len() > MAX_FIELD_LEN {
            self.too_long.get_or_insert(v.len());
            return self;
        }
        self.out.extend_from_slice(&(v.len() as u16).to_be_bytes());
        self.out.extend_from_slice(v);
        self
    }

    pub fn str(&mut self, v: &str) -> &mut Self {
        self.bytes(v.as_bytes())
    }

    pub fn change(&mut self, v: &ChangeId) -> &mut Self {
        self.bytes(v.as_bytes())
    }

    pub fn commit(&mut self, v: &CommitId) -> &mut Self {
        self.bytes(v.as_bytes())
    }

    /// Writes a presence byte, then the value if there is one.
    pub fn option<T>(
        &mut self,
        v: Option<&T>,
        write: impl for<'w> FnOnce(&'w mut Self, &T) -> &'w mut Self,
    ) -> &mut Self {
        match v {
            None => self.u8(0),
            Some(v) => write(self.u8(1), v),
        }
    }

    pub fn finish(self) -> Result<Box<[u8]>> {
        match self.too_long {
            None => Ok(self.out.into()),
            Some(len) => {
                Err(Error::Refused(format!("a record field of {len} bytes is over the {MAX_FIELD_LEN}-byte limit")))
            }
        }
    }
}

pub struct Reader<'a> {
    rest: &'a [u8],
    what: &'static str,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8], what: &'static str) -> Result<Self> {
        let mut reader = Self { rest: bytes, what };
        match reader.u8()? {
            VERSION => Ok(reader),
            other => Err(reader.corrupt(&format!("format version {other} is not one this build reads"))),
        }
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().expect("eight bytes")))
    }

    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = usize::from(u16::from_be_bytes(self.take(2)?.try_into().expect("two bytes")));
        if len > MAX_FIELD_LEN {
            return Err(self.corrupt(&format!("a field claims {len} bytes")));
        }
        self.take(len)
    }

    pub fn str(&mut self) -> Result<String> {
        let bytes = self.bytes()?;
        String::from_utf8(bytes.to_vec()).map_err(|_| self.corrupt("a name is not UTF-8"))
    }

    pub fn change(&mut self) -> Result<ChangeId> {
        ChangeId::new(self.bytes()?)
    }

    pub fn commit(&mut self) -> Result<CommitId> {
        CommitId::new(self.bytes()?)
    }

    pub fn option<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<Option<T>> {
        match self.u8()? {
            0 => Ok(None),
            1 => read(self).map(Some),
            other => Err(self.corrupt(&format!("presence byte {other}"))),
        }
    }

    pub fn end(self) -> Result<()> {
        if self.rest.is_empty() { Ok(()) } else { Err(self.corrupt(&format!("{} bytes left over", self.rest.len()))) }
    }

    pub fn corrupt(&self, why: &str) -> Error {
        Error::Refused(format!("{} is corrupt: {why}", self.what))
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.rest.len() < n {
            return Err(self.corrupt("it ends early"));
        }
        let (head, tail) = self.rest.split_at(n);
        self.rest = tail;
        Ok(head)
    }
}
