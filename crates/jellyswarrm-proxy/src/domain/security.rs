//! Passwords, their hashes, and the encryption of saved credentials.

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose, Engine as _};
use hkdf::Hkdf;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Constant-time secret equality check via SHA-256 digest comparison so
/// timing does not leak secret length or shared prefixes.
pub(crate) fn constant_time_eq_secret(a: &str, b: &str) -> bool {
    let da = Sha256::digest(a.as_bytes());
    let db = Sha256::digest(b.as_bytes());
    let mut diff = 0u8;
    for (x, y) in da.iter().zip(db.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Generate the existing opaque UUID token representation without service state.
pub(crate) fn generate_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// A wrapper type for plaintext passwords.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Password(String);

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Password").field(&"***").finish()
    }
}

impl std::fmt::Display for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "***")
    }
}

impl Password {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn into_inner(self) -> String {
        self.0
    }
}

impl From<String> for Password {
    fn from(password: String) -> Self {
        Self(password)
    }
}

impl From<&str> for Password {
    fn from(password: &str) -> Self {
        Self(password.to_string())
    }
}

/// The SHA-256 of a password, or the stored verifier of a newer kind.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub(crate) struct HashedPassword(String);

impl HashedPassword {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn from_password(password: &str) -> Self {
        Self(hex::encode(Sha256::digest(password)))
    }

    pub(crate) fn verify(&self, password: &str) -> bool {
        *self == Self::from_password(password)
    }

    pub(crate) fn from_hashed(hashed: String) -> Self {
        Self(hashed)
    }
}

impl From<&Password> for HashedPassword {
    fn from(password: &Password) -> Self {
        Self::from_password(password.as_str())
    }
}

/// Base64 of a nonce followed by the ciphertext.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub(crate) struct EncryptedPassword(String);

impl EncryptedPassword {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn from_raw(raw: String) -> Self {
        Self(raw)
    }

    fn bytes(&self) -> Option<Vec<u8>> {
        let bytes = general_purpose::STANDARD.decode(&self.0).ok()?;
        (bytes.len() >= NONCE + TAG).then_some(bytes)
    }

    /// Whether an unencrypted value of an old installation cannot be mistaken
    /// for a ciphertext. False is ambiguous: a generated password can be valid
    /// Base64 of that length too. Only the backend can tell those apart.
    pub(crate) fn is_plaintext(&self) -> bool {
        self.bytes().is_none()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum EncryptionError {
    #[error("The session secret is too short")]
    ShortSecret,
    #[error("The value could not be encrypted")]
    Encrypt,
    #[error("The value is damaged or was encrypted with another key")]
    Decrypt,
}

impl From<EncryptionError> for sqlx::Error {
    fn from(error: EncryptionError) -> Self {
        Self::Protocol(error.to_string())
    }
}

const NONCE: usize = 12;
const TAG: usize = 16;

/// An AES-256-GCM key. It must never be saved in the database.
#[derive(Clone)]
pub(crate) struct EncryptionKey([u8; 32]);

impl std::fmt::Debug for EncryptionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EncryptionKey([redacted])")
    }
}

impl EncryptionKey {
    /// For saved backend credentials, derived from the persistent UI session secret.
    pub(crate) fn for_mappings(secret: &[u8]) -> Result<Self, EncryptionError> {
        Self::derive(secret, b"jellyswarrm/server-mapping/v1")
    }

    /// For the backend tokens of client logins, derived from the same secret.
    pub(crate) fn for_authorization_sessions(secret: &[u8]) -> Result<Self, EncryptionError> {
        Self::derive(secret, b"jellyswarrm/authorization-session/v1")
    }

    pub(crate) fn for_server_admins(secret: &[u8]) -> Result<Self, EncryptionError> {
        Self::derive(secret, b"jellyswarrm/server-admin/v1")
    }

    /// Legacy credentials only.
    pub(crate) fn from_password(password_or_hash: &str) -> Self {
        Self(Sha256::digest(password_or_hash).into())
    }

    fn derive(secret: &[u8], purpose: &[u8]) -> Result<Self, EncryptionError> {
        let mut key = [0u8; 32];
        if secret.len() < key.len() {
            return Err(EncryptionError::ShortSecret);
        }
        Hkdf::<Sha256>::new(None, secret)
            .expand(purpose, &mut key)
            .map_err(|_| EncryptionError::Encrypt)?;
        Ok(Self(key))
    }

