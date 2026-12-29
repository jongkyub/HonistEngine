//! No hidden payment before an expiry: the order's checkout contract's `paidBy` at the usable
//! safe block, read by that block's hash from both providers, explains every payer before an
//! order expires. A payer without a live record of the order id makes the reader fetch the
//! contract's `OrderPaid` logs of the order id again.

use std::collections::BTreeSet;

use alloy_primitives::{Address, B256};
use honist_chain::MAX_REFETCH_ORDERS_PER_POLL;
use honist_checkout::{Deadline, ORDER_PAID_TOPIC0, OrderId};
use serde_json::{Value, json};

use crate::support::CHAIN;
use crate::support::alerts::{Alerts, Raised};
use crate::support::checkout::{
    Payment, is_paid_by, order_paid, paid_by_reads, paying_transfer, set_payer,
};
use crate::support::orders::{History, Order};
use crate::support::proxy::Proxy;
use crate::support::shop::{FINALIZED_LAG, InUse, SAFE_LAG, Shop, names};

/// The JSON-RPC error code a provider answers a log search with when it refuses the block range.
const RANGE_REFUSED: i64 = -32005;
/// A JSON-RPC server error code, as a provider answers a call it cannot serve.
const SERVER_ERROR_CODE: i64 = -32_000;
/// The message of the error a provider answers a log request with.
const REFUSED: &str = "the node refuses this request";
/// How many blocks the chain grows by while an order stays stuck: three of the second fetch's
/// windows.
const BLOCKS_LATER: u64 = 3 * honist_chain::REFETCH_WINDOW_BLOCKS;

/// Leaves every `OrderPaid` log out of the proxy's answers to the reader's log request by block
/// hash, as a provider that still indexes the block answers.
pub fn leave_out_payment_logs(proxy: &Proxy) {
    proxy.rewrite(|method, params, result| {
        if method == "eth_getLogs" && params[0].get("blockHash").is_some() {
            let topic = json!(ORDER_PAID_TOPIC0);
            if let Some(logs) = result.as_array_mut() {
                logs.retain(|log| log["topics"][0] != topic);
            }
        }
    });
}

/// Stores the newest blocks, whose log answers leave a payment out, with no alert, then restarts
/// the reader, which forgets the rechecks of those blocks: from then on, only the second fetch can
/// find the payment.
pub async fn store_without_payment(shop: &mut Shop, alerts: &Alerts, payment: u64) {
    shop.poll().await;
    assert!(is_stored(shop, payment).await);
    assert_eq!(shop.db.records(CHAIN).await, vec![]);
    assert_eq!(alerts.take(), vec![]);
    shop.restart().await;
}

/// Leaves the `OrderPaid` logs of order id `order` out of the proxy's answers to the reader's log
/// request by block hash, and keeps every other log.
fn leave_out_payment_of(proxy: &Proxy, order: OrderId) {
    let topic = json!(order.to_topic());
    proxy.rewrite(move |method, params, result| {
        if method == "eth_getLogs"
            && params[0].get("blockHash").is_some()
            && let Some(logs) = result.as_array_mut()
        {
            logs.retain(|log| log["topics"][1] != topic);
        }
    });
}

/// The ABI encoding of `address` as an `eth_call` answer.
fn encoded(address: Address) -> Value {
    json!(B256::left_padding_from(address.as_slice()))
}

async fn is_stored(shop: &Shop, number: u64) -> bool {
    shop.db
        .stored(CHAIN)
        .await
        .iter()
        .any(|block| block.number == number)
}

/// The block range of each search of the second fetch the proxy received since it last forgot
/// its calls: the `eth_getLogs` calls that name a `fromBlock`.
fn searched_ranges(proxy: &Proxy) -> Vec<(Value, Value)> {
    proxy
        .calls("eth_getLogs")
        .iter()
        .filter(|params| params[0].get("fromBlock").is_some())
        .map(|params| (params[0]["fromBlock"].clone(), params[0]["toBlock"].clone()))
        .collect()
}

/// The order ids that the `stored_payer_without_payment_event` alerts of `raised` name.
fn fetched_orders(raised: &[Raised]) -> BTreeSet<String> {
    raised
        .iter()
        .filter(|raised| raised.name == "stored_payer_without_payment_event")
        .map(|raised| raised.field("order").to_owned())
        .collect()
}

