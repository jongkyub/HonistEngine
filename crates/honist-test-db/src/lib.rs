//! A fresh database for each test that holds honist-db's roles and migrations, as one made with
//! `CREATE DATABASE` and the whole migration holds them. Each is a copy of a template database,
//! so the migrations run once per Postgres server and set of migrations, not once per test.
//!
//! A template's name holds a digest of `roles.sql` and of every migration it holds, so a changed
//! migration gets a template of its own. The first test process that finds no template builds it
//! under an advisory lock, in a database no test copies, and gives it the template's name only
//! once the migrations are in it and it accepts no session: Postgres copies no database that has
//! a session. A copy clones the template's files where the file system can
//! (`file_copy_method = clone`) and uses `CREATE DATABASE`'s default strategy where it cannot.
//!
//! `CREATE DATABASE ... TEMPLATE` copies no setting made with `ALTER DATABASE ... SET` or
//! `ALTER ROLE ... IN DATABASE ... SET`, no connection limit, and no comment. A build whose
//! migrations set one of them fails, because every copy would lack it.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::{Digest, Sha256};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use uuid::Uuid;

mod compare;
#[cfg(test)]
mod tests;

pub use compare::assert_same_database;

/// honist-db's migrations, the ones `honist_db::migrate` applies.
pub static MIGRATIONS: Migrator = sqlx::migrate!("../honist-db/migrations");

const ROLES_SQL: &str = include_str!("../../honist-db/roles.sql");
const OWNER_ROLE: &str = "honist_owner";
const TEMPLATE_PREFIX: &str = "honist_template_";
/// The first 128 bits of a template's digest, in hex, which keep its name inside Postgres's
/// 63-byte limit.
const DIGEST_HEX_LEN: usize = 32;
/// The database a template is built in. No test copies it, and only the holder of
/// `TEMPLATE_LOCK` uses it, so one that is there when a build starts is from a build that died.
const BUILDING: &str = "honist_template_building";
/// The key of the advisory lock a template build holds, in the database the admin address names.
/// It spells "hontmpl" in ASCII.
const TEMPLATE_LOCK: i64 = 0x0068_6f6e_746d_706c;
/// The SQLSTATEs of a refused clone: `SET file_copy_method = clone` on a Postgres built without a
/// clone call (invalid_parameter_value), and a file system that cannot clone a file, whose errno
/// has no SQLSTATE of its own (internal_error).
const CLONE_REFUSALS: [&str; 2] = ["22023", "XX000"];
/// `pg_database.datconnlimit` of a database that has no connection limit.
const NO_CONNECTION_LIMIT: i32 = -1;

/// Set when Postgres has refused a clone in this process, after which every copy uses
/// `CopyMethod::WalLog`.
static CLONE_REFUSED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyMethod {
    /// `STRATEGY file_copy` with `file_copy_method = clone`: the copy shares the template's
    /// blocks on the disk until either is written.
    Clone,
    /// `STRATEGY wal_log`, `CREATE DATABASE`'s default, which works on every file system.
    WalLog,
}

/// Creates a database owned by `honist_owner` that holds `migrations`, named `prefix` and a fresh
/// id, and returns its name. `admin` is a superuser's address on the server.
pub async fn migrated_database(
    admin: &PgConnectOptions,
    prefix: &str,
    migrations: &Migrator,
) -> String {
    let mut conn = connect(admin).await;
    let template = template(&mut conn, admin, ROLES_SQL, migrations).await;
    let name = new_name(prefix);
    copy_by_best_method(&CLONE_REFUSED, |method| {
        create_copy(admin, &template, &name, method)
    })
    .await
    .unwrap_or_else(|e| panic!("CREATE DATABASE {name} ... TEMPLATE {template}: {e}"));
    copy_grants(&mut conn, &template, &name).await;
    conn.close().await.expect("close");
    name
}

/// Creates an empty database owned by `honist_owner`, named `prefix` and a fresh id, after
/// `roles.sql`, for a test that migrates it itself. Returns its name.
pub async fn empty_database(admin: &PgConnectOptions, prefix: &str) -> String {
    let mut conn = connect(admin).await;
    run_roles_sql(&mut conn, ROLES_SQL).await;
    let name = new_name(prefix);
    execute(
        &mut conn,
        format!("CREATE DATABASE {name} OWNER {OWNER_ROLE}"),
    )
    .await;
    conn.close().await.expect("close");
    name
}

