//! Fact d, the order id used with other terms: a live record of the order's own checkout contract
//! that carries the order's id with another terms digest waits, not applied, until its block is at
//! or below the usable safe block. Then a waiting order expires with the reason `order_id_used`,
//! an order in any other status keeps it, and every status raises the alert.

use alloy_primitives::{B256, U256};
use honist_checkout::{Amount, OrderTerms};
use serde_json::json;

use crate::support::CHAIN;
use crate::support::alerts::{Alerts, Raised};
use crate::support::checkout::{Run, order_paid, paying_transfer};
use crate::support::orders::{History, Order, Record, assert_message};
use crate::support::proxy::is_header;
use crate::support::shop::{FINALIZED_LAG, InUse, SAFE_LAG, Shop, names};

/// `order`'s terms with one more base unit: the same order id with another terms digest.
pub fn other_terms(order: &Order) -> OrderTerms {
    let mut other = order.terms;
    other.amount = Amount::new(order.terms.amount.get() + U256::from(1)).expect("above zero");
    other
}

/// Pays `order`'s id with other terms through the fake, with the transfer those terms name.
async fn fake_pay_other_terms(shop: &Shop, order: &Order) -> Run {
    let other = other_terms(order);
    let payer = shop.checkout.payer;
    shop.fake
        .run(
            &shop.chain.anvil,
            vec![order_paid(&other, payer), paying_transfer(&other, payer)],
        )
        .await
}

/// Checks the one alert of fact d for `record` on an order in `status`.
fn assert_order_id_used(raised: &[Raised], order: &Order, record: &Record, status: &str) {
    assert_eq!(names(raised), vec!["order_id_used_with_other_terms"]);
    assert_eq!(raised[0].field("order"), order.id.as_uuid().to_string());
    assert_eq!(raised[0].field("record"), record.id.to_string());
    assert_eq!(raised[0].field("status"), status);
}

/// The real checkout contract takes a payment of the order's id with other terms the engine signed
/// with its own key. The record waits above the safe level; at it, the order expires.
#[tokio::test]
async fn waiting_d_the_order_id_used_with_other_terms_expires_the_order_at_the_safe_level() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop
        .checkout
        .pay_terms(&shop.chain.anvil, &other_terms(&order))
        .await;
    for _ in 0..SAFE_LAG {
        shop.poll().await;
        let record = shop.record_of(payment.transaction).await;
        assert!(!record.applied);
        let state = shop.db.order(order.id).await;
        assert_eq!((state.status.as_str(), state.sequence), ("waiting", 0));
        assert_eq!(alerts.take(), vec![]);
        shop.chain.anvil.mine(1).await;
    }
    shop.poll().await;

    let record = shop.record_of(payment.transaction).await;
    assert!(record.applied);
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (
            state.status.as_str(),
            state.sequence,
            state.payment_record_id
        ),
        ("expired", 1, None)
    );
    assert_eq!(
        shop.db.history(order.id).await,
        vec![History::new(
            1,
            "status_change",
            "waiting",
            "expired",
            record.id
        )]
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 1);
    assert_message(
        &messages[0],
        1,
        "expired",
        json!({"order": order.snapshot("expired", 1), "reason": "order_id_used"}),
    );
    assert_order_id_used(&alerts.take(), &order, &record, "waiting");

    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await, state);
    assert_eq!(alerts.take(), vec![]);
}

/// The secondary returns another hash at the usable safe block, which holds the record: the step
/// applies nothing in that poll and alerts, and the next poll whose providers both return the
/// stored hash expires the order. The stored tip lies above the record's block before the safe
/// level reaches it, so only the step's hash read meets the other hash.
#[tokio::test]
async fn the_order_id_step_waits_while_a_provider_returns_another_hash_at_the_safe_block() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop
        .checkout
        .pay_terms(&shop.chain.anvil, &other_terms(&order))
        .await;
    shop.chain.anvil.mine(SAFE_LAG - 1).await;
    shop.poll().await;
    let block = payment.block;
    let other = B256::repeat_byte(0x5a);
    shop.chain.secondary.rewrite(move |method, params, result| {
        if is_header(method, params, block) {
            result["hash"] = json!(other);
        }
    });
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert!(!shop.record_of(payment.transaction).await.applied);
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 0));
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["providers_disagree"]);
    assert_eq!(raised[0].field("number"), block.to_string());

    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "expired");
    let record = shop.record_of(payment.transaction).await;
    assert_order_id_used(&alerts.take(), &order, &record, "waiting");
}

