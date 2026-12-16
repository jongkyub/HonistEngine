//! Where the engine's order signing key comes from (`docs/requirements.md`, "Signing key storage"
//! and decision 16): an AWS KMS key by default, an encrypted key file as the fallback, and a plain
//! key on test chains only. `open_order_signer` opens the key for one checkout deployment and
//! returns the `OrderSigner` of `honist-checkout`, which checks every signature that key returns.
//!
//! The key that opens the apps' webhook secrets (`docs/data-model.md`, appendix line on `apps`)
//! comes from the same three kinds of source, and `open_webhook_secret_key` opens it.

// A test cannot see a secret printed to the terminal, so this crate prints nothing.
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::hex;
use alloy_signer::Signer;
use alloy_signer_aws::{AwsSigner, AwsSignerError};
use alloy_signer_local::{LocalSignerError, PrivateKeySigner};
use aws_config::{BehaviorVersion, SdkConfig};
use aws_sdk_kms::config::timeout::TimeoutConfig;
use aws_sdk_kms::error::{DisplayErrorContext, SdkError};
use aws_sdk_kms::operation::decrypt::DecryptError;
use aws_sdk_kms::primitives::Blob;
use aws_sdk_kms::types::{EncryptionAlgorithmSpec, KeySpec};
use eth_keystore::KeystoreError;
use honist_checkout::{ChainId, CheckoutDeployment, OrderSigner, SignerMismatch};
use honist_dispatch::{KEY_LEN, WebhookSecretKey};
use zeroize::Zeroizing;

/// The only chains on which a plain key opens: anvil (31337) and Base Sepolia (84532). No setting
/// widens this list, so a plain key can never sign for a chain where payments are real.
const TEST_CHAINS: [ChainId; 2] = [ChainId::new(31337), ChainId::new(84532)];

/// The longest one KMS call may take, credential lookup and the SDK's retries included, so that an
/// order request cannot hang on the key service. The SDK's standard retry makes at most three
/// attempts and waits at most 1 s, then at most 2 s, between them, which leaves about 2 s for the
/// attempts themselves.
pub const KMS_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// A key file passphrase or a plain private key. `Debug` shows none of it, and it has no `Display`.
pub struct Secret(String);

impl Secret {
    pub const fn new(secret: String) -> Self {
        Self(secret)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Where the signing key lives.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "made once, when the engine starts"
)]
pub enum KeySource {
    /// An AWS KMS key of spec `ECC_SECG_P256K1`, whose private half never leaves KMS. `aws` holds
    /// the credentials, region, and endpoint; `KeySource::aws_kms` takes them from the AWS SDK's
    /// default chain.
    AwsKms { key_id: String, aws: SdkConfig },
    /// A Web3 Secret Storage file, decrypted with `passphrase` when it is opened.
    KeyFile { path: PathBuf, passphrase: Secret },
    /// A secp256k1 private key in hex. Opens on test chains only.
    PlainKey(Secret),
}

impl KeySource {
    /// `KeySource::AwsKms` with the credentials and region the AWS SDK's default chain finds.
    pub async fn aws_kms(key_id: String) -> Self {
        Self::AwsKms {
            key_id,
            aws: aws_config::load_defaults(BehaviorVersion::latest()).await,
        }
    }
}

/// Opens the key in `source` and returns the signer for `deployment`. A plain key is refused unless
/// the deployment is on a test chain, a KMS key is refused unless its key spec is
/// `ECC_SECG_P256K1`, and any key is refused unless its address is the deployment's signer.
pub async fn open_order_signer(
    source: KeySource,
    deployment: CheckoutDeployment,
) -> Result<OrderSigner, OpenKeyError> {
    let key: Arc<dyn Signer + Send + Sync> = match source {
        KeySource::AwsKms { key_id, aws } => Arc::new(open_kms(key_id, &aws).await?),
        KeySource::KeyFile { path, passphrase } => Arc::new(open_key_file(path, passphrase).await?),
        KeySource::PlainKey(key) => {
            if !TEST_CHAINS.contains(&deployment.chain_id) {
                return Err(OpenKeyError::PlainKeyOutsideTestChain(deployment.chain_id));
            }
            // The parse error is dropped, because its text can quote part of the key.
            let key: PrivateKeySigner = key.0.parse().map_err(|_| OpenKeyError::PlainKeyInvalid)?;
            Arc::new(key)
        }
    };
    Ok(OrderSigner::new(deployment, key)?)
}

/// Where the key that opens the apps' webhook secrets lives: the same three kinds of source as
/// the signing key. The key is the 32 bytes of an AES-256 key.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "made once, when the engine starts"
)]
pub enum WebhookKeySource {
    /// Envelope encryption: `encrypted_key` is a data key that the AWS KMS key `key_id` encrypted
    /// (the `CiphertextBlob` of `GenerateDataKey` with key spec `AES_256`), and KMS decrypts it
    /// when the key is opened. `aws` holds the credentials, region, and endpoint;
    /// `WebhookKeySource::aws_kms` takes them from the AWS SDK's default chain.
    AwsKms {
        key_id: String,
        encrypted_key: Vec<u8>,
        aws: SdkConfig,
    },
    /// A Web3 Secret Storage file whose encrypted key is the 32 key bytes, decrypted with
    /// `passphrase` when it is opened.
    KeyFile { path: PathBuf, passphrase: Secret },
    /// The 32 key bytes as 64 hex digits, with or without `0x` before them. Opens on test chains
    /// only.
    PlainKey(Secret),
}

