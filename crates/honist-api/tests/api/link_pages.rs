//! Link pages through real HTTP: the app opens a page with its API key, the test's key or wallet
//! signs the message the message route gives, and the proof route marks the page used, writes the
//! user's wallet link, and inserts one `wallet_linked` message, in one transaction, once.

use std::time::Duration;

use alloy_primitives::{Address, B256, hex};
use alloy_signer_local::PrivateKeySigner;
use futures_util::future::join_all;
use honist_api::link_page::{
    DEFAULT_LINK_PAGE_LIFETIME, MAX_MESSAGE_BODY_BYTES, MAX_PROOF_BODY_BYTES, MESSAGE_PATH,
    PAGE_PATH, PROOF_PATH,
};
use honist_api::payout_page::{
    self, DEFAULT_PAGE_LIFETIME, MAX_PAGE_LIFETIME, MIN_PAGE_LIFETIME, PageLifetime,
    start_payout_change,
};
use honist_db::{AppId, Db};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::AssertSqlSafe;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::chain::{Chain, sign};
use crate::proxy::{Behavior, Gate};
use crate::support::{
    CHAIN, LINK_PAGE_LIFETIME_SECONDS, REQUEST_TIMEOUT, Reply, SIGNER, TestApi, TestApp,
    insert_contract, insert_token, logs, no_providers, unique_hash,
};

pub const USER: &str = "user-1";
/// Proofs of one page sent at once: as many as a page takes (`MAX_PROOF_ATTEMPTS`, 10), which is
/// fewer than the 16 public requests the engine runs at once, so each reaches the page.
const SIMULTANEOUS_PROOFS: usize = 10;
pub const POLL: Duration = Duration::from_millis(10);
/// Connections that each send most of a body over the message route's limit, then stall.
const STALLED_CONNECTIONS: usize = 1000;
/// What each stalled connection announces: the proof route's limit, 64 KiB.
const STALLED_BODY_ANNOUNCED: usize = MAX_PROOF_BODY_BYTES;
/// What each stalled connection sends of it before it stalls: all but 1 KiB.
const STALLED_BODY_SENT: usize = MAX_PROOF_BODY_BYTES - 1024;
/// How many times a stalled connection tries a connect that times out. A thousand connects at
/// once can fill the listener's accept queue while the engine accepts, and a handshake that does
/// not fit waits until the queue has room or the kernel gives up on it.
const STALLED_CONNECT_ATTEMPTS: usize = 3;
/// The advisory lock the gate of a test holds a proof's link write at.
const GATE_LOCK: i64 = 4_242;
/// The stretch of a minute of the database's clock, in seconds, in which a test opens a page whose
/// creation time it checks: a creation time cut to the minute then lies at least one second
/// before the opening, and an opening that takes up to 15 seconds stays in that minute.
const SECONDS_INTO_A_MINUTE_TO_OPEN: std::ops::Range<f64> = 1.0..45.0;
/// EIP-1271's magic value as the 32-byte word a wallet contract returns.
const MAGIC_WORD: &str = "0x1626ba7e00000000000000000000000000000000000000000000000000000000";
/// `to_char`'s format for RFC 3339 in UTC with microseconds, the message's time format.
const RFC3339_MICROS: &str = "YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"";
/// What the link page nonce's hash covers before the token.
const NONCE_DOMAIN: &[u8] = b"honist link page nonce\n";
/// The payout pages' text, which a link page's nonce must not share.
const PAYOUT_NONCE_DOMAIN: &[u8] = b"honist payout page nonce\n";
const NONCE_BYTES: usize = 16;

fn sha256(bytes: &[u8]) -> B256 {
    B256::from(<[u8; 32]>::from(Sha256::digest(bytes)))
}

/// A link page as the app gets it.
#[derive(Clone, Debug)]
pub struct Page {
    pub url: String,
    pub app_id: String,
    pub token: String,
    pub expires_at: i64,
}

pub async fn open_reply(api: &TestApi, key: &str, user: &str) -> Reply {
    api.send(
        api.post(&format!("/v1/users/{user}/link-page"))
            .bearer_auth(key),
    )
    .await
}

/// Opens a link page for `user` of `app`.
pub async fn open(api: &TestApi, app: &TestApp, user: &str) -> Page {
    let reply = open_reply(api, &app.key, user).await;
    assert_eq!(reply.status, 201, "{}", reply.text());
    let json = reply.json();
    let url = json["url"].as_str().expect("url").to_owned();
    let (address, token) = url.split_once('#').expect("a page address has a fragment");
    let (_, app_id) = address
        .split_once("?app_id=")
        .expect("a page address names its app");
    Page {
        app_id: app_id.to_owned(),
        token: token.to_owned(),
        expires_at: json["expires_at"].as_i64().expect("expires_at"),
        url,
    }
}

async fn post_json(api: &TestApi, path: &str, body: &Value) -> Reply {
    api.send(
        api.post(path)
            .header("content-type", "application/json")
            .body(body.to_string()),
    )
    .await
}

fn message_body(app_id: &str, token: &str, address: Address) -> Value {
    json!({"app_id": app_id, "page": token, "address": address.to_checksum(None)})
}

fn proof_body(app_id: &str, token: &str, address: Address, signature: &[u8]) -> Value {
    json!({
        "app_id": app_id,
        "page": token,
        "address": address.to_checksum(None),
        "signature": hex::encode_prefixed(signature),
    })
}

pub async fn message_reply(api: &TestApi, app_id: &str, token: &str, address: Address) -> Reply {
    post_json(api, MESSAGE_PATH, &message_body(app_id, token, address)).await
}

/// The message `page` gives `address`.
pub async fn message(api: &TestApi, page: &Page, address: Address) -> String {
    let reply = message_reply(api, &page.app_id, &page.token, address).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["message"]
        .as_str()
        .expect("message")
        .to_owned()
}

pub async fn proof(
    api: &TestApi,
    app_id: &str,
    token: &str,
    address: Address,
    signature: &[u8],
) -> Reply {
    post_json(
        api,
        PROOF_PATH,
        &proof_body(app_id, token, address, signature),
    )
    .await
}

/// `key` fetches the message of `page`, signs it, and posts the proof.
pub async fn link_with(api: &TestApi, page: &Page, key: &PrivateKeySigner) -> Reply {
    let text = message(api, page, key.address()).await;
    proof(
        api,
        &page.app_id,
        &page.token,
        key.address(),
        &sign(key, &text),
    )
    .await
}

/// Links a new key's address to `user` of `app` through a page, and returns that address.
pub async fn link(api: &TestApi, app: &TestApp, user: &str) -> Address {
    let page = open(api, app, user).await;
    let key = PrivateKeySigner::random();
    let reply = link_with(api, &page, &key).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    key.address()
}

/// A page's `used_at` is set.
async fn used(api: &TestApi, token: &str) -> bool {
    sqlx::query_scalar("SELECT used_at IS NOT NULL FROM link_pages WHERE token_hash = $1")
        .bind(Db(sha256(token.as_bytes())))
        .fetch_one(&api.db.superuser)
        .await
        .expect("page")
}

/// The wallet linked to `user` in `app`, and its proven time as RFC 3339 with microseconds, as the
/// superuser reads them.
pub async fn wallet_link(api: &TestApi, app: AppId, user: &str) -> Option<(Address, String)> {
    sqlx::query_as::<_, (Db<Address>, String)>(
        "SELECT address, to_char(proven_at AT TIME ZONE 'UTC', $3) \
         FROM wallet_links WHERE app_id = $1 AND user_id = $2",
    )
    .bind(Db(app))
    .bind(user)
    .bind(RFC3339_MICROS)
    .fetch_optional(&api.db.superuser)
    .await
    .expect("wallet link")
    .map(|(address, proven)| (address.0, proven))
}

