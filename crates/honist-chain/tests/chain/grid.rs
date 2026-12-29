//! The cells of the order status grid for the facts a payment record makes, end to end: (a) a
//! matching payment, (b) the order's payment dropped by a reorg, (f) a second matching payment,
//! and (g) a held payment, each in the status the order has. Each test checks the status, the
//! history row, the message and its body, and the alert. The four cells no chain state reaches,
//! waiting/b, waiting/f, expired/b, and expired/f, are the unit test of `write::plan`: an order
//! that never pointed at a payment record has no record to drop and no first payment.

use alloy_primitives::Address;
use honist_chain::ReaderError;
use serde_json::json;

use crate::support::CHAIN;
use crate::support::alerts::Alerts;
use crate::support::orders::{History, OrderState, Record, assert_message, payment_json};
use crate::support::shop::{InUse, Shop, names};

fn state(status: &str, sequence: i64, record: Option<&Record>) -> OrderState {
    OrderState {
        status: status.to_owned(),
        sequence,
        payment_record_id: record.map(|record| record.id),
        payer: record.map(|record| record.payer),
    }
}

fn checksum(address: Address) -> String {
    address.to_checksum(None)
}

#[tokio::test]
async fn waiting_a_a_matching_payment_pays_the_order_with_an_unsafe_message() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    shop.poll().await;

    let record = shop.record_of(payment.transaction).await;
    assert_eq!(record.transfer, Some(record.log_index + 1));
    assert!(record.applied);
    assert_eq!(
        shop.db.order(order.id).await,
        state("unsafe", 1, Some(&record))
    );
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
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 1);
    assert_message(
        &messages[0],
        1,
        "unsafe",
        json!({"order": order.snapshot("unsafe", 1), "payer": checksum(shop.checkout.payer)}),
    );
    assert_eq!(alerts.take(), vec![]);
}

#[tokio::test]
async fn waiting_g_a_held_payment_keeps_the_order_waiting_with_a_payment_held_message() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let held = shop.fake_held(&order).await;
    shop.poll().await;

    let record = shop.record_of(held.transaction).await;
    assert_eq!(record.transfer, None);
    assert!(record.applied);
    assert_eq!(shop.db.order(order.id).await, state("waiting", 1, None));
    assert_eq!(
        shop.db.history(order.id).await,
        vec![History::new(
            1,
            "payment_held",
            "waiting",
            "waiting",
            record.id
        )]
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 1);
    assert_message(
        &messages[0],
        1,
        "payment_held",
        json!({
            "order": order.snapshot("waiting", 1),
            "payment": payment_json(held.transaction, shop.checkout.payer),
        }),
    );
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["token_transfer_missing"]);
    assert_eq!(raised[0].field("order"), order.id.as_uuid().to_string());
    assert_eq!(raised[0].field("record"), record.id.to_string());
    assert_eq!(raised[0].field("transaction"), held.transaction.to_string());
}

/// The order already points at the record, as after a reorg moved it to a replacement record
/// that is not applied yet: applying the record changes nothing.
#[tokio::test]
async fn unsafe_a_the_order_s_own_record_applied_again_changes_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    shop.db.unapply(record.id).await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;

    assert!(shop.record_of(payment.transaction).await.applied);
    assert_eq!(
        shop.db.order(order.id).await,
        state("unsafe", 1, Some(&record))
    );
    assert_eq!(shop.db.history(order.id).await.len(), 1);
    assert_eq!(shop.db.messages(order.id).await.len(), 1);
    assert_eq!(alerts.take(), vec![]);
}

#[tokio::test]
async fn unsafe_b_a_reorg_that_drops_the_payment_reverses_the_order() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    shop.chain.anvil.reorg(1).await;
    shop.poll().await;

    let records = shop.db.records(CHAIN).await;
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].dropped);
    assert_eq!(shop.db.order(order.id).await, state("waiting", 2, None));
    assert_eq!(
        shop.db.history(order.id).await,
        vec![
            History::new(1, "status_change", "waiting", "unsafe", record.id),
            History::new(2, "status_change", "unsafe", "waiting", record.id),
        ]
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 2);
    assert_message(
        &messages[1],
        2,
        "reversed",
        json!({"order": order.snapshot("waiting", 2)}),
    );
    assert_eq!(alerts.take(), vec![]);
}