impl WebhookKeySource {
    /// `WebhookKeySource::AwsKms` with the credentials and region the AWS SDK's default chain
    /// finds.
    pub async fn aws_kms(key_id: String, encrypted_key: Vec<u8>) -> Self {
        Self::AwsKms {
            key_id,
            encrypted_key,
            aws: aws_config::load_defaults(BehaviorVersion::latest()).await,
        }
    }
}

/// Opens the key in `source` that opens the apps' webhook secrets on `chain`. A plain key is
/// refused unless `chain` is a test chain, and any source whose key is not exactly 32 bytes is
/// refused.
pub async fn open_webhook_secret_key(
    source: WebhookKeySource,
    chain: ChainId,
) -> Result<WebhookSecretKey, OpenKeyError> {
    let bytes: Zeroizing<Vec<u8>> = match source {
        WebhookKeySource::AwsKms {
            key_id,
            encrypted_key,
            aws,
        } => decrypt_data_key(key_id, encrypted_key, &aws).await?,
        WebhookKeySource::KeyFile { path, passphrase } => {
            open_webhook_key_file(path, passphrase).await?
        }
        WebhookKeySource::PlainKey(key) => {
            if !TEST_CHAINS.contains(&chain) {
                return Err(OpenKeyError::PlainKeyOutsideTestChain(chain));
            }
            let digits = key.0.strip_prefix("0x").unwrap_or(&key.0);
            if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(OpenKeyError::PlainWebhookKeyInvalid);
            }
            // The decode error is dropped, because its text can quote part of the key.
            let bytes = hex::decode(digits).map_err(|_| OpenKeyError::PlainWebhookKeyInvalid)?;
            Zeroizing::new(bytes)
        }
    };
    if bytes.len() != KEY_LEN {
        return Err(OpenKeyError::WebhookKeyLength { bytes: bytes.len() });
    }
    let mut key = Zeroizing::new([0; KEY_LEN]);
    key.copy_from_slice(&bytes);
    Ok(WebhookSecretKey::from_bytes(*key))
}

/// A KMS client whose every call, retries included, ends within `KMS_CALL_TIMEOUT`.
fn kms_client(aws: &SdkConfig) -> aws_sdk_kms::Client {
    let timeouts = TimeoutConfig::builder()
        .operation_timeout(KMS_CALL_TIMEOUT)
        .build();
    let config = aws_sdk_kms::config::Builder::from(aws)
        .timeout_config(timeouts)
        .build();
    aws_sdk_kms::Client::from_conf(config)
}

/// Asks KMS to decrypt `encrypted_key` with `key_id`. Naming the key makes KMS refuse a data key
/// that another KMS key encrypted.
async fn decrypt_data_key(
    key_id: String,
    encrypted_key: Vec<u8>,
    aws: &SdkConfig,
) -> Result<Zeroizing<Vec<u8>>, OpenKeyError> {
    let decrypted = kms_client(aws)
        .decrypt()
        .key_id(&key_id)
        .ciphertext_blob(Blob::new(encrypted_key))
        .encryption_algorithm(EncryptionAlgorithmSpec::SymmetricDefault)
        .send()
        .await
        .map_err(|source| OpenKeyError::KmsDecrypt {
            key_id: key_id.clone(),
            source: Box::new(source),
        })?;
    let plaintext = decrypted
        .plaintext
        .ok_or(OpenKeyError::KmsNoPlaintext { key_id })?;
    Ok(Zeroizing::new(plaintext.into_inner()))
}

/// Decrypts on a blocking thread, as `open_key_file` does, and for the same reason a failed join
/// means a damaged file.
async fn open_webhook_key_file(
    path: PathBuf,
    passphrase: Secret,
) -> Result<Zeroizing<Vec<u8>>, OpenKeyError> {
    let file = path.clone();
    tokio::task::spawn_blocking(move || {
        read_key_file(&file)?;
        eth_keystore::decrypt_key(&file, &passphrase.0)
            .map(Zeroizing::new)
            .map_err(|error| keystore_error(file, error))
    })
    .await
    .unwrap_or(Err(OpenKeyError::KeyFileWrongPassphraseOrDamaged { path }))
}

/// Reads the file once for the OS error kind, which `eth-keystore` keeps only as text.
fn read_key_file(path: &PathBuf) -> Result<(), OpenKeyError> {
    std::fs::read(path)
        .map(|_| ())
        .map_err(|error| OpenKeyError::KeyFileUnreadable {
            path: path.clone(),
            kind: error.kind(),
        })
}