async fn link_count(api: &TestApi) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM wallet_links")
        .fetch_one(&api.db.superuser)
        .await
        .expect("count")
}

/// The bodies of `app`'s `wallet_linked` messages, oldest first.
pub async fn linked_messages(api: &TestApi, app: AppId) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT body FROM messages WHERE app_id = $1 AND kind = 'wallet_linked' \
         ORDER BY event_id",
    )
    .bind(Db(app))
    .fetch_all(&api.db.superuser)
    .await
    .expect("messages")
}

async fn message_count(api: &TestApi) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&api.db.superuser)
        .await
        .expect("count")
}

/// Moves a page's expiry one second into the past, as the database's clock tells.
async fn expire(api: &TestApi, token: &str) {
    sqlx::query(
        "UPDATE link_pages SET created_at = now() - interval '1 hour', \
             expires_at = now() - interval '1 second' \
         WHERE token_hash = $1",
    )
    .bind(Db(sha256(token.as_bytes())))
    .execute(&api.db.superuser)
    .await
    .expect("expire");
}

/// Polls `condition` until it holds, and fails the test when it does not within
/// `REQUEST_TIMEOUT`.
pub async fn wait_until<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        while !condition().await {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} never happened"));
}

/// The `wallet_linked` body the engine writes for these values, as exact text.
fn linked_text(
    timestamp: &str,
    user: &str,
    old: Option<Address>,
    new: Address,
    proven_at: &str,
) -> String {
    let old = old.map_or("null".to_owned(), |old| {
        format!("\"{}\"", old.to_checksum(None))
    });
    format!(
        "{{\"type\":\"wallet_linked\",\"timestamp\":\"{timestamp}\",\"data\":{{\
         \"user_id\":\"{user}\",\"old_address\":{old},\"new_address\":\"{}\",\
         \"proven_at\":\"{proven_at}\"}}}}",
        new.to_checksum(None)
    )
}

/// Whether `text` is RFC 3339 in UTC with six fraction digits.
fn is_rfc3339_micros(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    let shape = "0000-00-00T00:00:00.000000Z";
    bytes.len() == shape.len()
        && shape.bytes().enumerate().all(|(at, wanted)| {
            if wanted == b'0' {
                digit(at)
            } else {
                bytes[at] == wanted
            }
        })
}

/// The app opens a page: a `201` with the page's address, which carries the app id in its query
/// and a new 256-bit token in its fragment, and its expiry. The row holds the token's hash, the
/// app, the user, and creation and expiry times of whole seconds that lie the engine's link page
/// lifetime apart. No token reaches a log line.
#[tokio::test]
async fn an_app_opens_a_link_page_for_a_user() {
    assert_eq!(DEFAULT_LINK_PAGE_LIFETIME, Duration::from_secs(15 * 60));
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let other = open(&api, &app, USER).await;
    assert_ne!(page.token, other.token);
    let digits = page.token.strip_prefix("hl_").expect("token prefix");
    assert_eq!(digits.len(), 64);
    assert!(digits.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(
        page.url,
        format!(
            "{}{PAGE_PATH}?app_id={}#{}",
            api.origin,
            app.id.as_uuid(),
            page.token
        )
    );

    let (app_id, user, created, expires, whole): (Db<AppId>, String, i64, i64, bool) =
        sqlx::query_as(
            "SELECT app_id, user_id, extract(epoch FROM created_at)::bigint, \
                 extract(epoch FROM expires_at)::bigint, \
                 date_trunc('second', created_at) = created_at \
                     AND date_trunc('second', expires_at) = expires_at \
             FROM link_pages WHERE token_hash = $1 AND used_at IS NULL",
        )
        .bind(Db(sha256(page.token.as_bytes())))
        .fetch_one(&api.db.superuser)
        .await
        .expect("the page's row, under the token's hash");
    assert_eq!((app_id.0, user.as_str()), (app.id, USER));
    assert!(whole);
    assert_eq!(expires - created, LINK_PAGE_LIFETIME_SECONDS as i64);
    assert_eq!(page.expires_at, expires);

    assert_eq!(
        open_reply(&api, "hk_wrong", USER).await.code(401),
        "unauthorized"
    );
    let long_user = "u".repeat(256);
    assert_eq!(
        open_reply(&api, &app.key, &long_user).await.code(400),
        "invalid_user_id"
    );
    assert!(!logs().contains(page.token.as_str()));
}

/// A page's creation time is the database's clock at the opening, cut to the whole second, and
/// its expiry lies the engine's link page lifetime after it. The test reads the database's clock
/// before and after the opening, and opens the page inside `SECONDS_INTO_A_MINUTE_TO_OPEN`, where
/// a creation time cut to the minute lies before the second the opening began in.
#[tokio::test]
async fn a_page_lives_its_lifetime_from_the_database_clock() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let clock = || async {
        sqlx::query_scalar::<_, String>("SELECT clock_timestamp()::text")
            .fetch_one(&api.db.superuser)
            .await
            .expect("clock")
    };
    wait_until(
        "the database's clock in the stretch of a minute to open in",
        || async {
            let second: f64 =
                sqlx::query_scalar("SELECT extract(second FROM clock_timestamp())::float8")
                    .fetch_one(&api.db.superuser)
                    .await
                    .expect("clock");
            SECONDS_INTO_A_MINUTE_TO_OPEN.contains(&second)
        },
    )
    .await;
    let before = clock().await;
    let page = open(&api, &app, USER).await;
    let after = clock().await;

    let (in_the_opening, created, lifetime): (bool, String, i64) = sqlx::query_as(
        "SELECT created_at BETWEEN date_trunc('second', $2::timestamptz) AND $3::timestamptz, \
             created_at::text, extract(epoch FROM expires_at - created_at)::bigint \
         FROM link_pages WHERE token_hash = $1",
    )
    .bind(Db(sha256(page.token.as_bytes())))
    .bind(&before)
    .bind(&after)
    .fetch_one(&api.db.superuser)
    .await
    .expect("page");
    assert!(
        in_the_opening,
        "the page was created at {created}, and opened between {before} and {after}"
    );
    assert_eq!(lifetime, LINK_PAGE_LIFETIME_SECONDS as i64);
}

/// A user id holds no control character, on the route that opens a page as on the order route:
/// the refusal is `invalid_user_id`, and no page is stored.
#[tokio::test]
async fn a_user_id_with_a_control_character_gets_no_page() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    for encoded in ["bo%0Ab", "bo%00b", "bo%09b", "bo%7Fb", "bo%C2%85b"] {
        let reply = open_reply(&api, &app.key, encoded).await;
        assert_eq!(reply.code(400), "invalid_user_id", "{encoded}");
    }
    let pages: i64 = sqlx::query_scalar("SELECT count(*) FROM link_pages")
        .fetch_one(&api.db.superuser)
        .await
        .expect("count");
    assert_eq!(pages, 0);
}

/// A link page lifetime lies from `MIN_PAGE_LIFETIME` to `MAX_PAGE_LIFETIME`, a payout page's
/// bounds, both included: `PageLifetime` refuses a nanosecond and a second outside each bound,
/// and an engine at either bound opens pages that live exactly that long.
#[tokio::test]
async fn a_link_page_lives_from_a_second_to_a_day() {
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

    let api = TestApi::new().await;
    let app = api.create_app().await;
    for bound in [MIN_PAGE_LIFETIME, MAX_PAGE_LIFETIME] {
        let lifetime = PageLifetime::new(bound).expect("a lifetime at its bound");
        assert_eq!(lifetime.seconds() as u64, bound.as_secs());
        let engine = api.with_link_page_lifetime(lifetime).await;
        let page = open(&engine, &app, USER).await;
        let (created, expires): (i64, i64) = sqlx::query_as(
            "SELECT extract(epoch FROM created_at)::bigint, extract(epoch FROM expires_at)::bigint \
             FROM link_pages WHERE token_hash = $1",
        )
        .bind(Db(sha256(page.token.as_bytes())))
        .fetch_one(&api.db.superuser)
        .await
        .expect("page");
        assert_eq!(expires - created, lifetime.seconds(), "{bound:?}");
        assert_eq!(page.expires_at, expires, "{bound:?}");
    }
}

