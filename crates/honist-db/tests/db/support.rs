//! A database of its own for each test, and rows to fill it with.

use std::env;
use std::path::Path;
use std::time::Duration;

use alloy_primitives::{Address, B256, U256};
use honist_checkout::{Amount, ChainId, Deadline, OrderId};
use honist_db::{AppId, Db, HttpPool};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgQueryResult};
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgExecutor, PgPool, Postgres, Transaction};
use uuid::Uuid;

/// The superuser address of a throwaway Postgres 18, as `just db-up` exports it.
const DATABASE_URL_VAR: &str = "HONIST_TEST_DATABASE_URL";
/// Set only by the mutation script, to run the tests against a changed copy of the migrations.
const MIGRATIONS_DIR_VAR: &str = "HONIST_DB_TEST_MIGRATIONS";
const ROLES_SQL: &str = include_str!("../../roles.sql");
pub const OWNER_ROLE: &str = "honist_owner";
const DATABASE_PREFIX: &str = "honist_test_";
const CONNECTIONS_PER_ROLE: u32 = 2;

pub const UNIQUE_VIOLATION: &str = "23505";
pub const CHECK_VIOLATION: &str = "23514";
pub const FOREIGN_KEY_VIOLATION: &str = "23503";
pub const NOT_NULL_VIOLATION: &str = "23502";
pub const RESTRICT_VIOLATION: &str = "23001";
pub const INSUFFICIENT_PRIVILEGE: &str = "42501";
pub const INVALID_TEXT_REPRESENTATION: &str = "22P02";

/// Base Sepolia.
pub const CHAIN: ChainId = ChainId::new(84532);
pub const OTHER_CHAIN: ChainId = ChainId::new(8453);
pub const DEADLINE: Deadline = Deadline::from_unix_seconds(1_700_000_000);
pub const CREATED_BLOCK: i64 = 1_000;
/// A block time in unix seconds, below `DEADLINE`.
pub const BLOCK_TIME: u64 = 1_699_999_000;
pub const SIGNATURE_LEN: usize = 65;
/// The user every seeded order belongs to, and the user a send pays.
pub const USER: &str = "user-1";
pub const RECEIVING_USER: &str = "user-2";
/// USDC has 6 decimals.
const ONE_USDC: u64 = 1_000_000;

pub fn one_usdc() -> Amount {
    Amount::new(U256::from(ONE_USDC)).expect("above zero")
}

/// A fresh database with the migrations applied, and a pool per role. Dropping it drops the
/// database.
pub struct TestDb {
    name: String,
    admin: PgConnectOptions,
    pub owner: PgPool,
    pub http: HttpPool,
    /// The `honist_http` pool without `HttpPool`, for transactions that set no app.
    pub http_raw: PgPool,
    pub worker: PgPool,
    /// The server's superuser on this database. It bypasses row-level security and every grant,
    /// so a test reads the rows that are really there through it.
    pub superuser: PgPool,
}

