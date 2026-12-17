//! Payout pages (docs/requirements.md item 1, decision 12): a page row is the worker's alone, it
//! is inserted unused, its used_at goes from null to a time before its expiry once and never
//! changes again, and a registration page holds every column of the new app while a change page
//! holds none.

use alloy_primitives::B256;
use honist_db::{AppId, Db};
use sqlx::postgres::PgQueryResult;
use sqlx::{AssertSqlSafe, PgExecutor};

use crate::support::{
    INSUFFICIENT_PRIVILEGE, TestDb, UNIQUE_VIOLATION, constraint, new_app_id, seed_bare_app,
    sqlstate, unique_hash,
};

/// The columns a registration page holds besides the ones every page holds.
const REGISTRATION_COLUMNS: [&str; 5] = [
    "name",
    "webhook_url",
    "api_key_hash",
    "webhook_secret",
    "webhook_secret_nonce",
];

/// Inserts a page as the operator's commands do: created now, expiring in 15 minutes, unused, and
/// a registration page when `registration` holds the new app's columns.
async fn insert_page<'e>(
    conn: impl PgExecutor<'e>,
    token_hash: B256,
    app: AppId,
    registration: bool,
) -> Result<PgQueryResult, sqlx::Error> {
    if !registration {
        return sqlx::query(
            "INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at) \
             VALUES ($1, $2, now(), now() + interval '15 minutes')",
        )
        .bind(Db(token_hash))
        .bind(Db(app))
        .execute(conn)
        .await;
    }
    sqlx::query(
        "INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at, name, webhook_url, \
             api_key_hash, webhook_secret, webhook_secret_nonce) \
         VALUES ($1, $2, now(), now() + interval '15 minutes', 'app', 'https://app.example/hook', \
             $3, '\\x01', '\\x02')",
    )
    .bind(Db(token_hash))
    .bind(Db(app))
    .bind(Db(unique_hash()))
    .execute(conn)
    .await
}

/// Marks the page used as the proof does: only while unused and unexpired by the database's
/// clock. Returns the rows it changed.
async fn use_page<'e>(conn: impl PgExecutor<'e>, token_hash: B256) -> u64 {
    sqlx::query(
        "UPDATE payout_pages SET used_at = now() \
         WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now()",
    )
    .bind(Db(token_hash))
    .execute(conn)
    .await
    .unwrap()
    .rows_affected()
}

/// A page is inserted with no proof taken. A page is used once: its used_at goes from null to a
/// time, never changes or clears again, and writing the same time again changes nothing. The
/// worker may not insert a page used. The used-once check runs before the row is written. Moving a
/// used page's used_at to its expiry time breaks both the used-once check and
/// `payout_pages_used_before_expiry`, and the database names the used-once check, because
/// Postgres runs a BEFORE trigger ahead of a row's CHECK constraints and an AFTER trigger after
/// them.
#[tokio::test]
async fn a_payout_page_is_inserted_unused_and_used_once() {
    let db = TestDb::new().await;
    let inserted_used = sqlx::query(
        "INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at, used_at) \
         VALUES ($1, $2, now(), now() + interval '15 minutes', now())",
    )
    .bind(Db(unique_hash()))
    .bind(Db(new_app_id()))
    .execute(&db.worker)
    .await;
    assert_eq!(sqlstate(inserted_used), INSUFFICIENT_PRIVILEGE);

    for registration in [true, false] {
        let token = unique_hash();
        insert_page(&db.worker, token, new_app_id(), registration)
            .await
            .unwrap();
        let proof_attempts: i16 =
            sqlx::query_scalar("SELECT proof_attempts FROM payout_pages WHERE token_hash = $1")
                .bind(Db(token))
                .fetch_one(&db.worker)
                .await
                .unwrap();
        assert_eq!(proof_attempts, 0, "{registration}");
        assert_eq!(use_page(&db.worker, token).await, 1, "{registration}");
        assert_eq!(use_page(&db.worker, token).await, 0, "{registration}");
        for change in ["used_at + interval '1 second'", "NULL", "expires_at"] {
            let result = sqlx::query(AssertSqlSafe(format!(
                "UPDATE payout_pages SET used_at = {change} WHERE token_hash = $1"
            )))
            .bind(Db(token))
            .execute(&db.worker)
            .await;
            assert_eq!(constraint(result), "payout_pages_used_once", "{change}");
        }
        let same = sqlx::query("UPDATE payout_pages SET used_at = used_at WHERE token_hash = $1")
            .bind(Db(token))
            .execute(&db.worker)
            .await
            .unwrap();
        assert_eq!(same.rows_affected(), 1);
    }
}

