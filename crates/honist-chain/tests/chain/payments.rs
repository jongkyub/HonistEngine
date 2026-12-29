//! What a payment record does to its order beyond the grid: a payment past the deadline, an
//! order id no order holds, an order of another checkout contract, a crash before the commit,
//! two matching payments, a restart, and the body of a send's message.

use alloy_primitives::{Address, B256, U256};
use honist_checkout::{Amount, Deadline, ORDER_PAID_TOPIC0, RETIRED_TOPIC0};
use honist_db::Db;
use serde_json::json;

use crate::support::CHAIN;
use crate::support::alerts::Alerts;
use crate::support::checkout::{order_paid, paying_transfer, raw_log};
use crate::support::orders::{History, RECEIVING_USER, assert_message};
use crate::support::shop::{InUse, Shop, names};

/// A matching payment in a block whose time is past the order's deadline alerts in every status:
/// waiting and expired (the order becomes `unsafe`), `unsafe` and finalized (a duplicate payment).
/// A payment in a block whose time is the deadline itself is on time.
#[tokio::test]
async fn a_matching_payment_past_the_deadline_alerts_in_every_status() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let newest = shop.chain.anvil.block(shop.chain.anvil.head().await).await;
    let deadline = newest.time + 100;
    let mut terms = shop.terms().await;
    terms.deadline = Deadline::from_unix_seconds(deadline);
    let order = shop.order_for(&terms).await;

    // On time: the block's time is the deadline.
    shop.chain.anvil.set_next_block_time(deadline).await;
    shop.fake_pay(&order).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    assert_eq!(alerts.take(), vec![]);

    // Every block from now on is past the deadline.
    for status in ["unsafe", "finalized"] {
        if status == "finalized" {
            shop.db.seed_status(order.id, "finalized").await;
        }
        let run = shop.fake_pay(&order).await;
        shop.poll().await;
        let block = shop.chain.anvil.block(run.block).await;
        let raised = alerts.take();
        assert_eq!(
            names(&raised),
            vec!["duplicate_payment", "late_payment_after_deadline"],
            "{status}"
        );
        assert_eq!(raised[1].field("order"), order.id.as_uuid().to_string());
        assert_eq!(raised[1].field("block_time"), block.time.to_string());
        assert_eq!(raised[1].field("deadline"), deadline.to_string());
    }

    for status in ["waiting", "expired"] {
        let order = shop
            .order_for(&{
                let mut terms = shop.terms().await;
                terms.deadline = Deadline::from_unix_seconds(deadline);
                terms
            })
            .await;
        if status == "expired" {
            shop.db.seed_status(order.id, "expired").await;
        }
        shop.fake_pay(&order).await;
        shop.poll().await;
        assert_eq!(shop.db.order(order.id).await.status, "unsafe", "{status}");
        assert_eq!(
            names(&alerts.take()),
            vec!["late_payment_after_deadline"],
            "{status}"
        );
    }
}

/// A payment whose order id no order holds is kept, alerts once, and pays the order once the
/// order row appears.
#[tokio::test]
async fn a_payment_for_an_unknown_order_id_is_kept_and_pays_the_order_once_it_appears() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let terms = shop.terms().await;
    let payment = shop.checkout.pay_terms(&shop.chain.anvil, &terms).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    assert!(!record.applied);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["payment_for_unknown_order_id"]);
    assert_eq!(
        raised[0].field("order"),
        terms.order_id.as_uuid().to_string()
    );
    assert_eq!(raised[0].field("record"), record.id.to_string());

    // Every poll tries the record again, without a new alert.
    for _ in 0..2 {
        shop.chain.anvil.mine(1).await;
        shop.poll().await;
        assert!(!shop.record_of(payment.transaction).await.applied);
    }
    assert_eq!(alerts.take(), vec![]);

    let order = shop.order_for(&terms).await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert!(shop.record_of(payment.transaction).await.applied);
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    assert_eq!(
        shop.db.history(order.id).await,
        vec![History::new(
            1,
            "status_change",
            "waiting",
            "unsafe",
            record.id
        )]
    );
    assert_eq!(shop.db.messages(order.id).await.len(), 1);
    assert_eq!(alerts.take(), vec![]);
}

/// A payment whose order id no order holds, in a block a reorg then replaces, is dropped: once the
/// order row appears, the dropped record pays nothing.
#[tokio::test]
async fn a_dropped_payment_for_an_unknown_order_id_never_pays_the_order() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let terms = shop.terms().await;
    let payment = shop.checkout.pay_terms(&shop.chain.anvil, &terms).await;
    shop.poll().await;
    assert_eq!(names(&alerts.take()), vec!["payment_for_unknown_order_id"]);
    shop.chain.anvil.reorg(1).await;
    shop.poll().await;
    let records = shop.db.records(CHAIN).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].transaction, payment.transaction);
    assert!(records[0].dropped && !records[0].applied);

    let order = shop.order_for(&terms).await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 0));
    assert_eq!(shop.db.history(order.id).await, vec![]);
    assert_eq!(shop.db.message_count().await, 0);
    assert_eq!(alerts.take(), vec![]);
}

