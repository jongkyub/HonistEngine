//! A fake AWS KMS endpoint inside the test process: an HTTP/1.1 server that answers `GetPublicKey`
//! and `Sign`, the two operations `alloy-signer-aws` calls, in the AWS JSON 1.1 protocol. The real
//! `aws-sdk-kms` client reaches it over TCP, so request signing, retries, and timeouts all run.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use alloy_primitives::hex;
use alloy_signer::k256::ecdsa::signature::hazmat::PrehashSigner;
use alloy_signer::k256::ecdsa::{Signature, SigningKey};
use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_sdk_kms::config::{Credentials, SharedCredentialsProvider};
use aws_smithy_types::base64;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// The only key id the fake knows. Any other id gets `NotFoundException`, as from real KMS.
pub const KEY_ID: &str = "fake-key";

/// DER `SubjectPublicKeyInfo` up to the 65-byte uncompressed point: id-ecPublicKey with the
/// secp256k1 curve (OID 1.3.132.0.10), the form KMS returns for an `ECC_SECG_P256K1` key.
const SECP256K1_SPKI_PREFIX: [u8; 23] = hex!("3056301006072a8648ce3d020106052b8104000a034200");

/// A whole DER `SubjectPublicKeyInfo` of a P-256 key (OID 1.2.840.10045.3.1.7): the curve's base
/// point, the public key of private key 1, from SEC 2 section 2.4.2.
const P256_SPKI: [u8; 91] = hex!(
    "3059301306072a8648ce3d020106082a8648ce3d030107034200"
    "046b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296"
    "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5"
);

/// A whole DER `SubjectPublicKeyInfo` of a P-384 key (OID 1.3.132.0.34): the curve's base point,
/// the public key of private key 1, from SEC 2 section 2.5.1.
const P384_SPKI: [u8; 120] = hex!(
    "3076301006072a8648ce3d020106052b81040022036200"
    "04aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab7"
    "3617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f"
);

pub enum Behavior {
    /// Signs with the key it serves and returns the low-s form.
    Signs,
    /// Signs with the key it serves and returns the high-s form, as real KMS does about half the time.
    SignsHighS,
    /// Serves the public key of the key it started with, and signs with this other key.
    SignsWithOtherKey(SigningKey),
    /// Answers every `Sign` with this AWS error code.
    FailsSign(&'static str),
    /// Signs like `Signs`, and sends each `Sign` answer only after this long.
    AnswersSignAfter(Duration),
    /// Reads every `Sign` request and never answers it.
    NeverAnswersSign,
    /// Reads every `GetPublicKey` request and never answers it.
    NeverAnswersGetPublicKey,
    /// Answers the first `GetPublicKey` request like `Signs`, and reads every later one without
    /// answering it. `open_order_signer` makes two: one for the key spec and one inside `AwsSigner::new`.
    NeverAnswersSecondGetPublicKey,
    /// Serves a P-256 key, which cannot sign for Ethereum.
    ServesP256Key,
    /// Serves a P-384 key, which cannot sign for Ethereum.
    ServesP384Key,
    /// Serves its secp256k1 key with no `KeySpec` in the `GetPublicKey` answer.
    OmitsKeySpec,
    /// Serves its secp256k1 key, which signs for Ethereum, under this other `KeySpec` in the
    /// `GetPublicKey` answer, so that only a check of the key spec refuses it.
    ServesKeySpec(&'static str),
}

pub struct FakeKms {
    endpoint: String,
    server: JoinHandle<()>,
}

struct Fake {
    key: SigningKey,
    behavior: Behavior,
    public_key_requests: AtomicUsize,
}

struct Request {
    target: String,
    body: Value,
}

impl FakeKms {
    /// Starts the fake on a free port. It serves the public key of `key`.
    pub async fn start(key: SigningKey, behavior: Behavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("local address"));
        let fake = Arc::new(Fake {
            key,
            behavior,
            public_key_requests: AtomicUsize::new(0),
        });
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("accept");
                tokio::spawn(serve(stream, Arc::clone(&fake)));
            }
        });
        Self { endpoint, server }
    }

    /// AWS settings that send the real SDK client to this fake, with made-up credentials.
    pub fn aws_config(&self) -> SdkConfig {
        let credentials = Credentials::new("fake-id", "fake-secret", None, None, "fake-kms");
        SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url(&self.endpoint)
            .credentials_provider(SharedCredentialsProvider::new(credentials))
            .build()
    }
}

