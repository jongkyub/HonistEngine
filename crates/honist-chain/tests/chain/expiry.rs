//! Fact c, the expiry for the deadline: the time of the usable safe block decides, the stored
//! block at the lower of the lower `safe` number and the stored tip, held by both providers. The
//! engine's clock never does. The order's checkout contract holds no payer for it at that block.

use alloy_primitives::B256;
use honist_chain::MAX_ORDERS_PER_STEP;
use honist_checkout::Deadline;
use serde_json::json;

use crate::support::alerts::Alerts;
use crate::support::checkout::is_paid_by;
use crate::support::orders::{History, assert_message};
use crate::support::proxy::is_header;
use crate::support::shop::{InUse, SAFE_LAG, Shop, names};
use crate::support::{CHAIN, poll_held};

/// The `expired` message of an order expired for its deadline, at `sequence`.
fn deadline_data(order: &crate::support::orders::Order, sequence: i64) -> serde_json::Value {
    json!({"order": order.snapshot("expired", sequence), "reason": "deadline"})
}

/// The order's deadline lies about a hundred seconds after the engine's clock. Once the newest
/// block's time is past it, the order still waits; once the usable safe block's time is, it
/// expires, with a history row that names that block and an `expired` message with the reason
/// `deadline`. More polls change nothing.
#[tokio::test]
async fn waiting_c_an_order_expires_once_the_safe_block_is_past_its_deadline() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    let anvil = &shop.chain.anvil;
    anvil
        .set_next_block_time(order.terms.deadline.unix_seconds() + 1)
        .await;
    anvil.mine(1).await;
    let late = anvil.head().await;
    for _ in 0..SAFE_LAG {
        shop.poll().await;
        assert_eq!(shop.db.order(order.id).await.status, "waiting");
        shop.chain.anvil.mine(1).await;
    }
    shop.poll().await;

    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("expired", 1));
    assert_eq!(
        shop.db.history(order.id).await,
        vec![History::at_block(
            1,
            "status_change",
            "waiting",
            "expired",
            late
        )]
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 1);
    assert_message(&messages[0], 1, "expired", deadline_data(&order, 1));
    assert_eq!(alerts.take(), vec![]);

    // c in an expired order: no change.
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await, state);
    assert_eq!(shop.db.messages(order.id).await.len(), 1);
    assert_eq!(alerts.take(), vec![]);
}

/// The secondary's `safe` block lies before the deadline, the primary's past it: the lower number
/// counts, so the order waits until both are past it.
#[tokio::test]
async fn the_lower_of_the_two_safe_numbers_counts() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    let before = shop.chain.anvil.head().await;
    shop.chain.secondary.rewrite(move |method, params, result| {
        if method == "eth_getBlockByNumber" && params[0] == json!("safe") {
            result["number"] = json!(format!("{before:#x}"));
        }
    });
    shop.pass_deadline(&order).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "waiting");

    shop.chain.secondary.pass();
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "expired");
    assert_eq!(alerts.take(), vec![]);
}

/// Both providers name a `safe` block above the stored tip, whose time is still before the
/// deadline: the usable safe block is the stored tip, whose time is past it.
#[tokio::test]
async fn a_safe_number_above_the_stored_tip_is_capped_at_the_tip() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    shop.chain
        .anvil
        .set_next_block_time(order.terms.deadline.unix_seconds() + 1)
        .await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let tip = shop.chain.anvil.head().await;
    // Every provider's safe block is the head, and the head is past the deadline, but the providers
    // name a number further on.
    let above = tip + SAFE_LAG + 1;
    for proxy in [&shop.chain.primary, &shop.chain.secondary] {
        proxy.rewrite(move |method, params, result| {
            if method == "eth_getBlockByNumber" && params[0] == json!("safe") {
                result["number"] = json!(format!("{above:#x}"));
            }
        });
    }
    shop.poll().await;
    assert_eq!(
        shop.db.history(order.id).await,
        vec![History::at_block(
            1,
            "status_change",
            "waiting",
            "expired",
            tip
        )]
    );
    assert_eq!(alerts.take(), vec![]);
}