    pub(crate) fn encrypt(&self, value: &Password) -> Result<EncryptedPassword, EncryptionError> {
        let mut result = vec![0u8; NONCE];
        rand::rng().fill_bytes(&mut result);
        let ciphertext = Aes256Gcm::new(&self.0.into())
            .encrypt(Nonce::from_slice(&result), value.as_str().as_bytes())
            .map_err(|_| EncryptionError::Encrypt)?;
        result.extend_from_slice(&ciphertext);
        Ok(EncryptedPassword(general_purpose::STANDARD.encode(result)))
    }

    pub(crate) fn decrypt(&self, value: &EncryptedPassword) -> Result<Password, EncryptionError> {
        let bytes = value.bytes().ok_or(EncryptionError::Decrypt)?;
        let (nonce, ciphertext) = bytes.split_at(NONCE);
        Aes256Gcm::new(&self.0.into())
            .decrypt(Nonce::from_slice(nonce), ciphertext)
            .ok()
            .and_then(|plaintext| String::from_utf8(plaintext).ok())
            .map(Password)
            .ok_or(EncryptionError::Decrypt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_password_decrypts_a_value() {
        let key = EncryptionKey::from_password("master_key_123");
        for value in [
            "my_secret_password",
            "",
            "p@ssw0rd!#$%^&*()_+-=[]{}|;':\",./<>?",
        ] {
            let encrypted = key.encrypt(&value.into()).unwrap();
            assert_eq!(key.decrypt(&encrypted).unwrap().as_str(), value);
            let wrong = EncryptionKey::from_password("wrong_key_456");
            assert!(matches!(
                wrong.decrypt(&encrypted),
                Err(EncryptionError::Decrypt)
            ));
        }
    }

    /// Written by earlier releases: Base64(nonce || ciphertext), keyed by the
    /// SHA-256 of the password's hexadecimal SHA-256.
    #[test]
    fn values_of_earlier_releases_stay_readable() {
        let hash = HashedPassword::from_password("master");
        let cipher = Aes256Gcm::new(&Sha256::digest(hash.as_str()));
        let sealed = cipher.encrypt(Nonce::from_slice(&[1; 12]), b"secret".as_slice());
        let stored = [vec![1; 12], sealed.unwrap()].concat();
        let stored = EncryptedPassword(general_purpose::STANDARD.encode(stored));
        let key = EncryptionKey::from_password(hash.as_str());
        assert_eq!(key.decrypt(&stored).unwrap().as_str(), "secret");
    }

    #[test]
    fn keys_from_the_session_secret_are_stable_and_separate() {
        let secret = [7u8; 64];
        let key = EncryptionKey::for_mappings(&secret).unwrap();
        let encrypted = key.encrypt(&"backend-secret".into()).unwrap();
        let again = EncryptionKey::for_mappings(&secret).unwrap();
        assert_eq!(
            again.decrypt(&encrypted).unwrap().as_str(),
            "backend-secret"
        );
        for other in [
            EncryptionKey::for_mappings(&[8u8; 64]).unwrap(),
            EncryptionKey::for_authorization_sessions(&secret).unwrap(),
            EncryptionKey::for_server_admins(&secret).unwrap(),
            EncryptionKey::from_password("password"),
        ] {
            assert!(other.decrypt(&encrypted).is_err());
        }
        assert!(EncryptionKey::for_mappings(&[0u8; 31]).is_err());
    }

    #[test]
    fn legacy_hexadecimal_password_requires_validation() {
        let saved = |value: &str| EncryptedPassword::from_raw(value.into());
        assert!(saved("a short password").is_plaintext());
        assert!(!saved("0123456789abcdef0123456789abcdef01234567").is_plaintext());
    }

    #[test]
    fn server_admin_key_is_purpose_separated_and_constant_time_eq_works() {
        let secret = [9u8; 64];
        let admin_key = EncryptionKey::for_server_admins(&secret).unwrap();
        let mapping_key = EncryptionKey::for_mappings(&secret).unwrap();
        let session_key = EncryptionKey::for_authorization_sessions(&secret).unwrap();

        let ciphertext = admin_key.encrypt(&"admin-secret".into()).unwrap();
        assert_eq!(
            admin_key.decrypt(&ciphertext).unwrap().as_str(),
            "admin-secret"
        );
        assert!(mapping_key.decrypt(&ciphertext).is_err());
        assert!(session_key.decrypt(&ciphertext).is_err());

        assert!(constant_time_eq_secret("hunter2", "hunter2"));
        assert!(!constant_time_eq_secret("hunter2", "hunter3"));
        assert!(!constant_time_eq_secret("hunter2", "hunter20"));
    }
}
