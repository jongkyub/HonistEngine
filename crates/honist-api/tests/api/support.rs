//! A server of its own for each test: a fresh database migrated by honist-db, the router bound to
//! 127.0.0.1:0 and called over HTTP, and the order signer `honist_keys::open_order_signer` opens
//! from a plain test key on anvil's chain, or one over a `ControlledKey`. A test may start a second
//! server on the same database with a signer of its own. Rows the engine's other parts write
//! (apps, tokens, checkout contracts, blocks, payments) go in through the worker role.

use std::env;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use alloy_primitives::{Address, B256, Signature, U256, address, hex};
use alloy_signer::Signer;
use alloy_signer_local::PrivateKeySigner;
use async_trait::async_trait;
use futures_util::FutureExt;
use honist_api::payout_page::PageLifetime;
use honist_api::wallet_proof::Providers;
use honist_api::{
    ApiState, DEFAULT_PAY_CUTOFF, PageNode, PublicOrigin, WalletConnect, new_api_key, router,
};
use honist_checkout::{
    Amount, ChainId, CheckoutDeployment, Deadline, OrderId, OrderSigner, OrderTerms, TokenAddress,
    WalletAddress,
};
use honist_db::{AppId, Db, HttpPool, WorkerPool};
use honist_keys::{KeySource, Secret, open_order_signer};
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// The superuser address of a throwaway Postgres 18, as `just db-up` exports it.
const DATABASE_URL_VAR: &str = "HONIST_TEST_DATABASE_URL";
const OWNER_ROLE: &str = "honist_owner";
const DATABASE_PREFIX: &str = "honist_api_test_";
/// Enough for fifty requests at once: each holds one connection at a time.
pub const HTTP_CONNECTIONS: u32 = 10;
const OTHER_CONNECTIONS: u32 = 2;
/// Enough for twenty proofs of one page at once: each holds one connection at a time.
const WORKER_CONNECTIONS: u32 = 10;
/// The id an identity column gives a table's first row.
const FIRST_ROW_ID: i64 = 1;
/// Longer than any request takes, so a request that hangs fails its test.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Node provider endpoints where nothing listens (port 9, discard, and port 7, echo), for an engine
/// whose tests read no chain: a wallet proof that reads the chain through them gets no answer. Two
/// providers differ in their port at least.
const NO_PRIMARY_PROVIDER: &str = "http://127.0.0.1:9/primary";
const NO_SECONDARY_PROVIDER: &str = "http://127.0.0.1:7/secondary";
/// The checkout page's node, where nothing listens, for an engine whose tests load no page.
const NO_PAGE_NODE: &str = "http://127.0.0.1:9/page-node";

/// Anvil, a test chain, the only kind on which a plain key opens.
pub const CHAIN: ChainId = ChainId::new(31337);
/// Base Sepolia, the other test chain.
pub const OTHER_CHAIN: ChainId = ChainId::new(84532);
/// Anvil's first development key, the key of `SIGNER`.
pub const SIGNER_KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
pub const SIGNER: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
/// Anvil's second development key, the key of `OTHER_SIGNER`.
pub const OTHER_SIGNER_KEY: &str =
    "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
pub const OTHER_SIGNER: Address = address!("70997970C51812dc3A010C7d01b50e0d17dc79C8");
/// The address of the first contract anvil's first key deploys: the tests' checkout contract.
pub const CONTRACT: Address = address!("5FbDB2315678afecb367f032d93F642f64180aa3");
pub const DEPLOYMENT: CheckoutDeployment = CheckoutDeployment {
    chain_id: CHAIN,
    contract: CONTRACT,
    signer: SIGNER,
};
/// The default order lifetime of `docs/requirements.md`, 15 minutes.
pub const ORDER_LIFETIME_SECONDS: u64 = 15 * 60;
/// The link page lifetime of every test engine: not the default, so a page that lives the default
/// in place of the engine's setting shows.
pub const LINK_PAGE_LIFETIME_SECONDS: u64 = 10 * 60;
/// The number of the first stored block of a chain. Its time is the database's clock when the
/// engine starts (`TestApi::first_block_time`).
pub const FIRST_BLOCK: i64 = 7_000;
pub const CHECKOUT_PAGE: &str = "https://pay.example/checkout/";
/// The longest request id and user id the API takes, in bytes.
pub const LONGEST_ID: usize = 255;
/// USDC has 6 decimals.
pub const ONE_USDC: &str = "1000000";
pub const UINT256_MAX: &str =
    "115792089237316195423570985008687907853269984665640564039457584007913129639935";

static LOGS: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct LogWriter;

impl io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        LOGS.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Every log line every server of this test binary wrote, at every level.
pub fn logs() -> String {
    String::from_utf8_lossy(&LOGS.lock().unwrap()).into_owned()
}

/// The log lines of the events at `level` and above that this thread writes while the capture
/// lives, as a subscriber at that level writes them, with no span below that level. A test's
/// current-thread runtime runs the test, its server, and its HTTP clients on this thread.
pub struct ThreadLogs {
    lines: Arc<Mutex<Vec<u8>>>,
    _default: tracing::subscriber::DefaultGuard,
}

impl ThreadLogs {
    pub fn capture(level: tracing::Level) -> Self {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::clone(&lines);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(level)
            .with_ansi(false)
            .with_writer(move || BufferWriter(Arc::clone(&writer)))
            .finish();
        Self {
            lines,
            _default: tracing::subscriber::set_default(subscriber),
        }
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.lines.lock().unwrap()).into_owned()
    }
}