/// Both providers return another hash than the stored one at the safe number: the stored chain is
/// not theirs there, and nothing expires until they return the stored hash again. The first poll
/// stores the first late block and a block above it while the safe level is below it, so the
/// next poll reads only blocks above it, and the hash read of the expiry step alone meets the
/// other hash.
#[tokio::test]
async fn a_stored_hash_at_the_safe_number_that_differs_expires_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    let anvil = &shop.chain.anvil;
    anvil
        .set_next_block_time(order.terms.deadline.unix_seconds() + 1)
        .await;
    anvil.mine(1).await;
    let safe = anvil.head().await;
    anvil.mine(SAFE_LAG - 1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    let other = B256::repeat_byte(0x5a);
    for proxy in [&shop.chain.primary, &shop.chain.secondary] {
        proxy.rewrite(move |method, params, result| {
            if is_header(method, params, safe) {
                result["hash"] = json!(other);
            }
        });
    }
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert_eq!(alerts.take(), vec![]);

    shop.chain.primary.pass();
    shop.chain.secondary.pass();
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "expired");
}

/// One provider returns another hash at the safe number: a disagreement, and nothing expires.
#[tokio::test]
async fn one_provider_with_another_hash_at_the_safe_number_expires_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    let anvil = &shop.chain.anvil;
    anvil
        .set_next_block_time(order.terms.deadline.unix_seconds() + 1)
        .await;
    anvil.mine(1).await;
    let safe = anvil.head().await;
    anvil.mine(SAFE_LAG - 1).await;
    shop.poll().await;
    let other = B256::repeat_byte(0x5a);
    shop.chain.secondary.rewrite(move |method, params, result| {
        if is_header(method, params, safe) {
            result["hash"] = json!(other);
        }
    });
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["providers_disagree"]);
    assert_eq!(raised[0].field("number"), safe.to_string());
}

/// A held payment carries the order's terms without its transfer: the order waits, whatever the
/// time, and the payment stays in its history as held.
#[tokio::test]
async fn an_order_with_a_held_payment_never_expires() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Fake).await;
    let order = shop.order_due().await;
    shop.fake_held(&order).await;
    shop.poll().await;
    assert_eq!(names(&alerts.take()), vec!["token_transfer_missing"]);
    shop.pass_deadline(&order).await;
    for _ in 0..2 {
        shop.poll().await;
        shop.chain.anvil.mine(1).await;
    }
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 1));
    assert_eq!(alerts.take(), vec![]);
}

/// c in an `unsafe` order: a matching payment keeps the order `unsafe`, whatever the time, and no
/// `expired` message ever goes out. The payment lies past the deadline, in the same poll as the
/// block that moves the safe level past it.
#[tokio::test]
async fn unsafe_c_an_unsafe_order_past_its_deadline_stays_unsafe() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Fake).await;
    let order = shop.order_due().await;
    shop.chain
        .anvil
        .set_next_block_time(order.terms.deadline.unix_seconds() + 1)
        .await;
    let paid = shop.fake_pay(&order).await;
    shop.chain.anvil.mine(SAFE_LAG).await;
    shop.poll().await;

    let record = shop.record_of(paid.transaction).await;
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (state.status.as_str(), state.payment_record_id),
        ("unsafe", Some(record.id))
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
    assert_eq!(names(&alerts.take()), vec!["late_payment_after_deadline"]);
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await, state);
    assert_eq!(alerts.take(), vec![]);
}

/// A reorg drops the order's payment while its deadline has passed at the safe level: the
/// recovery moves the order back to waiting with `reversed`, and the expiry step of the same poll
/// moves it on to expired, each with its own history row and message, in sequence order.
#[tokio::test]
async fn a_dropped_payment_past_the_deadline_gives_reversed_then_expired() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    let payment = shop.pay(&order).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");

    shop.chain.anvil.reorg(1).await;
    let late = shop.pass_deadline(&order).await;
    shop.reader().poll().await.expect("poll");

    let state = shop.db.order(order.id).await;
    assert_eq!(
        (
            state.status.as_str(),
            state.sequence,
            state.payment_record_id
        ),
        ("expired", 3, None)
    );
    assert_eq!(
        shop.db.history(order.id).await,
        vec![
            History::new(1, "status_change", "waiting", "unsafe", record.id),
            History::new(2, "status_change", "unsafe", "waiting", record.id),
            History::at_block(3, "status_change", "waiting", "expired", late),
        ]
    );
    let messages = shop.db.messages(order.id).await;
    let kinds: Vec<&str> = messages.iter().map(|m| m.kind.as_str()).collect();
    assert_eq!(kinds, vec!["unsafe", "reversed", "expired"]);
    assert_message(&messages[2], 3, "expired", deadline_data(&order, 3));
    assert_eq!(alerts.take(), vec![]);
}

