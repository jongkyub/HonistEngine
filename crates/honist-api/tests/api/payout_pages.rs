//! Payout pages through real HTTP: the operator opens a page, the test's key or wallet signs the
//! message the message route gives, and the proof route marks the page used and inserts the app's
//! row or sets its payout wallet, in one transaction, once.

use std::time::Duration;

use alloy_primitives::{Address, B256, hex};
use alloy_signer_local::PrivateKeySigner;
use futures_util::future::join_all;
use honist_api::PublicOrigin;
use honist_api::payout_page::{
    DEFAULT_PAGE_LIFETIME, MAX_MESSAGE_BODY_BYTES, MAX_PAGE_LIFETIME, MAX_PROOF_BODY_BYTES,
    MESSAGE_PATH, MIN_PAGE_LIFETIME, PAGE_PATH, PROOF_PATH, PageAddress, PageLifetime,
    Registration, StartError, start_payout_change, start_registration,
};
use honist_api::wallet_proof::{Proof, ProofError, ProviderName, Providers, prove};
use honist_db::{AppId, Db};
use honist_dispatch::{SealedSecret, WebhookSecretKey, open_webhook_secret};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::Level;

use crate::chain::{Chain, sign, wrap_erc6492};
use crate::proxy::{Behavior, Gate};
use crate::support::{
    CHAIN, CONTRACT, ONE_USDC, OTHER_CHAIN, Reply, SIGNER, TestApi, ThreadLogs, insert_contract,
    insert_token, logs, set_contract_time,
};
use crate::wallet_proof::{message as fixed_message, provider_failures};

const WEBHOOK_KEY: [u8; 32] = [7; 32];
const WEBHOOK_URL: &str = "https://shop.example/hook";
const APP_NAME: &str = "Shop";
/// Proofs of one page sent at once: as many as a page takes (`MAX_PROOF_ATTEMPTS`, 10), which is
/// fewer than the 16 public requests the engine runs at once, so each reaches the page.
const SIMULTANEOUS_PROOFS: usize = 10;
const POLL: Duration = Duration::from_millis(10);
/// Longer than a proof takes to reach its chain read.
pub const READ_WAIT: Duration = Duration::from_secs(10);
/// The page lifetime and the message's times are whole seconds.
const PAGE_LIFETIME_SECONDS: i64 = 15 * 60;
/// A page token is `hp_` and 32 random bytes in hex, 256 bits. A message's nonce is 16 bytes of a
/// hash of the token in hex, 128 bits.
const TOKEN_PREFIX: &str = "hp_";
const TOKEN_HEX_DIGITS: usize = 64;
const NONCE_HEX_DIGITS: usize = 32;
/// A signature whose hex fills most of the proof route's bound: 30 KiB is 60 KiB of hex.
const LARGE_SIGNATURE_BYTES: usize = 30 * 1024;
/// A token many times a real one's length that still fits the message route's bound.
const LONG_TOKEN_CHARS: usize = 512;
/// Proofs of missing pages sent at once: many times the worker pool's connections, so a request
/// that kept its connection would leave some held.
const BURST_OF_PROOFS: usize = 200;
/// The ends of two provider URLs, as a provider's API key ends one.
const PRIMARY_URL_SECRET: &str = "key-PrimaryUrlSecret7f3a";
const SECONDARY_URL_SECRET: &str = "key-SecondaryUrlSecret9c1d";

fn webhook_key() -> WebhookSecretKey {
    WebhookSecretKey::from_bytes(WEBHOOK_KEY)
}

fn sha256(text: &str) -> B256 {
    B256::from(<[u8; 32]>::from(Sha256::digest(text.as_bytes())))
}

/// The page token of a page address: what follows `#`.
pub fn token(page: &PageAddress) -> String {
    page.expose()
        .split_once('#')
        .expect("a page address has a fragment")
        .1
        .to_owned()
}

pub async fn register(api: &TestApi) -> Registration {
    start_registration(
        &api.db.worker_pool,
        &api.origin,
        DEFAULT_PAGE_LIFETIME,
        &webhook_key(),
        APP_NAME,
        WEBHOOK_URL,
    )
    .await
    .expect("registration")
}

async fn change(api: &TestApi, app: AppId) -> String {
    let page = start_payout_change(&api.db.worker_pool, &api.origin, DEFAULT_PAGE_LIFETIME, app)
        .await
        .expect("payout change");
    token(&page)
}

async fn post_json(api: &TestApi, path: &str, body: &Value) -> Reply {
    api.send(
        api.post(path)
            .header("content-type", "application/json")
            .body(body.to_string()),
    )
    .await
}

async fn message_reply(api: &TestApi, token: &str, address: Address) -> Reply {
    post_json(
        api,
        MESSAGE_PATH,
        &json!({"page": token, "address": address.to_checksum(None)}),
    )
    .await
}

/// The message the page of `token` gives `address`.
pub async fn message(api: &TestApi, token: &str, address: Address) -> String {
    let reply = message_reply(api, token, address).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["message"]
        .as_str()
        .expect("message")
        .to_owned()
}

async fn proof(api: &TestApi, token: &str, address: Address, signature: &[u8]) -> Reply {
    post_json(
        api,
        PROOF_PATH,
        &json!({
            "page": token,
            "address": address.to_checksum(None),
            "signature": alloy_primitives::hex::encode_prefixed(signature),
        }),
    )
    .await
}

/// `key` fetches the message of the page of `token`, signs it, and posts the proof.
async fn prove_with(api: &TestApi, token: &str, key: &PrivateKeySigner) -> Reply {
    let text = message(api, token, key.address()).await;
    proof(api, token, key.address(), &sign(key, &text)).await
}

/// A page's `used_at` is set.
async fn used(api: &TestApi, token: &str) -> bool {
    sqlx::query_scalar("SELECT used_at IS NOT NULL FROM payout_pages WHERE token_hash = $1")
        .bind(Db(sha256(token)))
        .fetch_one(&api.db.superuser)
        .await
        .expect("page")
}

async fn post_raw(api: &TestApi, path: &str, body: Vec<u8>) -> Reply {
    api.send(
        api.post(path)
            .header("content-type", "application/json")
            .body(body),
    )
    .await
}

/// `body` as JSON, followed by spaces up to `length` bytes.
fn padded(body: &Value, length: usize) -> Vec<u8> {
    let mut bytes = body.to_string().into_bytes();
    assert!(bytes.len() <= length, "{body}");
    bytes.resize(length, b' ');
    bytes
}

/// Moves the page of `token` back an hour, so it expired a second ago by the database's clock.
async fn expire(api: &TestApi, token: &str) {
    sqlx::query(
        "UPDATE payout_pages SET created_at = now() - interval '1 hour', \
             expires_at = now() - interval '1 second' \
         WHERE token_hash = $1",
    )
    .bind(Db(sha256(token)))
    .execute(&api.db.superuser)
    .await
    .expect("expire");
}

/// `text` is `digits` lower-case hex digits.
fn is_lower_hex(text: &str, digits: usize) -> bool {
    text.len() == digits && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// An app's payout wallet and the Unix time it was proven, as the superuser reads them.
async fn payout(api: &TestApi, app: AppId) -> Option<(Address, f64)> {
    sqlx::query_as::<_, (Db<Address>, f64)>(
        "SELECT payout_wallet, extract(epoch FROM payout_wallet_proven_at)::float8 \
         FROM apps WHERE id = $1",
    )
    .bind(Db(app))
    .fetch_optional(&api.db.superuser)
    .await
    .expect("app")
    .map(|(wallet, proven)| (wallet.0, proven))
}

async fn app_count(api: &TestApi) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM apps")
        .fetch_one(&api.db.superuser)
        .await
        .expect("count")
}

async fn page_count(api: &TestApi) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM payout_pages")
        .fetch_one(&api.db.superuser)
        .await
        .expect("count")
}

/// An order with `key` and the receiver its reply names.
async fn order_receiver(api: &TestApi, key: &str) -> Reply {
    let request_id = uuid::Uuid::now_v7().to_string();
    api.post_order(key, Some(&request_id), &api.purchase("user-1", ONE_USDC))
        .await
}

