//! Payments through a reorg. The recovery marks the replaced blocks' payment records dropped,
//! stores the new blocks' records, decides each affected order once, and applies the new records,
//! all in one transaction: a dropped payment reverses its order, a payment that only moved to a
//! replacement block moves the order to its new record without a message, a block that comes back
//! restores its records and pays again, a dropped second payment leaves the order `unsafe`, a held
//! payment never keeps a dropped payment's order `unsafe`, and a crash in the middle changes
//! nothing. The slowest such recovery ends far within `DATABASE_STEP_TIMEOUT`.

use std::time::Instant;

use honist_chain::{DATABASE_STEP_TIMEOUT, MAX_BLOCKS_PER_POLL};
use serde_json::json;

use crate::support::CHAIN;
use crate::support::alerts::Alerts;
use crate::support::checkout::Checkout;
use crate::support::orders::{History, assert_message};
use crate::support::shop::{InUse, Shop, names};

/// How many times the slowest database step must fit in `DATABASE_STEP_TIMEOUT`.
const STEP_MARGIN: u32 = 2;

/// The slowest database step of the reader: a recovery that replaces `MAX_BLOCKS_PER_POLL`
/// blocks, each with a payment, by a chain whose first block holds all those payments again. Its
/// one transaction drops 100 payment records, decides 100 `unsafe` orders, and stores and applies
/// 100 new records. The whole poll, provider reads included, bounds the step's time.
///
/// anvil mines the replacement block one second after the block before the payments. Every payment
/// carries a receiver check signed at that block's time, so the replayed payments pass the check
/// in the replacement block, and the first payments pass it while the loop below mines its 100
/// blocks within the check's 120 seconds.
#[tokio::test]
async fn the_slowest_recovery_step_ends_far_within_the_database_step_bound() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let mut transactions = Vec::new();
    let mut orders = Vec::new();
    let checked_at = Checkout::checked_at(&shop.chain.anvil).await;
    for _ in 0..MAX_BLOCKS_PER_POLL {
        let order = shop.order().await;
        let transaction = shop
            .checkout
            .pay_transaction_checked_at(&order.terms, checked_at)
            .await;
        Checkout::send_payment(&shop.chain.anvil, &order.terms, transaction.clone()).await;
        transactions.push(transaction);
        orders.push(order);
    }
    shop.poll().await;
    shop.chain
        .anvil
        .reorg_with(MAX_BLOCKS_PER_POLL, transactions)
        .await;

    let started = Instant::now();
    shop.reader().poll().await.expect("poll");
    let took = started.elapsed();
    eprintln!("the recovery of {MAX_BLOCKS_PER_POLL} blocks with payments took {took:?}");
    assert!(took * STEP_MARGIN <= DATABASE_STEP_TIMEOUT, "{took:?}");
    let records = shop.db.records(CHAIN).await;
    let dropped = records.iter().filter(|record| record.dropped).count();
    assert_eq!((records.len(), dropped), (2 * orders.len(), orders.len()));
    for order in &orders {
        let state = shop.db.order(order.id).await;
        assert_eq!((state.status.as_str(), state.sequence), ("unsafe", 2));
    }
    assert_eq!(alerts.take(), vec![]);
}

#[tokio::test]
async fn a_payment_that_moved_to_a_replacement_block_moves_the_order_without_a_message() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    // The receiver check of both is signed at the newest block, so the two are one transaction.
    let transaction = shop
        .checkout
        .pay_transaction(&shop.chain.anvil, &order.terms)
        .await;
    let payment = shop.pay(&order).await;
    shop.poll().await;
    let first = shop.record_of(payment.transaction).await;
    shop.chain.anvil.reorg_with(1, vec![transaction]).await;
    shop.poll().await;

    let records = shop.db.records(CHAIN).await;
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(
        records
            .iter()
            .any(|record| record.id == first.id && record.dropped)
    );
    let moved = shop.record_of(payment.transaction).await;
    assert_ne!(moved.block_hash, first.block_hash);
    assert!(moved.applied);
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (
            state.status.as_str(),
            state.sequence,
            state.payment_record_id
        ),
        ("unsafe", 2, Some(moved.id))
    );
    assert_eq!(
        shop.db.history(order.id).await,
        vec![
            History::new(1, "status_change", "waiting", "unsafe", first.id),
            History::new(2, "record_dropped", "unsafe", "unsafe", first.id),
        ]
    );
    assert_eq!(shop.db.messages(order.id).await.len(), 1);
    assert_eq!(alerts.take(), vec![]);
}

