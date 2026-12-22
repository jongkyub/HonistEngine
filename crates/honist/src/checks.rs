//! The checks that decide whether the engine may run at all. Each failed check is a `Refusal` that
//! names it. An engine that read a token with the wrong decimal count would read every amount
//! wrong, and one that signed for a contract with other code would sign orders for a contract it
//! never checked, so no setting skips a check.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use alloy_primitives::{Address, B256, U256, address};
use honist_api::wallet_proof::Providers as ProofProviders;
use honist_api::{PageNode, WALLETCONNECT_SHA256, WalletConnect, pinned_walletconnect_file};
use honist_chain::{Endpoints, ProviderName};
use honist_checkout::{
    Amount, ChainId, CheckedAt, CheckoutDeployment, Deadline, OrderId, OrderTerms,
    RECEIVER_CHECK_LIFETIME_SECONDS, TokenAddress, WalletAddress,
};
use honist_db::{AppId, Db, HTTP_ROLE, MIGRATOR, WORKER_ROLE, WorkerPool};
use honist_dispatch::{SealedSecret, WebhookSecretKey, open_webhook_secret};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgConnection, PgPool};
use url::Url;
use uuid::Uuid;

use crate::chain::{self, Both, Providers};
use crate::settings::{ChainSettings, Hidden, WALLETCONNECT_FILE, WalletConnectSettings};
use crate::tokens::KnownToken;

/// The isolation level every transaction of the engine assumes it starts at, unless it sets
/// another: the database refuses a fingerprint change or a dropped payment record at REPEATABLE
/// READ and SERIALIZABLE. The start check takes no other name, `read uncommitted` included.
const READ_COMMITTED: &str = "read committed";

/// The longest a start check waits for a database connection.
const DATABASE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// `lock_timeout` of every connection of the HTTP role: the longest one statement of a request
/// waits for a lock. The engine's own transactions whose locks such a statement can wait for (the
/// chain reader's block writes and its retire step, `honist contract add`, a payout wallet change)
/// each change a few rows and commit at once, and the chain reader holds its own statements to one
/// second of lock wait (`honist_chain::LOCK_TIMEOUT`) on the same ground. A lock held longer
/// belongs to another session, such as an operator's open transaction or a schema change, and the
/// request then fails instead of holding its connection; the app server sends it again with the
/// same request id. Shorter than `HTTP_STATEMENT_TIMEOUT`, so a lock wait ends with this time-out
/// and its own error.
pub const HTTP_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
/// `statement_timeout` of every connection of the HTTP role: the longest one statement of a
/// request runs, its lock wait included. Every statement of the routes reads or writes a few rows
/// through an index, so five seconds is time for a busy server, and it ends a statement that a
/// lock does not hold, such as one of a server out of resources, long before an app server's own
/// limit on the request.
pub const HTTP_STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);
/// The server settings of the two time-outs, in the order of `http_time_outs`.
const HTTP_TIME_OUTS: [(&str, Duration); 2] = [
    ("lock_timeout", HTTP_LOCK_TIMEOUT),
    ("statement_timeout", HTTP_STATEMENT_TIMEOUT),
];

/// The probe order whose digest the checkout contract must compute as the engine does. Every
/// field holds bytes that differ from each other, so a contract that encodes one field in another
/// field's place, or reads a field's bytes in another order, gives another digest.
const PROBE_ORDER_ID: u128 = 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10;
const PROBE_AMOUNT: u128 = 0x1112_1314_1516_1718_191a_1b1c_1d1e_1f20;
const PROBE_RECEIVER: Address = address!("2122232425262728292a2b2c2d2e2f3031323334");
const PROBE_DEADLINE: u64 = 0x4142_4344_4546_4748;
/// The `checkedAt` of the probe receiver check, whose digest the checkout contract must compute as
/// the engine does: the probe order's id and receiver, at this time.
const PROBE_CHECKED_AT: u64 = 0x5152_5354_5556_5758;

/// A check of the start, named in its refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    Settings,
    WalletConnect,
    Providers,
    ChainId,
    PageNode,
    Database,
    SameDatabase,
    DatabaseRoles,
    DatabaseIsolation,
    HttpTimeOuts,
    DurableCommit,
    Schema,
    Token,
    TokenDecimals,
    CheckoutContract,
    ContractRetired,
    ContractSigner,
    ContractTermsDigest,
    ContractReceiverCheckLifetime,
    ContractReceiverCheckDigest,
    ContractCodeHash,
    ContractDeployedBlock,
    SigningKey,
    WebhookKey,
    LogWindow,
    PayoutPage,
    Output,
    Listen,
}

