//! App isolation (docs/data-model.md, "App isolation", and
//! docs/adr/0002-row-level-security-on-http-path-only.md): through `honist_http` a transaction sees
//! one app's rows, and an app-owned row points only at rows of its own app.

use honist_db::{AppId, Db, HttpPool};
use sqlx::postgres::PgQueryResult;
use sqlx::{AssertSqlSafe, PgConnection};

use crate::support::{
    AppRows, Engine, FOREIGN_KEY_VIOLATION, INSUFFICIENT_PRIVILEGE, NewHistory, NewOrder,
    SEEDED_SEQUENCE, TestApp, TestDb, change_order, insert_app, insert_history, insert_link_page,
    insert_message, insert_order, insert_wallet_link, mark_dropped, new_app_id, seed_app,
    seed_engine, set_app, sqlstate, unique_address, unique_hash, update_order,
};

/// Each app-owned table, the column that names a row's app, and a change to some other column.
const APP_OWNED: [(&str, &str, &str); 6] = [
    ("apps", "id", "name = name || '.'"),
    ("wallet_links", "app_id", "proven_at = now()"),
    ("link_pages", "app_id", "used_at = now()"),
    ("orders", "app_id", "sequence = sequence + 1"),
    ("order_history", "app_id", "block_number = block_number + 1"),
    ("messages", "app_id", "attempts = attempts + 1"),
];

/// The app-owned tables `honist_http` reads. It reads no messages.
const HTTP_READS: [&str; 5] = [
    "apps",
    "wallet_links",
    "link_pages",
    "orders",
    "order_history",
];

/// The app-owned tables `honist_worker` reads. Wallet links and link pages belong to the HTTP
/// path alone.
const WORKER_READS: [&str; 4] = ["apps", "orders", "order_history", "messages"];

fn app_column(table: &str) -> &'static str {
    APP_OWNED
        .iter()
        .find(|(t, _, _)| *t == table)
        .map(|(_, column, _)| *column)
        .unwrap_or_else(|| panic!("{table} is not app-owned"))
}

struct TwoApps {
    db: TestDb,
    engine: Engine,
    a: AppRows,
    b: AppRows,
}

async fn two_apps() -> TwoApps {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let a = seed_app(&db, engine).await;
    let b = seed_app(&db, engine).await;
    TwoApps { db, engine, a, b }
}

/// Rows of `table` whose app is `app`, and rows whose app is any other, as `conn` sees them.
async fn visible(conn: &mut PgConnection, table: &str, app: AppId) -> (i64, i64) {
    let column = app_column(table);
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT count(*) FILTER (WHERE {column} = $1), count(*) FILTER (WHERE {column} <> $1) \
         FROM {table}"
    )))
    .bind(Db(app))
    .fetch_one(conn)
    .await
    .unwrap_or_else(|e| panic!("{table}: {e}"))
}

/// The rows of `table` whose app is `app`, as the superuser, whom no policy binds, sees them.
async fn stored(db: &TestDb, table: &str, app: AppId) -> i64 {
    let column = app_column(table);
    sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM {table} WHERE {column} = $1"
    )))
    .bind(Db(app))
    .fetch_one(&db.superuser)
    .await
    .unwrap()
}

/// Runs `sql` in a transaction of its own scoped to `scope`, and rolls it back.
async fn attempt(
    http: &HttpPool,
    scope: AppId,
    sql: &str,
    app: AppId,
) -> Result<PgQueryResult, sqlx::Error> {
    let mut tx = http.begin(scope).await?;
    sqlx::query(AssertSqlSafe(sql.to_owned()))
        .bind(Db(app))
        .execute(&mut *tx)
        .await
}

#[tokio::test]
async fn the_http_role_reads_only_the_app_it_is_scoped_to() {
    let t = two_apps().await;
    for table in HTTP_READS {
        let mut tx = t.db.http.begin(t.a.app).await.unwrap();
        let (own, others) = visible(&mut tx, table, t.a.app).await;
        assert_eq!(own, stored(&t.db, table, t.a.app).await, "{table}");
        assert!(own > 0, "{table}: app A sees none of its own rows");
        assert_eq!(others, 0, "{table}: app A sees rows of another app");
    }
}