struct BufferWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for BufferWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture_logs() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        tracing_subscriber::fmt()
            .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
            .with_writer(|| LogWriter)
            .try_init()
            .expect("install the log capture");
    });
}

/// A fresh database with the migrations applied. Dropping it drops the database.
pub struct TestDb {
    name: String,
    admin: PgConnectOptions,
    /// What `http` and `worker` pass each connection the code hands back through before they test
    /// it and take it back.
    pub gate: ReleaseGate,
    pub http: HttpPool,
    pub worker: PgPool,
    /// `worker` as the API takes it.
    pub worker_pool: WorkerPool,
    /// The server's superuser on this database. It bypasses row-level security and every grant,
    /// so a test reads the rows that are really there through it.
    pub superuser: PgPool,
}

impl TestDb {
    async fn new() -> Self {
        let url = env::var(DATABASE_URL_VAR).unwrap_or_else(|_| {
            panic!("{DATABASE_URL_VAR} is not set: run `just check-rust`, or `just db-up` and export it")
        });
        let admin: PgConnectOptions = url.parse().expect(DATABASE_URL_VAR);
        let name =
            honist_test_db::migrated_database(&admin, DATABASE_PREFIX, &honist_test_db::MIGRATIONS)
                .await;
        let mut conn = PgConnection::connect_with(&admin)
            .await
            .unwrap_or_else(|e| panic!("no Postgres answers at {DATABASE_URL_VAR}={url}: {e}"));
        // Every session on the database acknowledges a commit before it reaches the disk, as a
        // server or a role set up for speed does, so a test sees whether the API's own setting
        // holds.
        sqlx::query(AssertSqlSafe(format!(
            "ALTER DATABASE {name} SET synchronous_commit = off"
        )))
        .execute(&mut conn)
        .await
        .expect("ALTER DATABASE");
        conn.close().await.expect("close");

        let gate = ReleaseGate::open();
        let http_raw =
            gated_pool(&admin, &name, honist_db::HTTP_ROLE, HTTP_CONNECTIONS, &gate).await;
        let http = HttpPool::new(http_raw).await.expect("HttpPool");
        let worker = gated_pool(
            &admin,
            &name,
            honist_db::WORKER_ROLE,
            WORKER_CONNECTIONS,
            &gate,
        )
        .await;
        let worker_pool = WorkerPool::new(worker.clone()).await.expect("WorkerPool");
        let superuser = PgPoolOptions::new()
            .max_connections(OTHER_CONNECTIONS)
            .connect_with(admin.clone().database(&name))
            .await
            .expect("connect as the superuser");
        Self {
            name,
            admin,
            gate,
            http,
            worker,
            worker_pool,
            superuser,
        }
    }