/// The registration flow end to end: no app before the proof, the proven wallet, a working key,
/// the sealed secret, and an order that pays the wallet. No secret reaches a log line or `Debug`.
#[tokio::test]
async fn a_registration_inserts_the_app_with_the_proven_wallet() {
    let api = TestApi::new().await;
    let registration = register(&api).await;
    let page = token(&registration.page);
    let key = registration.api_key.expose().to_owned();
    let secret = registration.webhook_secret.reveal().to_string();
    assert!(page.starts_with("hp_"));
    assert_eq!(
        registration.page.expose(),
        format!("{}{PAGE_PATH}#{page}", api.origin)
    );

    assert_eq!(payout(&api, registration.app_id).await, None);
    assert_eq!(order_receiver(&api, &key).await.code(401), "unauthorized");

    let wallet = PrivateKeySigner::random();
    let reply = prove_with(&api, &page, &wallet).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({
            "app_id": registration.app_id.as_uuid(),
            "payout_wallet": wallet.address().to_checksum(None),
        })
    );
    assert!(used(&api, &page).await);
    let (stored, _) = payout(&api, registration.app_id).await.expect("app row");
    assert_eq!(stored, wallet.address());

    let order = order_receiver(&api, &key).await.order();
    assert_eq!(order["receiver"], wallet.address().to_checksum(None));

    let (ciphertext, nonce, name, url): (Vec<u8>, Vec<u8>, String, String) = sqlx::query_as(
        "SELECT webhook_secret, webhook_secret_nonce, name, webhook_url FROM apps WHERE id = $1",
    )
    .bind(Db(registration.app_id))
    .fetch_one(&api.db.superuser)
    .await
    .expect("app");
    assert_eq!((name.as_str(), url.as_str()), (APP_NAME, WEBHOOK_URL));
    let opened = open_webhook_secret(
        &webhook_key(),
        registration.app_id,
        &SealedSecret { ciphertext, nonce },
    )
    .expect("the stored secret opens under the app id");
    assert_eq!(*opened.reveal(), secret);

    let shown = format!("{registration:?}");
    for secret_text in [&page, &key, &secret] {
        assert!(!shown.contains(secret_text.as_str()), "{shown}");
        assert!(
            !logs().contains(secret_text.as_str()),
            "a secret reached a log line"
        );
    }
}

/// A payout change sets the app's wallet and moves its proven time forward: a new order pays the
/// new wallet.
#[tokio::test]
async fn a_payout_change_sets_the_proven_wallet() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let (_, proven_before) = payout(&api, app.id).await.expect("app");
    let page = change(&api, app.id).await;
    let wallet = PrivateKeySigner::random();
    let reply = prove_with(&api, &page, &wallet).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let (stored, proven_after) = payout(&api, app.id).await.expect("app");
    assert_eq!(stored, wallet.address());
    assert!(proven_after > proven_before);
    let order = order_receiver(&api, &app.key).await.order();
    assert_eq!(order["receiver"], wallet.address().to_checksum(None));
    assert!(!logs().contains(page.as_str()));
}

/// The message names the engine's origin, the page, the app, the engine's chain, the page's own
/// nonce of 128 bits, and the page's creation and expiry times. A page token holds 256 bits. Two
/// pages give two nonces, and no nonce is a part of its page token's stored hash.
#[tokio::test]
async fn the_message_names_the_page_and_its_app() {
    let api = TestApi::new().await;
    let registration = register(&api).await;
    let app = api.create_app().await;
    let wallet = PrivateKeySigner::random();
    let address = wallet.address().to_checksum(None);
    let mut nonces = Vec::new();
    for (page, statement) in [
        (
            token(&registration.page),
            format!(
                "Make this wallet the payout wallet of the new app {}. Every purchase in that \
                 app pays this wallet.",
                registration.app_id.as_uuid()
            ),
        ),
        (
            change(&api, app.id).await,
            format!(
                "Make this wallet the payout wallet of the app {} in place of its current one. \
                 Every purchase in that app from now on pays this wallet.",
                app.id.as_uuid()
            ),
        ),
    ] {
        let text = message(&api, &page, wallet.address()).await;
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines.len(), 11, "{text}");
        assert_eq!(
            lines[0],
            format!(
                "{} wants you to sign in with your Ethereum account:",
                api.origin
            )
        );
        assert_eq!(lines[1], address);
        assert_eq!(lines[2], "");
        assert_eq!(lines[3], statement);
        assert_eq!(lines[4], "");
        assert_eq!(lines[5], format!("URI: {}{PAGE_PATH}", api.origin));
        assert_eq!(lines[6], "Version: 1");
        assert_eq!(lines[7], format!("Chain ID: {}", CHAIN.get()));
        let nonce = lines[8].strip_prefix("Nonce: ").expect("nonce");
        assert!(is_lower_hex(nonce, NONCE_HEX_DIGITS), "{nonce}");
        let token_digits = page.strip_prefix(TOKEN_PREFIX).expect("token prefix");
        assert!(is_lower_hex(token_digits, TOKEN_HEX_DIGITS), "{page}");
        assert!(!alloy_primitives::hex::encode(sha256(&page)).contains(nonce));
        nonces.push(nonce.to_owned());
        let (issued, expires): (String, String) = sqlx::query_as(
            "SELECT to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
                 to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
             FROM payout_pages \
             WHERE token_hash = $1 AND expires_at - created_at = $2 * interval '1 second' \
                 AND date_trunc('second', created_at) = created_at",
        )
        .bind(Db(sha256(&page)))
        .bind(PAGE_LIFETIME_SECONDS)
        .fetch_one(&api.db.superuser)
        .await
        .expect("a page of whole seconds that lives 15 minutes");
        assert_eq!(lines[9], format!("Issued At: {issued}"));
        assert_eq!(lines[10], format!("Expiration Time: {expires}"));
    }
    assert_ne!(nonces[0], nonces[1]);
}

/// The page is one HTML file whose script is inline, served so that it is not cached, framed,
/// named in a `Referer`, or read as another type, under a policy that allows nothing it does not
/// name.
#[tokio::test]
async fn the_page_is_one_self_contained_html_file() {
    let api = TestApi::new().await;
    let response = api.get_request(PAGE_PATH).send().await.expect("page");
    assert_eq!(response.status().as_u16(), 200);
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(header("content-type"), "text/html; charset=utf-8");
    assert_eq!(header("cache-control"), "no-store");
    assert_eq!(header("referrer-policy"), "no-referrer");
    assert_eq!(header("x-frame-options"), "DENY");
    assert_eq!(header("x-content-type-options"), "nosniff");
    let policy = header("content-security-policy");
    assert!(policy.contains("default-src 'none'"), "{policy}");
    assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
    assert!(policy.contains("connect-src 'self'"), "{policy}");
    assert!(
        !policy.contains('*') && !policy.contains("http"),
        "{policy}"
    );
    let html = response.text().await.expect("html");
    assert!(
        !html.contains("src="),
        "the page loads nothing from outside"
    );
    for path in [
        MESSAGE_PATH,
        PROOF_PATH,
        "eth_requestAccounts",
        "personal_sign",
    ] {
        assert!(html.contains(path), "{path}");
    }
}

/// A page works once: a second proof, by the same wallet or another, changes nothing and gets the
/// reply a page that never existed gets, as does its message.
#[tokio::test]
async fn a_page_works_once() {
    let api = TestApi::new().await;
    let registration = register(&api).await;
    let page = token(&registration.page);
    let first = PrivateKeySigner::random();
    let text = message(&api, &page, first.address()).await;
    let signature = sign(&first, &text);
    assert_eq!(
        proof(&api, &page, first.address(), &signature).await.status,
        200
    );

    let never = format!("hp_{}", "0".repeat(64));
    let missing = proof(&api, &never, first.address(), &signature).await;
    assert_eq!(missing.code(404), "page_unavailable");
    assert_eq!(message_reply(&api, &never, first.address()).await, missing);
    assert_eq!(
        proof(&api, &page, first.address(), &signature).await,
        missing
    );
    let second = PrivateKeySigner::random();
    assert_eq!(message_reply(&api, &page, second.address()).await, missing);
    assert_eq!(
        proof(
            &api,
            &page,
            second.address(),
            &sign(
                &second,
                &text.replace(
                    &first.address().to_checksum(None),
                    &second.address().to_checksum(None),
                )
            )
        )
        .await,
        missing
    );
    assert_eq!(
        payout(&api, registration.app_id).await.map(|(w, _)| w),
        Some(first.address())
    );
    assert_eq!(app_count(&api).await, 1);
}

