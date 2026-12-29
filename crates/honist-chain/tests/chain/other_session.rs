//! Another session's write that meets the reader's. An order that another session changes between
//! the reader's read of it and the reader's update is not written: the record stays not applied,
//! the poll raises nothing for it, and the next poll applies it to the order as it is now. A
//! deadlock with another session ends the poll as a lock wait does, with the `lock_timeout`
//! alert, and stores nothing.
//!
//! Each test holds the other session's transaction open on the order's row until the reader waits
//! for that row's lock, which the test reads from `pg_locks`.

use std::time::Duration;

use honist_chain::{LOCK_TIMEOUT, Polled};
use honist_db::{Db, WORKER_ROLE};
use sqlx::AssertSqlSafe;

use crate::support::alerts::Alerts;
use crate::support::checkout::{order_paid, paying_transfer};
use crate::support::poll_waiting;
use crate::support::shop::{InUse, Shop, names};

/// The reader's statement that waits for the order's row: the update of the one write path.
const ORDER_UPDATE: &str = "UPDATE orders";

/// The reader's `deadlock_timeout` in the deadlock test: below `LOCK_TIMEOUT`, so the reader looks
/// for a deadlock before its lock wait runs out, and long enough for the test's session to ask
/// for the reader's row first.
const READER_DEADLOCK_TIMEOUT: Duration = LOCK_TIMEOUT.checked_div(2).expect("half");

/// The test session's `deadlock_timeout`: far past the reader's, so the reader finds the deadlock.
const HOLDER_DEADLOCK_TIMEOUT: Duration = Duration::from_secs(20);

async fn kinds(shop: &Shop, order: &crate::support::orders::Order) -> Vec<String> {
    shop.db
        .messages(order.id)
        .await
        .into_iter()
        .map(|message| message.kind)
        .collect()
}

/// The order waits and its payment is mined, a held one when `held`. Another session expires the
/// order and commits once the reader's update waits for the order's row.
async fn expired_during_the_write(held: bool) {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let run = if held {
        shop.fake_held(&order).await
    } else {
        shop.fake_pay(&order).await
    };
    let other = shop.db.status_change(order.id, "expired").await;

    let (db, reader) = shop.db_and_reader();
    let (polled, ()) = poll_waiting(reader, db, ORDER_UPDATE, async {
        other.commit().await.expect("commit");
    })
    .await;
    assert_eq!(polled, Polled::Idle);
    assert_eq!(alerts.take(), vec![]);
    assert_eq!(shop.db.order(order.id).await.status, "expired");
    assert!(!shop.record_of(run.transaction).await.applied);

    shop.reader().poll().await.expect("poll");
    let record = shop.record_of(run.transaction).await;
    assert!(record.applied);
    if held {
        assert_eq!(kinds(&shop, &order).await, vec!["expired", "payment_held"]);
        let raised = alerts.take();
        assert_eq!(names(&raised), vec!["token_transfer_missing"]);
        assert_eq!(raised[0].field("record"), record.id.to_string());
    } else {
        assert_eq!(shop.db.order(order.id).await.status, "unsafe");
        assert_eq!(kinds(&shop, &order).await, vec!["expired", "unsafe"]);
        assert_eq!(alerts.take(), vec![]);
    }
}

#[tokio::test]
async fn a_payment_for_an_order_another_session_expired_during_the_write_pays_it_next_poll() {
    expired_during_the_write(false).await;
}

#[tokio::test]
async fn a_held_payment_for_an_order_another_session_expired_during_the_write_alerts_once() {
    expired_during_the_write(true).await;
}

/// The check applies a payment whose order appeared after the payment was stored. The test's
/// session holds the payment record's row, so the reader's update of the order, which locks the
/// order's row, waits for the record's row. The test's session then asks for the order's row.
#[tokio::test]
async fn a_deadlock_with_another_session_ends_the_poll_with_a_lock_timeout_alert() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let terms = shop.terms().await;
    let payer = shop.checkout.payer;
    let paid = shop
        .fake
        .run(
            &shop.chain.anvil,
            vec![order_paid(&terms, payer), paying_transfer(&terms, payer)],
        )
        .await;
    shop.poll().await;
    assert_eq!(names(&alerts.take()), vec!["payment_for_unknown_order_id"]);
    let order = shop.order_for(&terms).await;
    let record = shop.record_of(paid.transaction).await;
    sqlx::query(AssertSqlSafe(format!(
        "ALTER ROLE {WORKER_ROLE} IN DATABASE {} SET deadlock_timeout = '{}ms'",
        shop.db.name(),
        READER_DEADLOCK_TIMEOUT.as_millis()
    )))
    .execute(&shop.db.superuser)
    .await
    .expect("the reader's deadlock_timeout");
    shop.restart().await;

    let mut holder = shop.db.superuser.begin().await.expect("begin");
    sqlx::query(AssertSqlSafe(format!(
        "SET LOCAL deadlock_timeout = '{}ms'",
        HOLDER_DEADLOCK_TIMEOUT.as_millis()
    )))
    .execute(&mut *holder)
    .await
    .expect("the holder's deadlock_timeout");
    sqlx::query("SELECT id FROM payment_records WHERE id = $1 FOR UPDATE")
        .bind(record.id)
        .execute(&mut *holder)
        .await
        .expect("hold the record's row");
    let (db, reader) = shop.db_and_reader();
    let (polled, ()) = poll_waiting(reader, db, ORDER_UPDATE, async {
        sqlx::query("SELECT id FROM orders WHERE id = $1 FOR UPDATE")
            .bind(Db(order.id))
            .execute(&mut *holder)
            .await
            .expect("the order's row once the reader lets go");
        holder.rollback().await.expect("let go");
    })
    .await;
    assert_eq!(polled, Polled::Idle);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["lock_timeout"]);
    assert_eq!(raised[0].field("waited"), "records");
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert!(!shop.record_of(paid.transaction).await.applied);

    shop.reader().poll().await.expect("poll");
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    assert_eq!(alerts.take(), vec![]);
}
