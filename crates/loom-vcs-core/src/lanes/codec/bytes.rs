//! Length-prefixed binary fields. Decoding treats its input as untrusted: every length is bounded before anything is
//! allocated, and leftover bytes are an error.

use crate::{Error, Result};

/// The largest variable-length field accepted. Lane records are a few hundred bytes; this bounds a corrupt length.
pub const MAX_FIELD_LEN: usize = 1 << 16;

/// Builds a record field by field. A field over the limit is remembered rather than written, and `finish` refuses the
/// record, so encoders chain their fields and fail once, at the end.
#[derive(Default)]
pub struct Writer {
    out: Vec<u8>,
    too_long: Option<usize>,
}

impl Writer {
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.out.push(v);
        self
    }

    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.out.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.out.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn fixed(&mut self, v: &[u8]) -> &mut Self {
        self.out.extend_from_slice(v);
        self
    }

    /// Writes a field of at most [`MAX_FIELD_LEN`] bytes, the most a reader accepts.
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        if v.len() > MAX_FIELD_LEN {
            self.too_long.get_or_insert(v.len());
            return self;
        }
        self.out.extend_from_slice(&(v.len() as u32).to_be_bytes());
        self.out.extend_from_slice(v);
        self
    }

    /// The record, or a refusal if any field was over the limit.
    pub fn finish(self) -> Result<Vec<u8>> {
        match self.too_long {
            None => Ok(self.out),
            Some(len) => {
                Err(Error::Refused(format!("a lane field of {len} bytes is over the {MAX_FIELD_LEN}-byte limit")))
            }
        }
    }
}

pub struct Reader<'a> {
    rest: &'a [u8],
    what: &'static str,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8], what: &'static str) -> Self {
        Self { rest: bytes, what }
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().expect("two bytes")))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().expect("eight bytes")))
    }

    pub fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().expect("N bytes"))
    }

    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = u32::from_be_bytes(self.take(4)?.try_into().expect("four bytes")) as usize;
        if len > MAX_FIELD_LEN {
            return Err(self.corrupt(&format!("a field claims {len} bytes")));
        }
        self.take(len)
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