impl TestDb {
    pub async fn new() -> Self {
        let url = env::var(DATABASE_URL_VAR).unwrap_or_else(|_| {
            panic!("{DATABASE_URL_VAR} is not set: run `just check-rust`, or `just db-up` and export it")
        });
        let admin: PgConnectOptions = url.parse().expect("HONIST_TEST_DATABASE_URL");
        let mut conn = PgConnection::connect_with(&admin)
            .await
            .unwrap_or_else(|e| panic!("no Postgres answers at {DATABASE_URL_VAR}={url}: {e}"));
        sqlx::raw_sql(ROLES_SQL)
            .execute(&mut conn)
            .await
            .expect("roles.sql");
        let name = format!("{DATABASE_PREFIX}{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!(
            "CREATE DATABASE {name} OWNER {OWNER_ROLE}"
        )))
        .execute(&mut conn)
        .await
        .expect("CREATE DATABASE");
        conn.close().await.expect("close");

        let owner = pool(&admin, &name, OWNER_ROLE).await;
        migrate(&owner).await;
        let http_raw = pool(&admin, &name, honist_db::HTTP_ROLE).await;
        let http = HttpPool::new(http_raw.clone()).await.expect("HttpPool");
        let worker = pool(&admin, &name, honist_db::WORKER_ROLE).await;
        let superuser = PgPoolOptions::new()
            .max_connections(CONNECTIONS_PER_ROLE)
            .connect_with(admin.clone().database(&name))
            .await
            .expect("connect as the superuser");
        Self {
            name,
            admin,
            owner,
            http,
            http_raw,
            worker,
            superuser,
        }
    }

    /// A pool of one connection, to see what the next transaction on the same connection sees.
    pub async fn single_connection_pool(&self, role: &str) -> PgPool {
        PgPoolOptions::new()
            .max_connections(1)
            .connect_with(self.admin.clone().username(role).database(&self.name))
            .await
            .expect("connect")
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

/// Applies the crate's migrations, or the changed copy the mutation script names.
pub async fn migrate(owner: &PgPool) {
    match env::var(MIGRATIONS_DIR_VAR) {
        Ok(dir) => Migrator::new(Path::new(&dir))
            .await
            .expect("read migrations")
            .run(owner)
            .await
            .expect("migrate"),
        Err(_) => honist_db::migrate(owner).await.expect("migrate"),
    }
}

async fn pool(admin: &PgConnectOptions, database: &str, role: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(CONNECTIONS_PER_ROLE)
        .connect_with(admin.clone().username(role).database(database))
        .await
        .unwrap_or_else(|e| panic!("connect as {role}: {e}"))
}

/// The SQLSTATE of a statement the test expects the database to refuse.
pub fn sqlstate<T: std::fmt::Debug>(result: Result<T, sqlx::Error>) -> String {
    match result {
        Ok(value) => panic!("expected the database to refuse the statement, got {value:?}"),
        Err(e) => match e.as_database_error().and_then(|db| db.code()) {
            Some(code) => code.into_owned(),
            None => panic!("expected a database error, got {e}"),
        },
    }
}

/// The constraint, or the rule a trigger names, that refused a statement the test expects the
/// database to refuse.
pub fn constraint<T: std::fmt::Debug>(result: Result<T, sqlx::Error>) -> String {
    match result {
        Ok(value) => panic!("expected the database to refuse the statement, got {value:?}"),
        Err(e) => match e.as_database_error().and_then(|db| db.constraint()) {
            Some(name) => name.to_owned(),
            None => panic!("expected a refusal that names a constraint, got {e}"),
        },
    }
}

pub fn unique_address() -> Address {
    Address::left_padding_from(Uuid::now_v7().as_bytes())
}

pub fn unique_hash() -> B256 {
    B256::left_padding_from(Uuid::now_v7().as_bytes())
}

pub fn new_app_id() -> AppId {
    AppId::from_uuid(Uuid::now_v7())
}

/// How long a test waits for a statement to block on another transaction's lock.
const LOCK_WAIT_LIMIT: Duration = Duration::from_secs(10);
const LOCK_POLL: Duration = Duration::from_millis(10);

/// Returns once `task` has ended or a statement of this test's database waits for a lock, so the
/// test can then end the transaction that holds it.
pub async fn wait_until_blocked<T>(db: &TestDb, task: &tokio::task::JoinHandle<T>) {
    let mut waited = Duration::ZERO;
    loop {
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock')",
        )
        .fetch_one(&db.superuser)
        .await
        .expect("pg_stat_activity");
        if blocked || task.is_finished() {
            return;
        }
        assert!(
            waited < LOCK_WAIT_LIMIT,
            "the statement neither ended nor waited"
        );
        tokio::time::sleep(LOCK_POLL).await;
        waited += LOCK_POLL;
    }
}

/// Sets `app` as the app of `conn`'s transaction, as `HttpPool::begin` does, so row-level
/// security shows the owner that app's rows.
pub async fn set_app(conn: &mut PgConnection, app: AppId) {
    sqlx::query("SELECT set_config('app.app_id', $1, true)")
        .bind(app.as_uuid().to_string())
        .execute(conn)
        .await
        .expect("set app");
}

/// A token and a checkout contract in use, on one chain.
#[derive(Clone, Copy, Debug)]
pub struct Engine {
    pub token_id: i64,
    pub token: Address,
    pub contract_id: i64,
    pub contract: Address,
}

pub async fn seed_engine(db: &TestDb) -> Engine {
    seed_engine_on(db, CHAIN).await
}

pub async fn seed_engine_on(db: &TestDb, chain: ChainId) -> Engine {
    let token = unique_address();
    let contract = unique_address();
    let token_id = insert_token(&db.worker, chain, token).await.expect("token");
    let contract_id = insert_contract(&db.worker, chain, contract)
        .await
        .expect("checkout contract");
    set_contract_time(&db.worker, contract_id, ContractTime::Verified)
        .await
        .expect("verify");
    Engine {
        token_id,
        token,
        contract_id,
        contract,
    }
}

