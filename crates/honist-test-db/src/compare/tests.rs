//! Tests of the comparison against the throwaway Postgres 18 of `just db-up`. Each takes two
//! copies of the template of honist-db's migrations and changes the second by hand.

use super::*;
use crate::tests::{admin, drop_database};
use crate::{MIGRATIONS, connect, execute, migrated_database};

const DATABASE_PREFIX: &str = "honist_test_db_compare_";
/// Stands for the changed copy's name in a statement.
const THE_DATABASE: &str = "THE_DATABASE";
/// A table's storage parameter, which only the schema pg_dump writes shows.
const FILLFACTOR: &str = "ALTER TABLE tokens SET (fillfactor = 70)";
/// Another checksum for the first migration's row.
const CHECKSUM: &str = "UPDATE _sqlx_migrations SET checksum = '\\x00'::bytea \
     WHERE version = (SELECT min(version) FROM _sqlx_migrations)";
/// A grant of one column, which honist_http holds on no column of `tokens`.
const COLUMN_GRANT: &str = "GRANT UPDATE (decimals) ON tokens TO honist_http";
const TABLE_REVOKE: &str = "REVOKE INSERT ON payment_records FROM honist_worker";

/// Two copies of the template of honist-db's migrations, the second changed by `statement` as the
/// superuser, with `THE_DATABASE` standing for its name. Returns their names.
async fn two_copies(admin: &PgConnectOptions, statement: Option<&str>) -> (String, String) {
    let first = migrated_database(admin, DATABASE_PREFIX, &MIGRATIONS).await;
    let second = migrated_database(admin, DATABASE_PREFIX, &MIGRATIONS).await;
    if let Some(statement) = statement {
        let mut conn = connect(&admin.clone().database(&second)).await;
        execute(&mut conn, statement.replace(THE_DATABASE, &second)).await;
    }
    (first, second)
}

/// The message `assert_same_database` fails with, or None when it passes. It runs in a task of its
/// own so that the test sees its panic.
async fn failure(admin: &PgConnectOptions, expected: &str, actual: &str) -> Option<String> {
    let (admin, expected, actual) = (admin.clone(), expected.to_owned(), actual.to_owned());
    let compared =
        tokio::spawn(async move { assert_same_database(&admin, &expected, &actual).await }).await;
    let panic = match compared {
        Ok(()) => return None,
        Err(e) => e.into_panic(),
    };
    Some(
        panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_default(),
    )
}

#[tokio::test]
async fn two_copies_of_a_template_are_the_same_and_a_difference_made_by_hand_is_named() {
    let admin = admin();
    let (first, second) = two_copies(&admin, None).await;
    assert_eq!(
        failure(&admin, &first, &second).await,
        None,
        "two copies of one template differ"
    );
    for database in [&first, &second] {
        drop_database(&admin, database).await;
    }
    for (statement, part) in [
        (FILLFACTOR, "pg_dump lines differ"),
        (CHECKSUM, "migration rows differ"),
    ] {
        let (first, second) = two_copies(&admin, Some(statement)).await;
        let text = failure(&admin, &first, &second)
            .await
            .unwrap_or_else(|| panic!("the comparison passes a copy changed by {statement}"));
        assert!(
            text.contains(part),
            "a copy changed by {statement}: the comparison fails without `{part}`: {text}"
        );
        for database in [&first, &second] {
            drop_database(&admin, database).await;
        }
    }
}

/// What one part of a snapshot holds, as text.
type Part = fn(&Snapshot) -> String;

#[tokio::test]
async fn each_part_of_a_snapshot_holds_a_difference_made_in_what_it_reads() {
    let admin = admin();
    let dump: Part = |s| format!("{:?}", s.dump);
    let history: Part = |s| format!("{:?}", s.history);
    let owners: Part = |s| format!("{:?}", s.owners);
    let grants: Part = |s| format!("{:?}", s.grants);
    let rights: Part = |s| format!("{:?}", s.rights);
    let settings: Part = |s| format!("{:?}", s.database);
    for (part, statement, read) in [
        ("the dump", FILLFACTOR, dump),
        ("the history: a checksum", CHECKSUM, history),
        (
            "the history: a migration that failed",
            "UPDATE _sqlx_migrations SET success = false",
            history,
        ),
        (
            "the owners: a table",
            "ALTER TABLE tokens OWNER TO honist_http",
            owners,
        ),
        (
            "the owners: a function",
            "ALTER FUNCTION orders_check_new() OWNER TO honist_http",
            owners,
        ),
        ("the grants: a column", COLUMN_GRANT, grants),
        ("the grants: a table", TABLE_REVOKE, grants),
        ("the rights: a column of honist_http", COLUMN_GRANT, rights),
        ("the rights: a table of honist_worker", TABLE_REVOKE, rights),
        (
            "the rights: PUBLIC on a type",
            "REVOKE USAGE ON TYPE order_status FROM PUBLIC",
            rights,
        ),
        (
            "the database: a setting for every role",
            "ALTER DATABASE THE_DATABASE SET work_mem = '8MB'",
            settings,
        ),
        (
            "the database: a setting for one role",
            "ALTER ROLE honist_http IN DATABASE THE_DATABASE SET work_mem = '8MB'",
            settings,
        ),
        (
            "the database: its connection limit",
            "ALTER DATABASE THE_DATABASE CONNECTION LIMIT 7",
            settings,
        ),
        (
            "the database: its comment",
            "COMMENT ON DATABASE THE_DATABASE IS 'changed by hand'",
            settings,
        ),
    ] {
        let (first, second) = two_copies(&admin, Some(statement)).await;
        let want = snapshot(&admin, &first).await;
        let got = snapshot(&admin, &second).await;
        assert_ne!(
            read(&want),
            read(&got),
            "{part} is the same after {statement}"
        );
        for database in [&first, &second] {
            drop_database(&admin, database).await;
        }
    }
}
