//! API keys: the form `new_api_key` writes, one identical 401 for every key that is not the
//! app's, on every route, with no key, secret, or key hash in a reply or a log line, and a key
//! checked again once the order's body has arrived.

use std::collections::HashSet;
use std::time::Duration;

use alloy_primitives::{B256, hex};
use honist_api::new_api_key;
use honist_db::{AppId, Db};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::support::{ONE_USDC, RawRequest, Reply, TestApi, logs, verified_digest};

const KEY_PREFIX: &str = "hk_";
const APP_ID_HEX_LEN: usize = 32;
/// 256 bits as hex digits.
const SECRET_HEX_LEN: usize = 64;

/// The app id part and the secret part of a key.
fn parts(key: &str) -> (&str, &str) {
    key.strip_prefix(KEY_PREFIX)
        .and_then(|rest| rest.split_once('_'))
        .expect("hk_<app>_<secret>")
}

#[test]
fn a_new_key_names_its_app_and_carries_256_random_bits() {
    let app = AppId::from_uuid(Uuid::now_v7());
    let (key, hash) = new_api_key(app).unwrap();
    let (app_part, secret) = parts(key.expose());
    assert_eq!(app_part, app.as_uuid().simple().to_string());
    assert_eq!(app_part.len(), APP_ID_HEX_LEN);
    assert_eq!(secret.len(), SECRET_HEX_LEN);
    assert!(secret.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(
        hash.get().as_slice(),
        &Sha256::digest(key.expose().as_bytes())[..]
    );
    let (again, _) = new_api_key(app).unwrap();
    assert_ne!(parts(again.expose()).1, secret);
    // Neither type prints what it holds.
    assert!(!format!("{key:?} {hash:?}").contains(secret));
    assert!(!format!("{hash:?}").contains(&hex::encode(hash.get())));
}

#[tokio::test]
async fn every_bad_key_gets_one_identical_401_and_no_reply_or_log_holds_a_key() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let other = api.create_app().await;
    let order = api
        .post_order(&app.key, Some("mine"), &api.purchase("user-1", ONE_USDC))
        .await
        .order();
    let order_path = format!("/v1/orders/{}", order["id"].as_str().unwrap());

    let (app_part, secret) = parts(&app.key);
    let (_, other_secret) = parts(&other.key);
    let unknown_app = Uuid::now_v7().simple().to_string();
    let (fresh_key, _) = new_api_key(app.id).unwrap();
    let (_, wrong_secret) = parts(fresh_key.expose());
    let mut bad_keys = vec![
        format!("hx_{app_part}_{secret}"),
        format!("{app_part}_{secret}"),
        format!("{KEY_PREFIX}{unknown_app}_{secret}"),
        format!("{KEY_PREFIX}{app_part}_{wrong_secret}"),
        format!("{KEY_PREFIX}{app_part}_{other_secret}"),
        format!("{}0", app.key),
        app.key[..app.key.len() - 1].to_owned(),
        format!("{KEY_PREFIX}{}_{secret}", app_part.to_uppercase()),
        format!("{KEY_PREFIX}{}_{secret}", app.id.as_uuid().hyphenated()),
        format!("{KEY_PREFIX}{app_part}{secret}"),
        String::new(),
    ];
    bad_keys.retain(|key| key != &app.key);

    let mut replies: Vec<Reply> = Vec::new();
    for path in [order_path.as_str(), "/v1/users/user-1/orders"] {
        replies.push(api.send(api.get_request(path)).await);
        replies.push(
            api.send(
                api.get_request(path)
                    .header("authorization", format!("Basic {}", app.key)),
            )
            .await,
        );
        for key in &bad_keys {
            replies.push(api.get(key, path).await);
        }
    }
    let body = api.purchase("user-1", ONE_USDC);
    for key in &bad_keys {
        replies.push(api.post_order(key, Some("theirs"), &body).await);
    }
    replies.push(
        api.send(
            api.post("/v1/orders")
                .header("idempotency-key", "theirs")
                .json_body(&body),
        )
        .await,
    );

    let first = replies[0].clone();
    assert_eq!(first.code(401), "unauthorized");
    for reply in &replies {
        assert_eq!(*reply, first);
    }
    assert_eq!(api.order_count().await, 1);

    // The right key still works, and the database holds only the hash.
    assert_eq!(api.get(&app.key, &order_path).await.status, 200);
    let secrets = [
        app.key.clone(),
        other.key.clone(),
        secret.to_owned(),
        other_secret.to_owned(),
        hex::encode(Sha256::digest(app.key.as_bytes())),
        hex::encode(Sha256::digest(other.key.as_bytes())),
    ];
    let logs = logs();
    let text = first.text();
    for secret in &secrets {
        assert!(!logs.contains(secret.as_str()), "a log line holds {secret}");
        assert!(!text.contains(secret.as_str()));
    }
}

/// Every byte of a new key's secret comes from the random source: over many keys, each byte
/// position takes more than one value.
#[test]
fn every_byte_of_a_new_keys_secret_varies() {
    // A random byte has one value in all 64 keys with probability 256^-63.
    const KEYS: usize = 64;
    let app = AppId::from_uuid(Uuid::now_v7());
    let mut seen = vec![HashSet::new(); SECRET_HEX_LEN / 2];
    for _ in 0..KEYS {
        let (key, _) = new_api_key(app).unwrap();
        let secret = hex::decode(parts(key.expose()).1).unwrap();
        for (position, byte) in secret.into_iter().enumerate() {
            seen[position].insert(byte);
        }
    }
    for (position, values) in seen.iter().enumerate() {
        assert!(
            values.len() > 1,
            "byte {position} of the secret is {values:?} in all {KEYS} keys"
        );
    }
}

