//! What the HTTP role can write and read: a new order carries only its creation columns, and
//! messages, an app's webhook secret, and a block's hashes stay out of its reach.

use alloy_primitives::Address;
use honist_checkout::Deadline;
use honist_db::Db;
use sqlx::AssertSqlSafe;

use crate::support::{
    BLOCK_TIME, CHAIN, INSUFFICIENT_PRIVILEGE, NewOrder, SEEDED_SEQUENCE, TestDb,
    insert_fingerprint, insert_message, insert_order, seed_app, seed_bare_app, seed_engine,
    sqlstate, unique_hash,
};

/// Rule 1: a new order starts waiting, at sequence 0, with no payment record and no payer, and
/// the HTTP role cannot write any of these, even the value the order would get anyway.
#[tokio::test]
async fn a_new_order_starts_waiting_at_sequence_zero_with_no_record_or_payer() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let order = NewOrder::purchase(app, engine);
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_order(&mut *tx, &order).await.unwrap();
    let stored: (String, i64, Option<i64>, Option<Db<Address>>, bool) = sqlx::query_as(
        "SELECT status::text, sequence, payment_record_id, payer, created_at = now() \
         FROM orders WHERE id = $1",
    )
    .bind(Db(order.id))
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(stored, ("waiting".to_owned(), 0, None, None, true));
    drop(tx);

    for (column, value) in [
        ("status", "'waiting'"),
        ("sequence", "0"),
        ("payment_record_id", "NULL"),
        ("payer", "NULL"),
        ("created_at", "now()"),
    ] {
        let order = NewOrder::purchase(app, engine);
        let mut tx = db.http.begin(app.id).await.unwrap();
        let result = sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO orders (id, app_id, user_id, receiver, token_id, amount, deadline, \
                 checkout_contract_id, terms_digest, signature, request_id, request_hash, \
                 created_block, {column}) \
             VALUES ($1, $2, 'user-1', $3, $4, 1, 1, $5, $6, '\\x00', $7, $8, 1, {value})"
        )))
        .bind(Db(order.id))
        .bind(Db(app.id))
        .bind(Db(order.receiver))
        .bind(order.token_id)
        .bind(order.contract_id)
        .bind(Db(order.terms_digest))
        .bind(&order.request_id)
        .bind(Db(unique_hash()))
        .execute(&mut *tx)
        .await;
        assert_eq!(sqlstate(result), INSUFFICIENT_PRIVILEGE, "{column}");
    }
}

/// Rule 2: the HTTP role neither writes nor reads a message, its own app's included.
#[tokio::test]
async fn the_http_role_neither_writes_nor_reads_messages() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let rows = seed_app(&db, engine).await;
    let mut tx = db.http.begin(rows.app).await.unwrap();
    assert_eq!(
        sqlstate(insert_message(&mut *tx, rows.app, "unsafe", rows.order, SEEDED_SEQUENCE).await),
        INSUFFICIENT_PRIVILEGE
    );
    drop(tx);
    let mut tx = db.http.begin(rows.app).await.unwrap();
    let read = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages")
        .fetch_one(&mut *tx)
        .await;
    assert_eq!(sqlstate(read), INSUFFICIENT_PRIVILEGE);
}

/// Rule 3: the HTTP role reads every column of its app but the webhook secret and its nonce.
#[tokio::test]
async fn the_http_role_reads_an_app_without_its_webhook_secret() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await;
    let mut tx = db.http.begin(app.id).await.unwrap();
    let payout: Db<Address> = sqlx::query_scalar(
        "SELECT payout_wallet FROM apps \
         WHERE id = $1 AND name IS NOT NULL AND payout_wallet_proven_at IS NOT NULL \
             AND webhook_url IS NOT NULL AND api_key_hash IS NOT NULL",
    )
    .bind(Db(app.id))
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(payout, Db(app.payout));
    drop(tx);
    for column in ["webhook_secret", "webhook_secret_nonce"] {
        let mut tx = db.http.begin(app.id).await.unwrap();
        let read = sqlx::query(AssertSqlSafe(format!("SELECT {column} FROM apps")))
            .fetch_one(&mut *tx)
            .await;
        assert_eq!(sqlstate(read), INSUFFICIENT_PRIVILEGE, "{column}");
    }
}

/// Rule 5: the HTTP role reads a block fingerprint's chain, number, and time, which order
/// creation needs for the newest block, and neither hash.
#[tokio::test]
async fn the_http_role_reads_only_the_chain_number_and_time_of_a_block() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await;
    insert_fingerprint(&db.worker, CHAIN, 7, unique_hash(), unique_hash())
        .await
        .unwrap();
    let mut tx = db.http.begin(app.id).await.unwrap();
    let newest: (i64, Db<Deadline>) = sqlx::query_as(
        "SELECT number, block_time FROM block_fingerprints WHERE chain_id = $1 \
         ORDER BY number DESC LIMIT 1",
    )
    .bind(Db(CHAIN))
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(newest, (7, Db(Deadline::from_unix_seconds(BLOCK_TIME))));
    drop(tx);
    for column in ["hash", "parent_hash"] {
        let mut tx = db.http.begin(app.id).await.unwrap();
        let read = sqlx::query(AssertSqlSafe(format!(
            "SELECT {column} FROM block_fingerprints"
        )))
        .fetch_all(&mut *tx)
        .await;
        assert_eq!(sqlstate(read), INSUFFICIENT_PRIVILEGE, "{column}");
    }
}