/// A payment of the order's id on the order's own contract with other terms is the order id used
/// with other terms. While its block lies above the usable safe block, here for ever, the record
/// is kept, not applied, and the order does not change, however many polls follow.
#[tokio::test]
async fn a_payment_of_the_order_id_with_other_terms_changes_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let mut other = order.terms;
    other.amount = Amount::new(order.terms.amount.get() + U256::from(1)).expect("above zero");
    let payer = shop.checkout.payer;
    let run = shop
        .fake
        .run(
            &shop.chain.anvil,
            vec![order_paid(&other, payer), paying_transfer(&other, payer)],
        )
        .await;
    for _ in 0..2 {
        shop.poll().await;
        let record = shop.record_of(run.transaction).await;
        assert!(record.transfer.is_some() && !record.applied);
        let state = shop.db.order(order.id).await;
        assert_eq!((state.status.as_str(), state.sequence), ("waiting", 0));
        assert_eq!(shop.db.history(order.id).await, vec![]);
        assert_eq!(shop.db.message_count().await, 0);
        assert_eq!(alerts.take(), vec![]);
        shop.chain.anvil.mine(1).await;
    }
}

/// The order was signed for the fake's contract row, and the real checkout contract emitted a
/// payment with its id: the operator is alerted once, and the order does not change.
#[tokio::test]
async fn a_known_order_id_on_another_checkout_contract_alerts_and_changes_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    shop.poll().await;

    let record = shop.record_of(payment.transaction).await;
    assert_eq!(record.contract_id, shop.checkout_row);
    assert!(record.applied);
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 0));
    assert_eq!(shop.db.history(order.id).await, vec![]);
    assert_eq!(shop.db.message_count().await, 0);
    let raised = alerts.take();
    assert_eq!(
        names(&raised),
        vec!["known_order_id_on_another_checkout_contract"]
    );
    assert_eq!(raised[0].field("order"), order.id.as_uuid().to_string());

    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(alerts.take(), vec![]);
}

/// A checkout contract's log that is neither a readable `OrderPaid` nor a `Retired` log is stored
/// as no payment record and alerts once, with the block's fingerprint stored as usual. A
/// `Retired` log is stored as no record, with no alert, and leaves its row as it is: the reader
/// reads the retired state from the contract at the safe level.
#[tokio::test]
async fn a_checkout_log_that_is_no_readable_payment_alerts_and_stores_no_record() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let cases = [
        (
            "an OrderPaid log without its data",
            ORDER_PAID_TOPIC0,
            Some("unreadable_checkout_log"),
        ),
        (
            "a log of another event",
            B256::repeat_byte(0xab),
            Some("unreadable_checkout_log"),
        ),
        ("a Retired log", RETIRED_TOPIC0, None),
    ];
    for (name, topic, alert) in cases {
        let run = shop
            .fake
            .run(&shop.chain.anvil, vec![raw_log(topic, Vec::new())])
            .await;
        shop.poll().await;
        assert_eq!(shop.db.records(CHAIN).await, vec![], "{name}");
        let stored = shop.db.stored(CHAIN).await;
        let lowest = stored.first().expect("stored").number;
        assert_eq!(stored, shop.chain.blocks(lowest).await, "{name}");
        assert!(
            stored.iter().any(|block| block.number == run.block),
            "{name}"
        );
        let raised = alerts.take();
        assert_eq!(names(&raised), Vec::from_iter(alert), "{name}");
        if alert.is_some() {
            assert_eq!(raised[0].field("number"), run.block.to_string(), "{name}");
            assert_eq!(
                raised[0].field("contract"),
                shop.fake.address.to_string(),
                "{name}"
            );
        }
        assert!(!shop.db.is_retired(shop.fake_row).await, "{name}");
    }
}

