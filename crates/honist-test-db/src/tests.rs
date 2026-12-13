//! Tests against the throwaway Postgres 18 of `just db-up`, whose superuser address the justfile
//! exports as HONIST_TEST_DATABASE_URL.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::env;
use std::path::{Path, PathBuf};

use sqlx::migrate::{Migration, MigrationType};
use sqlx::{PgPool, SqlSafeStr};

use super::*;

const DATABASE_URL_VAR: &str = "HONIST_TEST_DATABASE_URL";
const DATABASE_PREFIX: &str = "honist_test_db_test_";
const MARKER_MIGRATION: &str = "0001_marker.sql";
/// Migration sets whose template names a test compares. A name of 16 bits of digest would give
/// 4096 sets about 128 pairs that share a name (4096 * 4095 / 2 / 65536). The 128 bits a name
/// holds give them a chance of about 2^-105 of one such pair.
const NAMED_SETS: usize = 4096;
/// Postgres keeps the first 63 bytes of a longer name (NAMEDATALEN - 1).
const MAX_IDENTIFIER_BYTES: usize = 63;
/// The SQLSTATEs with which Postgres refuses a clone: `SET file_copy_method = clone` on a server
/// built without a clone call (invalid_parameter_value), and a file system that cannot clone a
/// file (internal_error).
const REFUSALS: [&str; 2] = ["22023", "XX000"];
/// An error of `CREATE DATABASE` that is no refusal of a clone.
const DUPLICATE_DATABASE: &str = "42P04";
/// object_not_in_prerequisite_state, the error of a connection to a database that accepts none.
const NOT_ACCEPTING_CONNECTIONS: &str = "55000";

pub(crate) fn admin() -> PgConnectOptions {
    env::var(DATABASE_URL_VAR)
        .unwrap_or_else(|_| {
            panic!("{DATABASE_URL_VAR} is not set: run `just check-rust`, or `just db-up` and export it")
        })
        .parse()
        .expect(DATABASE_URL_VAR)
}

async fn pool(admin: &PgConnectOptions, database: &str, role: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(admin.clone().username(role).database(database))
        .await
        .unwrap_or_else(|e| panic!("connect as {role}: {e}"))
}

pub(crate) async fn drop_database(admin: &PgConnectOptions, database: &str) {
    let mut conn = connect(admin).await;
    execute(&mut conn, format!("DROP DATABASE {database} WITH (FORCE)")).await;
}

/// The SQLSTATE of an error the test expects.
fn sqlstate<T: std::fmt::Debug>(result: Result<T, sqlx::Error>) -> String {
    match result {
        Ok(value) => panic!("expected an error, got {value:?}"),
        Err(e) => match e.as_database_error().and_then(|db| db.code()) {
            Some(code) => code.into_owned(),
            None => panic!("expected a database error, got {e}"),
        },
    }
}

/// A database made the ordinary way: `CREATE DATABASE`, then `migrations` run as its owner.
async fn migrated_the_ordinary_way(admin: &PgConnectOptions, migrations: &Migrator) -> String {
    let database = empty_database(admin, DATABASE_PREFIX).await;
    let owner = pool(admin, &database, OWNER_ROLE).await;
    migrations.run(&owner).await.expect("migrate");
    owner.close().await;
    database
}

#[tokio::test]
async fn a_copy_and_a_fallback_copy_hold_what_a_migrated_database_holds() {
    let admin = admin();
    let migrated = empty_database(&admin, DATABASE_PREFIX).await;
    let owner = pool(&admin, &migrated, OWNER_ROLE).await;
    honist_db::migrate(&owner).await.expect("migrate");
    let tables: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_class WHERE relnamespace = 'public'::regnamespace AND relkind = 'r'",
    )
    .fetch_one(&owner)
    .await
    .expect("pg_class");
    assert!(tables > 1, "the migrated database holds {tables} tables");
    owner.close().await;
    let copy = migrated_database(&admin, DATABASE_PREFIX, &MIGRATIONS).await;
    // What `migrated_database` does once Postgres has refused a clone.
    let fallback = new_name(DATABASE_PREFIX);
    let mut conn = connect(&admin).await;
    let template = template(&mut conn, &admin, ROLES_SQL, &MIGRATIONS).await;
    create_copy(&admin, &template, &fallback, CopyMethod::WalLog)
        .await
        .expect("CREATE DATABASE ... STRATEGY wal_log");
    copy_grants(&mut conn, &template, &fallback).await;

    for database in [&copy, &fallback] {
        assert_same_database(&admin, &migrated, database).await;
    }
    for database in [&migrated, &copy, &fallback] {
        drop_database(&admin, database).await;
    }
}

