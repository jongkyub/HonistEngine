//! A test chain (anvil behind a proxy per provider) and a database of its own per test.

pub mod alerts;
pub mod anvil;
pub mod checkout;
pub mod db_relay;
pub mod orders;
pub mod proxy;
pub mod shop;

use std::env;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy_primitives::{Address, B256, U256};
use honist_chain::{ChainReader, Endpoints, Polled, StartError};
use honist_checkout::ChainId;
use honist_db::{Db, HttpPool, WorkerPool};
use serde_json::Value;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};

use anvil::{Anvil, Block};
use proxy::{Gate, Proxy};

/// Base Sepolia.
pub const CHAIN: ChainId = ChainId::new(84532);
/// Base.
pub const OTHER_CHAIN: ChainId = ChainId::new(8453);

/// The superuser address of a throwaway Postgres 18, as `just db-up` exports it.
const DATABASE_URL_VAR: &str = "HONIST_TEST_DATABASE_URL";
const DATABASE_PREFIX: &str = "honist_chain_test_";
const CONNECTIONS_PER_POOL: u32 = 4;
/// How long a test waits for a closed reader connection to give up the chain's lock.
const LOCK_RELEASE_LIMIT: Duration = Duration::from_secs(10);
const RETRY_PAUSE: Duration = Duration::from_millis(20);
/// More polls than any test needs to read its whole chain.
const POLL_LIMIT: usize = 1_000;
/// USDC's decimals, which every token row of a test gets.
const TOKEN_DECIMALS: u8 = 6;
/// The providers of a test chain: the primary and the secondary.
pub const PROVIDERS: usize = 2;

/// A `block_fingerprints` row: number, hash, parent hash, block time.
type FingerprintRow = (i64, Db<B256>, Db<B256>, Db<U256>);

/// Refuses every fingerprint insert and delete made by a session that does not hold the chain
/// reader's lock of that chain, so each test also checks that the reader writes only through the
/// connection that holds its lock. The one-key form puts the key's high half in `classid` and its
/// low half in `objid`, with `objsubid` 1.
const WRITER_HOLDS_LOCK_SQL: &str = "
CREATE FUNCTION test_writer_holds_chain_lock() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    chain bigint := CASE TG_OP WHEN 'DELETE' THEN OLD.chain_id ELSE NEW.chain_id END;
BEGIN
    IF NOT EXISTS (
        SELECT FROM pg_locks
        WHERE locktype = 'advisory' AND pid = pg_backend_pid() AND granted AND objsubid = 1
            AND classid::bigint = chain >> 32 AND objid::bigint = chain & 4294967295
    ) THEN
        RAISE EXCEPTION 'a session without the reader lock of chain % wrote its fingerprints', chain;
    END IF;
    RETURN NULL;
END
$$;
CREATE TRIGGER test_writer_holds_chain_lock AFTER INSERT OR DELETE ON block_fingerprints
    FOR EACH ROW EXECUTE FUNCTION test_writer_holds_chain_lock();
";

/// Ends the session that inserts the fingerprint of block `{number}`, as a crash of the reader in
/// the middle of that insert would, before the insert is done.
const CRASH_SQL: &str = "
CREATE FUNCTION test_crash() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_terminate_backend(pg_backend_pid());
    RAISE EXCEPTION 'the reader crashed';
END
$$;
CREATE TRIGGER test_crash BEFORE INSERT ON block_fingerprints
    FOR EACH ROW WHEN (NEW.number = {number}) EXECUTE FUNCTION test_crash();
";
const NO_CRASH_SQL: &str =
    "DROP TRIGGER test_crash ON block_fingerprints; DROP FUNCTION test_crash();";

/// Ends the session that inserts a message, as a crash of the reader after an order update and
/// its history row, before the commit, would.
const CRASH_ON_MESSAGE_SQL: &str = "
CREATE FUNCTION test_crash_on_message() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_terminate_backend(pg_backend_pid());
    RAISE EXCEPTION 'the reader crashed';
END
$$;
CREATE TRIGGER test_crash_on_message BEFORE INSERT ON messages
    FOR EACH ROW EXECUTE FUNCTION test_crash_on_message();
";
const NO_CRASH_ON_MESSAGE_SQL: &str =
    "DROP TRIGGER test_crash_on_message ON messages; DROP FUNCTION test_crash_on_message();";

/// Ends the session that marks a checkout contract row retired, as a crash of the reader right
/// after that update, before the commit, would.
const CRASH_ON_RETIRE_SQL: &str = "
CREATE FUNCTION test_crash_on_retire() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_terminate_backend(pg_backend_pid());
    RAISE EXCEPTION 'the reader crashed';