    /// A connection as the database's owner, the role that created its tables.
    pub async fn owner(&self) -> PgConnection {
        PgConnection::connect_with(&self.admin.clone().username(OWNER_ROLE).database(&self.name))
            .await
            .expect("connect as the owner")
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

async fn pool(admin: &PgConnectOptions, database: &str, role: &str, size: u32) -> PgPool {
    PgPoolOptions::new()
        .max_connections(size)
        .connect_with(admin.clone().username(role).database(database))
        .await
        .unwrap_or_else(|e| panic!("connect as {role}: {e}"))
}

/// `pool` whose connections pass `gate` when the code hands them back.
async fn gated_pool(
    admin: &PgConnectOptions,
    database: &str,
    role: &str,
    size: u32,
    gate: &ReleaseGate,
) -> PgPool {
    let gate = gate.clone();
    PgPoolOptions::new()
        .max_connections(size)
        .after_release(move |_, _| {
            let gate = gate.clone();
            async move {
                gate.pass().await;
                Ok(true)
            }
            .boxed()
        })
        .connect_with(admin.clone().username(role).database(database))
        .await
        .unwrap_or_else(|e| panic!("connect as {role}: {e}"))
}

/// Where a pool's connection waits, once the code hands it back, before the pool tests it and
/// takes it back. That test is the first thing the pool sends on it: when the code dropped a
/// transaction without ending it, sqlx queued the `ROLLBACK`, and the test sends it. So while
/// the gate is shut, a connection that the code left in a transaction stays in it, and the test
/// of a route sees a transaction the route did not end before its reply. A connection that waits
/// passes once the gate opens, even when the gate shuts again before the connection's task runs.
#[derive(Clone)]
pub struct ReleaseGate(Arc<tokio::sync::watch::Sender<GateState>>);

#[derive(Clone, Copy)]
struct GateState {
    open: bool,
    /// How many times the gate has opened after it was shut.
    reopened: u64,
}

impl ReleaseGate {
    fn open() -> Self {
        let state = GateState {
            open: true,
            reopened: 0,
        };
        Self(Arc::new(tokio::sync::watch::channel(state).0))
    }

    pub fn shut(&self) {
        self.0.send_modify(|state| state.open = false);
    }

    pub fn reopen(&self) {
        self.0.send_modify(|state| {
            state.open = true;
            state.reopened += 1;
        });
    }

    async fn pass(&self) {
        let mut state = self.0.subscribe();
        let seen = state.borrow().reopened;
        state
            .wait_for(|state| state.open || state.reopened > seen)
            .await
            .expect("the gate's sender lives in the pool's hook");
    }
}

/// The order signer `open_order_signer` opens from the plain test key `key` for `deployment`.
async fn plain_signer(key: &str, deployment: CheckoutDeployment) -> OrderSigner {
    open_order_signer(KeySource::PlainKey(Secret::new(key.to_owned())), deployment)
        .await
        .expect("open the test signer")
}

/// Node providers where nothing listens.
pub fn no_providers() -> Providers {
    Providers::new(
        NO_PRIMARY_PROVIDER.parse().expect("url"),
        NO_SECONDARY_PROVIDER.parse().expect("url"),
    )
    .expect("two endpoints")
}

/// The payout pages' connections, as the API takes them: the test database's worker pool, or a
/// pool that is closed, so a route that takes a connection from it fails.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Worker {
    Open,
    Closed,
}

/// `db`'s worker pool, or a closed pool of the same role.
async fn worker_pool(db: &TestDb, worker: Worker) -> WorkerPool {
    match worker {
        Worker::Open => db.worker_pool.clone(),
        Worker::Closed => {
            let raw = pool(&db.admin, &db.name, honist_db::WORKER_ROLE, 1).await;
            let closed = WorkerPool::new(raw.clone()).await.expect("WorkerPool");
            raw.close().await;
            closed
        }
    }
}

/// What the checkout page reads on an engine: the node it reads the chain through, the pay
/// cutoff, and WalletConnect when the test turns it on.
#[derive(Clone)]
pub struct PageSettings {
    pub node: PageNode,
    pub pay_cutoff: Duration,
    pub walletconnect: Option<WalletConnect>,
}

impl Default for PageSettings {
    fn default() -> Self {
        Self {
            node: PageNode::parse(NO_PAGE_NODE).expect("page node"),
            pay_cutoff: DEFAULT_PAY_CUTOFF,
            walletconnect: None,
        }
    }
}

/// The link page lifetime of every test engine but those `with_link_page_lifetime` starts.
fn test_link_page_lifetime() -> PageLifetime {
    PageLifetime::new(Duration::from_secs(LINK_PAGE_LIFETIME_SECONDS)).expect("a page lifetime")
}

/// The router over `db` with `signer`, `providers`, `worker`, `link_page_lifetime`, and `page`,
/// served on a port of its own, whose address is the engine's public origin: that origin, and the
/// task that serves it.
async fn start_server(
    db: &TestDb,
    signer: OrderSigner,
    providers: Providers,
    worker: Worker,
    link_page_lifetime: PageLifetime,
    page: PageSettings,
) -> (PublicOrigin, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let origin = PublicOrigin::parse(&base).expect("origin");
    let routes = router(ApiState {
        pool: db.http.clone(),
        signer,
        order_lifetime: Duration::from_secs(ORDER_LIFETIME_SECONDS),
        checkout_page_base: CHECKOUT_PAGE.to_owned(),
        worker: worker_pool(db, worker).await,
        public_origin: origin.clone(),
        providers,
        link_page_lifetime,
        pay_cutoff: page.pay_cutoff,
        page_node: page.node,
        walletconnect: page.walletconnect,
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, routes).await.expect("serve");
    });
    (origin, server)
}

pub fn unique_address() -> Address {
    Address::left_padding_from(Uuid::now_v7().as_bytes())
}

pub fn unique_hash() -> B256 {
    B256::left_padding_from(Uuid::now_v7().as_bytes())
}

/// An app with its API key.
#[derive(Clone, Debug)]
pub struct TestApp {
    pub id: AppId,
    pub key: String,
    pub payout: Address,
}

/// An HTTP reply: its status and its body as sent.
#[derive(Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Shows the body as text, so a failed comparison of two replies reads as JSON.
impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.status, self.text())
    }
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("reply {} is not JSON: {e}", self.text()))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// The refusal code, after checking that the reply is a refusal with `status`: a JSON object
    /// of a code and a message, and nothing else.
    pub fn code(&self, status: u16) -> String {
        assert_eq!(self.status, status, "{}", self.text());
        let json = self.json();
        let fields: Vec<&str> = json
            .as_object()
            .map(|object| object.keys().map(String::as_str).collect())
            .unwrap_or_default();
        assert_eq!(fields, ["code", "message"], "{}", self.text());
        assert!(json["message"].is_string(), "{}", self.text());
        json["code"].as_str().expect("code").to_owned()
    }

    /// The order of a 201 reply.
    pub fn order(&self) -> Value {
        assert_eq!(self.status, 201, "{}", self.text());
        self.json()
    }
}