pub async fn insert_token<'e>(
    conn: impl PgExecutor<'e>,
    chain: ChainId,
    address: Address,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO tokens (chain_id, address, decimals) VALUES ($1, $2, 6) RETURNING id",
    )
    .bind(Db(chain))
    .bind(Db(address))
    .fetch_one(conn)
    .await
}

/// A checkout contract row as the engine adds it: not verified and not retired.
pub async fn insert_contract<'e>(
    conn: impl PgExecutor<'e>,
    chain: ChainId,
    address: Address,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO checkout_contracts (chain_id, address, signer, deployed_block, code_hash) \
         VALUES ($1, $2, $3, 1, $4) \
         RETURNING id",
    )
    .bind(Db(chain))
    .bind(Db(address))
    .bind(Db(unique_address()))
    .bind(Db(unique_hash()))
    .fetch_one(conn)
    .await
}

#[derive(Clone, Copy, Debug)]
pub enum ContractTime {
    Verified,
    Retired,
}

impl ContractTime {
    pub fn column(self) -> &'static str {
        match self {
            Self::Verified => "verified_at",
            Self::Retired => "retired_at",
        }
    }
}

/// Sets `verified_at` or `retired_at` to the transaction's time.
pub async fn set_contract_time<'e>(
    conn: impl PgExecutor<'e>,
    contract_id: i64,
    time: ContractTime,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE checkout_contracts SET {} = now() WHERE id = $1",
        time.column()
    )))
    .bind(contract_id)
    .execute(conn)
    .await
}

/// An app and its payout wallet.
#[derive(Clone, Copy, Debug)]
pub struct TestApp {
    pub id: AppId,
    pub payout: Address,
}

/// An app with no other rows.
pub async fn seed_bare_app(db: &TestDb) -> TestApp {
    let app = TestApp {
        id: new_app_id(),
        payout: unique_address(),
    };
    insert_app(&db.worker, app.id, unique_hash(), app.payout)
        .await
        .expect("app");
    app
}

pub async fn insert_app<'e>(
    conn: impl PgExecutor<'e>,
    app: AppId,
    api_key_hash: B256,
    payout: Address,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO apps (id, name, payout_wallet, payout_wallet_proven_at, webhook_url, \
             api_key_hash, webhook_secret, webhook_secret_nonce) \
         VALUES ($1, 'app', $2, now(), 'https://app.example/hook', $3, '\\x00', '\\x00')",
    )
    .bind(Db(app))
    .bind(Db(payout))
    .bind(Db(api_key_hash))
    .execute(conn)
    .await
}

pub async fn insert_wallet_link<'e>(
    conn: impl PgExecutor<'e>,
    app: AppId,
    user_id: &str,
    address: Address,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO wallet_links (app_id, user_id, address, proven_at) VALUES ($1, $2, $3, now())",
    )
    .bind(Db(app))
    .bind(user_id)
    .bind(Db(address))
    .execute(conn)
    .await
}

pub async fn insert_link_page<'e>(
    conn: impl PgExecutor<'e>,
    app: AppId,
    user_id: &str,
    token_hash: B256,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO link_pages (token_hash, app_id, user_id, created_at, expires_at) \
         VALUES ($1, $2, $3, now(), now() + interval '15 minutes')",
    )
    .bind(Db(token_hash))
    .bind(Db(app))
    .bind(user_id)
    .execute(conn)
    .await
}

/// An amount as a test writes it: through `Db<Amount>`, through `Db<U256>` for a value that is
/// no `Amount`, or as decimal text for a value that does not fit `U256` or has a fraction.
#[derive(Clone, Debug)]
pub enum AmountParam {
    Amount(Amount),
    Raw(U256),
    Text(&'static str),
}

/// The columns the HTTP role writes for a new order.
#[derive(Clone, Debug)]
pub struct NewOrder {
    pub id: OrderId,
    pub app: AppId,
    pub kind: &'static str,
    pub receiving_user_id: Option<&'static str>,
    pub receiver: Address,
    pub token_id: i64,
    pub contract_id: i64,
    pub amount: AmountParam,
    pub deadline: Deadline,
    pub terms_digest: B256,
    pub request_id: String,
}

impl NewOrder {
    /// A purchase paid to the app's payout wallet.
    pub fn purchase(app: TestApp, engine: Engine) -> Self {
        Self {
            id: OrderId::new_v7(),
            app: app.id,
            kind: "purchase",
            receiving_user_id: None,
            receiver: app.payout,
            token_id: engine.token_id,
            contract_id: engine.contract_id,
            amount: AmountParam::Amount(one_usdc()),
            deadline: DEADLINE,
            terms_digest: unique_hash(),
            request_id: Uuid::now_v7().to_string(),
        }
    }

