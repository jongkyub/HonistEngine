//! What a test compares of two databases on one server: everything a migration can set in a
//! database, read from `pg_dump` and from the server's catalogs.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::process::Command;

use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

#[cfg(test)]
mod tests;

/// The key of the `\restrict` line pg_dump writes, fixed so that two dumps can be compared:
/// pg_dump picks a random key otherwise.
const RESTRICT_KEY: &str = "honisttestdb";
/// What stands for a database's own name in what `Snapshot` reads of it.
const OWN_NAME: &str = "the_database";
/// The first OID Postgres gives an object that is not built in (`FirstNormalObjectId`).
const FIRST_NORMAL_OID: i64 = 16_384;

/// What a test sees of a database's definition, with the database's own name replaced.
#[derive(Debug)]
struct Snapshot {
    /// `pg_dump --schema-only --create`: each object with its owner and grants, and the
    /// database's own owner, settings, and grants.
    dump: Vec<String>,
    /// The migration history, without the time each migration was applied at and took. Empty
    /// when the database has no `_sqlx_migrations`.
    history: Vec<(i64, String, bool, Vec<u8>)>,
    /// (object, owner) of each object with an owner, in every catalog that has one.
    owners: Vec<(String, String)>,
    /// (object, grantor, grantee, privilege, grantable) of each grant in every catalog that has
    /// them, the database's own included.
    grants: Vec<(String, String, String, String, bool)>,
    /// (kind, role, object, privilege, held) of each privilege PUBLIC and each role of
    /// `roles.sql` can hold on each object, as `has_*_privilege` answers.
    rights: Vec<(String, String, String, String, bool)>,
    /// What the database itself holds that `CREATE DATABASE ... TEMPLATE` does not copy: each
    /// setting made with `ALTER DATABASE ... SET` or `ALTER ROLE ... IN DATABASE ... SET`, its
    /// connection limit, and its comment.
    database: Vec<(String, String)>,
}

const OWNERS_SQL: &str = "
SELECT pg_describe_object(classid, objid, 0), owner::regrole::text FROM (
    SELECT 'pg_database'::regclass AS classid, oid AS objid, datdba AS owner
        FROM pg_database WHERE datname = current_database()
    UNION ALL SELECT 'pg_namespace'::regclass, oid, nspowner FROM pg_namespace
    UNION ALL SELECT 'pg_class'::regclass, oid, relowner FROM pg_class
        WHERE relnamespace <> 'pg_toast'::regnamespace
    UNION ALL SELECT 'pg_proc'::regclass, oid, proowner FROM pg_proc
    UNION ALL SELECT 'pg_type'::regclass, oid, typowner FROM pg_type
    UNION ALL SELECT 'pg_operator'::regclass, oid, oprowner FROM pg_operator
    UNION ALL SELECT 'pg_collation'::regclass, oid, collowner FROM pg_collation
    UNION ALL SELECT 'pg_conversion'::regclass, oid, conowner FROM pg_conversion
    UNION ALL SELECT 'pg_opclass'::regclass, oid, opcowner FROM pg_opclass
    UNION ALL SELECT 'pg_opfamily'::regclass, oid, opfowner FROM pg_opfamily
    UNION ALL SELECT 'pg_ts_config'::regclass, oid, cfgowner FROM pg_ts_config
    UNION ALL SELECT 'pg_ts_dict'::regclass, oid, dictowner FROM pg_ts_dict
    UNION ALL SELECT 'pg_extension'::regclass, oid, extowner FROM pg_extension
    UNION ALL SELECT 'pg_statistic_ext'::regclass, oid, stxowner FROM pg_statistic_ext
    UNION ALL SELECT 'pg_event_trigger'::regclass, oid, evtowner FROM pg_event_trigger
    UNION ALL SELECT 'pg_publication'::regclass, oid, pubowner FROM pg_publication
    UNION ALL SELECT 'pg_foreign_data_wrapper'::regclass, oid, fdwowner FROM pg_foreign_data_wrapper
    UNION ALL SELECT 'pg_foreign_server'::regclass, oid, srvowner FROM pg_foreign_server
    UNION ALL SELECT 'pg_largeobject_metadata'::regclass, oid, lomowner FROM pg_largeobject_metadata
) o
WHERE objid::bigint >= $1 OR classid IN ('pg_database'::regclass, 'pg_namespace'::regclass)
ORDER BY 1, 2";

const GRANTS_SQL: &str = "
SELECT pg_describe_object(classid, objid, objsubid), a.grantor::regrole::text,
    CASE a.grantee WHEN 0 THEN 'PUBLIC' ELSE a.grantee::regrole::text END,
    a.privilege_type, a.is_grantable