/// A page links a wallet once. The first link writes the link row, the page's used time, and one
/// `wallet_linked` message with a null old address, all in one transaction. A second page replaces
/// the link and its message names the old and the new address; a third page with the same wallet
/// still sends a message. A used page, like a page never issued, gets one refusal.
#[tokio::test]
async fn a_link_page_links_a_wallet_once() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let first = PrivateKeySigner::random();
    let text = message(&api, &page, first.address()).await;
    let signature = sign(&first, &text);
    let reply = proof(&api, &page.app_id, &page.token, first.address(), &signature).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"address": first.address().to_checksum(None)})
    );
    assert!(used(&api, &page.token).await);
    let (linked, proven_at) = wallet_link(&api, app.id, USER).await.expect("a link");
    assert_eq!(linked, first.address());

    // The page's used mark, the link, and the message carry one transaction id.
    let transactions: Vec<String> = sqlx::query_scalar(
        "SELECT xmin::text FROM link_pages WHERE token_hash = $1 \
         UNION ALL SELECT xmin::text FROM wallet_links WHERE app_id = $2 \
         UNION ALL SELECT xmin::text FROM messages WHERE app_id = $2",
    )
    .bind(Db(sha256(page.token.as_bytes())))
    .bind(Db(app.id))
    .fetch_all(&api.db.superuser)
    .await
    .expect("transaction ids");
    assert_eq!(transactions.len(), 3);
    assert!(transactions.iter().all(|t| *t == transactions[0]));

    let messages = linked_messages(&api, app.id).await;
    assert_eq!(messages.len(), 1);
    let body: Value = serde_json::from_str(&messages[0]).expect("JSON");
    let timestamp = body["timestamp"].as_str().expect("timestamp").to_owned();
    assert!(is_rfc3339_micros(&timestamp), "{timestamp}");
    assert!(is_rfc3339_micros(&proven_at), "{proven_at}");
    assert!(timestamp >= proven_at, "{timestamp} {proven_at}");
    assert_eq!(
        messages[0],
        linked_text(&timestamp, USER, None, first.address(), &proven_at)
    );

    // The page works once.
    let never = format!("hl_{}", "0".repeat(64));
    let missing = proof(&api, &page.app_id, &never, first.address(), &signature).await;
    assert_eq!(missing.code(404), "page_unavailable");
    assert_eq!(
        proof(&api, &page.app_id, &page.token, first.address(), &signature).await,
        missing
    );
    assert_eq!(
        message_reply(&api, &page.app_id, &page.token, first.address()).await,
        missing
    );

    // A second page replaces the link.
    let second = PrivateKeySigner::random();
    let reply = link_with(&api, &open(&api, &app, USER).await, &second).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let (linked, second_proven) = wallet_link(&api, app.id, USER).await.expect("a link");
    assert_eq!(linked, second.address());
    assert!(second_proven > proven_at);
    let messages = linked_messages(&api, app.id).await;
    assert_eq!(messages.len(), 2);
    let body: Value = serde_json::from_str(&messages[1]).expect("JSON");
    assert_eq!(
        messages[1],
        linked_text(
            body["timestamp"].as_str().expect("timestamp"),
            USER,
            Some(first.address()),
            second.address(),
            &second_proven
        )
    );

    // The same wallet again: the app hears of the used page.
    let reply = link_with(&api, &open(&api, &app, USER).await, &second).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let (_, third_proven) = wallet_link(&api, app.id, USER).await.expect("a link");
    let messages = linked_messages(&api, app.id).await;
    assert_eq!(messages.len(), 3);
    let body: Value = serde_json::from_str(&messages[2]).expect("JSON");
    assert_eq!(
        body["data"]["old_address"],
        second.address().to_checksum(None)
    );
    assert_eq!(
        body["data"]["new_address"],
        second.address().to_checksum(None)
    );
    assert_eq!(body["data"]["proven_at"], third_proven);
    assert_eq!(link_count(&api).await, 1);
}

/// The used mark, the link, and the message commit together or not at all: with the message's
/// insert failing, the proof writes nothing, and the page still works afterwards.
#[tokio::test]
async fn a_link_whose_message_fails_writes_nothing() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let key = PrivateKeySigner::random();
    sqlx::raw_sql(
        "CREATE FUNCTION test_refuse_message() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'the test refuses every message'; END $$; \
         CREATE TRIGGER test_refuse_message BEFORE INSERT ON messages \
             FOR EACH ROW EXECUTE FUNCTION test_refuse_message();",
    )
    .execute(&mut api.db.owner().await)
    .await
    .expect("refusing trigger");
    let reply = link_with(&api, &page, &key).await;
    assert_eq!(reply.code(500), "internal_error");
    assert!(!used(&api, &page.token).await);
    assert_eq!(wallet_link(&api, app.id, USER).await, None);
    assert_eq!(message_count(&api).await, 0);

    sqlx::raw_sql("DROP TRIGGER test_refuse_message ON messages")
        .execute(&mut api.db.owner().await)
        .await
        .expect("drop the trigger");
    let reply = link_with(&api, &page, &key).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        wallet_link(&api, app.id, USER).await.map(|(a, _)| a),
        Some(key.address())
    );
    assert_eq!(message_count(&api).await, 1);
}

/// The link's transaction commits with `synchronous_commit` on, though every session on the test
/// database starts with it off: the link is on disk before the page says so. A deferred trigger
/// records the setting at the commit itself.
#[tokio::test]
async fn a_link_reaches_the_disk_before_its_reply() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    sqlx::raw_sql(
        "CREATE TABLE test_commit_settings (setting text NOT NULL); \
         CREATE FUNCTION test_record_commit_setting() RETURNS trigger \
             LANGUAGE plpgsql SECURITY DEFINER AS $$ \
         BEGIN \
             INSERT INTO test_commit_settings VALUES (current_setting('synchronous_commit')); \
             RETURN NULL; \
         END $$; \
         CREATE CONSTRAINT TRIGGER test_record_commit_setting AFTER INSERT OR UPDATE \
             ON wallet_links DEFERRABLE INITIALLY DEFERRED \
             FOR EACH ROW EXECUTE FUNCTION test_record_commit_setting();",
    )
    .execute(&mut api.db.owner().await)
    .await
    .expect("recording trigger");
    link(&api, &app, USER).await;
    link(&api, &app, USER).await;
    let recorded: Vec<String> = sqlx::query_scalar("SELECT setting FROM test_commit_settings")
        .fetch_all(&api.db.superuser)
        .await
        .expect("recorded settings");
    assert_eq!(recorded, ["on", "on"]);
}

