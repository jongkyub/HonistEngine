//! `open_order_signer` against `test-vectors/checkout.json`: every key it opens signs through the
//! `OrderSigner` it returns.

mod fake_kms;
mod kms_live;
mod vectors;

use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use alloy_primitives::Address;
use alloy_signer::k256::ecdsa::SigningKey;
use aws_sdk_kms::types::KeySpec;
use honist_checkout::{ChainId, CheckoutDeployment, OrderSigner, SignerMismatch};
use honist_keys::{KeySource, OpenKeyError, Secret, open_order_signer};

use fake_kms::{Behavior, FakeKms};
use vectors::{Vectors, contract_recovers};

const ANVIL_CHAIN_ID: u64 = 31337;
const BASE_SEPOLIA_CHAIN_ID: u64 = 84532;
const BASE_MAINNET_CHAIN_ID: u64 = 8453;
const TEST_CHAIN_IDS: [u64; 2] = [ANVIL_CHAIN_ID, BASE_SEPOLIA_CHAIN_ID];

/// The last chain id of the sweep that refuses a plain key on every id from 0 up to this one but the
/// two test chains. The sweep does not touch the key, so 200,001 refusals take well under a second.
const SWEEP_LAST_CHAIN_ID: u64 = 200_000;

/// Chains a plain key must be refused on, one group to each comment line. A plain key opens on
/// anvil and Base Sepolia only, so every other id is refused, however real or however local. The
/// sweep covers every id up to `SWEEP_LAST_CHAIN_ID`; this list names the chains that matter, and the
/// ids above that, with the exact refusal for each.
const NOT_TEST_CHAIN_IDS: &[u64] = &[
    // Large public chains, where payments are real: Base first, then 13 others.
    BASE_MAINNET_CHAIN_ID,
    1,
    10,
    56,
    137,
    250,
    324,
    5000,
    42_161,
    43_114,
    59_144,
    81_457,
    534_352,
    7_777_777,
    // Public test chains other than Base Sepolia: Sepolia, OP Sepolia, Arbitrum Sepolia.
    11_155_111,
    11_155_420,
    421_614,
    // The default id of local development nodes other than anvil, such as Ganache.
    1337,
    // The ends of the range: zero and the largest id.
    0,
    u64::MAX,
    // Powers of two that a wrong integer width gets wrong: 2^63, 2^32, 2^16.
    1 << 63,
    1 << 32,
    1 << 16,
    // The neighbours of both test chains.
    ANVIL_CHAIN_ID - 1,
    ANVIL_CHAIN_ID + 1,
    BASE_SEPOLIA_CHAIN_ID - 1,
    BASE_SEPOLIA_CHAIN_ID + 1,
    // Ids that equal a test chain in their low 32 bits only.
    (1 << 32) + ANVIL_CHAIN_ID,
    (1 << 32) + BASE_SEPOLIA_CHAIN_ID,
    // Ids equal to a test chain in the low 16 bits only: 0x17A69 and 0x24A34 against 0x7A69, 0x14A34.
    96_873,
    150_068,
];

/// Anvil's second development key, a key other than the vector key.
const OTHER_KEY: [u8; 32] =
    alloy_primitives::hex!("59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d");

/// The length a passphrase must exceed for `cut to 128 bytes` to change it.
const CUT_LIMIT_BYTES: usize = 128;

/// The passphrase of `scrypt.json`: 80 bytes, with upper case, two spaces at the start, a tab, a
/// no-break space (U+00A0), letters outside ASCII, and two spaces and a newline at the end.
const SCRYPT_PASSPHRASE: &str =
    "  Correct Hörse Battery\tStaple 스테이플\u{a0}Über Straße Ångström 안녕  \n";

/// The passphrase of `pbkdf2.json`: 155 bytes, more than `CUT_LIMIT_BYTES`, with the same kinds of
/// character as `SCRYPT_PASSPHRASE`, and two spaces at the end with no newline after them.
const PBKDF2_PASSPHRASE: &str = "  Zażółć Gęślą Jaźń\tΩmega Δelta\u{a0}Привет Мир \
日本語のパスフレーズ Ünïcödé Straße Ångström 안녕하세요 Hello World  ";

/// The passphrase of `pbkdf2-tab.json`: 65 bytes, with the same kinds of character as
/// `SCRYPT_PASSPHRASE`, and a tab at the end. The other two passphrases end in a space or a newline,
/// so only this one changes when the engine strips trailing tabs.
const PBKDF2_TAB_PASSPHRASE: &str =
    "  Correct Hörse Battery\tStaple\u{a0}Über Straße Ångström 안녕\t";

/// The passphrase of every file in `key_files/`.
const PASSPHRASES: [&str; 3] = [SCRYPT_PASSPHRASE, PBKDF2_PASSPHRASE, PBKDF2_TAB_PASSPHRASE];

type PassphraseEdit = fn(&str) -> String;

/// Edits of a passphrase that the engine must not make before it derives the key: each one turns
/// at least one of `PASSPHRASES` into another string, which no longer opens the file of that
/// passphrase. The three passphrases end differently, so an edit that strips the end of a
/// passphrase changes only the passphrases that end in what it strips.
const PASSPHRASE_EDITS: [(&str, PassphraseEdit); 15] = [
    ("trailing spaces stripped", |p| {
        p.trim_end_matches(' ').to_owned()
    }),
    ("trailing tabs stripped", |p| {
        p.trim_end_matches('\t').to_owned()
    }),
    ("cut to 128 bytes", |p| cut_to_bytes(p, CUT_LIMIT_BYTES)),
    ("trailing newline stripped", |p| {
        p.trim_end_matches('\n').to_owned()
    }),
    ("tab turned into a space", |p| p.replace('\t', " ")),
    ("newline turned into a space", |p| p.replace('\n', " ")),
    ("no-break space turned into a space", |p| {
        p.replace('\u{a0}', " ")
    }),
    ("any whitespace turned into a space", |p| {
        p.chars()
            .map(|c| if c.is_whitespace() { ' ' } else { c })
            .collect()
    }),
    ("cut to 64 bytes", |p| cut_to_bytes(p, 64)),
    ("cut to 40 characters", |p| p.chars().take(40).collect()),
    ("cut to 36 characters", |p| p.chars().take(36).collect()),
    ("trimmed", |p| p.trim().to_owned()),
    ("lowercased", str::to_lowercase),
    ("stripped of non-ASCII", |p| {
        p.chars().filter(char::is_ascii).collect()
    }),
    ("stripped of spaces", |p| p.replace(' ', "")),
];