/// The order update, its history row, its message, the payment record, and the block's
/// fingerprint commit together: a crash before the commit leaves none of them, and the next
/// reader writes all of them once.
#[tokio::test]
async fn a_crash_before_the_commit_leaves_nothing_and_the_next_reader_writes_it_all_once() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    let stored = shop.db.stored(CHAIN).await;
    shop.db.crash_on_message().await;
    let payment = shop.pay(&order).await;
    shop.reader().poll().await.expect_err("the session ended");

    assert_eq!(shop.db.stored(CHAIN).await, stored);
    assert_eq!(shop.db.records(CHAIN).await, vec![]);
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 0));
    assert_eq!(shop.db.history(order.id).await, vec![]);
    assert_eq!(shop.db.message_count().await, 0);

    shop.db.stop_crashing_on_message().await;
    shop.restart().await;
    shop.poll().await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    assert_eq!(
        shop.db.history(order.id).await,
        vec![History::new(
            1,
            "status_change",
            "waiting",
            "unsafe",
            record.id
        )]
    );
    assert_eq!(shop.db.messages(order.id).await.len(), 1);
    assert_eq!(shop.db.message_count().await, 1);
    assert_eq!(alerts.take(), vec![]);
}

/// Two matching payments of one order in one transaction: the first pays it and the second is a
/// duplicate. Neither pays it again across polls and a restart.
#[tokio::test]
async fn two_live_matching_payments_never_both_pay_one_order() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let payer = shop.checkout.payer;
    let order = shop.order().await;
    let run = shop
        .fake
        .run(
            &shop.chain.anvil,
            vec![
                order_paid(&order.terms, payer),
                paying_transfer(&order.terms, payer),
                order_paid(&order.terms, payer),
                paying_transfer(&order.terms, payer),
            ],
        )
        .await;
    shop.poll().await;
    let records = shop.db.records(CHAIN).await;
    assert_eq!(
        records
            .iter()
            .map(|record| (record.transaction, record.log_index, record.transfer))
            .collect::<Vec<_>>(),
        vec![(run.transaction, 0, Some(1)), (run.transaction, 2, Some(3))]
    );
    let expected = vec![
        History::new(1, "status_change", "waiting", "unsafe", records[0].id),
        History::new(2, "duplicate_payment", "unsafe", "unsafe", records[1].id),
    ];
    assert_eq!(shop.db.history(order.id).await, expected);
    assert_eq!(names(&alerts.take()), vec!["duplicate_payment"]);

    for restart in [false, true] {
        if restart {
            shop.restart().await;
        }
        shop.chain.anvil.mine(1).await;
        shop.poll().await;
        assert_eq!(shop.db.history(order.id).await, expected);
        let kinds: Vec<String> = shop
            .db
            .messages(order.id)
            .await
            .into_iter()
            .map(|message| message.kind)
            .collect();
        assert_eq!(kinds, vec!["unsafe", "duplicate_payment"]);
    }
    assert_eq!(alerts.take(), vec![]);
}

/// A send's snapshot names its receiving user.
#[tokio::test]
async fn a_send_s_message_names_the_receiving_user() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let terms = shop.terms().await;
    let order = shop
        .db
        .create_send(
            shop.app,
            shop.checkout_row,
            &shop.checkout.deployment(),
            &terms,
        )
        .await;
    shop.pay(&order).await;
    shop.poll().await;

    let mut snapshot = order.snapshot("unsafe", 1);
    snapshot["kind"] = json!("send");
    snapshot["receiving_user_id"] = json!(RECEIVING_USER);
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 1);
    assert_message(
        &messages[0],
        1,
        "unsafe",
        json!({"order": snapshot, "payer": shop.checkout.payer.to_checksum(None)}),
    );
    assert_eq!(alerts.take(), vec![]);
}

/// The record keeps what the contract emitted: the amount, the deadline, the token, and the
/// receiver of the order's terms.
#[tokio::test]
async fn a_record_stores_the_terms_the_contract_emitted() {
    let (_alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let run = shop.fake_pay(&order).await;
    shop.poll().await;
    let stored: (Db<U256>, Db<Deadline>, Db<Address>, Db<Address>) = sqlx::query_as(
        "SELECT amount, deadline, token, receiver FROM payment_records WHERE tx_hash = $1",
    )
    .bind(Db(run.transaction))
    .fetch_one(&shop.db.superuser)
    .await
    .expect("the record");
    assert_eq!(
        (stored.0.0, stored.1.0, stored.2.0, stored.3.0),
        (
            order.terms.amount.get(),
            order.terms.deadline,
            order.terms.token.get(),
            order.terms.receiver.get()
        )
    );
}

/// A message's `timestamp` is the time the reader wrote it, in whole seconds.
#[tokio::test]
async fn a_message_carries_the_time_it_was_written() {
    let (_alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    shop.fake_pay(&order).await;
    let before = jiff::Timestamp::now().as_second();
    shop.poll().await;
    let after = jiff::Timestamp::now().as_second();
    let messages = shop.db.messages(order.id).await;
    let written: jiff::Timestamp = messages[0].body["timestamp"]
        .as_str()
        .expect("a timestamp")
        .parse()
        .expect("RFC 3339");
    assert!(
        (before..=after).contains(&written.as_second()),
        "{written} is not within the poll"
    );
}
