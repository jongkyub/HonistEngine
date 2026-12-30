//! A database of its own for each test, rows to fill it with, an HTTP server that receives the
//! messages, and a capture of every `tracing` event.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::env;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use honist_db::{AppId, Db, HttpPool, WorkerPool};
use honist_dispatch::{Dispatcher, WebhookSecretKey, new_webhook_secret};
use http::{HeaderMap, Request, Response, StatusCode};
use http_body::Frame;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tracing::field::{Field, Visit};
use tracing::subscriber::DefaultGuard;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context as LayerContext, Layer, SubscriberExt};
use uuid::Uuid;

/// The superuser address of a throwaway Postgres 18, as `just db-up` exports it.
const DATABASE_URL_VAR: &str = "HONIST_TEST_DATABASE_URL";
const DATABASE_PREFIX: &str = "honist_dispatch_test_";
/// Enough for a dispatcher's claim and the records of its attempts in flight.
const WORKER_CONNECTIONS: u32 = 12;
const OTHER_CONNECTIONS: u32 = 2;
/// Base Sepolia.
const CHAIN: i64 = 84_532;
/// Every test server listens here and nowhere else.
const LOOPBACK: &str = "127.0.0.1";
/// How often a test looks again for what it waits for.
const WAIT_STEP: Duration = Duration::from_millis(10);
const KEY_LEN: usize = 32;
const ADDRESS_LEN: usize = 20;
const HASH_LEN: usize = 32;
const SIGNATURE_LEN: usize = 65;
const MICROS_PER_SECOND: i64 = 1_000_000;
/// How long `end_worker_sessions` waits for each session to end.
const SESSION_END_WAIT: Duration = Duration::from_secs(5);

/// The `alert` field of each event an operator's monitor matches on, spelled out here rather than
/// read from the code, so an alert whose name changes fails a test.
pub const SECRET_ALERT: &str = "webhook_secret_unopenable";
pub const FAILING_ALERT: &str = "webhook_delivery_failing";
pub const DATABASE_ALERT: &str = "dispatch_database_error";

/// The write of the dispatcher that `TestDb::refuse_writes` makes the database refuse.
#[derive(Clone, Copy, Debug)]
pub enum Refuse {
    /// The claim, the one update of a message row that adds an attempt.
    Claims,
    /// The records of delivered and of failed attempts, which leave the attempt count as it is.
    Records,
}

/// A fresh database with the migrations applied. Dropping it drops the database.
pub struct TestDb {
    name: String,
    admin: PgConnectOptions,
    /// The `honist_worker` role, through which the tests seed rows.
    pub worker: PgPool,
    pub http: HttpPool,
    /// The server's superuser on this database, which reads the rows that are really there.
    pub superuser: PgPool,
}

fn admin_options() -> PgConnectOptions {
    let url = env::var(DATABASE_URL_VAR).unwrap_or_else(|_| {
        panic!(
            "{DATABASE_URL_VAR} is not set: run `just check-rust`, or `just db-up` and export it"
        )
    });
    url.parse().expect("HONIST_TEST_DATABASE_URL")
}

impl TestDb {
    pub async fn new() -> Self {
        let admin = admin_options();
        let name =
            honist_test_db::migrated_database(&admin, DATABASE_PREFIX, &honist_test_db::MIGRATIONS)
                .await;

        let http =
            HttpPool::new(pool(&admin, &name, honist_db::HTTP_ROLE, OTHER_CONNECTIONS).await)
                .await
                .expect("HttpPool");
        let worker = pool(&admin, &name, honist_db::WORKER_ROLE, OTHER_CONNECTIONS).await;
        let superuser = PgPoolOptions::new()
            .max_connections(OTHER_CONNECTIONS)
            .connect_with(admin.clone().database(&name))
            .await
            .expect("connect as the superuser");
        // The token and the checkout contract in use that every order of the test names.
        sqlx::query("INSERT INTO tokens (chain_id, address, decimals) VALUES ($1, $2, 6)")
            .bind(CHAIN)
            .bind(unique_address())
            .execute(&worker)
            .await
            .expect("token");
        sqlx::query(
            "INSERT INTO checkout_contracts (chain_id, address, signer, deployed_block, code_hash) \
             VALUES ($1, $2, $3, 1, $4)",
        )
        .bind(CHAIN)
        .bind(unique_address())
        .bind(unique_address())
        .bind(random_bytes::<HASH_LEN>().to_vec())
        .execute(&worker)
        .await
        .expect("checkout contract");
        sqlx::query("UPDATE checkout_contracts SET verified_at = now()")
            .execute(&worker)
            .await
            .expect("verify contract");
        Self {
            name,
            admin,
            worker,
            http,
            superuser,
        }
    }

