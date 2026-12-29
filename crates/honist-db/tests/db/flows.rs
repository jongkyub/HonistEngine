//! Legal flows of docs/data-model.md that commit, each written by the role that performs it, end
//! to end: one order through every cell of the status grid that records something, message
//! delivery, and an order on a checkout contract a rotation put in use.

use honist_checkout::OrderId;
use honist_db::Db;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::support::{
    CHAIN, CREATED_BLOCK, ContractTime, NewHistory, NewOrder, NewPaymentRecord, RECEIVING_USER,
    TestDb, create_order, insert_called_for_message, insert_contract, insert_history,
    insert_payment_record, insert_wallet_link, mark_dropped, seed_bare_app, seed_engine,
    set_contract_time, unique_address, unique_hash,
};

/// One update of `order` with its history row and the message the row calls for, as the one
/// write path writes it. The order points at `points_at` afterwards, and the history row names
/// `cause`, or the block when there is no cause record.
async fn record_event(
    conn: &mut PgConnection,
    order: OrderId,
    event: &'static str,
    (old_status, new_status): (&'static str, &'static str),
    points_at: Option<i64>,
    cause: Option<i64>,
) {
    let (app, sequence): (Db<honist_db::AppId>, i64) = sqlx::query_as(
        "UPDATE orders SET status = $2::order_status, sequence = sequence + 1, \
             payment_record_id = $3, payer = (SELECT payer FROM payment_records WHERE id = $3) \
         WHERE id = $1 \
         RETURNING app_id, sequence",
    )
    .bind(Db(order))
    .bind(new_status)
    .bind(points_at)
    .fetch_one(&mut *conn)
    .await
    .unwrap_or_else(|e| panic!("{event} {old_status} to {new_status}: {e}"));
    insert_history(
        &mut *conn,
        &NewHistory {
            app: app.0,
            order,
            sequence,
            event,
            old_status,
            new_status,
            payment_record_id: cause,
            block_number: cause.is_none().then_some(CREATED_BLOCK),
        },
    )
    .await
    .unwrap_or_else(|e| panic!("{event} {old_status} to {new_status}: {e}"));
    insert_called_for_message(&mut *conn, order, sequence)
        .await
        .unwrap();
}

/// A send, from creation through every cell of the status grid that records something, each step
/// a transaction of the worker as the chain reader writes it: illegal facts while waiting, a held
/// payment that a reorg then drops, expiry, an order id used with other terms and a held payment
/// while expired, the matching payment, a second payment, an illegal fact, and a used order id
/// while `unsafe`, finalization, and a second payment, an illegal fact, a used order id, and the
/// record's drop while finalized.
#[tokio::test]
async fn one_order_walks_every_grid_cell_that_records_something() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let link = unique_address();
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_wallet_link(&mut *tx, app.id, RECEIVING_USER, link)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let order = NewOrder::send(app, engine, link);
    create_order(&db, &order).await;
    let id = order.id;
    let held = || NewPaymentRecord {
        transfer_log_index: None,
        ..NewPaymentRecord::paying(&order, engine)
    };
    let id_used = || NewPaymentRecord {
        terms_digest: unique_hash(),
        ..NewPaymentRecord::paying(&order, engine)
    };
    let second = || NewPaymentRecord {
        payer: unique_address(),
        ..NewPaymentRecord::paying(&order, engine)
    };

    // Waiting.
    for _illegal_fact in ["payment dropped", "payment finalized", "second payment"] {
        let mut tx = db.worker.begin().await.unwrap();
        record_event(&mut tx, id, "illegal", ("waiting", "waiting"), None, None).await;
        tx.commit().await.unwrap();
    }
    let mut tx = db.worker.begin().await.unwrap();
    let first_held = insert_payment_record(&mut *tx, &held()).await.unwrap();
    record_event(
        &mut tx,
        id,
        "payment_held",
        ("waiting", "waiting"),
        None,
        Some(first_held),
    )
    .await;
    tx.commit().await.unwrap();
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, first_held, true).await;
    record_event(
        &mut tx,
        id,
        "record_dropped",
        ("waiting", "waiting"),
        None,
        Some(first_held),
    )
    .await;
    tx.commit().await.unwrap();
    let mut tx = db.worker.begin().await.unwrap();
    record_event(
        &mut tx,
        id,
        "status_change",
        ("waiting", "expired"),
        None,
        None,
    )
    .await;
    tx.commit().await.unwrap();

    // Expired.
    let mut tx = db.worker.begin().await.unwrap();
    let used = insert_payment_record(&mut *tx, &id_used()).await.unwrap();
    record_event(
        &mut tx,
        id,
        "order_id_used",
        ("expired", "expired"),
        None,
        Some(used),
    )
    .await;
    tx.commit().await.unwrap();
    let mut tx = db.worker.begin().await.unwrap();
    let late_held = insert_payment_record(&mut *tx, &held()).await.unwrap();
    record_event(
        &mut tx,
        id,
        "payment_held",
        ("expired", "expired"),
        None,
        Some(late_held),
    )
    .await;
    tx.commit().await.unwrap();
    let mut tx = db.worker.begin().await.unwrap();
    let paying = insert_payment_record(&mut *tx, &NewPaymentRecord::paying(&order, engine))
        .await
        .unwrap();
    record_event(
        &mut tx,
        id,
        "status_change",
        ("expired", "unsafe"),
        Some(paying),
        Some(paying),
    )
    .await;
    tx.commit().await.unwrap();

    // `Unsafe`, then finalized.
    for (old_status, new_status) in [
        ("unsafe", "unsafe"),
        ("unsafe", "finalized"),
        ("finalized", "finalized"),
    ] {
        if old_status != new_status {
            let mut tx = db.worker.begin().await.unwrap();
            record_event(
                &mut tx,
                id,
                "status_change",
                (old_status, new_status),
                Some(paying),
                Some(paying),
            )
            .await;
            tx.commit().await.unwrap();
            continue;
        }
        let mut tx = db.worker.begin().await.unwrap();
        let duplicate = insert_payment_record(&mut *tx, &second()).await.unwrap();
        record_event(
            &mut tx,
            id,
            "duplicate_payment",
            (old_status, new_status),
            Some(paying),
            Some(duplicate),
        )
        .await;
        let held_late = insert_payment_record(&mut *tx, &held()).await.unwrap();
        record_event(
            &mut tx,
            id,
            "illegal",
            (old_status, new_status),
            Some(paying),
            Some(held_late),
        )
        .await;
        let used = insert_payment_record(&mut *tx, &id_used()).await.unwrap();
        record_event(
            &mut tx,
            id,
            "order_id_used",
            (old_status, new_status),
            Some(paying),
            Some(used),
        )
        .await;
        tx.commit().await.unwrap();
    }
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, paying, true).await;
    record_event(
        &mut tx,
        id,
        "illegal",
        ("finalized", "finalized"),
        Some(paying),
        Some(paying),
    )
    .await;
    tx.commit().await.unwrap();

    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind::text FROM messages WHERE order_id = $1 ORDER BY sequence")
            .bind(Db(id))
            .fetch_all(&db.worker)
            .await
            .unwrap();
    assert_eq!(
        kinds,
        [
            "payment_held",
            "expired",
            "payment_held",
            "unsafe",
            "duplicate_payment",
            "finalized",
            "duplicate_payment"
        ]
    );
}