/// The router on a port of its own, its database, the token and checkout contract in use on
/// `CHAIN`, and one stored block of that chain.
pub struct TestApi {
    /// Shared with each engine that `another_engine` starts on this database. The last of them
    /// to drop drops the database.
    pub db: Arc<TestDb>,
    /// The engine's public origin, the address it is served at.
    pub origin: PublicOrigin,
    base: String,
    client: reqwest::Client,
    pub token: Address,
    pub token_id: i64,
    pub contract_id: i64,
    /// The time of the first stored block of `CHAIN`, in unix seconds: the database's clock when
    /// the engine started, in whole seconds.
    pub first_block_time: u64,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for TestApi {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl TestApi {
    /// The engine with the signer of the checkout contract in use.
    pub async fn new() -> Self {
        Self::with_signer(SIGNER_KEY, DEPLOYMENT).await
    }

    /// The engine with the signer of the checkout contract in use, reading the chain through
    /// `providers`.
    pub async fn with_providers(providers: Providers) -> Self {
        Self::serve(
            plain_signer(SIGNER_KEY, DEPLOYMENT).await,
            providers,
            PageSettings::default(),
        )
        .await
    }

    /// The engine with the signer of the checkout contract in use, reading the chain through
    /// `providers`, whose checkout page reads `page`.
    pub async fn with_providers_and_page(providers: Providers, page: PageSettings) -> Self {
        Self::serve(plain_signer(SIGNER_KEY, DEPLOYMENT).await, providers, page).await
    }

    /// The engine with the signer of the checkout contract in use, whose checkout page reads
    /// `page`.
    pub async fn with_page(page: PageSettings) -> Self {
        Self::serve(
            plain_signer(SIGNER_KEY, DEPLOYMENT).await,
            no_providers(),
            page,
        )
        .await
    }

    /// The engine with the signer of the checkout contract in use, reading the chain through
    /// `providers`, whose payout page connections are closed: a route that takes one fails.
    pub async fn without_worker(providers: Providers) -> Self {
        Self::serve_with(
            plain_signer(SIGNER_KEY, DEPLOYMENT).await,
            providers,
            PageSettings::default(),
            Worker::Closed,
        )
        .await
    }

    /// The engine with a signer that `key` opens for `deployment`.
    pub async fn with_signer(key: &str, deployment: CheckoutDeployment) -> Self {
        Self::serve(
            plain_signer(key, deployment).await,
            no_providers(),
            PageSettings::default(),
        )
        .await
    }

    /// A second engine on this engine's database, with a signer that `key` opens for
    /// `deployment`: another server of the engine running at the same time, such as the one that
    /// takes over during a checkout contract rotation.
    pub async fn another_engine(&self, key: &str, deployment: CheckoutDeployment) -> Self {
        self.engine_on_this_database(
            key,
            deployment,
            test_link_page_lifetime(),
            PageSettings::default(),
        )
        .await
    }

    /// `another_engine` whose checkout page reads `page`.
    pub async fn another_engine_with_page(
        &self,
        key: &str,
        deployment: CheckoutDeployment,
        page: PageSettings,
    ) -> Self {
        self.engine_on_this_database(key, deployment, test_link_page_lifetime(), page)
            .await
    }

    /// A second engine on this engine's database, with the signer of the checkout contract in use
    /// and `lifetime` as its link page lifetime.
    pub async fn with_link_page_lifetime(&self, lifetime: PageLifetime) -> Self {
        self.engine_on_this_database(SIGNER_KEY, DEPLOYMENT, lifetime, PageSettings::default())
            .await
    }

    async fn engine_on_this_database(
        &self,
        key: &str,
        deployment: CheckoutDeployment,
        link_page_lifetime: PageLifetime,
        page: PageSettings,
    ) -> Self {
        let (origin, server) = start_server(
            &self.db,
            plain_signer(key, deployment).await,
            no_providers(),
            Worker::Open,
            link_page_lifetime,
            page,
        )
        .await;
        Self {
            db: Arc::clone(&self.db),
            base: origin.to_string(),
            origin,
            client: self.client.clone(),
            token: self.token,
            token_id: self.token_id,
            contract_id: self.contract_id,
            first_block_time: self.first_block_time,
            server,
        }
    }

    /// The engine with the signer of the checkout contract in use, over a key the test steers.
    pub async fn with_key(key: Arc<ControlledKey>) -> Self {
        Self::serve(
            OrderSigner::new(DEPLOYMENT, key).expect("the key is SIGNER's"),
            no_providers(),
            PageSettings::default(),
        )
        .await
    }

    async fn serve(signer: OrderSigner, providers: Providers, page: PageSettings) -> Self {
        Self::serve_with(signer, providers, page, Worker::Open).await
    }

    async fn serve_with(
        signer: OrderSigner,
        providers: Providers,
        page: PageSettings,
        worker: Worker,
    ) -> Self {
        capture_logs();
        let db = TestDb::new().await;
        // Rows before the token and the checkout contract in use, so neither is row 1 and their
        // ids differ: an order that points at another row than the one it was signed for shows.
        insert_token(&db, CHAIN, unique_address()).await;
        insert_token(&db, OTHER_CHAIN, unique_address()).await;
        insert_contract(&db, OTHER_CHAIN, unique_address(), SIGNER).await;
        let token = unique_address();
        let token_id = insert_token(&db, CHAIN, token).await;
        let contract_id = insert_contract(&db, CHAIN, CONTRACT, SIGNER).await;
        set_contract_time(&db, contract_id, "verified_at").await;
        assert!(token_id != FIRST_ROW_ID && contract_id != FIRST_ROW_ID && token_id != contract_id);

        let (origin, server) = start_server(
            &db,
            signer,
            providers,
            worker,
            test_link_page_lifetime(),
            page,
        )
        .await;
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("client");
        let mut api = Self {
            db: Arc::new(db),
            base: origin.to_string(),
            origin,
            client,
            token,
            token_id,
            contract_id,
            first_block_time: 0,
            server,
        };
        let (_, first_block_time) = api.add_block_aged(CHAIN, Duration::ZERO).await;
        api.first_block_time = first_block_time;
        api
    }

    /// A new app with a new API key, inserted as the operator's command does.
    pub async fn create_app(&self) -> TestApp {
        let id = AppId::from_uuid(Uuid::now_v7());
        let (key, hash) = new_api_key(id).expect("random source");
        let payout = unique_address();
        sqlx::query(
            "INSERT INTO apps (id, name, payout_wallet, payout_wallet_proven_at, webhook_url, \
                 api_key_hash, webhook_secret, webhook_secret_nonce) \
             VALUES ($1, 'app', $2, now(), 'https://app.example/hook', $3, '\\x00', '\\x00')",
        )
        .bind(Db(id))
        .bind(Db(payout))
        .bind(Db(hash.get()))
        .execute(&self.db.worker)
        .await
        .expect("app");
        TestApp {
            id,
            key: key.expose().to_owned(),
            payout,
        }
    }

    pub async fn set_payout(&self, app: AppId, payout: Address) {
        sqlx::query("UPDATE apps SET payout_wallet = $2 WHERE id = $1")
            .bind(Db(app))
            .bind(Db(payout))
            .execute(&self.db.worker)
            .await
            .expect("payout wallet");
    }

    /// Stores the next block of `chain` after its newest one, with `time`. The first block of a
    /// chain is `FIRST_BLOCK`. Returns its number.
    pub async fn add_block(&self, chain: ChainId, time: u64) -> i64 {
        let tip: Option<(i64, Db<B256>)> = sqlx::query_as(
            "SELECT number, hash FROM block_fingerprints WHERE chain_id = $1 \
             ORDER BY number DESC LIMIT 1",
        )
        .bind(Db(chain))
        .fetch_optional(&self.db.worker)
        .await
        .expect("tip");
        let (number, parent) = tip.map_or((FIRST_BLOCK, unique_hash()), |(number, hash)| {
            (number + 1, hash.0)
        });
        sqlx::query(
            "INSERT INTO block_fingerprints (chain_id, number, hash, parent_hash, block_time) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(Db(chain))
        .bind(number)
        .bind(Db(unique_hash()))
        .bind(Db(parent))
        .bind(Db(U256::from(time)))
        .execute(&self.db.worker)
        .await
        .expect("block");
        number
    }

    /// Stores the next block of `chain` with a time `age` before the database's clock, in whole
    /// seconds. Returns its number and its time.
    pub async fn add_block_aged(&self, chain: ChainId, age: Duration) -> (i64, u64) {
        let now: i64 = sqlx::query_scalar("SELECT floor(extract(epoch FROM now()))::bigint")
            .fetch_one(&self.db.superuser)
            .await
            .expect("the database's clock");
        let time = u64::try_from(now).expect("a time after 1970") - age.as_secs();
        (self.add_block(chain, time).await, time)
    }

    /// The backends of the API's two roles in this test's database that are in a transaction,
    /// each with its pid, role, state, transaction start, and last statement. A statement that
    /// fails inside a transaction aborts it: Postgres then clears the backend's `xact_start`, and
    /// the backend stays in the transaction, in the state `idle in transaction (aborted)`, until
    /// its `ROLLBACK`.
    pub async fn backends_in_a_transaction(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT format('pid=%s role=%s state=%s xact_start=%s query=%s', pid, usename, \
                 state, xact_start, query) \
             FROM pg_stat_activity \
             WHERE datname = current_database() AND usename IN ($1, $2) \
                 AND (xact_start IS NOT NULL OR state = 'idle in transaction (aborted)') \
             ORDER BY pid",
        )
        .bind(honist_db::HTTP_ROLE)
        .bind(honist_db::WORKER_ROLE)
        .fetch_all(&self.db.superuser)
        .await
        .expect("pg_stat_activity")
    }

    /// A purchase body for the token in use.
    pub fn purchase(&self, user_id: &str, amount: &str) -> Value {
        json!({
            "user_id": user_id,
            "token": {"chain_id": CHAIN.get(), "address": self.token.to_checksum(None)},
            "amount": amount,
        })
    }

    pub async fn send(&self, request: reqwest::RequestBuilder) -> Reply {
        let response = request.send().await.expect("request");
        let status = response.status().as_u16();
        let body = response.bytes().await.expect("body").to_vec();
        Reply { status, body }
    }

    pub fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client.request(method, format!("{}{path}", self.base))
    }

    pub fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, path)
    }

    pub fn get_request(&self, path: &str) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::GET, path)
    }

    /// Sends `head`, a request line and headers, on a connection of its own, and none of the body
    /// it announces, so the test decides when the body comes and how much of it.
    pub async fn send_head(&self, head: &str) -> RawRequest {
        let address = self.base.trim_start_matches("http://");
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream.write_all(head.as_bytes()).await.expect("send");
        RawRequest { stream }
    }

    /// Sends `head`, which must name `Transfer-Encoding: chunked`, and then `body` as one chunk, so
    /// the head announces no length, and reads the reply.
    pub async fn send_chunked(&self, head: &str, body: &[u8]) -> Reply {
        let mut request = self.send_head(head).await;
        request
            .send(format!("{:x}\r\n", body.len()).as_bytes())
            .await;
        request.send(body).await;
        request.send(b"\r\n0\r\n\r\n").await;
        request.reply().await
    }

    /// The address the server listens at, as `host:port`.
    pub fn listen_address(&self) -> &str {
        self.base.trim_start_matches("http://")
    }

    /// Sends `head` and none of the body it announces. A server that waits for that body never
    /// replies, and the test fails once `REQUEST_TIMEOUT` passes, naming that wait.
    pub async fn send_head_only(&self, head: &str) -> Reply {
        self.send_head(head)
            .await
            .try_reply()
            .await
            .unwrap_or_else(|| {
                panic!(
                    "the engine waited {REQUEST_TIMEOUT:?} for a body its head announced instead \
                     of replying"
                )
            })
    }

    /// The head of `POST /v1/orders` with `key`, `request_id`, and a JSON body of `body_len`
    /// bytes. It asks for `100 Continue`, which the server sends once the route starts reading
    /// the body, and for the connection to close after the reply.
    pub fn purchase_head(key: &str, request_id: &str, body_len: usize) -> String {
        format!(
            "POST /v1/orders HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\nIdempotency-Key: {request_id}\r\n\
             Content-Type: application/json\r\nExpect: 100-continue\r\n\
             Content-Length: {body_len}\r\n\r\n"
        )
    }

    /// Each `honist_http` and `honist_worker` backend of this test's database, by its process id,
    /// with the time its last statement started: a statement sent on any of them changes the
    /// list. sqlx tests each connection the code hands back with a lone Sync message, which can
    /// reach the backend after the reply. That message starts no statement: it moves the backend's
    /// `state_change` and leaves its `query_start` as it is.
    pub async fn run_time_backends(&self) -> Vec<(i32, String)> {
        sqlx::query_as(
            "SELECT pid, coalesce(query_start::text, '') FROM pg_stat_activity \
             WHERE datname = current_database() AND usename IN ($1, $2) ORDER BY pid",
        )
        .bind(honist_db::HTTP_ROLE)
        .bind(honist_db::WORKER_ROLE)
        .fetch_all(&self.db.superuser)
        .await
        .expect("pg_stat_activity")
    }

    /// How many `honist_http` backends of this test's database are inside a transaction.
    pub async fn http_backends_in_a_transaction(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND usename = $1 AND xact_start IS NOT NULL",
        )
        .bind(honist_db::HTTP_ROLE)
        .fetch_one(&self.db.superuser)
        .await
        .expect("pg_stat_activity")
    }

    /// `POST /v1/orders` with `key`, the request id when there is one, and `body`.
    pub async fn post_order(&self, key: &str, request_id: Option<&str>, body: &Value) -> Reply {
        let mut request = self
            .post("/v1/orders")
            .bearer_auth(key)
            .header("content-type", "application/json")
            .body(serde_json::to_vec(body).expect("body"));
        if let Some(id) = request_id {
            request = request.header("idempotency-key", id);
        }
        self.send(request).await
    }

    pub async fn get(&self, key: &str, path: &str) -> Reply {
        self.send(self.get_request(path).bearer_auth(key)).await
    }

    pub async fn order_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM orders")
            .fetch_one(&self.db.superuser)
            .await
            .expect("count")
    }

    /// An order's stored row, as the superuser reads it.
    pub async fn stored(&self, order_id: &str) -> StoredRow {
        let id = Uuid::parse_str(order_id).expect("order id");
        let row: StoredRowTuple = sqlx::query_as(
            "SELECT app_id, user_id, receiver, amount, deadline, terms_digest, signature, \
                 request_id, created_block, checkout_contract_id, token_id, status::text \
             FROM orders WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&self.db.superuser)
        .await
        .expect("stored order");
        StoredRow {
            app: row.0.0,
            user_id: row.1,
            receiver: row.2.0,
            amount: row.3.0,
            deadline: row.4.0,
            terms_digest: row.5.0,
            signature: row.6,
            request_id: row.7,
            created_block: row.8,
            contract_id: row.9,
            token_id: row.10,
            status: row.11,
        }
    }

    /// Records a payment of `order_id` from `payer` and moves the order to `unsafe`, as the chain
    /// reader does: the payment record, the status change, its history row, and its message.
    pub async fn pay(&self, order_id: &str, payer: Address) {
        self.record_payment(order_id, payer, false).await;
    }

    /// As `pay`, and in the same transaction moves the `unsafe` order on to finalized, so a reader
    /// of the order never sees it `unsafe`.
    pub async fn pay_finalized(&self, order_id: &str, payer: Address) {
        self.record_payment(order_id, payer, true).await;
    }

    /// Moves the waiting order `order_id` to expired, as the chain reader does at its deadline:
    /// the status change, its history row with the block that passed the deadline, and its
    /// message.
    pub async fn expire(&self, order_id: &str) {
        let id = Uuid::parse_str(order_id).expect("order id");
        let mut tx = self.db.worker.begin().await.expect("begin");
        let (app, sequence): (Db<AppId>, i64) = sqlx::query_as(
            "UPDATE orders SET status = 'expired', sequence = sequence + 1 \
             WHERE id = $1 AND status = 'waiting' RETURNING app_id, sequence::bigint",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .expect("expired");
        sqlx::query(
            "INSERT INTO order_history (app_id, order_id, sequence, event, old_status, \
                 new_status, block_number) \
             VALUES ($1, $2, $3, 'status_change', 'waiting', 'expired', $4)",
        )
        .bind(app)
        .bind(id)
        .bind(sequence)
        .bind(FIRST_BLOCK)
        .execute(&mut *tx)
        .await
        .expect("history");
        sqlx::query(
            "INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
             VALUES ($1, $2, $3, $4, 'expired', '{}')",
        )
        .bind(Uuid::now_v7())
        .bind(app)
        .bind(id)
        .bind(sequence)
        .execute(&mut *tx)
        .await
        .expect("message");
        tx.commit().await.expect("commit");
    }

    async fn record_payment(&self, order_id: &str, payer: Address, finalized: bool) {
        let id = Uuid::parse_str(order_id).expect("order id");
        let mut tx = self.db.worker.begin().await.expect("begin");
        let record: i64 = sqlx::query_scalar(
            "INSERT INTO payment_records (chain_id, checkout_contract_id, block_number, \
                 block_hash, tx_hash, log_index, order_id, payer, receiver, token, amount, \
                 deadline, terms_digest, transfer_log_index) \
             SELECT c.chain_id, o.checkout_contract_id, $2, $3, $4, 0, o.id, $5, o.receiver, \
                 t.address, o.amount, o.deadline, o.terms_digest, 1 \
             FROM orders o \
             JOIN checkout_contracts c ON c.id = o.checkout_contract_id \
             JOIN tokens t ON t.id = o.token_id \
             WHERE o.id = $1 \
             RETURNING id",
        )
        .bind(id)
        .bind(FIRST_BLOCK)
        .bind(Db(unique_hash()))
        .bind(Db(unique_hash()))
        .bind(Db(payer))
        .fetch_one(&mut *tx)
        .await
        .expect("payment record");
        let app: Db<AppId> = sqlx::query_scalar(
            "UPDATE orders SET status = 'unsafe', sequence = sequence + 1, \
                 payment_record_id = $2, payer = $3 \
             WHERE id = $1 RETURNING app_id",
        )
        .bind(id)
        .bind(record)
        .bind(Db(payer))
        .fetch_one(&mut *tx)
        .await
        .expect("unsafe");
        sqlx::query(
            "INSERT INTO order_history (app_id, order_id, sequence, event, old_status, \
                 new_status, payment_record_id) \
             VALUES ($1, $2, 1, 'status_change', 'waiting', 'unsafe', $3)",
        )
        .bind(app)
        .bind(id)
        .bind(record)
        .execute(&mut *tx)
        .await
        .expect("history");
        sqlx::query(
            "INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
             VALUES ($1, $2, $3, 1, 'unsafe', '{}')",
        )
        .bind(Uuid::now_v7())
        .bind(app)
        .bind(id)
        .execute(&mut *tx)
        .await
        .expect("message");
        if finalized {
            sqlx::query(
                "UPDATE orders SET status = 'finalized', sequence = sequence + 1 WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .expect("finalized");
            sqlx::query(
                "INSERT INTO order_history (app_id, order_id, sequence, event, old_status, \
                     new_status, payment_record_id) \
                 VALUES ($1, $2, 2, 'status_change', 'unsafe', 'finalized', $3)",
            )
            .bind(app)
            .bind(id)
            .bind(record)
            .execute(&mut *tx)
            .await
            .expect("finalized history");
            sqlx::query(
                "INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
                 VALUES ($1, $2, $3, 2, 'finalized', '{}')",
            )
            .bind(Uuid::now_v7())
            .bind(app)
            .bind(id)
            .execute(&mut *tx)
            .await
            .expect("finalized message");
        }
        tx.commit().await.expect("commit");
    }
}

/// A request on a connection of its own, sent part by part.
pub struct RawRequest {
    stream: tokio::net::TcpStream,
}

impl RawRequest {
    pub async fn send(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.expect("send");
    }

    /// Waits for the server's `100 Continue`, which says the route has started reading the body.
    pub async fn wait_continue(&mut self) {
        let mut sent_back = Vec::new();
        while !sent_back.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8; 1];
            let read = tokio::time::timeout(REQUEST_TIMEOUT, self.stream.read(&mut byte))
                .await
                .expect("no 100 Continue")
                .expect("read");
            assert_eq!(
                read,
                1,
                "the server closed the connection: {}",
                String::from_utf8_lossy(&sent_back)
            );
            sent_back.push(byte[0]);
        }
        let text = String::from_utf8_lossy(&sent_back);
        assert!(text.starts_with("HTTP/1.1 100 Continue\r\n"), "{text}");
    }

    /// Ends the request's side of the connection: the body ends here, whatever its head
    /// announced.
    pub async fn end_body(&mut self) {
        self.stream.shutdown().await.expect("shutdown");
    }

    /// The reply, read until the server closes the connection.
    pub async fn reply(self) -> Reply {
        self.try_reply().await.expect("no reply")
    }

    /// The reply, read until the server closes the connection, or `None` when the server keeps
    /// the connection open for `REQUEST_TIMEOUT`.
    pub async fn try_reply(mut self) -> Option<Reply> {
        let mut sent_back = Vec::new();
        tokio::time::timeout(REQUEST_TIMEOUT, self.stream.read_to_end(&mut sent_back))
            .await
            .ok()?
            .expect("read the reply");
        let text = String::from_utf8(sent_back).expect("a text reply");
        let (head, body) = text.split_once("\r\n\r\n").expect("a reply head");
        let status = head
            .split(' ')
            .nth(1)
            .and_then(|status| status.parse().ok())
            .expect("a status line");
        Some(Reply {
            status,
            body: body.as_bytes().to_vec(),
        })
    }
}