impl Check {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::WalletConnect => "walletconnect",
            Self::Providers => "providers",
            Self::ChainId => "chain_id",
            Self::PageNode => "page_node",
            Self::Database => "database",
            Self::SameDatabase => "same_database",
            Self::DatabaseRoles => "database_roles",
            Self::DatabaseIsolation => "database_isolation",
            Self::HttpTimeOuts => "http_time_outs",
            Self::DurableCommit => "durable_commit",
            Self::Schema => "schema",
            Self::Token => "token",
            Self::TokenDecimals => "token_decimals",
            Self::CheckoutContract => "checkout_contract",
            Self::ContractRetired => "contract_retired",
            Self::ContractSigner => "contract_signer",
            Self::ContractTermsDigest => "contract_terms_digest",
            Self::ContractReceiverCheckLifetime => "contract_receiver_check_lifetime",
            Self::ContractReceiverCheckDigest => "contract_receiver_check_digest",
            Self::ContractCodeHash => "contract_code_hash",
            Self::ContractDeployedBlock => "contract_deployed_block",
            Self::SigningKey => "signing_key",
            Self::WebhookKey => "webhook_key",
            Self::LogWindow => "log_window",
            Self::PayoutPage => "payout_page",
            Self::Output => "output",
            Self::Listen => "listen",
        }
    }
}

/// A failed check and why. The reason holds no secret, no provider URL, and no database URL.
#[derive(Debug)]
pub struct Refusal {
    pub check: Check,
    pub reason: String,
}

impl Refusal {
    pub fn new(check: Check, reason: impl fmt::Display) -> Self {
        Self {
            check,
            reason: reason.to_string(),
        }
    }

    /// Logs the refusal as the last event of a command that stops.
    pub fn log(&self, what: &str) {
        tracing::error!(check = self.check.as_str(), reason = self.reason, "{what}");
    }
}

/// What a failed database connection gives away: its SQLSTATE or the kind of its failure, never
/// the server's message, which can name the database or the role of the URL.
pub fn connect_error(error: &sqlx::Error) -> String {
    if let Some(database) = error.as_database_error() {
        return format!(
            "the database refused the connection with SQLSTATE {}",
            database.code().unwrap_or_default()
        );
    }
    if let sqlx::Error::Io(io) = error {
        return format!("no connection to the database: {}", io.kind());
    }
    if matches!(error, sqlx::Error::PoolTimedOut) {
        return format!("no connection to the database within {DATABASE_CONNECT_TIMEOUT:?}");
    }
    "no connection to the database".to_owned()
}

/// A statement's failure: its SQLSTATE and the server's message, which names tables and columns
/// only, or the connection failure of `connect_error`.
pub fn statement_error(error: &sqlx::Error) -> String {
    match error.as_database_error() {
        Some(database) => format!(
            "SQLSTATE {}: {}",
            database.code().unwrap_or_default(),
            database.message()
        ),
        None => connect_error(error),
    }
}

/// Two provider endpoints of two origins, as `Endpoints` for the chain reader and as the wallet
/// proof's pair, each of which refuses two endpoints of one scheme, host, and port, and both
/// providers report the configured chain id.
pub async fn providers(
    settings: &ChainSettings,
) -> Result<(Endpoints, ProofProviders, Providers), Refusal> {
    let Hidden(primary) = settings.primary.clone();
    let Hidden(secondary) = settings.secondary.clone();
    let endpoints = Endpoints::new(primary.clone(), secondary.clone())
        .map_err(|error| Refusal::new(Check::Providers, error))?;
    let proof_providers = ProofProviders::new(primary.clone(), secondary.clone())
        .map_err(|error| Refusal::new(Check::Providers, error))?;
    let providers = Providers::connect(primary, secondary);
    let ids = providers
        .chain_ids()
        .await
        .map_err(|failed| Refusal::new(Check::ChainId, failed))?;
    for (provider, id) in ids.named() {
        if id != settings.chain.get() {
            return Err(Refusal::new(
                Check::ChainId,
                format!(
                    "the {provider} provider reports chain {id}, and the engine runs on chain {}",
                    settings.chain.get()
                ),
            ));
        }
    }
    Ok((endpoints, proof_providers, providers))
}

/// Each node provider answers one `eth_getLogs` request over `REFETCH_WINDOW_BLOCKS` blocks up to
/// its newest block. The chain reader's second fetch, which looks for a payment that both
/// providers' first log answers lacked, asks in windows of that many blocks, so a provider that
/// refuses such a range would fail that fetch only on the day it is needed. The reason names the
/// provider, never its address.
pub async fn log_window(providers: &Providers) -> Result<(), Refusal> {
    providers
        .log_windows()
        .await
        .map_err(|failed| Refusal::new(Check::LogWindow, failed))
}