    /// A send to `RECEIVING_USER`, whose wallet link holds `link`.
    pub fn send(app: TestApp, engine: Engine, link: Address) -> Self {
        Self {
            kind: "send",
            receiving_user_id: Some(RECEIVING_USER),
            receiver: link,
            ..Self::purchase(app, engine)
        }
    }
}

pub async fn insert_order<'e>(
    conn: impl PgExecutor<'e>,
    order: &NewOrder,
) -> Result<PgQueryResult, sqlx::Error> {
    let query = sqlx::query(
        "INSERT INTO orders (id, app_id, kind, user_id, receiving_user_id, receiver, token_id, \
             amount, deadline, checkout_contract_id, terms_digest, signature, request_id, \
             request_hash, created_block) \
         VALUES ($1, $2, $3::order_kind, $4, $5, $6, $7, $8::numeric, $9, $10, $11, $12, \
             $13, $14, $15)",
    )
    // The amount is bound as numeric or as text, and a cached statement keeps the first type.
    .persistent(false)
    .bind(Db(order.id))
    .bind(Db(order.app))
    .bind(order.kind)
    .bind(USER)
    .bind(order.receiving_user_id)
    .bind(Db(order.receiver))
    .bind(order.token_id);
    let query = match &order.amount {
        AmountParam::Amount(amount) => query.bind(Db(*amount)),
        AmountParam::Raw(value) => query.bind(Db(*value)),
        AmountParam::Text(text) => query.bind(*text),
    };
    query
        .bind(Db(order.deadline))
        .bind(order.contract_id)
        .bind(Db(order.terms_digest))
        .bind(vec![0u8; SIGNATURE_LEN])
        .bind(&order.request_id)
        .bind(Db(unique_hash()))
        .bind(CREATED_BLOCK)
        .execute(conn)
        .await
}

/// Inserts `order` through the HTTP role and commits.
pub async fn create_order(db: &TestDb, order: &NewOrder) {
    let mut tx = db.http.begin(order.app).await.expect("begin");
    insert_order(&mut *tx, order).await.expect("order");
    tx.commit().await.expect("commit");
}

#[derive(Clone, Debug)]
pub struct NewPaymentRecord {
    pub chain: ChainId,
    pub contract_id: i64,
    pub block_hash: B256,
    pub log_index: i64,
    pub transfer_log_index: Option<i64>,
    pub order_id: OrderId,
    pub payer: Address,
    pub receiver: Address,
    pub token: Address,
    pub amount: AmountParam,
    pub deadline: Deadline,
    pub terms_digest: B256,
}

impl NewPaymentRecord {
    /// A record of an order the database does not hold, with its transfer.
    pub fn new(engine: Engine) -> Self {
        Self {
            chain: CHAIN,
            contract_id: engine.contract_id,
            block_hash: unique_hash(),
            log_index: 0,
            transfer_log_index: Some(1),
            order_id: OrderId::new_v7(),
            payer: unique_address(),
            receiver: unique_address(),
            token: engine.token,
            amount: AmountParam::Raw(one_usdc().get()),
            deadline: DEADLINE,
            terms_digest: unique_hash(),
        }
    }

    /// A record that carries `order`'s terms, with its transfer.
    pub fn paying(order: &NewOrder, engine: Engine) -> Self {
        Self {
            order_id: order.id,
            receiver: order.receiver,
            amount: order.amount.clone(),
            deadline: order.deadline,
            terms_digest: order.terms_digest,
            ..Self::new(engine)
        }
    }
}