#[tokio::test]
async fn the_http_role_changes_no_row_of_another_app() {
    let t = two_apps().await;
    for (table, column, change) in APP_OWNED {
        for statement in [
            format!("UPDATE {table} SET {change} WHERE {column} = $1"),
            format!("DELETE FROM {table} WHERE {column} = $1"),
        ] {
            let other = attempt(&t.db.http, t.a.app, &statement, t.b.app).await;
            let own = attempt(&t.db.http, t.a.app, &statement, t.a.app).await;
            match other {
                // Refused by the grants: then the role cannot do it to its own rows either.
                Err(e) => {
                    assert_eq!(
                        sqlstate::<()>(Err(e)),
                        INSUFFICIENT_PRIVILEGE,
                        "{statement}"
                    );
                    assert_eq!(sqlstate(own), INSUFFICIENT_PRIVILEGE, "{statement}");
                }
                // Allowed by the grants: row-level security must leave the other app's rows out,
                // while the same statement reaches the app's own rows.
                Ok(result) => {
                    assert_eq!(result.rows_affected(), 0, "{statement}");
                    assert!(own.unwrap().rows_affected() > 0, "{statement}");
                }
            }
        }
    }
}

#[tokio::test]
async fn the_http_role_inserts_no_row_for_another_app() {
    let t = two_apps().await;
    let (a, b) = (t.a.app, t.b.app);
    let http = &t.db.http;
    let b_app = TestApp {
        id: b,
        payout: unique_address(),
    };

    let mut tx = http.begin(a).await.unwrap();
    assert_eq!(
        sqlstate(insert_app(&mut *tx, new_app_id(), unique_hash(), unique_address()).await),
        INSUFFICIENT_PRIVILEGE
    );
    drop(tx);
    let mut tx = http.begin(a).await.unwrap();
    assert_eq!(
        sqlstate(insert_wallet_link(&mut *tx, b, "user-9", unique_address()).await),
        INSUFFICIENT_PRIVILEGE
    );
    drop(tx);
    let mut tx = http.begin(a).await.unwrap();
    assert_eq!(
        sqlstate(insert_link_page(&mut *tx, b, "user-9", unique_hash()).await),
        INSUFFICIENT_PRIVILEGE
    );
    drop(tx);
    let mut tx = http.begin(a).await.unwrap();
    assert_eq!(
        sqlstate(insert_order(&mut *tx, &NewOrder::purchase(b_app, t.engine)).await),
        INSUFFICIENT_PRIVILEGE
    );
    drop(tx);
    let mut tx = http.begin(a).await.unwrap();
    let history = NewHistory {
        app: b,
        order: t.b.order,
        sequence: SEEDED_SEQUENCE + 1,
        event: "illegal",
        old_status: "unsafe",
        new_status: "unsafe",
        payment_record_id: None,
        block_number: Some(1),
    };
    assert_eq!(
        sqlstate(insert_history(&mut *tx, &history).await),
        INSUFFICIENT_PRIVILEGE
    );
    drop(tx);
    let mut tx = http.begin(a).await.unwrap();
    assert_eq!(
        sqlstate(insert_message(&mut *tx, b, "wallet_linked", None, None).await),
        INSUFFICIENT_PRIVILEGE
    );

    // The same rows for the app the transaction is scoped to go in, where the role may insert.
    drop(tx);
    let a_payout: Db<alloy_primitives::Address> =
        sqlx::query_scalar("SELECT payout_wallet FROM apps WHERE id = $1")
            .bind(Db(a))
            .fetch_one(&t.db.worker)
            .await
            .unwrap();
    let a_app = TestApp {
        id: a,
        payout: a_payout.0,
    };
    let mut tx = http.begin(a).await.unwrap();
    insert_wallet_link(&mut *tx, a, "user-9", unique_address())
        .await
        .unwrap();
    insert_link_page(&mut *tx, a, "user-9", unique_hash())
        .await
        .unwrap();
    insert_order(&mut *tx, &NewOrder::purchase(a_app, t.engine))
        .await
        .unwrap();
    insert_message(&mut *tx, a, "wallet_linked", None, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn with_no_app_set_the_http_role_sees_nothing() {
    let t = two_apps().await;
    // A connection that has never set the app.
    let fresh = t.db.single_connection_pool(honist_db::HTTP_ROLE).await;
    for table in HTTP_READS {
        let mut conn = fresh.acquire().await.unwrap();
        assert_eq!(visible(&mut conn, table, t.a.app).await, (0, 0), "{table}");
    }
}

#[tokio::test]
async fn row_level_security_binds_the_owner_too() {
    let t = two_apps().await;
    let owner =
        t.db.single_connection_pool(crate::support::OWNER_ROLE)
            .await;
    for (table, _, _) in APP_OWNED {
        let mut conn = owner.acquire().await.unwrap();
        assert_eq!(visible(&mut conn, table, t.a.app).await, (0, 0), "{table}");
    }
    for (table, _, _) in APP_OWNED {
        let mut tx = owner.begin().await.unwrap();
        set_app(&mut tx, t.a.app).await;
        let (own, others) = visible(&mut tx, table, t.a.app).await;
        assert!(own > 0, "{table}");
        assert_eq!(others, 0, "{table}");
    }
}

#[tokio::test]
async fn the_worker_role_sees_every_app() {
    let t = two_apps().await;
    let mut tx = t.db.worker.begin().await.unwrap();
    for table in WORKER_READS {
        let (a_rows, _) = visible(&mut tx, table, t.a.app).await;
        let (b_rows, _) = visible(&mut tx, table, t.b.app).await;
        assert_eq!(a_rows, stored(&t.db, table, t.a.app).await, "{table}");
        assert!(a_rows > 0 && b_rows > 0, "{table}");
    }
}

#[tokio::test]
async fn a_row_of_one_app_cannot_point_at_an_order_of_another() {
    let t = two_apps().await;
    let next = SEEDED_SEQUENCE + 1;
    let history = |app: AppId, order| NewHistory {
        app,
        order,
        sequence: next,
        event: "duplicate_payment",
        old_status: "unsafe",
        new_status: "unsafe",
        payment_record_id: None,
        block_number: Some(1),
    };
    // Through the worker, which row-level security does not limit.
    let mut tx = t.db.worker.begin().await.unwrap();
    update_order(&mut *tx, t.b.order, "unsafe", Some(t.b.record))
        .await
        .unwrap();
    assert_eq!(
        sqlstate(insert_history(&mut *tx, &history(t.a.app, t.b.order)).await),
        FOREIGN_KEY_VIOLATION
    );
    drop(tx);
    let mut tx = t.db.worker.begin().await.unwrap();
    update_order(&mut *tx, t.b.order, "unsafe", Some(t.b.record))
        .await
        .unwrap();
    insert_history(&mut *tx, &history(t.b.app, t.b.order))
        .await
        .unwrap();
    assert_eq!(
        sqlstate(
            insert_message(
                &mut *tx,
                t.a.app,
                "duplicate_payment",
                Some(t.b.order),
                Some(next)
            )
            .await
        ),
        FOREIGN_KEY_VIOLATION
    );
    drop(tx);
    // Through the HTTP role scoped to the row's own app.
    let mut tx = t.db.http.begin(t.a.app).await.unwrap();
    assert_eq!(
        sqlstate(insert_message(&mut *tx, t.a.app, "unsafe", Some(t.b.order), Some(next)).await),
        INSUFFICIENT_PRIVILEGE
    );
    drop(tx);
    // The same rows pointing at the app's own order go in.
    let mut tx = t.db.worker.begin().await.unwrap();
    update_order(&mut *tx, t.a.order, "unsafe", Some(t.a.record))
        .await
        .unwrap();
    insert_history(&mut *tx, &history(t.a.app, t.a.order))
        .await
        .unwrap();
    insert_message(
        &mut *tx,
        t.a.app,
        "duplicate_payment",
        Some(t.a.order),
        Some(next),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    // And a full order change of app A, as the one write path writes it.
    let mut tx = t.db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, t.a.record, true).await;
    change_order(&mut tx, t.a.order, "status_change", "waiting", None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}