    pub async fn dispatcher(&self, key: &TestKey) -> Dispatcher {
        self.dispatcher_with_connections(key, WORKER_CONNECTIONS)
            .await
    }

    /// A dispatcher with a worker pool of its own, as a dispatcher in another process would
    /// have, of at most `connections`.
    pub async fn dispatcher_with_connections(&self, key: &TestKey, connections: u32) -> Dispatcher {
        let pool = pool(&self.admin, &self.name, honist_db::WORKER_ROLE, connections).await;
        let pool = WorkerPool::new(pool).await.expect("WorkerPool");
        Dispatcher::new(pool, key.key()).expect("dispatcher")
    }

    /// A dispatcher whose sessions read a database clock `ahead` of the server's, so the host's
    /// clock is `ahead` behind the database's as that dispatcher sees it. Its sessions find the
    /// function `test_clock.now()`, which returns `pg_catalog.now()` plus `ahead`, before the
    /// built-in `now()`, because their search_path names the schema `test_clock` first.
    pub async fn dispatcher_with_clock_ahead(&self, key: &TestKey, ahead: Duration) -> Dispatcher {
        for statement in [
            "CREATE SCHEMA test_clock".to_owned(),
            format!(
                "CREATE FUNCTION test_clock.now() RETURNS timestamptz LANGUAGE sql STABLE \
                 AS $$ SELECT pg_catalog.now() + make_interval(secs => {}) $$",
                ahead.as_secs()
            ),
            format!(
                "GRANT USAGE ON SCHEMA test_clock TO {}",
                honist_db::WORKER_ROLE
            ),
            format!(
                "GRANT EXECUTE ON FUNCTION test_clock.now() TO {}",
                honist_db::WORKER_ROLE
            ),
        ] {
            sqlx::query(AssertSqlSafe(statement))
                .execute(&self.superuser)
                .await
                .expect("the clock ahead");
        }
        let options = self
            .admin
            .clone()
            .username(honist_db::WORKER_ROLE)
            .database(&self.name)
            .options([("search_path", "test_clock,pg_catalog,public")]);
        let pool = PgPoolOptions::new()
            .max_connections(WORKER_CONNECTIONS)
            .connect_with(options)
            .await
            .expect("connect with the clock ahead");
        let pool = WorkerPool::new(pool).await.expect("WorkerPool");
        Dispatcher::new(pool, key.key()).expect("dispatcher")
    }

    /// The database's name, for a child process to open with `dispatcher_on`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Ends every session the `honist_worker` role has on this database, the dispatchers' and
    /// the tests' own, and waits until each has ended. A pool replaces an idle session that
    /// ended before it hands the connection out; a statement that was running fails.
    pub async fn end_worker_sessions(&self) {
        let ended: Vec<bool> = sqlx::query_scalar(
            "SELECT pg_terminate_backend(pid, $2) FROM pg_stat_activity \
             WHERE datname = current_database() AND usename = $1",
        )
        .bind(honist_db::WORKER_ROLE)
        .bind(i64::try_from(SESSION_END_WAIT.as_millis()).expect("millis"))
        .fetch_all(&self.superuser)
        .await
        .expect("pg_terminate_backend");
        assert!(ended.iter().all(|done| *done), "a session did not end");
    }