/// WalletConnect's file and project ID, once the engine has read the file at `settings.file` and
/// found its SHA-256 to be `WALLETCONNECT_SHA256`. The engine serves these bytes and never reads
/// the file again.
pub fn walletconnect_file(settings: WalletConnectSettings) -> Result<WalletConnect, Refusal> {
    let refused = |reason: String| Refusal::new(Check::WalletConnect, reason);
    let bytes = std::fs::read(&settings.file).map_err(|error| {
        refused(format!(
            "the file {WALLETCONNECT_FILE} names cannot be read: {}",
            error.kind()
        ))
    })?;
    let file = pinned_walletconnect_file(bytes).ok_or_else(|| {
        refused(format!(
            "the file {WALLETCONNECT_FILE} names is not dist/index.umd.js of \
             @walletconnect/universal-provider 2.26.1: its SHA-256 is not {WALLETCONNECT_SHA256:x}"
        ))
    })?;
    Ok(WalletConnect::new(file, settings.project_id))
}

/// The checkout page's node is none of the two providers, whose addresses can carry keys, and it
/// reports the configured chain id. A node that gives no answer is a refusal, not a pass.
pub async fn page_node(settings: &ChainSettings, node: &Hidden<PageNode>) -> Result<(), Refusal> {
    let Hidden(node) = node;
    let refused = |reason: String| Refusal::new(Check::PageNode, reason);
    let url = Url::parse(node.as_str())
        .map_err(|_| refused("the page's node address is not a URL".to_owned()))?;
    for (provider, Hidden(address)) in [
        (ProviderName::Primary, &settings.primary),
        (ProviderName::Secondary, &settings.secondary),
    ] {
        if same_address(&url, address) {
            return Err(refused(format!(
                "the page's node is the {provider} provider, whose address every visitor's \
                 browser would read"
            )));
        }
    }
    let engine_chain = settings.chain.get();
    let node_chain = chain::page_node_chain_id(url)
        .await
        .map_err(|failure| refused(format!("the page's node gave {failure} to eth_chainId")))?;
    if node_chain != engine_chain {
        return Err(refused(format!(
            "the page's node reports chain {node_chain}, and the engine runs on chain \
             {engine_chain}"
        )));
    }
    Ok(())
}

/// Whether `a` and `b` name one endpoint: one scheme, host, and port, one path but for a `/` at
/// its end, and one query.
fn same_address(a: &Url, b: &Url) -> bool {
    a.origin() == b.origin()
        && a.path().trim_end_matches('/') == b.path().trim_end_matches('/')
        && a.query() == b.query()
}

/// The options of the connections that serve requests, the HTTP role's and the worker role's of
/// the payout pages: `url` with `HTTP_LOCK_TIMEOUT` and `HTTP_STATEMENT_TIMEOUT` as startup
/// settings of every session, after any the URL sets, so neither the URL nor a setting of the role
/// or the database replaces them.
pub fn with_http_time_outs(url: &Hidden<PgConnectOptions>) -> Hidden<PgConnectOptions> {
    Hidden(url.0.clone().options(
        HTTP_TIME_OUTS.map(|(setting, value)| (setting, format!("{}ms", value.as_millis()))),
    ))
}

/// Both time-outs of `with_http_time_outs` are in force on a connection of `pool`, a pool of
/// `role` that serves requests: a server or a connection pooler that drops a session's startup
/// settings fails here.
pub async fn http_time_outs(pool: &PgPool, role: &str) -> Result<(), Refusal> {
    for (setting, expected) in HTTP_TIME_OUTS {
        let millis: String =
            sqlx::query_scalar("SELECT setting FROM pg_settings WHERE name = $1 AND unit = 'ms'")
                .bind(setting)
                .fetch_one(pool)
                .await
                .map_err(|error| Refusal::new(Check::HttpTimeOuts, statement_error(&error)))?;
        if millis.parse::<u128>().ok() != Some(expected.as_millis()) {
            return Err(Refusal::new(
                Check::HttpTimeOuts,
                format!(
                    "{setting} of the {role} connections that serve requests is {millis} ms, and \
                     the engine sets {} ms",
                    expected.as_millis()
                ),
            ));
        }
    }
    Ok(())
}

/// Why a new connection is not handed out: it reads another value of `DURABLE_COMMIT`'s setting,
/// or the statement that reads the setting back failed.
enum NotDurable {
    /// The reason names the role and the value the connection read.
    Off(String),
    Unread(sqlx::Error),
}

/// `DURABLE_COMMIT` is in force on `conn`, a new connection of `role`: a server or a connection
/// pooler that drops a session's startup settings, or a session that sets it again, fails here.
async fn durable_commit(conn: &mut PgConnection, role: &str) -> Result<(), NotDurable> {
    let (setting, expected) = DURABLE_COMMIT;
    let value: String = sqlx::query_scalar("SELECT current_setting($1)")
        .bind(setting)
        .fetch_one(conn)
        .await
        .map_err(NotDurable::Unread)?;
    if value != expected {
        return Err(NotDurable::Off(format!(
            "{setting} of a new {role} connection is {value}, and the engine sets {expected}"
        )));
    }
    Ok(())
}