/// `count` orders due together, each of whose checkout contract holds a payer with no payment
/// event: the second fetch finds nothing for any of them, so each stays waiting.
pub async fn stuck_orders(shop: &Shop, count: usize) -> Vec<Order> {
    let terms = shop.due_terms().await;
    let mut orders = Vec::with_capacity(count);
    for _ in 0..count {
        let mut next = shop.terms().await;
        next.deadline = terms.deadline;
        orders.push(shop.order_for(&next).await);
    }
    let payer = shop.checkout.payer;
    let steps = orders
        .iter()
        .map(|order| set_payer(order.id, payer))
        .collect();
    shop.fake.run(&shop.chain.anvil, steps).await;
    orders
}

/// Both providers leave the payment's log out, so the reader stores its block without the record
/// and forgets its recheck on a restart, and the finalized level then passes that block while the deadline has not yet passed at the
/// safe level. The waiting order keeps the block from the prune, so once the deadline passes, the
/// second fetch finds the block, stores the record, and pays the order, which the finality step of
/// the same poll finalizes.
#[tokio::test]
async fn a_hidden_payment_below_the_finalized_level_is_found_on_the_second_fetch() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    leave_out_payment_logs(&shop.chain.primary);
    leave_out_payment_logs(&shop.chain.secondary);
    let payment = shop.pay(&order).await;
    store_without_payment(&mut shop, &alerts, payment.block).await;
    shop.chain.primary.pass();
    shop.chain.secondary.pass();

    shop.chain.anvil.mine(FINALIZED_LAG + 3).await;
    shop.poll().await;
    assert!(shop.chain.anvil.head().await - FINALIZED_LAG > payment.block);
    assert!(is_stored(&shop, payment.block).await);
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert_eq!(alerts.take(), vec![]);

    let safe = shop.pass_deadline(&order).await;
    shop.reader().poll().await.expect("poll");
    let record = shop.record_of(payment.transaction).await;
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (state.status.as_str(), state.payment_record_id),
        ("finalized", Some(record.id))
    );
    assert_eq!(
        shop.db.history(order.id).await,
        vec![
            History::new(1, "status_change", "waiting", "unsafe", record.id),
            History::new(2, "status_change", "unsafe", "finalized", record.id),
        ]
    );
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
    assert_eq!(raised[0].field("safe_block"), safe.to_string());
    assert_eq!(raised[0].field("found_on_second_fetch"), "true");
}

/// The deadline passes at the safe level first. The secondary refuses the second fetch's search
/// until the finalized level has passed the payment's block, which the waiting order keeps from
/// the prune meanwhile. Once the secondary answers, the second fetch finds the payment and pays the
/// order.
#[tokio::test]
async fn a_second_fetch_refused_until_the_finalized_level_passes_the_block_still_finds_it() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    leave_out_payment_logs(&shop.chain.primary);
    leave_out_payment_logs(&shop.chain.secondary);
    let payment = shop.pay(&order).await;
    store_without_payment(&mut shop, &alerts, payment.block).await;
    shop.chain.primary.pass();
    shop.chain
        .secondary
        .rewrite_answers(|method, params, answer| {
            if method == "eth_getLogs" && params[0].get("fromBlock").is_some() {
                let id = answer["id"].clone();
                *answer = json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": RANGE_REFUSED, "message": "block range too large"}});
            }
        });
    shop.pass_deadline(&order).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    let raised = alerts.take();
    assert_eq!(
        names(&raised),
        vec!["provider_unreachable", "stored_payer_without_payment_event"]
    );
    assert_eq!(raised[1].field("found_on_second_fetch"), "false");

    shop.chain.anvil.mine(FINALIZED_LAG + 3).await;
    shop.poll().await;
    assert!(shop.chain.anvil.head().await - FINALIZED_LAG > payment.block);
    assert!(is_stored(&shop, payment.block).await);
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    let raised = alerts.take();
    assert!(
        raised.iter().all(
            |raised| ["provider_unreachable", "stored_payer_without_payment_event"]
                .contains(&raised.name.as_str())
        ),
        "{raised:?}"
    );

    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.reader().poll().await.expect("poll");
    let record = shop.record_of(payment.transaction).await;
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (state.status.as_str(), state.payment_record_id),
        ("finalized", Some(record.id))
    );
    assert_eq!(shop.db.history(order.id).await.len(), 2);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
    assert_eq!(raised[0].field("found_on_second_fetch"), "true");
}

