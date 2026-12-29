//! An order's status, its payment record, its history, and its messages cannot disagree
//! (docs/data-model.md, "Order status" and "One write path"). Every test here writes as
//! `honist_worker`, the role of chain reading.

use honist_checkout::OrderId;
use honist_db::Db;
use honist_order::{ChainFact, OrderMessage, OrderStatus, Outcome, transition};

use crate::support::{
    CREATED_BLOCK, Engine, NewHistory, NewOrder, NewPaymentRecord, SNAPSHOT_LEVELS, TestDb,
    begin_at, change_order, constraint, create_order, insert_called_for_message, insert_history,
    insert_message, insert_order, insert_payment_record, mark_dropped, pay, seed_bare_app,
    seed_engine, unique_address, unique_hash, update_order, wait_until_blocked,
};

const STATUSES: [OrderStatus; 4] = [
    OrderStatus::Waiting,
    OrderStatus::Unsafe,
    OrderStatus::Finalized,
    OrderStatus::Expired,
];

const FACTS: [ChainFact; 7] = [
    ChainFact::MatchingPayment,
    ChainFact::PaymentDropped,
    ChainFact::DeadlinePassedAtSafe,
    ChainFact::OrderIdUsed,
    ChainFact::PaymentFinalized,
    ChainFact::SecondMatchingPayment,
    ChainFact::HeldPayment,
];

/// The status grid of docs/data-model.md has 4 statuses times 7 facts.
const GRID_CELLS: usize = 28;

fn status_label(status: OrderStatus) -> &'static str {
    match status {
        OrderStatus::Waiting => "waiting",
        OrderStatus::Unsafe => "unsafe",
        OrderStatus::Finalized => "finalized",
        OrderStatus::Expired => "expired",
    }
}

fn message_label(message: OrderMessage) -> &'static str {
    match message {
        OrderMessage::Unsafe => "unsafe",
        OrderMessage::Finalized => "finalized",
        OrderMessage::Reversed => "reversed",
        OrderMessage::Expired(_) => "expired",
        OrderMessage::DuplicatePayment => "duplicate_payment",
        OrderMessage::PaymentHeld => "payment_held",
    }
}

/// The history row the engine writes for `fact` reaching an order in `status`, as event, old
/// status, and new status, or none when the grid records nothing.
fn history_row(
    status: OrderStatus,
    fact: ChainFact,
) -> Option<(&'static str, OrderStatus, OrderStatus)> {
    match transition(status, fact) {
        Err(_) => Some(("illegal", status, status)),
        Ok(outcome) => match outcome {
            Outcome::Move(_) => Some((
                "status_change",
                status,
                outcome.new_status().expect("a move has a new status"),
            )),
            Outcome::NoChange => None,
            Outcome::NoChangeAlert => match fact {
                ChainFact::OrderIdUsed => Some(("order_id_used", status, status)),
                ChainFact::MatchingPayment
                | ChainFact::PaymentDropped
                | ChainFact::DeadlinePassedAtSafe
                | ChainFact::PaymentFinalized
                | ChainFact::SecondMatchingPayment
                | ChainFact::HeldPayment => {
                    panic!("{status:?} {fact:?}: an alert with no history event")
                }
            },
            Outcome::DuplicatePayment => Some(("duplicate_payment", status, status)),
            Outcome::PaymentHeld => Some(("payment_held", status, status)),
        },
    }
}

/// Whether the grid ever changes an order from `from` to `to`: through a move, or, for the
/// same status, through an event recorded with no move.
fn grid_allows(from: OrderStatus, to: OrderStatus) -> bool {
    FACTS
        .into_iter()
        .any(|fact| history_row(from, fact).is_some_and(|(_, old, new)| old == from && new == to))
}

/// A purchase order, as the HTTP role creates it.
async fn waiting_order(db: &TestDb, engine: Engine) -> NewOrder {
    let app = seed_bare_app(db).await;
    let order = NewOrder::purchase(app, engine);
    create_order(db, &order).await;
    order
}

/// An order brought to `status` along the grid, and the payment record it points at.
async fn order_in(db: &TestDb, engine: Engine, status: OrderStatus) -> (NewOrder, Option<i64>) {
    let order = waiting_order(db, engine).await;
    let record = match status {
        OrderStatus::Waiting => None,
        OrderStatus::Expired => {
            let mut tx = db.worker.begin().await.unwrap();
            change_order(&mut tx, order.id, "status_change", "expired", None)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            None
        }
        OrderStatus::Unsafe | OrderStatus::Finalized => {
            let record = pay(db, &order, engine).await;
            if status == OrderStatus::Finalized {
                let mut tx = db.worker.begin().await.unwrap();
                change_order(
                    &mut tx,
                    order.id,
                    "status_change",
                    "finalized",
                    Some(record),
                )
                .await
                .unwrap();
                tx.commit().await.unwrap();
            }
            Some(record)
        }
    };
    (order, record)
}

async fn insert_record(
    conn: &mut sqlx::PgConnection,
    record: &NewPaymentRecord,
    dropped: bool,
) -> i64 {
    let id = insert_payment_record(&mut *conn, record).await.unwrap();
    if dropped {
        mark_dropped(conn, id, true).await;
    }
    id
}