/// A page's used_at lies before its expiry: the database refuses a used_at at the expiry or after
/// it, and takes one a microsecond, the finest step of a timestamptz, before it.
#[tokio::test]
async fn a_payout_page_is_used_only_before_it_expires() {
    let db = TestDb::new().await;
    for (used_at, refused) in [
        ("expires_at", true),
        ("expires_at + interval '1 second'", true),
        ("expires_at - interval '1 microsecond'", false),
    ] {
        let token = unique_hash();
        insert_page(&db.worker, token, new_app_id(), false)
            .await
            .unwrap();
        let result = sqlx::query(AssertSqlSafe(format!(
            "UPDATE payout_pages SET used_at = {used_at} WHERE token_hash = $1"
        )))
        .bind(Db(token))
        .execute(&db.worker)
        .await;
        if refused {
            assert_eq!(
                constraint(result),
                "payout_pages_used_before_expiry",
                "{used_at}"
            );
        } else {
            assert_eq!(result.unwrap().rows_affected(), 1, "{used_at}");
        }
    }
    // An expired page is not used by the proof's statement.
    let token = unique_hash();
    sqlx::query(
        "INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at) \
         VALUES ($1, $2, now() - interval '1 hour', now() - interval '1 second')",
    )
    .bind(Db(token))
    .bind(Db(new_app_id()))
    .execute(&db.worker)
    .await
    .unwrap();
    assert_eq!(use_page(&db.worker, token).await, 0);
}

/// A registration page holds all five of the new app's columns and a change page none: a page
/// with any one of them missing, or any one alone, is refused.
#[tokio::test]
async fn a_payout_page_holds_all_of_the_new_apps_columns_or_none() {
    let db = TestDb::new().await;
    insert_page(&db.worker, unique_hash(), new_app_id(), true)
        .await
        .unwrap();
    insert_page(&db.worker, unique_hash(), new_app_id(), false)
        .await
        .unwrap();
    for column in REGISTRATION_COLUMNS {
        let token = unique_hash();
        insert_page(&db.worker, token, new_app_id(), true)
            .await
            .unwrap();
        // A copy of the registration with this column alone missing, and a change with this
        // column alone set, copied from the registration.
        for registration in [true, false] {
            let copied = REGISTRATION_COLUMNS.join(", ");
            let values = REGISTRATION_COLUMNS
                .iter()
                .map(|c| match (*c == column, registration) {
                    (true, true) | (false, false) => format!("NULL::{}", column_type(c)),
                    (true, false) | (false, true) => (*c).to_owned(),
                })
                .collect::<Vec<_>>()
                .join(", ");
            let result = sqlx::query(AssertSqlSafe(format!(
                "INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at, {copied}) \
                 SELECT $2, app_id, created_at, expires_at, {values} \
                 FROM payout_pages WHERE token_hash = $1"
            )))
            .bind(Db(token))
            .bind(Db(unique_hash()))
            .execute(&db.worker)
            .await;
            assert_eq!(
                constraint(result),
                "payout_pages_registration_whole",
                "{column} {registration}"
            );
        }
    }
}

/// The SQL type a test value of each registration column is cast to.
fn column_type(column: &str) -> &'static str {
    match column {
        "name" | "webhook_url" => "text",
        _ => "bytea",
    }
}

/// One row per page token.
#[tokio::test]
async fn a_page_token_names_one_payout_page() {
    let db = TestDb::new().await;
    let token = unique_hash();
    insert_page(&db.worker, token, new_app_id(), false)
        .await
        .unwrap();
    let again = insert_page(&db.worker, token, new_app_id(), true).await;
    assert_eq!(sqlstate(again), UNIQUE_VIOLATION);
}

/// The HTTP role can neither read, add, change, nor remove a payout page, with an app set or
/// without one.
#[tokio::test]
async fn the_http_role_cannot_touch_a_payout_page() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await;
    let token = unique_hash();
    insert_page(&db.worker, token, app.id, false).await.unwrap();
    let statements = [
        "SELECT token_hash FROM payout_pages",
        "INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at) \
         VALUES ($1, $2, now(), now() + interval '1 hour')",
        "UPDATE payout_pages SET used_at = now() WHERE token_hash = $1 AND app_id = $2",
        "DELETE FROM payout_pages WHERE token_hash = $1 AND app_id = $2",
    ];
    for statement in statements {
        let bound = |sql: &'static str| {
            let query = sqlx::query(sql);
            if sql.contains("$1") {
                query.bind(Db(token)).bind(Db(app.id))
            } else {
                query
            }
        };
        let mut tx = db.http.begin(app.id).await.unwrap();
        let result = bound(statement).execute(&mut *tx).await;
        assert_eq!(sqlstate(result), INSUFFICIENT_PRIVILEGE, "{statement}");
        drop(tx);
        let result = bound(statement).execute(&db.http_raw).await;
        assert_eq!(sqlstate(result), INSUFFICIENT_PRIVILEGE, "{statement}");
    }
    let used: Option<Db<B256>> =
        sqlx::query_scalar("SELECT token_hash FROM payout_pages WHERE used_at IS NOT NULL")
            .fetch_optional(&db.superuser)
            .await
            .unwrap();
    assert_eq!(used, None);
}