/// The shortest run of a secret that error and `Debug` text must not hold.
const SECRET_WINDOW: usize = 8;

/// `KMS_CALL_TIMEOUT` is 5 s (`docs/requirements.md`, appendix, "Signing key"). A KMS answer this
/// late is inside it and must be used, so a time bound of 4.5 s or less fails the test.
const SLOW_KMS_ANSWER: Duration = Duration::from_millis(4_500);

/// 5 s plus 0.5 s for this test's own scheduling: a KMS call that gets no answer must end by then,
/// so a time bound of 5.5 s or more fails the test.
const SILENCE_ENDS_WITHIN: Duration = Duration::from_millis(5_500);

fn deployment_on(vectors: &Vectors, chain_id: u64) -> CheckoutDeployment {
    CheckoutDeployment {
        chain_id: ChainId::new(chain_id),
        ..vectors.deployment(vectors.signer_address())
    }
}

fn other_key_address() -> Address {
    Address::from_private_key(&SigningKey::from_slice(&OTHER_KEY).expect("other key"))
}

fn refused(result: Result<OrderSigner, OpenKeyError>) -> OpenKeyError {
    match result {
        Ok(signer) => panic!("opened a signer for {}", signer.deployment().signer),
        Err(error) => error,
    }
}

/// Checks that the signer gives a retire signature the contract accepts for the deployment's
/// signer. For a deployment other than the vector one, whose digests the vectors do not hold.
async fn assert_signs_retire(signer: &OrderSigner) {
    let deployment = signer.deployment();
    let signature = signer.sign_retire().await.expect("retire signed");
    assert_eq!(
        contract_recovers(&signature, deployment.retire_digest()),
        Some(deployment.signer)
    );
}

/// The error's text, its `Debug` form, its pretty `Debug` form (`{:#?}`), and the same three texts
/// of every error under it.
fn error_texts(error: &OpenKeyError) -> String {
    let mut texts = vec![
        error.to_string(),
        format!("{error:?}"),
        format!("{error:#?}"),
    ];
    let mut source = error.source();
    while let Some(inner) = source {
        texts.push(inner.to_string());
        texts.push(format!("{inner:?}"));
        texts.push(format!("{inner:#?}"));
        source = inner.source();
    }
    texts.join("\n")
}

/// Fails when `text` holds any `SECRET_WINDOW` characters in a row of `secret`, in any letter case.
/// `what` names the secret in the failure message.
fn assert_no_run_of(text: &str, secret: &str, what: &str) {
    let text = text.to_lowercase();
    let secret: Vec<char> = secret.to_lowercase().chars().collect();
    for window in secret.windows(SECRET_WINDOW) {
        let window: String = window.iter().collect();
        assert!(
            !text.contains(&window),
            "{text:?} contains {window:?} of {what}"
        );
    }
}

/// Fails when `text` holds any `SECRET_WINDOW` characters in a row of the vector private key or
/// of any key file passphrase, in any letter case.
fn assert_no_secret(vectors: &Vectors, text: &str) {
    assert_no_run_of(text, &vectors.signer.private_key, "the vector private key");
    for passphrase in PASSPHRASES {
        assert_no_run_of(text, passphrase, "a key file passphrase");
    }
}

/// The fewest bytes of a file that error text must not hold in a row. Four bytes are eight hex
/// digits, as many characters as `SECRET_WINDOW`.
const BYTE_RUN: usize = 4;

/// True when `text` holds `BYTE_RUN` bytes in a row of `bytes`, written as hex digits (in either
/// letter case, with or without a `0x` before each byte) or as decimal numbers (with or without
/// leading zeros up to three digits), and separated by anything or by nothing: the check reads
/// only the hex digits, or only the decimal digits, of `text`.
fn holds_byte_run(text: &str, bytes: &[u8]) -> bool {
    let hex_digits: String = text
        .to_lowercase()
        .replace("0x", "")
        .chars()
        .filter(char::is_ascii_hexdigit)
        .collect();
    let decimal_digits: String = text.chars().filter(char::is_ascii_digit).collect();
    bytes.windows(BYTE_RUN).any(|run| {
        let hex: String = run.iter().map(|byte| format!("{byte:02x}")).collect();
        let decimal: String = run.iter().map(u8::to_string).collect();
        let padded: String = run.iter().map(|byte| format!("{byte:03}")).collect();
        hex_digits.contains(&hex)
            || decimal_digits.contains(&decimal)
            || decimal_digits.contains(&padded)
    })
}

/// Fails when `text` holds `BYTE_RUN` bytes in a row of the file `bytes`, as hex or as decimal.
fn assert_no_byte_run(text: &str, bytes: &[u8]) {
    assert!(
        !holds_byte_run(text, bytes),
        "{text:?} holds {BYTE_RUN} bytes in a row of the key file"
    );
}

/// A string value of a key file, with the name of the field that holds it.
struct FileValue {
    field: String,
    text: String,
}

/// The field of a key file that `SignerMismatch` names by design, as the key's address.
const ADDRESS_FIELD: &str = "address";