/// Rule 19: all sixteen pairs of statuses, against `honist_order::transition`.
#[tokio::test]
async fn a_status_moves_only_along_the_grid() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let mut allowed = Vec::new();
    for from in STATUSES {
        for to in STATUSES {
            let (order, record) = order_in(&db, engine, from).await;
            let mut tx = db.worker.begin().await.unwrap();
            let to_record = match to {
                OrderStatus::Unsafe | OrderStatus::Finalized => Some(match record {
                    Some(record) => record,
                    None => {
                        insert_record(&mut tx, &NewPaymentRecord::paying(&order, engine), false)
                            .await
                    }
                }),
                OrderStatus::Waiting | OrderStatus::Expired => None,
            };
            let result = update_order(&mut *tx, order.id, status_label(to), to_record).await;
            if grid_allows(from, to) {
                result.unwrap_or_else(|e| panic!("{from:?} to {to:?}: {e}"));
                allowed.push((from, to));
            } else {
                assert_eq!(
                    constraint(result),
                    "orders_status_step",
                    "{from:?} to {to:?}"
                );
            }
        }
    }
    // The five moves of the grid, and an update that keeps any status.
    assert_eq!(allowed.len(), 5 + STATUSES.len());
}

/// Rule 16: an order is `unsafe` or finalized exactly when it points at a payment record, and its
/// payer is set exactly then and is that record's payer.
#[tokio::test]
async fn an_unsafe_order_points_at_a_record_and_carries_its_payer() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    let record = insert_record(&mut tx, &NewPaymentRecord::paying(&order, engine), false).await;
    tx.commit().await.unwrap();
    let set =
        |status: &'static str, record: Option<i64>, payer: Option<alloy_primitives::Address>| {
            let pool = db.worker.clone();
            let id = order.id;
            async move {
                sqlx::query(
                    "UPDATE orders SET status = $2::order_status, sequence = sequence + 1, \
                     payment_record_id = $3, payer = $4 WHERE id = $1",
                )
                .bind(Db(id))
                .bind(status)
                .bind(record)
                .bind(payer.map(Db))
                .execute(&pool)
                .await
            }
        };
    let payer: Db<alloy_primitives::Address> =
        sqlx::query_scalar("SELECT payer FROM payment_records WHERE id = $1")
            .bind(record)
            .fetch_one(&db.worker)
            .await
            .unwrap();
    for (status, with_record, with_payer, refused_by) in [
        ("unsafe", None, None, "orders_unsafe_has_record"),
        (
            "waiting",
            Some(record),
            Some(payer.0),
            "orders_unsafe_has_record",
        ),
        ("unsafe", Some(record), None, "orders_payer_with_record"),
        ("waiting", None, Some(payer.0), "orders_payer_with_record"),
        (
            "unsafe",
            Some(record),
            Some(unique_address()),
            "orders_payment_record_fkey",
        ),
    ] {
        assert_eq!(
            constraint(set(status, with_record, with_payer).await),
            refused_by,
            "{status} {with_record:?} {with_payer:?}"
        );
    }
    let mut tx = db.worker.begin().await.unwrap();
    change_order(&mut tx, order.id, "status_change", "unsafe", Some(record))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let stored: (String, Option<i64>, Option<Db<alloy_primitives::Address>>) =
        sqlx::query_as("SELECT status::text, payment_record_id, payer FROM orders WHERE id = $1")
            .bind(Db(order.id))
            .fetch_one(&db.worker)
            .await
            .unwrap();
    assert_eq!(stored, ("unsafe".to_owned(), Some(record), Some(payer)));
}

/// Rule 17: an order points only at a payment record whose terms digest is the order's.
#[tokio::test]
async fn an_order_points_only_at_a_record_with_its_terms_digest() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    let other_terms = NewPaymentRecord {
        terms_digest: unique_hash(),
        ..NewPaymentRecord::paying(&order, engine)
    };
    let record = insert_record(&mut tx, &other_terms, false).await;
    assert_eq!(
        constraint(update_order(&mut *tx, order.id, "unsafe", Some(record)).await),
        "orders_payment_record_fkey"
    );
    drop(tx);
    pay(&db, &order, engine).await;
}

/// Rule 18: when an order starts pointing at a record, by becoming `unsafe` or by moving to a
/// replacement record, that record is live and has its transfer.
#[tokio::test]
async fn an_order_starts_pointing_only_at_a_live_record_with_its_transfer() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let without_transfer = |order: &NewOrder| NewPaymentRecord {
        transfer_log_index: None,
        ..NewPaymentRecord::paying(order, engine)
    };

    // Becoming `unsafe`, from waiting and from expired.
    for from in [OrderStatus::Waiting, OrderStatus::Expired] {
        let (order, _) = order_in(&db, engine, from).await;
        for (record, dropped, refused_by) in [
            (
                NewPaymentRecord::paying(&order, engine),
                true,
                "orders_record_live",
            ),
            (
                without_transfer(&order),
                false,
                "orders_record_has_transfer",
            ),
        ] {
            let mut tx = db.worker.begin().await.unwrap();
            let id = insert_record(&mut tx, &record, dropped).await;
            assert_eq!(
                constraint(update_order(&mut *tx, order.id, "unsafe", Some(id)).await),
                refused_by,
                "{from:?}"
            );
        }
        pay_from(&db, &order, engine).await;
    }

    // Moving to a replacement record while `unsafe`.
    let (order, first) = order_in(&db, engine, OrderStatus::Unsafe).await;
    for (record, dropped, refused_by) in [
        (
            NewPaymentRecord::paying(&order, engine),
            true,
            "orders_record_live",
        ),
        (
            without_transfer(&order),
            false,
            "orders_record_has_transfer",
        ),
    ] {
        let mut tx = db.worker.begin().await.unwrap();
        let id = insert_record(&mut tx, &record, dropped).await;
        assert_eq!(
            constraint(update_order(&mut *tx, order.id, "unsafe", Some(id)).await),
            refused_by
        );
    }
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, first.expect("an unsafe order has a record"), true).await;
    // The order still points at its dropped record, which it did not start pointing at now.
    change_order(&mut tx, order.id, "record_dropped", "unsafe", first)
        .await
        .unwrap();
    let replacement =
        insert_record(&mut tx, &NewPaymentRecord::paying(&order, engine), false).await;
    change_order(
        &mut tx,
        order.id,
        "record_restored",
        "unsafe",
        Some(replacement),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// A record without its transfer never pays an order, also once the engine has applied it, which
/// it does when it records the held payment.
#[tokio::test]
async fn an_applied_record_without_its_transfer_pays_no_order() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    let held = NewPaymentRecord {
        transfer_log_index: None,
        ..NewPaymentRecord::paying(&order, engine)
    };
    let held = insert_record(&mut tx, &held, false).await;
    sqlx::query("UPDATE payment_records SET applied_at = now() WHERE id = $1")
        .bind(held)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        constraint(update_order(&mut *tx, order.id, "unsafe", Some(held)).await),
        "orders_record_has_transfer"
    );
}