/// The second fetch of a stuck order searches from the order's `created_block` to the block before
/// the first stored block past its deadline. Thousands of blocks later, the search is the same.
#[tokio::test]
async fn the_second_fetch_of_a_stuck_order_searches_the_same_range_as_the_chain_grows() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Fake).await;
    let created = shop.db.stored(CHAIN).await.last().expect("stored").number;
    let order = stuck_orders(&shop, 1).await.remove(0);
    let late = shop.pass_deadline(&order).await;
    shop.chain.primary.forget_calls();
    shop.reader().poll().await.expect("poll");
    let first = searched_ranges(&shop.chain.primary);
    assert_eq!(
        first,
        vec![(
            json!(format!("{created:#x}")),
            json!(format!("{:#x}", late - 1))
        )]
    );
    assert_eq!(fetched_orders(&alerts.take()).len(), 1);

    shop.chain.anvil.mine(BLOCKS_LATER).await;
    shop.poll().await;
    shop.chain.primary.forget_calls();
    shop.reader().poll().await.expect("poll");
    assert_eq!(searched_ranges(&shop.chain.primary), first);
    assert_eq!(paid_by_reads(shop.chain.primary.calls("eth_call")).len(), 1);
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    alerts.take();
}

/// One order more than the second fetch takes in one poll is stuck: the first poll fetches for
/// `MAX_REFETCH_ORDERS_PER_POLL` of them, and the next poll for the one left, so each order gets
/// its fetch within two polls. The third poll starts over with the first ones.
#[tokio::test]
async fn more_stuck_orders_than_one_poll_fetches_for_each_get_a_fetch_within_two_polls() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Fake).await;
    let orders = stuck_orders(&shop, MAX_REFETCH_ORDERS_PER_POLL + 1).await;
    shop.pass_deadline(&orders[0]).await;
    alerts.take();
    let mut fetched = Vec::new();
    for _ in 0..3 {
        shop.reader().poll().await.expect("poll");
        fetched.push(fetched_orders(&alerts.take()));
    }
    assert_eq!(fetched[0].len(), MAX_REFETCH_ORDERS_PER_POLL);
    assert_eq!(fetched[1].len(), 1);
    let all: BTreeSet<String> = orders
        .iter()
        .map(|order| order.id.as_uuid().to_string())
        .collect();
    assert_eq!(&fetched[0] | &fetched[1], all);
    assert_eq!(fetched[2], fetched[0]);
}

/// Both providers leave the payment's `OrderPaid` log out of their log answers, so the reader
/// stores its block without the record, and forgets its recheck on a restart. Past the deadline, the
/// contract holds a payer: the order does not expire, the second fetch finds the log on both
/// providers, the reader reads the block's logs again by its stored hash and stores the record,
/// and the order becomes `unsafe`, with the alert that names the recovery.
#[tokio::test]
async fn a_payment_the_second_fetch_finds_pays_the_order_and_alerts() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    leave_out_payment_logs(&shop.chain.primary);
    leave_out_payment_logs(&shop.chain.secondary);
    let payment = shop.pay(&order).await;
    store_without_payment(&mut shop, &alerts, payment.block).await;

    shop.chain.primary.pass();
    shop.chain.secondary.pass();
    let safe = shop.pass_deadline(&order).await;
    shop.reader().poll().await.expect("poll");

    let record = shop.record_of(payment.transaction).await;
    assert!(record.applied);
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
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
    assert_eq!(raised[0].field("order"), order.id.as_uuid().to_string());
    assert_eq!(raised[0].field("payer"), shop.checkout.payer.to_string());
    assert_eq!(raised[0].field("safe_block"), safe.to_string());
    assert_eq!(raised[0].field("found_on_second_fetch"), "true");

    // A later poll finds the payment recorded and raises nothing more for it.
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(
        shop.db.order(order.id).await.payment_record_id,
        Some(record.id)
    );
    assert_eq!(shop.db.records(CHAIN).await.len(), 1);
    assert_eq!(alerts.take(), vec![]);
}