    /// How many `honist_worker` statements wait for a row lock on this database.
    pub async fn worker_lock_waits(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND usename = $1 AND wait_event_type = 'Lock'",
        )
        .bind(honist_db::WORKER_ROLE)
        .fetch_one(&self.superuser)
        .await
        .expect("pg_stat_activity")
    }

    /// The database's clock, in microseconds since the unix epoch.
    pub async fn now_micros(&self) -> i64 {
        sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp()) * 1000000)::bigint")
            .fetch_one(&self.superuser)
            .await
            .expect("clock")
    }

    pub async fn message(&self, event_id: Uuid) -> MessageRow {
        let (attempts, next_attempt_at, delivered_at): (i32, i64, Option<i64>) = sqlx::query_as(
            "SELECT attempts, (extract(epoch FROM next_attempt_at) * 1000000)::bigint, \
                 (extract(epoch FROM delivered_at) * 1000000)::bigint \
             FROM messages WHERE event_id = $1",
        )
        .bind(event_id)
        .fetch_one(&self.superuser)
        .await
        .expect("message row");
        MessageRow {
            attempts,
            next_attempt_at,
            delivered_at,
        }
    }

    /// Makes the message due now, as if its wait or its lease had passed.
    pub async fn make_due(&self, event_id: Uuid) {
        let done = sqlx::query("UPDATE messages SET next_attempt_at = now() WHERE event_id = $1")
            .bind(event_id)
            .execute(&self.worker)
            .await
            .expect("make due");
        assert_eq!(done.rows_affected(), 1);
    }

    /// Makes the database refuse every write of the kind `which` to `messages` with an error,
    /// as a database that fails a write would, until `allow_writes`. Each refused write adds one
    /// to the count `refused_writes` returns, which the rollback of the refused write keeps.
    pub async fn refuse_writes(&self, which: Refuse) {
        let condition = match which {
            Refuse::Claims => "NEW.attempts <> OLD.attempts",
            Refuse::Records => "NEW.attempts = OLD.attempts",
        };
        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE SEQUENCE IF NOT EXISTS public.refused_writes; \
             CREATE OR REPLACE FUNCTION public.refuse_write() RETURNS trigger \
                 LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$ \
             BEGIN \
                 PERFORM nextval('public.refused_writes'); \
                 RAISE EXCEPTION 'the test refuses this write'; \
             END $$; \
             CREATE TRIGGER refuse_write BEFORE UPDATE ON public.messages FOR EACH ROW \
                 WHEN ({condition}) EXECUTE FUNCTION public.refuse_write();"
        )))
        .execute(&self.superuser)
        .await
        .expect("refuse writes");
    }

    /// Lets every write through again. It waits for the transactions of refused writes to end.
    pub async fn allow_writes(&self) {
        sqlx::raw_sql("DROP TRIGGER refuse_write ON public.messages")
            .execute(&self.superuser)
            .await
            .expect("allow writes");
    }

    /// How many writes `refuse_writes` has refused on this database.
    pub async fn refused_writes(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM public.refused_writes",
        )
        .fetch_one(&self.superuser)
        .await
        .expect("refused writes")
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // The test's own runtime may be single-threaded and is blocked here, so a thread with a
        // runtime of its own drops the database. FORCE ends this test's open connections.
        let admin = self.admin.clone();
        let sql = format!("DROP DATABASE {} WITH (FORCE)", self.name);
        let dropped = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async move {
                    let mut conn = PgConnection::connect_with(&admin).await?;
                    sqlx::query(AssertSqlSafe(sql)).execute(&mut conn).await
                })
        })
        .join();
        if !std::thread::panicking() {
            dropped.expect("drop thread").expect("DROP DATABASE");
        }
    }
}

async fn pool(admin: &PgConnectOptions, database: &str, role: &str, connections: u32) -> PgPool {
    PgPoolOptions::new()
        .max_connections(connections)
        .connect_with(admin.clone().username(role).database(database))
        .await
        .unwrap_or_else(|e| panic!("connect as {role}: {e}"))
}

/// A dispatcher on the database `name`, which a test in another process made.
pub async fn dispatcher_on(name: &str, key: &TestKey) -> Dispatcher {
    let pool = pool(
        &admin_options(),
        name,
        honist_db::WORKER_ROLE,
        WORKER_CONNECTIONS,
    )
    .await;
    let pool = WorkerPool::new(pool).await.expect("WorkerPool");
    Dispatcher::new(pool, key.key()).expect("dispatcher")
}

/// A message row as the superuser reads it. Times are microseconds since the unix epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageRow {
    pub attempts: i32,
    pub next_attempt_at: i64,
    pub delivered_at: Option<i64>,
}