/// Message delivery, as the worker's dispatcher runs it: it claims a due message with
/// FOR UPDATE SKIP LOCKED, which skips a message another dispatcher holds, counts a failed
/// attempt and sets the next one, and marks a delivered message.
#[tokio::test]
async fn the_dispatcher_claims_retries_and_delivers_a_message() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await;
    let mut tx = db.http.begin(app.id).await.unwrap();
    for _ in ["first", "second"] {
        sqlx::query(
            "INSERT INTO messages (event_id, app_id, kind, body) VALUES ($1, $2, 'wallet_linked', '{}')",
        )
        .bind(Uuid::now_v7())
        .bind(Db(app.id))
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    let claim = "SELECT event_id FROM messages WHERE delivered_at IS NULL AND next_attempt_at <= now() \
                 ORDER BY next_attempt_at, event_id LIMIT 1 FOR UPDATE SKIP LOCKED";
    let mut first = db.worker.begin().await.unwrap();
    let claimed: Uuid = sqlx::query_scalar(claim)
        .fetch_one(&mut *first)
        .await
        .unwrap();
    let mut second = db.worker.begin().await.unwrap();
    let other: Uuid = sqlx::query_scalar(claim)
        .fetch_one(&mut *second)
        .await
        .unwrap();
    assert_ne!(claimed, other);
    sqlx::query(
        "UPDATE messages SET attempts = attempts + 1, next_attempt_at = now() + interval '1 minute' \
         WHERE event_id = $1",
    )
    .bind(claimed)
    .execute(&mut *first)
    .await
    .unwrap();
    first.commit().await.unwrap();
    sqlx::query(
        "UPDATE messages SET attempts = attempts + 1, delivered_at = now() WHERE event_id = $1",
    )
    .bind(other)
    .execute(&mut *second)
    .await
    .unwrap();
    second.commit().await.unwrap();
    let states: Vec<(i32, bool)> = sqlx::query_as(
        "SELECT attempts, delivered_at IS NOT NULL FROM messages WHERE event_id = ANY($1) \
         ORDER BY delivered_at NULLS FIRST",
    )
    .bind(vec![claimed, other])
    .fetch_all(&db.worker)
    .await
    .unwrap();
    assert_eq!(states, [(1, false), (1, true)]);
}

/// A rotation commits in one transaction, and the HTTP role then creates an order on the new
/// checkout contract.
#[tokio::test]
async fn an_order_on_the_contract_a_rotation_put_in_use_commits() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let mut tx = db.worker.begin().await.unwrap();
    let next = insert_contract(&mut *tx, CHAIN, unique_address())
        .await
        .unwrap();
    set_contract_time(&mut *tx, next, ContractTime::Verified)
        .await
        .unwrap();
    set_contract_time(&mut *tx, engine.contract_id, ContractTime::Retired)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    create_order(
        &db,
        &NewOrder {
            contract_id: next,
            ..NewOrder::purchase(app, engine)
        },
    )
    .await;
}