/// A page that expired by the database's clock changes nothing: one that expired before its
/// message, and one that expired while its proof read the chain.
#[tokio::test]
async fn an_expired_page_changes_nothing() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;

    let registration = register(&api).await;
    let page = token(&registration.page);
    let key = PrivateKeySigner::random();
    let text = message(&api, &page, key.address()).await;
    expire(&api, &page).await;
    assert_eq!(
        message_reply(&api, &page, key.address()).await.code(404),
        "page_unavailable"
    );
    let reply = proof(&api, &page, key.address(), &sign(&key, &text)).await;
    assert_eq!(reply.code(404), "page_unavailable");
    assert!(!used(&api, &page).await);
    assert_eq!(payout(&api, registration.app_id).await, None);

    // A wallet contract's proof reads the chain; the primary provider holds that read until the
    // test has expired the page.
    let registration = register(&api).await;
    let page = token(&registration.page);
    let wallet = chain.deploy_wallet(key.address()).await;
    let text = message(&api, &page, wallet).await;
    let signature = sign(&key, &text);
    let gate = Gate::new();
    chain
        .primary
        .hold_calls(&gate, |method, _| method == "eth_call");
    chain.primary.forget_calls();
    let held = proof(&api, &page, wallet, &signature);
    let expire_during = async {
        tokio::time::timeout(READ_WAIT, async {
            while chain.primary.calls("eth_call").is_empty() {
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .expect("the proof never read the chain");
        expire(&api, &page).await;
        gate.open();
    };
    let (reply, ()) = tokio::join!(held, expire_during);
    assert_eq!(reply.code(404), "page_unavailable");
    assert!(!used(&api, &page).await);
    assert_eq!(payout(&api, registration.app_id).await, None);
}

/// Of ten proofs of one page sent at once, each by its own wallet, exactly one changes
/// anything.
#[tokio::test]
async fn of_simultaneous_proofs_of_a_page_one_changes_anything() {
    let api = TestApi::new().await;
    let registration = register(&api).await;
    let page = token(&registration.page);
    let mut signed = Vec::new();
    for _ in 0..SIMULTANEOUS_PROOFS {
        let key = PrivateKeySigner::random();
        let text = message(&api, &page, key.address()).await;
        signed.push((key.address(), sign(&key, &text)));
    }
    let replies = join_all(
        signed
            .iter()
            .map(|(address, signature)| proof(&api, &page, *address, signature)),
    )
    .await;
    let winners: Vec<Address> = signed
        .iter()
        .zip(&replies)
        .filter(|(_, reply)| reply.status == 200)
        .map(|((address, _), _)| *address)
        .collect();
    assert_eq!(winners.len(), 1, "{replies:?}");
    for reply in replies.iter().filter(|reply| reply.status != 200) {
        assert_eq!(reply.code(404), "page_unavailable");
    }
    assert_eq!(
        payout(&api, registration.app_id).await.map(|(w, _)| w),
        Some(winners[0])
    );
    assert_eq!(app_count(&api).await, 1);
}

/// A message signed for one page proves nothing on another: a registration's message on a
/// payout change, and one change page's message on a later change page of the same app and on a
/// change page of another app. The first change page's message is fetched while that page is
/// open, before the later change page closes it. The later page then changes its own app only.
#[tokio::test]
async fn a_message_of_one_page_proves_nothing_on_another() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let registration = register(&api).await;
    let app = api.create_app().await;
    let other_app = api.create_app().await;
    let key = PrivateKeySigner::random();
    let first_change = change(&api, app.id).await;
    let registration_text = message(&api, &token(&registration.page), key.address()).await;
    let first_text = message(&api, &first_change, key.address()).await;
    let second_change = change(&api, app.id).await;
    let other_app_change = change(&api, other_app.id).await;
    for (text, other_page) in [
        (&registration_text, &second_change),
        (&first_text, &second_change),
        (&first_text, &other_app_change),
    ] {
        let reply = proof(&api, other_page, key.address(), &sign(&key, text)).await;
        assert_eq!(reply.code(422), "wallet_not_proven");
        assert!(!used(&api, other_page).await);
    }
    assert_eq!(payout(&api, app.id).await.map(|(w, _)| w), Some(app.payout));
    assert_eq!(payout(&api, registration.app_id).await, None);

    assert_eq!(prove_with(&api, &second_change, &key).await.status, 200);
    assert_eq!(
        payout(&api, app.id).await.map(|(w, _)| w),
        Some(key.address())
    );
    assert_eq!(
        payout(&api, other_app.id).await.map(|(w, _)| w),
        Some(other_app.payout)
    );
    assert_eq!(payout(&api, registration.app_id).await, None);
}

/// A change page's `used_at` and `expires_at`, as Unix seconds.
async fn page_times(api: &TestApi, token: &str) -> (Option<f64>, f64) {
    sqlx::query_as(
        "SELECT extract(epoch FROM used_at)::float8, extract(epoch FROM expires_at)::float8 \
         FROM payout_pages WHERE token_hash = $1",
    )
    .bind(Db(sha256(token)))
    .fetch_one(&api.db.superuser)
    .await
    .expect("page")
}

/// The change pages of `app` that are neither used nor expired.
async fn open_change_pages(api: &TestApi, app: AppId) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM payout_pages \
         WHERE app_id = $1 AND name IS NULL AND used_at IS NULL AND expires_at > now()",
    )
    .bind(Db(app))
    .fetch_one(&api.db.superuser)
    .await
    .expect("count")
}

/// A payout change closes the app's older change pages that are neither used nor expired. On
/// both routes, the older page gets the reply an expired page gets, and its proof changes no
/// wallet; the newer page works. A used page and an expired page of the app keep their times,
/// and a change page of another app stays open.
#[tokio::test]
async fn a_payout_change_closes_the_older_change_pages_of_its_app() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let other_app = api.create_app().await;
    let first = PrivateKeySigner::random();
    let used_page = change(&api, app.id).await;
    assert_eq!(prove_with(&api, &used_page, &first).await.status, 200);
    let expired_page = change(&api, app.id).await;
    expire(&api, &expired_page).await;
    let other_app_page = change(&api, other_app.id).await;
    let older = change(&api, app.id).await;
    let second = PrivateKeySigner::random();
    let older_text = message(&api, &older, second.address()).await;
    let used_times = page_times(&api, &used_page).await;
    let expired_times = page_times(&api, &expired_page).await;

    let newer = change(&api, app.id).await;
    let signature = sign(&second, &older_text);
    let on_older = proof(&api, &older, second.address(), &signature).await;
    let on_expired = proof(&api, &expired_page, second.address(), &signature).await;
    assert_eq!(on_older.code(404), "page_unavailable");
    assert_eq!(on_older, on_expired);
    assert_eq!(
        message_reply(&api, &older, second.address()).await,
        message_reply(&api, &expired_page, second.address()).await
    );
    assert_eq!(
        payout(&api, app.id).await.map(|(w, _)| w),
        Some(first.address())
    );
    assert_eq!(page_times(&api, &used_page).await, used_times);
    assert_eq!(page_times(&api, &expired_page).await, expired_times);
    assert!(!used(&api, &other_app_page).await);
    assert_eq!(open_change_pages(&api, other_app.id).await, 1);
    assert_eq!(open_change_pages(&api, app.id).await, 1);

    assert_eq!(prove_with(&api, &newer, &second).await.status, 200);
    assert_eq!(
        payout(&api, app.id).await.map(|(w, _)| w),
        Some(second.address())
    );
    assert_eq!(
        payout(&api, other_app.id).await.map(|(w, _)| w),
        Some(other_app.payout)
    );
}

/// A payout change never closes a registration page. The test writes an app row with the id of an
/// open registration page, as only that page's proof would, and opens a change page for that app:
/// the registration page stays open.
#[tokio::test]
async fn a_payout_change_leaves_a_registration_page_of_its_app_id_open() {
    let api = TestApi::new().await;
    let registration = register(&api).await;
    let page = token(&registration.page);
    sqlx::query(
        "INSERT INTO apps (id, name, payout_wallet, payout_wallet_proven_at, webhook_url, \
             api_key_hash, webhook_secret, webhook_secret_nonce) \
         SELECT app_id, name, $2, now(), webhook_url, api_key_hash, webhook_secret, \
             webhook_secret_nonce \
         FROM payout_pages WHERE token_hash = $1",
    )
    .bind(Db(sha256(&page)))
    .bind(Db(PrivateKeySigner::random().address()))
    .execute(&api.db.superuser)
    .await
    .expect("an app row with the registration's id");
    change(&api, registration.app_id).await;
    assert!(!used(&api, &page).await);
    let key = PrivateKeySigner::random();
    assert_eq!(message_reply(&api, &page, key.address()).await.status, 200);
}

/// Two payout changes of one app at one moment leave one open change page of the app. The test
/// holds a row lock on the app's open change page, and lets it go once both changes wait for a
/// lock, so both are under way before either commits.
#[tokio::test]
async fn two_payout_changes_at_one_moment_leave_one_open_page() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let first = change(&api, app.id).await;
    let mut holder = api.db.superuser.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM payout_pages WHERE token_hash = $1 FOR UPDATE")
        .bind(Db(sha256(&first)))
        .execute(&mut *holder)
        .await
        .expect("lock the page's row");
    let release = async {
        let deadline = tokio::time::Instant::now() + READ_WAIT;
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND usename = $1 \
                     AND wait_event_type = 'Lock'",
            )
            .bind(honist_db::WORKER_ROLE)
            .fetch_one(&api.db.superuser)
            .await
            .expect("pg_stat_activity");
            if waiting == 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{waiting} payout changes wait for a lock after {READ_WAIT:?}"
            );
            tokio::time::sleep(POLL).await;
        }
        holder.rollback().await.expect("rollback");
    };
    let (one, two, ()) = tokio::join!(
        start_payout_change(
            &api.db.worker_pool,
            &api.origin,
            DEFAULT_PAGE_LIFETIME,
            app.id
        ),
        start_payout_change(
            &api.db.worker_pool,
            &api.origin,
            DEFAULT_PAGE_LIFETIME,
            app.id
        ),
        release,
    );
    one.expect("the first payout change");
    two.expect("the second payout change");
    assert_eq!(open_change_pages(&api, app.id).await, 1);
    assert!(used(&api, &first).await);
}

/// A payout change whose new page the database refuses closes nothing: the older page stays open
/// and works.
#[tokio::test]
async fn a_payout_change_that_fails_leaves_the_older_page_open() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let older = change(&api, app.id).await;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_page() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'this test refuses a new payout page'; END $$; \
         CREATE TRIGGER refuse_page BEFORE INSERT ON payout_pages FOR EACH ROW \
         EXECUTE FUNCTION refuse_page()",
    )
    .execute(&api.db.superuser)
    .await
    .expect("refuse new pages");
    let refused = start_payout_change(
        &api.db.worker_pool,
        &api.origin,
        DEFAULT_PAGE_LIFETIME,
        app.id,
    )
    .await;
    assert!(refused.is_err(), "the database refused no page");
    assert!(!used(&api, &older).await);
    let key = PrivateKeySigner::random();
    assert_eq!(prove_with(&api, &older, &key).await.status, 200);
}

