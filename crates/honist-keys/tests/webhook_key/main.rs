//! `open_webhook_secret_key` from each of its three sources: every key it opens opens the webhook
//! secrets sealed under the same 32 bytes, and only those.

mod fake_kms;

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use alloy_primitives::hex;
use honist_checkout::ChainId;
use honist_db::AppId;
use honist_dispatch::{KEY_LEN, WebhookSecretKey, new_webhook_secret, open_webhook_secret};
use honist_keys::{OpenKeyError, Secret, WebhookKeySource, open_webhook_secret_key};
use uuid::Uuid;

use fake_kms::{Behavior, FakeKms};

const ANVIL: ChainId = ChainId::new(31337);
const BASE_SEPOLIA: ChainId = ChainId::new(84532);
const TEST_CHAINS: [ChainId; 2] = [ANVIL, BASE_SEPOLIA];

/// Chains a plain key must be refused on: Ethereum, Base, OP Mainnet, Polygon, Arbitrum One,
/// Ethereum Sepolia, chain id 0, and the largest id.
const NOT_TEST_CHAINS: [u64; 8] = [1, 8453, 10, 137, 42161, 11_155_111, 0, u64::MAX];

/// The key bytes every test opens, and another key.
const KEY: [u8; KEY_LEN] = [0x5a; KEY_LEN];
const OTHER_KEY: [u8; KEY_LEN] = [0xa5; KEY_LEN];

/// The passphrase of every key file the tests write: two spaces at the start, a tab, and a newline
/// at the end, around characters no error text holds.
const PASSPHRASE: &str = "  Xq7#vL!p9zW$e2^Tn\tR8&kQ3*mJ\n";

/// A KMS ciphertext of the data key: what `GenerateDataKey` returns as `CiphertextBlob`.
const CIPHERTEXT: &[u8] = b"fake ciphertext blob of the webhook data key";

/// The shortest run of a secret that error and `Debug` text must not hold.
const SECRET_WINDOW: usize = 8;

/// `KMS_CALL_TIMEOUT` is 5 s. A KMS call that gets no answer must end by 5 s plus 0.5 s for this
/// test's own scheduling.
const SILENCE_ENDS_WITHIN: Duration = Duration::from_millis(5_500);

/// A `kdfparams.dklen` under 32, which makes `eth-keystore` 0.5.0 panic.
const SHORT_DKLEN: u64 = 16;

/// Fails unless `opened` opens a secret sealed under `KEY` and does not open one sealed under
/// `OTHER_KEY`.
fn assert_is_key(opened: &WebhookSecretKey) {
    let app = AppId::from_uuid(Uuid::now_v7());
    let (secret, sealed) =
        new_webhook_secret(&WebhookSecretKey::from_bytes(KEY), app).expect("seal");
    let reopened = open_webhook_secret(opened, app, &sealed).expect("the opened key opens it");
    assert_eq!(*reopened.reveal(), *secret.reveal());
    let (_, other) =
        new_webhook_secret(&WebhookSecretKey::from_bytes(OTHER_KEY), app).expect("seal");
    assert!(open_webhook_secret(opened, app, &other).is_err());
}

fn refused(result: Result<WebhookSecretKey, OpenKeyError>) -> OpenKeyError {
    match result {
        Ok(_) => panic!("expected the key to be refused"),
        Err(error) => error,
    }
}

/// The error's text and its `Debug` form, and the same of every error under it.
fn error_texts(error: &OpenKeyError) -> String {
    let mut text = format!("{error}\n{error:?}\n{error:#?}");
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        text.push_str(&format!("\n{cause}\n{cause:?}"));
        source = cause.source();
    }
    text
}

/// Fails when `text` holds any `SECRET_WINDOW` characters in a row of `secret`, in any letter case.
fn assert_no_run_of(text: &str, secret: &str) {
    let text = text.to_lowercase();
    let secret = secret.to_lowercase();
    let chars: Vec<char> = secret.chars().collect();
    for window in chars.windows(SECRET_WINDOW) {
        let run: String = window.iter().collect();
        assert!(!text.contains(&run), "{run:?} of a secret is in {text}");
    }
}

