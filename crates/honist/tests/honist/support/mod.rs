//! One deployment per test: a database of its own, applied by the binary's own `honist migrate`;
//! anvil on Base Sepolia's chain id behind a proxy per provider, with USDC's code at USDC's
//! address and the real checkout contract; and the settings of the binary, in which every URL and
//! every secret carries marker strings that no output of the binary may hold.
//!
//! Every test shares one Postgres server, and roles belong to the whole server, not to one
//! database. A test that grants a role a right grants it in its own database only, and a role
//! it makes has a random name of its own (`TestDb::own_role`), so no other test sees either. The
//! roles that other tests make, which the engine also finds as groups of its own roles, hold no
//! right in this database, so they pass every check. A test that changes
//! `honist_http` or `honist_worker` themselves, or makes either a member of a superuser role or
//! of a role that bypasses row-level security, changes what the engine of every other test sees:
//! it runs alone (`Deployment::alone`).
//!
//! A test process that a signal ends runs no `Drop`, so what it changed stays on the server. The
//! first deployment of every test process repairs the server (`repair`) before any other starts.
//!
//! No test's result depends on a name lookup: every address a test or the engine connects to is
//! an IP address, so no connection waits for a resolver.

pub mod anvil;
pub mod checkout;
pub mod engine;
pub mod hook;
pub mod proxy;

use std::env;
use std::time::Duration;

use alloy_primitives::{Address, address};
use alloy_signer_local::PrivateKeySigner;
use honist_db::{AppId, Db};
use honist_dispatch::{WebhookSecretKey, new_webhook_secret};
use serde_json::Value;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};
use tokio::sync::OnceCell;
use tokio::time::Instant;
use url::Url;
use uuid::Uuid;

use anvil::Anvil;
use checkout::Contract;
use engine::{COMMAND_LIMIT, Engine, LISTENING, field, run_to_end};
use proxy::Proxy;

pub const CHAIN: honist_checkout::ChainId = honist_checkout::ChainId::new(84532);
/// USDC on Base Sepolia, as the engine's code fixes it.
pub const USDC: Address = address!("036CbD53842c5426634e7929541eC2318f3dCF7e");

/// The superuser address of a throwaway Postgres 18, as `just db-up` exports it.
const DATABASE_URL_VAR: &str = "HONIST_TEST_DATABASE_URL";
pub const ROLES_SQL: &str = include_str!("../../../../honist-db/roles.sql");
pub const OWNER_ROLE: &str = "honist_owner";
/// The three roles `roles.sql` makes.
pub const ENGINE_ROLES: [&str; 3] = [OWNER_ROLE, honist_db::HTTP_ROLE, honist_db::WORKER_ROLE];
/// The start of the name of every database a deployment makes.
pub const DATABASE_PREFIX: &str = "honist_bin_";
/// The start of the name of every role a test makes.
pub const ROLE_PREFIX: &str = "honist_bin_role_";
/// Gives the three roles the attributes `roles.sql` gives a role it makes, and no setting of their
/// own for every database. `repair` runs it; the repair test compares the result with roles that
/// `roles.sql` makes.
const ROLE_ATTRIBUTES_SQL: &str = "\
    ALTER ROLE honist_owner NOSUPERUSER INHERIT NOCREATEROLE NOCREATEDB LOGIN NOREPLICATION \
        NOBYPASSRLS CONNECTION LIMIT -1 PASSWORD NULL; \
    ALTER ROLE honist_owner RESET ALL; \
    ALTER ROLE honist_http NOSUPERUSER INHERIT NOCREATEROLE NOCREATEDB LOGIN NOREPLICATION \
        NOBYPASSRLS CONNECTION LIMIT -1 PASSWORD NULL; \
    ALTER ROLE honist_http RESET ALL; \
    ALTER ROLE honist_worker NOSUPERUSER INHERIT NOCREATEROLE NOCREATEDB LOGIN NOREPLICATION \
        BYPASSRLS CONNECTION LIMIT -1 PASSWORD NULL; \
    ALTER ROLE honist_worker RESET ALL;";