END
$$;
CREATE TRIGGER test_crash_on_retire AFTER UPDATE OF retired_at ON checkout_contracts
    FOR EACH ROW WHEN (OLD.retired_at IS NULL AND NEW.retired_at IS NOT NULL)
    EXECUTE FUNCTION test_crash_on_retire();
";
const NO_CRASH_ON_RETIRE_SQL: &str = "DROP TRIGGER test_crash_on_retire ON checkout_contracts; \
     DROP FUNCTION test_crash_on_retire();";

/// Makes the insert of the fingerprint of block `{number}` sleep `{seconds}` seconds before it
/// goes on, as a statement that is slow for a reason other than a lock.
const SLOW_SQL: &str = "
CREATE FUNCTION test_slow() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_sleep({seconds});
    RETURN NEW;
END
$$;
CREATE TRIGGER test_slow BEFORE INSERT ON block_fingerprints
    FOR EACH ROW WHEN (NEW.number = {number}) EXECUTE FUNCTION test_slow();
";
const NOT_SLOW_SQL: &str =
    "DROP TRIGGER test_slow ON block_fingerprints; DROP FUNCTION test_slow();";

/// A fresh database with the migrations applied. Dropping it drops the database.
pub struct TestDb {
    name: String,
    admin: PgConnectOptions,
    pub worker: WorkerPool,
    /// The HTTP path's role, which creates orders.
    pub http: HttpPool,
    /// The server's superuser on this database, to read what is really stored.
    pub superuser: PgPool,
}

impl TestDb {
    pub async fn new() -> Self {
        let url = env::var(DATABASE_URL_VAR).unwrap_or_else(|_| {
            panic!("{DATABASE_URL_VAR} is not set: run `just check-rust`, or `just db-up` and export it")
        });
        let admin: PgConnectOptions = url.parse().expect("HONIST_TEST_DATABASE_URL");
        let name =
            honist_test_db::migrated_database(&admin, DATABASE_PREFIX, &honist_test_db::MIGRATIONS)
                .await;

        let worker = WorkerPool::new(pool(&admin, &name, honist_db::WORKER_ROLE).await)
            .await
            .expect("WorkerPool");
        let http = HttpPool::new(pool(&admin, &name, honist_db::HTTP_ROLE).await)
            .await
            .expect("HttpPool");
        let superuser = PgPoolOptions::new()
            .max_connections(CONNECTIONS_PER_POOL)
            .connect_with(admin.clone().database(&name))
            .await
            .expect("connect as the superuser");
        sqlx::raw_sql(WRITER_HOLDS_LOCK_SQL)
            .execute(&superuser)
            .await
            .expect("writer check");
        Self {
            name,
            admin,
            worker,
            http,
            superuser,
        }
    }

    /// A pool of the engine's worker role on this database whose connections go through the
    /// server socket in `socket_dir`.
    pub async fn worker_through(&self, socket_dir: &Path) -> WorkerPool {
        let options = self
            .admin
            .clone()
            .socket(socket_dir)
            .username(honist_db::WORKER_ROLE)
            .database(&self.name);
        let pool = PgPoolOptions::new()
            .max_connections(CONNECTIONS_PER_POOL)
            .connect_with(options)
            .await
            .expect("connect through the socket");
        WorkerPool::new(pool).await.expect("WorkerPool")
    }

    /// The directory of the server's socket and the server's port, which name its socket file.
    pub fn server_socket(&self) -> (std::path::PathBuf, u16) {
        let dir = self.admin.get_socket().expect("a Unix socket").clone();
        (dir, self.admin.get_port())
    }

    /// Deletes the stored fingerprints of `chain`'s blocks up to `number`, from the low end of the
    /// stored chain, as a prune below the finalized block does. A prune is the reader's write, and
    /// the reader holds the chain's lock, so the test's check of that lock is off until the delete
    /// commits. The database's own checks of the delete run, the last of them at the commit.
    pub async fn delete_fingerprints_up_to(&self, chain: ChainId, number: u64) {
        let mut tx = self.superuser.begin().await.expect("begin");
        sqlx::query("ALTER TABLE block_fingerprints DISABLE TRIGGER test_writer_holds_chain_lock")
            .execute(&mut *tx)
            .await
            .expect("lock check off");
        sqlx::query("DELETE FROM block_fingerprints WHERE chain_id = $1 AND number <= $2")
            .bind(Db(chain))
            .bind(i64::try_from(number).expect("block"))
            .execute(&mut *tx)
            .await
            .expect("delete the fingerprints");
        tx.commit().await.expect("commit");
        sqlx::query("ALTER TABLE block_fingerprints ENABLE TRIGGER test_writer_holds_chain_lock")
            .execute(&self.superuser)
            .await
            .expect("lock check on");
    }