async fn connect(admin: &PgConnectOptions) -> PgConnection {
    PgConnection::connect_with(admin)
        .await
        .unwrap_or_else(|e| panic!("no Postgres answers at the test server's address: {e}"))
}

fn new_name(prefix: &str) -> String {
    format!("{prefix}{}", Uuid::now_v7().simple())
}

async fn execute(conn: &mut PgConnection, sql: String) {
    sqlx::query(AssertSqlSafe(sql.clone()))
        .execute(conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn run_roles_sql(conn: &mut PgConnection, roles_sql: &str) {
    sqlx::raw_sql(AssertSqlSafe(roles_sql.to_owned()))
        .execute(conn)
        .await
        .expect("roles.sql");
}

/// The name of the template that holds `roles_sql` and `migrations`, which this builds when the
/// server has none. `roles_sql` runs first, so the roles the migrations grant to are there.
async fn template(
    conn: &mut PgConnection,
    admin: &PgConnectOptions,
    roles_sql: &str,
    migrations: &Migrator,
) -> String {
    run_roles_sql(conn, roles_sql).await;
    let name = template_name(roles_sql, migrations);
    if exists(conn, &name).await {
        return name;
    }
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(TEMPLATE_LOCK)
        .execute(&mut *conn)
        .await
        .expect("lock the template build");
    // Another process may have built it while this one waited for the lock.
    if !exists(conn, &name).await {
        build(conn, admin, migrations, &name).await;
    }
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(TEMPLATE_LOCK)
        .execute(&mut *conn)
        .await
        .expect("unlock the template build");
    name
}

/// `TEMPLATE_PREFIX` and a digest of `roles_sql` and of each migration `migrations` applies, in
/// order: its version, description, SQL, and whether it runs outside a transaction.
fn template_name(roles_sql: &str, migrations: &Migrator) -> String {
    let mut digest = Sha256::new();
    let mut field = |bytes: &[u8]| {
        digest.update(u64::try_from(bytes.len()).expect("length").to_le_bytes());
        digest.update(bytes);
    };
    field(roles_sql.as_bytes());
    for migration in migrations
        .iter()
        .filter(|m| m.migration_type.is_up_migration())
    {
        field(&migration.version.to_le_bytes());
        field(migration.description.as_bytes());
        field(migration.sql.as_str().as_bytes());
        field(&[u8::from(migration.no_tx)]);
    }
    let mut name = TEMPLATE_PREFIX.to_owned();
    for byte in digest.finalize() {
        write!(name, "{byte:02x}").expect("write to a String");
    }
    name.truncate(TEMPLATE_PREFIX.len() + DIGEST_HEX_LEN);
    name
}

async fn exists(conn: &mut PgConnection, database: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_database WHERE datname = $1)")
        .bind(database)
        .fetch_one(conn)
        .await
        .expect("pg_database")
}

/// Builds the template `name` in `BUILDING` and renames it once the migrations are in it and it
/// accepts no session, so no test copies a template that a failed build left half made, and no
/// session on a template makes a copy fail. The caller holds `TEMPLATE_LOCK`.
async fn build(
    conn: &mut PgConnection,
    admin: &PgConnectOptions,
    migrations: &Migrator,
    name: &str,
) {
    execute(
        conn,
        format!("DROP DATABASE IF EXISTS {BUILDING} WITH (FORCE)"),
    )
    .await;
    execute(
        conn,
        format!("CREATE DATABASE {BUILDING} OWNER {OWNER_ROLE}"),
    )
    .await;
    let owner = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(admin.clone().username(OWNER_ROLE).database(BUILDING))
        .await
        .unwrap_or_else(|e| panic!("connect as {OWNER_ROLE}: {e}"));
    migrations.run(&owner).await.expect("migrate");
    // Postgres copies no database that has a session, so the owner's session ends here, and the
    // database accepts no other.
    owner.close().await;
    refuse_what_a_copy_would_lose(conn, BUILDING).await;
    execute(
        conn,
        format!("ALTER DATABASE {BUILDING} ALLOW_CONNECTIONS false"),
    )
    .await;
    execute(conn, format!("ALTER DATABASE {BUILDING} RENAME TO {name}")).await;
}

/// Fails when the migrations set something on `database` itself that `CREATE DATABASE ...
/// TEMPLATE` does not copy: a setting made with `ALTER DATABASE ... SET` or `ALTER ROLE ... IN
/// DATABASE ... SET`, a connection limit, or a comment. Every copy would lack it, so the tests
/// would run on a database the migrations never make.
async fn refuse_what_a_copy_would_lose(conn: &mut PgConnection, database: &str) {
    let (settings, limit, comment): (Vec<String>, i32, Option<String>) = sqlx::query_as(
        "SELECT ARRAY(SELECT CASE s.setrole WHEN 0 THEN 'every role' \
                     ELSE s.setrole::regrole::text END || ': ' || array_to_string(s.setconfig, ', ') \
                 FROM pg_db_role_setting s WHERE s.setdatabase = d.oid ORDER BY 1), \
             d.datconnlimit, shobj_description(d.oid, 'pg_database') \
         FROM pg_database d WHERE d.datname = $1",
    )
    .bind(database)
    .fetch_one(&mut *conn)
    .await
    .expect("pg_database");
    let mut found: Vec<String> = settings
        .into_iter()
        .map(|setting| format!("the setting for {setting}"))
        .collect();
    if limit != NO_CONNECTION_LIMIT {
        found.push(format!("the connection limit {limit}"));
    }
    if let Some(comment) = comment {
        found.push(format!("the comment {comment:?}"));
    }
    assert!(
        found.is_empty(),
        "the migrations set {} on the database itself, which CREATE DATABASE ... TEMPLATE does \
         not copy: a copy of the template would lose it, so no template is named",
        found.join(", ")
    );
}

/// Makes a copy with `copy`: a clone, or a wal_log copy once `clone_refused` is set. When
/// Postgres refuses the clone, this sets `clone_refused` and makes the copy with wal_log. Any
/// other error is returned.
async fn copy_by_best_method<F: Future<Output = Result<(), sqlx::Error>>>(
    clone_refused: &AtomicBool,
    mut copy: impl FnMut(CopyMethod) -> F,
) -> Result<(), sqlx::Error> {
    if !clone_refused.load(Ordering::Relaxed) {
        match copy(CopyMethod::Clone).await {
            Err(e) if refuses_clone(&e) => clone_refused.store(true, Ordering::Relaxed),
            done => return done,
        }
    }
    copy(CopyMethod::WalLog).await
}

/// Creates `name`, owned by `honist_owner`, as a copy of `template` made with `method`, in a
/// session of its own.
async fn create_copy(
    admin: &PgConnectOptions,
    template: &str,
    name: &str,
    method: CopyMethod,
) -> Result<(), sqlx::Error> {
    let mut conn = connect(admin).await;
    let strategy = match method {
        CopyMethod::Clone => {
            sqlx::query("SET file_copy_method = clone")
                .execute(&mut conn)
                .await?;
            "file_copy"
        }
        CopyMethod::WalLog => "wal_log",
    };
    sqlx::query(AssertSqlSafe(format!(
        "CREATE DATABASE {name} OWNER {OWNER_ROLE} TEMPLATE {template} STRATEGY {strategy}"
    )))
    .execute(&mut conn)
    .await?;
    conn.close().await
}

fn refuses_clone(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|e| e.code())
        .is_some_and(|code| CLONE_REFUSALS.contains(&code.as_ref()))
}