pub async fn insert_payment_record<'e>(
    conn: impl PgExecutor<'e>,
    record: &NewPaymentRecord,
) -> Result<i64, sqlx::Error> {
    let query = sqlx::query_scalar(
        "INSERT INTO payment_records (chain_id, checkout_contract_id, block_number, block_hash, \
             tx_hash, log_index, order_id, payer, receiver, token, amount, deadline, \
             terms_digest, transfer_log_index) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::numeric, $12, $13, $14) \
         RETURNING id",
    )
    // The amount is bound as numeric or as text, and a cached statement keeps the first type.
    .persistent(false)
    .bind(Db(record.chain))
    .bind(record.contract_id)
    .bind(CREATED_BLOCK)
    .bind(Db(record.block_hash))
    .bind(Db(unique_hash()))
    .bind(record.log_index)
    .bind(Db(record.order_id))
    .bind(Db(record.payer))
    .bind(Db(record.receiver))
    .bind(Db(record.token));
    let query = match &record.amount {
        AmountParam::Amount(amount) => query.bind(Db(*amount)),
        AmountParam::Raw(value) => query.bind(Db(*value)),
        AmountParam::Text(text) => query.bind(*text),
    };
    query
        .bind(Db(record.deadline))
        .bind(Db(record.terms_digest))
        .bind(record.transfer_log_index)
        .fetch_one(conn)
        .await
}

/// The isolation levels at which a transaction reads with one snapshot, the one it takes at its
/// first statement.
pub const SNAPSHOT_LEVELS: [&str; 2] = ["REPEATABLE READ", "SERIALIZABLE"];

/// Begins a transaction on `pool` at the isolation level `level`.
pub async fn begin_at(pool: &PgPool, level: &str) -> Transaction<'static, Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(AssertSqlSafe(format!(
        "SET TRANSACTION ISOLATION LEVEL {level}"
    )))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx
}

/// Marks `record` dropped, or clears the mark, as a reorg does.
pub async fn mark_dropped(conn: &mut PgConnection, record: i64, dropped: bool) {
    sqlx::query(
        "UPDATE payment_records SET dropped_at = CASE WHEN $2 THEN now() END WHERE id = $1",
    )
    .bind(record)
    .bind(dropped)
    .execute(conn)
    .await
    .unwrap();
}

/// One update of an order: the new status and the payment record the order points at
/// afterwards. The payer comes from that record.
pub async fn update_order<'e>(
    conn: impl PgExecutor<'e>,
    order: OrderId,
    status: &str,
    record: Option<i64>,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(
        "UPDATE orders SET status = $2::order_status, sequence = sequence + 1, \
             payment_record_id = $3, payer = (SELECT payer FROM payment_records WHERE id = $3) \
         WHERE id = $1",
    )
    .bind(Db(order))
    .bind(status)
    .bind(record)
    .execute(conn)
    .await
}

#[derive(Clone, Debug)]
pub struct NewHistory {
    pub app: AppId,
    pub order: OrderId,
    pub sequence: i64,
    pub event: &'static str,
    pub old_status: &'static str,
    pub new_status: &'static str,
    pub payment_record_id: Option<i64>,
    pub block_number: Option<i64>,
}

pub async fn insert_history<'e>(
    conn: impl PgExecutor<'e>,
    row: &NewHistory,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO order_history (app_id, order_id, sequence, event, old_status, new_status, \
             payment_record_id, block_number) \
         VALUES ($1, $2, $3, $4::order_history_event, $5::order_status, $6::order_status, $7, $8)",
    )
    .bind(Db(row.app))
    .bind(Db(row.order))
    .bind(row.sequence)
    .bind(row.event)
    .bind(row.old_status)
    .bind(row.new_status)
    .bind(row.payment_record_id)
    .bind(row.block_number)
    .execute(conn)
    .await
}

/// The message the history row of `order` at `sequence` calls for, if it calls for one.
pub async fn insert_called_for_message<'e>(
    conn: impl PgExecutor<'e>,
    order: OrderId,
    sequence: i64,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
         SELECT $1, app_id, order_id, sequence, message_kind, '{}' FROM order_history \
         WHERE order_id = $2 AND sequence = $3 AND message_kind IS NOT NULL",
    )
    .bind(Uuid::now_v7())
    .bind(Db(order))
    .bind(sequence)
    .execute(conn)
    .await
}