/// A failed proof changes no row: no app row and no used mark, for a signature by another key, a
/// message the client sent, and a wallet that is a token or a checkout contract of any chain,
/// retired or not. A payout change to a token keeps the app's wallet.
#[tokio::test]
async fn a_failed_proof_changes_no_row() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let registration = register(&api).await;
    let page = token(&registration.page);
    let key = PrivateKeySigner::random();
    let text = message(&api, &page, key.address()).await;

    let stranger = PrivateKeySigner::random();
    let reply = proof(&api, &page, key.address(), &sign(&stranger, &text)).await;
    assert_eq!(reply.code(422), "wallet_not_proven");

    // The engine checks its own message only: a message the client sends, and its signature,
    // are refused.
    let own_text = format!("{text}\nResources:\n- https://evil.example/");
    let reply = post_json(
        &api,
        PROOF_PATH,
        &json!({
            "page": page,
            "address": key.address().to_checksum(None),
            "signature": alloy_primitives::hex::encode_prefixed(sign(&key, &own_text)),
            "message": own_text,
        }),
    )
    .await;
    assert_eq!(reply.code(400), "invalid_body");
    assert!(!reply.text().contains(page.as_str()));

    let token_key = PrivateKeySigner::random();
    insert_token(&api.db, CHAIN, token_key.address()).await;
    let contract_key = PrivateKeySigner::random();
    insert_contract(&api.db, CHAIN, contract_key.address(), SIGNER).await;
    let other_chain_token = PrivateKeySigner::random();
    insert_token(&api.db, OTHER_CHAIN, other_chain_token.address()).await;
    let other_chain_contract = PrivateKeySigner::random();
    insert_contract(&api.db, OTHER_CHAIN, other_chain_contract.address(), SIGNER).await;
    let retired = PrivateKeySigner::random();
    let retired_id = insert_contract(&api.db, CHAIN, retired.address(), SIGNER).await;
    set_contract_time(&api.db, retired_id, "retired_at").await;
    for (what, contract) in [
        ("a token", &token_key),
        ("a checkout contract", &contract_key),
        ("a token of another chain", &other_chain_token),
        (
            "a checkout contract of another chain",
            &other_chain_contract,
        ),
        ("a retired checkout contract", &retired),
    ] {
        let reply = prove_with(&api, &page, contract).await;
        assert_eq!(reply.code(422), "payout_wallet_refused", "{what}");
    }

    assert!(!used(&api, &page).await);
    assert_eq!(payout(&api, registration.app_id).await, None);
    assert_eq!(app_count(&api).await, 0);
    assert_ne!(CONTRACT, key.address());

    let app = api.create_app().await;
    let change_page = change(&api, app.id).await;
    let reply = prove_with(&api, &change_page, &other_chain_token).await;
    assert_eq!(reply.code(422), "payout_wallet_refused");
    assert!(!used(&api, &change_page).await);
    assert_eq!(payout(&api, app.id).await.map(|(w, _)| w), Some(app.payout));
}

/// A webhook URL that is not `https://`, or `http://` to a loopback host, is refused before
/// anything is stored: among them a host that only holds the word localhost, the unspecified
/// address, an IPv4 address inside IPv6, a loopback address as a user name, and no host.
#[tokio::test]
async fn a_disallowed_webhook_url_is_refused_before_anything_is_stored() {
    let api = TestApi::new().await;
    for url in [
        "http://shop.example/hook",
        "http://10.0.0.1/hook",
        "http://127.0.0.1.shop.example/hook",
        "http://notlocalhost/hook",
        "http://localhost.evil.example/",
        "http://evil-localhost/",
        "http://localhost.:80/",
        "http://0.0.0.0/",
        "http://[::ffff:127.0.0.1]/",
        "http://127.0.0.1@evil.example/",
        "http://evil.example\\@127.0.0.1/",
        "ftp://shop.example/hook",
        "ftp://localhost/",
        "ws://localhost/",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "https:",
        "https://",
        "//shop.example/hook",
        "shop.example/hook",
        "",
    ] {
        let refused = start_registration(
            &api.db.worker_pool,
            &api.origin,
            DEFAULT_PAGE_LIFETIME,
            &webhook_key(),
            APP_NAME,
            url,
        )
        .await;
        assert!(matches!(refused, Err(StartError::WebhookUrl)), "{url}");
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM payout_pages")
        .fetch_one(&api.db.superuser)
        .await
        .expect("count");
    assert_eq!(stored, 0);
    for url in [
        "https://shop.example/hook",
        "http://127.0.0.1:8080/hook",
        "http://127.1.2.3/hook",
        "http://localhost/hook",
        "http://[::1]:8080/hook",
    ] {
        start_registration(
            &api.db.worker_pool,
            &api.origin,
            DEFAULT_PAGE_LIFETIME,
            &webhook_key(),
            APP_NAME,
            url,
        )
        .await
        .unwrap_or_else(|e| panic!("{url}: {e}"));
    }
    assert!(matches!(
        start_payout_change(
            &api.db.worker_pool,
            &api.origin,
            DEFAULT_PAGE_LIFETIME,
            AppId::from_uuid(uuid::Uuid::now_v7())
        )
        .await,
        Err(StartError::NoSuchApp)
    ));
}

/// No API key route changes a payout wallet: neither a field in an order's body, nor a route the
/// API does not have, nor the API key in place of a page token. `honist_http` cannot write one.
#[tokio::test]
async fn no_api_key_route_changes_a_payout_wallet() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let before = payout(&api, app.id).await;
    let wallet = PrivateKeySigner::random();
    let wallet_text = wallet.address().to_checksum(None);

    let mut body = api.purchase("user-1", ONE_USDC);
    body["payout_wallet"] = json!(wallet_text);
    let request_id = uuid::Uuid::now_v7().to_string();
    let reply = api.post_order(&app.key, Some(&request_id), &body).await;
    assert_eq!(reply.code(400), "invalid_body");
    for (method, path) in [
        (
            reqwest::Method::PATCH,
            format!("/v1/apps/{}", app.id.as_uuid()),
        ),
        (
            reqwest::Method::PUT,
            format!("/v1/apps/{}", app.id.as_uuid()),
        ),
        (reqwest::Method::POST, "/v1/payout-wallet".to_owned()),
        (reqwest::Method::POST, PAGE_PATH.to_owned()),
    ] {
        let reply = api
            .send(
                api.request(method, &path)
                    .bearer_auth(&app.key)
                    .header("content-type", "application/json")
                    .body(json!({"payout_wallet": wallet_text}).to_string()),
            )
            .await;
        assert!(matches!(reply.status, 404 | 405), "{path}: {reply:?}");
    }
    let text = format!("payout wallet {wallet_text}");
    let reply = api
        .send(
            api.post(PROOF_PATH)
                .bearer_auth(&app.key)
                .header("content-type", "application/json")
                .body(
                    json!({
                        "page": app.key,
                        "address": wallet_text,
                        "signature": alloy_primitives::hex::encode_prefixed(sign(&wallet, &text)),
                    })
                    .to_string(),
                ),
        )
        .await;
    assert_eq!(reply.code(404), "page_unavailable");
    assert_eq!(payout(&api, app.id).await, before);

    let mut tx = api.db.http.begin(app.id).await.expect("begin");
    let write = sqlx::query("UPDATE apps SET payout_wallet = $2 WHERE id = $1")
        .bind(Db(app.id))
        .bind(Db(wallet.address()))
        .execute(&mut *tx)
        .await;
    let error = write.expect_err("honist_http writes no payout wallet");
    assert_eq!(
        error.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("42501")
    );
}

/// A page lifetime lies from `MIN_PAGE_LIFETIME`, one second, to `MAX_PAGE_LIFETIME`, a day, both
/// included: `PageLifetime` refuses a nanosecond and a second outside each bound. Between them it
/// counts whole seconds: 1.999 seconds is a lifetime of 1 second, and a day less a millisecond is
/// one of 86399 seconds.
#[test]
fn a_page_lifetime_is_whole_seconds_from_a_second_to_a_day() {
    const NANOSECOND: Duration = Duration::from_nanos(1);
    const SECOND: Duration = Duration::from_secs(1);
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    assert_eq!((MIN_PAGE_LIFETIME, MAX_PAGE_LIFETIME), (SECOND, DAY));
    for outside in [
        Duration::ZERO,
        MIN_PAGE_LIFETIME - NANOSECOND,
        MAX_PAGE_LIFETIME + NANOSECOND,
        MAX_PAGE_LIFETIME + SECOND,
        Duration::MAX,
    ] {
        assert_eq!(PageLifetime::new(outside), None, "{outside:?}");
    }
    for (inside, seconds) in [
        (MIN_PAGE_LIFETIME, 1),
        (Duration::from_millis(1_999), 1),
        (Duration::from_millis(86_399_999), 86_399),
        (MAX_PAGE_LIFETIME, 86_400),
    ] {
        let lifetime = PageLifetime::new(inside).expect("a lifetime within the bounds");
        assert_eq!(lifetime.seconds(), seconds, "{inside:?}");
    }
}