/// Gives `database` the database-level grants of `template`, which `CREATE DATABASE` does not
/// copy (the migrations revoke TEMPORARY from PUBLIC). A superuser's GRANT and REVOKE act as the
/// database's owner, the grantor of each grant the migrations make. A template whose grants were
/// never changed keeps the default, and so does its copy.
async fn copy_grants(conn: &mut PgConnection, template: &str, database: &str) {
    let changed: bool =
        sqlx::query_scalar("SELECT datacl IS NOT NULL FROM pg_database WHERE datname = $1")
            .bind(template)
            .fetch_one(&mut *conn)
            .await
            .expect("pg_database");
    if !changed {
        return;
    }
    let grants: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT CASE a.grantee WHEN 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(a.grantee)) END, \
             a.privilege_type, a.is_grantable \
         FROM pg_database d CROSS JOIN LATERAL aclexplode(d.datacl) a WHERE d.datname = $1",
    )
    .bind(template)
    .fetch_all(&mut *conn)
    .await
    .expect("the template's grants");
    let mut sql = format!("REVOKE ALL ON DATABASE {database} FROM PUBLIC, {OWNER_ROLE};\n");
    for (grantee, privilege, grantable) in grants {
        let option = if grantable { " WITH GRANT OPTION" } else { "" };
        writeln!(
            sql,
            "GRANT {privilege} ON DATABASE {database} TO {grantee}{option};"
        )
        .expect("write to a String");
    }
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(conn)
        .await
        .expect("copy the database's grants");
}
