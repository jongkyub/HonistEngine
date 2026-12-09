//! Where the engine's order signing key comes from (`docs/requirements.md`, "Signing key storage"
//! and decision 16): an AWS KMS key by default, an encrypted key file as the fallback, and a plain
//! key on test chains only. `open_order_signer` opens the key for one checkout deployment and
//! returns the `OrderSigner` of `honist-checkout`, which checks every signature that key returns.

// A test cannot see a secret printed to the terminal, so this crate prints nothing.
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use alloy_signer::Signer;
use alloy_signer_aws::{AwsSigner, AwsSignerError};
use alloy_signer_local::{LocalSignerError, PrivateKeySigner};
use aws_config::{BehaviorVersion, SdkConfig};
use aws_sdk_kms::config::timeout::TimeoutConfig;
use aws_sdk_kms::error::DisplayErrorContext;
use aws_sdk_kms::types::KeySpec;
use eth_keystore::KeystoreError;
use honist_checkout::{ChainId, CheckoutDeployment, OrderSigner, SignerMismatch};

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

/// Every call on the returned signer's client, `Sign` included, ends within `KMS_CALL_TIMEOUT`.
async fn open_kms(key_id: String, aws: &SdkConfig) -> Result<AwsSigner, OpenKeyError> {
    let timeouts = TimeoutConfig::builder()
        .operation_timeout(KMS_CALL_TIMEOUT)
        .build();
    let config = aws_sdk_kms::config::Builder::from(aws)
        .timeout_config(timeouts)
        .build();
    let kms = aws_sdk_kms::Client::from_conf(config);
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

/// Keeps no error text of `eth-keystore`, because a JSON error quotes values from the file.
fn decrypt_key_file(path: PathBuf, passphrase: &Secret) -> Result<PrivateKeySigner, OpenKeyError> {
    // Read once here for the OS error kind, which `eth-keystore` keeps only as text.
    if let Err(error) = std::fs::read(&path) {
        let kind = error.kind();
        return Err(OpenKeyError::KeyFileUnreadable { path, kind });
    }
    PrivateKeySigner::decrypt_keystore(&path, &passphrase.0).map_err(|error| match error {
        // The file was read above, so `eth-keystore`'s own read fails on text that is not UTF-8.
        LocalSignerError::EthKeystoreError(
            KeystoreError::SerdeJson(_) | KeystoreError::StdIo(_),
        ) => OpenKeyError::NotKeyFile { path },
        LocalSignerError::EthKeystoreError(
            KeystoreError::MacMismatch
            | KeystoreError::ScryptInvalidParams(_)
            | KeystoreError::ScryptInvalidOuputLen(_)
            | KeystoreError::AesInvalidKeyNonceLength(_),
        )
        | LocalSignerError::EcdsaError(_)
        | LocalSignerError::HexError(_)
        | LocalSignerError::IoError(_) => OpenKeyError::KeyFileWrongPassphraseOrDamaged { path },
    })
}

/// Why `open_order_signer` returned no signer. No variant holds or prints a passphrase, a private
/// key, or anything read from a key file.
#[derive(Debug, thiserror::Error)]
pub enum OpenKeyError {
    #[error("a plain signing key is refused on chain {}, which is not a test chain", .0.get())]
    PlainKeyOutsideTestChain(ChainId),
    #[error("the plain signing key is not a secp256k1 private key in hex")]
    PlainKeyInvalid,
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
    #[error(transparent)]
    SignerMismatch(#[from] SignerMismatch),
}