/// The payment's block is replaced, which reverses the order, and then comes back with the same
/// hash: its record is live again, the order history notes the restore, and the order is
/// `unsafe` again with a second `unsafe` message.
#[tokio::test]
async fn a_block_that_comes_back_restores_its_payment_and_pays_the_order_again() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    let paid_block = shop.chain.anvil.block(payment.block).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    shop.chain.anvil.reorg(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "waiting");

    // The same transaction at the same time in the same place gives the same block.
    shop.chain.anvil.rollback(1).await;
    shop.chain.anvil.set_next_block_time(paid_block.time).await;
    shop.pay(&order).await;
    assert_eq!(shop.chain.anvil.block(payment.block).await, paid_block);
    shop.poll().await;

    assert_eq!(shop.db.records(CHAIN).await.len(), 1);
    let restored = shop.record_of(payment.transaction).await;
    assert_eq!(restored.id, record.id);
    assert!(restored.applied);
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (
            state.status.as_str(),
            state.sequence,
            state.payment_record_id
        ),
        ("unsafe", 4, Some(record.id))
    );
    assert_eq!(
        shop.db.history(order.id).await,
        vec![
            History::new(1, "status_change", "waiting", "unsafe", record.id),
            History::new(2, "status_change", "unsafe", "waiting", record.id),
            History::new(3, "record_restored", "waiting", "waiting", record.id),
            History::new(4, "status_change", "waiting", "unsafe", record.id),
        ]
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(
        messages
            .iter()
            .map(|message| message.kind.as_str())
            .collect::<Vec<_>>(),
        vec!["unsafe", "reversed", "unsafe"]
    );
    assert_message(
        &messages[2],
        4,
        "unsafe",
        json!({"order": order.snapshot("unsafe", 4), "payer": shop.checkout.payer.to_checksum(None)}),
    );
    assert_eq!(alerts.take(), vec![]);
}

/// A held payment carries the order's terms without the transfer, so it never pays: when a reorg
/// drops the payment that paid the order, the order is reversed even though the held payment is
/// still live.
#[tokio::test]
async fn a_dropped_payment_is_reversed_while_only_a_held_payment_is_live() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let held = shop.fake_held(&order).await;
    shop.poll().await;
    let paid = shop.fake_pay(&order).await;
    shop.poll().await;
    assert_eq!(names(&alerts.take()), vec!["token_transfer_missing"]);
    let paid_record = shop.record_of(paid.transaction).await;
    shop.chain.anvil.reorg(1).await;
    shop.poll().await;

    assert!(!shop.record_of(held.transaction).await.dropped);
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (
            state.status.as_str(),
            state.sequence,
            state.payment_record_id
        ),
        ("waiting", 3, None)
    );
    assert_eq!(
        shop.db.history(order.id).await[2],
        History::new(3, "status_change", "unsafe", "waiting", paid_record.id)
    );
    let kinds: Vec<String> = shop
        .db
        .messages(order.id)
        .await
        .into_iter()
        .map(|message| message.kind)
        .collect();
    assert_eq!(kinds, vec!["payment_held", "unsafe", "reversed"]);
    assert_eq!(alerts.take(), vec![]);
}