#[tokio::test]
async fn unsafe_f_a_second_payment_sends_duplicate_payment_and_keeps_the_first() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let first = shop.fake_pay(&order).await;
    shop.poll().await;
    let second = shop.fake_pay(&order).await;
    shop.poll().await;

    let first_record = shop.record_of(first.transaction).await;
    let second_record = shop.record_of(second.transaction).await;
    assert!(second_record.applied);
    assert_eq!(
        shop.db.order(order.id).await,
        state("unsafe", 2, Some(&first_record))
    );
    assert_eq!(
        shop.db.history(order.id).await,
        vec![
            History::new(1, "status_change", "waiting", "unsafe", first_record.id),
            History::new(2, "duplicate_payment", "unsafe", "unsafe", second_record.id),
        ]
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 2);
    assert_message(
        &messages[1],
        2,
        "duplicate_payment",
        json!({
            "order": order.snapshot("unsafe", 2),
            "payments": [
                payment_json(first.transaction, shop.checkout.payer),
                payment_json(second.transaction, shop.checkout.payer),
            ],
        }),
    );
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["duplicate_payment"]);
    assert_eq!(raised[0].field("record"), second_record.id.to_string());
}

#[tokio::test]
async fn unsafe_g_a_held_payment_of_an_unsafe_order_is_illegal_and_alerts() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let paid = shop.fake_pay(&order).await;
    shop.poll().await;
    let held = shop.fake_held(&order).await;
    shop.poll().await;

    let paid_record = shop.record_of(paid.transaction).await;
    let held_record = shop.record_of(held.transaction).await;
    assert!(held_record.applied);
    assert_eq!(
        shop.db.order(order.id).await,
        state("unsafe", 2, Some(&paid_record))
    );
    assert_eq!(
        shop.db.history(order.id).await[1],
        History::new(2, "illegal", "unsafe", "unsafe", held_record.id)
    );
    assert_eq!(shop.db.messages(order.id).await.len(), 1);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["illegal_status_event"]);
    assert_eq!(raised[0].field("status"), "unsafe");
    assert_eq!(raised[0].field("record"), held_record.id.to_string());
}

#[tokio::test]
async fn finalized_a_the_order_s_own_record_applied_again_changes_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    shop.db.seed_status(order.id, "finalized").await;
    shop.db.unapply(record.id).await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;

    assert!(shop.record_of(payment.transaction).await.applied);
    assert_eq!(
        shop.db.order(order.id).await,
        state("finalized", 2, Some(&record))
    );
    assert_eq!(shop.db.history(order.id).await.len(), 2);
    assert_eq!(shop.db.messages(order.id).await.len(), 2);
    assert_eq!(alerts.take(), vec![]);
}

/// The grid's one cell that stops chain reading: the recovery stores nothing, the illegal event
/// is in the order history, and the reader returns an error.
#[tokio::test]
async fn finalized_b_a_reorg_that_drops_a_finalized_payment_stops_the_reader() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    shop.db.seed_status(order.id, "finalized").await;
    let stored = shop.db.stored(CHAIN).await;
    shop.chain.anvil.reorg(1).await;

    let error = shop.reader().poll().await.expect_err("the reader stops");
    let ReaderError::FinalizedPaymentReplaced { chain, orders } = error else {
        panic!("{error}");
    };
    assert_eq!((chain, orders), (CHAIN.get(), vec![order.id]));
    assert_eq!(shop.db.stored(CHAIN).await, stored);
    assert_eq!(shop.db.records(CHAIN).await, vec![record.clone()]);
    assert_eq!(
        shop.db.order(order.id).await,
        state("finalized", 3, Some(&record))
    );
    assert_eq!(
        shop.db.history(order.id).await[2],
        History::new(3, "illegal", "finalized", "finalized", record.id)
    );
    assert_eq!(shop.db.messages(order.id).await.len(), 2);
    let raised = alerts.take();
    assert_eq!(
        names(&raised),
        vec!["illegal_status_event", "finalized_block_replaced"]
    );
    assert_eq!(raised[0].field("status"), "finalized");
    assert_eq!(raised[0].field("fact"), "PaymentDropped");
    assert_eq!(raised[1].field("order"), order.id.as_uuid().to_string());
    assert_eq!(raised[1].field("record"), record.id.to_string());
}