/// A page lives from one second to `MAX_PAGE_LIFETIME`. A lifetime under a second, one second over
/// the bound, or past what a duration in seconds holds is refused for a registration and for a
/// payout change before anything is stored. A page of exactly the bound gives its message and
/// takes its proof, for a registration and for a change.
#[tokio::test]
async fn a_page_lives_at_most_a_day() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    for lifetime in [
        Duration::ZERO,
        Duration::from_millis(999),
        MAX_PAGE_LIFETIME + Duration::from_secs(1),
        Duration::from_secs(u64::MAX),
    ] {
        let registration = start_registration(
            &api.db.worker_pool,
            &api.origin,
            lifetime,
            &webhook_key(),
            APP_NAME,
            WEBHOOK_URL,
        )
        .await;
        assert!(
            matches!(registration, Err(StartError::Lifetime)),
            "{lifetime:?}"
        );
        let change = start_payout_change(&api.db.worker_pool, &api.origin, lifetime, app.id).await;
        assert!(matches!(change, Err(StartError::Lifetime)), "{lifetime:?}");
    }
    assert_eq!(page_count(&api).await, 0);

    let registration = start_registration(
        &api.db.worker_pool,
        &api.origin,
        MAX_PAGE_LIFETIME,
        &webhook_key(),
        APP_NAME,
        WEBHOOK_URL,
    )
    .await
    .expect("a registration that lives the longest");
    let change_page =
        start_payout_change(&api.db.worker_pool, &api.origin, MAX_PAGE_LIFETIME, app.id)
            .await
            .expect("a payout change that lives the longest");
    let longest: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM payout_pages WHERE expires_at - created_at = $1 * interval '1 second'",
    )
    .bind(i64::try_from(MAX_PAGE_LIFETIME.as_secs()).expect("seconds"))
    .fetch_one(&api.db.superuser)
    .await
    .expect("count");
    assert_eq!(longest, 2);

    let first = PrivateKeySigner::random();
    let reply = prove_with(&api, &token(&registration.page), &first).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        payout(&api, registration.app_id).await.map(|(w, _)| w),
        Some(first.address())
    );
    let second = PrivateKeySigner::random();
    let reply = prove_with(&api, &token(&change_page), &second).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        payout(&api, app.id).await.map(|(w, _)| w),
        Some(second.address())
    );
}

/// Each route reads a body up to its own bound, `MAX_MESSAGE_BODY_BYTES` for the message route and
/// `MAX_PROOF_BODY_BYTES` for the proof route. A body one byte over is `body_too_large` before
/// any database statement or provider call; a body at the bound works. A signature that fills
/// most of the proof route's bound reaches the chain and proves nothing.
#[tokio::test]
async fn each_route_reads_a_body_up_to_its_own_bound() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let app = api.create_app().await;
    let page = change(&api, app.id).await;
    let key = PrivateKeySigner::random();
    let address = key.address().to_checksum(None);
    let text = message(&api, &page, key.address()).await;
    let message_body = json!({"page": page, "address": address});
    let proof_body = json!({
        "page": page,
        "address": address,
        "signature": hex::encode_prefixed(sign(&key, &text)),
    });
    for (path, body, bound) in [
        (MESSAGE_PATH, &message_body, MAX_MESSAGE_BODY_BYTES),
        (PROOF_PATH, &proof_body, MAX_PROOF_BODY_BYTES),
    ] {
        let backends = api.run_time_backends().await;
        for length in [bound + 1, 2 * bound] {
            let reply = post_raw(&api, path, padded(body, length)).await;
            assert_eq!(reply.code(413), "body_too_large", "{path} {length}");
            assert!(reply.text().contains(&bound.to_string()), "{reply:?}");
        }
        assert_eq!(
            api.run_time_backends().await,
            backends,
            "{path}: a body over the bound reached the database"
        );
        for proxy in [&chain.primary, &chain.secondary] {
            assert!(proxy.calls("eth_chainId").is_empty(), "{path}");
            assert!(proxy.calls("eth_call").is_empty(), "{path}");
        }
        let reply = post_raw(&api, path, padded(body, bound)).await;
        assert_eq!(reply.status, 200, "{path}: {reply:?}");
    }
    assert_eq!(
        payout(&api, app.id).await.map(|(w, _)| w),
        Some(key.address())
    );

    let other_page = change(&api, app.id).await;
    let reply = proof(
        &api,
        &other_page,
        key.address(),
        &[0x5a; LARGE_SIGNATURE_BYTES],
    )
    .await;
    assert_eq!(reply.code(422), "wallet_not_proven");
    assert!(!used(&api, &other_page).await);
}

/// No reply, error, `Debug` output, or log line at info level or above holds any part of a
/// provider URL. Two URLs each end in a secret, and each provider fails in every way the proof
/// tests build, one of them an HTTP error whose body quotes the URL's path.
#[tokio::test]
async fn no_reply_error_or_log_line_holds_a_provider_url() {
    let chain = Chain::start().await;
    let providers = Providers::new(
        chain.primary.url.join(PRIMARY_URL_SECRET).expect("url"),
        chain.secondary.url.join(SECONDARY_URL_SECRET).expect("url"),
    )
    .expect("two providers");
    let logs = ThreadLogs::capture(Level::INFO);
    let api = TestApi::with_providers(providers.clone()).await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let page = token(&register(&api).await.page);
    let route_signature = sign(&owner, &message(&api, &page, wallet).await);
    let proof_message = fixed_message(wallet);
    let proof_signature = sign(&owner, &proof_message.text());
    // The URLs reach the nodes.
    assert_eq!(
        prove(&providers, &proof_message, &proof_signature).await,
        Ok(Proof::Contract)
    );

    let mut shown = vec![format!("{providers:?}")];
    for (what, fail) in provider_failures() {
        for (proxy, name) in [
            (&chain.primary, ProviderName::Primary),
            (&chain.secondary, ProviderName::Secondary),
        ] {
            fail(proxy);
            let reply = proof(&api, &page, wallet, &route_signature).await;
            assert_eq!(reply.code(503), "providers_unavailable", "{what} {name}");
            let error = prove(&providers, &proof_message, &proof_signature).await;
            assert_eq!(
                error,
                Err(ProofError::ProviderUnavailable(name)),
                "{what} {name}"
            );
            shown.extend([reply.text(), format!("{error:?}")]);
            if let Err(error) = error {
                shown.push(error.to_string());
            }
            proxy.pass();
        }
    }
    let logged = logs.text();
    assert!(
        logged.contains("a node provider gave no answer to a wallet proof call"),
        "the capture saw no failure"
    );
    for secret in [PRIMARY_URL_SECRET, SECONDARY_URL_SECRET] {
        for text in &shown {
            assert!(!text.contains(secret), "{text}");
        }
        assert!(!logged.contains(secret), "a log line holds a provider URL");
    }
}

/// The routes take an address in either case of its hex digits, with its EIP-55 checksum or a
/// wrong one, and give one message and one proof for all of them. Any other shape is
/// `invalid_body` on both routes and leaves the page unused.
#[tokio::test]
async fn an_address_in_any_case_is_one_wallet() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let key = loop {
        let key = PrivateKeySigner::random();
        let checksum = key.address().to_checksum(None);
        let letters = || checksum.chars().skip(2).filter(char::is_ascii_alphabetic);
        if letters().any(|c| c.is_ascii_uppercase()) && letters().any(|c| c.is_ascii_lowercase()) {
            break key;
        }
    };
    let checksummed = key.address().to_checksum(None);
    let digits = &checksummed[2..];
    let letter = digits
        .find(|c: char| c.is_ascii_alphabetic())
        .expect("a letter");
    let flipped = digits[letter..=letter]
        .chars()
        .map(|c| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect::<String>();
    let wrong_checksum = format!("0x{}{flipped}{}", &digits[..letter], &digits[letter + 1..]);
    for (what, form) in [
        ("its checksum", checksummed.clone()),
        ("lower case", format!("0x{}", digits.to_lowercase())),
        ("upper case", format!("0x{}", digits.to_uppercase())),
        ("a wrong checksum", wrong_checksum),
    ] {
        let page = change(&api, app.id).await;
        let reply = post_json(&api, MESSAGE_PATH, &json!({"page": page, "address": form})).await;
        assert_eq!(reply.status, 200, "{what}: {reply:?}");
        let text = reply.json()["message"]
            .as_str()
            .expect("message")
            .to_owned();
        assert_eq!(text.lines().nth(1), Some(checksummed.as_str()), "{what}");
        let reply = post_json(
            &api,
            PROOF_PATH,
            &json!({
                "page": page,
                "address": form,
                "signature": hex::encode_prefixed(sign(&key, &text)),
            }),
        )
        .await;
        assert_eq!(reply.status, 200, "{what}: {reply:?}");
        assert_eq!(
            payout(&api, app.id).await.map(|(w, _)| w),
            Some(key.address()),
            "{what}"
        );
    }
    for (what, form) in [
        ("no 0x", digits.to_owned()),
        ("0X", format!("0X{digits}")),
        ("41 digits", format!("{checksummed}0")),
        ("39 digits", checksummed[..checksummed.len() - 1].to_owned()),
        ("a g", format!("{}g", &checksummed[..checksummed.len() - 1])),
        ("a space before", format!(" {checksummed}")),
        ("a space after", format!("{checksummed} ")),
        ("0x only", "0x".to_owned()),
        ("empty", String::new()),
    ] {
        let page = change(&api, app.id).await;
        let reply = post_json(&api, MESSAGE_PATH, &json!({"page": page, "address": form})).await;
        assert_eq!(reply.code(400), "invalid_body", "{what}");
        let reply = post_json(
            &api,
            PROOF_PATH,
            &json!({"page": page, "address": form, "signature": hex::encode_prefixed([0u8; 65])}),
        )
        .await;
        assert_eq!(reply.code(400), "invalid_body", "{what}");
        assert!(!used(&api, &page).await, "{what}");
    }
}