type StoredRowTuple = (
    Db<AppId>,
    String,
    Db<Address>,
    Db<Amount>,
    Db<Deadline>,
    Db<B256>,
    Vec<u8>,
    String,
    i64,
    i64,
    i64,
    String,
);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRow {
    pub app: AppId,
    pub user_id: String,
    pub receiver: Address,
    pub amount: Amount,
    pub deadline: Deadline,
    pub terms_digest: B256,
    pub signature: Vec<u8>,
    pub request_id: String,
    pub created_block: i64,
    pub contract_id: i64,
    pub token_id: i64,
    pub status: String,
}

pub async fn insert_token(db: &TestDb, chain: ChainId, address: Address) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO tokens (chain_id, address, decimals) VALUES ($1, $2, 6) RETURNING id",
    )
    .bind(Db(chain))
    .bind(Db(address))
    .fetch_one(&db.worker)
    .await
    .expect("token")
}

/// A checkout contract row as the engine adds it: not verified and not retired.
pub async fn insert_contract(
    db: &TestDb,
    chain: ChainId,
    address: Address,
    signer: Address,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO checkout_contracts (chain_id, address, signer, deployed_block, code_hash) \
         VALUES ($1, $2, $3, 1, $4) RETURNING id",
    )
    .bind(Db(chain))
    .bind(Db(address))
    .bind(Db(signer))
    .bind(Db(unique_hash()))
    .fetch_one(&db.worker)
    .await
    .expect("checkout contract")
}