/// `DATABASE_URL_HTTP` and `DATABASE_URL_WORKER` reach one database of one server, so the orders
/// the API stores are the orders the chain reader reads. The worker connection takes an advisory
/// lock on a random key inside a transaction it keeps open, and the HTTP connection must then fail
/// to take the same key. Advisory locks are kept per database of a server, so the HTTP connection
/// takes the key in another database, in a copy of this one, and on a replica. Both locks are
/// transaction locks, which end with their transactions, so no session keeps one, also behind a
/// connection pooler that hands a server session to another client after each transaction.
pub async fn same_database(http: &PgPool, worker: &PgPool) -> Result<(), Refusal> {
    let refused = |error: sqlx::Error| Refusal::new(Check::SameDatabase, statement_error(&error));
    let key = i64::from_ne_bytes(Uuid::new_v4().as_u64_pair().1.to_ne_bytes());
    let try_lock = "SELECT pg_try_advisory_xact_lock($1)";
    let mut held = worker.begin().await.map_err(refused)?;
    let worker_took: bool = sqlx::query_scalar(try_lock)
        .bind(key)
        .fetch_one(&mut *held)
        .await
        .map_err(refused)?;
    if !worker_took {
        return Err(Refusal::new(
            Check::SameDatabase,
            "another session holds the random key of the check; start again",
        ));
    }
    let mut probe = http.begin().await.map_err(refused)?;
    let http_took: bool = sqlx::query_scalar(try_lock)
        .bind(key)
        .fetch_one(&mut *probe)
        .await
        .map_err(refused)?;
    probe.rollback().await.map_err(refused)?;
    held.rollback().await.map_err(refused)?;
    if http_took {
        return Err(Refusal::new(
            Check::SameDatabase,
            "DATABASE_URL_HTTP and DATABASE_URL_WORKER reach two databases: a lock that the worker \
             role's connection holds is free to the HTTP role's connection",
        ));
    }
    Ok(())
}

/// `synchronous_commit` of every connection the engine opens: a commit returns once it is on disk,
/// so a reply, an operator's output, or a message that tells of a change survives a crash of the
/// database server.
const DURABLE_COMMIT: (&str, &str) = ("synchronous_commit", "on");

/// The reason of the newest new connection of one pool, while that connection read another value
/// of `DURABLE_COMMIT`'s setting. A newer connection that reads `on`, or whose read-back statement
/// fails, clears it.
type NotDurableNote = Arc<Mutex<Option<String>>>;

fn write_note(note: &NotDurableNote, reason: Option<String>) {
    *note.lock().unwrap_or_else(PoisonError::into_inner) = reason;
}

/// The notes of the pools one command opens with [`connect`], one note per pool.
#[derive(Default)]
pub struct PoolNotes(Vec<NotDurableNote>);

impl PoolNotes {
    /// The refusal a command that stops logs for `refusal`: a refusal of `durable_commit` with a
    /// pool's reason when that pool's note holds one, and `refusal` itself otherwise. A request
    /// for a connection opens new connections until one reads `on`, which clears the note, or
    /// until `DATABASE_CONNECT_TIMEOUT` fails the request. The steps of a command run one after
    /// another. So a note holds a reason at a refusal only when the step that refuses waited on a
    /// request that the pool failed because its new connections read another value.
    pub fn explain(&self, refusal: Refusal) -> Refusal {
        let reason = self
            .0
            .iter()
            .find_map(|note| note.lock().unwrap_or_else(PoisonError::into_inner).clone());
        match reason {
            Some(reason) => Refusal::new(Check::DurableCommit, reason),
            None => refusal,
        }
    }
}

/// A pool of at most `size` connections for `role`, with one connection made now. Every
/// connection runs with `DURABLE_COMMIT` as a startup setting, after any the URL sets, so neither
/// the URL nor a setting of the server, the database, or the role replaces it. Each connection the
/// pool makes, now or while the engine serves, reads the setting back ([`durable_commit`]) before
/// the pool hands it out. A connection that reads another value is closed and handed to no one,
/// with an error log that names the role, and its reason goes into the pool's note in `notes`; a
/// connection whose read-back statement fails is closed too, with an error log of that database
/// error. The pool then tries a new one until `DATABASE_CONNECT_TIMEOUT`, and the request or step
/// that waited for it fails.
pub async fn connect(
    role: &str,
    url: &Hidden<PgConnectOptions>,
    size: u32,
    notes: &mut PoolNotes,
) -> Result<PgPool, Refusal> {
    let checked_role = role.to_owned();
    let note = NotDurableNote::default();
    notes.0.push(Arc::clone(&note));
    PgPoolOptions::new()
        .max_connections(size)
        .acquire_timeout(DATABASE_CONNECT_TIMEOUT)
        .after_connect(move |conn, _| {
            let role = checked_role.clone();
            let note = Arc::clone(&note);
            Box::pin(async move {
                let reason = match durable_commit(conn, &role).await {
                    Ok(()) => {
                        write_note(&note, None);
                        return Ok(());
                    }
                    Err(NotDurable::Unread(error)) => {
                        tracing::error!(
                            role,
                            reason = statement_error(&error),
                            "reading synchronous_commit of a new database connection failed; the \
                             engine closes it and hands it to no request or step"
                        );
                        write_note(&note, None);
                        return Err(error);
                    }
                    Err(NotDurable::Off(reason)) => reason,
                };
                tracing::error!(
                    role,
                    reason,
                    "a new database connection does not commit durably; the engine closes it and \
                     hands it to no request or step"
                );
                write_note(&note, Some(reason.clone()));
                Err(sqlx::Error::Configuration(reason.into()))
            })
        })
        .connect_with(url.0.clone().options([DURABLE_COMMIT]))
        .await
        .map_err(|error| {
            Refusal::new(
                Check::Database,
                format!("the {role} URL: {}", connect_error(&error)),
            )
        })
}

