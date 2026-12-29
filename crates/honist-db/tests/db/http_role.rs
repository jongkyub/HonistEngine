//! What the HTTP role can write and read: a new order and a wallet_linked message carry only
//! their creation columns, a link page is used once and only before its expiry, and an app's
//! webhook secret, messages, and a block's hashes stay out of its reach.

use alloy_primitives::Address;
use honist_checkout::Deadline;
use honist_db::Db;
use sqlx::{AssertSqlSafe, PgConnection};

use crate::support::{
    BLOCK_TIME, CHAIN, INSUFFICIENT_PRIVILEGE, NewOrder, TestDb, USER, constraint,
    insert_fingerprint, insert_link_page, insert_message, insert_order, seed_bare_app, seed_engine,
    sqlstate, unique_hash,
};

/// The transaction's time, as text another transaction can compare with.
async fn now(conn: &mut PgConnection) -> String {
    sqlx::query_scalar("SELECT now()::text")
        .fetch_one(conn)
        .await
        .unwrap()
}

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
            "INSERT INTO orders (id, app_id, kind, user_id, receiver, token_id, amount, deadline, \
                 checkout_contract_id, terms_digest, signature, request_id, request_hash, \
                 created_block, {column}) \
             VALUES ($1, $2, 'purchase', 'user-1', $3, $4, 1, 1, $5, $6, '\\x00', $7, $8, 1, {value})"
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

/// Rule 2: the HTTP role inserts only a wallet_linked message, which names no order and no
/// sequence and starts undelivered, and it reads no message.
#[tokio::test]
async fn the_http_role_inserts_only_undelivered_wallet_linked_messages_and_reads_none() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await;
    let mut tx = db.http.begin(app.id).await.unwrap();
    let started = now(&mut tx).await;
    insert_message(&mut *tx, app.id, "wallet_linked", None, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let stored: (i32, bool, bool) = sqlx::query_as(
        "SELECT attempts, next_attempt_at = $2::timestamptz, delivered_at IS NULL \
         FROM messages WHERE app_id = $1",
    )
    .bind(Db(app.id))
    .bind(&started)
    .fetch_one(&db.worker)
    .await
    .unwrap();
    assert_eq!(stored, (0, true, true));

    let mut tx = db.http.begin(app.id).await.unwrap();
    assert_eq!(
        constraint(insert_message(&mut *tx, app.id, "unsafe", None, None).await),
        "messages_order_check"
    );
    drop(tx);
    for (column, value) in [
        ("order_id", "NULL"),
        ("sequence", "NULL"),
        ("attempts", "0"),
        ("next_attempt_at", "now()"),
        ("delivered_at", "NULL"),
    ] {
        let mut tx = db.http.begin(app.id).await.unwrap();
        let result = sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO messages (event_id, app_id, kind, body, {column}) \
             VALUES (gen_random_uuid(), $1, 'wallet_linked', '{{}}', {value})"
        )))
        .bind(Db(app.id))
        .execute(&mut *tx)
        .await;
        assert_eq!(sqlstate(result), INSUFFICIENT_PRIVILEGE, "{column}");
    }
    let mut tx = db.http.begin(app.id).await.unwrap();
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

/// Rule 4: a link page is inserted with its creation columns only and no proof taken, and its
/// used_at goes from null to a time once and never changes again.
#[tokio::test]
async fn a_link_page_is_inserted_unused_and_used_once() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await;
    let token = unique_hash();
    let mut tx = db.http.begin(app.id).await.unwrap();
    let inserted_used = sqlx::query(
        "INSERT INTO link_pages (token_hash, app_id, user_id, created_at, expires_at, used_at) \
         VALUES ($1, $2, 'user-1', now(), now() + interval '15 minutes', NULL)",
    )
    .bind(Db(unique_hash()))
    .bind(Db(app.id))
    .execute(&mut *tx)
    .await;
    assert_eq!(sqlstate(inserted_used), INSUFFICIENT_PRIVILEGE);
    drop(tx);

    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_link_page(&mut *tx, app.id, USER, token)
        .await
        .unwrap();
    let proof_attempts: i16 =
        sqlx::query_scalar("SELECT proof_attempts FROM link_pages WHERE token_hash = $1")
            .bind(Db(token))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(proof_attempts, 0);
    let used = sqlx::query(
        "UPDATE link_pages SET used_at = now() \
         WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now()",
    )
    .bind(Db(token))
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(used.rows_affected(), 1);
    tx.commit().await.unwrap();

    for change in ["now() + interval '1 second'", "NULL"] {
        let mut tx = db.http.begin(app.id).await.unwrap();
        let result = sqlx::query(AssertSqlSafe(format!(
            "UPDATE link_pages SET used_at = {change} WHERE token_hash = $1"
        )))
        .bind(Db(token))
        .execute(&mut *tx)
        .await;
        assert_eq!(constraint(result), "link_pages_used_once", "{change}");
    }
    // Writing the same time again does not change it.
    let mut tx = db.http.begin(app.id).await.unwrap();
    sqlx::query("UPDATE link_pages SET used_at = used_at WHERE token_hash = $1")
        .bind(Db(token))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Rule 4: a link page's used_at lies before its expiry. The database refuses a used_at at the
/// expiry or after it, and takes one a microsecond, the finest step of a timestamptz, before it.
#[tokio::test]
async fn a_link_page_is_used_only_before_it_expires() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await;
    for (used_at, refused) in [
        ("expires_at", true),
        ("expires_at + interval '1 second'", true),
        ("expires_at - interval '1 microsecond'", false),
    ] {
        let token = unique_hash();
        let mut tx = db.http.begin(app.id).await.unwrap();
        insert_link_page(&mut *tx, app.id, USER, token)
            .await
            .unwrap();
        let result = sqlx::query(AssertSqlSafe(format!(
            "UPDATE link_pages SET used_at = {used_at} WHERE token_hash = $1"
        )))
        .bind(Db(token))
        .execute(&mut *tx)
        .await;
        if refused {
            assert_eq!(
                constraint(result),
                "link_pages_used_before_expiry",
                "{used_at}"
            );
        } else {
            assert_eq!(result.unwrap().rows_affected(), 1, "{used_at}");
            tx.commit().await.unwrap();
        }
    }
    // An expired page is not used by the proof's statement.
    let token = unique_hash();
    let mut tx = db.http.begin(app.id).await.unwrap();
    sqlx::query(
        "INSERT INTO link_pages (token_hash, app_id, user_id, created_at, expires_at) \
         VALUES ($1, $2, $3, now() - interval '1 hour', now() - interval '1 second')",
    )
    .bind(Db(token))
    .bind(Db(app.id))
    .bind(USER)
    .execute(&mut *tx)
    .await
    .unwrap();
    let used = sqlx::query(
        "UPDATE link_pages SET used_at = now() \
         WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now()",
    )
    .bind(Db(token))
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(used.rows_affected(), 0);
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