    /// Waits until a session of this database waits for a lock while it runs a statement that
    /// starts with `statement`.
    pub async fn lock_wait(&self, statement: &str) {
        let pattern = format!("{statement}%");
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                     WHERE NOT l.granted AND a.datname = current_database() \
                         AND a.query LIKE $1)",
            )
            .bind(&pattern)
            .fetch_one(&self.superuser)
            .await
            .expect("pg_locks");
            if waiting {
                return;
            }
            tokio::task::yield_now().await;
        }
    }

    /// The name of this database.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A connection of its own as `role`.
    pub async fn connect(&self, role: &str) -> PgConnection {
        PgConnection::connect_with(&self.admin.clone().username(role).database(&self.name))
            .await
            .expect("connect")
    }

    /// Adds a checkout contract row, unverified, as the engine adds one.
    pub async fn add_contract(&self, chain: ChainId, address: Address, deployed_block: u64) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO checkout_contracts (chain_id, address, signer, deployed_block, code_hash) \
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
        .bind(Db(chain))
        .bind(Db(address))
        .bind(Db(Address::repeat_byte(0x51)))
        .bind(i64::try_from(deployed_block).expect("block"))
        .bind(Db(B256::repeat_byte(0xc0)))
        .fetch_one(&self.superuser)
        .await
        .expect("checkout contract")
    }

    /// Adds a token row, as the engine adds one.
    pub async fn add_token(&self, chain: ChainId, address: Address) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO tokens (chain_id, address, decimals) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(Db(chain))
        .bind(Db(address))
        .bind(i16::from(TOKEN_DECIMALS))
        .fetch_one(&self.superuser)
        .await
        .expect("token")
    }

    /// Makes the reader's session end when it inserts the fingerprint of block `number`.
    pub async fn crash_at(&self, number: u64) {
        sqlx::raw_sql(AssertSqlSafe(
            CRASH_SQL.replace("{number}", &number.to_string()),
        ))
        .execute(&self.superuser)
        .await
        .expect("crash trigger");
    }

    pub async fn stop_crashing(&self) {
        sqlx::raw_sql(NO_CRASH_SQL)
            .execute(&self.superuser)
            .await
            .expect("drop the crash trigger");
    }

    /// Makes the reader's session end when it inserts a message.
    pub async fn crash_on_message(&self) {
        sqlx::raw_sql(CRASH_ON_MESSAGE_SQL)
            .execute(&self.superuser)
            .await
            .expect("crash trigger");
    }

    pub async fn stop_crashing_on_message(&self) {
        sqlx::raw_sql(NO_CRASH_ON_MESSAGE_SQL)
            .execute(&self.superuser)
            .await
            .expect("drop the crash trigger");
    }

    /// Makes the reader's session end when it marks a checkout contract row retired.
    pub async fn crash_on_retire(&self) {
        sqlx::raw_sql(CRASH_ON_RETIRE_SQL)
            .execute(&self.superuser)
            .await
            .expect("crash trigger");
    }

    pub async fn stop_crashing_on_retire(&self) {
        sqlx::raw_sql(NO_CRASH_ON_RETIRE_SQL)
            .execute(&self.superuser)
            .await
            .expect("drop the crash trigger");
    }

    /// Makes the insert of the fingerprint of block `number` take `seconds` seconds.
    pub async fn slow_at(&self, number: u64, seconds: u64) {
        sqlx::raw_sql(AssertSqlSafe(
            SLOW_SQL
                .replace("{number}", &number.to_string())
                .replace("{seconds}", &seconds.to_string()),
        ))
        .execute(&self.superuser)
        .await
        .expect("slow trigger");
    }

    pub async fn stop_slowing(&self) {
        sqlx::raw_sql(NOT_SLOW_SQL)
            .execute(&self.superuser)
            .await
            .expect("drop the slow trigger");
    }

    pub async fn retire(&self, contract: i64) {
        sqlx::query("UPDATE checkout_contracts SET retired_at = now() WHERE id = $1")
            .bind(contract)
            .execute(&self.superuser)
            .await
            .expect("retire");
    }

    /// Every stored block fingerprint of `chain`, lowest first.
    pub async fn stored(&self, chain: ChainId) -> Vec<Block> {
        let rows: Vec<FingerprintRow> = sqlx::query_as(
            "SELECT number, hash, parent_hash, block_time FROM block_fingerprints \
             WHERE chain_id = $1 ORDER BY number",
        )
        .bind(Db(chain))
        .fetch_all(&self.superuser)
        .await
        .expect("stored fingerprints");
        rows.into_iter()
            .map(|(number, hash, parent_hash, time)| Block {
                number: u64::try_from(number).expect("number"),
                hash: hash.0,
                parent_hash: parent_hash.0,
                time: time.0.to(),
            })
            .collect()
    }

    pub async fn start_reader(&self, chain: &TestChain) -> Result<ChainReader, StartError> {
        ChainReader::start(&self.worker, chain.id, chain.endpoints()).await
    }

    /// Starts a reader once the chain's lock is free: a closed connection gives up its lock when
    /// the server notices, a moment after the close.
    pub async fn start_reader_when_free(&self, chain: &TestChain) -> ChainReader {
        let started = Instant::now();
        loop {
            match self.start_reader(chain).await {
                Ok(reader) => return reader,
                Err(StartError::AlreadyRunning { .. })
                    if started.elapsed() < LOCK_RELEASE_LIMIT =>
                {
                    tokio::time::sleep(RETRY_PAUSE).await;
                }
                Err(e) => panic!("start the reader: {e}"),
            }
        }
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // The test's own runtime is single-threaded and is blocked here, so a thread with a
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

async fn pool(admin: &PgConnectOptions, database: &str, role: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(CONNECTIONS_PER_POOL)
        .connect_with(admin.clone().username(role).database(database))
        .await
        .unwrap_or_else(|e| panic!("connect as {role}: {e}"))
}

/// One chain: an anvil node, reached through a proxy per provider.
pub struct TestChain {
    pub id: ChainId,
    pub anvil: Anvil,
    pub primary: Proxy,
    pub secondary: Proxy,
}

impl TestChain {
    pub async fn start(id: ChainId, slots_in_an_epoch: u64) -> Self {
        let anvil = Anvil::start(id.get(), slots_in_an_epoch).await;
        let primary = Proxy::start(anvil.url.clone()).await;
        let secondary = Proxy::start(anvil.url.clone()).await;
        Self {
            id,
            anvil,
            primary,
            secondary,
        }
    }

    pub fn endpoints(&self) -> Endpoints {
        Endpoints::new(self.primary.url.clone(), self.secondary.url.clone()).expect("endpoints")
    }

    /// Holds each request to either provider that holds a call `matches` picks at one gate, until
    /// the gate opens. The reader asks both providers at once, so a poll waits at the gate once
    /// `PROVIDERS` requests have arrived there.
    pub fn hold(
        &self,
        matches: impl Fn(&str, &Value) -> bool + Clone + Send + Sync + 'static,
    ) -> Arc<Gate> {
        let gate = Gate::new();
        self.primary.hold_calls(&gate, matches.clone());
        self.secondary.hold_calls(&gate, matches);
        gate
    }

    /// The chain anvil holds from `from` to its head.
    pub async fn blocks(&self, from: u64) -> Vec<Block> {
        self.anvil.chain(from).await
    }
}

/// Runs one poll, waits until it reaches `gate` at both providers, runs `change`, and opens the
/// gate. Returns what the poll left and what `change` returned. A poll that ends before it reaches
/// the gate fails the test. The held calls fail once they run past `PROVIDER_CALL_TIMEOUT`, so
/// `change` is a few database statements.
pub async fn poll_held<T>(
    reader: &mut ChainReader,
    gate: &Gate,
    change: impl Future<Output = T>,
) -> (Polled, T) {
    let poll = reader.poll();
    tokio::pin!(poll);
    tokio::select! {
        polled = &mut poll => panic!("the poll ended before it reached the gate: {polled:?}"),
        () = gate.arrived(PROVIDERS) => {}
    }
    let changed = change.await;
    gate.open();
    (poll.await.expect("poll"), changed)
}

/// Runs one poll, waits until a session of `db` waits for a lock in a statement that starts with
/// `statement`, then runs `change` while the poll goes on. Returns what the poll left and what
/// `change` returned. A poll that ends before that lock wait fails the test.
pub async fn poll_waiting<T>(
    reader: &mut ChainReader,
    db: &TestDb,
    statement: &str,
    change: impl Future<Output = T>,
) -> (Polled, T) {
    let poll = reader.poll();
    tokio::pin!(poll);
    tokio::select! {
        polled = &mut poll => panic!("the poll ended before it waited at {statement}: {polled:?}"),
        () = db.lock_wait(statement) => {}
    }
    let (polled, changed) = tokio::join!(poll, change);
    (polled.expect("poll"), changed)
}

/// Polls until a poll leaves nothing more to read, and returns how many polls that took.
pub async fn poll_until_idle(reader: &mut ChainReader) -> usize {
    for polls in 1..=POLL_LIMIT {
        if reader.poll().await.expect("poll") == Polled::Idle {
            return polls;
        }
    }
    panic!("the reader is still behind after {POLL_LIMIT} polls");
}