/// An order points only at a payment record that names the order's id, when it becomes `unsafe` and
/// when it moves to a replacement record while `unsafe`.
#[tokio::test]
async fn an_order_points_only_at_a_record_that_names_it() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let names_another = |order: &NewOrder| NewPaymentRecord {
        order_id: OrderId::new_v7(),
        ..NewPaymentRecord::paying(order, engine)
    };
    let order = waiting_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    let other = insert_record(&mut tx, &names_another(&order), false).await;
    assert_eq!(
        constraint(update_order(&mut *tx, order.id, "unsafe", Some(other)).await),
        "orders_record_names_order"
    );
    drop(tx);
    pay_from(&db, &order, engine).await;

    let (order, first) = unsafe_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, first, true).await;
    let other = insert_record(&mut tx, &names_another(&order), false).await;
    assert_eq!(
        constraint(update_order(&mut *tx, order.id, "unsafe", Some(other)).await),
        "orders_record_names_order"
    );
}

/// Two orders never share a terms digest, in one app or in two, so a payment record matches one
/// order only and pays it once.
#[tokio::test]
async fn two_orders_never_share_a_terms_digest() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let (paid, _) = unsafe_order(&db, engine).await;
    for app in [paid.app, seed_bare_app(&db).await.id] {
        let payout: Db<alloy_primitives::Address> =
            sqlx::query_scalar("SELECT payout_wallet FROM apps WHERE id = $1")
                .bind(Db(app))
                .fetch_one(&db.worker)
                .await
                .unwrap();
        let copy = NewOrder {
            id: OrderId::new_v7(),
            app,
            receiver: payout.0,
            request_id: unique_hash().to_string(),
            ..paid.clone()
        };
        let mut tx = db.http.begin(app).await.unwrap();
        assert_eq!(
            constraint(insert_order(&mut *tx, &copy).await),
            "orders_one_per_terms_digest"
        );
    }
}

/// Moves `order` to `unsafe` with a fresh record that carries its terms.
async fn pay_from(db: &TestDb, order: &NewOrder, engine: Engine) {
    let mut tx = db.worker.begin().await.unwrap();
    let record = insert_record(&mut tx, &NewPaymentRecord::paying(order, engine), false).await;
    change_order(&mut tx, order.id, "status_change", "unsafe", Some(record))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Rule 20: every update raises the sequence by exactly one.
#[tokio::test]
async fn every_update_raises_the_sequence_by_exactly_one() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    for step in [0, 2] {
        let mut tx = db.worker.begin().await.unwrap();
        let result = sqlx::query(
            "UPDATE orders SET status = 'expired', sequence = sequence + $2 WHERE id = $1",
        )
        .bind(Db(order.id))
        .bind(step)
        .execute(&mut *tx)
        .await;
        assert_eq!(constraint(result), "orders_sequence_step", "+{step}");
    }
    let mut tx = db.worker.begin().await.unwrap();
    assert_eq!(
        change_order(&mut tx, order.id, "status_change", "expired", None)
            .await
            .unwrap(),
        1
    );
    tx.commit().await.unwrap();
}

/// Rule 20: a history row carries the order's current sequence and status when it is inserted,
/// and at commit every update has the history row of its sequence with its two statuses.
#[tokio::test]
async fn every_update_has_its_history_row_at_commit() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    let expired = |sequence: i64, old_status: &'static str, new_status: &'static str| NewHistory {
        app: order.app,
        order: order.id,
        sequence,
        event: "status_change",
        old_status,
        new_status,
        payment_record_id: None,
        block_number: Some(CREATED_BLOCK),
    };

    // An update with no history row, or with a row whose old status is not the order's.
    let mut tx = db.worker.begin().await.unwrap();
    update_order(&mut *tx, order.id, "expired", None)
        .await
        .unwrap();
    assert_eq!(constraint(tx.commit().await), "orders_update_has_history");
    let mut tx = db.worker.begin().await.unwrap();
    update_order(&mut *tx, order.id, "expired", None)
        .await
        .unwrap();
    insert_history(&mut *tx, &expired(1, "unsafe", "expired"))
        .await
        .unwrap();
    insert_called_for_message(&mut *tx, order.id, 1)
        .await
        .unwrap();
    assert_eq!(constraint(tx.commit().await), "orders_update_has_history");

    // An update of the sequence alone, as a held or a second payment writes, needs its row too.
    let mut tx = db.worker.begin().await.unwrap();
    sqlx::query("UPDATE orders SET sequence = sequence + 1 WHERE id = $1")
        .bind(Db(order.id))
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(constraint(tx.commit().await), "orders_update_has_history");

    // A history row that does not carry the order's current sequence or status.
    for (row, refused_by) in [
        (
            expired(2, "waiting", "expired"),
            "order_history_current_sequence",
        ),
        (
            expired(1, "expired", "unsafe"),
            "order_history_current_status",
        ),
    ] {
        let mut tx = db.worker.begin().await.unwrap();
        update_order(&mut *tx, order.id, "expired", None)
            .await
            .unwrap();
        assert_eq!(
            constraint(insert_history(&mut *tx, &row).await),
            refused_by,
            "{row:?}"
        );
    }

    // Two updates in one transaction need a history row each.
    let mut tx = db.worker.begin().await.unwrap();
    update_order(&mut *tx, order.id, "expired", None)
        .await
        .unwrap();
    update_order(&mut *tx, order.id, "expired", None)
        .await
        .unwrap();
    insert_history(
        &mut *tx,
        &NewHistory {
            event: "order_id_used",
            ..expired(2, "expired", "expired")
        },
    )
    .await
    .unwrap();
    assert_eq!(constraint(tx.commit().await), "orders_update_has_history");

    // Another order's row of the same sequence and statuses is not this order's row.
    let other = waiting_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    change_order(&mut tx, other.id, "status_change", "expired", None)
        .await
        .unwrap();
    update_order(&mut *tx, order.id, "expired", None)
        .await
        .unwrap();
    assert_eq!(constraint(tx.commit().await), "orders_update_has_history");

    let mut tx = db.worker.begin().await.unwrap();
    change_order(&mut tx, order.id, "status_change", "expired", None)
        .await
        .unwrap();
    change_order(&mut tx, order.id, "order_id_used", "expired", None)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Two updates with the same statuses need a row each, not one row between them.
    let mut tx = db.worker.begin().await.unwrap();
    update_order(&mut *tx, order.id, "expired", None)
        .await
        .unwrap();
    update_order(&mut *tx, order.id, "expired", None)
        .await
        .unwrap();
    insert_history(
        &mut *tx,
        &NewHistory {
            event: "order_id_used",
            ..expired(4, "expired", "expired")
        },
    )
    .await
    .unwrap();
    assert_eq!(constraint(tx.commit().await), "orders_update_has_history");
}

