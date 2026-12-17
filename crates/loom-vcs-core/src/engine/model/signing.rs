//! Signing commits as the person: jj's signer, backed by a callback the host supplies (with loom, `Policy::sign`).
//!
//! Commits are signed when a change is sealed (`describe`, `new`) or by an explicit signing rewrite, never on
//! snapshots. Signatures are part of the commit, so a signed commit has one git id everywhere.

use std::sync::{Arc, Mutex};

use jj_lib::signing::{SigStatus, SignError, SignResult, SigningBackend, Verification};

/// Signs the bytes of a commit and returns the armored signature.
pub type SignCallback = dyn Fn(&[u8]) -> Result<Vec<u8>, String> + Send + Sync;

/// The person's signing callback, for `StoreOptions`.
#[derive(Clone)]
pub struct SignFn(pub Arc<SignCallback>);

impl std::fmt::Debug for SignFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignFn")
    }
}

/// jj's signer over the callback. A commit is written twice for the same bytes (once to check its id is new, once
/// to record it), so the last signature is reused for the same bytes: one prompt per commit, and the commit recorded
/// is the one whose id was checked.
#[derive(Debug)]
pub(crate) struct LoomSigner {
    sign: SignFn,
    last: Mutex<Option<(Vec<u8>, Vec<u8>)>>,
}

impl LoomSigner {
    pub(crate) fn new(sign: SignFn) -> Self {
        Self { sign, last: Mutex::new(None) }
    }
}

impl SigningBackend for LoomSigner {
    fn name(&self) -> &str {
        "loom"
    }

    fn can_read(&self, _signature: &[u8]) -> bool {
        false
    }

    fn sign(&self, data: &[u8], _key: Option<&str>) -> SignResult<Vec<u8>> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((signed, sig)) = last.as_ref()
            && signed == data
        {
            return Ok(sig.clone());
        }
        let mut sig = (self.sign.0)(data).map_err(|e| SignError::Backend(e.into()))?;
        // git's header encoding gives a signature a final newline when read back; one written without it would read
        // back different from what was signed into the commit.
        if sig.last() != Some(&b'\n') {
            sig.push(b'\n');
        }
        *last = Some((data.to_vec(), sig.clone()));
        Ok(sig)
    }

    fn verify(&self, _data: &[u8], _signature: &[u8]) -> SignResult<Verification> {
        Ok(Verification::new(SigStatus::Unknown, None, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_always_ends_in_a_newline_so_it_reads_back_as_written() {
        let bare = LoomSigner::new(SignFn(Arc::new(|_: &[u8]| Ok(b"sig".to_vec()))));
        assert_eq!(bare.sign(b"data", None).unwrap(), b"sig\n");
        let ended = LoomSigner::new(SignFn(Arc::new(|_: &[u8]| Ok(b"sig\n".to_vec()))));
        assert_eq!(ended.sign(b"data", None).unwrap(), b"sig\n");
        let failing = LoomSigner::new(SignFn(Arc::new(|_: &[u8]| Err("locked".to_string()))));
        assert!(failing.sign(b"data", None).is_err());
    }
}