/// Changes an order as the engine's one write path does: the update raises the sequence by one,
/// the history row carries the new sequence and both statuses, and the message the row calls for
/// goes in with them. `record` is the payment record the order points at afterwards. Returns the
/// new sequence.
pub async fn change_order(
    conn: &mut PgConnection,
    order: OrderId,
    event: &'static str,
    new_status: &'static str,
    record: Option<i64>,
) -> Result<i64, sqlx::Error> {
    let (app, old_status, sequence): (Db<AppId>, String, i64) = sqlx::query_as(
        "UPDATE orders SET status = $2::order_status, sequence = sequence + 1, \
             payment_record_id = $3, payer = (SELECT payer FROM payment_records WHERE id = $3) \
         WHERE id = $1 \
         RETURNING app_id, old.status::text, new.sequence",
    )
    .bind(Db(order))
    .bind(new_status)
    .bind(record)
    .fetch_one(&mut *conn)
    .await?;
    insert_history(
        &mut *conn,
        &NewHistory {
            app: app.0,
            order,
            sequence,
            event,
            old_status: status_label(&old_status),
            new_status,
            payment_record_id: record,
            block_number: Some(CREATED_BLOCK),
        },
    )
    .await?;
    insert_called_for_message(&mut *conn, order, sequence).await?;
    Ok(sequence)
}

fn status_label(status: &str) -> &'static str {
    ["waiting", "paid", "finalized", "expired"]
        .into_iter()
        .find(|label| *label == status)
        .unwrap_or_else(|| panic!("unknown order status {status}"))
}

/// Inserts a record that carries `order`'s terms and moves the order from waiting to paid, as
/// the worker. Returns the record.
pub async fn pay(db: &TestDb, order: &NewOrder, engine: Engine) -> i64 {
    let mut tx = db.worker.begin().await.expect("begin");
    let record = insert_payment_record(&mut *tx, &NewPaymentRecord::paying(order, engine))
        .await
        .expect("payment record");
    change_order(&mut tx, order.id, "status_change", "paid", Some(record))
        .await
        .expect("paid");
    tx.commit().await.expect("commit");
    record
}

/// A message. With no order and no sequence it names only the columns the HTTP role may write.
pub async fn insert_message<'e>(
    conn: impl PgExecutor<'e>,
    app: AppId,
    kind: &str,
    order: Option<OrderId>,
    sequence: Option<i64>,
) -> Result<PgQueryResult, sqlx::Error> {
    if order.is_none() && sequence.is_none() {
        return sqlx::query(
            "INSERT INTO messages (event_id, app_id, kind, body) \
             VALUES ($1, $2, $3::message_kind, '{}')",
        )
        .bind(Uuid::now_v7())
        .bind(Db(app))
        .bind(kind)
        .execute(conn)
        .await;
    }
    sqlx::query(
        "INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
         VALUES ($1, $2, $3, $4, $5::message_kind, '{}')",
    )
    .bind(Uuid::now_v7())
    .bind(Db(app))
    .bind(order.map(Db))
    .bind(sequence)
    .bind(kind)
    .execute(conn)
    .await
}

pub async fn insert_fingerprint<'e>(
    conn: impl PgExecutor<'e>,
    chain: ChainId,
    number: i64,
    hash: B256,
    parent_hash: B256,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO block_fingerprints (chain_id, number, hash, parent_hash, block_time) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(Db(chain))
    .bind(number)
    .bind(Db(hash))
    .bind(Db(parent_hash))
    .bind(Db(Deadline::from_unix_seconds(BLOCK_TIME)))
    .execute(conn)
    .await
}

/// One row in every app-owned table, all of one app, and the record that paid its order.
#[derive(Clone, Copy, Debug)]
pub struct AppRows {
    pub app: AppId,
    pub order: OrderId,
    pub record: i64,
}

/// The sequence of the seeded order's one update, to paid, which its history row and its `paid`
/// message carry.
pub const SEEDED_SEQUENCE: i64 = 1;

pub async fn seed_app(db: &TestDb, engine: Engine) -> AppRows {
    let app = seed_bare_app(db).await;
    let order = NewOrder::purchase(app, engine);
    let mut tx = db.http.begin(app.id).await.expect("begin");
    insert_wallet_link(&mut *tx, app.id, USER, unique_address())
        .await
        .expect("wallet link");
    insert_link_page(&mut *tx, app.id, USER, unique_hash())
        .await
        .expect("link page");
    insert_order(&mut *tx, &order).await.expect("order");
    insert_message(&mut *tx, app.id, "wallet_linked", None, None)
        .await
        .expect("wallet_linked message");
    tx.commit().await.expect("commit");
    let record = pay(db, &order, engine).await;
    AppRows {
        app: app.id,
        order: order.id,
        record,
    }
}