/// Rule 20: a history row has the event status_change exactly when its two statuses differ.
#[tokio::test]
async fn a_history_row_is_a_status_change_exactly_when_its_statuses_differ() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    for (event, new_status) in [("status_change", "waiting"), ("record_dropped", "expired")] {
        let mut tx = db.worker.begin().await.unwrap();
        update_order(&mut *tx, order.id, new_status, None)
            .await
            .unwrap();
        let row = NewHistory {
            app: order.app,
            order: order.id,
            sequence: 1,
            event,
            old_status: "waiting",
            new_status,
            payment_record_id: None,
            block_number: Some(CREATED_BLOCK),
        };
        assert_eq!(
            constraint(insert_history(&mut *tx, &row).await),
            "order_history_status_change_check",
            "{event}"
        );
    }
    let mut tx = db.worker.begin().await.unwrap();
    change_order(&mut tx, order.id, "payment_held", "waiting", None)
        .await
        .unwrap();
    change_order(&mut tx, order.id, "status_change", "expired", None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Rule 21: an order message reports an existing history row, with the kind that row calls for.
#[tokio::test]
async fn an_order_message_has_the_kind_its_history_row_calls_for() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    assert_eq!(
        constraint(insert_message(&mut *tx, order.app, "expired", Some(order.id), Some(1)).await),
        "messages_order_history_fkey"
    );
    drop(tx);
    for (event, status, wrong_kind) in [
        ("status_change", "expired", "unsafe"),
        ("record_dropped", "waiting", "reversed"),
        ("payment_held", "waiting", "duplicate_payment"),
    ] {
        let mut tx = db.worker.begin().await.unwrap();
        update_order(&mut *tx, order.id, status, None)
            .await
            .unwrap();
        insert_history(
            &mut *tx,
            &NewHistory {
                app: order.app,
                order: order.id,
                sequence: 1,
                event,
                old_status: "waiting",
                new_status: status,
                payment_record_id: None,
                block_number: Some(CREATED_BLOCK),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            constraint(
                insert_message(&mut *tx, order.app, wrong_kind, Some(order.id), Some(1)).await
            ),
            "messages_order_history_fkey",
            "{event} {wrong_kind}"
        );
    }
    let mut tx = db.worker.begin().await.unwrap();
    update_order(&mut *tx, order.id, "expired", None)
        .await
        .unwrap();
    insert_history(
        &mut *tx,
        &NewHistory {
            app: order.app,
            order: order.id,
            sequence: 1,
            event: "status_change",
            old_status: "waiting",
            new_status: "expired",
            payment_record_id: None,
            block_number: Some(CREATED_BLOCK),
        },
    )
    .await
    .unwrap();
    insert_message(&mut *tx, order.app, "expired", Some(order.id), Some(1))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Rule 21: at commit, every history row that calls for a message has it.
#[tokio::test]
async fn a_history_row_that_calls_for_a_message_has_it_at_commit() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    let row = |event: &'static str, new_status: &'static str| NewHistory {
        app: order.app,
        order: order.id,
        sequence: 1,
        event,
        old_status: "waiting",
        new_status,
        payment_record_id: None,
        block_number: Some(CREATED_BLOCK),
    };
    for (event, status) in [("status_change", "expired"), ("payment_held", "waiting")] {
        let mut tx = db.worker.begin().await.unwrap();
        update_order(&mut *tx, order.id, status, None)
            .await
            .unwrap();
        insert_history(&mut *tx, &row(event, status)).await.unwrap();
        assert_eq!(
            constraint(tx.commit().await),
            "order_history_has_message",
            "{event}"
        );
    }
    // Another order's message of the same sequence is not this row's message.
    let other = waiting_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    change_order(&mut tx, other.id, "status_change", "expired", None)
        .await
        .unwrap();
    update_order(&mut *tx, order.id, "expired", None)
        .await
        .unwrap();
    insert_history(&mut *tx, &row("status_change", "expired"))
        .await
        .unwrap();
    assert_eq!(constraint(tx.commit().await), "order_history_has_message");

    // Nor is the order's message of another sequence.
    let mut tx = db.worker.begin().await.unwrap();
    change_order(&mut tx, order.id, "payment_held", "waiting", None)
        .await
        .unwrap();
    update_order(&mut *tx, order.id, "expired", None)
        .await
        .unwrap();
    insert_history(
        &mut *tx,
        &NewHistory {
            sequence: 2,
            ..row("status_change", "expired")
        },
    )
    .await
    .unwrap();
    assert_eq!(constraint(tx.commit().await), "order_history_has_message");

    // A row that calls for no message commits without one.
    let mut tx = db.worker.begin().await.unwrap();
    update_order(&mut *tx, order.id, "waiting", None)
        .await
        .unwrap();
    insert_history(&mut *tx, &row("illegal", "waiting"))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Rule 21: the message each history row calls for, over the 28 cells of the grid, is the one
/// `honist_order::Outcome::message` gives.
#[tokio::test]
async fn the_message_each_history_row_calls_for_follows_the_grid() {
    let db = TestDb::new().await;
    let mut cells = 0;
    for status in STATUSES {
        for fact in FACTS {
            cells += 1;
            let expected = transition(status, fact)
                .ok()
                .and_then(Outcome::message)
                .map(message_label);
            let called_for = match history_row(status, fact) {
                None => None,
                Some((event, old, new)) => sqlx::query_scalar::<_, Option<String>>(
                    "SELECT order_message_kind($1::order_history_event, $2::order_status, \
                         $3::order_status)::text",
                )
                .bind(event)
                .bind(status_label(old))
                .bind(status_label(new))
                .fetch_one(&db.worker)
                .await
                .unwrap(),
            };
            assert_eq!(called_for.as_deref(), expected, "{status:?} {fact:?}");
        }
    }
    assert_eq!(cells, GRID_CELLS);
    // The reorg events, which the grid does not list, call for no message.
    for event in ["record_dropped", "record_restored"] {
        let called_for: Option<String> = sqlx::query_scalar(
            "SELECT order_message_kind($1::order_history_event, 'unsafe', 'unsafe')::text",
        )
        .bind(event)
        .fetch_one(&db.worker)
        .await
        .unwrap();
        assert_eq!(called_for, None, "{event}");
    }
}

/// A history row has a sequence of at least 1: an order starts at sequence 0, and its first
/// update writes row 1. An order never updated takes no row at sequence 0, such as a status
/// change from `unsafe` to waiting, which would call for a `reversed` message.
#[tokio::test]
async fn a_history_row_has_a_sequence_of_at_least_one() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    let reversed = NewHistory {
        app: order.app,
        order: order.id,
        sequence: 0,
        event: "status_change",
        old_status: "unsafe",
        new_status: "waiting",
        payment_record_id: None,
        block_number: Some(CREATED_BLOCK),
    };
    assert_eq!(
        constraint(insert_history(&mut *tx, &reversed).await),
        "order_history_sequence_positive"
    );
    drop(tx);
    let mut tx = db.worker.begin().await.unwrap();
    assert_eq!(
        change_order(&mut tx, order.id, "status_change", "expired", None)
            .await
            .unwrap(),
        1
    );
    tx.commit().await.unwrap();
}

/// An `unsafe` order and the record it points at.
async fn unsafe_order(db: &TestDb, engine: Engine) -> (NewOrder, i64) {
    let (order, record) = order_in(db, engine, OrderStatus::Unsafe).await;
    (order, record.expect("an unsafe order has a record"))
}

/// Commits a dropped record that no order points at, so a check that looks at the wrong record
/// finds a dropped one.
async fn commit_unrelated_dropped_record(db: &TestDb, engine: Engine) {
    let mut tx = db.worker.begin().await.unwrap();
    insert_record(&mut tx, &NewPaymentRecord::new(engine), true).await;
    tx.commit().await.unwrap();
}

/// At commit no `unsafe` order points at a dropped payment record (docs/data-model.md, "Reorg
/// recovery" and "One transaction per block"): not after a drop alone, nor after a drop with its
/// history row and the order still `unsafe`, nor when the order starts pointing at a live record
/// that the same transaction then drops.
#[tokio::test]
async fn no_unsafe_order_points_at_a_dropped_record_at_commit() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let (order, record) = unsafe_order(&db, engine).await;

    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, record, true).await;
    assert_eq!(constraint(tx.commit().await), "orders_unsafe_record_live");

    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, record, true).await;
    change_order(&mut tx, order.id, "record_dropped", "unsafe", Some(record))
        .await
        .unwrap();
    assert_eq!(constraint(tx.commit().await), "orders_unsafe_record_live");

    let waiting = waiting_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    let paying = insert_record(&mut tx, &NewPaymentRecord::paying(&waiting, engine), false).await;
    change_order(&mut tx, waiting.id, "status_change", "unsafe", Some(paying))
        .await
        .unwrap();
    mark_dropped(&mut tx, paying, true).await;
    assert_eq!(constraint(tx.commit().await), "orders_unsafe_record_live");
}

