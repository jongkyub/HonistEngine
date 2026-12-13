//! The payout pages' and the wallet proof's bounds, each written out as a number rather than read
//! from the crate's own constant, so a constant changed in the code fails here.

use std::time::Duration;

use alloy_primitives::{B256, hex};
use alloy_signer_local::PrivateKeySigner;
use honist_api::payout_page::{
    MESSAGE_PATH, PROOF_PATH, PageAddress, StartError, start_payout_change, start_registration,
};
use honist_api::wallet_proof::{ProofError, prove};
use honist_db::Db;
use honist_dispatch::WebhookSecretKey;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::Level;

use crate::chain::{Chain, set_answer_call, sign, wrap_erc6492};
use crate::support::{Reply, TestApi, ThreadLogs, unique_address};
use crate::wallet_proof::message as fixed_message;

/// `docs/requirements.md`, appendix line "Payout wallet": the payout page's two routes "read a body
/// of at most 1 KiB (the request for the one-time message to sign) and 64 KiB (the proof)".
const MESSAGE_BOUND: usize = 1024;
const PROOF_BOUND: usize = 65_536;
/// `docs/requirements.md`, appendix line "Payout wallet": "The operator opens the payout page, for
/// a time from 1 second to 24 hours."
const DAY: Duration = Duration::from_secs(86_400);
/// How many first bytes of each answer the warning of two answers that disagree shows. No rule of
/// `docs/requirements.md` names this number: it is the bound the wallet proof's provider code
/// documents for its log line, so that a valid answer, one 32-byte word, shows whole.
const SHOWN_BYTES: usize = 256;
/// The page lifetime of the pages these tests open: 15 minutes, the default.
const PAGE_LIFETIME: Duration = Duration::from_secs(900);
const WARNING: &str = "the node providers gave two answers to one wallet proof call";

fn sha256(text: &str) -> B256 {
    B256::from(<[u8; 32]>::from(Sha256::digest(text.as_bytes())))
}

fn token(page: &PageAddress) -> String {
    page.expose()
        .split_once('#')
        .expect("a page address has a fragment")
        .1
        .to_owned()
}

/// `body` as JSON padded with spaces to `length` bytes.
fn padded(body: &Value, length: usize) -> Vec<u8> {
    let mut bytes = body.to_string().into_bytes();
    assert!(bytes.len() <= length, "{}", bytes.len());
    bytes.resize(length, b' ');
    bytes
}

async fn post_raw(api: &TestApi, path: &str, body: Vec<u8>) -> Reply {
    api.send(
        api.post(path)
            .header("content-type", "application/json")
            .body(body),
    )
    .await
}

/// A body of 1024 bytes works on the message route and one of 1025 is `body_too_large`, which
/// names 1024; a body of 65536 bytes works on the proof route and one of 65537 is
/// `body_too_large`, which names 65536. A refused body reaches no provider.
#[tokio::test]
async fn a_payout_page_route_reads_exactly_1024_or_65536_bytes() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let app = api.create_app().await;
    let key = PrivateKeySigner::random();
    let page = token(
        &start_payout_change(&api.db.worker_pool, &api.origin, PAGE_LIFETIME, app.id)
            .await
            .expect("page"),
    );
    let address = key.address().to_checksum(None);

    let message_body = json!({"page": page, "address": address});
    let over = post_raw(&api, MESSAGE_PATH, padded(&message_body, MESSAGE_BOUND + 1)).await;
    assert_eq!(over.code(413), "body_too_large");
    assert!(over.text().contains("1024"), "{}", over.text());
    let at = post_raw(&api, MESSAGE_PATH, padded(&message_body, MESSAGE_BOUND)).await;
    assert_eq!(at.status, 200, "{}", at.text());
    let text = at.json()["message"].as_str().expect("message").to_owned();

    let proof_body = json!({
        "page": page,
        "address": address,
        "signature": hex::encode_prefixed(sign(&key, &text)),
    });
    let over = post_raw(&api, PROOF_PATH, padded(&proof_body, PROOF_BOUND + 1)).await;
    assert_eq!(over.code(413), "body_too_large");
    assert!(over.text().contains("65536"), "{}", over.text());
    for proxy in [&chain.primary, &chain.secondary] {
        assert!(proxy.calls("eth_call").is_empty());
    }
    let at = post_raw(&api, PROOF_PATH, padded(&proof_body, PROOF_BOUND)).await;
    assert_eq!(at.status, 200, "{}", at.text());
}