/// Fails when `text` holds the key as hex or any run of the passphrase.
fn assert_no_secret(text: &str) {
    assert_no_run_of(text, &hex::encode(KEY));
    assert_no_run_of(text, &hex::encode(OTHER_KEY));
    assert_no_run_of(text, PASSPHRASE.trim());
}

/// A folder of its own for one test's files.
fn test_dir() -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("webhook-key-{}", Uuid::now_v7().simple()));
    std::fs::create_dir_all(&dir).expect("test folder");
    dir
}

/// Writes a Web3 Secret Storage file of `key` under `PASSPHRASE` and returns its path.
fn key_file(dir: &Path, key: &[u8]) -> PathBuf {
    let name = "key.json";
    eth_keystore::encrypt_key(dir, &mut rand::thread_rng(), key, PASSPHRASE, Some(name))
        .expect("write key file");
    dir.join(name)
}

fn file_source(path: PathBuf, passphrase: &str) -> WebhookKeySource {
    WebhookKeySource::KeyFile {
        path,
        passphrase: Secret::new(passphrase.to_owned()),
    }
}

fn plain(key: &str) -> WebhookKeySource {
    WebhookKeySource::PlainKey(Secret::new(key.to_owned()))
}

mod plain_key {
    use super::*;

    #[tokio::test]
    async fn opens_on_each_test_chain_with_or_without_0x_and_in_either_case() {
        let digits = hex::encode(KEY);
        for chain in TEST_CHAINS {
            for text in [digits.clone(), format!("0x{digits}"), digits.to_uppercase()] {
                let opened = open_webhook_secret_key(plain(&text), chain)
                    .await
                    .expect("a plain key opens on a test chain");
                assert_is_key(&opened);
            }
        }
    }

    #[tokio::test]
    async fn is_refused_on_every_chain_that_is_not_a_test_chain() {
        for id in NOT_TEST_CHAINS {
            let chain = ChainId::new(id);
            let error = refused(open_webhook_secret_key(plain(&hex::encode(KEY)), chain).await);
            assert!(
                matches!(error, OpenKeyError::PlainKeyOutsideTestChain(refused) if refused == chain),
                "{error:?}"
            );
            assert!(error.to_string().contains(&id.to_string()), "{error}");
            assert_no_secret(&error_texts(&error));
        }
    }

    #[tokio::test]
    async fn a_key_of_another_length_is_refused() {
        let digits = hex::encode(KEY);
        for (text, bytes) in [
            (digits[..digits.len() - 2].to_owned(), KEY_LEN - 1),
            (format!("{digits}5a"), KEY_LEN + 1),
            (String::new(), 0),
        ] {
            let error = refused(open_webhook_secret_key(plain(&text), ANVIL).await);
            assert!(
                matches!(error, OpenKeyError::WebhookKeyLength { bytes: got } if got == bytes),
                "{error:?}"
            );
            assert_no_secret(&error_texts(&error));
        }
    }

    #[tokio::test]
    async fn text_that_is_not_hex_is_refused_without_quoting_it() {
        let digits = hex::encode(KEY);
        for text in [
            format!("{}g", &digits[..digits.len() - 1]),
            format!("0X{digits}"),
            format!(" {digits}"),
            format!("{digits}\n"),
        ] {
            let error = refused(open_webhook_secret_key(plain(&text), ANVIL).await);
            assert!(
                matches!(error, OpenKeyError::PlainWebhookKeyInvalid),
                "{text:?}: {error:?}"
            );
            assert_no_secret(&error_texts(&error));
        }
    }
}

mod key_file {
    use super::*;

    /// A key file is not limited to test chains, as the signing key's is not.
    #[tokio::test]
    async fn opens_with_its_passphrase_on_any_chain() {
        let dir = test_dir();
        let path = key_file(&dir, &KEY);
        for chain in [ANVIL, ChainId::new(8453)] {
            let opened = open_webhook_secret_key(file_source(path.clone(), PASSPHRASE), chain)
                .await
                .expect("the key file opens");
            assert_is_key(&opened);
        }
        std::fs::remove_dir_all(dir).expect("remove the test folder");
    }