pub const fn seconds(count: i64) -> i64 {
    count * MICROS_PER_SECOND
}

/// The key the webhook secrets are encrypted under, with its bytes kept for the leak checks.
#[derive(Clone, Copy)]
pub struct TestKey(pub [u8; KEY_LEN]);

impl TestKey {
    pub fn random() -> Self {
        Self(random_bytes())
    }

    pub fn key(&self) -> WebhookSecretKey {
        WebhookSecretKey::from_bytes(self.0)
    }

    /// The key's bytes in hex, for a child process.
    pub fn to_hex(self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    pub fn from_hex(hex: &str) -> Self {
        let mut bytes = [0; KEY_LEN];
        assert_eq!(hex.len(), 2 * KEY_LEN, "{hex}");
        for (byte, pair) in bytes.iter_mut().zip(hex.as_bytes().chunks(2)) {
            let pair = std::str::from_utf8(pair).expect("hex");
            *byte = u8::from_str_radix(pair, 16).expect("hex");
        }
        Self(bytes)
    }
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    for chunk in bytes.chunks_mut(HASH_LEN / 2) {
        let random = Uuid::new_v4();
        chunk.copy_from_slice(&random.as_bytes()[..chunk.len()]);
    }
    bytes
}

/// An address no other row holds and that is not zero.
fn unique_address() -> Vec<u8> {
    let mut address = vec![0; ADDRESS_LEN];
    address[ADDRESS_LEN - HASH_LEN / 2..].copy_from_slice(Uuid::now_v7().as_bytes());
    address
}

/// An app as a test made it: its id and the secret its server checks with.
#[derive(Clone, Debug)]
pub struct TestApp {
    pub id: AppId,
    pub secret: String,
}

/// An app whose webhook URL is `url`, with a new secret sealed under `key`.
pub async fn add_app(db: &TestDb, key: &TestKey, url: &str) -> TestApp {
    let id = AppId::from_uuid(Uuid::now_v7());
    let (secret, sealed) = new_webhook_secret(&key.key(), id).expect("new secret");
    sqlx::query(
        "INSERT INTO apps (id, name, payout_wallet, payout_wallet_proven_at, webhook_url, \
             api_key_hash, webhook_secret, webhook_secret_nonce) \
         VALUES ($1, 'app', $2, now(), $3, $4, $5, $6)",
    )
    .bind(Db(id))
    .bind(unique_address())
    .bind(url)
    .bind(random_bytes::<HASH_LEN>().to_vec())
    .bind(&sealed.ciphertext)
    .bind(&sealed.nonce)
    .execute(&db.worker)
    .await
    .expect("app");
    TestApp {
        id,
        secret: secret.reveal().to_string(),
    }
}

/// `count` waiting orders of `app` that pay its payout wallet, written by the HTTP role as the
/// order route writes them. Returns their ids.
async fn add_orders(db: &TestDb, app: AppId, count: i64) -> Vec<Uuid> {
    let mut tx = db.http.begin(app).await.expect("begin");
    let ids = sqlx::query_scalar(
        "INSERT INTO orders (id, app_id, user_id, receiver, token_id, amount, deadline, \
             checkout_contract_id, terms_digest, signature, request_id, request_hash, \
             created_block) \
         SELECT o.id, a.id, 'user-1', a.payout_wallet, t.id, 1000000, 1700000000, c.id, \
             sha256(uuid_send(o.id)), $2, o.id::text, sha256(uuid_send(o.id)), 1000 \
         FROM (SELECT uuidv7() AS id FROM generate_series(1, $3)) o, \
             apps a, tokens t, checkout_contracts c \
         WHERE a.id = $1 RETURNING id",
    )
    .bind(Db(app))
    .bind(vec![0u8; SIGNATURE_LEN])
    .bind(count)
    .fetch_all(&mut *tx)
    .await
    .expect("orders");
    tx.commit().await.expect("commit orders");
    ids
}

/// `count` `expired` messages of `app`, each of an order of its own and due now, written with
/// their history rows as the engine's one write path writes them. Returns their event ids.
pub async fn add_messages(db: &TestDb, app: AppId, body: &str, count: i64) -> Vec<Uuid> {
    let orders = add_orders(db, app, count).await;
    sqlx::query_scalar(
        "WITH expired AS ( \
             UPDATE orders SET status = 'expired', sequence = 1 WHERE id = ANY($1) \
             RETURNING app_id, id \
         ), history AS ( \
             INSERT INTO order_history (app_id, order_id, sequence, event, old_status, \
                 new_status, block_number) \
             SELECT app_id, id, 1, 'status_change', 'waiting', 'expired', 1000 FROM expired \
         ) \
         INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
         SELECT uuidv7(), app_id, id, 1, 'expired', $2 FROM expired RETURNING event_id",
    )
    .bind(orders)
    .bind(body)
    .fetch_all(&db.worker)
    .await
    .expect("messages")
}

/// One such message. Returns its event id.
pub async fn add_message(db: &TestDb, app: AppId, body: &str) -> Uuid {
    add_messages(db, app, body, 1).await[0]
}

/// An order of `app` that a payment record moved to `unsafe`, with its history row and its
/// `unsafe` message, written as the engine's one write path writes them. Returns the message's
/// event id.
pub async fn add_unsafe_order_message(db: &TestDb, app: &TestApp, body: &str) -> Uuid {
    let order_id = add_orders(db, app.id, 1).await[0];
    let event_id = Uuid::now_v7();
    let payer = unique_address();
    let mut tx = db.worker.begin().await.expect("begin");
    let record: i64 = sqlx::query_scalar(
        "INSERT INTO payment_records (chain_id, checkout_contract_id, block_number, block_hash, \
             tx_hash, log_index, order_id, payer, receiver, token, amount, deadline, \
             terms_digest, transfer_log_index) \
         SELECT t.chain_id, o.checkout_contract_id, 1000, $2, $3, 0, o.id, $4, o.receiver, \
             t.address, o.amount, o.deadline, o.terms_digest, 1 \
         FROM orders o JOIN tokens t ON t.id = o.token_id WHERE o.id = $1 RETURNING id",
    )
    .bind(order_id)
    .bind(random_bytes::<HASH_LEN>().to_vec())
    .bind(random_bytes::<HASH_LEN>().to_vec())
    .bind(&payer)
    .fetch_one(&mut *tx)
    .await
    .expect("payment record");
    sqlx::query(
        "UPDATE orders SET status = 'unsafe', sequence = 1, payment_record_id = $2, payer = $3 \
         WHERE id = $1",
    )
    .bind(order_id)
    .bind(record)
    .bind(&payer)
    .execute(&mut *tx)
    .await
    .expect("unsafe");
    sqlx::query(
        "INSERT INTO order_history (app_id, order_id, sequence, event, old_status, new_status, \
             payment_record_id, block_number) \
         VALUES ($1, $2, 1, 'status_change', 'waiting', 'unsafe', $3, 1000)",
    )
    .bind(Db(app.id))
    .bind(order_id)
    .bind(record)
    .execute(&mut *tx)
    .await
    .expect("history");
    sqlx::query(
        "INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
         VALUES ($1, $2, $3, 1, 'unsafe', $4)",
    )
    .bind(event_id)
    .bind(Db(app.id))
    .bind(order_id)
    .bind(body)
    .execute(&mut *tx)
    .await
    .expect("unsafe message");
    tx.commit().await.expect("commit unsafe");
    event_id
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

/// Calls `ready` every few milliseconds until it holds, and fails the test after `limit`.
pub async fn wait_until<F, Fut>(what: &str, limit: Duration, mut ready: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let started = Instant::now();
    while !ready().await {
        assert!(started.elapsed() < limit, "waited {limit:?} for {what}");
        tokio::time::sleep(WAIT_STEP).await;
    }
}

/// Checks a received request with the Standard Webhooks reference library.
pub fn verify(secret: &str, request: &Received) -> Result<(), standardwebhooks::WebhookError> {
    standardwebhooks::Webhook::new(secret)?.verify(&request.body, &request.headers)
}

/// The bytes a `whsec_` secret's base64 part decodes to.
pub fn secret_bytes(secret: &str) -> Vec<u8> {
    let encoded = secret.strip_prefix("whsec_").expect("whsec_ prefix");
    STANDARD.decode(encoded).expect("base64")
}

// ---------------------------------------------------------------------------------------------
// The receiving HTTP server

/// What the receiving server does with each request.
#[derive(Clone, Debug)]
pub enum Behavior {
    /// Replies with this status and an empty body.
    Status(u16),
    /// Replies with this redirect status, pointing at this URL.
    Redirect(u16, String),
    /// Never replies.
    Hang,
    /// Replies with the status the test passes to `Receiver::release` for this request.
    Hold,
    /// Replies with this status and a body that never ends.
    EndlessBody(u16),
    /// Closes each connection as soon as it is accepted.
    Close,
    /// Sends the head of a 200 reply one byte per `DRIP_STEP`, without reading the request, so
    /// every read of the client gets a byte long before any idle timeout while the whole head
    /// takes longer than an attempt's time bound. Requests are not counted.
    DripHead,
}

/// The reply a `DripHead` server sends: a 200 that accepts the message once it is all there.
const DRIPPED_HEAD: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
const DRIP_STEP: Duration = Duration::from_secs(1);

/// One request the server received.
#[derive(Clone, Debug)]
pub struct Received {
    pub method: String,
    pub path: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Received {
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .unwrap_or_else(|| panic!("no {name} header"))
            .to_str()
            .expect("header text")
    }
}

#[derive(Default)]
struct State {
    behavior: Option<Behavior>,
    requests: Vec<Received>,
    /// Requests whose handler runs now, per path, and the most there were at once.
    in_flight: HashMap<String, usize>,
    most_in_flight: HashMap<String, usize>,
    total_in_flight: usize,
    most_total_in_flight: usize,
    /// The reply of each held request, by its place in `requests`.
    held: HashMap<usize, oneshot::Sender<u16>>,
}

/// A real HTTP/1.1 server on 127.0.0.1. Dropping it stops the server and every connection.
pub struct Receiver {
    base: String,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl Receiver {
    pub async fn start(behavior: Behavior) -> Self {
        Self::listen(behavior, None).await
    }

    /// An HTTPS server whose certificate for 127.0.0.1 it signed itself, so no client that
    /// checks certificates trusts it. A request is counted only after a handshake completes.
    pub async fn start_self_signed(behavior: Behavior) -> Self {
        let certified = rcgen::generate_simple_self_signed(vec![LOOPBACK.to_owned()])
            .expect("self-signed certificate");
        let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
        let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(vec![certified.cert.der().clone()], key.into())
            .expect("server config");
        Self::listen(behavior, Some(TlsAcceptor::from(Arc::new(config)))).await
    }

    async fn listen(behavior: Behavior, tls: Option<TlsAcceptor>) -> Self {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.expect("bind");
        let scheme = if tls.is_some() { "https" } else { "http" };
        let base = format!("{scheme}://{}", listener.local_addr().expect("address"));
        let state = Arc::new(Mutex::new(State {
            behavior: Some(behavior),
            ..State::default()
        }));
        let task = tokio::spawn(serve(listener, Arc::clone(&state), tls));
        Self { base, state, task }
    }

    /// The server's own address, as a proxy URL names it.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// The URL of the one hook most tests use.
    pub fn url(&self) -> String {
        self.url_for("hook")
    }

    /// The URL of the hook at path `/{name}`, which counts its requests in flight on its own.
    pub fn url_for(&self, name: &str) -> String {
        format!("{}/{name}", self.base)
    }

    pub fn set(&self, behavior: Behavior) {
        self.state.lock().expect("state").behavior = Some(behavior);
    }

    pub fn requests(&self) -> Vec<Received> {
        self.state.lock().expect("state").requests.clone()
    }

    pub fn count(&self) -> usize {
        self.state.lock().expect("state").requests.len()
    }

    /// The most requests to `/{name}` whose replies were pending at once.
    pub fn most_in_flight(&self, name: &str) -> usize {
        let path = format!("/{name}");
        let state = self.state.lock().expect("state");
        state.most_in_flight.get(&path).copied().unwrap_or(0)
    }

    pub fn most_total_in_flight(&self) -> usize {
        self.state.lock().expect("state").most_total_in_flight
    }

    /// Lets the held request at place `index` reply with `status`.
    pub fn release(&self, index: usize, status: u16) {
        let sender = self
            .state
            .lock()
            .expect("state")
            .held
            .remove(&index)
            .unwrap_or_else(|| panic!("request {index} is not held"));
        sender.send(status).expect("held request still waiting");
    }

    pub async fn wait_for(&self, count: usize, limit: Duration) {
        wait_until(&format!("{count} requests"), limit, || async {
            self.count() >= count
        })
        .await;
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The URL of a port on 127.0.0.1 where nothing listens, so a connection is refused.
pub async fn refusing_url() -> String {
    let listener = TcpListener::bind((LOOPBACK, 0)).await.expect("bind");
    let address = listener.local_addr().expect("address");
    drop(listener);
    format!("http://{address}/hook")
}

type Body = BoxBody<Bytes, Infallible>;

async fn serve(listener: TcpListener, state: Arc<Mutex<State>>, tls: Option<TlsAcceptor>) {
    let mut connections = JoinSet::new();
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        while connections.try_join_next().is_some() {}
        let behavior = state.lock().expect("state").behavior.clone();
        if matches!(behavior, Some(Behavior::Close)) {
            drop(stream);
            continue;
        }
        if matches!(behavior, Some(Behavior::DripHead)) {
            connections.spawn(drip_head(stream));
            continue;
        }
        let state = Arc::clone(&state);
        let tls = tls.clone();
        connections.spawn(async move {
            let service = service_fn(move |request| handle(Arc::clone(&state), request));
            let http = http1::Builder::new();
            let _ = match tls {
                None => http.serve_connection(TokioIo::new(stream), service).await,
                // A client that refuses the certificate ends the handshake, and no request
                // reaches the service.
                Some(tls) => match tls.accept(stream).await {
                    Ok(stream) => http.serve_connection(TokioIo::new(stream), service).await,
                    Err(_) => return,
                },
            };
        });
    }
}

async fn drip_head(mut stream: TcpStream) {
    for byte in DRIPPED_HEAD {
        if stream.write_all(&[*byte]).await.is_err() {
            return;
        }
        tokio::time::sleep(DRIP_STEP).await;
    }
    // The client may take the whole reply; the connection stays open until it goes.
    std::future::pending::<()>().await;
}

/// Counts a request as in flight until its handler ends or is dropped.
struct InFlight {
    state: Arc<Mutex<State>>,
    path: String,
}

impl InFlight {
    fn enter(state: &Arc<Mutex<State>>, path: &str) -> Self {
        let mut locked = state.lock().expect("state");
        let count = locked.in_flight.entry(path.to_owned()).or_default();
        *count += 1;
        let count = *count;
        let most = locked.most_in_flight.entry(path.to_owned()).or_default();
        *most = (*most).max(count);
        locked.total_in_flight += 1;
        locked.most_total_in_flight = locked.most_total_in_flight.max(locked.total_in_flight);
        Self {
            state: Arc::clone(state),
            path: path.to_owned(),
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut locked = self.state.lock().expect("state");
        if let Some(count) = locked.in_flight.get_mut(&self.path) {
            *count -= 1;
        }
        locked.total_in_flight -= 1;
    }
}

async fn handle(
    state: Arc<Mutex<State>>,
    request: Request<Incoming>,
) -> Result<Response<Body>, Infallible> {
    let path = request.uri().path().to_owned();
    let _in_flight = InFlight::enter(&state, &path);
    let method = request.method().to_string();
    let headers = request.headers().clone();
    let body = request
        .into_body()
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .unwrap_or_default();
    // A held request can be released as soon as a test can see it.
    let (behavior, held) = {
        let mut locked = state.lock().expect("state");
        locked.requests.push(Received {
            method,
            path,
            headers,
            body,
        });
        let index = locked.requests.len() - 1;
        let behavior = locked.behavior.clone().expect("behavior");
        let held = matches!(behavior, Behavior::Hold).then(|| {
            let (sender, receiver) = oneshot::channel();
            locked.held.insert(index, sender);
            receiver
        });
        (behavior, held)
    };
    let reply = match behavior {
        Behavior::Status(status) => empty(status),
        Behavior::Redirect(status, location) => {
            let mut reply = empty(status);
            reply
                .headers_mut()
                .insert(http::header::LOCATION, location.parse().expect("location"));
            reply
        }
        Behavior::Hang => std::future::pending().await,
        Behavior::Hold => {
            let status = match held {
                Some(receiver) => receiver.await.ok(),
                None => None,
            };
            empty(status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR.as_u16()))
        }
        Behavior::EndlessBody(status) => {
            let mut reply = Response::new(Endless.boxed());
            *reply.status_mut() = StatusCode::from_u16(status).expect("status");
            reply
        }
        // `serve` handles each connection of these two without a request.
        Behavior::Close | Behavior::DripHead => empty(StatusCode::INTERNAL_SERVER_ERROR.as_u16()),
    };
    Ok(reply)
}

fn empty(status: u16) -> Response<Body> {
    let mut reply = Response::new(Empty::new().boxed());
    *reply.status_mut() = StatusCode::from_u16(status).expect("status");
    reply
}

/// A body that yields a kilobyte after a kilobyte, forever.
struct Endless;

const ENDLESS_CHUNK: [u8; 1024] = [b' '; 1024];

impl http_body::Body for Endless {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(&ENDLESS_CHUNK)))))
    }
}