/// A folder of its own under the system's temporary folder that holds `files`, each the file name
/// and the SQL of a migration.
fn migrations_folder(files: &[(&str, &str)]) -> PathBuf {
    let dir = env::temp_dir().join(format!("honist-test-db-{}", Uuid::now_v7().simple()));
    std::fs::create_dir(&dir).expect("create the migrations folder");
    for (file, sql) in files {
        std::fs::write(dir.join(file), sql).expect("write the migration");
    }
    dir
}

/// A folder with one migration, which creates the table `marker` and inserts `value`.
fn marker_migrations(value: &str) -> PathBuf {
    migrations_folder(&[(
        MARKER_MIGRATION,
        &format!("CREATE TABLE marker (value text);\nINSERT INTO marker VALUES ('{value}');\n"),
    )])
}

async fn marker(admin: &PgConnectOptions, database: &str) -> String {
    let owner = pool(admin, database, OWNER_ROLE).await;
    let value = sqlx::query_scalar("SELECT value FROM marker")
        .fetch_one(&owner)
        .await
        .expect("marker");
    owner.close().await;
    value
}

async fn migrator(dir: &Path) -> Migrator {
    Migrator::new(dir).await.expect("read the migrations")
}

/// Migrations held in memory: (version, description, SQL, runs outside a transaction).
fn in_memory(migrations: &[(i64, &str, &str, bool)]) -> Migrator {
    Migrator::with_migrations(
        migrations
            .iter()
            .map(|&(version, description, sql, no_tx)| {
                Migration::new(
                    version,
                    Cow::Owned(description.to_owned()),
                    MigrationType::Simple,
                    AssertSqlSafe(sql.to_owned()).into_sql_str(),
                    no_tx,
                )
            })
            .collect(),
    )
}

#[tokio::test]
async fn a_changed_migration_gets_a_template_of_its_own() {
    let admin = admin();
    let one = marker_migrations("one");
    let two = marker_migrations("two");
    for (dir, value) in [(&one, "one"), (&two, "two"), (&one, "one")] {
        let database = migrated_database(&admin, DATABASE_PREFIX, &migrator(dir).await).await;
        assert_eq!(marker(&admin, &database).await, value);
        drop_database(&admin, &database).await;
    }
    for dir in [one, two] {
        std::fs::remove_dir_all(dir).expect("remove the migrations folder");
    }
}

#[test]
fn a_change_to_the_roles_file_or_to_any_migration_changes_the_template_name() {
    const FIRST: &str = "CREATE TABLE first (value text);";
    const SECOND: &str = "CREATE TABLE second (value text);";
    let name = template_name(
        ROLES_SQL,
        &in_memory(&[(1, "first", FIRST, false), (2, "second", SECOND, false)]),
    );
    let changed_roles = format!("{ROLES_SQL}\n-- changed\n");
    for (change, roles, migrations) in [
        (
            "roles.sql",
            changed_roles.as_str(),
            [(1, "first", FIRST, false), (2, "second", SECOND, false)],
        ),
        (
            "a migration's SQL",
            ROLES_SQL,
            [
                (1, "first", FIRST, false),
                (2, "second", "CREATE TABLE second (value integer);", false),
            ],
        ),
        (
            "a migration's description",
            ROLES_SQL,
            [(1, "first", FIRST, false), (2, "other", SECOND, false)],
        ),
        (
            "a migration's version",
            ROLES_SQL,
            [(1, "first", FIRST, false), (3, "second", SECOND, false)],
        ),
        (
            "the order of the migrations",
            ROLES_SQL,
            [(1, "second", SECOND, false), (2, "first", FIRST, false)],
        ),
        (
            "whether a migration runs outside a transaction",
            ROLES_SQL,
            [(1, "first", FIRST, false), (2, "second", SECOND, true)],
        ),
    ] {
        assert_ne!(
            template_name(roles, &in_memory(&migrations)),
            name,
            "a change to {change} keeps the template's name"
        );
    }
}