/// 86400 seconds is the longest page lifetime: a page of 86400 seconds is stored as 86400
/// seconds, and 86400 seconds and one nanosecond, and 999 milliseconds, one second, and a day
/// more, are refused for a registration and for a change, with a refusal that names 86400.
#[tokio::test]
async fn a_payout_page_lives_at_most_86400_seconds() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let key = WebhookSecretKey::from_bytes([7; 32]);
    for lifetime in [
        DAY + Duration::from_nanos(1),
        DAY + Duration::from_millis(999),
        DAY + Duration::from_secs(1),
        DAY + DAY,
    ] {
        let registration = start_registration(
            &api.db.worker_pool,
            &api.origin,
            lifetime,
            &key,
            "Shop",
            "https://shop.example/hook",
        )
        .await;
        let error = registration.expect_err(&format!("{lifetime:?}"));
        assert!(matches!(error, StartError::Lifetime), "{lifetime:?}");
        assert!(error.to_string().contains("86400"), "{error}");
        let change = start_payout_change(&api.db.worker_pool, &api.origin, lifetime, app.id).await;
        assert!(matches!(change, Err(StartError::Lifetime)), "{lifetime:?}");
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM payout_pages")
        .fetch_one(&api.db.superuser)
        .await
        .expect("count");
    assert_eq!(stored, 0);
    for page in [
        start_payout_change(&api.db.worker_pool, &api.origin, DAY, app.id)
            .await
            .expect("a change page of a day"),
        start_registration(
            &api.db.worker_pool,
            &api.origin,
            DAY,
            &key,
            "Shop",
            "https://shop.example/hook",
        )
        .await
        .expect("a registration page of a day")
        .page,
    ] {
        let seconds: i64 = sqlx::query_scalar(
            "SELECT extract(epoch FROM expires_at - created_at)::bigint \
             FROM payout_pages WHERE token_hash = $1",
        )
        .bind(Db(sha256(&token(&page))))
        .fetch_one(&api.db.superuser)
        .await
        .expect("lifetime");
        assert_eq!(seconds, 86_400);
    }
}

fn disagreements(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| line.contains(WARNING))
        .map(str::to_owned)
        .collect()
}

/// The warning holds each answer's length and its first 256 bytes, no more and no fewer, as `0x`
/// hex, whatever the length: 0, 32, 256, 257, and 1000 bytes.
#[tokio::test]
async fn a_disagreement_shows_the_length_and_the_first_256_bytes_of_each_answer() {
    let chain = Chain::start().await;
    let message = fixed_message(unique_address());
    let signature = sign(&PrivateKeySigner::random(), &message.text());
    for length in [0usize, 32, 256, 257, 1000] {
        let primary: Vec<u8> = (0..length)
            .map(|i| u8::try_from(i % 251).expect("under 251") | 1)
            .collect();
        let secondary: Vec<u8> = primary.iter().map(|b| b ^ 0xfe).chain([0xaa]).collect();
        for (proxy, answer) in [
            (&chain.primary, primary.clone()),
            (&chain.secondary, secondary.clone()),
        ] {
            let text = hex::encode_prefixed(&answer);
            proxy.rewrite(move |method, _, result| {
                if method == "eth_call" {
                    *result = json!(text);
                }
            });
        }
        let logs = ThreadLogs::capture(Level::INFO);
        assert_eq!(
            prove(&chain.providers(), &message, &signature).await,
            Err(ProofError::ProvidersDisagree)
        );
        let lines = disagreements(&logs.text());
        assert_eq!(lines.len(), 1, "{length}: {lines:?}");
        assert!(
            lines[0].contains(" WARN "),
            "{length}: not a warning: {}",
            lines[0]
        );
        let shown = |answer: &[u8]| {
            format!(
                "{} bytes, {}",
                answer.len(),
                hex::encode_prefixed(&answer[..answer.len().min(SHOWN_BYTES)])
            )
        };
        assert!(
            lines[0].contains(&format!(
                "primary={} secondary={}",
                shown(&primary),
                shown(&secondary)
            )),
            "{length}: {}",
            lines[0]
        );
    }
}

/// Two providers that agree write no disagreement warning.
#[tokio::test]
async fn providers_that_agree_write_no_disagreement_warning() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let message = fixed_message(wallet);
    let signature = sign(&owner, &message.text());
    let logs = ThreadLogs::capture(Level::INFO);
    assert!(
        prove(&chain.providers(), &message, &signature)
            .await
            .is_ok()
    );
    assert!(disagreements(&logs.text()).is_empty(), "{}", logs.text());
}

/// A key's own signature, wrapped by ERC-6492 behind a deploy call that succeeds or one that sets
/// an answer, proves no address without code.
#[tokio::test]
async fn a_wrapped_key_signature_behind_a_call_that_succeeds_proves_no_address_without_code() {
    let chain = Chain::start().await;
    let key = PrivateKeySigner::random();
    let wallet = chain
        .deploy_wallet(PrivateKeySigner::random().address())
        .await;
    let message = fixed_message(key.address());
    for call in [Vec::new(), set_answer_call(&[0u8; 32])] {
        let signature = wrap_erc6492(wallet, call, &sign(&key, &message.text()));
        assert_eq!(
            prove(&chain.providers(), &message, &signature).await,
            Err(ProofError::NotProven)
        );
    }
}