/// One block holds two payments, and both providers leave the second one out of their log
/// answers, so the reader records the first payment alone. The second fetch reads that block
/// again: the first payment's record is live and stays as it is, applied once, and the second
/// payment is stored new and pays its order.
#[tokio::test]
async fn a_block_read_again_leaves_its_recorded_payment_as_it_is() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Fake).await;
    let seen = shop.order().await;
    let hidden = shop.order_due().await;
    leave_out_payment_of(&shop.chain.primary, hidden.id);
    leave_out_payment_of(&shop.chain.secondary, hidden.id);
    let payer = shop.checkout.payer;
    let run = shop
        .fake
        .run(
            &shop.chain.anvil,
            vec![
                order_paid(&seen.terms, payer),
                paying_transfer(&seen.terms, payer),
                order_paid(&hidden.terms, payer),
                paying_transfer(&hidden.terms, payer),
            ],
        )
        .await;
    shop.poll().await;
    let seen_state = shop.db.order(seen.id).await;
    assert_eq!(seen_state.status, "unsafe");
    let seen_history = shop.db.history(seen.id).await;
    assert_eq!(shop.db.records(CHAIN).await.len(), 1);
    assert_eq!(alerts.take(), vec![]);

    shop.chain.primary.pass();
    shop.chain.secondary.pass();
    shop.pass_deadline(&hidden).await;
    shop.poll().await;
    let records = shop.db.records(CHAIN).await;
    assert_eq!(records.len(), 2);
    assert!(
        records.iter().all(|record| record.applied
            && !record.dropped
            && record.transaction == run.transaction),
        "{records:?}"
    );
    let found = records
        .iter()
        .find(|record| record.order_id == hidden.id)
        .expect("the record of the hidden payment");
    assert_eq!(
        shop.db.order(hidden.id).await.payment_record_id,
        Some(found.id)
    );
    assert_eq!(shop.db.order(seen.id).await, seen_state);
    assert_eq!(shop.db.history(seen.id).await, seen_history);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
    assert_eq!(raised[0].field("found_on_second_fetch"), "true");
}

/// The second fetch counts only what both providers return. First the secondary's search for the
/// order id's `OrderPaid` logs finds nothing; then both find the block, and the secondary's log
/// answer for it by hash lacks the payment. Each time the order stays waiting, with the alert of
/// an empty second fetch. Once both providers return the payment, it pays the order.
#[tokio::test]
async fn a_payment_one_provider_alone_returns_on_the_second_fetch_pays_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    leave_out_payment_logs(&shop.chain.primary);
    leave_out_payment_logs(&shop.chain.secondary);
    let payment = shop.pay(&order).await;
    store_without_payment(&mut shop, &alerts, payment.block).await;

    shop.chain.primary.pass();
    shop.chain.secondary.rewrite(|method, params, result| {
        if method == "eth_getLogs" && params[0].get("fromBlock").is_some() {
            *result = json!([]);
        }
    });
    shop.pass_deadline(&order).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert_eq!(shop.db.records(CHAIN).await, vec![]);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
    assert_eq!(raised[0].field("found_on_second_fetch"), "false");

    leave_out_payment_logs(&shop.chain.secondary);
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert_eq!(shop.db.records(CHAIN).await, vec![]);
    let raised = alerts.take();
    assert_eq!(
        names(&raised),
        vec!["providers_disagree", "stored_payer_without_payment_event"]
    );
    assert_eq!(raised[0].field("number"), payment.block.to_string());
    assert_eq!(raised[1].field("found_on_second_fetch"), "false");

    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let record = shop.record_of(payment.transaction).await;
    assert_eq!(
        shop.db.order(order.id).await.payment_record_id,
        Some(record.id)
    );
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
    assert_eq!(raised[0].field("found_on_second_fetch"), "true");
}

/// The contract holds a payer for the order id with no payment event at all: the second fetch is
/// empty, so the order stays waiting and the alert is raised in every poll. The `paidBy` call names
/// the usable safe block by its stored hash.
#[tokio::test]
async fn a_payer_the_second_fetch_does_not_explain_keeps_the_order_waiting() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Fake).await;
    let order = shop.order_due().await;
    let payer = shop.checkout.payer;
    shop.fake
        .run(&shop.chain.anvil, vec![set_payer(order.id, payer)])
        .await;
    shop.pass_deadline(&order).await;
    for _ in 0..2 {
        let safe = shop.chain.anvil.head().await - SAFE_LAG;
        shop.chain.primary.forget_calls();
        shop.poll().await;
        let state = shop.db.order(order.id).await;
        assert_eq!((state.status.as_str(), state.sequence), ("waiting", 0));
        let raised = alerts.take();
        assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
        assert_eq!(raised[0].field("found_on_second_fetch"), "false");
        assert_eq!(raised[0].field("safe_block"), safe.to_string());

        let stored = shop.db.stored(CHAIN).await;
        let safe_hash = stored
            .iter()
            .find(|block| block.number == safe)
            .expect("the safe block")
            .hash;
        let calls = paid_by_reads(shop.chain.primary.calls("eth_call"));
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0][1], json!({"blockHash": safe_hash}));
        assert_eq!(shop.chain.primary.calls("eth_getLogs").len(), 1);
        shop.chain.anvil.mine(1).await;
    }
    assert_eq!(shop.db.message_count().await, 0);
}