#[tokio::test]
async fn finalized_f_a_second_payment_sends_duplicate_payment() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let first = shop.fake_pay(&order).await;
    shop.poll().await;
    shop.db.seed_status(order.id, "finalized").await;
    let second = shop.fake_pay(&order).await;
    shop.poll().await;

    let first_record = shop.record_of(first.transaction).await;
    let second_record = shop.record_of(second.transaction).await;
    assert_eq!(
        shop.db.order(order.id).await,
        state("finalized", 3, Some(&first_record))
    );
    assert_eq!(
        shop.db.history(order.id).await[2],
        History::new(
            3,
            "duplicate_payment",
            "finalized",
            "finalized",
            second_record.id
        )
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 3);
    assert_message(
        &messages[2],
        3,
        "duplicate_payment",
        json!({
            "order": order.snapshot("finalized", 3),
            "payments": [
                payment_json(first.transaction, shop.checkout.payer),
                payment_json(second.transaction, shop.checkout.payer),
            ],
        }),
    );
    assert_eq!(names(&alerts.take()), vec!["duplicate_payment"]);
}

#[tokio::test]
async fn finalized_g_a_held_payment_of_a_finalized_order_is_illegal_and_alerts() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let paid = shop.fake_pay(&order).await;
    shop.poll().await;
    shop.db.seed_status(order.id, "finalized").await;
    let held = shop.fake_held(&order).await;
    shop.poll().await;

    let paid_record = shop.record_of(paid.transaction).await;
    let held_record = shop.record_of(held.transaction).await;
    assert_eq!(
        shop.db.order(order.id).await,
        state("finalized", 3, Some(&paid_record))
    );
    assert_eq!(
        shop.db.history(order.id).await[2],
        History::new(3, "illegal", "finalized", "finalized", held_record.id)
    );
    assert_eq!(shop.db.messages(order.id).await.len(), 2);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["illegal_status_event"]);
    assert_eq!(raised[0].field("status"), "finalized");
}

#[tokio::test]
async fn expired_a_a_matching_payment_pays_an_expired_order() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    shop.db.seed_status(order.id, "expired").await;
    let payment = shop.pay(&order).await;
    shop.poll().await;

    let record = shop.record_of(payment.transaction).await;
    assert_eq!(
        shop.db.order(order.id).await,
        state("unsafe", 2, Some(&record))
    );
    assert_eq!(
        shop.db.history(order.id).await[1],
        History::new(2, "status_change", "expired", "unsafe", record.id)
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 2);
    assert_message(
        &messages[1],
        2,
        "unsafe",
        json!({"order": order.snapshot("unsafe", 2), "payer": checksum(shop.checkout.payer)}),
    );
    assert_eq!(alerts.take(), vec![]);
}

#[tokio::test]
async fn expired_g_a_held_payment_keeps_the_order_expired_with_a_payment_held_message() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    shop.db.seed_status(order.id, "expired").await;
    let held = shop.fake_held(&order).await;
    shop.poll().await;

    let record = shop.record_of(held.transaction).await;
    assert_eq!(shop.db.order(order.id).await, state("expired", 2, None));
    assert_eq!(
        shop.db.history(order.id).await[1],
        History::new(2, "payment_held", "expired", "expired", record.id)
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 2);
    assert_message(
        &messages[1],
        2,
        "payment_held",
        json!({
            "order": order.snapshot("expired", 2),
            "payment": payment_json(held.transaction, shop.checkout.payer),
        }),
    );
    assert_eq!(names(&alerts.take()), vec!["token_transfer_missing"]);
}