// ---------------------------------------------------------------------------------------------
// Captured `tracing` events

/// One event: its level, target, message, and every field as text.
#[derive(Clone, Debug)]
pub struct CapturedEvent {
    pub level: Level,
    pub target: String,
    pub fields: BTreeMap<String, String>,
}

impl CapturedEvent {
    pub fn field(&self, name: &str) -> &str {
        self.fields
            .get(name)
            .unwrap_or_else(|| panic!("no field {name} in {self:?}"))
    }
}

impl fmt::Display for CapturedEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.level, self.target)?;
        for (name, value) in &self.fields {
            write!(f, " {name}={value}")?;
        }
        Ok(())
    }
}

/// Every event of every target and level, on the thread whose default subscriber this is.
#[derive(Clone, Default)]
pub struct Captured(Arc<Mutex<Vec<CapturedEvent>>>);

impl Captured {
    /// Starts capturing on this thread until the guard is dropped. The test's runtime must be
    /// current-thread, so every task the dispatcher starts runs on this thread too.
    pub fn start() -> (Self, DefaultGuard) {
        let captured = Self::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        (captured, tracing::subscriber::set_default(subscriber))
    }

    pub fn all(&self) -> Vec<CapturedEvent> {
        self.0.lock().expect("events").clone()
    }