/// The host of every provider URL: 127.0.0.1, where each provider's proxy listens, written as an
/// IPv4-mapped IPv6 address. The engine connects to an IP address it reads from the URL, with no
/// name lookup, and no other output holds this text, so the host is a marker too.
const PROVIDER_HOST: &str = "[::ffff:127.0.0.1]";
/// `PROVIDER_HOST` as each library writes it: `url` as `[::ffff:7f00:1]`, and Rust's socket
/// addresses as `[::ffff:127.0.0.1]`. Every one is a marker.
const PROVIDER_HOST_MARKERS: [&str; 2] = ["::ffff:7f00:1", "::ffff:127.0.0.1"];
const SUPERUSER_CONNECTIONS: u32 = 4;
/// anvil's finalized block stays at genesis for the chain lengths of these tests.
pub const FAR_FINALIZED: u64 = 1_000_000;
/// How long a test waits for the engine to do something it does within a few polls.
pub const SOON: Duration = Duration::from_secs(20);
const CHECK_PAUSE: Duration = Duration::from_millis(50);
/// How long a deployment's own `honist migrate` may take. It writes the whole schema in a new
/// database, and every test thread runs one at its start; on a machine whose disk other work keeps
/// busy, ten at once take longer than `COMMAND_LIMIT`.
const SETUP_LIMIT: Duration = Duration::from_secs(180);
/// The public origin of every test, `PUBLIC_ORIGIN`.
pub const PUBLIC_ORIGIN: &str = "https://pay.example";
/// The checkout page's base address the engine derives from `PUBLIC_ORIGIN`.
pub const CHECKOUT_PAGE_BASE: &str = "https://pay.example/checkout";
/// The body of the message `Deployment::expire` adds.
pub const MESSAGE_BODY: &str = r#"{"type":"expired"}"#;
/// The advisory lock, in the server's own database (the one `HONIST_TEST_DATABASE_URL` names),
/// that a deployment holds for its whole life: shared, or alone (`Deployment::alone`). Every test
/// process on the server takes the same key, which spells `honist` in ASCII.
const ROLES_LOCK: i64 = 0x686f_6e69_7374;

/// The superuser address of the test server, from `HONIST_TEST_DATABASE_URL`.
fn admin_url() -> String {
    env::var(DATABASE_URL_VAR).unwrap_or_else(|_| {
        panic!(
            "{DATABASE_URL_VAR} is not set: run `just check-rust`, or `just db-up` and export it"
        )
    })
}

/// The superuser's connection options, in the server's own database.
pub fn admin_options() -> PgConnectOptions {
    admin_url().parse().expect("HONIST_TEST_DATABASE_URL")
}

/// A provider URL that reaches the proxy on `port`, with markers in its path and its query.
pub fn provider_url(markers: &mut Markers, port: u16) -> String {
    for host in PROVIDER_HOST_MARKERS {
        markers.add(host);
    }
    format!(
        "http://{PROVIDER_HOST}:{port}/{}?apikey={}",
        markers.new_marker(),
        markers.new_marker()
    )
}