/// A page that was never issued, was used, expired, belongs to another app, or is named with an
/// app id that is no app's or no UUID gets one reply on both routes, the same in status and body.
/// Another app's page named with this app's id stays unused and still works under its own app.
#[tokio::test]
async fn an_unavailable_page_gets_one_reply() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let other_app = api.create_app().await;
    let key = PrivateKeySigner::random();
    let address = key.address();
    let signature = sign(&key, "anything");
    let this_app = app.id.as_uuid().to_string();
    let never = format!("hl_{}", "0".repeat(64));
    let missing = message_reply(&api, &this_app, &never, address).await;
    assert_eq!(missing.code(404), "page_unavailable");

    let used_page = open(&api, &app, USER).await;
    assert_eq!(link_with(&api, &used_page, &key).await.status, 200);
    let expired = open(&api, &app, USER).await;
    expire(&api, &expired.token).await;
    let others = open(&api, &other_app, USER).await;
    let live = open(&api, &app, USER).await;
    let no_app = uuid::Uuid::now_v7().to_string();
    for (case, app_id, token) in [
        ("never issued", this_app.as_str(), never.as_str()),
        ("used", this_app.as_str(), used_page.token.as_str()),
        ("expired", this_app.as_str(), expired.token.as_str()),
        ("another app's", this_app.as_str(), others.token.as_str()),
        ("no app's id", no_app.as_str(), live.token.as_str()),
        ("not a UUID", "app-1", live.token.as_str()),
        (
            "upper-case token",
            this_app.as_str(),
            &live.token.to_uppercase(),
        ),
    ] {
        assert_eq!(
            message_reply(&api, app_id, token, address).await,
            missing,
            "{case}"
        );
        assert_eq!(
            proof(&api, app_id, token, address, &signature).await,
            missing,
            "{case}"
        );
    }
    assert!(!used(&api, &others.token).await);
    assert!(!used(&api, &live.token).await);
    assert!(!used(&api, &expired.token).await);
    assert_eq!(wallet_link(&api, other_app.id, USER).await, None);
    let reply = link_with(&api, &others, &key).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        wallet_link(&api, other_app.id, USER).await.map(|(a, _)| a),
        Some(address)
    );
    assert_eq!(linked_messages(&api, app.id).await.len(), 1);
    assert_eq!(linked_messages(&api, other_app.id).await.len(), 1);
}

/// A page that expires while its proof reads the chain changes nothing: the used mark checks the
/// expiry by the database's clock in the transaction that writes the link. The primary provider
/// holds the proof's chain read until the test has expired the page.
#[tokio::test]
async fn a_page_expiring_during_its_chain_read_changes_nothing() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let signature = sign(&owner, &message(&api, &page, wallet).await);
    let gate = Gate::new();
    chain
        .primary
        .hold_calls(&gate, |method, _| method == "eth_call");
    chain.primary.forget_calls();
    let held = proof(&api, &page.app_id, &page.token, wallet, &signature);
    let expire_during = async {
        wait_until("the proof's chain read", || async {
            !chain.primary.calls("eth_call").is_empty()
        })
        .await;
        expire(&api, &page.token).await;
        gate.open();
    };
    let (reply, ()) = tokio::join!(held, expire_during);
    assert_eq!(reply.code(404), "page_unavailable");
    assert!(!used(&api, &page.token).await);
    assert_eq!(wallet_link(&api, app.id, USER).await, None);
    assert_eq!(message_count(&api).await, 0);
}

/// While the primary provider holds a proof's chain read, no `honist_http` backend is inside a
/// transaction: the chain read holds no database connection. The provider holds the read until
/// the test has counted the backends.
#[tokio::test]
async fn a_proof_reads_the_chain_with_no_transaction_open() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let signature = sign(&owner, &message(&api, &page, wallet).await);
    let gate = Gate::new();
    chain
        .primary
        .hold_calls(&gate, |method, _| method == "eth_call");
    chain.primary.forget_calls();
    let held = proof(&api, &page.app_id, &page.token, wallet, &signature);
    let during_the_read = async {
        wait_until("the proof's chain read", || async {
            !chain.primary.calls("eth_call").is_empty()
        })
        .await;
        let in_a_transaction = api.http_backends_in_a_transaction().await;
        gate.open();
        in_a_transaction
    };
    let (reply, in_a_transaction) = tokio::join!(held, during_the_read);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        in_a_transaction, 0,
        "a database transaction was open during the chain read"
    );
}

/// Of ten proofs of one page sent at once, each by its own wallet, exactly one links its wallet
/// and sends a message; the others get the unavailable page's reply.
#[tokio::test]
async fn of_simultaneous_proofs_of_a_page_one_links() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let mut signed = Vec::new();
    for _ in 0..SIMULTANEOUS_PROOFS {
        let key = PrivateKeySigner::random();
        let text = message(&api, &page, key.address()).await;
        signed.push((key.address(), sign(&key, &text)));
    }
    let replies =
        join_all(signed.iter().map(|(address, signature)| {
            proof(&api, &page.app_id, &page.token, *address, signature)
        }))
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
        wallet_link(&api, app.id, USER).await.map(|(a, _)| a),
        Some(winners[0])
    );
    assert_eq!(link_count(&api).await, 1);
    assert_eq!(message_count(&api).await, 1);
}

/// The message names the engine's origin, the address, the app in its statement and its URI, the
/// engine's chain, a nonce made from the page token under the link pages' own domain text, and the
/// page's creation and expiry times.
#[tokio::test]
async fn the_message_names_the_app_and_the_page() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let wallet = PrivateKeySigner::random();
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
    assert_eq!(lines[1], wallet.address().to_checksum(None));
    assert_eq!(lines[2], "");
    assert_eq!(
        lines[3],
        format!(
            "Link this wallet to your user account in the app {}. Every send to that account in \
             that app pays this wallet.",
            app.id.as_uuid()
        )
    );
    assert_eq!(lines[4], "");
    assert_eq!(
        lines[5],
        format!("URI: {}{PAGE_PATH}?app_id={}", api.origin, app.id.as_uuid())
    );
    assert_eq!(lines[6], "Version: 1");
    assert_eq!(lines[7], format!("Chain ID: {}", CHAIN.get()));
    let nonce_of = |domain: &[u8]| {
        let digest = Sha256::new()
            .chain_update(domain)
            .chain_update(page.token.as_bytes())
            .finalize();
        hex::encode(&digest[..NONCE_BYTES])
    };
    assert_eq!(lines[8], format!("Nonce: {}", nonce_of(NONCE_DOMAIN)));
    assert_ne!(nonce_of(NONCE_DOMAIN), nonce_of(PAYOUT_NONCE_DOMAIN));
    let (issued, expires): (String, String) = sqlx::query_as(
        "SELECT to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
             to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
         FROM link_pages WHERE token_hash = $1",
    )
    .bind(Db(sha256(page.token.as_bytes())))
    .fetch_one(&api.db.superuser)
    .await
    .expect("page");
    assert_eq!(lines[9], format!("Issued At: {issued}"));
    assert_eq!(lines[10], format!("Expiration Time: {expires}"));
}

/// A signature proves nothing on another page: one for another page of the same user, one for
/// another user's page, one for another address, and a payout page's message. A link page's
/// signature proves nothing on a payout page either. No page is used and no link written.
#[tokio::test]
async fn a_signature_for_another_page_proves_nothing() {
    // A signature that does not recover to the address is asked of the chain, where no contract
    // answers for the address.
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let app = api.create_app().await;
    let key = PrivateKeySigner::random();
    let first = open(&api, &app, USER).await;
    let same_user = open(&api, &app, USER).await;
    let other_user = open(&api, &app, "user-2").await;
    let signed = sign(&key, &message(&api, &first, key.address()).await);
    for target in [&same_user, &other_user] {
        let reply = proof(&api, &target.app_id, &target.token, key.address(), &signed).await;
        assert_eq!(reply.code(422), "wallet_not_proven");
    }
    let stranger = PrivateKeySigner::random();
    let reply = proof(
        &api,
        &first.app_id,
        &first.token,
        stranger.address(),
        &signed,
    )
    .await;
    assert_eq!(reply.code(422), "wallet_not_proven");

    // The engine checks its own message only: a message the client sends, and its signature,
    // are refused.
    let own_text = format!(
        "{}\nResources:\n- https://evil.example/",
        message(&api, &first, key.address()).await
    );
    let mut with_message = proof_body(
        &first.app_id,
        &first.token,
        key.address(),
        &sign(&key, &own_text),
    );
    with_message["message"] = json!(own_text);
    let reply = post_json(&api, PROOF_PATH, &with_message).await;
    assert_eq!(reply.code(400), "invalid_body");

    let payout = start_payout_change(
        &api.db.worker_pool,
        &api.origin,
        DEFAULT_PAGE_LIFETIME,
        app.id,
    )
    .await
    .expect("payout page");
    let payout_token = payout
        .expose()
        .split_once('#')
        .expect("fragment")
        .1
        .to_owned();
    let payout_message = post_json(
        &api,
        payout_page::MESSAGE_PATH,
        &json!({"page": payout_token, "address": key.address().to_checksum(None)}),
    )
    .await;
    assert_eq!(payout_message.status, 200, "{}", payout_message.text());
    let payout_signed = sign(
        &key,
        payout_message.json()["message"].as_str().expect("message"),
    );
    let reply = proof(
        &api,
        &first.app_id,
        &first.token,
        key.address(),
        &payout_signed,
    )
    .await;
    assert_eq!(reply.code(422), "wallet_not_proven");
    let reply = post_json(
        &api,
        payout_page::PROOF_PATH,
        &json!({
            "page": payout_token,
            "address": key.address().to_checksum(None),
            "signature": hex::encode_prefixed(&signed),
        }),
    )
    .await;
    assert_eq!(reply.code(422), "wallet_not_proven");

    for page in [&first, &same_user, &other_user] {
        assert!(!used(&api, &page.token).await);
    }
    assert_eq!(link_count(&api).await, 0);
    assert_eq!(message_count(&api).await, 0);
}