/// Adds every string value in `json` to `values`, nested ones included, each with the name of its
/// field; a string that is the whole file has the field name "".
fn collect_string_values(field: &str, json: &serde_json::Value, values: &mut Vec<FileValue>) {
    match json {
        serde_json::Value::String(text) => values.push(FileValue {
            field: field.to_owned(),
            text: text.clone(),
        }),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_string_values(field, item, values);
            }
        }
        serde_json::Value::Object(fields) => {
            for (name, value) in fields {
                collect_string_values(name, value, values);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

/// Every string value in the JSON file at `path`.
fn file_values(path: &Path) -> Vec<FileValue> {
    let text = std::fs::read_to_string(path).expect("read key file");
    let json = serde_json::from_str(&text).expect("key file is JSON");
    let mut values = Vec::new();
    collect_string_values("", &json, &mut values);
    values
}

/// Fails when the texts of `error` hold any `SECRET_WINDOW` characters in a row of any of `values`,
/// in any letter case. The `address` field is left out for `SignerMismatch` and for no other
/// error, since that error's text names the key's address by design.
fn assert_no_file_value(error: &OpenKeyError, values: &[FileValue]) {
    let texts = error_texts(error);
    let names_address = matches!(error, OpenKeyError::SignerMismatch(_));
    for value in values {
        if names_address && value.field == ADDRESS_FIELD {
            continue;
        }
        let what = format!("the key file's {:?} value", value.field);
        assert_no_run_of(&texts, &value.text, &what);
    }
}

/// Checks that `error` is a `SignerMismatch` that holds, and whose text names, both the address of
/// the key and the deployment's signer.
fn assert_signer_mismatch(error: &OpenKeyError, key_address: Address, deployment_signer: Address) {
    let expected = SignerMismatch {
        deployment_signer,
        key_address,
    };
    assert!(
        matches!(error, OpenKeyError::SignerMismatch(mismatch) if *mismatch == expected),
        "{error:?}"
    );
    let text = error.to_string();
    assert!(text.contains(&key_address.to_string()), "{text}");
    assert!(text.contains(&deployment_signer.to_string()), "{text}");
}

/// The longest start of `text` that is at most `limit` bytes and ends between two characters.
fn cut_to_bytes(text: &str, limit: usize) -> String {
    text.char_indices()
        .take_while(|(start, c)| start + c.len_utf8() <= limit)
        .map(|(_, c)| c)
        .collect()
}

mod key_file {
    use super::*;

    /// A key file in `key_files/` and the passphrase it opens under.
    struct Fixture {
        name: &'static str,
        passphrase: &'static str,
    }

    /// Written by a Go program with `golang.org/x/crypto` 0.46.0 (scrypt, pbkdf2, legacy
    /// Keccak-256) and the Go standard library's AES-128-CTR, not by alloy: the vector key, with
    /// scrypt n 1024, r 8, p 1 for `scrypt.json`, and pbkdf2-hmac-sha256 with c 1024 for the
    /// other two.
    const FIXTURES: [Fixture; 3] = [
        Fixture {
            name: "scrypt.json",
            passphrase: SCRYPT_PASSPHRASE,
        },
        Fixture {
            name: "pbkdf2.json",
            passphrase: PBKDF2_PASSPHRASE,
        },
        Fixture {
            name: "pbkdf2-tab.json",
            passphrase: PBKDF2_TAB_PASSPHRASE,
        },
    ];

    /// The path of a key file, relative to the package root, which is the directory `cargo test`
    /// runs the tests in. The error texts below name it, so it is the same on every machine.
    const FIXTURES_DIR: &str = "tests/signing_key/key_files";

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/signing_key/key_files")
            .join(name)
    }

    /// An empty directory of its own for one test, named `name`.
    fn test_dir(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).expect("remove the last run's directory");
        }
        std::fs::create_dir_all(&dir).expect("create directory");
        dir
    }

    /// Writes `bytes` as `key.json` in a directory of its own named `name`.
    fn write_bytes(name: &str, bytes: &[u8]) -> PathBuf {
        let path = test_dir(name).join("key.json");
        std::fs::write(&path, bytes).expect("write key file");
        path
    }

    /// Writes `text` as `key.json` in a directory of its own named `name`.
    fn write_file(name: &str, text: &str) -> PathBuf {
        write_bytes(name, text.as_bytes())
    }

    /// The scrypt fixture with `edit` applied to its JSON.
    fn edited_fixture(name: &str, edit: impl FnOnce(&mut serde_json::Value)) -> PathBuf {
        let text = std::fs::read_to_string(fixture("scrypt.json")).expect("read fixture");
        let mut json: serde_json::Value = serde_json::from_str(&text).expect("fixture is JSON");
        edit(&mut json);
        write_file(name, &json.to_string())
    }

    async fn open(
        path: PathBuf,
        passphrase: &str,
        deployment: CheckoutDeployment,
    ) -> Result<OrderSigner, OpenKeyError> {
        let passphrase = Secret::new(passphrase.to_owned());
        open_order_signer(KeySource::KeyFile { path, passphrase }, deployment).await
    }

    /// Opens `path` with the right passphrase for the vector deployment, expects a refusal, and
    /// checks that no error text holds a secret or a string value of the key file, which `values`
    /// lists.
    async fn refused_without_secret(
        vectors: &Vectors,
        path: PathBuf,
        values: &[FileValue],
    ) -> OpenKeyError {
        let deployment = vectors.deployment(vectors.signer_address());
        let error = refused(open(path, SCRYPT_PASSPHRASE, deployment).await);
        assert_no_secret(vectors, &error_texts(&error));
        assert_no_file_value(&error, values);
        error
    }

    /// `refused_without_secret` for a key file that is JSON, whose own string values it lists.
    async fn refused_without_json_values(vectors: &Vectors, path: PathBuf) -> OpenKeyError {
        let values = file_values(&path);
        refused_without_secret(vectors, path, &values).await
    }

    #[tokio::test]
    async fn files_from_another_tool_sign_exactly_the_vector_signatures() {
        let vectors = Vectors::load();
        for Fixture { name, passphrase } in FIXTURES {
            let deployment = vectors.deployment(vectors.signer_address());
            let signer = open(fixture(name), passphrase, deployment)
                .await
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(
                vectors.sign_all(&signer).await,
                vectors.expected_signatures(),
                "{name}"
            );
        }
    }

    /// The key file is the fallback for real payments, so it opens for Base mainnet.
    #[tokio::test]
    async fn opens_for_a_base_mainnet_deployment() {
        let vectors = Vectors::load();
        let deployment = deployment_on(&vectors, BASE_MAINNET_CHAIN_ID);
        let signer = open(fixture("scrypt.json"), SCRYPT_PASSPHRASE, deployment)
            .await
            .expect("key file opens");
        assert_signs_retire(&signer).await;
    }

    #[tokio::test]
    async fn a_key_other_than_the_deployment_signer_gives_no_signer() {
        let vectors = Vectors::load();
        let deployment = vectors.deployment(other_key_address());
        for Fixture { name, passphrase } in FIXTURES {
            let error = refused(open(fixture(name), passphrase, deployment).await);
            assert_signer_mismatch(&error, vectors.signer_address(), other_key_address());
            assert_no_secret(&vectors, &error_texts(&error));
            assert_no_file_value(&error, &file_values(&fixture(name)));
        }
    }

    /// The deployment's signer is the zero address, which no key has.
    #[tokio::test]
    async fn a_deployment_with_the_zero_address_as_signer_gives_no_signer() {
        let vectors = Vectors::load();
        let deployment = vectors.deployment(Address::ZERO);
        for Fixture { name, passphrase } in FIXTURES {
            let error = refused(open(fixture(name), passphrase, deployment).await);
            assert_signer_mismatch(&error, vectors.signer_address(), Address::ZERO);
            assert_no_secret(&vectors, &error_texts(&error));
        }
    }

    #[tokio::test]
    async fn wrong_passphrase_gives_no_signer() {
        let vectors = Vectors::load();
        let deployment = vectors.deployment(vectors.signer_address());
        for Fixture { name, .. } in FIXTURES {
            let error = refused(open(fixture(name), "Correct Hörse Battery", deployment).await);
            assert!(
                matches!(error, OpenKeyError::KeyFileWrongPassphraseOrDamaged { .. }),
                "{name}: {error:?}"
            );
            assert_no_secret(&vectors, &error_texts(&error));
            assert_no_file_value(&error, &file_values(&fixture(name)));
        }
    }

    /// Checks the `to_string()` text, the `Debug` text, the pretty `Debug` text (`{:#?}`), and the
    /// missing `source()` of `error`.
    fn assert_exact_texts(error: &OpenKeyError, to_string: &str, debug: &str, pretty: &str) {
        assert_eq!(error.to_string(), to_string);
        assert_eq!(format!("{error:?}"), debug);
        assert_eq!(format!("{error:#?}"), pretty);
        assert!(error.source().is_none(), "{:?}", error.source());
    }

    /// Opens the key file at `path` under `passphrase` for the vector deployment and returns the
    /// refusal.
    async fn refused_at(vectors: &Vectors, path: PathBuf, passphrase: &str) -> OpenKeyError {
        let deployment = vectors.deployment(vectors.signer_address());
        refused(open(path, passphrase, deployment).await)
    }

    /// Each of the three errors a key file gives, for a path relative to the package root, has
    /// exactly this text and holds nothing but its path (and, for a file that is not there, the
    /// kind of the OS error): an error that adds anything read from the file, or any other text,
    /// fails here.
    #[tokio::test]
    async fn key_file_errors_have_exactly_this_text() {
        let vectors = Vectors::load();

        let missing = format!("{FIXTURES_DIR}/missing.json");
        let error = refused_at(&vectors, missing.clone().into(), SCRYPT_PASSPHRASE).await;
        assert_exact_texts(
            &error,
            &format!("cannot read key file {missing}: entity not found"),
            &format!("KeyFileUnreadable {{ path: {missing:?}, kind: NotFound }}"),
            &format!("KeyFileUnreadable {{\n    path: {missing:?},\n    kind: NotFound,\n}}"),
        );

        // A file that holds TOML, not JSON, is not a key file.
        let error = refused_at(&vectors, "Cargo.toml".into(), SCRYPT_PASSPHRASE).await;
        assert_exact_texts(
            &error,
            "Cargo.toml is not a Web3 Secret Storage key file",
            "NotKeyFile { path: \"Cargo.toml\" }",
            "NotKeyFile {\n    path: \"Cargo.toml\",\n}",
        );

        let scrypt = format!("{FIXTURES_DIR}/scrypt.json");
        let error = refused_at(&vectors, scrypt.clone().into(), "Correct Hörse Battery").await;
        assert_exact_texts(
            &error,
            &format!("the passphrase is wrong or key file {scrypt} is damaged"),
            &format!("KeyFileWrongPassphraseOrDamaged {{ path: {scrypt:?} }}"),
            &format!("KeyFileWrongPassphraseOrDamaged {{\n    path: {scrypt:?},\n}}"),
        );
    }

    /// The error for a file the decoder panics on holds the same text as the error for a wrong
    /// passphrase, which the engine builds in another place.
    #[tokio::test]
    async fn the_error_for_a_file_that_panics_the_decoder_has_exactly_this_text() {
        let vectors = Vectors::load();
        let path = edited_fixture("key-file-dklen-16-text", |json| {
            json["crypto"]["kdfparams"]["dklen"] = 16.into();
        });
        let shown = path.display();
        let error = refused_at(&vectors, path.clone(), SCRYPT_PASSPHRASE).await;
        assert_exact_texts(
            &error,
            &format!("the passphrase is wrong or key file {shown} is damaged"),
            &format!("KeyFileWrongPassphraseOrDamaged {{ path: {path:?} }}"),
            &format!("KeyFileWrongPassphraseOrDamaged {{\n    path: {path:?},\n}}"),
        );
    }

    /// 32 bytes that are not UTF-8: the first, 0xFF, starts no UTF-8 character. Every byte is 0x80
    /// or more, so each is two hex digits and three decimal digits, and all 32 differ, so a run of
    /// them is one run of the file and no other.
    const NOT_UTF8_KEY_FILE: [u8; 32] = [
        0xFF, 0xA7, 0x91, 0xD4, 0xB8, 0x83, 0xE2, 0x9C, 0xC6, 0xF1, 0x8A, 0xBD, 0xA3, 0xE9, 0x95,
        0xCD, 0xB1, 0x87, 0xFA, 0xD8, 0x9E, 0xC4, 0xA9, 0xEB, 0x82, 0xF6, 0xBF, 0xD1, 0x9A, 0xC8,
        0xAE, 0xE7,
    ];

    /// A key file of raw bytes that are not UTF-8 gives the error of any other file that is no key
    /// file, `NotKeyFile`, with its path and nothing of the file: no text of the error holds a run
    /// of the file's bytes, as hex or as decimal numbers. `eth-keystore` fails here on reading the
    /// file as text, before it parses any JSON.
    #[tokio::test]
    async fn a_key_file_that_is_not_utf8_has_exactly_this_error() {
        let vectors = Vectors::load();
        assert!(String::from_utf8(NOT_UTF8_KEY_FILE.to_vec()).is_err());
        let path = write_bytes("key-file-not-utf8", &NOT_UTF8_KEY_FILE);
        let shown = path.display();
        let error = refused_at(&vectors, path.clone(), SCRYPT_PASSPHRASE).await;
        assert_exact_texts(
            &error,
            &format!("{shown} is not a Web3 Secret Storage key file"),
            &format!("NotKeyFile {{ path: {path:?} }}"),
            &format!("NotKeyFile {{\n    path: {path:?},\n}}"),
        );
        let texts = error_texts(&error);
        assert_no_byte_run(&texts, &NOT_UTF8_KEY_FILE);
        assert_no_secret(&vectors, &texts);
    }

    /// `holds_byte_run` finds a run of exactly `BYTE_RUN` bytes of the file, at its start, in its
    /// middle, and at its end, in each way an error text could write it, and finds none of
    /// `BYTE_RUN - 1` bytes.
    #[test]
    fn the_byte_run_check_sees_a_run_of_the_file_as_hex_or_as_decimal() {
        let bytes = NOT_UTF8_KEY_FILE;
        let starts = [0, 13, bytes.len() - BYTE_RUN];
        for start in starts {
            let run = &bytes[start..start + BYTE_RUN];
            let hex: String = run.iter().map(|byte| format!("{byte:02x}")).collect();
            let decimals: Vec<String> = run.iter().map(u8::to_string).collect();
            let texts = [
                format!("path {hex}"),
                format!("path {}", hex.to_uppercase()),
                format!(
                    "path 0x{}",
                    run.iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<Vec<_>>()
                        .join("0x")
                ),
                format!("path {run:x?}"),
                format!("path {run:?}"),
                format!("path {}", decimals.join(" ")),
                format!("path {}", decimals.join(",")),
                format!("path {}", decimals.join("")),
            ];
            for text in texts {
                assert!(holds_byte_run(&text, &bytes), "start {start}: {text}");
            }
            let short = &run[..BYTE_RUN - 1];
            let short_hex: String = short.iter().map(|byte| format!("{byte:02x}")).collect();
            for text in [short_hex, format!("{short:?}")] {
                assert!(!holds_byte_run(&text, &bytes), "start {start}: {text}");
            }
        }
        assert!(!holds_byte_run(
            "path a Web3 Secret Storage key file",
            &bytes
        ));
    }

    #[tokio::test]
    async fn missing_file_gives_no_signer() {
        let vectors = Vectors::load();
        let path = test_dir("key-file-missing").join("key.json");
        // A missing file holds no string value, so only the secrets are checked.
        let error = refused_without_secret(&vectors, path, &[]).await;
        assert!(
            matches!(
                error,
                OpenKeyError::KeyFileUnreadable {
                    kind: std::io::ErrorKind::NotFound,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn file_cut_in_half_gives_no_signer() {
        let vectors = Vectors::load();
        let text = std::fs::read_to_string(fixture("scrypt.json")).expect("read fixture");
        let path = write_file("key-file-cut", &text[..text.len() / 2]);
        // The cut file is no JSON, but it starts the fixture's text, so each of its strings is the
        // start of a string value of the fixture.
        let values = file_values(&fixture("scrypt.json"));
        let error = refused_without_secret(&vectors, path, &values).await;
        assert!(
            matches!(error, OpenKeyError::NotKeyFile { .. }),
            "{error:?}"
        );
    }

    /// `eth-keystore` 0.5.0 panics on each of these files: `key[16..32]` for a derived key shorter
    /// than 32 bytes, and `iv[..16]` for an `iv` shorter than 16 bytes once the MAC matches.
    #[tokio::test]
    async fn files_that_panic_the_decoder_give_an_error() {
        let vectors = Vectors::load();
        let files = [
            edited_fixture("key-file-dklen-16", |json| {
                json["crypto"]["kdfparams"]["dklen"] = 16.into();
            }),
            edited_fixture("key-file-dklen-31", |json| {
                json["crypto"]["kdfparams"]["dklen"] = 31.into();
            }),
            edited_fixture("key-file-iv-15-bytes", |json| {
                json["crypto"]["cipherparams"]["iv"] = "000102030405060708090a0b0c0d0e".into();
            }),
            edited_fixture("key-file-iv-empty", |json| {
                json["crypto"]["cipherparams"]["iv"] = "".into();
            }),
        ];
        for path in files {
            let error = refused_without_json_values(&vectors, path.clone()).await;
            assert!(
                matches!(error, OpenKeyError::KeyFileWrongPassphraseOrDamaged { .. }),
                "{}: {error:?}",
                path.display()
            );
        }
    }

    /// A JSON parse error quotes the value it could not read, so each of these files would put a
    /// secret into the error text if the text kept it.
    #[tokio::test]
    async fn files_that_hold_a_secret_give_no_secret_in_the_error() {
        let vectors = Vectors::load();
        let key = vectors.signer.private_key.clone();
        let files = [
            write_file("key-file-is-key", &serde_json::json!(key).to_string()),
            write_file(
                "key-file-crypto-is-key",
                &serde_json::json!({ "crypto": key, "version": 3 }).to_string(),
            ),
            edited_fixture("key-file-kdf-is-key", |json| {
                json["crypto"]["kdf"] = key.as_str().into();
            }),
            edited_fixture("key-file-version-is-passphrase", |json| {
                json["version"] = SCRYPT_PASSPHRASE.into();
            }),
            edited_fixture("key-file-kdf-is-passphrase", |json| {
                json["crypto"]["kdf"] = SCRYPT_PASSPHRASE.into();
            }),
        ];
        for path in files {
            let error = refused_without_json_values(&vectors, path.clone()).await;
            assert!(
                matches!(error, OpenKeyError::NotKeyFile { .. }),
                "{}: {error:?}",
                path.display()
            );
        }
    }
}

mod plain_key {
    use super::*;

    async fn open(key: &str, deployment: CheckoutDeployment) -> Result<OrderSigner, OpenKeyError> {
        open_order_signer(KeySource::PlainKey(Secret::new(key.to_owned())), deployment).await
    }

    #[tokio::test]
    async fn signs_exactly_the_vector_signatures_on_base_sepolia() {
        let vectors = Vectors::load();
        let deployment = deployment_on(&vectors, BASE_SEPOLIA_CHAIN_ID);
        let signer = open(&vectors.signer.private_key, deployment)
            .await
            .expect("plain key opens on Base Sepolia");
        assert_eq!(
            vectors.sign_all(&signer).await,
            vectors.expected_signatures()
        );
    }

    #[tokio::test]
    async fn opens_on_anvil() {
        let vectors = Vectors::load();
        let deployment = deployment_on(&vectors, ANVIL_CHAIN_ID);
        let signer = open(&vectors.signer.private_key, deployment)
            .await
            .expect("plain key opens on anvil");
        assert_signs_retire(&signer).await;
    }

    /// For each bit `b` from 0 to 63: `1 << b`, `(1 << b) - 1`, `(1 << b) + 1`, and `1 << b` plus
    /// each test chain, which a check that compares only the low `b` bits of the id takes for that
    /// test chain. Every one fits in 64 bits, since the largest, 2^63 + 84,532, is below 2^64.
    /// The test chains are left out.
    fn bit_pattern_chain_ids() -> Vec<u64> {
        let mut ids = Vec::new();
        for bit in 0..u64::BITS {
            let power = 1_u64 << bit;
            ids.extend([power - 1, power, power + 1]);
            ids.extend(TEST_CHAIN_IDS.map(|test_chain| power + test_chain));
        }
        ids.retain(|id| !TEST_CHAIN_IDS.contains(id));
        ids
    }

    /// A plain key is refused on every id from 0 to `SWEEP_LAST_CHAIN_ID` but the test chains, and
    /// on every id of `bit_pattern_chain_ids`. The refusal comes before the key is read, so the
    /// sweep takes well under a second. The test compares the chain id the error holds for every
    /// id, which costs nothing, and checks the error's text for none, since writing 200,000 texts
    /// is what would be slow. The test of `NOT_TEST_CHAIN_IDS` checks the text.
    #[tokio::test]
    async fn refused_for_a_deployment_on_every_chain_id_of_a_sweep() {
        let vectors = Vectors::load();
        let deployment = vectors.deployment(vectors.signer_address());
        let key = &vectors.signer.private_key;
        let range = (0..=SWEEP_LAST_CHAIN_ID).filter(|id| !TEST_CHAIN_IDS.contains(id));
        for chain_id in range.chain(bit_pattern_chain_ids()) {
            let on_chain = CheckoutDeployment {
                chain_id: ChainId::new(chain_id),
                ..deployment
            };
            let error = refused(open(key, on_chain).await);
            assert!(
                matches!(error, OpenKeyError::PlainKeyOutsideTestChain(refused) if refused == ChainId::new(chain_id)),
                "chain {chain_id}: {error:?}"
            );
        }
    }

    /// The sweep holds the ids a check that compares too few bits gets wrong, and none of the
    /// test chains.
    #[test]
    fn the_sweep_holds_the_ids_it_is_for() {
        let ids = bit_pattern_chain_ids();
        let held = |id: u64| ids.contains(&id);
        assert!(held(1 << 63));
        assert!(held((1 << 63) - 1));
        assert!(held((1 << 63) + 1));
        assert!(held((1 << 63) + ANVIL_CHAIN_ID));
        assert!(held((1 << 63) + BASE_SEPOLIA_CHAIN_ID));
        assert!(held((1 << 40) + ANVIL_CHAIN_ID));
        assert!(held((1 << 17) + BASE_SEPOLIA_CHAIN_ID));
        assert!(held(0));
        for test_chain in TEST_CHAIN_IDS {
            assert!(!held(test_chain));
        }
        assert!(ids.iter().all(|id| !TEST_CHAIN_IDS.contains(id)));
    }

    /// Base mainnet (8453) is the first of these chains.
    #[tokio::test]
    async fn refused_for_a_deployment_on_every_other_chain_with_the_chain_id_named() {
        let vectors = Vectors::load();
        for &chain_id in NOT_TEST_CHAIN_IDS {
            let deployment = deployment_on(&vectors, chain_id);
            let error = refused(open(&vectors.signer.private_key, deployment).await);
            assert!(
                matches!(error, OpenKeyError::PlainKeyOutsideTestChain(refused) if refused == ChainId::new(chain_id)),
                "chain {chain_id}: {error:?}"
            );
            assert!(error.to_string().contains(&chain_id.to_string()), "{error}");
            assert_no_secret(&vectors, &error_texts(&error));
        }
    }

    #[tokio::test]
    async fn a_key_other_than_the_deployment_signer_gives_no_signer() {
        let vectors = Vectors::load();
        for chain_id in [ANVIL_CHAIN_ID, BASE_SEPOLIA_CHAIN_ID] {
            let deployment = CheckoutDeployment {
                signer: other_key_address(),
                ..deployment_on(&vectors, chain_id)
            };
            let error = refused(open(&vectors.signer.private_key, deployment).await);
            assert_signer_mismatch(&error, vectors.signer_address(), other_key_address());
            assert_no_secret(&vectors, &error_texts(&error));
        }
    }

    /// The deployment's signer is the zero address, which no key has.
    #[tokio::test]
    async fn a_deployment_with_the_zero_address_as_signer_gives_no_signer() {
        let vectors = Vectors::load();
        for chain_id in TEST_CHAIN_IDS {
            let deployment = CheckoutDeployment {
                signer: Address::ZERO,
                ..deployment_on(&vectors, chain_id)
            };
            let error = refused(open(&vectors.signer.private_key, deployment).await);
            assert_signer_mismatch(&error, vectors.signer_address(), Address::ZERO);
            assert_no_secret(&vectors, &error_texts(&error));
        }
    }

    #[tokio::test]
    async fn a_key_that_is_not_hex_gives_no_signer() {
        let vectors = Vectors::load();
        // The vector key with its last digit made a non-hex letter.
        let mut damaged = vectors.signer.private_key.clone();
        damaged.replace_range(damaged.len() - 1.., "z");
        let deployment = deployment_on(&vectors, ANVIL_CHAIN_ID);
        let error = refused(open(&damaged, deployment).await);
        assert!(matches!(error, OpenKeyError::PlainKeyInvalid), "{error:?}");
        assert_no_secret(&vectors, &error_texts(&error));
    }
}

#[test]
fn key_source_debug_shows_no_secret() {
    let vectors = Vectors::load();
    let plain = KeySource::PlainKey(Secret::new(vectors.signer.private_key.clone()));
    let files = PASSPHRASES.map(|passphrase| KeySource::KeyFile {
        path: "key.json".into(),
        passphrase: Secret::new(passphrase.to_owned()),
    });
    for source in files.into_iter().chain([plain]) {
        assert_no_secret(&vectors, &format!("{source:?}"));
        assert_no_secret(&vectors, &format!("{source:#?}"));
    }
}

#[test]
fn every_edit_of_the_key_file_passphrases_changes_one() {
    for (name, edit) in PASSPHRASE_EDITS {
        assert!(PASSPHRASES.iter().any(|p| edit(p) != *p), "{name}");
    }
}

/// What each passphrase must have for the edits above to change it, since a fixture that loses it
/// would let one wrong version of the engine through.
#[test]
fn the_key_file_passphrases_end_and_begin_as_documented() {
    for passphrase in PASSPHRASES {
        assert!(passphrase.starts_with("  "), "{passphrase:?}");
        assert!(passphrase.chars().any(char::is_uppercase), "{passphrase:?}");
        assert!(passphrase.contains('\t'), "{passphrase:?}");
        assert!(passphrase.contains('\u{a0}'), "{passphrase:?}");
        assert!(
            passphrase
                .chars()
                .any(|c| c.is_alphabetic() && !c.is_ascii()),
            "{passphrase:?}"
        );
    }
    assert!(SCRYPT_PASSPHRASE.ends_with("  \n"));
    assert!(PBKDF2_PASSPHRASE.ends_with("  "));
    assert!(PBKDF2_PASSPHRASE.len() > CUT_LIMIT_BYTES);
    assert!(PBKDF2_TAB_PASSPHRASE.ends_with('\t'));
}

mod kms {
    use super::*;

    fn vector_key(vectors: &Vectors) -> SigningKey {
        SigningKey::from_slice(vectors.private_key_bytes().as_slice()).expect("vector key")
    }

    /// Starts a fake KMS that serves the vector key and opens `key_id` on it for `deployment`.
    async fn open_fake_for(
        vectors: &Vectors,
        behavior: Behavior,
        key_id: &str,
        deployment: CheckoutDeployment,
    ) -> (FakeKms, Result<OrderSigner, OpenKeyError>) {
        let fake = FakeKms::start(vector_key(vectors), behavior).await;
        let source = KeySource::AwsKms {
            key_id: key_id.to_owned(),
            aws: fake.aws_config(),
        };
        let opened = open_order_signer(source, deployment).await;
        (fake, opened)
    }

    /// `open_fake_for` the vector deployment.
    async fn open_fake_key(
        vectors: &Vectors,
        behavior: Behavior,
        key_id: &str,
    ) -> (FakeKms, Result<OrderSigner, OpenKeyError>) {
        let deployment = vectors.deployment(vectors.signer_address());
        open_fake_for(vectors, behavior, key_id, deployment).await
    }

    async fn open_fake(
        vectors: &Vectors,
        behavior: Behavior,
    ) -> (FakeKms, Result<OrderSigner, OpenKeyError>) {
        open_fake_key(vectors, behavior, fake_kms::KEY_ID).await
    }

    async fn fake_signer(vectors: &Vectors, behavior: Behavior) -> (FakeKms, OrderSigner) {
        let (fake, opened) = open_fake(vectors, behavior).await;
        (fake, opened.expect("fake KMS key opens"))
    }

    #[tokio::test]
    async fn signatures_recover_to_the_vector_signer_with_low_s() {
        let vectors = Vectors::load();
        for behavior in [Behavior::Signs, Behavior::SignsHighS] {
            let (_fake, signer) = fake_signer(&vectors, behavior).await;
            let signed = vectors.sign_all(&signer).await;
            assert_eq!(signed.len(), vectors.expected_signatures().len());
            for (digest, signature) in signed {
                assert_eq!(
                    contract_recovers(&signature, digest),
                    Some(vectors.signer_address()),
                    "digest {digest}"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_answer_inside_the_time_bound_is_used() {
        let vectors = Vectors::load();
        let behavior = Behavior::AnswersSignAfter(SLOW_KMS_ANSWER);
        let (_fake, signer) = fake_signer(&vectors, behavior).await;
        let start = Instant::now();
        let signature = signer.sign_retire().await.expect("slow answer used");
        assert!(start.elapsed() >= SLOW_KMS_ANSWER, "{:?}", start.elapsed());
        assert_eq!(
            signature,
            vectors.expected_signatures().last().expect("retire").1
        );
    }

    #[tokio::test]
    async fn a_key_other_than_the_deployment_signer_gives_no_signer() {
        let vectors = Vectors::load();
        let deployment = vectors.deployment(other_key_address());
        let (_fake, opened) =
            open_fake_for(&vectors, Behavior::Signs, fake_kms::KEY_ID, deployment).await;
        let error = refused(opened);
        assert_signer_mismatch(&error, vectors.signer_address(), other_key_address());
        assert_no_secret(&vectors, &error_texts(&error));
    }

    /// The deployment's signer is the zero address, which no key has.
    #[tokio::test]
    async fn a_deployment_with_the_zero_address_as_signer_gives_no_signer() {
        let vectors = Vectors::load();
        let deployment = vectors.deployment(Address::ZERO);
        let (_fake, opened) =
            open_fake_for(&vectors, Behavior::Signs, fake_kms::KEY_ID, deployment).await;
        let error = refused(opened);
        assert_signer_mismatch(&error, vectors.signer_address(), Address::ZERO);
        assert_no_secret(&vectors, &error_texts(&error));
    }

    #[tokio::test]
    async fn signing_with_another_key_gives_no_signature() {
        let vectors = Vectors::load();
        let other = SigningKey::from_slice(&OTHER_KEY).expect("other key");
        let (_fake, signer) = fake_signer(&vectors, Behavior::SignsWithOtherKey(other)).await;
        assert!(signer.sign_retire().await.is_err());
        let order = vectors.orders.first().expect("an order");
        assert!(signer.sign_order(order.terms()).await.is_err());
    }

    /// Signs the retire data on a fake that `behavior` makes fail, and checks that the call
    /// returns an error within `SILENCE_ENDS_WITHIN`.
    async fn fails_within_the_time_bound(behavior: Behavior) {
        let vectors = Vectors::load();
        let (_fake, signer) = fake_signer(&vectors, behavior).await;
        let start = Instant::now();
        let result = tokio::time::timeout(SILENCE_ENDS_WITHIN, signer.sign_retire())
            .await
            .unwrap_or_else(|_| panic!("no answer within {SILENCE_ENDS_WITHIN:?}"));
        assert!(result.is_err(), "signed on a failing key service");
        assert!(
            start.elapsed() <= SILENCE_ENDS_WITHIN,
            "took {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn access_denied_gives_an_error_within_the_time_bound() {
        fails_within_the_time_bound(Behavior::FailsSign("AccessDeniedException")).await;
    }

    /// The SDK retries a throttled call, so this also checks that its retries fit in the bound.
    #[tokio::test]
    async fn throttling_gives_an_error_within_the_time_bound() {
        fails_within_the_time_bound(Behavior::FailsSign("ThrottlingException")).await;
    }

    #[tokio::test]
    async fn silence_gives_an_error_within_the_time_bound() {
        fails_within_the_time_bound(Behavior::NeverAnswersSign).await;
    }

    /// Opens a key on a fake that `behavior` makes go silent during the opening, and checks that
    /// the opening returns a `Kms` error within `SILENCE_ENDS_WITHIN`. The first opening in a
    /// process takes 0.4 s to 0.8 s longer than the next one, which no time bound covers, so one
    /// healthy opening comes first and the timing starts after it.
    async fn fails_to_open_within_the_time_bound(behavior: Behavior) {
        let vectors = Vectors::load();
        let (_warm, warm_opened) = open_fake(&vectors, Behavior::Signs).await;
        warm_opened.expect("fake KMS key opens");
        let start = Instant::now();
        let opened = tokio::time::timeout(SILENCE_ENDS_WITHIN, open_fake(&vectors, behavior))
            .await
            .unwrap_or_else(|_| panic!("no answer within {SILENCE_ENDS_WITHIN:?}"));
        assert!(
            start.elapsed() <= SILENCE_ENDS_WITHIN,
            "took {:?}",
            start.elapsed()
        );
        let error = refused(opened.1);
        assert!(matches!(error, OpenKeyError::Kms { .. }), "{error:?}");
    }

    /// The first of the two KMS calls that opening a key makes, the one that reads the key spec.
    #[tokio::test]
    async fn silence_when_opened_gives_an_error_within_the_time_bound() {
        fails_to_open_within_the_time_bound(Behavior::NeverAnswersGetPublicKey).await;
    }

    /// The second of the two KMS calls that opening a key makes, the one inside `AwsSigner::new`.
    #[tokio::test]
    async fn silence_on_the_second_call_when_opened_gives_an_error_within_the_time_bound() {
        fails_to_open_within_the_time_bound(Behavior::NeverAnswersSecondGetPublicKey).await;
    }

    #[tokio::test]
    async fn an_unknown_key_is_named_in_the_error() {
        let vectors = Vectors::load();
        let key_id = "alias/honist-unknown";
        let (_fake, opened) = open_fake_key(&vectors, Behavior::Signs, key_id).await;
        let error = refused(opened);
        assert!(matches!(error, OpenKeyError::Kms { .. }), "{error:?}");
        assert!(error.to_string().contains(key_id), "{error}");
    }

    /// Refuses the key that `behavior` serves, with `key_spec` and the key id in the error.
    async fn refused_with_key_spec(behavior: Behavior, key_spec: Option<KeySpec>, named: &str) {
        let vectors = Vectors::load();
        let (_fake, opened) = open_fake(&vectors, behavior).await;
        let error = refused(opened);
        assert!(
            matches!(&error, OpenKeyError::KmsKeySpec { key_spec: refused, .. } if *refused == key_spec),
            "{error:?}"
        );
        let text = error.to_string();
        assert!(text.contains(named), "{text}");
        assert!(text.contains(fake_kms::KEY_ID), "{text}");
    }

    #[tokio::test]
    async fn a_p256_key_is_refused_when_opened() {
        let spec = Some(KeySpec::EccNistP256);
        refused_with_key_spec(Behavior::ServesP256Key, spec, "ECC_NIST_P256").await;
    }

    #[tokio::test]
    async fn a_p384_key_is_refused_when_opened() {
        let spec = Some(KeySpec::EccNistP384);
        refused_with_key_spec(Behavior::ServesP384Key, spec, "ECC_NIST_P384").await;
    }

    #[tokio::test]
    async fn a_key_with_no_key_spec_is_refused_when_opened() {
        refused_with_key_spec(Behavior::OmitsKeySpec, None, "none").await;
    }

    /// A key spec the SDK's `KeySpec::values()` does not list.
    const UNKNOWN_KEY_SPEC: &str = "ECC_NIST_P1024";

    /// Key specs that begin like `ECC_SECG_P256K1`, end in a space after it, or spell it in lower
    /// case, and that the SDK's `KeySpec::values()` does not list: a check that compares a prefix,
    /// a trimmed text, or a case-folded text lets one of them through.
    const LOOKALIKE_KEY_SPECS: [&str; 4] = [
        "ECC_SECG_P256K2",
        "ECC_SECG_P256K1 ",
        "ecc_secg_p256k1",
        "ECC_SECG_P256K10",
    ];

    /// The fake serves a real secp256k1 key under each key spec, so the key spec check is the only
    /// thing that refuses it: a check that lets a key spec through opens a signer that signs.
    #[tokio::test]
    async fn every_key_spec_but_secp256k1_is_refused_when_opened() {
        let secp256k1 = KeySpec::EccSecgP256K1.as_str();
        let known = KeySpec::values();
        assert!(known.contains(&secp256k1));
        assert!(known.contains(&KeySpec::EccNistP521.as_str()));
        assert!(!known.contains(&UNKNOWN_KEY_SPEC));
        for lookalike in LOOKALIKE_KEY_SPECS {
            assert!(!known.contains(&lookalike), "{lookalike:?}");
        }
        let others = known.iter().copied().filter(|spec| *spec != secp256k1);
        let unknown = [UNKNOWN_KEY_SPEC, ""]
            .into_iter()
            .chain(LOOKALIKE_KEY_SPECS);
        for spec in others.chain(unknown) {
            let key_spec = Some(KeySpec::from(spec));
            refused_with_key_spec(Behavior::ServesKeySpec(spec), key_spec, spec).await;
        }
    }
}