async fn execute_on(admin: &mut PgConnection, sql: &str) {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(admin)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Puts the server back as `roles.sql` leaves a fresh one: drops every database a deployment made
/// and every role a test made, ends every membership that names one of the three roles, and gives
/// the three the attributes `roles.sql` gives them. It runs while `admin` holds `ROLES_LOCK` alone,
/// when no deployment lives on the server, so each database and role it drops is left over from a
/// test process that a signal ended.
pub async fn repair(admin: &mut PgConnection) {
    execute_on(admin, ROLES_SQL).await;
    // A left-over role can hold rights on a left-over database, which `DROP ROLE` refuses, so the
    // databases go first.
    let databases: Vec<String> =
        sqlx::query_scalar("SELECT datname::text FROM pg_database WHERE starts_with(datname, $1)")
            .bind(DATABASE_PREFIX)
            .fetch_all(&mut *admin)
            .await
            .expect("left-over databases");
    for database in databases {
        execute_on(admin, &format!("DROP DATABASE {database} WITH (FORCE)")).await;
    }
    let roles: Vec<String> =
        sqlx::query_scalar("SELECT rolname::text FROM pg_roles WHERE starts_with(rolname, $1)")
            .bind(ROLE_PREFIX)
            .fetch_all(&mut *admin)
            .await
            .expect("left-over roles");
    for role in roles {
        execute_on(admin, &format!("DROP OWNED BY {role}; DROP ROLE {role}")).await;
    }
    let memberships: Vec<String> = sqlx::query_scalar(
        "SELECT format('REVOKE %I FROM %I GRANTED BY %I CASCADE', role.rolname, member.rolname, \
             grantor.rolname) \
         FROM pg_auth_members AS m \
         JOIN pg_roles AS role ON role.oid = m.roleid \
         JOIN pg_roles AS member ON member.oid = m.member \
         JOIN pg_roles AS grantor ON grantor.oid = m.grantor \
         WHERE role.rolname = ANY($1) OR member.rolname = ANY($1)",
    )
    .bind(&ENGINE_ROLES[..])
    .fetch_all(&mut *admin)
    .await
    .expect("memberships");
    for revoke in memberships {
        execute_on(admin, &revoke).await;
    }
    execute_on(admin, ROLE_ATTRIBUTES_SQL).await;
}

/// Set once the first deployment of this test process has run `repair`.
static REPAIRED: OnceCell<()> = OnceCell::const_new();

/// Runs `repair` once per test process, before its first deployment, with `ROLES_LOCK` held
/// alone.
async fn repaired() {
    REPAIRED
        .get_or_init(|| async {
            let mut lock = RolesLock::take("SELECT pg_advisory_lock($1)").await;
            repair(&mut lock.session).await;
        })
        .await;
}

/// Runs `sql` on a connection of its own from a thread with a runtime of its own, for a `Drop`
/// that runs while the test's single-threaded runtime is blocked in it.
fn execute_blocking(options: PgConnectOptions, sql: String) -> Result<(), sqlx::Error> {
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async move {
                let mut conn = PgConnection::connect_with(&options).await?;
                sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut conn).await?;
                conn.close().await
            })
    })
    .join()
    .expect("a thread of its own")
}

/// One session that holds `ROLES_LOCK`. Dropping it ends the session, and with it the lock.
pub struct RolesLock {
    session: PgConnection,
}

impl RolesLock {
    /// Waits until no deployment holds the lock alone.
    async fn shared() -> Self {
        repaired().await;
        Self::take("SELECT pg_advisory_lock_shared($1)").await
    }

    /// Waits until no other deployment holds the lock. Postgres queues a later shared request
    /// behind this one, so the wait ends once the deployments alive now end.
    pub async fn alone() -> Self {
        repaired().await;
        Self::take("SELECT pg_advisory_lock($1)").await
    }

    async fn take(sql: &'static str) -> Self {
        let mut conn = PgConnection::connect_with(&admin_options())
            .await
            .unwrap_or_else(|e| panic!("no Postgres answers at {DATABASE_URL_VAR}: {e}"));
        sqlx::query(sql)
            .bind(ROLES_LOCK)
            .execute(&mut conn)
            .await
            .expect("the roles lock");
        Self { session: conn }
    }
}

/// A change to the server's roles that the test undoes when this value is dropped, also when the
/// test fails, so no later test sees it.
pub struct RoleChange {
    database: PgConnectOptions,
    revert: String,
}

impl Drop for RoleChange {
    fn drop(&mut self) {
        let reverted = execute_blocking(self.database.clone(), self.revert.clone());
        if !std::thread::panicking() {
            reverted.unwrap_or_else(|e| panic!("{}: {e}", self.revert));
        }
    }
}

/// Strings that stand in a URL or a secret of the settings. The binary's output must hold none of
/// them.
#[derive(Default)]
pub struct Markers(Vec<String>);