/// The secondary answers `paidBy` with a payer, the primary with none: a disagreement on the
/// payer, and nothing expires until the two agree.
#[tokio::test]
async fn providers_that_differ_on_the_payer_expire_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    let payer = shop.checkout.payer;
    shop.chain.secondary.rewrite(move |method, params, result| {
        if is_paid_by(method, params) {
            *result = encoded(payer);
        }
    });
    let safe = shop.pass_deadline(&order).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["providers_disagree"]);
    assert_eq!(raised[0].field("order"), order.id.as_uuid().to_string());
    assert_eq!(raised[0].field("number"), safe.to_string());
    assert_eq!(raised[0].field("primary_payer"), Address::ZERO.to_string());
    assert_eq!(raised[0].field("secondary_payer"), payer.to_string());

    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "expired");
    assert_eq!(alerts.take(), vec![]);
}

/// Two orders, the second due one second after the first, each paid through the real checkout
/// contract in a block of its own while both providers leave the payments' logs out of their log
/// answers by hash. The reader stores both blocks without a record and forgets their rechecks.
/// Returns the two orders and their payments.
async fn two_hidden_payments(shop: &mut Shop, alerts: &Alerts) -> [(Order, Payment); 2] {
    let first = shop.order_due().await;
    let mut later = shop.due_terms().await;
    later.deadline = Deadline::from_unix_seconds(first.terms.deadline.unix_seconds() + 1);
    let second = shop.order_for(&later).await;
    leave_out_payment_logs(&shop.chain.primary);
    leave_out_payment_logs(&shop.chain.secondary);
    let first_payment = shop.pay(&first).await;
    let second_payment = shop.pay(&second).await;
    assert!(second_payment.block > first_payment.block);
    store_without_payment(shop, alerts, second_payment.block).await;
    shop.chain.primary.pass();
    shop.chain.secondary.pass();
    [(first, first_payment), (second, second_payment)]
}

/// The JSON-RPC answer object of an error of the provider's own, for the call `answer` answers.
fn refusal(answer: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": answer["id"].clone(),
        "error": {"code": SERVER_ERROR_CODE, "message": REFUSED}})
}

/// The `stored_payer_without_payment_event` alert of `order` in `raised`.
fn payer_alert<'a>(raised: &'a [Raised], order: &Order) -> &'a Raised {
    let order = order.id.as_uuid().to_string();
    raised
        .iter()
        .find(|raised| {
            raised.name == "stored_payer_without_payment_event" && raised.field("order") == order
        })
        .unwrap_or_else(|| panic!("no alert of the payer of {order}: {raised:?}"))
}

/// Each order's search of the second fetch stands alone. Two hidden payments, and the secondary
/// answers the search of the first order's `OrderPaid` logs with an error of its own: the second
/// order becomes `unsafe` in that poll, and the first stays waiting, with `provider_unreachable`
/// and an alert that names no payment found, as the primary's search alone counts for nothing. Once
/// the secondary answers, the first order becomes `unsafe`.
#[tokio::test]
async fn a_search_one_provider_refuses_leaves_only_its_order_waiting() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let [(first, first_payment), (second, second_payment)] =
        two_hidden_payments(&mut shop, &alerts).await;
    let topic = json!(first.id.to_topic());
    shop.chain
        .secondary
        .rewrite_answers(move |method, params, answer| {
            if method == "eth_getLogs"
                && params[0].get("fromBlock").is_some()
                && params[0]["topics"][1] == topic
            {
                *answer = refusal(answer);
            }
        });
    shop.pass_deadline(&second).await;
    shop.reader().poll().await.expect("poll");
    let record = shop.record_of(second_payment.transaction).await;
    assert_eq!(
        shop.db.order(second.id).await.payment_record_id,
        Some(record.id)
    );
    assert_eq!(shop.db.order(first.id).await.status, "waiting");
    assert_eq!(shop.db.records(CHAIN).await.len(), 1);
    let raised = alerts.take();
    assert_eq!(
        names(&raised),
        vec![
            "provider_unreachable",
            "stored_payer_without_payment_event",
            "stored_payer_without_payment_event"
        ]
    );
    assert_eq!(raised[0].field("provider"), "secondary");
    assert_eq!(
        payer_alert(&raised, &first).field("found_on_second_fetch"),
        "false"
    );
    assert_eq!(
        payer_alert(&raised, &second).field("found_on_second_fetch"),
        "true"
    );

    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.reader().poll().await.expect("poll");
    let record = shop.record_of(first_payment.transaction).await;
    assert_eq!(
        shop.db.order(first.id).await.payment_record_id,
        Some(record.id)
    );
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
    assert_eq!(raised[0].field("found_on_second_fetch"), "true");
}