/// A reorg that drops an `unsafe` order's record commits when it moves the order back to waiting,
/// with its history row and `reversed` message, before or after the drop, or when it points the
/// order at a live replacement record with the same payer and terms digest.
#[tokio::test]
async fn a_reorg_that_moves_the_unsafe_order_off_its_dropped_record_commits() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    // An `unsafe` order the reorg leaves alone.
    unsafe_order(&db, engine).await;

    for drop_first in [true, false] {
        let (order, record) = unsafe_order(&db, engine).await;
        let mut tx = db.worker.begin().await.unwrap();
        if drop_first {
            mark_dropped(&mut tx, record, true).await;
        }
        let sequence = change_order(&mut tx, order.id, "status_change", "waiting", None)
            .await
            .unwrap();
        if !drop_first {
            mark_dropped(&mut tx, record, true).await;
        }
        tx.commit()
            .await
            .unwrap_or_else(|e| panic!("drop first {drop_first}: {e}"));
        let kind: String = sqlx::query_scalar(
            "SELECT kind::text FROM messages WHERE order_id = $1 AND sequence = $2",
        )
        .bind(Db(order.id))
        .bind(sequence)
        .fetch_one(&db.worker)
        .await
        .unwrap();
        assert_eq!(kind, "reversed", "drop first {drop_first}");
    }

    let order = waiting_order(&db, engine).await;
    let first = NewPaymentRecord::paying(&order, engine);
    let mut tx = db.worker.begin().await.unwrap();
    let first_id = insert_record(&mut tx, &first, false).await;
    change_order(&mut tx, order.id, "status_change", "unsafe", Some(first_id))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, first_id, true).await;
    // The same payment, moved to a replacement block.
    let replacement = NewPaymentRecord {
        block_hash: unique_hash(),
        ..first
    };
    let replacement_id = insert_record(&mut tx, &replacement, false).await;
    change_order(
        &mut tx,
        order.id,
        "record_dropped",
        "unsafe",
        Some(replacement_id),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// A record dropped and restored in one transaction, while its `unsafe` order still points at it,
/// commits: at commit the record is live.
#[tokio::test]
async fn a_record_restored_while_its_unsafe_order_points_at_it_commits() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    commit_unrelated_dropped_record(&db, engine).await;
    let (order, record) = unsafe_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, record, true).await;
    change_order(&mut tx, order.id, "record_dropped", "unsafe", Some(record))
        .await
        .unwrap();
    mark_dropped(&mut tx, record, false).await;
    change_order(&mut tx, order.id, "record_restored", "unsafe", Some(record))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// A finalized order whose record is dropped is the grid's illegal case: the engine records it,