/// Sets the proofs the page of `token` has taken back to none, so a test that tries more ways to
/// fail than a page takes proofs can go on with the same page.
async fn fresh_attempts(api: &TestApi, token: &str) {
    sqlx::query("UPDATE payout_pages SET proof_attempts = 0 WHERE token_hash = $1")
        .bind(Db(sha256(token)))
        .execute(&api.db.superuser)
        .await
        .expect("page");
}

/// A proof the providers cannot settle is refused and leaves the page unused, and the page works
/// once they answer again. The test tries more ways than a page takes proofs, so it sets the
/// page's count back to none before each proof. A revert, told by code 3 or by geth's message, is `wallet_not_proven`.
/// Any other error answer, a provider that drops or refuses the request, and two providers that
/// disagree are `providers_unavailable`, whichever provider it is.
#[tokio::test]
async fn a_proof_the_providers_cannot_settle_is_refused_and_leaves_the_page_unused() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let registration = register(&api).await;
    let page = token(&registration.page);
    let text = message(&api, &page, wallet).await;
    let signature = sign(&owner, &text);
    let healthy = || {
        chain.primary.pass();
        chain.secondary.pass();
    };

    for (what, code, error, status, refusal) in [
        (
            "a revert by its code",
            3,
            "something else",
            422,
            "wallet_not_proven",
        ),
        (
            "a revert by geth's message",
            -32000,
            "execution reverted: no",
            422,
            "wallet_not_proven",
        ),
        (
            "out of gas",
            -32000,
            "out of gas",
            503,
            "providers_unavailable",
        ),
        (
            "a request limit",
            -32005,
            "request limit reached",
            503,
            "providers_unavailable",
        ),
        (
            "invalid params",
            -32602,
            "invalid params",
            503,
            "providers_unavailable",
        ),
        (
            "a revert in hardhat's words",
            -32603,
            "VM Exception while processing transaction: revert",
            503,
            "providers_unavailable",
        ),
    ] {
        for proxy in [&chain.primary, &chain.secondary] {
            proxy.rewrite_answers(move |method, _, answer| {
                if method == "eth_call" {
                    *answer = json!({
                        "jsonrpc": "2.0",
                        "id": answer["id"].clone(),
                        "error": {"code": code, "message": error},
                    });
                }
            });
        }
        fresh_attempts(&api, &page).await;
        let reply = proof(&api, &page, wallet, &signature).await;
        assert_eq!(reply.code(status), refusal, "{what}");
        assert!(!used(&api, &page).await, "{what}");
        healthy();
    }

    // A stranger's signature, so the honest provider answers that it is not valid.
    let stranger = sign(&PrivateKeySigner::random(), &text);
    let magic_word = format!("0x1626ba7e{}", "0".repeat(56));
    for (bad, good) in [
        (&chain.primary, &chain.secondary),
        (&chain.secondary, &chain.primary),
    ] {
        for what in ["drop", "refuse", "disagree"] {
            match what {
                "drop" => bad.set(Behavior::Drop),
                "refuse" => bad.set(Behavior::Refuse(503)),
                _ => {
                    let magic_word = magic_word.clone();
                    bad.rewrite(move |method, _, result| {
                        if method == "eth_call" {
                            *result = json!(magic_word);
                        }
                    });
                }
            }
            fresh_attempts(&api, &page).await;
            let reply = proof(&api, &page, wallet, &stranger).await;
            assert_eq!(reply.code(503), "providers_unavailable", "{what}");
            assert!(!used(&api, &page).await, "{what}");
            bad.pass();
            good.pass();
        }
    }
    assert_eq!(app_count(&api).await, 0);
    fresh_attempts(&api, &page).await;
    let reply = proof(&api, &page, wallet, &signature).await;
    assert_eq!(reply.status, 200, "{reply:?}");
}

/// The same proof of a wallet contract sent many times at once, while the primary provider holds
/// each copy's chain read until every copy has reached it, changes the rows once: one copy
/// succeeds and every other gets the reply of a missing page.
#[tokio::test]
async fn the_same_proof_sent_at_once_changes_the_rows_once() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let registration = register(&api).await;
    let page = token(&registration.page);
    let signature = sign(&owner, &message(&api, &page, wallet).await);
    let gate = Gate::new();
    chain
        .primary
        .hold_calls(&gate, |method, _| method == "eth_call");
    let sent = join_all((0..SIMULTANEOUS_PROOFS).map(|_| proof(&api, &page, wallet, &signature)));
    tokio::pin!(sent);
    // The gate opens once every copy's chain read is at it. Replies that all come back before that
    // end the wait too, so the assertions below judge a copy that never reads the chain.
    let replies = tokio::select! {
        replies = &mut sent => replies,
        () = gate.arrived(SIMULTANEOUS_PROOFS) => {
            gate.open();
            sent.await
        }
    };
    chain.primary.pass();
    let (won, lost): (Vec<&Reply>, Vec<&Reply>) =
        replies.iter().partition(|reply| reply.status == 200);
    assert_eq!(won.len(), 1, "{replies:?}");
    for reply in lost {
        assert_eq!(reply.code(404), "page_unavailable");
    }
    assert_eq!(
        payout(&api, registration.app_id).await.map(|(w, _)| w),
        Some(wallet)
    );
    assert_eq!(app_count(&api).await, 1);
}

/// A body may hold no field but its route's own: an app, an app id, or a payout wallet named in
/// it is `invalid_body` on both routes, and so are a message on the message route, a field
/// written twice, and a body of another shape. The page stays unused and then works.
#[tokio::test]
async fn a_body_may_hold_no_field_but_its_own() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let other = api.create_app().await;
    let page = change(&api, app.id).await;
    let key = PrivateKeySigner::random();
    let text = message(&api, &page, key.address()).await;
    let signature = hex::encode_prefixed(sign(&key, &text));
    let address = key.address().to_checksum(None);
    for (name, value) in [
        ("app_id", json!(other.id.as_uuid())),
        ("app", json!(other.id.as_uuid())),
        ("payout_wallet", json!(address)),
    ] {
        let mut body = json!({"page": page, "address": address, "signature": signature});
        body[name] = value.clone();
        let reply = post_json(&api, PROOF_PATH, &body).await;
        assert_eq!(reply.code(400), "invalid_body", "{name}");
        assert!(!reply.text().contains(&page), "{name}");
        let mut body = json!({"page": page, "address": address});
        body[name] = value;
        let reply = post_json(&api, MESSAGE_PATH, &body).await;
        assert_eq!(reply.code(400), "invalid_body", "message route {name}");
    }
    let reply = post_json(
        &api,
        MESSAGE_PATH,
        &json!({"page": page, "address": address, "message": text}),
    )
    .await;
    assert_eq!(reply.code(400), "invalid_body");
    let twice = format!(
        r#"{{"page":"{page}","page":"{page}","address":"{address}","signature":"{signature}"}}"#
    );
    let reply = post_raw(&api, PROOF_PATH, twice.into_bytes()).await;
    assert_eq!(reply.code(400), "invalid_body");
    for body in ["", "null", "[]", "{}", "\"x\"", "{\"page\": 5}", "not json"] {
        for path in [MESSAGE_PATH, PROOF_PATH] {
            let reply = post_raw(&api, path, body.as_bytes().to_vec()).await;
            assert_eq!(reply.code(400), "invalid_body", "{path} {body:?}");
        }
    }
    assert!(!used(&api, &page).await);
    assert_eq!(payout(&api, app.id).await.map(|(w, _)| w), Some(app.payout));
    let reply = post_json(
        &api,
        PROOF_PATH,
        &json!({"page": page, "address": address, "signature": signature}),
    )
    .await;
    assert_eq!(reply.status, 200, "{reply:?}");
}