/// A pool of at most `size` connections of `honist_worker` at `url`, once the checks that `honist
/// run` makes of that role and of the schema pass: `database_roles` and `database_isolation`
/// (`database_role`), the role the URL logs in as (`WorkerPool::new`), and `schema`. An operator
/// command takes its pool from here before it reads or writes a row.
pub async fn command_worker(
    url: &Hidden<PgConnectOptions>,
    size: u32,
    notes: &mut PoolNotes,
) -> Result<(PgPool, WorkerPool), Refusal> {
    let worker = connect(WORKER_ROLE, url, size, notes).await?;
    database_role(&worker, WORKER_ROLE).await?;
    let pool = WorkerPool::new(worker.clone())
        .await
        .map_err(crate::run::pool_refusal)?;
    schema(&worker).await?;
    Ok((worker, pool))
}

/// The rights of one role that the logged-in role is a member of, the logged-in role included.
#[derive(sqlx::FromRow)]
struct MemberRights {
    name: String,
    logged_in: bool,
    bypasses_rls: bool,
    create_schema: bool,
    create_temporary: bool,
    create_in: Vec<String>,
    create_role: bool,
    create_database: bool,
    replication: bool,
}

/// `role`, as `pool` logs in, can act with the rights of no role that can create anything: no
/// schema, no temporary table or function, and no table or function in any schema, a schema it
/// owns included. No such role has `CREATEROLE`, `CREATEDB`, or `REPLICATION`: a run-time role
/// needs none of them, and each lets a role that leaks act beyond the engine's tables. A superuser
/// has every right, so it is refused here. The HTTP role can act as no role that bypasses
/// row-level security, which shows it one app's rows per transaction; the worker role bypasses it
/// itself. Every role the logged-in role is a member of is held to this, directly or through other
/// roles, whether it inherits that role's rights or can only `SET ROLE` to it (`pg_has_role` with
/// `MEMBER`). Its transactions start at READ COMMITTED.
pub async fn database_role(pool: &PgPool, role: &str) -> Result<(), Refusal> {
    let members: Vec<MemberRights> = sqlx::query_as(
        "SELECT rolname::text AS name, rolname = current_user AS logged_in, \
             rolbypassrls AS bypasses_rls, \
             has_database_privilege(oid, current_database(), 'CREATE') AS create_schema, \
             has_database_privilege(oid, current_database(), 'TEMPORARY') AS create_temporary, \
             ARRAY(SELECT nspname::text FROM pg_namespace AS ns \
                 WHERE has_schema_privilege(member.oid, ns.oid, 'CREATE') \
                 ORDER BY nspname) AS create_in, \
             rolcreaterole AS create_role, rolcreatedb AS create_database, \
             rolreplication AS replication \
         FROM pg_roles AS member WHERE pg_has_role(current_user, oid, 'MEMBER') \
         ORDER BY rolname",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| Refusal::new(Check::DatabaseRoles, statement_error(&error)))?;
    for member in members {
        let through = if member.logged_in {
            String::new()
        } else {
            format!(" as a member of role {}", member.name)
        };
        let refused =
            |what: &str| Refusal::new(Check::DatabaseRoles, format!("{role} {what}{through}"));
        if member.create_schema {
            return Err(refused("can create a schema"));
        }
        if member.create_temporary {
            return Err(refused("can create a temporary table"));
        }
        if !member.create_in.is_empty() {
            return Err(refused(&format!(
                "can create a table or a function in schema {}",
                member.create_in.join(", ")
            )));
        }
        if member.create_role {
            return Err(refused("has CREATEROLE"));
        }
        if member.create_database {
            return Err(refused("has CREATEDB"));
        }
        if member.replication {
            return Err(refused("has REPLICATION"));
        }
        if member.bypasses_rls && role == HTTP_ROLE {
            return Err(refused("bypasses row-level security"));
        }
    }
    let isolation: String =
        sqlx::query_scalar("SELECT current_setting('default_transaction_isolation')")
            .fetch_one(pool)
            .await
            .map_err(|error| Refusal::new(Check::DatabaseIsolation, statement_error(&error)))?;
    if isolation != READ_COMMITTED {
        return Err(Refusal::new(
            Check::DatabaseIsolation,
            format!("{role} starts transactions at {isolation}, not {READ_COMMITTED}"),
        ));
    }
    Ok(())
}