/// A wallet links by its key, by its contract (EIP-1271), and before it is deployed (ERC-6492).
/// Each link replaces the one before, and each message names the one before.
#[tokio::test]
async fn every_kind_of_wallet_links() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let app = api.create_app().await;
    let owner = PrivateKeySigner::random();
    let deployed = chain.deploy_wallet(owner.address()).await;
    let (undeployed, deploy) = chain
        .undeployed_wallet(owner.address(), unique_hash())
        .await;

    let reply = link_with(&api, &open(&api, &app, USER).await, &owner).await;
    assert_eq!(reply.status, 200, "{}", reply.text());

    let page = open(&api, &app, USER).await;
    let signature = sign(&owner, &message(&api, &page, deployed).await);
    let reply = proof(&api, &page.app_id, &page.token, deployed, &signature).await;
    assert_eq!(reply.status, 200, "{}", reply.text());

    let page = open(&api, &app, USER).await;
    let signature = chain.wrap_erc6492(
        deploy,
        &sign(&owner, &message(&api, &page, undeployed).await),
    );
    let reply = proof(&api, &page.app_id, &page.token, undeployed, &signature).await;
    assert_eq!(reply.status, 200, "{}", reply.text());

    assert_eq!(
        wallet_link(&api, app.id, USER).await.map(|(a, _)| a),
        Some(undeployed)
    );
    let pairs: Vec<(Value, Value)> = linked_messages(&api, app.id)
        .await
        .iter()
        .map(|text| {
            let body: Value = serde_json::from_str(text).expect("JSON");
            (
                body["data"]["old_address"].clone(),
                body["data"]["new_address"].clone(),
            )
        })
        .collect();
    let checksum = |address: Address| json!(address.to_checksum(None));
    assert_eq!(
        pairs,
        [
            (Value::Null, checksum(owner.address())),
            (checksum(owner.address()), checksum(deployed)),
            (checksum(deployed), checksum(undeployed)),
        ]
    );
}

/// A node provider that gives no answer, and two providers that disagree, refuse the proof and
/// leave the page unused; the page then links once both answer alike.
#[tokio::test]
async fn a_proof_the_providers_cannot_settle_leaves_the_page_unused() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let app = api.create_app().await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let page = open(&api, &app, USER).await;
    let text = message(&api, &page, wallet).await;

    chain.primary.set(Behavior::Drop);
    let reply = proof(
        &api,
        &page.app_id,
        &page.token,
        wallet,
        &sign(&owner, &text),
    )
    .await;
    assert_eq!(reply.code(503), "providers_unavailable");
    chain.primary.pass();

    // A stranger's signature, which one provider calls valid.
    let stranger = PrivateKeySigner::random();
    chain.secondary.rewrite(|method, _, result| {
        if method == "eth_call" {
            *result = json!(MAGIC_WORD);
        }
    });
    let reply = proof(
        &api,
        &page.app_id,
        &page.token,
        wallet,
        &sign(&stranger, &text),
    )
    .await;
    assert_eq!(reply.code(503), "providers_unavailable");
    chain.secondary.pass();

    assert!(!used(&api, &page.token).await);
    assert_eq!(link_count(&api).await, 0);
    let reply = proof(
        &api,
        &page.app_id,
        &page.token,
        wallet,
        &sign(&owner, &text),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
}

/// A checkout contract's address and a token's address are refused, the page stays unused, and a
/// wallet then links on it.
#[tokio::test]
async fn a_contract_address_is_refused_and_leaves_the_page_unused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let token_key = PrivateKeySigner::random();
    insert_token(&api.db, CHAIN, token_key.address()).await;
    let contract_key = PrivateKeySigner::random();
    insert_contract(&api.db, CHAIN, contract_key.address(), SIGNER).await;
    for contract in [&token_key, &contract_key] {
        let reply = link_with(&api, &page, contract).await;
        assert_eq!(reply.code(422), "wallet_refused");
        assert!(!used(&api, &page.token).await);
    }
    assert_eq!(link_count(&api).await, 0);
    assert_eq!(message_count(&api).await, 0);
    let wallet = PrivateKeySigner::random();
    assert_eq!(link_with(&api, &page, &wallet).await.status, 200);
}

/// The link routes run as `honist_http` only: with the payout pages' connections closed, a page
/// opens, gives its message, and links. A payout page route, which takes those connections, fails.
#[tokio::test]
async fn the_link_routes_take_no_worker_connection() {
    let api = TestApi::without_worker(no_providers()).await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let key = PrivateKeySigner::random();
    let reply = link_with(&api, &page, &key).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        wallet_link(&api, app.id, USER).await.map(|(a, _)| a),
        Some(key.address())
    );
    let payout = post_json(
        &api,
        payout_page::MESSAGE_PATH,
        &json!({"page": format!("hp_{}", "0".repeat(64)), "address": key.address().to_checksum(None)}),
    )
    .await;
    assert_eq!(payout.code(500), "internal_error");
}

/// The head of a `POST` to `path` with a JSON body of `length` bytes, closing after the reply.
fn head(path: &str, length: usize) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {length}\r\n\r\n"
    )
}

/// The head of a `POST` to `path` with a chunked JSON body, closing after the reply.
fn chunked_head(path: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
         Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
    )
}

fn padded(body: &Value, len: usize) -> Vec<u8> {
    let mut bytes = body.to_string().into_bytes();
    assert!(bytes.len() <= len);
    bytes.resize(len, b' ');
    bytes
}