/// Each block's log request of the second fetch stands alone. Two hidden payments, and the
/// secondary answers the log request of the first payment's block by its hash with an error of its
/// own: the second order becomes `unsafe` in that poll, and the first stays waiting, with
/// `provider_unreachable` and an alert that names no payment found, as the primary's log answer
/// alone stores nothing. Once the secondary answers, the first order becomes `unsafe`.
#[tokio::test]
async fn a_log_request_one_provider_refuses_leaves_only_its_block_unread() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let [(first, first_payment), (second, second_payment)] =
        two_hidden_payments(&mut shop, &alerts).await;
    let hash = json!(shop.chain.anvil.block(first_payment.block).await.hash);
    shop.chain
        .secondary
        .rewrite_answers(move |method, params, answer| {
            if method == "eth_getLogs" && params[0]["blockHash"] == hash {
                *answer = refusal(answer);
            }
        });
    shop.pass_deadline(&second).await;
    shop.reader().poll().await.expect("poll");
    let record = shop.record_of(second_payment.transaction).await;
    assert_eq!(
        shop.db.order(second.id).await.payment_record_id,
        Some(record.id)
    );
    assert_eq!(shop.db.order(first.id).await.status, "waiting");
    assert_eq!(shop.db.records(CHAIN).await.len(), 1);
    let raised = alerts.take();
    assert_eq!(
        names(&raised),
        vec![
            "provider_unreachable",
            "stored_payer_without_payment_event",
            "stored_payer_without_payment_event"
        ]
    );
    assert_eq!(raised[0].field("provider"), "secondary");
    assert_eq!(
        payer_alert(&raised, &first).field("found_on_second_fetch"),
        "false"
    );
    assert_eq!(
        payer_alert(&raised, &second).field("found_on_second_fetch"),
        "true"
    );

    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.reader().poll().await.expect("poll");
    let record = shop.record_of(first_payment.transaction).await;
    assert_eq!(
        shop.db.order(first.id).await.payment_record_id,
        Some(record.id)
    );
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
    assert_eq!(raised[0].field("found_on_second_fetch"), "true");
}

/// The second fetch's search finds the payment's block on both providers, and both still leave the
/// payment's log out of their log answers by hash: the fetch stores nothing, so its alert names no
/// payment found, and the order stays waiting. Once both return the log, the fetch stores the
/// record, pays the order, and its alert names the payment found.
#[tokio::test]
async fn the_second_fetch_names_a_payment_found_only_when_it_stored_the_record() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    leave_out_payment_logs(&shop.chain.primary);
    leave_out_payment_logs(&shop.chain.secondary);
    let payment = shop.pay(&order).await;
    store_without_payment(&mut shop, &alerts, payment.block).await;
    shop.pass_deadline(&order).await;
    shop.chain.primary.forget_calls();
    shop.reader().poll().await.expect("poll");
    let hash = shop.chain.anvil.block(payment.block).await.hash;
    assert!(
        shop.chain
            .primary
            .calls("eth_getLogs")
            .iter()
            .any(|params| params[0]["blockHash"] == json!(hash)),
        "the second fetch read the payment's block by its hash"
    );
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert_eq!(shop.db.records(CHAIN).await, vec![]);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
    assert_eq!(raised[0].field("found_on_second_fetch"), "false");

    shop.chain.primary.pass();
    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.reader().poll().await.expect("poll");
    let record = shop.record_of(payment.transaction).await;
    assert_eq!(
        shop.db.order(order.id).await.payment_record_id,
        Some(record.id)
    );
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["stored_payer_without_payment_event"]);
    assert_eq!(raised[0].field("found_on_second_fetch"), "true");
}