/// The order's own payment stays live, so dropping the second one keeps the order `unsafe` by the
/// first, with a history row for the drop and no message.
#[tokio::test]
async fn dropping_one_of_two_matching_payments_keeps_the_order_unsafe() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let first = shop.fake_pay(&order).await;
    shop.poll().await;
    let second = shop.fake_pay(&order).await;
    shop.poll().await;
    let first_record = shop.record_of(first.transaction).await;
    let second_record = shop.record_of(second.transaction).await;
    assert_eq!(alerts.take().len(), 1);
    shop.chain.anvil.reorg(1).await;
    shop.poll().await;

    let state = shop.db.order(order.id).await;
    assert_eq!(
        (
            state.status.as_str(),
            state.sequence,
            state.payment_record_id
        ),
        ("unsafe", 3, Some(first_record.id))
    );
    assert_eq!(
        shop.db.history(order.id).await[2],
        History::new(3, "record_dropped", "unsafe", "unsafe", second_record.id)
    );
    assert_eq!(shop.db.messages(order.id).await.len(), 2);
    assert_eq!(alerts.take(), vec![]);
}

/// The reader crashes at the first block of the new chain, inside the recovery's transaction:
/// the payment is still live and the order still `unsafe`, and the next reader recovers once.
#[tokio::test]
async fn a_crash_in_the_middle_of_a_recovery_changes_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    let stored = shop.db.stored(CHAIN).await;
    shop.chain.anvil.reorg(1).await;
    shop.db.crash_at(payment.block).await;
    shop.reader().poll().await.expect_err("the session ended");

    assert_eq!(shop.db.stored(CHAIN).await, stored);
    assert_eq!(shop.db.records(CHAIN).await, vec![record.clone()]);
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("unsafe", 1));
    assert_eq!(shop.db.messages(order.id).await.len(), 1);

    shop.db.stop_crashing().await;
    shop.restart().await;
    shop.poll().await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 2));
    let kinds: Vec<String> = shop
        .db
        .messages(order.id)
        .await
        .into_iter()
        .map(|message| message.kind)
        .collect();
    assert_eq!(kinds, vec!["unsafe", "reversed"]);
    assert_eq!(alerts.take(), vec![]);
}

/// Two payments of one order, the first and a second one, in two blocks that one reorg replaces.
/// The recovery decides the order once: the first payment's drop reverses it, and the second
/// payment's drop adds one history row.
#[tokio::test]
async fn two_dropped_payments_of_one_order_are_decided_once() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let first = shop.fake_pay(&order).await;
    let second = shop.fake_pay(&order).await;
    shop.poll().await;
    let first = shop.record_of(first.transaction).await;
    let second = shop.record_of(second.transaction).await;
    assert_eq!(names(&alerts.take()), vec!["duplicate_payment"]);

    shop.chain.anvil.reorg(2).await;
    shop.poll().await;
    assert_eq!(
        shop.db.history(order.id).await,
        vec![
            History::new(1, "status_change", "waiting", "unsafe", first.id),
            History::new(2, "duplicate_payment", "unsafe", "unsafe", second.id),
            History::new(3, "status_change", "unsafe", "waiting", first.id),
            History::new(4, "record_dropped", "waiting", "waiting", second.id),
        ]
    );
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 4));
    assert_eq!(alerts.take(), vec![]);
}

/// The block of the order's payment is replaced by a block that holds two payments of the order.
/// The order moves to the first of them, and the other is a second payment.
#[tokio::test]
async fn a_dropped_payment_moves_the_order_to_the_earliest_of_its_replacements() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    shop.fake_pay(&order).await;
    shop.poll().await;
    shop.chain.anvil.rollback(1).await;
    let payer = shop.checkout.payer;
    let steps = vec![
        crate::support::checkout::order_paid(&order.terms, payer),
        crate::support::checkout::paying_transfer(&order.terms, payer),
    ];
    let runs = shop
        .fake
        .run_in_one_block(&shop.chain.anvil, vec![steps.clone(), steps])
        .await;
    shop.poll().await;
    let earliest = shop.record_of(runs[0].transaction).await;
    let later = shop.record_of(runs[1].transaction).await;
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (state.status.as_str(), state.payment_record_id),
        ("unsafe", Some(earliest.id))
    );
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["duplicate_payment"]);
    assert_eq!(raised[0].field("record"), later.id.to_string());
}