/// The message route reads at most 1 KiB and the proof route at most 64 KiB, counted in bytes,
/// whether the head announces the length or the body comes in chunks. A head that announces more
/// is refused before any of its body is sent.
#[tokio::test]
async fn each_link_route_reads_a_bounded_body() {
    assert_eq!(MAX_MESSAGE_BODY_BYTES, 1024);
    assert_eq!(MAX_PROOF_BODY_BYTES, 64 * 1024);
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let key = PrivateKeySigner::random();
    let page = open(&api, &app, USER).await;
    let request = message_body(&page.app_id, &page.token, key.address());
    for len in [MAX_MESSAGE_BODY_BYTES, MAX_MESSAGE_BODY_BYTES + 1] {
        let body = padded(&request, len);
        let sized = api.send(api.post(MESSAGE_PATH).body(body.clone())).await;
        let chunked = api.send_chunked(&chunked_head(MESSAGE_PATH), &body).await;
        for reply in [sized, chunked] {
            if len == MAX_MESSAGE_BODY_BYTES {
                assert_eq!(reply.status, 200, "{}", reply.text());
            } else {
                assert_eq!(reply.code(413), "body_too_large");
            }
        }
    }
    let reply = api
        .send_head_only(&head(MESSAGE_PATH, MAX_MESSAGE_BODY_BYTES + 1))
        .await;
    assert_eq!(reply.code(413), "body_too_large");

    let sized_page = open(&api, &app, USER).await;
    let chunked_page = open(&api, &app, USER).await;
    let proof_of = |page: &Page| {
        let page = page.clone();
        let key = key.clone();
        let api = &api;
        async move {
            let signature = sign(&key, &message(api, &page, key.address()).await);
            proof_body(&page.app_id, &page.token, key.address(), &signature)
        }
    };
    let sized_proof = proof_of(&sized_page).await;
    let chunked_proof = proof_of(&chunked_page).await;
    let over = api
        .send(
            api.post(PROOF_PATH)
                .body(padded(&sized_proof, MAX_PROOF_BODY_BYTES + 1)),
        )
        .await;
    assert_eq!(over.code(413), "body_too_large");
    let over = api
        .send_chunked(
            &chunked_head(PROOF_PATH),
            &padded(&chunked_proof, MAX_PROOF_BODY_BYTES + 1),
        )
        .await;
    assert_eq!(over.code(413), "body_too_large");
    let reply = api
        .send_head_only(&head(PROOF_PATH, MAX_PROOF_BODY_BYTES + 1))
        .await;
    assert_eq!(reply.code(413), "body_too_large");
    assert!(!used(&api, &sized_page.token).await);
    assert!(!used(&api, &chunked_page.token).await);

    let at = api
        .send(
            api.post(PROOF_PATH)
                .body(padded(&sized_proof, MAX_PROOF_BODY_BYTES)),
        )
        .await;
    assert_eq!(at.status, 200, "{}", at.text());
    let at = api
        .send_chunked(
            &chunked_head(PROOF_PATH),
            &padded(&chunked_proof, MAX_PROOF_BODY_BYTES),
        )
        .await;
    assert_eq!(at.status, 200, "{}", at.text());
}

/// One connection that announces a 64 KiB body to the message route, sends all but 1 KiB of it,
/// and stalls. Returns what came back before the server closed the connection, or `None` when the
/// server kept it open for `REQUEST_TIMEOUT`. A read that ends in a reset ends the reply.
async fn stalled_message_request(address: &str, body: &[u8]) -> Option<Vec<u8>> {
    let mut stream = stalled_connect(address).await;
    stream
        .write_all(head(MESSAGE_PATH, STALLED_BODY_ANNOUNCED).as_bytes())
        .await
        .expect("send the head");
    // The server may refuse and close before the body is all sent.
    let _ = stream.write_all(body).await;
    let mut sent_back = Vec::new();
    match tokio::time::timeout(REQUEST_TIMEOUT, stream.read_to_end(&mut sent_back)).await {
        Ok(_) => Some(sent_back),
        Err(_) => None,
    }
}

/// A connection to `address`. A connect that times out is tried again, `STALLED_CONNECT_ATTEMPTS`
/// times in all; any other connect error ends the test.
async fn stalled_connect(address: &str) -> tokio::net::TcpStream {
    let mut attempt = 1;
    loop {
        match tokio::net::TcpStream::connect(address).await {
            Ok(stream) => return stream,
            Err(error)
                if error.kind() == std::io::ErrorKind::TimedOut
                    && attempt < STALLED_CONNECT_ATTEMPTS =>
            {
                attempt += 1;
            }
            Err(error) => panic!("connect, attempt {attempt}: {error}"),
        }
    }
}

/// A thousand connections that each announce a 64 KiB body to the message route, send most of it,
/// and stall do not make the engine hold their bytes: it refuses each at its head and closes the
/// connection while the client still owes the rest.
#[tokio::test]
async fn stalled_bodies_over_the_message_limit_are_dropped() {
    let api = TestApi::new().await;
    let body = vec![b' '; STALLED_BODY_SENT];
    let ended = join_all(
        (0..STALLED_CONNECTIONS).map(|_| stalled_message_request(api.listen_address(), &body)),
    )
    .await;
    let open = ended.iter().filter(|reply| reply.is_none()).count();
    assert_eq!(open, 0, "the engine held {open} stalled connections open");
    for reply in ended.iter().flatten() {
        let text = String::from_utf8_lossy(reply);
        assert!(text.starts_with("HTTP/1.1 413 "), "{text}");
        assert!(text.contains("\"body_too_large\""), "{text}");
    }
}

/// No page token, API key, or signature reaches a log line or a refusal, at every log level: not
/// when a page opens, links, or is refused, and not when a body naming the token is refused.
#[tokio::test]
async fn no_page_token_reaches_a_log_or_a_refusal() {
    let chain = Chain::start().await;
    let api = TestApi::with_providers(chain.providers()).await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let key = PrivateKeySigner::random();
    let mut replies = Vec::new();
    let mut bad = message_body(&page.app_id, &page.token, key.address());
    bad["extra"] = json!(page.token);
    replies.push(post_json(&api, MESSAGE_PATH, &bad).await);
    replies.push(
        api.send(
            api.post(PROOF_PATH)
                .body(format!("{{\"page\": \"{}\", ", page.token)),
        )
        .await,
    );
    let text = message(&api, &page, key.address()).await;
    let signature = sign(&key, &text);
    replies.push(
        proof(
            &api,
            &page.app_id,
            &page.token,
            PrivateKeySigner::random().address(),
            &signature,
        )
        .await,
    );
    replies.push(proof(&api, &page.app_id, &page.token, key.address(), &signature).await);
    replies.push(proof(&api, &page.app_id, &page.token, key.address(), &signature).await);
    assert_eq!(replies[0].code(400), "invalid_body");
    assert_eq!(replies[1].code(400), "invalid_body");
    assert_eq!(replies[2].code(422), "wallet_not_proven");
    assert_eq!(replies[3].status, 200);
    assert_eq!(replies[4].code(404), "page_unavailable");
    let signature_hex = hex::encode(&signature);
    let logged = logs();
    for secret in [page.token.as_str(), app.key.as_str(), &signature_hex] {
        assert!(!logged.contains(secret), "a secret reached a log line");
        for reply in &replies {
            assert!(!reply.text().contains(secret), "{reply:?}");
        }
    }
}

/// The link page's content security policy, and that of its files: no inline script, styles from
/// the engine's origin and Base Account's dialog by their hashes, connections to the engine's
/// origin alone, no framing, and no string written into the page as HTML.
const LINK_PAGE_POLICY: &str = "default-src 'none'; script-src 'self'; \
                                style-src 'self' 'sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=' \
                                'sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk='; \
                                font-src data:; img-src data:; connect-src 'self'; base-uri 'none'; \
                                form-action 'none'; frame-ancestors 'none'; \
                                require-trusted-types-for 'script'; trusted-types 'none'";
/// The link page's files under `/v1/link-page/files/`, each with its content type.
const LINK_PAGE_FILES: [(&str, &str); 6] = [
    ("link.mjs", "text/javascript; charset=utf-8"),
    ("link.css", "text/css; charset=utf-8"),
    ("wallets.mjs", "text/javascript; charset=utf-8"),
    ("walletconnect.mjs", "text/javascript; charset=utf-8"),
    ("qr.mjs", "text/javascript; charset=utf-8"),
    (
        "vendor/base-account.min.js",
        "text/javascript; charset=utf-8",
    ),
];