/// Sets `verified_at` or `retired_at` of a checkout contract row to now.
pub async fn set_contract_time(db: &TestDb, contract_id: i64, column: &str) {
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE checkout_contracts SET {column} = now() WHERE id = $1"
    )))
    .bind(contract_id)
    .execute(&db.worker)
    .await
    .expect("contract time");
}

pub fn address_of(value: &Value) -> Address {
    let text = value.as_str().expect("address string");
    let address: Address = text.parse().expect("address");
    assert_eq!(text, address.to_checksum(None), "not checksummed");
    address
}

/// Checks that the reply's signature is the deployment signer's over the reply's own terms under
/// the reply's checkout contract's domain, and returns that terms digest.
pub fn verified_digest(order: &Value) -> B256 {
    let contract = &order["checkout_contract"];
    let deployment = CheckoutDeployment {
        chain_id: ChainId::new(contract["chain_id"].as_u64().expect("chain id")),
        contract: address_of(&contract["address"]),
        signer: SIGNER,
    };
    let amount =
        U256::from_str_radix(order["amount"].as_str().expect("amount"), 10).expect("amount");
    let terms = OrderTerms {
        order_id: OrderId::from_uuid(
            Uuid::parse_str(order["id"].as_str().expect("id")).expect("id"),
        ),
        token: TokenAddress::new(address_of(&order["token"]["address"])).expect("token"),
        amount: Amount::new(amount).expect("amount"),
        receiver: WalletAddress::new(address_of(&order["receiver"])).expect("receiver"),
        deadline: Deadline::from_unix_seconds(order["deadline"].as_u64().expect("deadline")),
    };
    let digest = deployment.terms_digest(&terms);
    let signature = hex::decode(order["signature"].as_str().expect("signature")).expect("hex");
    let signature = Signature::from_raw(&signature).expect("65-byte signature");
    assert_eq!(
        signature.recover_address_from_prehash(&digest).ok(),
        Some(SIGNER),
        "the signature is not the signer's over the reply's terms"
    );
    digest
}