/// stops reading the chain, and commits. A later restore of the record commits too.
#[tokio::test]
async fn a_finalized_order_whose_record_is_dropped_commits() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let (order, record) = order_in(&db, engine, OrderStatus::Finalized).await;
    let record = record.expect("a finalized order has a record");
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, record, true).await;
    change_order(&mut tx, order.id, "illegal", "finalized", Some(record))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, record, false).await;
    change_order(
        &mut tx,
        order.id,
        "record_restored",
        "finalized",
        Some(record),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// At commit, an `unsafe` order that went back to waiting left a dropped record: back to waiting
/// from a live record is refused, with or without `unsafe` again on the same record in the same
/// transaction, and so is a drop and a restore of the record around that pair. Another record
/// dropped does not count.
#[tokio::test]
async fn an_unsafe_order_goes_back_to_waiting_only_from_a_dropped_record() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    commit_unrelated_dropped_record(&db, engine).await;
    let (order, record) = unsafe_order(&db, engine).await;

    let mut tx = db.worker.begin().await.unwrap();
    change_order(&mut tx, order.id, "status_change", "waiting", None)
        .await
        .unwrap();
    assert_eq!(
        constraint(tx.commit().await),
        "orders_reversed_record_dropped"
    );

    for drop_and_restore in [false, true] {
        let mut tx = db.worker.begin().await.unwrap();
        if drop_and_restore {
            mark_dropped(&mut tx, record, true).await;
        }
        change_order(&mut tx, order.id, "status_change", "waiting", None)
            .await
            .unwrap();
        if drop_and_restore {
            mark_dropped(&mut tx, record, false).await;
        }
        change_order(&mut tx, order.id, "status_change", "unsafe", Some(record))
            .await
            .unwrap();
        assert_eq!(
            constraint(tx.commit().await),
            "orders_reversed_record_dropped",
            "drop and restore {drop_and_restore}"
        );
    }
}

/// A record dropped and later restored pays its order again: the reorg that drops it moves the
/// order back to waiting, and a later one that restores it moves the order to `unsafe` on the same
/// record, so the app gets `unsafe`, reversed, and `unsafe`.
#[tokio::test]
async fn a_restored_record_pays_its_order_again() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let (order, record) = unsafe_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, record, true).await;
    change_order(&mut tx, order.id, "record_dropped", "unsafe", Some(record))
        .await
        .unwrap();
    change_order(&mut tx, order.id, "status_change", "waiting", None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, record, false).await;
    change_order(&mut tx, order.id, "record_restored", "waiting", None)
        .await
        .unwrap();
    change_order(&mut tx, order.id, "status_change", "unsafe", Some(record))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind::text FROM messages WHERE order_id = $1 ORDER BY sequence")
            .bind(Db(order.id))
            .fetch_all(&db.worker)
            .await
            .unwrap();
    assert_eq!(kinds, ["unsafe", "reversed", "unsafe"]);
    assert_eq!(
        order_state(&db, order.id).await,
        ("unsafe".to_owned(), Some(record))
    );
}

