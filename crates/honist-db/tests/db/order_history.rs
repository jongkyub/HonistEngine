//! Order history rows are never edited or deleted.

use honist_db::Db;
use sqlx::{AssertSqlSafe, PgPool};

use crate::support::{
    CREATED_BLOCK, INSUFFICIENT_PRIVILEGE, NewHistory, RESTRICT_VIOLATION, SEEDED_SEQUENCE, TestDb,
    constraint, insert_history, seed_app, seed_engine, set_app, sqlstate, update_order,
};

/// `seed_app` writes one history row.
const SEEDED_ROWS: i64 = 1;

/// TRUNCATE names messages too: Postgres refuses to truncate a table that another table's foreign
/// key references unless both go together, and the append-only trigger must be what refuses.
const CHANGES: [&str; 3] = [
    "UPDATE order_history SET block_number = block_number + 1",
    "DELETE FROM order_history",
    "TRUNCATE order_history, messages",
];

async fn history_rows(db: &TestDb) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM order_history")
        .fetch_one(&db.worker)
        .await
        .unwrap()
}

/// Runs `sql` with the app set, so row-level security shows the owner the app's rows.
async fn run_as(pool: &PgPool, app: honist_db::AppId, sql: &str) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    set_app(&mut tx, app).await;
    sqlx::query(AssertSqlSafe(sql.to_owned()))
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

#[tokio::test]
async fn the_owner_can_neither_edit_nor_delete_history() {
    let db = TestDb::new().await;
    let rows = seed_app(&db, seed_engine(&db).await).await;
    for sql in CHANGES {
        assert_eq!(
            sqlstate(run_as(&db.owner, rows.app, sql).await),
            RESTRICT_VIOLATION,
            "{sql}"
        );
    }
    assert_eq!(history_rows(&db).await, SEEDED_ROWS);
}

#[tokio::test]
async fn the_worker_can_neither_edit_nor_delete_history() {
    let db = TestDb::new().await;
    let rows = seed_app(&db, seed_engine(&db).await).await;
    for sql in CHANGES {
        assert_eq!(
            sqlstate(run_as(&db.worker, rows.app, sql).await),
            INSUFFICIENT_PRIVILEGE,
            "{sql}"
        );
    }
    let block: Option<i64> = sqlx::query_scalar(
        "SELECT block_number FROM order_history WHERE order_id = $1 AND sequence = $2",
    )
    .bind(Db(rows.order))
    .bind(SEEDED_SEQUENCE)
    .fetch_one(&db.worker)
    .await
    .unwrap();
    assert_eq!(block, Some(CREATED_BLOCK));
    assert_eq!(history_rows(&db).await, SEEDED_ROWS);
}

/// A history row records when its transaction wrote it.
#[tokio::test]
async fn a_history_row_takes_its_transactions_time() {
    let db = TestDb::new().await;
    let rows = seed_app(&db, seed_engine(&db).await).await;
    let mut tx = db.worker.begin().await.unwrap();
    update_order(&mut *tx, rows.order, "unsafe", Some(rows.record))
        .await
        .unwrap();
    insert_history(
        &mut *tx,
        &NewHistory {
            app: rows.app,
            order: rows.order,
            sequence: SEEDED_SEQUENCE + 1,
            event: "illegal",
            old_status: "unsafe",
            new_status: "unsafe",
            payment_record_id: None,
            block_number: Some(CREATED_BLOCK),
        },
    )
    .await
    .unwrap();
    let now: bool = sqlx::query_scalar(
        "SELECT created_at = now() FROM order_history WHERE order_id = $1 AND sequence = $2",
    )
    .bind(Db(rows.order))
    .bind(SEEDED_SEQUENCE + 1)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert!(now);
}

#[tokio::test]
async fn the_owner_can_still_append_history() {
    let db = TestDb::new().await;
    let rows = seed_app(&db, seed_engine(&db).await).await;
    let mut tx = db.owner.begin().await.unwrap();
    set_app(&mut tx, rows.app).await;
    update_order(&mut *tx, rows.order, "unsafe", Some(rows.record))
        .await
        .unwrap();
    insert_history(
        &mut *tx,
        &NewHistory {
            app: rows.app,
            order: rows.order,
            sequence: SEEDED_SEQUENCE + 1,
            event: "illegal",
            old_status: "unsafe",
            new_status: "unsafe",
            payment_record_id: None,
            block_number: Some(1),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(history_rows(&db).await, SEEDED_ROWS + 1);
}

/// The updates of the order in `a_history_row_of_an_older_sequence_is_refused`.
const UPDATES: i64 = 2;

/// A history row carries its order's current sequence, so after two updates in one transaction the
/// row of the first update is refused, though its status is the order's own and its sequence is
/// below the current one. The transaction's rollback leaves the order and its history as they were.
#[tokio::test]
async fn a_history_row_of_an_older_sequence_is_refused() {
    let db = TestDb::new().await;
    let rows = seed_app(&db, seed_engine(&db).await).await;
    let mut tx = db.worker.begin().await.unwrap();
    for _ in 0..UPDATES {
        update_order(&mut *tx, rows.order, "unsafe", Some(rows.record))
            .await
            .unwrap();
    }
    let result = insert_history(
        &mut *tx,
        &NewHistory {
            app: rows.app,
            order: rows.order,
            sequence: SEEDED_SEQUENCE + 1,
            event: "illegal",
            old_status: "unsafe",
            new_status: "unsafe",
            payment_record_id: None,
            block_number: Some(CREATED_BLOCK),
        },
    )
    .await;
    assert_eq!(constraint(result), "order_history_current_sequence");
    tx.rollback().await.unwrap();
    assert_eq!(history_rows(&db).await, SEEDED_ROWS);
    let sequence: i64 = sqlx::query_scalar("SELECT sequence FROM orders WHERE id = $1")
        .bind(Db(rows.order))
        .fetch_one(&db.worker)
        .await
        .unwrap();
    assert_eq!(sequence, SEEDED_SEQUENCE);
}