#[test]
fn text_moved_between_a_migrations_description_and_its_sql_changes_the_template_name() {
    let one = template_name(ROLES_SQL, &in_memory(&[(1, "ab", "c", false)]));
    let other = template_name(ROLES_SQL, &in_memory(&[(1, "a", "bc", false)]));
    assert_ne!(
        one, other,
        "a character moved from a migration's description to its SQL keeps the template's name"
    );
}

#[test]
fn many_migration_sets_get_as_many_template_names_that_postgres_keeps_whole() {
    let names: BTreeSet<String> = (0..NAMED_SETS)
        .map(|set| {
            template_name(
                ROLES_SQL,
                &in_memory(&[(1, "set", &format!("SELECT {set};"), false)]),
            )
        })
        .collect();
    assert_eq!(
        names.len(),
        NAMED_SETS,
        "{} of {NAMED_SETS} migration sets share a template name with another",
        NAMED_SETS - names.len()
    );
    for name in &names {
        assert!(
            name.len() <= MAX_IDENTIFIER_BYTES,
            "Postgres keeps only the first {MAX_IDENTIFIER_BYTES} bytes of {name}"
        );
    }
}

#[tokio::test]
async fn the_roles_file_runs_before_a_template_is_built() {
    let admin = admin();
    let role = format!("honist_test_db_role_{}", Uuid::now_v7().simple());
    let roles = format!("{ROLES_SQL}\nCREATE ROLE {role};\n");
    let dir = marker_migrations("roles");
    let migrations = migrator(&dir).await;
    let mut conn = connect(&admin).await;
    let name = template(&mut conn, &admin, &roles, &migrations).await;
    let made: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_roles WHERE rolname = $1)")
        .bind(&role)
        .fetch_one(&mut conn)
        .await
        .expect("pg_roles");
    assert!(made, "the roles file did not run: there is no role {role}");
    drop_database(&admin, &name).await;
    execute(&mut conn, format!("DROP ROLE {role}")).await;
    std::fs::remove_dir_all(dir).expect("remove the migrations folder");
}

#[tokio::test]
async fn two_sessions_that_find_no_template_build_one_and_both_get_a_copy() {
    let admin = admin();
    // A value no earlier run used, so the server has no template of these migrations yet.
    let value = Uuid::now_v7().simple().to_string();
    let dir = marker_migrations(&value);
    let migrations = migrator(&dir).await;
    let mut conn = connect(&admin).await;
    let name = template_name(ROLES_SQL, &migrations);
    assert!(!exists(&mut conn, &name).await, "{name} is there already");

    let (first, second) = tokio::join!(
        migrated_database(&admin, DATABASE_PREFIX, &migrations),
        migrated_database(&admin, DATABASE_PREFIX, &migrations),
    );
    assert_ne!(first, second);
    for database in [&first, &second] {
        assert_eq!(marker(&admin, database).await, value);
    }
    assert!(exists(&mut conn, &name).await, "no template {name}");
    for database in [&first, &second, &name] {
        drop_database(&admin, database).await;
    }
    std::fs::remove_dir_all(dir).expect("remove the migrations folder");
}

/// The message of the panic that ended a build, which runs in a task of its own so that the test
/// sees it.
async fn failed_build(admin: &PgConnectOptions, migrations: Migrator) -> String {
    let admin = admin.clone();
    let ended =
        tokio::spawn(async move { migrated_database(&admin, DATABASE_PREFIX, &migrations).await })
            .await;
    let panic = match ended {
        Ok(database) => panic!("the build made the copy {database}"),
        Err(e) => e.into_panic(),
    };
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
        .unwrap_or_default()
}