/// The error a `ControlledKey` gives while it fails.
pub const KEY_FAILURE: &str = "the test's signing key is down";

/// `SIGNER_KEY` as a signing key the test steers: it holds the next signing calls at a gate until
/// the test lets them on, and it gives no signature while told to fail.
pub struct ControlledKey {
    key: PrivateKeySigner,
    /// How many of the next signing calls wait at the gate.
    to_hold: AtomicUsize,
    /// One permit for each signing call that reached the gate.
    held: Semaphore,
    /// One permit for each held signing call the test lets on.
    released: Semaphore,
    failing: AtomicBool,
}

impl ControlledKey {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            key: SIGNER_KEY.parse().expect("SIGNER_KEY"),
            to_hold: AtomicUsize::new(0),
            held: Semaphore::new(0),
            released: Semaphore::new(0),
            failing: AtomicBool::new(false),
        })
    }

    /// Holds the next `calls` signing calls at the gate.
    pub fn hold_next(&self, calls: usize) {
        self.to_hold.store(calls, Ordering::SeqCst);
    }

    /// Waits until `calls` signing calls are held at the gate: the API has read everything the
    /// order needs and waits for its signature.
    pub async fn wait_held(&self, calls: u32) {
        tokio::time::timeout(REQUEST_TIMEOUT, self.held.acquire_many(calls))
            .await
            .expect("no signing call reached the gate")
            .expect("gate")
            .forget();
    }

    /// Lets `calls` held signing calls on.
    pub fn release(&self, calls: usize) {
        self.released.add_permits(calls);
    }

    pub fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }
}

#[async_trait]
impl Signer for ControlledKey {
    async fn sign_hash(&self, hash: &B256) -> alloy_signer::Result<Signature> {
        let hold = self
            .to_hold
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |calls| {
                calls.checked_sub(1)
            })
            .is_ok();
        if hold {
            self.held.add_permits(1);
            self.released.acquire().await.expect("gate").forget();
        }
        if self.failing.load(Ordering::SeqCst) {
            return Err(alloy_signer::Error::other(KEY_FAILURE));
        }
        self.key.sign_hash(hash).await
    }

    fn address(&self) -> Address {
        self.key.address()
    }

    fn chain_id(&self) -> Option<alloy_primitives::ChainId> {
        self.key.chain_id()
    }

    fn set_chain_id(&mut self, chain_id: Option<alloy_primitives::ChainId>) {
        self.key.set_chain_id(chain_id);
    }
}