/// The page and its files are served so that they are not cached, framed, named in a `Referer`,
/// or read as another type than their own, under one policy. The page holds no inline script or
/// style, loads its module and style from the engine, and names the chain of the engine's
/// deployment, for which Base Account signs; the module sends the app id and the token to the
/// two routes.
#[tokio::test]
async fn the_link_page_loads_its_script_and_style_from_the_engine() {
    let api = TestApi::new().await;
    let mut served = vec![(PAGE_PATH.to_owned(), "text/html; charset=utf-8")];
    served.extend(
        LINK_PAGE_FILES
            .map(|(file, content_type)| (format!("{PAGE_PATH}/files/{file}"), content_type)),
    );
    let mut bodies = Vec::new();
    for (path, content_type) in served {
        let response = api.get_request(&path).send().await.expect("page");
        assert_eq!(response.status().as_u16(), 200, "{path}");
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        };
        assert_eq!(header("content-type"), content_type, "{path}");
        assert_eq!(header("cache-control"), "no-store", "{path}");
        assert_eq!(header("referrer-policy"), "no-referrer", "{path}");
        assert_eq!(header("x-frame-options"), "DENY", "{path}");
        assert_eq!(header("x-content-type-options"), "nosniff", "{path}");
        assert_eq!(
            header("content-security-policy"),
            LINK_PAGE_POLICY,
            "{path}"
        );
        // Base Account's window reaches the page through `window.opener`, which a
        // `same-origin` opener policy takes away.
        assert_eq!(header("cross-origin-opener-policy"), "", "{path}");
        bodies.push(response.text().await.expect("body"));
    }
    let html = &bodies[0];
    assert!(html.contains("<script type=\"module\" src=\"link-page/files/link.mjs\"></script>"));
    assert!(html.contains("<link rel=\"stylesheet\" href=\"link-page/files/link.css\">"));
    assert!(
        !html.contains("<script>"),
        "the page holds an inline script"
    );
    assert!(!html.contains("<style"), "the page holds an inline style");
    assert!(
        html.contains(&format!("data-chain-id=\"{}\"", CHAIN.get())),
        "the page names no chain"
    );
    let module = &bodies[1];
    for part in [
        MESSAGE_PATH,
        PROOF_PATH,
        "app_id",
        "location.hash",
        "eth_requestAccounts",
        "personal_sign",
    ] {
        assert!(module.contains(part), "{part}");
    }
    for missing in [
        "/v1/link-page/files/",
        "/v1/link-page/files/main.mjs",
        "/v1/link-page/files/page.html",
        "/v1/link-page/files/vendor/NOTES.md",
        "/v1/link-page/files/vendor/walletconnect.js",
    ] {
        let status = api
            .get_request(missing)
            .send()
            .await
            .expect("file")
            .status();
        assert_eq!(status.as_u16(), 404, "{missing}");
    }
}

/// A relink that waited for the link row reads the old address and the clock once it holds the
/// row: of two links of one user, the one that commits later names the other's wallet as its old
/// address and has the later proven time, so an app that keeps the message with the latest time
/// keeps the wallet the engine pays. A gate holds the first proof inside its upsert, after that
/// statement and its transaction began, while the second proof links and commits.
#[tokio::test]
async fn a_relink_that_waited_for_the_link_row_keeps_the_chain() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let first = link(&api, &app, USER).await;
    let held_page = open(&api, &app, USER).await;
    let other_page = open(&api, &app, USER).await;
    let held_key = PrivateKeySigner::random();
    let other_key = PrivateKeySigner::random();
    let held_signature = sign(
        &held_key,
        &message(&api, &held_page, held_key.address()).await,
    );
    let other_signature = sign(
        &other_key,
        &message(&api, &other_page, other_key.address()).await,
    );

    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE TABLE test_gated (address bytea PRIMARY KEY); \
         CREATE FUNCTION test_gate() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$ \
         BEGIN \
             IF EXISTS (SELECT FROM test_gated WHERE address = NEW.address) THEN \
                 PERFORM pg_advisory_xact_lock({GATE_LOCK}); \
             END IF; \
             RETURN NEW; \
         END $$; \
         CREATE TRIGGER test_gate BEFORE INSERT ON wallet_links \
             FOR EACH ROW EXECUTE FUNCTION test_gate();"
    )))
    .execute(&mut api.db.owner().await)
    .await
    .expect("gate");
    sqlx::query("INSERT INTO test_gated VALUES ($1)")
        .bind(Db(held_key.address()))
        .execute(&api.db.superuser)
        .await
        .expect("gated address");
    let mut gate = api.db.superuser.acquire().await.expect("gate connection");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(GATE_LOCK)
        .execute(&mut *gate)
        .await
        .expect("close the gate");

    let held = proof(
        &api,
        &held_page.app_id,
        &held_page.token,
        held_key.address(),
        &held_signature,
    );
    let other_then_open = async {
        wait_until("the held proof at the gate", || async {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted",
            )
            .fetch_one(&api.db.superuser)
            .await
            .expect("pg_locks");
            waiting > 0
        })
        .await;
        let reply = proof(
            &api,
            &other_page.app_id,
            &other_page.token,
            other_key.address(),
            &other_signature,
        )
        .await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(GATE_LOCK)
            .execute(&mut *gate)
            .await
            .expect("open the gate");
    };
    let (held_reply, ()) = tokio::join!(held, other_then_open);
    assert_eq!(held_reply.status, 200, "{}", held_reply.text());

    let (linked, proven_at) = wallet_link(&api, app.id, USER).await.expect("a link");
    assert_eq!(linked, held_key.address());
    let messages: Vec<Value> = linked_messages(&api, app.id)
        .await
        .iter()
        .map(|text| serde_json::from_str(text).expect("JSON"))
        .collect();
    assert_eq!(messages.len(), 3);
    let linking = |key: &PrivateKeySigner| {
        messages
            .iter()
            .find(|body| body["data"]["new_address"] == key.address().to_checksum(None))
            .expect("the link's message")
    };
    let (other, held) = (linking(&other_key), linking(&held_key));
    assert_eq!(other["data"]["old_address"], first.to_checksum(None));
    assert_eq!(
        held["data"]["old_address"],
        other_key.address().to_checksum(None),
        "the later link's message names a stale old address"
    );
    assert_eq!(held["data"]["proven_at"], proven_at);
    assert!(
        held["data"]["proven_at"].as_str() > other["data"]["proven_at"].as_str(),
        "the later link has the earlier proven time"
    );
}

/// The stalled body is over the message route's limit and within the proof route's, so a message
/// route that read the proof route's limit would wait for its rest. The proof route reads the
/// payout pages' bound.
#[test]
fn the_stalled_body_lies_between_the_two_limits() {
    const { assert!(STALLED_BODY_SENT > MAX_MESSAGE_BODY_BYTES) };
    const { assert!(STALLED_BODY_ANNOUNCED <= MAX_PROOF_BODY_BYTES) };
    assert_eq!(MAX_PROOF_BODY_BYTES, payout_page::MAX_PROOF_BODY_BYTES);
}

/// A page lifetime is its whole seconds: 1.999 seconds is a lifetime of 1 second, and a day less a
/// millisecond is one of 86399 seconds.
#[test]
fn a_page_lifetime_counts_whole_seconds_only() {
    for (lifetime, seconds) in [
        (Duration::from_millis(1_999), 1),
        (Duration::from_millis(86_399_999), 86_399),
    ] {
        let lifetime = PageLifetime::new(lifetime).expect("a lifetime within the bounds");
        assert_eq!(lifetime.seconds(), seconds);
    }
}

/// The `wallet_linked` message names the user id as the app wrote it, in its own case.
#[tokio::test]
async fn the_wallet_linked_message_keeps_the_case_of_the_user_id() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    for user in ["Bob-ÅÉİ", "BOB"] {
        link(&api, &app, user).await;
    }
    let users: Vec<String> = linked_messages(&api, app.id)
        .await
        .iter()
        .map(|text| {
            let message: Value = serde_json::from_str(text).expect("JSON");
            message["data"]["user_id"]
                .as_str()
                .expect("user_id")
                .to_owned()
        })
        .collect();
    assert_eq!(users, ["Bob-ÅÉİ", "BOB"]);
}