#[tokio::test]
async fn a_build_whose_migration_fails_names_no_template() {
    let admin = admin();
    let value = Uuid::now_v7().simple();
    let dir = migrations_folder(&[(
        MARKER_MIGRATION,
        &format!(
            "CREATE TABLE marker (value text);\nINSERT INTO marker VALUES ('{value}');\nSELECT 1 / 0;\n"
        ),
    )]);
    let migrations = migrator(&dir).await;
    let name = template_name(ROLES_SQL, &migrations);
    let message = failed_build(&admin, migrations).await;
    assert!(
        message.contains("division by zero"),
        "the build failed for another reason than its migration: {message}"
    );
    let mut conn = connect(&admin).await;
    assert!(
        !exists(&mut conn, &name).await,
        "a build whose migration failed named the template {name}"
    );
    std::fs::remove_dir_all(dir).expect("remove the migrations folder");
}

#[tokio::test]
async fn a_build_whose_migrations_set_what_a_copy_loses_fails_and_names_no_template() {
    let admin = admin();
    for (statement, found) in [
        (
            "ALTER DATABASE %I SET default_transaction_isolation = serializable",
            "the setting for every role: default_transaction_isolation=serializable",
        ),
        (
            "ALTER ROLE honist_owner IN DATABASE %I SET work_mem = ''8MB''",
            "the setting for honist_owner: work_mem=8MB",
        ),
        (
            "ALTER DATABASE %I CONNECTION LIMIT 7",
            "the connection limit 7",
        ),
        (
            "COMMENT ON DATABASE %I IS ''set by a migration''",
            "the comment \"set by a migration\"",
        ),
    ] {
        let dir = migrations_folder(&[(
            MARKER_MIGRATION,
            &format!(
                "-- {}\nCREATE TABLE marker (value text);\n\
                 DO $$ BEGIN EXECUTE format('{statement}', current_database()); END $$;\n",
                Uuid::now_v7().simple()
            ),
        )]);
        let migrations = migrator(&dir).await;
        let name = template_name(ROLES_SQL, &migrations);
        let message = failed_build(&admin, migrations).await;
        assert!(
            message.contains(found) && message.contains("a copy of the template would lose it"),
            "the build of a migration that runs {statement} failed with: {message}"
        );
        let mut conn = connect(&admin).await;
        assert!(
            !exists(&mut conn, &name).await,
            "a build that refused {found} named the template {name}"
        );
        std::fs::remove_dir_all(dir).expect("remove the migrations folder");
    }
}

#[tokio::test]
async fn a_template_accepts_no_session_and_both_copy_methods_copy_it() {
    let admin = admin();
    let value = Uuid::now_v7().simple().to_string();
    let dir = marker_migrations(&value);
    let migrations = migrator(&dir).await;
    let mut conn = connect(&admin).await;
    let template = template(&mut conn, &admin, ROLES_SQL, &migrations).await;
    for role in [admin.get_username(), OWNER_ROLE] {
        let refusal =
            match PgConnection::connect_with(&admin.clone().username(role).database(&template))
                .await
            {
                Ok(_) => panic!("{role} opened a session on the template {template}"),
                Err(e) => sqlstate::<()>(Err(e)),
            };
        assert_eq!(
            refusal, NOT_ACCEPTING_CONNECTIONS,
            "{role}'s session on the template {template}"
        );
    }
    for method in [CopyMethod::Clone, CopyMethod::WalLog] {
        let name = new_name(DATABASE_PREFIX);
        let copy = match create_copy(&admin, &template, &name, method).await {
            Ok(()) => name,
            // A file system that cannot clone a file, or a server built without a clone call:
            // Postgres refuses the clone, and the public path makes the copy another way.
            Err(e) if method == CopyMethod::Clone && e.as_database_error().is_some() => {
                let refusal = sqlstate::<()>(Err(e));
                assert!(
                    REFUSALS.contains(&refusal.as_str()),
                    "a clone of {template} failed with {refusal}, which is no refusal of a clone"
                );
                migrated_database(&admin, DATABASE_PREFIX, &migrations).await
            }
            Err(e) => panic!("a {method:?} copy of {template}: {e}"),
        };
        assert_eq!(marker(&admin, &copy).await, value, "a {method:?} copy");
        drop_database(&admin, &copy).await;
    }
    drop_database(&admin, &template).await;
    std::fs::remove_dir_all(dir).expect("remove the migrations folder");
}