/// The database's migration history holds exactly the migrations this binary was built with,
/// each applied in full. The engine never migrates on its own.
pub async fn schema(worker: &PgPool) -> Result<(), Refusal> {
    let applied: Vec<(i64, Vec<u8>, bool)> =
        sqlx::query_as("SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(worker)
            .await
            .map_err(|error| {
                Refusal::new(
                    Check::Schema,
                    format!(
                        "the migration history cannot be read ({}); run `honist migrate`",
                        statement_error(&error)
                    ),
                )
            })?;
    let built: Vec<(i64, Vec<u8>, bool)> = MIGRATOR
        .iter()
        .filter(|migration| migration.migration_type.is_up_migration())
        .map(|migration| (migration.version, migration.checksum.to_vec(), true))
        .collect();
    if applied != built {
        let versions = |migrations: &[(i64, Vec<u8>, bool)]| {
            migrations
                .iter()
                .map(|(version, _, success)| {
                    if *success {
                        version.to_string()
                    } else {
                        format!("{version} (failed)")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(Refusal::new(
            Check::Schema,
            format!(
                "the database holds migrations [{}] and this binary was built with [{}], or a \
                 migration of the same version with other contents; run the `honist migrate` of \
                 this release",
                versions(&applied),
                versions(&built)
            ),
        ));
    }
    Ok(())
}

/// The chain's token rows are exactly the one row the engine's code fixes, and both providers
/// read that decimal count from the token contract.
pub async fn token(
    worker: &PgPool,
    providers: &Providers,
    known: KnownToken,
) -> Result<(), Refusal> {
    let rows: Vec<(Db<Address>, i16)> =
        sqlx::query_as("SELECT address, decimals FROM tokens WHERE chain_id = $1 ORDER BY id")
            .bind(Db(known.chain))
            .fetch_all(worker)
            .await
            .map_err(|error| Refusal::new(Check::Token, statement_error(&error)))?;
    let rows: Vec<(Address, i16)> = rows
        .into_iter()
        .map(|(address, n)| (address.0, n))
        .collect();
    if rows != [(known.address, i16::from(known.decimals))] {
        let listed = rows
            .iter()
            .map(|(address, decimals)| format!("{address} with {decimals} decimals"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Refusal::new(
            Check::Token,
            format!(
                "the token rows of chain {} are [{listed}], and the engine's code fixes only {} \
                 with {} decimals",
                known.chain.get(),
                known.address,
                known.decimals
            ),
        ));
    }
    let decimals = providers
        .decimals(known.address)
        .await
        .map_err(|failed| Refusal::new(Check::TokenDecimals, failed))?;
    differs(Check::TokenDecimals, decimals, known.decimals, "decimals()")
}

/// Fails when a provider's answer is not `expected`, naming the provider.
fn differs<T: PartialEq + fmt::Display>(
    check: Check,
    answers: Both<T>,
    expected: T,
    read: &str,
) -> Result<(), Refusal> {
    for (provider, answer) in answers.named() {
        if answer != expected {
            return Err(Refusal::new(
                check,
                format!("the {provider} provider's {read} is {answer}, and {expected} is expected"),
            ));
        }
    }
    Ok(())
}

/// A checkout contract row that passed its checks when it was added.
#[derive(Clone, Copy, Debug)]
pub struct ContractRow {
    pub id: i64,
    pub deployment: CheckoutDeployment,
    pub code_hash: B256,
    /// Not retired: the row new orders are signed for.
    pub in_use: bool,
}

type ContractRowColumns = (i64, Db<Address>, Db<Address>, Db<B256>, bool);

/// The code hash of this release's checkout contract for `row`'s chain, address, and signer,
/// once `row` stores that same hash: a row whose stored hash differs, as only the database's
/// owner could have written it, is refused before any other use of the row.
pub fn stored_code_hash(row: &ContractRow) -> Result<B256, Refusal> {
    let expected = row
        .deployment
        .expected_code_hash()
        .map_err(|error| Refusal::new(Check::CheckoutContract, error))?;
    if row.code_hash != expected {
        return Err(Refusal::new(
            Check::CheckoutContract,
            format!(
                "the row of {} stores the code hash {}, and the code of this release's checkout \
                 contract there has {expected}",
                row.deployment.contract, row.code_hash
            ),
        ));
    }
    Ok(expected)
}

/// The chain's row in use, or, when none is, the row most recently retired: the newest row that
/// passed its checks.
pub async fn newest_verified_row(
    worker: &PgPool,
    chain: ChainId,
) -> Result<Option<ContractRow>, Refusal> {
    let row: Option<ContractRowColumns> = sqlx::query_as(
        "SELECT id, address, signer, code_hash, retired_at IS NULL FROM checkout_contracts \
         WHERE chain_id = $1 AND verified_at IS NOT NULL \
         ORDER BY retired_at DESC NULLS FIRST, id DESC LIMIT 1",
    )
    .bind(Db(chain))
    .fetch_optional(worker)
    .await
    .map_err(|error| Refusal::new(Check::CheckoutContract, statement_error(&error)))?;
    Ok(
        row.map(|(id, address, signer, code_hash, in_use)| ContractRow {
            id,
            deployment: CheckoutDeployment {
                chain_id: chain,
                contract: address.0,
                signer: signer.0,
            },
            code_hash: code_hash.0,
            in_use,
        }),
    )
}

/// What the chain says of a checkout contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnChain {
    /// Both providers read `retired()` as true.
    Retired,
    /// Not retired, and its signing address, its digest of the probe, its receiver check
    /// lifetime, its digest of the probe receiver check, and its code hash are the expected ones
    /// through both providers.
    Matches,
}

/// The probe order of `hashOrderTerms`, paid in `token`.
fn probe(token: Address) -> Result<OrderTerms, Refusal> {
    let invalid = |error: &dyn fmt::Display| {
        Refusal::new(
            Check::ContractTermsDigest,
            format!("the probe order: {error}"),
        )
    };
    Ok(OrderTerms {
        order_id: OrderId::from_uuid(Uuid::from_u128(PROBE_ORDER_ID)),
        token: TokenAddress::new(token).map_err(|e| invalid(&e))?,
        amount: Amount::new(U256::from(PROBE_AMOUNT)).map_err(|e| invalid(&e))?,
        receiver: WalletAddress::new(PROBE_RECEIVER).map_err(|e| invalid(&e))?,
        deadline: Deadline::from_unix_seconds(PROBE_DEADLINE),
    })
}

/// The checks of `docs/checkout-contract.md` ("How the engine checks a new checkout contract")
/// through both providers, `retired()` first: a retired contract gets no other check. Otherwise
/// `SIGNER()` must be the deployment's signer, `hashOrderTerms` of the probe must be the engine's
/// own digest of it, `RECEIVER_CHECK_LIFETIME()` must be the engine's
/// `RECEIVER_CHECK_LIFETIME_SECONDS`, `hashReceiverCheck` of the probe receiver check must be the
/// engine's own digest of it, and the code's `keccak256` must be `code_hash`.
pub async fn contract_on_chain(
    providers: &Providers,
    deployment: &CheckoutDeployment,
    code_hash: B256,
    token: Address,
) -> Result<OnChain, Refusal> {
    let contract = deployment.contract;
    let retired = providers
        .retired(contract)
        .await
        .map_err(|failed| Refusal::new(Check::ContractRetired, failed))?;
    match (retired.primary, retired.secondary) {
        (true, true) => return Ok(OnChain::Retired),
        (false, false) => {}
        (primary, secondary) => {
            return Err(Refusal::new(
                Check::ContractRetired,
                format!(
                    "the providers disagree on retired() of {contract}: the {} provider reads \
                     {primary} and the {} provider {secondary}",
                    ProviderName::Primary,
                    ProviderName::Secondary
                ),
            ));
        }
    }
    signer_on_chain(providers, deployment).await?;
    let probe = probe(token)?;
    let digest = providers
        .hash_order_terms(deployment, &probe)
        .await
        .map_err(|failed| Refusal::new(Check::ContractTermsDigest, failed))?;
    differs(
        Check::ContractTermsDigest,
        digest,
        deployment.terms_digest(&probe),
        "hashOrderTerms(probe)",
    )?;
    receiver_check_on_chain(providers, deployment, &probe).await?;
    code_on_chain(providers, contract, code_hash).await?;
    Ok(OnChain::Matches)
}

/// The contract takes a receiver check for `RECEIVER_CHECK_LIFETIME_SECONDS` after its time, as
/// the engine signs it, and digests the probe receiver check of `probe`'s order id and receiver as
/// the engine does, through both providers.
async fn receiver_check_on_chain(
    providers: &Providers,
    deployment: &CheckoutDeployment,
    probe: &OrderTerms,
) -> Result<(), Refusal> {
    let lifetime = providers
        .receiver_check_lifetime(deployment.contract)
        .await
        .map_err(|failed| Refusal::new(Check::ContractReceiverCheckLifetime, failed))?;
    differs(
        Check::ContractReceiverCheckLifetime,
        lifetime,
        RECEIVER_CHECK_LIFETIME_SECONDS,
        "RECEIVER_CHECK_LIFETIME()",
    )?;
    let checked_at = CheckedAt::from_unix_seconds(PROBE_CHECKED_AT);
    let digest = providers
        .hash_receiver_check(deployment, probe, checked_at)
        .await
        .map_err(|failed| Refusal::new(Check::ContractReceiverCheckDigest, failed))?;
    differs(
        Check::ContractReceiverCheckDigest,
        digest,
        deployment.receiver_check_digest(probe, checked_at),
        "hashReceiverCheck(probe)",
    )
}

/// `SIGNER()` of the deployment's contract is the deployment's signer, through both providers.
pub async fn signer_on_chain(
    providers: &Providers,
    deployment: &CheckoutDeployment,
) -> Result<(), Refusal> {
    let signer = providers
        .signer(deployment.contract)
        .await
        .map_err(|failed| Refusal::new(Check::ContractSigner, failed))?;
    differs(Check::ContractSigner, signer, deployment.signer, "SIGNER()")
}

/// A sealed webhook secret as a row holds it: the id of the app it is sealed for, its ciphertext,
/// and its nonce.
type SealedRow = (Db<AppId>, Vec<u8>, Vec<u8>);

/// The webhook key opens every sealed webhook secret the database holds that can still be used:
/// each app's, and each registration page's that is neither used nor expired by the database's
/// clock, whose secret becomes the new app's. A secret that does not open fails every message to
/// its app. The reason names the app and whether its row or its registration page holds the
/// secret, and no key, secret, or page token.
pub async fn webhook_secrets(worker: &PgPool, key: &WebhookSecretKey) -> Result<(), Refusal> {
    let read = |error: sqlx::Error| Refusal::new(Check::WebhookKey, statement_error(&error));
    let apps: Vec<SealedRow> =
        sqlx::query_as("SELECT id, webhook_secret, webhook_secret_nonce FROM apps ORDER BY id")
            .fetch_all(worker)
            .await
            .map_err(read)?;
    let pages: Vec<SealedRow> = sqlx::query_as(
        "SELECT app_id, webhook_secret, webhook_secret_nonce FROM payout_pages \
         WHERE webhook_secret IS NOT NULL AND used_at IS NULL AND expires_at > now() \
         ORDER BY app_id",
    )
    .fetch_all(worker)
    .await
    .map_err(read)?;
    for (holder, rows) in [("app", apps), ("registration page of app", pages)] {
        for (Db(app), ciphertext, nonce) in rows {
            if open_webhook_secret(key, app, &SealedSecret { ciphertext, nonce }).is_err() {
                return Err(Refusal::new(
                    Check::WebhookKey,
                    format!(
                        "the webhook key does not open the webhook secret that the {holder} {} \
                         holds, so every message to that app would fail",
                        app.as_uuid()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// The `keccak256` of the code at `contract` is `code_hash`, through both providers.
pub async fn code_on_chain(
    providers: &Providers,
    contract: Address,
    code_hash: B256,
) -> Result<(), Refusal> {
    let code = providers
        .code_hash(contract)
        .await
        .map_err(|failed| Refusal::new(Check::ContractCodeHash, failed))?;
    differs(
        Check::ContractCodeHash,
        code,
        code_hash,
        "keccak256 of the code",
    )
}

/// `deployed_block` is at or below the newest block of each provider. The chain reader asks a
/// checkout contract for `retired()` only at a safe block at or above its row's deployed block,
/// and a reader with no stored block starts at the lowest deployed block of its chain. Until the
/// chain reaches a deployed block above its newest block, the reader would read no `retired()` of
/// the contract, and on a database with no stored block, it would store no block at all.
pub async fn deployed_block_on_chain(
    providers: &Providers,
    deployed_block: u64,
) -> Result<(), Refusal> {
    let newest = providers
        .block_numbers()
        .await
        .map_err(|failed| Refusal::new(Check::ContractDeployedBlock, failed))?;
    if deployed_block > newest.primary.min(newest.secondary) {
        return Err(Refusal::new(
            Check::ContractDeployedBlock,
            format!(
                "the deployed block {deployed_block} is above the newest block of a provider: the \
                 {} provider reads {} and the {} provider {}",
                ProviderName::Primary,
                newest.primary,
                ProviderName::Secondary,
                newest.secondary
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// The probe's fields hold bytes that differ from each other's, so a contract that reads one
    /// field's bytes in another field's place gives another digest.
    #[test]
    fn no_byte_of_the_probe_repeats_in_any_field() {
        let bytes = [
            &PROBE_ORDER_ID.to_be_bytes()[..],
            &PROBE_AMOUNT.to_be_bytes(),
            PROBE_RECEIVER.as_slice(),
            &PROBE_DEADLINE.to_be_bytes(),
            &PROBE_CHECKED_AT.to_be_bytes(),
        ]
        .concat();
        let mut seen = BTreeSet::new();
        for byte in bytes {
            assert!(
                seen.insert(byte),
                "byte {byte:#04x} appears twice in the probe"
            );
        }
    }
}