/// A token of any other shape gets the reply of a missing page on both routes, the same reply a
/// used or an expired page's token gets, so no reply tells a page's state. A token that is not a
/// string is `invalid_body`.
#[tokio::test]
async fn a_token_of_any_other_shape_gets_the_reply_of_a_missing_page() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let used_page = change(&api, app.id).await;
    let key = PrivateKeySigner::random();
    assert_eq!(prove_with(&api, &used_page, &key).await.status, 200);
    // Opened after the proof, since a new change page closes the app's open ones.
    let expired_page = change(&api, app.id).await;
    expire(&api, &expired_page).await;
    let signature = sign(&key, "anything");
    let zeros = "0".repeat(TOKEN_HEX_DIGITS);
    let shapes = [
        format!("{TOKEN_PREFIX}{zeros}"),
        String::new(),
        TOKEN_PREFIX.to_owned(),
        format!("{TOKEN_PREFIX}{}", &zeros[1..]),
        format!("HP_{zeros}"),
        format!("{TOKEN_PREFIX}{}", "\u{e9}".repeat(TOKEN_HEX_DIGITS / 2)),
        "x".repeat(LONG_TOKEN_CHARS),
        "\u{0}".to_owned(),
        used_page.clone(),
        expired_page.clone(),
        used_page.to_uppercase(),
        format!(" {used_page}"),
        format!("{used_page} "),
    ];
    let mut proof_replies = Vec::new();
    let mut message_replies = Vec::new();
    for shape in &shapes {
        proof_replies.push(proof(&api, shape, key.address(), &signature).await);
        message_replies.push(message_reply(&api, shape, key.address()).await);
    }
    for replies in [&proof_replies, &message_replies] {
        assert_eq!(replies[0].code(404), "page_unavailable");
        for (shape, reply) in shapes.iter().zip(replies) {
            assert_eq!(*reply, replies[0], "{shape:?}");
        }
    }
    for page in [json!(5), json!(null), json!(["a"]), json!({"a": 1})] {
        let reply = post_json(
            &api,
            PROOF_PATH,
            &json!({"page": page, "address": key.address().to_checksum(None), "signature": "0x00"}),
        )
        .await;
        assert_eq!(reply.code(400), "invalid_body", "{page}");
    }
}

/// A proof without a live page reaches no provider and keeps no connection: a page that never
/// existed, a used one, and an expired one, with a key's, a wallet's, and an ERC-6492 signature,
/// and then `BURST_OF_PROOFS` proofs of missing pages at once, past the 16 public requests the
/// engine runs at once, so each gets the reply of a missing page or of a busy engine.
#[tokio::test]
async fn a_proof_without_a_live_page_reaches_no_provider_and_keeps_no_connection() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let app = api.create_app().await;
    let used_page = change(&api, app.id).await;
    let key = PrivateKeySigner::random();
    assert_eq!(prove_with(&api, &used_page, &key).await.status, 200);
    // Opened after the proof, since a new change page closes the app's open ones.
    let expired_page = change(&api, app.id).await;
    expire(&api, &expired_page).await;
    let never = format!("{TOKEN_PREFIX}{}", "1".repeat(TOKEN_HEX_DIGITS));
    let wallet = chain.deploy_wallet(key.address()).await;
    let wrapped = wrap_erc6492(wallet, Vec::new(), &[1; 65]);
    for page in [&never, &used_page, &expired_page] {
        for (address, signature) in [
            (key.address(), vec![2; 65]),
            (wallet, vec![3; 100]),
            (wallet, wrapped.clone()),
        ] {
            let reply = proof(&api, page, address, &signature).await;
            assert_eq!(reply.code(404), "page_unavailable");
        }
    }
    for proxy in [&chain.primary, &chain.secondary] {
        assert!(proxy.calls("eth_chainId").is_empty());
        assert!(proxy.calls("eth_call").is_empty());
    }

    let burst = join_all((0..BURST_OF_PROOFS).map(|i| {
        let page = format!("{TOKEN_PREFIX}{i:064}");
        let api = &api;
        let address = key.address();
        async move { proof(api, &page, address, &[9; 65]).await }
    }))
    .await;
    for reply in &burst {
        let code = reply.code(reply.status);
        assert!(
            (reply.status, code.as_str()) == (404, "page_unavailable")
                || (reply.status, code.as_str()) == (503, "engine_busy"),
            "{reply:?}"
        );
    }
    let busy: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE datname = current_database() AND usename = $1 AND state <> 'idle'",
    )
    .bind(honist_db::WORKER_ROLE)
    .fetch_one(&api.db.superuser)
    .await
    .expect("pg_stat_activity");
    assert_eq!(busy, 0);
}

/// A proof changes its own app and its own page only, with other apps and other pages of both
/// kinds around: the other apps keep their wallets and proven times, the other pages stay unused,
/// and a registration inserts its own app with its own name, webhook URL, and API key.
#[tokio::test]
async fn a_proof_changes_its_own_app_and_page_only() {
    let api = TestApi::new().await;
    let a = api.create_app().await;
    let b = api.create_app().await;
    let c = api.create_app().await;
    let before_b = payout(&api, b.id).await;
    let before_c = payout(&api, c.id).await;
    let page_a = change(&api, a.id).await;
    let page_b = change(&api, b.id).await;
    let mut registrations = Vec::new();
    for (name, url) in [
        ("alpha", "https://alpha.example/hook"),
        ("beta", "https://beta.example/hook"),
        ("gamma", "https://gamma.example/hook"),
    ] {
        let registration = start_registration(
            &api.db.worker_pool,
            &api.origin,
            DEFAULT_PAGE_LIFETIME,
            &webhook_key(),
            name,
            url,
        )
        .await
        .expect("registration");
        registrations.push((name, url, registration));
    }
    let [alpha, beta, gamma] = &registrations[..] else {
        unreachable!("three registrations")
    };

    let key_a = PrivateKeySigner::random();
    assert_eq!(prove_with(&api, &page_a, &key_a).await.status, 200);
    assert_eq!(
        payout(&api, a.id).await.map(|(w, _)| w),
        Some(key_a.address())
    );
    assert_eq!(payout(&api, b.id).await, before_b);
    assert_eq!(payout(&api, c.id).await, before_c);
    for page in [
        &page_b,
        &token(&alpha.2.page),
        &token(&beta.2.page),
        &token(&gamma.2.page),
    ] {
        assert!(!used(&api, page).await);
    }

    let key_beta = PrivateKeySigner::random();
    assert_eq!(
        prove_with(&api, &token(&beta.2.page), &key_beta)
            .await
            .status,
        200
    );
    let (name, url, api_key_hash): (String, String, Db<B256>) =
        sqlx::query_as("SELECT name, webhook_url, api_key_hash FROM apps WHERE id = $1")
            .bind(Db(beta.2.app_id))
            .fetch_one(&api.db.superuser)
            .await
            .expect("beta");
    assert_eq!((name.as_str(), url.as_str()), (beta.0, beta.1));
    assert_eq!(api_key_hash.0, sha256(beta.2.api_key.expose()));
    assert_eq!(payout(&api, alpha.2.app_id).await, None);
    assert_eq!(payout(&api, gamma.2.app_id).await, None);
    assert_eq!(app_count(&api).await, 4);
    for page in [&page_b, &token(&alpha.2.page), &token(&gamma.2.page)] {
        assert!(!used(&api, page).await);
    }
}

/// A public origin is a scheme, a host, and a port: `https://`, or `http://` to a loopback host,
/// with no path, query, fragment, or user name. The default port is dropped.
#[test]
fn a_public_origin_is_a_scheme_a_host_and_a_port_only() {
    for (text, origin) in [
        ("https://pay.example", "https://pay.example"),
        ("https://pay.example/", "https://pay.example"),
        ("https://pay.example:443", "https://pay.example"),
        ("https://pay.example:8443", "https://pay.example:8443"),
        ("http://localhost:3000", "http://localhost:3000"),
        ("http://[::1]:3000", "http://[::1]:3000"),
    ] {
        assert_eq!(
            PublicOrigin::parse(text).ok().map(|o| o.to_string()),
            Some(origin.to_owned()),
            "{text}"
        );
    }
    for text in [
        "https://pay.example/path",
        "https://pay.example/?q=1",
        "https://pay.example/#fragment",
        "https://pay.example/?",
        "https://pay.example/#",
        "https://user@pay.example",
        "https://user:password@pay.example",
        "http://pay.example",
        "http://localhost.evil.example",
        "ftp://pay.example",
        "pay.example",
        "",
    ] {
        assert!(PublicOrigin::parse(text).is_err(), "{text:?}");
    }
}