FROM (
    SELECT 'pg_database'::regclass AS classid, oid AS objid, 0 AS objsubid, datacl AS acl
        FROM pg_database WHERE datname = current_database()
    UNION ALL SELECT 'pg_namespace'::regclass, oid, 0, nspacl FROM pg_namespace
    UNION ALL SELECT 'pg_class'::regclass, oid, 0, relacl FROM pg_class
    UNION ALL SELECT 'pg_class'::regclass, attrelid, attnum, attacl FROM pg_attribute
    UNION ALL SELECT 'pg_proc'::regclass, oid, 0, proacl FROM pg_proc
    UNION ALL SELECT 'pg_type'::regclass, oid, 0, typacl FROM pg_type
    UNION ALL SELECT 'pg_default_acl'::regclass, oid, 0, defaclacl FROM pg_default_acl
    UNION ALL SELECT 'pg_largeobject_metadata'::regclass, oid, 0, lomacl FROM pg_largeobject_metadata
    UNION ALL SELECT 'pg_foreign_data_wrapper'::regclass, oid, 0, fdwacl FROM pg_foreign_data_wrapper
    UNION ALL SELECT 'pg_foreign_server'::regclass, oid, 0, srvacl FROM pg_foreign_server
) o CROSS JOIN LATERAL aclexplode(o.acl) a
ORDER BY 1, 2, 3, 4, 5";

/// Each privilege of each object outside the built-in schemas, for PUBLIC and each role of
/// `roles.sql`.
const RIGHTS_SQL: &str = "
WITH holders(role) AS (VALUES ('public'), ('honist_owner'), ('honist_http'), ('honist_worker')),
own_classes AS (
    SELECT oid, relkind FROM pg_class
    WHERE relnamespace NOT IN ('pg_catalog'::regnamespace, 'information_schema'::regnamespace,
                               'pg_toast'::regnamespace)
)
SELECT 'table', h.role, c.oid::regclass::text, p.privilege,
    has_table_privilege(h.role, c.oid, p.privilege)
FROM holders h, own_classes c,
    unnest(ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE', 'TRUNCATE', 'REFERENCES', 'TRIGGER',
                 'MAINTAIN']) p(privilege)
WHERE c.relkind IN ('r', 'v', 'm', 'p', 'f')
UNION ALL
SELECT 'sequence', h.role, c.oid::regclass::text, p.privilege,
    has_sequence_privilege(h.role, c.oid, p.privilege)
FROM holders h, own_classes c, unnest(ARRAY['USAGE', 'SELECT', 'UPDATE']) p(privilege)
WHERE c.relkind = 'S'
UNION ALL
SELECT 'column', h.role, a.attrelid::regclass::text || '.' || quote_ident(a.attname), p.privilege,
    has_column_privilege(h.role, a.attrelid, a.attnum, p.privilege)
FROM holders h, own_classes c JOIN pg_attribute a ON a.attrelid = c.oid,
    unnest(ARRAY['SELECT', 'INSERT', 'UPDATE', 'REFERENCES']) p(privilege)
WHERE c.relkind IN ('r', 'v', 'm', 'p', 'f') AND a.attnum > 0 AND NOT a.attisdropped
UNION ALL
SELECT 'function', h.role, f.oid::regprocedure::text, 'EXECUTE',
    has_function_privilege(h.role, f.oid, 'EXECUTE')
FROM holders h, pg_proc f
WHERE f.pronamespace NOT IN ('pg_catalog'::regnamespace, 'information_schema'::regnamespace)
UNION ALL
SELECT 'type', h.role, t.oid::regtype::text, 'USAGE', has_type_privilege(h.role, t.oid, 'USAGE')
FROM holders h, pg_type t
WHERE t.typnamespace NOT IN ('pg_catalog'::regnamespace, 'information_schema'::regnamespace,
                             'pg_toast'::regnamespace)
UNION ALL
SELECT 'schema', h.role, n.nspname, p.privilege, has_schema_privilege(h.role, n.oid, p.privilege)
FROM holders h, pg_namespace n, unnest(ARRAY['CREATE', 'USAGE']) p(privilege)
WHERE n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
UNION ALL
SELECT 'database', h.role, current_database(), p.privilege,
    has_database_privilege(h.role, current_database(), p.privilege)
FROM holders h, unnest(ARRAY['CREATE', 'CONNECT', 'TEMPORARY']) p(privilege)
ORDER BY 1, 2, 3, 4";

const DATABASE_SQL: &str = "
SELECT 'setting for ' || CASE s.setrole WHEN 0 THEN 'every role' ELSE s.setrole::regrole::text END,
    unnest(s.setconfig)
FROM pg_db_role_setting s JOIN pg_database d ON d.oid = s.setdatabase
WHERE d.datname = current_database()
UNION ALL
SELECT 'connection limit', datconnlimit::text FROM pg_database WHERE datname = current_database()
UNION ALL
SELECT 'comment', coalesce(shobj_description(oid, 'pg_database'), 'none')
FROM pg_database WHERE datname = current_database()
ORDER BY 1, 2";