impl Markers {
    /// A new marker: lowercase letters and digits, so it fits a host name and a database name.
    pub fn new_marker(&mut self) -> String {
        let marker = format!("mk{:016x}", rand::random::<u64>());
        self.0.push(marker.clone());
        marker
    }

    pub fn add(&mut self, secret: &str) {
        self.0.push(secret.to_owned());
    }

    /// Fails when any line of `engine`'s output holds a marker.
    pub fn assert_absent(&self, engine: &Engine) {
        self.assert_absent_from(&engine.lines());
    }

    /// Fails when any of `lines` holds a marker.
    pub fn assert_absent_from(&self, lines: &[String]) {
        for marker in &self.0 {
            for line in lines {
                assert!(
                    !line.contains(marker.as_str()),
                    "the output holds the marker {marker}:\n{line}"
                );
            }
        }
    }
}

/// A database of its own. Dropping it drops the database.
pub struct TestDb {
    pub name: String,
    /// The start of the name of every role `own_role` names.
    role_prefix: String,
    admin: PgConnectOptions,
    admin_url: Url,
    pub superuser: PgPool,
}

impl TestDb {
    async fn create(name: String) -> Self {
        let text = admin_url();
        let admin: PgConnectOptions = text.parse().expect("HONIST_TEST_DATABASE_URL");
        let mut conn = PgConnection::connect_with(&admin)
            .await
            .unwrap_or_else(|e| panic!("no Postgres answers at {DATABASE_URL_VAR}: {e}"));
        sqlx::raw_sql(ROLES_SQL)
            .execute(&mut conn)
            .await
            .expect("roles.sql");
        sqlx::query(AssertSqlSafe(format!(
            "CREATE DATABASE {name} OWNER {OWNER_ROLE}"
        )))
        .execute(&mut conn)
        .await
        .expect("CREATE DATABASE");
        conn.close().await.expect("close");
        let superuser = PgPoolOptions::new()
            .max_connections(SUPERUSER_CONNECTIONS)
            .connect_with(admin.clone().database(&name))
            .await
            .expect("connect as the superuser");
        Self {
            name,
            role_prefix: format!("{ROLE_PREFIX}{:016x}", rand::random::<u64>()),
            admin,
            admin_url: text.parse().expect("HONIST_TEST_DATABASE_URL"),
            superuser,
        }
    }

    /// The URL of `role` on this database, with `password`, which the server's trust login
    /// ignores.
    pub fn url(&self, role: &str, password: &str) -> String {
        let mut url = self.admin_url.clone();
        url.set_username(role).expect("username");
        url.set_password(Some(password)).expect("password");
        url.set_path(&self.name);
        url.to_string()
    }

    pub async fn execute(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
            .execute(&self.superuser)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// A role of this test's own: its name starts with a random prefix of this database's, which
    /// no other test shares. The prefix is not a marker: a refusal may name the role.
    pub fn own_role(&self, name: &str) -> String {
        format!("{}_{name}", self.role_prefix)
    }

    /// Runs `apply` as the superuser in this database, and `revert` when the returned value is
    /// dropped. `revert` also runs when `apply` fails part of the way, so it must undo any part.
    pub async fn change_roles(&self, apply: &str, revert: &str) -> RoleChange {
        let change = RoleChange {
            database: self.admin.clone().database(&self.name),
            revert: revert.to_owned(),
        };
        self.execute(apply).await;
        change
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // FORCE ends every open connection to the database.
        let dropped = execute_blocking(
            self.admin.clone(),
            format!("DROP DATABASE {} WITH (FORCE)", self.name),
        );
        if !std::thread::panicking() {
            dropped.expect("DROP DATABASE");
        }
    }
}

/// An app registered in the database, with its secrets.
pub struct App {
    pub id: AppId,
    pub api_key: String,
    pub webhook_secret: String,
    pub payout: Address,
}

/// Everything one test runs the binary against.
pub struct Deployment {
    pub markers: Markers,
    pub db: TestDb,
    pub anvil: Anvil,
    pub primary: Proxy,
    pub secondary: Proxy,
    /// The checkout page's node, `PAGE_NODE_URL`: a third proxy in front of the same anvil.
    pub page_node: Proxy,
    /// The engine's signing key, which `SIGNING_KEY_PLAIN` holds.
    pub key: PrivateKeySigner,
    webhook_key: [u8; 32],
    /// A checkout contract whose `SIGNER` is `key`, not yet in the database.
    pub contract: Contract,
    env: Vec<(String, String)>,
    /// Dropped after every other field, so the database is gone before another test may change
    /// the roles.
    _roles_lock: RolesLock,
}

impl Deployment {
    pub async fn new() -> Self {
        Self::with_epoch(FAR_FINALIZED).await
    }