/// A waiting order expires only while no live payment record carries its terms, with its transfer
/// or without one (a held payment), also once the engine has applied it. A dropped record with its
/// terms, a record of its id with other terms, and another order's live record do not hold it,
/// and a held payment that reaches an expired order leaves it expired.
#[tokio::test]
async fn an_order_expires_only_while_no_live_record_carries_its_terms() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let held = |order: &NewOrder| NewPaymentRecord {
        transfer_log_index: None,
        ..NewPaymentRecord::paying(order, engine)
    };
    for with_transfer in [true, false] {
        let order = waiting_order(&db, engine).await;
        let record = if with_transfer {
            NewPaymentRecord::paying(&order, engine)
        } else {
            held(&order)
        };
        let mut tx = db.worker.begin().await.unwrap();
        let id = insert_record(&mut tx, &record, false).await;
        // The engine applies a held payment when it records it, and the payment still holds the
        // order.
        sqlx::query("UPDATE payment_records SET applied_at = now() WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            constraint(update_order(&mut *tx, order.id, "expired", None).await),
            "orders_expired_no_live_record",
            "with transfer {with_transfer}"
        );
    }

    let order = waiting_order(&db, engine).await;
    let other = waiting_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    insert_record(&mut tx, &NewPaymentRecord::paying(&order, engine), true).await;
    let id_used = NewPaymentRecord {
        terms_digest: unique_hash(),
        ..NewPaymentRecord::paying(&order, engine)
    };
    insert_record(&mut tx, &id_used, false).await;
    insert_record(&mut tx, &NewPaymentRecord::paying(&other, engine), false).await;
    change_order(&mut tx, order.id, "status_change", "expired", None)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = db.worker.begin().await.unwrap();
    insert_record(&mut tx, &held(&order), false).await;
    change_order(&mut tx, order.id, "payment_held", "expired", None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// A record committed on its own, as the chain reader stores it before it matches it.
async fn commit_record(db: &TestDb, record: &NewPaymentRecord) -> i64 {
    let mut tx = db.worker.begin().await.unwrap();
    let id = insert_record(&mut tx, record, false).await;
    tx.commit().await.unwrap();
    id
}

/// An order's status and the payment record it points at, as committed.
async fn order_state(db: &TestDb, order: OrderId) -> (String, Option<i64>) {
    sqlx::query_as("SELECT status::text, payment_record_id FROM orders WHERE id = $1")
        .bind(Db(order))
        .fetch_one(&db.worker)
        .await
        .unwrap()
}

async fn is_dropped(db: &TestDb, record: i64) -> bool {
    sqlx::query_scalar("SELECT dropped_at IS NOT NULL FROM payment_records WHERE id = $1")
        .bind(record)
        .fetch_one(&db.worker)
        .await
        .unwrap()
}

/// A drop of a record and an order starting to point at it, at the same moment. The order's check
/// locks the record until its transaction ends, so the second of the two sees the first once it
/// has committed. The order first: the drop waits, and at commit is refused, because an `unsafe`
/// order points at the record. The drop first: the order's update waits, and is refused, because
/// the record is dropped.
#[tokio::test]
async fn a_drop_and_a_payment_of_one_record_at_the_same_moment_do_not_both_commit() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;

    let order = waiting_order(&db, engine).await;
    let record = commit_record(&db, &NewPaymentRecord::paying(&order, engine)).await;
    let mut paying = db.worker.begin().await.unwrap();
    change_order(
        &mut paying,
        order.id,
        "status_change",
        "unsafe",
        Some(record),
    )
    .await
    .unwrap();
    let worker = db.worker.clone();
    let dropping = tokio::spawn(async move {
        let mut tx = worker.begin().await?;
        mark_dropped(&mut tx, record, true).await;
        tx.commit().await
    });
    wait_until_blocked(&db, &dropping).await;
    paying.commit().await.unwrap();
    assert_eq!(
        constraint(dropping.await.unwrap()),
        "orders_unsafe_record_live"
    );
    assert_eq!(
        order_state(&db, order.id).await,
        ("unsafe".to_owned(), Some(record))
    );
    assert!(!is_dropped(&db, record).await);

    let order = waiting_order(&db, engine).await;
    let record = commit_record(&db, &NewPaymentRecord::paying(&order, engine)).await;
    let mut dropping = db.worker.begin().await.unwrap();
    mark_dropped(&mut dropping, record, true).await;
    let worker = db.worker.clone();
    let id = order.id;
    let paying = tokio::spawn(async move {
        let mut tx = worker.begin().await?;
        update_order(&mut *tx, id, "unsafe", Some(record)).await
    });
    wait_until_blocked(&db, &paying).await;
    dropping.commit().await.unwrap();
    assert_eq!(constraint(paying.await.unwrap()), "orders_record_live");
    assert_eq!(
        order_state(&db, order.id).await,
        ("waiting".to_owned(), None)
    );
    assert!(is_dropped(&db, record).await);
}

/// A transaction at REPEATABLE READ or SERIALIZABLE reads with the one snapshot it took at its
/// first statement, so after its drop of a record waited for an order update that locked the
/// record, it would not see the `unsafe` order that update committed. Such a transaction is refused
/// at commit when it leaves a record dropped. It may set applied_at, and a drop it clears again
/// commits. At READ COMMITTED the drop commits.
#[tokio::test]
async fn a_record_drop_at_one_snapshot_per_transaction_is_refused() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    let record = commit_record(&db, &NewPaymentRecord::paying(&order, engine)).await;
    for level in SNAPSHOT_LEVELS {
        let mut tx = begin_at(&db.worker, level).await;
        mark_dropped(&mut tx, record, true).await;
        assert_eq!(
            constraint(tx.commit().await),
            "payment_records_drop_read_committed",
            "{level}"
        );

        let mut tx = begin_at(&db.worker, level).await;
        mark_dropped(&mut tx, record, true).await;
        mark_dropped(&mut tx, record, false).await;
        sqlx::query("UPDATE payment_records SET applied_at = now() WHERE id = $1")
            .bind(record)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    assert!(!is_dropped(&db, record).await);
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, record, true).await;
    tx.commit().await.unwrap();
    assert!(is_dropped(&db, record).await);
}

