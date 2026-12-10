//! Webhook secrets (`docs/data-model.md`, appendix line on `apps`). A secret is `whsec_` and the
//! base64 of 32 random bytes. The database stores those bytes as AES-256-GCM ciphertext under the
//! `WebhookSecretKey`, with a random 96-bit nonce and the app id as associated data, so a
//! ciphertext copied into another app's row does not open.

use std::fmt;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use honist_db::AppId;
use sha2::Sha256;
use zeroize::{Zeroize, Zeroizing};

/// The `WebhookSecretKey`'s length: AES-256 takes a 256-bit key.
pub const KEY_LEN: usize = 32;
/// A webhook secret's length, inside the 24 to 64 bytes Standard Webhooks allows.
const SECRET_LEN: usize = 32;
/// AES-GCM's 96-bit nonce.
const NONCE_LEN: usize = 12;
/// What Standard Webhooks puts in front of a secret's base64.
const SECRET_PREFIX: &str = "whsec_";
/// The version Standard Webhooks gives an HMAC-SHA256 signature.
const SIGNATURE_VERSION: &str = "v1";

/// The key every app's webhook secret is encrypted under. Its memory is zeroed when it is
/// dropped, and `Debug` shows none of it.
pub struct WebhookSecretKey(Zeroizing<[u8; KEY_LEN]>);

impl WebhookSecretKey {
    /// Takes the key's bytes and zeroes the copy it was handed.
    pub fn from_bytes(mut bytes: [u8; KEY_LEN]) -> Self {
        let key = Self(Zeroizing::new(bytes));
        bytes.zeroize();
        key
    }

    /// A cipher that reads the key in place. It zeroes its own key schedule when dropped.
    fn cipher(&self) -> Aes256Gcm {
        let key: &[u8; KEY_LEN] = &self.0;
        Aes256Gcm::new(key.into())
    }
}

impl fmt::Debug for WebhookSecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookSecretKey(..)")
    }
}

/// One app's webhook secret, opened. Its memory is zeroed when it is dropped, and `Debug` shows
/// none of it.
pub struct WebhookSecret(Zeroizing<[u8; SECRET_LEN]>);

impl WebhookSecret {
    /// The secret as the developer receives it, once, when the app is registered: `whsec_` and
    /// the base64 of its bytes.
    pub fn reveal(&self) -> Zeroizing<String> {
        let capacity = SECRET_PREFIX.len() + base64::encoded_len(SECRET_LEN, true).unwrap_or(0);
        let mut text = Zeroizing::new(String::with_capacity(capacity));
        text.push_str(SECRET_PREFIX);
        STANDARD.encode_string(self.0.as_slice(), &mut text);
        text
    }

    /// The `webhook-signature` value of one attempt (Standard Webhooks): `v1,` and the base64 of
    /// HMAC-SHA256 over `{id}.{timestamp}.{body}`, keyed with the secret's bytes.
    pub(crate) fn sign(&self, id: &str, timestamp: u64, body: &str) -> Result<String, SecretError> {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.0.as_slice())
            .map_err(|_| SecretError::Malformed)?;
        mac.update(format!("{id}.{timestamp}.").as_bytes());
        mac.update(body.as_bytes());
        let signature = STANDARD.encode(mac.finalize().into_bytes());
        Ok(format!("{SIGNATURE_VERSION},{signature}"))
    }
}

impl fmt::Debug for WebhookSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookSecret(..)")
    }
}

/// A webhook secret as `apps` stores it: `webhook_secret` holds `ciphertext` (the encrypted
/// secret and its 16-byte tag) and `webhook_secret_nonce` holds `nonce`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedSecret {
    pub ciphertext: Vec<u8>,
    pub nonce: Vec<u8>,
}

/// Why a secret was not made or opened. No variant holds a secret, a key, or a decrypted byte.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("the operating system's random source failed")]
    Random,
    #[error("the webhook secret could not be encrypted")]
    Seal,
    #[error(
        "the webhook secret does not open: another key, another app's row, or a damaged \
         ciphertext or nonce"
    )]
    DoesNotOpen,
    #[error("the opened webhook secret is not {SECRET_LEN} bytes")]
    Malformed,
}

/// Makes a new secret for `app` from the operating system's random source, and its sealed form
/// for the app's row, with a fresh random nonce.
pub fn new_webhook_secret(
    key: &WebhookSecretKey,
    app: AppId,
) -> Result<(WebhookSecret, SealedSecret), SecretError> {
    let mut secret = WebhookSecret(Zeroizing::new([0; SECRET_LEN]));
    getrandom::fill(secret.0.as_mut_slice()).map_err(|_| SecretError::Random)?;
    let mut nonce = [0; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|_| SecretError::Random)?;
    let app_id = app.as_uuid();
    let payload = Payload {
        msg: secret.0.as_slice(),
        aad: app_id.as_bytes(),
    };
    let ciphertext = key
        .cipher()
        .encrypt(&Nonce::from(nonce), payload)
        .map_err(|_| SecretError::Seal)?;
    let sealed = SealedSecret {
        ciphertext,
        nonce: nonce.to_vec(),
    };
    Ok((secret, sealed))
}

/// Opens `app`'s sealed secret. It opens only under the key it was sealed with and only for the
/// app it was sealed for.
pub fn open_webhook_secret(
    key: &WebhookSecretKey,
    app: AppId,
    sealed: &SealedSecret,
) -> Result<WebhookSecret, SecretError> {
    let nonce: [u8; NONCE_LEN] = sealed
        .nonce
        .as_slice()
        .try_into()
        .map_err(|_| SecretError::DoesNotOpen)?;
    let app_id = app.as_uuid();
    let payload = Payload {
        msg: sealed.ciphertext.as_slice(),
        aad: app_id.as_bytes(),
    };
    let opened = Zeroizing::new(
        key.cipher()
            .decrypt(&Nonce::from(nonce), payload)
            .map_err(|_| SecretError::DoesNotOpen)?,
    );
    if opened.len() != SECRET_LEN {
        return Err(SecretError::Malformed);
    }
    let mut secret = WebhookSecret(Zeroizing::new([0; SECRET_LEN]));
    secret.0.copy_from_slice(&opened);
    Ok(secret)
}