/// The order id used with other terms and a passed deadline meet the same waiting order in one
/// poll. The step of fact d runs before the step of fact c, so the order expires once, with the
/// reason `order_id_used` and the record as cause, and fact c then meets an expired order.
#[tokio::test]
async fn d_and_c_in_one_poll_expire_the_order_once_for_the_order_id() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    let payment = shop
        .checkout
        .pay_terms(&shop.chain.anvil, &other_terms(&order))
        .await;
    shop.pass_deadline(&order).await;
    shop.poll().await;

    let record = shop.record_of(payment.transaction).await;
    assert_eq!(
        shop.db.history(order.id).await,
        vec![History::new(
            1,
            "status_change",
            "waiting",
            "expired",
            record.id
        )]
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 1);
    assert_message(
        &messages[0],
        1,
        "expired",
        json!({"order": order.snapshot("expired", 1), "reason": "order_id_used"}),
    );
    assert_order_id_used(&alerts.take(), &order, &record, "waiting");
}

/// A reorg drops the record before its block reaches the safe level: nothing happens, however
/// far the safe level then moves.
#[tokio::test]
async fn a_record_of_the_order_id_with_other_terms_dropped_before_the_safe_level_does_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop
        .checkout
        .pay_terms(&shop.chain.anvil, &other_terms(&order))
        .await;
    shop.poll().await;
    shop.chain.anvil.reorg(1).await;
    shop.chain.anvil.mine(SAFE_LAG + 1).await;
    shop.poll().await;

    let records = shop.db.records(CHAIN).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].transaction, payment.transaction);
    assert!(records[0].dropped && !records[0].applied);
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 0));
    assert_eq!(shop.db.history(order.id).await, vec![]);
    assert_eq!(shop.db.message_count().await, 0);
    assert_eq!(alerts.take(), vec![]);
}

/// d in an `unsafe`, a finalized, and an expired order: no status change and no message, one
/// `order_id_used` history row that names the record, and the alert.
#[tokio::test]
async fn unsafe_finalized_and_expired_d_keep_the_status_and_alert() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Fake).await;
    for status in ["unsafe", "finalized", "expired"] {
        let order = shop.order_due().await;
        match status {
            "unsafe" => {
                shop.fake_pay(&order).await;
                shop.poll().await;
            }
            "finalized" => {
                shop.fake_pay(&order).await;
                shop.chain.anvil.mine(FINALIZED_LAG).await;
                shop.poll().await;
            }
            _ => {
                shop.pass_deadline(&order).await;
                shop.poll().await;
            }
        }
        let before = shop.db.order(order.id).await;
        assert_eq!(before.status, status);
        let messages = shop.db.messages(order.id).await.len();
        assert_eq!(alerts.take().len(), 0, "{status}");

        let run = fake_pay_other_terms(&shop, &order).await;
        shop.chain.anvil.mine(SAFE_LAG).await;
        shop.poll().await;

        let record = shop.record_of(run.transaction).await;
        assert!(record.applied, "{status}");
        let state = shop.db.order(order.id).await;
        assert_eq!(
            (
                state.status.as_str(),
                state.sequence,
                state.payment_record_id
            ),
            (status, before.sequence + 1, before.payment_record_id),
            "{status}"
        );
        assert_eq!(
            shop.db.history(order.id).await.last(),
            Some(&History::new(
                before.sequence + 1,
                "order_id_used",
                status,
                status,
                record.id
            )),
            "{status}"
        );
        assert_eq!(shop.db.messages(order.id).await.len(), messages, "{status}");
        assert_order_id_used(&alerts.take(), &order, &record, status);

        // The record counts as applied: later polls raise nothing and write no second row.
        shop.chain.anvil.mine(FINALIZED_LAG).await;
        shop.poll().await;
        assert_eq!(alerts.take(), vec![], "{status}");
        let used = shop
            .db
            .history(order.id)
            .await
            .into_iter()
            .filter(|row| row.event == "order_id_used")
            .count();
        assert_eq!(used, 1, "{status}");
    }
}

/// The step's transaction fails on its message insert, as a crash after the provider calls and
/// before the commit: the record stays not applied and the order waiting, and the next reader
/// writes the expiry once.
#[tokio::test]
async fn a_crash_before_the_order_id_step_commits_changes_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop
        .checkout
        .pay_terms(&shop.chain.anvil, &other_terms(&order))
        .await;
    shop.poll().await;
    shop.db.crash_on_message().await;
    shop.chain.anvil.mine(SAFE_LAG).await;
    shop.reader().poll().await.expect_err("the session ended");
    assert!(!shop.record_of(payment.transaction).await.applied);
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 0));
    assert_eq!(shop.db.history(order.id).await, vec![]);
    assert_eq!(alerts.take(), vec![]);

    shop.db.stop_crashing_on_message().await;
    shop.restart().await;
    shop.poll().await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    assert!(record.applied);
    assert_eq!(shop.db.history(order.id).await.len(), 1);
    assert_eq!(shop.db.messages(order.id).await.len(), 1);
    assert_order_id_used(&alerts.take(), &order, &record, "waiting");
}