    /// A deployment whose anvil puts the finalized block `2 * slots_in_an_epoch` blocks below the
    /// head.
    pub async fn with_epoch(slots_in_an_epoch: u64) -> Self {
        Self::create(slots_in_an_epoch, RolesLock::shared().await).await
    }

    /// A deployment of a test that changes the server's roles: it starts once every other
    /// deployment alive on the server has ended, in this test process and in any other, and no
    /// other deployment starts until it ends. A test holds no other deployment beside it.
    pub async fn alone() -> Self {
        Self::create(FAR_FINALIZED, RolesLock::alone().await).await
    }

    async fn create(slots_in_an_epoch: u64, roles_lock: RolesLock) -> Self {
        let mut markers = Markers::default();
        let db = TestDb::create(format!("{DATABASE_PREFIX}{}", markers.new_marker())).await;
        let anvil = Anvil::start(CHAIN.get(), slots_in_an_epoch).await;
        let primary = Proxy::start(anvil.url.clone()).await;
        let secondary = Proxy::start(anvil.url.clone()).await;
        let page_node = Proxy::start(anvil.url.clone()).await;
        let key = PrivateKeySigner::random();
        let key_hex = alloy_primitives::hex::encode(key.to_bytes());
        markers.add(&key_hex);
        let webhook_key: [u8; 32] = rand::random();
        let webhook_hex = alloy_primitives::hex::encode(webhook_key);
        markers.add(&webhook_hex);

        let primary_url = provider_url(&mut markers, primary.port);
        let secondary_url = provider_url(&mut markers, secondary.port);
        let page_node_url = format!(
            "http://127.0.0.1:{}/{}",
            page_node.port,
            markers.new_marker()
        );
        let http_url = db.url(honist_db::HTTP_ROLE, &markers.new_marker());
        let worker_url = db.url(honist_db::WORKER_ROLE, &markers.new_marker());
        let owner_url = db.url(OWNER_ROLE, &markers.new_marker());
        let env = [
            ("LOG_LEVEL", "trace".to_owned()),
            ("CHAIN_ID", CHAIN.get().to_string()),
            ("RPC_URL_PRIMARY", primary_url),
            ("RPC_URL_SECONDARY", secondary_url),
            ("PAGE_NODE_URL", page_node_url),
            ("DATABASE_URL_HTTP", http_url),
            ("DATABASE_URL_WORKER", worker_url),
            ("DATABASE_URL_OWNER", owner_url),
            ("LISTEN_ADDRESS", "127.0.0.1:0".to_owned()),
            ("PUBLIC_ORIGIN", PUBLIC_ORIGIN.to_owned()),
            ("SIGNING_KEY_PLAIN", format!("0x{key_hex}")),
            ("WEBHOOK_KEY_PLAIN", webhook_hex),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();

        checkout::install_usdc(&anvil).await;
        let contract = checkout::deploy_checkout(&anvil, key.address()).await;
        let deployment = Self {
            markers,
            db,
            anvil,
            primary,
            secondary,
            page_node,
            key,
            webhook_key,
            contract,
            env,
            _roles_lock: roles_lock,
        };
        let mut migrate = Engine::spawn(&["migrate"], &deployment.env);
        let status = migrate.exit(SETUP_LIMIT).await;
        deployment.markers.assert_absent(&migrate);
        assert!(status.success(), "migrate:\n{}", migrate.lines().join("\n"));
        deployment
    }

    pub fn env(&self) -> &[(String, String)] {
        &self.env
    }

    pub fn setting(&self, name: &str) -> &str {
        self.env
            .iter()
            .find(|(variable, _)| variable == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_default()
    }

    pub fn set(&mut self, name: &str, value: &str) {
        self.remove(name);
        self.env.push((name.to_owned(), value.to_owned()));
    }

    pub fn remove(&mut self, name: &str) {
        self.env.retain(|(variable, _)| variable != name);
    }

    pub fn spawn(&self, args: &[&str]) -> Engine {
        Engine::spawn(args, &self.env)
    }

    /// A second database on the same server, with the schema `honist migrate` writes, dropped
    /// with the returned value.
    pub async fn other_database(&mut self) -> TestDb {
        let other = TestDb::create(format!("{DATABASE_PREFIX}{}", self.markers.new_marker())).await;
        let mut env = self.env.clone();
        let owner = other.url(OWNER_ROLE, &self.markers.new_marker());
        env.retain(|(name, _)| name != "DATABASE_URL_OWNER");
        env.push(("DATABASE_URL_OWNER".to_owned(), owner));
        let mut migrate = Engine::spawn(&["migrate"], &env);
        let status = migrate.exit(SETUP_LIMIT).await;
        self.markers.assert_absent(&migrate);
        assert!(status.success(), "migrate:\n{}", migrate.lines().join("\n"));
        other
    }

    /// Starts `honist run` and waits until it listens. An engine that exits first refused to
    /// start, and the test fails at once.
    pub async fn start(&self) -> (Engine, String) {
        let mut engine = self.spawn(&["run"]);
        if let Some(status) = engine.exit_unless_it_listens(COMMAND_LIMIT).await {
            self.markers.assert_absent(&engine);
            panic!(
                "honist run exited ({status}) and did not start:\n{}",
                engine.lines().join("\n")
            );
        }
        let address = engine.address().await;
        (engine, address)
    }

    /// Runs `honist contract add` of `contract` to its end, checks its output for markers, and
    /// returns whether it succeeded. A command that failed writes its output on standard error, so
    /// a test that did not expect the failure shows why it came.
    pub async fn add_contract(&self, contract: &Contract) -> bool {
        let args = Self::add_args(contract);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (status, engine) = run_to_end(&args, &self.env).await;
        self.markers.assert_absent(&engine);
        if !status.success() {
            eprintln!(
                "honist contract add exited ({status}):\n{}",
                engine.lines().join("\n")
            );
        }
        status.success()
    }

    /// Stops `engine` with SIGTERM, checks that it exits 0, and checks its output for markers.
    pub async fn stop(&self, mut engine: Engine) {
        engine.signal("TERM");
        let status = engine.exit(COMMAND_LIMIT).await;
        self.markers.assert_absent(&engine);
        assert!(
            status.success(),
            "exit {status}:\n{}",
            engine.lines().join("\n")
        );
    }

    /// Runs `honist` with `args` to its end, checks that it fails and names `check` in its last
    /// event, and checks its output for markers. An engine that listens instead passed every
    /// start check: the test stops it and fails at once.
    pub async fn fails(&self, args: &[&str], check: &str) -> Engine {
        let mut engine = self.spawn(args);
        let Some(status) = engine.exit_unless_it_listens(COMMAND_LIMIT).await else {
            engine.signal("TERM");
            engine.exit(COMMAND_LIMIT).await;
            self.markers.assert_absent(&engine);
            panic!(
                "honist {args:?} passed every start check and listened, and the {check} check \
                 should have refused it:\n{}",
                engine.lines().join("\n")
            );
        };
        self.markers.assert_absent(&engine);
        assert!(
            !status.success(),
            "honist {args:?} succeeded:\n{}",
            engine.lines().join("\n")
        );
        let events = engine.events();
        let last = events.last().expect("an event");
        assert_eq!(
            field(last, "check"),
            check,
            "the last event names another check:\n{}",
            engine.lines().join("\n")
        );
        engine
    }

    /// `honist run` refuses to start for `check` and opens no listener.
    pub async fn refused(&self, check: &str) -> Engine {
        let engine = self.fails(&["run"], check).await;
        assert!(
            !engine
                .events()
                .iter()
                .any(|event| field(event, "message") == LISTENING),
            "the refused engine listened"
        );
        engine
    }

    /// Each provider's proxy with the provider's name.
    pub fn proxies(&self) -> [(&'static str, &Proxy); 2] {
        [("primary", &self.primary), ("secondary", &self.secondary)]
    }

    /// Adds `contract`'s row and puts it into use, as a passed `contract add` leaves it.
    pub async fn add_row_in_use(&self, contract: &Contract) -> i64 {
        let id = self.add_row(contract).await;
        sqlx::query("UPDATE checkout_contracts SET verified_at = now() WHERE id = $1")
            .bind(id)
            .execute(&self.db.superuser)
            .await
            .expect("verify the row");
        id
    }

    /// Adds `contract`'s row, not in use.
    pub async fn add_row(&self, contract: &Contract) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO checkout_contracts (chain_id, address, signer, deployed_block, code_hash) \
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
        .bind(Db(CHAIN))
        .bind(Db(contract.address))
        .bind(Db(contract.signer))
        .bind(i64::try_from(contract.deployed).expect("block"))
        .bind(Db(contract.code_hash))
        .fetch_one(&self.db.superuser)
        .await
        .expect("checkout contract row")
    }

    /// Each checkout contract row of the chain: its address, and whether it passed its checks and
    /// whether it is retired.
    pub async fn rows(&self) -> Vec<(Address, bool, bool)> {
        let rows: Vec<(Db<Address>, bool, bool)> = sqlx::query_as(
            "SELECT address, verified_at IS NOT NULL, retired_at IS NOT NULL \
             FROM checkout_contracts WHERE chain_id = $1 ORDER BY id",
        )
        .bind(Db(CHAIN))
        .fetch_all(&self.db.superuser)
        .await
        .expect("rows");
        rows.into_iter()
            .map(|(address, verified, retired)| (address.0, verified, retired))
            .collect()
    }

    /// The `contract add` arguments of `contract`.
    pub fn add_args(contract: &Contract) -> Vec<String> {
        vec![
            "contract".to_owned(),
            "add".to_owned(),
            "--address".to_owned(),
            contract.address.to_string(),
            "--signer".to_owned(),
            contract.signer.to_string(),
            "--deployed-block".to_owned(),
            contract.deployed.to_string(),
        ]
    }

    /// Registers an app whose webhook URL is `webhook_url`.
    pub async fn add_app(&mut self, webhook_url: &str) -> App {
        self.add_app_under(webhook_url, self.webhook_key).await
    }

    /// A webhook key other than the deployment's. Its hex is a marker.
    pub fn other_webhook_key(&mut self) -> [u8; 32] {
        let key: [u8; 32] = rand::random();
        self.markers.add(&alloy_primitives::hex::encode(key));
        key
    }

    /// Registers an app whose webhook URL is `webhook_url`, with its webhook secret sealed under
    /// `webhook_key`.
    pub async fn add_app_under(&mut self, webhook_url: &str, webhook_key: [u8; 32]) -> App {
        let id = AppId::from_uuid(Uuid::now_v7());
        let (api_key, api_key_hash) = honist_api::new_api_key(id).expect("api key");
        let key = WebhookSecretKey::from_bytes(webhook_key);
        let (secret, sealed) = new_webhook_secret(&key, id).expect("webhook secret");
        let webhook_secret = secret.reveal().to_string();
        self.markers.add(api_key.expose());
        self.markers.add(&webhook_secret);
        let payout = PrivateKeySigner::random().address();
        sqlx::query(
            "INSERT INTO apps (id, name, payout_wallet, payout_wallet_proven_at, webhook_url, \
                 api_key_hash, webhook_secret, webhook_secret_nonce) \
             VALUES ($1, 'app', $2, now(), $3, $4, $5, $6)",
        )
        .bind(Db(id))
        .bind(Db(payout))
        .bind(webhook_url)
        .bind(Db(api_key_hash.get()))
        .bind(&sealed.ciphertext)
        .bind(&sealed.nonce)
        .execute(&self.db.superuser)
        .await
        .expect("app");
        App {
            id,
            api_key: api_key.expose().to_owned(),
            webhook_secret,
            payout,
        }
    }

    /// Expires the waiting `order`, a reply of `POST /v1/orders`, with its history row and an
    /// `expired` message that message delivery sends, whose body is `MESSAGE_BODY`.
    pub async fn expire(&self, order: &Value) {
        let written = sqlx::query(
            "WITH expired AS ( \
                 UPDATE orders SET status = 'expired', sequence = 1 WHERE id = $1::uuid \
                 RETURNING app_id, id \
             ), history AS ( \
                 INSERT INTO order_history (app_id, order_id, sequence, event, old_status, \
                     new_status, block_number) \
                 SELECT app_id, id, 1, 'status_change', 'waiting', 'expired', 1 FROM expired \
             ) \
             INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
             SELECT uuidv7(), app_id, id, 1, 'expired', $2 FROM expired",
        )
        .bind(order["id"].as_str().expect("id"))
        .bind(MESSAGE_BODY)
        .execute(&self.db.superuser)
        .await
        .expect("message")
        .rows_affected();
        assert_eq!(written, 1, "{order}");
    }

    /// The highest stored block of the chain.
    pub async fn stored_tip(&self) -> Option<i64> {
        sqlx::query_scalar("SELECT max(number) FROM block_fingerprints WHERE chain_id = $1")
            .bind(Db(CHAIN))
            .fetch_one(&self.db.superuser)
            .await
            .expect("tip")
    }

    /// Waits until the database holds anvil's head block.
    pub async fn wait_stored_head(&self) {
        let head = i64::try_from(self.anvil.head().await).expect("head");
        let deadline = Instant::now() + SOON;
        while self.stored_tip().await < Some(head) {
            assert!(
                Instant::now() < deadline,
                "the reader did not store block {head} within {SOON:?}"
            );
            tokio::time::sleep(CHECK_PAUSE).await;
        }
    }

    /// The process id of the session that holds the chain reader's lock, if one does.
    pub async fn lock_holder(&self) -> Option<i32> {
        sqlx::query_scalar(
            "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
             AND objsubid = 1 AND classid::bigint = $1 >> 32 AND objid::bigint = $1 & 4294967295",
        )
        .bind(i64::try_from(CHAIN.get()).expect("chain"))
        .fetch_optional(&self.db.superuser)
        .await
        .expect("pg_locks")
    }

    /// Waits until a session holds the chain reader's lock, and returns its process id.
    pub async fn wait_lock_holder(&self, other_than: Option<i32>) -> i32 {
        let deadline = Instant::now() + SOON;
        loop {
            if let Some(pid) = self.lock_holder().await
                && Some(pid) != other_than
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "no reader took the lock within {SOON:?}"
            );
            tokio::time::sleep(CHECK_PAUSE).await;
        }
    }
}

/// `POST /v1/orders` for one USDC from `user`, with the request id `request_id`.
pub async fn post_order(address: &str, app: &App, request_id: &str) -> (u16, Value) {
    post_order_on(CHAIN, address, app, request_id).await
}

/// `POST /v1/orders` for one USDC's worth of the token at USDC's address on `chain`.
pub async fn post_order_on(
    chain: honist_checkout::ChainId,
    address: &str,
    app: &App,
    request_id: &str,
) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/orders"))
        .bearer_auth(&app.api_key)
        .header("idempotency-key", request_id)
        .json(&serde_json::json!({
            "user_id": "user-1",
            "token": {"chain_id": chain.get(), "address": USDC.to_checksum(None)},
            "amount": "1000000",
        }))
        .send()
        .await
        .expect("request");
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}