    #[tokio::test]
    async fn a_wrong_or_changed_passphrase_is_refused() {
        let dir = test_dir();
        let path = key_file(&dir, &KEY);
        for passphrase in [
            "wrong passphrase",
            PASSPHRASE.trim(),
            PASSPHRASE.trim_end(),
            "",
        ] {
            let error = refused(
                open_webhook_secret_key(file_source(path.clone(), passphrase), ANVIL).await,
            );
            assert!(
                matches!(&error, OpenKeyError::KeyFileWrongPassphraseOrDamaged { path: named } if *named == path),
                "{passphrase:?}: {error:?}"
            );
            assert_no_secret(&error_texts(&error));
        }
        std::fs::remove_dir_all(dir).expect("remove the test folder");
    }

    #[tokio::test]
    async fn a_missing_file_is_refused_with_its_error_kind() {
        let dir = test_dir();
        let path = dir.join("missing.json");
        let error = refused(open_webhook_secret_key(file_source(path, PASSPHRASE), ANVIL).await);
        assert!(
            matches!(
                error,
                OpenKeyError::KeyFileUnreadable {
                    kind: io::ErrorKind::NotFound,
                    ..
                }
            ),
            "{error:?}"
        );
        std::fs::remove_dir_all(dir).expect("remove the test folder");
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_key_file_is_refused_without_quoting_it() {
        let dir = test_dir();
        let path = dir.join("not-a-key-file.json");
        let content = format!("{{\"secret\": \"{}\"}}", hex::encode(KEY));
        std::fs::write(&path, content).expect("write");
        let error =
            refused(open_webhook_secret_key(file_source(path.clone(), PASSPHRASE), ANVIL).await);
        assert!(
            matches!(&error, OpenKeyError::NotKeyFile { path: named } if *named == path),
            "{error:?}"
        );
        assert_no_secret(&error_texts(&error));
        std::fs::remove_dir_all(dir).expect("remove the test folder");
    }

    #[tokio::test]
    async fn a_key_file_of_another_key_length_is_refused() {
        let dir = test_dir();
        let path = key_file(&dir, &KEY[..KEY_LEN - 1]);
        let error = refused(open_webhook_secret_key(file_source(path, PASSPHRASE), ANVIL).await);
        assert!(
            matches!(error, OpenKeyError::WebhookKeyLength { bytes } if bytes == KEY_LEN - 1),
            "{error:?}"
        );
        assert_no_secret(&error_texts(&error));
        std::fs::remove_dir_all(dir).expect("remove the test folder");
    }

    /// `eth-keystore` 0.5.0 panics on this file. The panic must end as a refusal, which needs
    /// panic unwinding.
    #[tokio::test]
    async fn a_damaged_file_that_panics_the_decoder_is_refused() {
        let dir = test_dir();
        let path = key_file(&dir, &KEY);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
        json["crypto"]["kdfparams"]["dklen"] = SHORT_DKLEN.into();
        std::fs::write(&path, json.to_string()).expect("write");
        let error =
            refused(open_webhook_secret_key(file_source(path.clone(), PASSPHRASE), ANVIL).await);
        assert!(
            matches!(&error, OpenKeyError::KeyFileWrongPassphraseOrDamaged { path: named } if *named == path),
            "{error:?}"
        );
        std::fs::remove_dir_all(dir).expect("remove the test folder");
    }
}

mod kms {
    use super::*;

    async fn open_fake(
        behavior: Behavior,
        key_id: &str,
        ciphertext: &[u8],
        chain: ChainId,
    ) -> (FakeKms, Result<WebhookSecretKey, OpenKeyError>) {
        let fake = FakeKms::start(CIPHERTEXT.to_vec(), behavior).await;
        let source = WebhookKeySource::AwsKms {
            key_id: key_id.to_owned(),
            encrypted_key: ciphertext.to_vec(),
            aws: fake.aws_config(),
        };
        let opened = open_webhook_secret_key(source, chain).await;
        (fake, opened)
    }