/// Fails with what only one database holds when `expected` and `actual` differ in anything a
/// migration can set: the schema with each object's owner and grants, the migration history,
/// the rights of PUBLIC and of each role of `roles.sql`, and what is set on the database itself.
/// `admin` is a superuser's address on the server that holds both, and pg_dump of PostgreSQL 18
/// must be on PATH.
pub async fn assert_same_database(admin: &PgConnectOptions, expected: &str, actual: &str) {
    let want = snapshot(admin, expected).await;
    let got = snapshot(admin, actual).await;
    let differ = |what: &str| format!("{what} differ between {expected} and {actual}");
    assert_same(
        &differ("pg_dump lines"),
        expected,
        actual,
        &want.dump,
        &got.dump,
    );
    assert_same(
        &differ("migration rows"),
        expected,
        actual,
        &want.history,
        &got.history,
    );
    assert_same(
        &differ("owners"),
        expected,
        actual,
        &want.owners,
        &got.owners,
    );
    assert_same(
        &differ("grants"),
        expected,
        actual,
        &want.grants,
        &got.grants,
    );
    assert_same(
        &differ("rights"),
        expected,
        actual,
        &want.rights,
        &got.rights,
    );
    assert_same(
        &differ("the database's own settings"),
        expected,
        actual,
        &want.database,
        &got.database,
    );
}

/// Fails with the rows only one side holds, when `expected` and `actual` differ.
fn assert_same<T: Debug + Ord>(
    what: &str,
    expected_name: &str,
    actual_name: &str,
    expected: &[T],
    actual: &[T],
) {
    if expected == actual {
        return;
    }
    let expected_set: BTreeSet<&T> = expected.iter().collect();
    let actual_set: BTreeSet<&T> = actual.iter().collect();
    panic!(
        "{what} (two empty lists below: the same rows in another order)\n\
         only in {expected_name}: {:#?}\nonly in {actual_name}: {:#?}",
        expected_set.difference(&actual_set).collect::<Vec<_>>(),
        actual_set.difference(&expected_set).collect::<Vec<_>>(),
    );
}

async fn snapshot(admin: &PgConnectOptions, database: &str) -> Snapshot {
    let own = |text: String| text.replace(database, OWN_NAME);
    let host = admin.get_socket().map_or_else(
        || admin.get_host().to_owned(),
        |dir| dir.display().to_string(),
    );
    let output = Command::new("pg_dump")
        .args(["--schema-only", "--create"])
        .arg(format!("--restrict-key={RESTRICT_KEY}"))
        .arg(format!("--host={host}"))
        .arg(format!("--port={}", admin.get_port()))
        .arg(format!("--username={}", admin.get_username()))
        .arg(format!("--dbname={database}"))
        .output()
        .expect("run pg_dump (PostgreSQL 18 on PATH)");
    assert!(
        output.status.success(),
        "pg_dump: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dump = own(String::from_utf8(output.stdout).expect("UTF-8 dump"))
        .lines()
        .map(str::to_owned)
        .collect();

    let superuser = superuser_pool(admin, database).await;
    let has_history: bool =
        sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")
            .fetch_one(&superuser)
            .await
            .expect("to_regclass");
    let history = if has_history {
        sqlx::query_as(
            "SELECT version, description, success, checksum FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(&superuser)
        .await
        .expect("_sqlx_migrations")
    } else {
        Vec::new()
    };
    let owners: Vec<(String, String)> = sqlx::query_as(OWNERS_SQL)
        .bind(FIRST_NORMAL_OID)
        .fetch_all(&superuser)
        .await
        .expect("owners");
    let grants: Vec<(String, String, String, String, bool)> = sqlx::query_as(GRANTS_SQL)
        .fetch_all(&superuser)
        .await
        .expect("grants");
    let rights: Vec<(String, String, String, String, bool)> = sqlx::query_as(RIGHTS_SQL)
        .fetch_all(&superuser)
        .await
        .expect("rights");
    let settings: Vec<(String, String)> = sqlx::query_as(DATABASE_SQL)
        .fetch_all(&superuser)
        .await
        .expect("the database's own settings");
    superuser.close().await;
    Snapshot {
        dump,
        history,
        owners: owners
            .into_iter()
            .map(|(object, owner)| (own(object), owner))
            .collect(),
        grants: grants
            .into_iter()
            .map(|(object, grantor, grantee, privilege, grantable)| {
                (own(object), grantor, grantee, privilege, grantable)
            })
            .collect(),
        rights: rights
            .into_iter()
            .map(|(kind, role, object, privilege, held)| (kind, role, own(object), privilege, held))
            .collect(),
        database: settings,
    }
}

async fn superuser_pool(admin: &PgConnectOptions, database: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(admin.clone().database(database))
        .await
        .unwrap_or_else(|e| panic!("connect to {database} as the superuser: {e}"))
}