/// Keeps no error text of `eth-keystore`, because a JSON error quotes values from the file. The
/// file was read before, so `eth-keystore`'s own read fails on text that is not UTF-8.
fn keystore_error(path: PathBuf, error: KeystoreError) -> OpenKeyError {
    match error {
        KeystoreError::SerdeJson(_) | KeystoreError::StdIo(_) => OpenKeyError::NotKeyFile { path },
        KeystoreError::MacMismatch
        | KeystoreError::ScryptInvalidParams(_)
        | KeystoreError::ScryptInvalidOuputLen(_)
        | KeystoreError::AesInvalidKeyNonceLength(_) => {
            OpenKeyError::KeyFileWrongPassphraseOrDamaged { path }
        }
    }
}

/// Every call on the returned signer's client, `Sign` included, ends within `KMS_CALL_TIMEOUT`.
async fn open_kms(key_id: String, aws: &SdkConfig) -> Result<AwsSigner, OpenKeyError> {
    let kms = kms_client(aws);
    let public_key = kms
        .get_public_key()
        .key_id(&key_id)
        .send()
        .await
        .map_err(|source| OpenKeyError::Kms {
            key_id: key_id.clone(),
            source: Box::new(source.into()),
        })?;
    if public_key.key_spec() != Some(&KeySpec::EccSecgP256K1) {
        return Err(OpenKeyError::KmsKeySpec {
            key_id,
            key_spec: public_key.key_spec().cloned(),
        });
    }
    // `AwsSigner::new` reads the public key a second time, because it does not show the key spec.
    AwsSigner::new(kms, key_id.clone(), None)
        .await
        .map_err(|source| OpenKeyError::Kms {
            key_id,
            source: Box::new(source),
        })
}

/// Decrypts on a blocking thread, since the key derivation is slow on purpose. `eth-keystore`
/// 0.5.0 panics on a file whose `dklen` is under 32 or whose `iv` is under 16 bytes; nothing
/// aborts the task, so a failed join is that panic, and it means the file is damaged.
async fn open_key_file(
    path: PathBuf,
    passphrase: Secret,
) -> Result<PrivateKeySigner, OpenKeyError> {
    let file = path.clone();
    tokio::task::spawn_blocking(move || decrypt_key_file(file, &passphrase))
        .await
        .unwrap_or(Err(OpenKeyError::KeyFileWrongPassphraseOrDamaged { path }))
}

/// Keeps no error text of `eth-keystore` or of the key it decrypted.
fn decrypt_key_file(path: PathBuf, passphrase: &Secret) -> Result<PrivateKeySigner, OpenKeyError> {
    read_key_file(&path)?;
    PrivateKeySigner::decrypt_keystore(&path, &passphrase.0).map_err(|error| match error {
        LocalSignerError::EthKeystoreError(error) => keystore_error(path, error),
        LocalSignerError::EcdsaError(_)
        | LocalSignerError::HexError(_)
        | LocalSignerError::IoError(_) => OpenKeyError::KeyFileWrongPassphraseOrDamaged { path },
    })
}

/// Why `open_order_signer` returned no signer, or `open_webhook_secret_key` no key. No variant
/// holds or prints a passphrase, a private key, a webhook secret key, or anything read from a key
/// file.
#[derive(Debug, thiserror::Error)]
pub enum OpenKeyError {
    #[error("a plain signing key is refused on chain {}, which is not a test chain", .0.get())]
    PlainKeyOutsideTestChain(ChainId),
    #[error("the plain signing key is not a secp256k1 private key in hex")]
    PlainKeyInvalid,
    #[error("the plain webhook secret key is not hex")]
    PlainWebhookKeyInvalid,
    #[error("the webhook secret key is {bytes} bytes, and an AES-256 key is {KEY_LEN}")]
    WebhookKeyLength { bytes: usize },
    #[error("cannot read key file {}: {kind}", path.display())]
    KeyFileUnreadable { path: PathBuf, kind: io::ErrorKind },
    #[error("{} is not a Web3 Secret Storage key file", path.display())]
    NotKeyFile { path: PathBuf },
    #[error("the passphrase is wrong or key file {} is damaged", path.display())]
    KeyFileWrongPassphraseOrDamaged { path: PathBuf },
    #[error("KMS key {key_id} has key spec {}, and only ECC_SECG_P256K1 signs for Ethereum", key_spec.as_ref().map_or("none", KeySpec::as_str))]
    KmsKeySpec {
        key_id: String,
        key_spec: Option<KeySpec>,
    },
    #[error("cannot open KMS key {key_id}: {}", DisplayErrorContext(source))]
    Kms {
        key_id: String,
        source: Box<AwsSignerError>,
    },
    #[error(
        "KMS key {key_id} cannot decrypt the webhook secret key: {}",
        DisplayErrorContext(source)
    )]
    KmsDecrypt {
        key_id: String,
        source: Box<SdkError<DecryptError>>,
    },
    #[error("KMS key {key_id} decrypted the webhook secret key and returned no plaintext")]
    KmsNoPlaintext { key_id: String },
    #[error(transparent)]
    SignerMismatch(#[from] SignerMismatch),
}