    /// The events with an `alert` field since the last call.
    pub fn take_alerts(&self) -> Vec<CapturedEvent> {
        let mut events = self.0.lock().expect("events");
        let alerts = events
            .iter()
            .filter(|event| event.fields.contains_key("alert"))
            .cloned()
            .collect();
        events.retain(|event| !event.fields.contains_key("alert"));
        alerts
    }
}

struct Fields<'a>(&'a mut BTreeMap<String, String>);

impl Visit for Fields<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
}

impl<S: Subscriber> Layer<S> for Captured {
    fn on_event(&self, event: &Event<'_>, _: LayerContext<'_, S>) {
        let mut fields = BTreeMap::new();
        event.record(&mut Fields(&mut fields));
        self.0.lock().expect("events").push(CapturedEvent {
            level: *event.metadata().level(),
            target: event.metadata().target().to_owned(),
            fields,
        });
    }
}

/// Panics inside every event whose `alert` field is `alert`, so the code that raises that alert
/// panics where it raises it, as code that hits a bug would.
struct PanicOnAlert(&'static str);

impl<S: Subscriber> Layer<S> for PanicOnAlert {
    fn on_event(&self, event: &Event<'_>, _: LayerContext<'_, S>) {
        let mut fields = BTreeMap::new();
        event.record(&mut Fields(&mut fields));
        if fields.get("alert").map(String::as_str) == Some(self.0) {
            panic!("the test's subscriber panics on the {} alert", self.0);
        }
    }
}

/// Makes the code that raises `alert` panic on this thread until the guard is dropped. The
/// test's runtime must be current-thread, so every task the dispatcher starts runs on this thread
/// too.
pub fn panic_on_alert(alert: &'static str) -> DefaultGuard {
    let subscriber = tracing_subscriber::registry().with(PanicOnAlert(alert));
    tracing::subscriber::set_default(subscriber)
}