/// The key's whole hash is compared: a stored hash that differs from the presented key's hash in
/// its first, a middle, or its last byte refuses the key.
#[tokio::test]
async fn a_key_whose_hash_differs_from_the_stored_hash_in_one_byte_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let path = "/v1/users/user-1/orders";
    let hash = B256::from_slice(&Sha256::digest(app.key.as_bytes()));
    for byte in [0, B256::len_bytes() / 2, B256::len_bytes() - 1] {
        let mut stored = hash;
        stored[byte] ^= 1;
        set_key_hash(&api, app.id, stored).await;
        let reply = api.get(&app.key, path).await;
        assert_eq!(reply.code(401), "unauthorized", "byte {byte}");
    }
    set_key_hash(&api, app.id, hash).await;
    assert_eq!(api.get(&app.key, path).await.status, 200);
}

/// A key replaced while the request's body is held back, after the key passed its first check,
/// is refused once the body arrives: 401, no signature, and no new order, both for a new request
/// id and for a retry of a stored order. The same requests with the key unchanged create the new
/// order and return the stored one byte for byte.
#[tokio::test]
async fn a_key_replaced_while_the_body_is_held_back_is_refused_when_the_body_arrives() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let purchase = api.purchase("user-1", ONE_USDC);
    let body = serde_json::to_vec(&purchase).unwrap();
    let stored = api.post_order(&app.key, Some("stored"), &purchase).await;
    verified_digest(&stored.order());
    let hash = B256::from_slice(&Sha256::digest(app.key.as_bytes()));
    let mut replaced = hash;
    replaced[0] ^= 1;

    for request_id in ["new", "stored"] {
        let mut request = held_back(&api, &app.key, request_id, body.len()).await;
        set_key_hash(&api, app.id, replaced).await;
        request.send(&body).await;
        let refused = request.reply().await;
        assert_eq!(refused.code(401), "unauthorized", "{request_id}");
        assert!(!refused.text().contains("signature"), "{}", refused.text());
        assert_eq!(api.order_count().await, 1, "{request_id}");
        set_key_hash(&api, app.id, hash).await;
    }

    let mut request = held_back(&api, &app.key, "stored", body.len()).await;
    request.send(&body).await;
    assert_eq!(request.reply().await, stored);
    let mut request = held_back(&api, &app.key, "new", body.len()).await;
    request.send(&body).await;
    verified_digest(&request.reply().await.order());
    assert_eq!(api.order_count().await, 2);
}

/// A purchase request with `key` and `request_id` whose head the server has read and whose body
/// of `body_len` bytes it now waits for.
async fn held_back(api: &TestApi, key: &str, request_id: &str, body_len: usize) -> RawRequest {
    let mut request = api
        .send_head(&TestApi::purchase_head(key, request_id, body_len))
        .await;
    request.wait_continue().await;
    request
}

/// The key is checked again in the transaction that reads the order's terms. While the first of
/// those reads waits on a lock the test holds on `orders`, the transaction that waits already
/// holds the lock its key check took on `apps`.
#[tokio::test]
async fn the_key_is_checked_again_in_the_transaction_that_reads_the_terms() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let mut lock = api.db.superuser.begin().await.expect("begin");
    sqlx::query("LOCK TABLE orders IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .expect("lock orders");

    let body = api.purchase("user-1", ONE_USDC);
    let (reply, ()) = tokio::join!(api.post_order(&app.key, Some("locked"), &body), async {
        let reads = waiting_on(&api, "orders").await;
        let holds_apps: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM pg_locks \
                 WHERE pid = $1 AND relation = 'apps'::regclass AND granted)",
        )
        .bind(reads)
        .fetch_one(&api.db.superuser)
        .await
        .expect("pg_locks");
        assert!(
            holds_apps,
            "the transaction that reads the terms did not check the key"
        );
        lock.rollback().await.expect("unlock orders");
    });
    verified_digest(&reply.order());
}

/// How long a test waits for a request to reach a lock.
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(10);

/// The `honist_http` backend that waits for a lock on `table`, once one does.
pub async fn waiting_on(api: &TestApi, table: &str) -> i32 {
    let waiting = async {
        loop {
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT l.pid FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                 WHERE a.datname = current_database() AND a.usename = $1 \
                     AND l.relation = $2::regclass AND NOT l.granted",
            )
            .bind(honist_db::HTTP_ROLE)
            .bind(table)
            .fetch_optional(&api.db.superuser)
            .await
            .expect("pg_locks");
            if let Some(pid) = pid {
                return pid;
            }
            tokio::time::sleep(LOCK_POLL).await;
        }
    };
    tokio::time::timeout(LOCK_WAIT, waiting)
        .await
        .unwrap_or_else(|_| panic!("no request waited for {table}"))
}

async fn set_key_hash(api: &TestApi, app: AppId, hash: B256) {
    sqlx::query("UPDATE apps SET api_key_hash = $2 WHERE id = $1")
        .bind(Db(app))
        .bind(Db(hash))
        .execute(&api.db.worker)
        .await
        .expect("key hash");
}

trait JsonBody {
    fn json_body(self, body: &serde_json::Value) -> Self;
}

impl JsonBody for reqwest::RequestBuilder {
    fn json_body(self, body: &serde_json::Value) -> Self {
        self.header("content-type", "application/json")
            .body(serde_json::to_vec(body).unwrap())
    }
}