/// While the expiry step's `paidBy` read is held, another session expires the order. The step
/// reads the order again under its lock and meets c in an expired order: no change, so the order
/// has one `expired` row and message, the other session's.
#[tokio::test]
async fn expired_c_an_order_another_session_expired_meanwhile_changes_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    shop.pass_deadline(&order).await;
    let gate = shop.chain.hold(is_paid_by);
    let (db, reader) = shop.db_and_reader();
    poll_held(reader, &gate, db.seed_status(order.id, "expired")).await;
    shop.chain.primary.pass();
    shop.chain.secondary.pass();

    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("expired", 1));
    assert_eq!(shop.db.history(order.id).await.len(), 1);
    assert_eq!(shop.db.messages(order.id).await.len(), 1);
    assert_eq!(alerts.take(), vec![]);
}

/// The expiry step's transaction fails on its message insert, as a crash after the provider
/// calls and before the commit: nothing of the expiry is stored, and the next reader writes it
/// once.
#[tokio::test]
async fn a_crash_before_the_expiry_commits_changes_nothing_and_the_next_poll_writes_it_once() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    shop.pass_deadline(&order).await;
    let stored = shop.db.stored(CHAIN).await.len();
    shop.db.crash_on_message().await;
    shop.reader().poll().await.expect_err("the session ended");
    assert!(shop.db.stored(CHAIN).await.len() > stored);
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 0));
    assert_eq!(shop.db.history(order.id).await, vec![]);
    assert_eq!(shop.db.message_count().await, 0);
    alerts.take();

    shop.db.stop_crashing_on_message().await;
    shop.restart().await;
    for _ in 0..2 {
        shop.poll().await;
        shop.chain.anvil.mine(1).await;
    }
    assert_eq!(shop.db.order(order.id).await.sequence, 1);
    assert_eq!(shop.db.history(order.id).await.len(), 1);
    assert_eq!(shop.db.messages(order.id).await.len(), 1);
    assert_eq!(names(&alerts.take()), Vec::<&str>::new());
}

/// The expiry step reads at most `MAX_ORDERS_PER_STEP` due orders per poll. The providers differ on
/// the payer of each of the first `MAX_ORDERS_PER_STEP`, so none of them can move, and one order
/// more falls due a second after them: the step goes on past the first ones, and that order
/// expires within two polls. The step starts over from the first order after a read that is not
/// full, and after an empty read.
#[tokio::test]
async fn an_order_behind_a_full_step_of_orders_that_cannot_move_expires_within_two_polls() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let terms = shop.due_terms().await;
    let mut stuck = Vec::new();
    for _ in 0..MAX_ORDERS_PER_STEP {
        let mut next = shop.terms().await;
        next.deadline = terms.deadline;
        stuck.push(shop.order_for(&next).await);
    }
    let mut last = shop.terms().await;
    last.deadline = Deadline::from_unix_seconds(terms.deadline.unix_seconds() + 1);
    let last = shop.order_for(&last).await;
    let last_id = alloy_primitives::hex::encode(last.id.to_bytes16());
    let payer = shop.checkout.payer;
    shop.chain.secondary.rewrite(move |method, params, result| {
        let data = params[0]["data"].as_str().unwrap_or_default();
        if is_paid_by(method, params) && !data.contains(&last_id) {
            *result = json!(B256::left_padding_from(payer.as_slice()));
        }
    });
    shop.pass_deadline(&last).await;
    let mut disagreements = Vec::new();
    for poll in 0..5 {
        shop.reader().poll().await.expect("poll");
        if poll == 1 {
            assert_eq!(shop.db.order(last.id).await.status, "expired");
        }
        let raised = alerts.take();
        assert!(
            raised
                .iter()
                .all(|raised| raised.name == "providers_disagree"),
            "{:?}",
            names(&raised)
        );
        disagreements.push(raised.len());
    }
    // The first orders in the first poll, the last order in the second, the first orders again
    // in the third, nothing after them in the fourth, and the first orders again in the fifth.
    let full = MAX_ORDERS_PER_STEP as usize;
    assert_eq!(disagreements, vec![full, 0, full, 0, full]);
    for order in &stuck {
        assert_eq!(shop.db.order(order.id).await.status, "waiting");
    }
}
