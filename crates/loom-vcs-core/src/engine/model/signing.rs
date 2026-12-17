//! Signing commits as the person: jj's signer, backed by a callback the host supplies (with loom, `Policy::sign`).
//!
//! Commits are signed when a change is sealed (`describe`, `new`) or by an explicit signing rewrite, never on
//! snapshots. Signatures are part of the commit, so a signed commit has one git id everywhere.

use std::sync::Arc;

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

#[derive(Debug)]
pub(crate) struct LoomSigner(pub(crate) SignFn);

impl SigningBackend for LoomSigner {
    fn name(&self) -> &str {
        "loom"
    }

    fn can_read(&self, _signature: &[u8]) -> bool {
        false
    }

    fn sign(&self, data: &[u8], _key: Option<&str>) -> SignResult<Vec<u8>> {
        let mut sig = (self.0.0)(data).map_err(|e| SignError::Backend(e.into()))?;
        // git's header encoding gives a signature a final newline when read back; one written without it would read
        // back different from what was signed into the commit.
        if sig.last() != Some(&b'\n') {
            sig.push(b'\n');
        }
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
        let bare = LoomSigner(SignFn(Arc::new(|_: &[u8]| Ok(b"sig".to_vec()))));
        assert_eq!(bare.sign(b"data", None).unwrap(), b"sig\n");
        let ended = LoomSigner(SignFn(Arc::new(|_: &[u8]| Ok(b"sig\n".to_vec()))));
        assert_eq!(ended.sign(b"data", None).unwrap(), b"sig\n");
        let failing = LoomSigner(SignFn(Arc::new(|_: &[u8]| Err("locked".to_string()))));
        assert!(failing.sign(b"data", None).is_err());
    }
}
