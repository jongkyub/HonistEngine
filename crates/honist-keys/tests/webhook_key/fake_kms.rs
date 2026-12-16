//! A fake AWS KMS endpoint inside the test process that answers `Decrypt` in the AWS JSON 1.1
//! protocol. The real `aws-sdk-kms` client reaches it over TCP, so request signing, retries, and
//! timeouts all run.

use std::sync::Arc;

use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_sdk_kms::config::{Credentials, SharedCredentialsProvider};
use aws_smithy_types::base64;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// The only key id the fake knows. Any other id gets `NotFoundException`, as from real KMS.
pub const KEY_ID: &str = "fake-webhook-key";

pub enum Behavior {
    /// Answers a `Decrypt` of the fake's own ciphertext with these bytes as the plaintext.
    Decrypts(Vec<u8>),
    /// Answers a `Decrypt` of the fake's own ciphertext with no plaintext field.
    OmitsPlaintext,
    /// Reads every `Decrypt` request and never answers it.
    NeverAnswers,
}

pub struct FakeKms {
    endpoint: String,
    server: JoinHandle<()>,
}

struct Fake {
    /// The only ciphertext the fake decrypts. Any other gets `InvalidCiphertextException`.
    ciphertext: Vec<u8>,
    behavior: Behavior,
}

struct Request {
    target: String,
    body: Value,
}

impl FakeKms {
    pub async fn start(ciphertext: Vec<u8>, behavior: Behavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("local address"));
        let fake = Arc::new(Fake {
            ciphertext,
            behavior,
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

async fn serve(stream: TcpStream, fake: Arc<Fake>) {
    let mut stream = BufReader::new(stream);
    while let Some(request) = read_request(&mut stream).await {
        let Some((status, body)) = fake.answer(&request) else {
            std::future::pending::<()>().await;
            return;
        };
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
        assert_eq!(
            request.target, "TrentService.Decrypt",
            "the fake serves Decrypt only"
        );
        if request.body["KeyId"] != KEY_ID {
            return Some(error("NotFoundException"));
        }
        // Real KMS decrypts a symmetric ciphertext with any of its own keys when no algorithm is
        // named. The fake refuses a request without the algorithm the engine names.
        if request.body["EncryptionAlgorithm"] != "SYMMETRIC_DEFAULT" {
            return Some(error("ValidationException"));
        }
        let ciphertext = base64::decode(request.body["CiphertextBlob"].as_str()?).ok()?;
        if ciphertext != self.ciphertext {
            return Some(error("InvalidCiphertextException"));
        }
        let plaintext = match &self.behavior {
            Behavior::NeverAnswers => return None,
            Behavior::OmitsPlaintext => {
                return Some(ok(json!({
                    "KeyId": KEY_ID,
                    "EncryptionAlgorithm": "SYMMETRIC_DEFAULT",
                })));
            }
            Behavior::Decrypts(plaintext) => plaintext,
        };
        Some(ok(json!({
            "KeyId": KEY_ID,
            "Plaintext": base64::encode(plaintext),
            "EncryptionAlgorithm": "SYMMETRIC_DEFAULT",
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