/// An order becomes finalized only while its payment record is live.
#[tokio::test]
async fn an_order_becomes_finalized_only_while_its_record_is_live() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let (order, record) = unsafe_order(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, record, true).await;
    assert_eq!(
        constraint(update_order(&mut *tx, order.id, "finalized", Some(record)).await),
        "orders_finalized_record_live"
    );
    drop(tx);
    commit_unrelated_dropped_record(&db, engine).await;
    let mut tx = db.worker.begin().await.unwrap();
    change_order(
        &mut tx,
        order.id,
        "status_change",
        "finalized",
        Some(record),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// The ways a worker transaction could try to commit an `unsafe` message.
#[derive(Clone, Copy, Debug)]
enum UnsafeMessage {
    /// The message alone.
    Alone,
    /// A history row saying the order became `unsafe`, while the order stays waiting at sequence 0.
    HistoryOnly,
    /// The order moved to `unsafe` with no payment record.
    NoRecord,
    /// The order moved to `unsafe` by a record whose terms digest is another order's.
    OtherTerms,
    /// The order moved to `unsafe` by a record with no matching transfer.
    NoTransfer,
    /// The order moved to `unsafe` by a dropped record.
    DroppedRecord,
    /// The message on a history row that calls for another message.
    OtherEvent,
    /// The one write path, with a live record that carries the order's terms and its transfer.
    Matching,
}

async fn commit_unsafe_message(
    db: &TestDb,
    order: &NewOrder,
    engine: Engine,
    way: UnsafeMessage,
) -> Result<(), sqlx::Error> {
    let mut tx = db.worker.begin().await?;
    let history = |event: &'static str, new_status: &'static str, record: Option<i64>| NewHistory {
        app: order.app,
        order: order.id,
        sequence: 1,
        event,
        old_status: "waiting",
        new_status,
        payment_record_id: record,
        block_number: Some(CREATED_BLOCK),
    };
    let paying = NewPaymentRecord::paying(order, engine);
    match way {
        UnsafeMessage::Alone => {}
        UnsafeMessage::HistoryOnly => {
            let id = insert_payment_record(&mut *tx, &paying).await?;
            insert_history(&mut *tx, &history("status_change", "unsafe", Some(id))).await?;
        }
        UnsafeMessage::NoRecord => {
            update_order(&mut *tx, order.id, "unsafe", None).await?;
        }
        UnsafeMessage::OtherTerms | UnsafeMessage::NoTransfer | UnsafeMessage::DroppedRecord => {
            let record = match way {
                UnsafeMessage::OtherTerms => NewPaymentRecord {
                    terms_digest: unique_hash(),
                    ..paying
                },
                UnsafeMessage::NoTransfer => NewPaymentRecord {
                    transfer_log_index: None,
                    ..paying
                },
                UnsafeMessage::DroppedRecord
                | UnsafeMessage::Alone
                | UnsafeMessage::HistoryOnly
                | UnsafeMessage::NoRecord
                | UnsafeMessage::OtherEvent
                | UnsafeMessage::Matching => paying,
            };
            let id = insert_record(
                &mut tx,
                &record,
                matches!(way, UnsafeMessage::DroppedRecord),
            )
            .await;
            update_order(&mut *tx, order.id, "unsafe", Some(id)).await?;
            insert_history(&mut *tx, &history("status_change", "unsafe", Some(id))).await?;
        }
        UnsafeMessage::OtherEvent => {
            let id = insert_payment_record(
                &mut *tx,
                &NewPaymentRecord {
                    transfer_log_index: None,
                    ..paying
                },
            )
            .await?;
            update_order(&mut *tx, order.id, "waiting", None).await?;
            insert_history(&mut *tx, &history("payment_held", "waiting", Some(id))).await?;
        }
        UnsafeMessage::Matching => {
            let id = insert_payment_record(&mut *tx, &paying).await?;
            update_order(&mut *tx, order.id, "unsafe", Some(id)).await?;
            insert_history(&mut *tx, &history("status_change", "unsafe", Some(id))).await?;
        }
    }
    insert_message(&mut *tx, order.app, "unsafe", Some(order.id), Some(1)).await?;
    tx.commit().await
}

/// Rules 16 to 21 together: through the worker role, no `unsafe` message commits unless a payment
/// record with the order's exact terms digest and a transfer log index is stored, and the order
/// points at it.
#[tokio::test]
async fn no_unsafe_message_commits_without_a_matching_payment_record() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let order = waiting_order(&db, engine).await;
    for (way, refused_by) in [
        (UnsafeMessage::Alone, "messages_order_history_fkey"),
        (UnsafeMessage::HistoryOnly, "order_history_current_sequence"),
        (UnsafeMessage::NoRecord, "orders_unsafe_has_record"),
        (UnsafeMessage::OtherTerms, "orders_payment_record_fkey"),
        (UnsafeMessage::NoTransfer, "orders_record_has_transfer"),
        (UnsafeMessage::DroppedRecord, "orders_record_live"),
        (UnsafeMessage::OtherEvent, "messages_order_history_fkey"),
    ] {
        assert_eq!(
            constraint(commit_unsafe_message(&db, &order, engine, way).await),
            refused_by,
            "{way:?}"
        );
    }
    let unsafe_messages = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM messages WHERE order_id = $1 AND kind = 'unsafe'",
        )
        .bind(Db(order.id))
        .fetch_one(&db.worker)
        .await
        .unwrap()
    };
    assert_eq!(unsafe_messages().await, 0);
    commit_unsafe_message(&db, &order, engine, UnsafeMessage::Matching)
        .await
        .unwrap();
    assert_eq!(unsafe_messages().await, 1);
    let matched: (bool, bool) = sqlx::query_as(
        "SELECT r.terms_digest = o.terms_digest, r.transfer_log_index IS NOT NULL \
         FROM orders o JOIN payment_records r ON r.id = o.payment_record_id WHERE o.id = $1",
    )
    .bind(Db(order.id))
    .fetch_one(&db.worker)
    .await
    .unwrap();
    assert_eq!(matched, (true, true));
}