/// After failures of every kind and one success, no reply, header, or log line holds the page
/// token, the API key, or the webhook secret.
#[tokio::test]
async fn no_reply_header_or_log_line_holds_a_page_secret() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let registration = register(&api).await;
    let page = token(&registration.page);
    let api_key = registration.api_key.expose().to_owned();
    let secret = registration.webhook_secret.reveal().to_string();
    let wallet_key = PrivateKeySigner::random();
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let token_key = PrivateKeySigner::random();
    insert_token(&api.db, CHAIN, token_key.address()).await;
    let text = message(&api, &page, wallet_key.address()).await;
    let expired = token(&register(&api).await.page);
    expire(&api, &expired).await;
    let never = format!("{TOKEN_PREFIX}{}", "7".repeat(TOKEN_HEX_DIGITS));

    let mut replies = vec![
        proof(
            &api,
            &page,
            wallet_key.address(),
            &sign(&PrivateKeySigner::random(), &text),
        )
        .await,
        post_raw(
            &api,
            PROOF_PATH,
            format!("{{\"page\":\"{page}\"").into_bytes(),
        )
        .await,
        post_json(
            &api,
            PROOF_PATH,
            &json!({"page": page, "address": 5, "signature": "0x"}),
        )
        .await,
        proof(&api, &page, wallet_key.address(), &[]).await,
        prove_with(&api, &page, &token_key).await,
    ];
    chain.primary.set(Behavior::Drop);
    let wallet_text = message(&api, &page, wallet).await;
    replies.push(proof(&api, &page, wallet, &sign(&owner, &wallet_text)).await);
    chain.primary.pass();
    replies.push(proof(&api, &never, wallet_key.address(), &[1; 65]).await);
    replies.push(proof(&api, &expired, wallet_key.address(), &[1; 65]).await);
    replies.push(prove_with(&api, &page, &wallet_key).await);
    replies.push(proof(&api, &page, wallet_key.address(), &[1; 65]).await);
    assert_eq!(replies[replies.len() - 2].status, 200);

    let mut headers = Vec::new();
    for (method, path) in [
        (reqwest::Method::GET, PAGE_PATH),
        (reqwest::Method::POST, MESSAGE_PATH),
        (reqwest::Method::POST, PROOF_PATH),
    ] {
        let response = api
            .request(method, path)
            .body(json!({"page": page}).to_string())
            .send()
            .await
            .expect("response");
        for (name, value) in response.headers() {
            headers.push(format!("{name}: {}", value.to_str().unwrap_or_default()));
        }
    }
    let logged = logs();
    assert!(
        logged.contains(&wallet_key.address().to_string()),
        "the capture saw no proof"
    );
    for secret_text in [&page, &api_key, &secret] {
        for reply in &replies {
            assert!(!reply.text().contains(secret_text.as_str()), "{reply:?}");
        }
        for header in &headers {
            assert!(!header.contains(secret_text.as_str()), "{header}");
        }
        assert!(
            !logged.contains(secret_text.as_str()),
            "a secret reached a log line"
        );
    }
}

/// Each payout page route answers its own method only, and the page ignores a query.
#[tokio::test]
async fn each_payout_page_route_answers_its_own_method_only() {
    let api = TestApi::new().await;
    for (method, path) in [
        (reqwest::Method::POST, PAGE_PATH),
        (reqwest::Method::GET, MESSAGE_PATH),
        (reqwest::Method::PUT, MESSAGE_PATH),
        (reqwest::Method::GET, PROOF_PATH),
        (reqwest::Method::DELETE, PROOF_PATH),
    ] {
        let reply = api.send(api.request(method.clone(), path)).await;
        assert_eq!(reply.status, 405, "{method} {path}");
    }
    for path in [PAGE_PATH.to_owned(), format!("{PAGE_PATH}?x=1")] {
        let reply = api.send(api.get_request(&path)).await;
        assert_eq!(reply.status, 200, "{path}");
    }
}

/// `docs/requirements.md`, item 1: a payout page takes at most ten proofs. Written out here
/// rather than read from the crate's constant, so a constant changed in the code fails here.
const PROOF_ATTEMPTS: i16 = 10;
/// The message of a payout page's one refusal for a page a proof cannot use, which names the case
/// of a page that took its proofs.
const PAGE_GONE: &str = "this page does not exist, was used, expired, or took its 10 proofs; ask \
                         the operator for a new one";

/// The proofs the page of `token` has taken, as its row counts them.
async fn attempts(api: &TestApi, token: &str) -> i16 {
    sqlx::query_scalar("SELECT proof_attempts FROM payout_pages WHERE token_hash = $1")
        .bind(Db(sha256(token)))
        .fetch_one(&api.db.superuser)
        .await
        .expect("page")
}

/// A signature of 65 bytes that recovers to no key's address: the engine then asks the wallet
/// contract through the node providers, of which none listens here.
const UNSETTLED_SIGNATURE: [u8; 65] = [2; 65];

/// A page takes ten proofs. Each counts before the engine reads the chain, whether the proof
/// fails, and a node provider that gives no answer counts too, or passes. The tenth proof still
/// works, and after ten the page answers every route as an expired page, before any chain read.
#[tokio::test]
async fn a_page_takes_ten_proofs_and_answers_the_eleventh_as_an_expired_page() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let key = PrivateKeySigner::random();

    let page = change(&api, app.id).await;
    for counted in 1..PROOF_ATTEMPTS {
        let reply = proof(&api, &page, key.address(), &UNSETTLED_SIGNATURE).await;
        assert_eq!(reply.code(503), "providers_unavailable");
        assert_eq!(attempts(&api, &page).await, counted);
    }
    assert_eq!(prove_with(&api, &page, &key).await.status, 200);
    assert_eq!(attempts(&api, &page).await, PROOF_ATTEMPTS);
    assert_eq!(
        payout(&api, app.id).await.map(|(w, _)| w),
        Some(key.address())
    );

    let page = change(&api, app.id).await;
    let text = message(&api, &page, key.address()).await;
    for _ in 0..PROOF_ATTEMPTS {
        let reply = proof(&api, &page, key.address(), &UNSETTLED_SIGNATURE).await;
        assert_eq!(reply.code(503), "providers_unavailable");
    }
    let next = PrivateKeySigner::random();
    let reply = proof(&api, &page, next.address(), &sign(&next, &text)).await;
    assert_eq!(reply.code(404), "page_unavailable");
    assert_eq!(
        reply.json()["message"],
        json!(PAGE_GONE),
        "the refusal does not say that a page can run out of proofs"
    );
    let never = format!("hp_{}", "0".repeat(64));
    let missing = proof(&api, &never, next.address(), &sign(&next, &text)).await;
    assert_eq!(
        reply, missing,
        "a page out of proofs gets another reply than no page"
    );
    let reply = proof(&api, &page, key.address(), &UNSETTLED_SIGNATURE).await;
    assert_eq!(reply.code(404), "page_unavailable");
    assert_eq!(
        message_reply(&api, &page, next.address()).await.code(404),
        "page_unavailable"
    );
    assert_eq!(attempts(&api, &page).await, PROOF_ATTEMPTS);
    assert!(!used(&api, &page).await);
    assert_eq!(
        payout(&api, app.id).await.map(|(w, _)| w),
        Some(key.address())
    );
}

/// Two proofs that ask for a page's last attempt at one moment: a session holds the page's row
/// while it sets the count to one short of the limit, both proofs wait for that row, and once it
/// commits, one proof takes the last attempt and the other gets the reply of an expired page.
#[tokio::test]
async fn two_proofs_at_one_moment_never_both_take_the_last_attempt() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = change(&api, app.id).await;
    let key = PrivateKeySigner::random();
    let mut holder = api.db.superuser.begin().await.expect("begin");
    sqlx::query("UPDATE payout_pages SET proof_attempts = $2 WHERE token_hash = $1")
        .bind(Db(sha256(&page)))
        .bind(PROOF_ATTEMPTS - 1)
        .execute(&mut *holder)
        .await
        .expect("hold the page's row");
    let both = join_all((0..2).map(|_| proof(&api, &page, key.address(), &UNSETTLED_SIGNATURE)));
    tokio::pin!(both);
    let waiting = async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' \
                     AND query LIKE 'UPDATE payout_pages SET proof_attempts%'",
            )
            .fetch_one(&api.db.superuser)
            .await
            .expect("pg_stat_activity");
            if waiting == 2 {
                return;
            }
            tokio::time::sleep(POLL).await;
        }
    };
    let replies = tokio::select! {
        replies = &mut both => replies,
        () = waiting => {
            holder.commit().await.expect("commit");
            both.await
        }
    };
    let mut codes: Vec<String> = replies
        .iter()
        .map(|reply| reply.code(reply.status))
        .collect();
    codes.sort();
    assert_eq!(
        codes,
        ["page_unavailable", "providers_unavailable"],
        "{replies:?}"
    );
    assert_eq!(attempts(&api, &page).await, PROOF_ATTEMPTS);
}

/// A fault of the engine after the chain read, here a database that refuses the payout wallet's
/// update, gives the attempt back: it is not the user's.
#[tokio::test]
async fn a_fault_of_the_engine_gives_the_proof_attempt_back() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = change(&api, app.id).await;
    let key = PrivateKeySigner::random();
    sqlx::raw_sql(
        "CREATE FUNCTION test_refuse_app_update() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'the test refuses every app update'; END $$; \
         CREATE TRIGGER test_refuse_app_update BEFORE UPDATE ON apps \
             FOR EACH ROW EXECUTE FUNCTION test_refuse_app_update();",
    )
    .execute(&mut api.db.owner().await)
    .await
    .expect("refusing trigger");
    assert_eq!(
        prove_with(&api, &page, &key).await.code(500),
        "internal_error"
    );
    assert_eq!(attempts(&api, &page).await, 0);
    assert!(!used(&api, &page).await);

    sqlx::raw_sql("DROP TRIGGER test_refuse_app_update ON apps")
        .execute(&mut api.db.owner().await)
        .await
        .expect("drop the trigger");
    assert_eq!(prove_with(&api, &page, &key).await.status, 200);
    assert_eq!(attempts(&api, &page).await, 1);
}
