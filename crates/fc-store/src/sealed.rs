//! Sealing of zero-data-retention job payloads (`PROMPT.md` §2.15.4).
//!
//! Each ZDR job has its own AES-256-GCM key that lives only in this process's memory. After a
//! restart the key is gone, so whatever ciphertext is left can never be read again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use aws_lc_rs::aead::{AES_256_GCM, Aad, RandomizedNonceKey};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use fc_core::JobId;

use crate::StoreError;

const NONCE_LEN: usize = 12;

/// In-memory keys by job. Cloning shares the same keys.
#[derive(Clone, Default)]
pub(crate) struct KeyRing(Arc<Mutex<HashMap<JobId, [u8; 32]>>>);

impl std::fmt::Debug for KeyRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyRing(..)")
    }
}

impl KeyRing {
    fn with<T>(&self, f: impl FnOnce(&mut HashMap<JobId, [u8; 32]>) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Create a key for a new job.
    pub(crate) fn create(&self, id: JobId) -> Result<(), StoreError> {
        let mut key = [0u8; 32];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| StoreError::Seal)?;
        self.with(|keys| keys.insert(id, key));
        Ok(())
    }

    /// Forget a job's key.
    pub(crate) fn forget(&self, id: JobId) {
        self.with(|keys| keys.remove(&id));
    }

    /// Whether the job's key is still held.
    pub(crate) fn holds(&self, id: JobId) -> bool {
        self.with(|keys| keys.contains_key(&id))
    }

    /// The jobs whose keys are held.
    pub(crate) fn ids(&self) -> Vec<String> {
        self.with(|keys| keys.keys().map(ToString::to_string).collect())
    }

    fn key(&self, id: JobId) -> Result<RandomizedNonceKey, StoreError> {
        let bytes = self
            .with(|keys| keys.get(&id).copied())
            .ok_or(StoreError::KeyLost)?;
        RandomizedNonceKey::new(&AES_256_GCM, &bytes).map_err(|_| StoreError::Seal)
    }

    /// Encrypt `plain`, bound to the job and `label`. Output: nonce, then ciphertext and tag.
    pub(crate) fn seal(&self, id: JobId, label: &str, plain: &[u8]) -> Result<Vec<u8>, StoreError> {
        let aad = format!("{id}/{label}");
        let mut body = plain.to_vec();
        let nonce = self
            .key(id)?
            .seal_in_place_append_tag(Aad::from(aad.as_bytes()), &mut body)
            .map_err(|_| StoreError::Seal)?;
        let mut out = nonce.as_ref().to_vec();
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Decrypt the output of [`KeyRing::seal`].
    pub(crate) fn open(
        &self,
        id: JobId,
        label: &str,
        sealed: &[u8],
    ) -> Result<Vec<u8>, StoreError> {
        let aad = format!("{id}/{label}");
        let (nonce, body) = sealed.split_at_checked(NONCE_LEN).ok_or(StoreError::Seal)?;
        let nonce = aws_lc_rs::aead::Nonce::try_assume_unique_for_key(nonce)
            .map_err(|_| StoreError::Seal)?;
        let mut body = body.to_vec();
        let plain = self
            .key(id)?
            .open_in_place(nonce, Aad::from(aad.as_bytes()), &mut body)
            .map_err(|_| StoreError::Seal)?;
        Ok(plain.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_payloads_open_only_with_their_job_label_and_key() {
        let ring = KeyRing::default();
        let (a, b) = (JobId::new(), JobId::new());
        ring.create(a).unwrap();
        ring.create(b).unwrap();
        let sealed = ring.seal(a, "result/0", b"secret page").unwrap();
        assert!(!sealed.windows(6).any(|w| w == b"secret"));
        assert_eq!(ring.open(a, "result/0", &sealed).unwrap(), b"secret page");
        assert!(ring.open(a, "result/1", &sealed).is_err());
        assert!(ring.open(b, "result/0", &sealed).is_err());
        ring.forget(a);
        assert!(matches!(
            ring.open(a, "result/0", &sealed),
            Err(StoreError::KeyLost)
        ));
        assert_eq!(format!("{ring:?}"), "KeyRing(..)");
    }
}