impl Drop for FakeKms {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Answers each request on one connection in turn, since the SDK reuses connections.
async fn serve(stream: TcpStream, fake: Arc<Fake>) {
    let mut stream = BufReader::new(stream);
    while let Some(request) = read_request(&mut stream).await {
        let Some((status, body)) = fake.answer(&request) else {
            std::future::pending::<()>().await;
            return;
        };
        if let Behavior::AnswersSignAfter(delay) = fake.behavior
            && request.target == "TrentService.Sign"
        {
            tokio::time::sleep(delay).await;
        }
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/x-amz-json-1.1\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .expect("write response");
    }
}

/// The next request on the connection, or `None` once the client has closed it.
async fn read_request(stream: &mut BufReader<TcpStream>) -> Option<Request> {
    let mut line = String::new();
    if stream.read_line(&mut line).await.ok()? == 0 {
        return None;
    }
    let mut target = None;
    let mut length = 0;
    loop {
        line.clear();
        stream.read_line(&mut line).await.ok()?;
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':')?;
        match name.to_ascii_lowercase().as_str() {
            "x-amz-target" => target = Some(value.trim().to_owned()),
            "content-length" => length = value.trim().parse().ok()?,
            _ => {}
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.ok()?;
    Some(Request {
        target: target?,
        body: serde_json::from_slice(&body).ok()?,
    })
}

impl Fake {
    /// The status and JSON body that answer `request`, or `None` for a request left unanswered.
    fn answer(&self, request: &Request) -> Option<(&'static str, String)> {
        if request.body["KeyId"] != KEY_ID {
            return Some(error("NotFoundException"));
        }
        match request.target.as_str() {
            "TrentService.GetPublicKey" => self.public_key(),
            "TrentService.Sign" => self.sign(&request.body),
            other => panic!("the fake does not serve {other}"),
        }
    }

    fn public_key(&self) -> Option<(&'static str, String)> {
        let point = self.key.verifying_key().to_encoded_point(false);
        let secp256k1 = [&SECP256K1_SPKI_PREFIX, point.as_bytes()].concat();
        let (key_spec, spki) = match self.behavior {
            Behavior::NeverAnswersGetPublicKey => return None,
            Behavior::ServesP256Key => (Some("ECC_NIST_P256"), P256_SPKI.to_vec()),
            Behavior::ServesP384Key => (Some("ECC_NIST_P384"), P384_SPKI.to_vec()),
            Behavior::OmitsKeySpec => (None, secp256k1),
            Behavior::ServesKeySpec(key_spec) => (Some(key_spec), secp256k1),
            Behavior::NeverAnswersSecondGetPublicKey => {
                if self.public_key_requests.fetch_add(1, Ordering::SeqCst) > 0 {
                    return None;
                }
                (Some("ECC_SECG_P256K1"), secp256k1)
            }
            Behavior::Signs
            | Behavior::SignsHighS
            | Behavior::SignsWithOtherKey(_)
            | Behavior::FailsSign(_)
            | Behavior::AnswersSignAfter(_)
            | Behavior::NeverAnswersSign => (Some("ECC_SECG_P256K1"), secp256k1),
        };
        let mut body = json!({
            "KeyId": KEY_ID,
            "KeyUsage": "SIGN_VERIFY",
            "PublicKey": base64::encode(spki),
            "SigningAlgorithms": ["ECDSA_SHA_256"],
        });
        if let Some(key_spec) = key_spec {
            body["KeySpec"] = key_spec.into();
        }
        Some(ok(body))
    }

    fn sign(&self, body: &Value) -> Option<(&'static str, String)> {
        let key = match &self.behavior {
            Behavior::FailsSign(code) => return Some(error(code)),
            Behavior::NeverAnswersSign => return None,
            Behavior::SignsWithOtherKey(other) => other,
            Behavior::Signs
            | Behavior::SignsHighS
            | Behavior::AnswersSignAfter(_)
            | Behavior::NeverAnswersGetPublicKey
            | Behavior::NeverAnswersSecondGetPublicKey
            | Behavior::ServesP256Key
            | Behavior::ServesP384Key
            | Behavior::OmitsKeySpec
            | Behavior::ServesKeySpec(_) => &self.key,
        };
        // Real KMS would hash a `RAW` message again and refuses other algorithms for this key. The
        // fake refuses both, so a wrong request fails here instead of signing other bytes.
        if body["MessageType"] != "DIGEST" || body["SigningAlgorithm"] != "ECDSA_SHA_256" {
            return Some(error("ValidationException"));
        }
        let digest = base64::decode(body["Message"].as_str()?).expect("base64 message");
        let signature: Signature = key.sign_prehash(&digest).expect("sign");
        let low_s = signature.normalize_s().unwrap_or(signature);
        let signature = if matches!(self.behavior, Behavior::SignsHighS) {
            let (r, s) = low_s.split_scalars();
            let high_s = Signature::from_scalars(r, -s).expect("valid scalars");
            assert!(
                high_s.normalize_s().is_some(),
                "the fake must return high s"
            );
            high_s
        } else {
            low_s
        };
        Some(ok(json!({
            "KeyId": KEY_ID,
            "Signature": base64::encode(signature.to_der().as_bytes()),
            "SigningAlgorithm": "ECDSA_SHA_256",
        })))
    }
}

fn ok(body: Value) -> (&'static str, String) {
    ("200 OK", body.to_string())
}

fn error(code: &str) -> (&'static str, String) {
    let body = json!({ "__type": code, "message": "an error from the fake KMS" });
    ("400 Bad Request", body.to_string())
}