/// A proof's signature is `0x` and pairs of hex digits, nothing else: with no prefix, a capital
/// `X`, an odd digit count, nothing, or a space inside, the proof is refused as a bad body; `0x`
/// alone is no proof; and none of them links a wallet or writes a message.
#[tokio::test]
async fn a_link_proof_takes_only_the_0x_form_of_a_signature() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let key = PrivateKeySigner::random();
    let signature = sign(&key, &message(&api, &page, key.address()).await);
    let digits = hex::encode(&signature);
    let with_text = |text: String| {
        json!({
            "app_id": page.app_id,
            "page": page.token,
            "address": key.address().to_checksum(None),
            "signature": text,
        })
    };
    for (case, text) in [
        ("no prefix", digits.clone()),
        ("capital X", format!("0X{digits}")),
        ("odd digits", format!("0x{}", &digits[1..])),
        ("empty", String::new()),
        (
            "a space inside",
            format!("0x{} {}", &digits[..4], &digits[4..]),
        ),
    ] {
        let reply = post_json(&api, PROOF_PATH, &with_text(text)).await;
        assert_eq!(reply.code(400), "invalid_body", "{case}");
    }
    let reply = post_json(&api, PROOF_PATH, &with_text("0x".to_owned())).await;
    assert_ne!(reply.status, 200, "{}", reply.text());
    assert_eq!(link_count(&api).await, 0);
    assert_eq!(message_count(&api).await, 0);
    let reply = proof(&api, &page.app_id, &page.token, key.address(), &signature).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
}

/// `docs/requirements.md`, item 7: a link page takes at most ten proofs. Written out here
/// rather than read from the crate's constant, so a constant changed in the code fails here.
const PROOF_ATTEMPTS: i16 = 10;
/// The message of a link page's one refusal for a page a proof cannot use, which names the case
/// of a page that took its proofs.
const PAGE_GONE: &str =
    "this page does not exist, was used, expired, or took its 10 proofs; ask the app for a new one";

/// A signature of 65 bytes that recovers to no key's address: the engine then asks the wallet
/// contract through the node providers, of which none listens here.
const UNSETTLED_SIGNATURE: [u8; 65] = [2; 65];

/// The proofs the page of `token` has taken, as its row counts them.
async fn attempts(api: &TestApi, token: &str) -> i16 {
    sqlx::query_scalar("SELECT proof_attempts FROM link_pages WHERE token_hash = $1")
        .bind(Db(sha256(token.as_bytes())))
        .fetch_one(&api.db.superuser)
        .await
        .expect("page")
}

/// A link page takes ten proofs. Each counts before the engine reads the chain, whether the proof
/// fails, and a node provider that gives no answer counts too, or passes. The tenth proof still
/// links, and after ten the page answers every route as an expired page, before any chain read.
#[tokio::test]
async fn a_link_page_takes_ten_proofs_and_answers_the_eleventh_as_an_expired_page() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let key = PrivateKeySigner::random();

    let page = open(&api, &app, USER).await;
    for counted in 1..PROOF_ATTEMPTS {
        let reply = proof(
            &api,
            &page.app_id,
            &page.token,
            key.address(),
            &UNSETTLED_SIGNATURE,
        )
        .await;
        assert_eq!(reply.code(503), "providers_unavailable");
        assert_eq!(attempts(&api, &page.token).await, counted);
    }
    assert_eq!(link_with(&api, &page, &key).await.status, 200);
    assert_eq!(attempts(&api, &page.token).await, PROOF_ATTEMPTS);

    let page = open(&api, &app, USER).await;
    let next = PrivateKeySigner::random();
    let text = message(&api, &page, next.address()).await;
    for _ in 0..PROOF_ATTEMPTS {
        let reply = proof(
            &api,
            &page.app_id,
            &page.token,
            key.address(),
            &UNSETTLED_SIGNATURE,
        )
        .await;
        assert_eq!(reply.code(503), "providers_unavailable");
    }
    let reply = proof(
        &api,
        &page.app_id,
        &page.token,
        next.address(),
        &sign(&next, &text),
    )
    .await;
    assert_eq!(reply.code(404), "page_unavailable");
    assert_eq!(
        reply.json()["message"],
        json!(PAGE_GONE),
        "the refusal does not say that a page can run out of proofs"
    );
    let never = format!("hl_{}", "0".repeat(64));
    let missing = proof(
        &api,
        &page.app_id,
        &never,
        next.address(),
        &sign(&next, &text),
    )
    .await;
    assert_eq!(
        reply, missing,
        "a page out of proofs gets another reply than no page"
    );
    let reply = proof(
        &api,
        &page.app_id,
        &page.token,
        key.address(),
        &UNSETTLED_SIGNATURE,
    )
    .await;
    assert_eq!(reply.code(404), "page_unavailable");
    let reply = message_reply(&api, &page.app_id, &page.token, next.address()).await;
    assert_eq!(reply.code(404), "page_unavailable");
    assert_eq!(attempts(&api, &page.token).await, PROOF_ATTEMPTS);
    assert!(!used(&api, &page.token).await);
    assert_eq!(
        wallet_link(&api, app.id, USER).await.map(|(a, _)| a),
        Some(key.address())
    );
}

/// Two proofs that ask for a link page's last attempt at one moment: a session holds the page's
/// row while it sets the count to one short of the limit, both proofs wait for that row, and once
/// it commits, one proof takes the last attempt and the other gets the reply of an expired page.
#[tokio::test]
async fn two_proofs_of_a_link_page_at_one_moment_never_both_take_the_last_attempt() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let key = PrivateKeySigner::random();
    let mut holder = api.db.superuser.begin().await.expect("begin");
    sqlx::query("UPDATE link_pages SET proof_attempts = $2 WHERE token_hash = $1")
        .bind(Db(sha256(page.token.as_bytes())))
        .bind(PROOF_ATTEMPTS - 1)
        .execute(&mut *holder)
        .await
        .expect("hold the page's row");
    let both = join_all((0..2).map(|_| {
        proof(
            &api,
            &page.app_id,
            &page.token,
            key.address(),
            &UNSETTLED_SIGNATURE,
        )
    }));
    tokio::pin!(both);
    let waiting = wait_until("two proofs waiting for the page's row", || async {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock' \
                 AND query LIKE 'UPDATE link_pages SET proof_attempts%'",
        )
        .fetch_one(&api.db.superuser)
        .await
        .expect("pg_stat_activity");
        waiting == 2
    });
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
    assert_eq!(attempts(&api, &page.token).await, PROOF_ATTEMPTS);
}

/// A fault of the engine after the chain read, here a database that refuses the `wallet_linked`
/// message, gives the attempt back: it is not the user's.
#[tokio::test]
async fn a_fault_of_the_engine_gives_the_link_pages_proof_attempt_back() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let page = open(&api, &app, USER).await;
    let key = PrivateKeySigner::random();
    sqlx::raw_sql(
        "CREATE FUNCTION test_refuse_message() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'the test refuses every message'; END $$; \
         CREATE TRIGGER test_refuse_message BEFORE INSERT ON messages \
             FOR EACH ROW EXECUTE FUNCTION test_refuse_message();",
    )
    .execute(&mut api.db.owner().await)
    .await
    .expect("refusing trigger");
    assert_eq!(
        link_with(&api, &page, &key).await.code(500),
        "internal_error"
    );
    assert_eq!(attempts(&api, &page.token).await, 0);

    sqlx::raw_sql("DROP TRIGGER test_refuse_message ON messages")
        .execute(&mut api.db.owner().await)
        .await
        .expect("drop the trigger");
    assert_eq!(link_with(&api, &page, &key).await.status, 200);
    assert_eq!(attempts(&api, &page.token).await, 1);
}