#[tokio::test]
async fn a_build_drops_a_building_database_that_a_dead_build_closed_to_sessions() {
    let admin = admin();
    let value = Uuid::now_v7().simple().to_string();
    let dir = marker_migrations(&value);
    let migrations = migrator(&dir).await;
    let mut conn = connect(&admin).await;
    // The building database below is owned by honist_owner, which roles.sql makes.
    run_roles_sql(&mut conn, ROLES_SQL).await;
    // The lock keeps every other build out until this test's build is done. A session may take
    // an advisory lock it holds again, as `template` does.
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(TEMPLATE_LOCK)
        .execute(&mut conn)
        .await
        .expect("lock the template build");
    // What a build that died after it closed the building database to sessions leaves.
    if !exists(&mut conn, BUILDING).await {
        execute(
            &mut conn,
            format!("CREATE DATABASE {BUILDING} OWNER {OWNER_ROLE}"),
        )
        .await;
    }
    execute(
        &mut conn,
        format!("ALTER DATABASE {BUILDING} ALLOW_CONNECTIONS false"),
    )
    .await;
    let name = template(&mut conn, &admin, ROLES_SQL, &migrations).await;
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(TEMPLATE_LOCK)
        .execute(&mut conn)
        .await
        .expect("unlock the template build");
    let copy = migrated_database(&admin, DATABASE_PREFIX, &migrations).await;
    assert_eq!(marker(&admin, &copy).await, value);
    for database in [&copy, &name] {
        drop_database(&admin, database).await;
    }
    std::fs::remove_dir_all(dir).expect("remove the migrations folder");
}

#[tokio::test]
async fn a_build_drops_a_building_database_that_a_dead_build_left_with_a_session_open() {
    let admin = admin();
    let value = Uuid::now_v7().simple().to_string();
    let dir = marker_migrations(&value);
    let migrations = migrator(&dir).await;
    let mut conn = connect(&admin).await;
    // The building database below is owned by honist_owner, which roles.sql makes.
    run_roles_sql(&mut conn, ROLES_SQL).await;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(TEMPLATE_LOCK)
        .execute(&mut conn)
        .await
        .expect("lock the template build");
    // What a build leaves when its migration session outlives it: a building database with a
    // session open on it.
    if !exists(&mut conn, BUILDING).await {
        execute(
            &mut conn,
            format!("CREATE DATABASE {BUILDING} OWNER {OWNER_ROLE}"),
        )
        .await;
    }
    let mut held = PgConnection::connect_with(&admin.clone().database(BUILDING))
        .await
        .expect("a session on the building database");
    sqlx::query("SELECT 1")
        .execute(&mut held)
        .await
        .expect("the session on the building database works");
    let name = template(&mut conn, &admin, ROLES_SQL, &migrations).await;
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(TEMPLATE_LOCK)
        .execute(&mut conn)
        .await
        .expect("unlock the template build");
    let copy = migrated_database(&admin, DATABASE_PREFIX, &migrations).await;
    assert_eq!(marker(&admin, &copy).await, value);
    for database in [&copy, &name] {
        drop_database(&admin, database).await;
    }
    std::fs::remove_dir_all(dir).expect("remove the migrations folder");
}

/// An attempt at a copy, which fails with the Postgres error `code`, as a refused clone or another
/// failed copy does, or succeeds when `code` is None.
async fn attempt(admin: &PgConnectOptions, code: Option<&str>) -> Result<(), sqlx::Error> {
    let Some(code) = code else {
        return Ok(());
    };
    let mut conn = connect(admin).await;
    sqlx::query(AssertSqlSafe(format!(
        "DO $$ BEGIN RAISE EXCEPTION 'a copy that fails' USING ERRCODE = '{code}'; END $$"
    )))
    .execute(&mut conn)
    .await
    .map(drop)
}

