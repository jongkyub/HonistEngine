//! A test chain (anvil behind a proxy per provider) and a database of its own per test.

pub mod alerts;
pub mod anvil;
pub mod checkout;
pub mod proxy;

use std::env;
use std::time::{Duration, Instant};

use alloy_primitives::{Address, B256, U256};
use honist_chain::{ChainReader, Endpoints, Polled, StartError};
use honist_checkout::ChainId;
use honist_db::{Db, WorkerPool};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};
use uuid::Uuid;

use anvil::{Anvil, Block};
use proxy::Proxy;

/// Base Sepolia.
pub const CHAIN: ChainId = ChainId::new(84532);
/// Base.
pub const OTHER_CHAIN: ChainId = ChainId::new(8453);

/// The superuser address of a throwaway Postgres 18, as `just db-up` exports it.
const DATABASE_URL_VAR: &str = "HONIST_TEST_DATABASE_URL";
const ROLES_SQL: &str = include_str!("../../../../honist-db/roles.sql");
const OWNER_ROLE: &str = "honist_owner";
const DATABASE_PREFIX: &str = "honist_chain_test_";
const CONNECTIONS_PER_POOL: u32 = 4;
/// How long a test waits for a closed reader connection to give up the chain's lock.
const LOCK_RELEASE_LIMIT: Duration = Duration::from_secs(10);
const RETRY_PAUSE: Duration = Duration::from_millis(20);
/// More polls than any test needs to read its whole chain.
const POLL_LIMIT: usize = 1_000;
/// USDC's decimals, which every token row of a test gets.
const TOKEN_DECIMALS: u8 = 6;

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

/// A fresh database with the migrations applied. Dropping it drops the database.
pub struct TestDb {
    name: String,
    admin: PgConnectOptions,
    pub worker: WorkerPool,
    /// The server's superuser on this database, to read what is really stored.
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
        honist_db::migrate(&owner).await.expect("migrate");
        owner.close().await;
        let worker = WorkerPool::new(pool(&admin, &name, honist_db::WORKER_ROLE).await)
            .await
            .expect("WorkerPool");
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
            superuser,
        }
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
    pub async fn add_token(&self, chain: ChainId, address: Address) {
        sqlx::query("INSERT INTO tokens (chain_id, address, decimals) VALUES ($1, $2, $3)")
            .bind(Db(chain))
            .bind(Db(address))
            .bind(i16::from(TOKEN_DECIMALS))
            .execute(&self.superuser)
            .await
            .expect("token");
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

    /// The chain anvil holds from `from` to its head.
    pub async fn blocks(&self, from: u64) -> Vec<Block> {
        self.anvil.chain(from).await
    }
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