    /// The fake decrypts only a request that names its key, its ciphertext, and the symmetric
    /// algorithm, so the key opening shows the request carried all three.
    #[tokio::test]
    async fn the_decrypted_data_key_opens_on_any_chain() {
        for chain in [ANVIL, ChainId::new(8453)] {
            let (_fake, opened) = open_fake(
                Behavior::Decrypts(KEY.to_vec()),
                fake_kms::KEY_ID,
                CIPHERTEXT,
                chain,
            )
            .await;
            assert_is_key(&opened.expect("the KMS data key opens"));
        }
    }

    #[tokio::test]
    async fn an_unknown_key_is_named_in_the_error() {
        let key_id = "alias/honist-unknown";
        let (_fake, opened) =
            open_fake(Behavior::Decrypts(KEY.to_vec()), key_id, CIPHERTEXT, ANVIL).await;
        let error = refused(opened);
        assert!(
            matches!(error, OpenKeyError::KmsDecrypt { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains(key_id), "{error}");
        assert_no_secret(&error_texts(&error));
    }

    #[tokio::test]
    async fn another_ciphertext_is_refused() {
        let (_fake, opened) = open_fake(
            Behavior::Decrypts(KEY.to_vec()),
            fake_kms::KEY_ID,
            b"another ciphertext",
            ANVIL,
        )
        .await;
        let error = refused(opened);
        assert!(
            matches!(error, OpenKeyError::KmsDecrypt { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_data_key_of_another_length_is_refused() {
        for bytes in [KEY_LEN - 1, KEY_LEN + 1, 0] {
            let plaintext = vec![0x5a; bytes];
            let (_fake, opened) = open_fake(
                Behavior::Decrypts(plaintext),
                fake_kms::KEY_ID,
                CIPHERTEXT,
                ANVIL,
            )
            .await;
            let error = refused(opened);
            assert!(
                matches!(error, OpenKeyError::WebhookKeyLength { bytes: got } if got == bytes),
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_answer_without_plaintext_is_refused() {
        let (_fake, opened) = open_fake(
            Behavior::OmitsPlaintext,
            fake_kms::KEY_ID,
            CIPHERTEXT,
            ANVIL,
        )
        .await;
        let error = refused(opened);
        assert!(
            matches!(error, OpenKeyError::KmsNoPlaintext { .. }),
            "{error:?}"
        );
    }

    /// The first KMS call in a process takes longer than the next one, which no time bound
    /// covers, so one healthy opening comes first and the timing starts after it.
    #[tokio::test]
    async fn silence_gives_an_error_within_the_time_bound() {
        let (_warm, warm) = open_fake(
            Behavior::Decrypts(KEY.to_vec()),
            fake_kms::KEY_ID,
            CIPHERTEXT,
            ANVIL,
        )
        .await;
        warm.expect("the KMS data key opens");
        let start = Instant::now();
        let (_fake, opened) = tokio::time::timeout(
            SILENCE_ENDS_WITHIN,
            open_fake(Behavior::NeverAnswers, fake_kms::KEY_ID, CIPHERTEXT, ANVIL),
        )
        .await
        .unwrap_or_else(|_| panic!("no answer within {SILENCE_ENDS_WITHIN:?}"));
        assert!(
            start.elapsed() <= SILENCE_ENDS_WITHIN,
            "took {:?}",
            start.elapsed()
        );
        let error = refused(opened);
        assert!(
            matches!(error, OpenKeyError::KmsDecrypt { .. }),
            "{error:?}"
        );
    }
}

#[test]
fn webhook_key_source_debug_shows_no_secret() {
    let sources = [
        plain(&hex::encode(KEY)),
        file_source(PathBuf::from("key.json"), PASSPHRASE),
    ];
    for source in sources {
        assert_no_secret(&format!("{source:?} {source:#?}"));
    }
}