#[tokio::test]
async fn a_clone_that_postgres_refuses_is_made_with_wal_log_and_so_is_every_later_copy() {
    let admin = admin();
    for code in REFUSALS {
        let refused = AtomicBool::new(false);
        let mut tried = Vec::new();
        let made = copy_by_best_method(&refused, |method| {
            tried.push(method);
            attempt(&admin, (method == CopyMethod::Clone).then_some(code))
        })
        .await;
        assert!(
            made.is_ok(),
            "a clone refused with {code} made no copy: {made:?}"
        );
        assert_eq!(tried, [CopyMethod::Clone, CopyMethod::WalLog], "{code}");
        let mut later = Vec::new();
        copy_by_best_method(&refused, |method| {
            later.push(method);
            attempt(&admin, None)
        })
        .await
        .expect("a later copy");
        assert_eq!(
            later,
            [CopyMethod::WalLog],
            "a copy after a clone refused with {code}"
        );
    }
}

#[tokio::test]
async fn a_failed_clone_that_is_no_refusal_fails_the_copy() {
    let admin = admin();
    let refused = AtomicBool::new(false);
    let mut tried = Vec::new();
    let made = copy_by_best_method(&refused, |method| {
        tried.push(method);
        attempt(&admin, Some(DUPLICATE_DATABASE))
    })
    .await;
    assert_eq!(sqlstate(made), DUPLICATE_DATABASE);
    assert_eq!(
        tried,
        [CopyMethod::Clone],
        "a clone that failed with {DUPLICATE_DATABASE} was made again"
    );
    assert!(
        !refused.load(Ordering::Relaxed),
        "a clone that failed with {DUPLICATE_DATABASE} counts as refused"
    );
}

#[tokio::test]
async fn a_copy_holds_the_database_grants_its_migrations_make() {
    let admin = admin();
    let dir = migrations_folder(&[(
        MARKER_MIGRATION,
        &format!(
            "-- {}\nCREATE TABLE marker (value text);\nDO $$ BEGIN\n\
             EXECUTE format('REVOKE ALL ON DATABASE %I FROM PUBLIC', current_database());\n\
             EXECUTE format('GRANT CONNECT ON DATABASE %I TO honist_http WITH GRANT OPTION', \
                 current_database());\n\
             EXECUTE format('GRANT TEMPORARY ON DATABASE %I TO honist_worker', current_database());\n\
             END $$;\n",
            Uuid::now_v7().simple()
        ),
    )]);
    let migrations = migrator(&dir).await;
    let migrated = migrated_the_ordinary_way(&admin, &migrations).await;
    let copy = migrated_database(&admin, DATABASE_PREFIX, &migrations).await;
    assert_same_database(&admin, &migrated, &copy).await;
    let name = template_name(ROLES_SQL, &migrations);
    for database in [&migrated, &copy, &name] {
        drop_database(&admin, database).await;
    }
    std::fs::remove_dir_all(dir).expect("remove the migrations folder");
}

#[tokio::test]
async fn a_database_whose_name_begins_with_a_template_name_is_no_template() {
    let admin = admin();
    let value = Uuid::now_v7().simple().to_string();
    let dir = marker_migrations(&value);
    let migrations = migrator(&dir).await;
    let name = template_name(ROLES_SQL, &migrations);
    let longer = format!("{name}_other");
    let mut conn = connect(&admin).await;
    execute(&mut conn, format!("CREATE DATABASE {longer}")).await;
    let copy = migrated_database(&admin, DATABASE_PREFIX, &migrations).await;
    assert_eq!(marker(&admin, &copy).await, value);
    for database in [&copy, &name, &longer] {
        drop_database(&admin, database).await;
    }
    std::fs::remove_dir_all(dir).expect("remove the migrations folder");
}
