//! Fact e, finality by hash: an `unsafe` order's payment record lies in a block at or below the
//! lower `finalized` number, and both providers return the record's block hash at that block's
//! number. Another hash from one provider is a disagreement; the same other hash from both means
//! the stored chain is not the finalized chain, and the reader stops.

use std::time::{Duration, Instant};

use alloy_primitives::B256;
use honist_chain::{MAX_ORDERS_PER_STEP, Polled, ReaderError};
use serde_json::json;

use crate::support::CHAIN;
use crate::support::alerts::Alerts;
use crate::support::checkout::{order_paid, paying_transfer};
use crate::support::orders::{History, Order, assert_message};
use crate::support::poll_held;
use crate::support::proxy::{Proxy, is_header};
use crate::support::shop::{FINALIZED_LAG, InUse, Shop, names};

/// How long a test polls for blocks a busy machine can hold back, with room for a slow machine.
const BUSY_LIMIT: Duration = Duration::from_secs(60);
const POLL_PAUSE: Duration = Duration::from_millis(250);

/// Makes `proxy` return another hash for block `number`.
fn replace_hash(proxy: &Proxy, number: u64) {
    let other = B256::repeat_byte(0x5a);
    proxy.rewrite(move |method, params, result| {
        if is_header(method, params, number) {
            result["hash"] = json!(other);
        }
    });
}

/// Pays `order` through the real contract, mines one block more, and polls, so the stored tip lies
/// above the payment's block and no later poll reads that block's header again. Returns the
/// payment's block.
async fn made_unsafe(shop: &mut Shop, order: &Order) -> u64 {
    let payment = shop.pay(order).await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    payment.block
}

/// The order becomes finalized once the lower `finalized` number reaches its payment's block, not
/// a block before, with a history row that names the record and a `finalized` message that
/// carries the payer. More polls change nothing (finalized/e), and an order past its deadline
/// stays finalized (finalized/c).
#[tokio::test]
async fn unsafe_e_an_unsafe_order_is_finalized_at_the_finalized_level_and_not_before() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    let block = made_unsafe(&mut shop, &order).await;
    shop.chain.anvil.mine(FINALIZED_LAG - 2).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");

    shop.chain.anvil.mine(1).await;
    assert_eq!(shop.chain.anvil.head().await - FINALIZED_LAG, block);
    shop.poll().await;
    let state = shop.db.order(order.id).await;
    let record = shop
        .db
        .records(CHAIN)
        .await
        .into_iter()
        .find(|record| record.block_number == block)
        .expect("the record");
    assert_eq!(
        (
            state.status.as_str(),
            state.sequence,
            state.payment_record_id
        ),
        ("finalized", 2, Some(record.id))
    );
    assert_eq!(
        shop.db.history(order.id).await[1],
        History::new(2, "status_change", "unsafe", "finalized", record.id)
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 2);
    assert_message(
        &messages[1],
        2,
        "finalized",
        json!({
            "order": order.snapshot("finalized", 2),
            "payer": shop.checkout.payer.to_checksum(None),
        }),
    );
    assert_eq!(alerts.take(), vec![]);

    shop.pass_deadline(&order).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await, state);
    assert_eq!(shop.db.messages(order.id).await.len(), 2);
    assert_eq!(alerts.take(), vec![]);
}

/// The secondary's `finalized` block lies below the payment's block: the lower number counts.
#[tokio::test]
async fn the_lower_of_the_two_finalized_numbers_counts() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    let block = made_unsafe(&mut shop, &order).await;
    let below = block - 1;
    shop.chain.secondary.rewrite(move |method, params, result| {
        if method == "eth_getBlockByNumber" && params[0] == json!("finalized") {
            result["number"] = json!(format!("{below:#x}"));
        }
    });
    shop.chain.anvil.mine(FINALIZED_LAG + 1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");

    shop.chain.secondary.pass();
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "finalized");
    assert_eq!(alerts.take(), vec![]);
}

/// The secondary's `safe` number stays at one block while the finalized level moves on. A `safe`
/// number equal to the lower `finalized` number raises nothing. Each poll in which it lies below
/// that number raises `safe_below_finalized` with both numbers, and the finality step runs as in
/// any poll.
#[tokio::test]
async fn a_safe_number_below_the_finalized_number_alerts_in_each_poll() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    made_unsafe(&mut shop, &order).await;
    let safe = shop.chain.anvil.head().await;
    shop.chain.secondary.rewrite(move |method, params, result| {
        if method == "eth_getBlockByNumber" && params[0] == json!("safe") {
            result["number"] = json!(format!("{safe:#x}"));
        }
    });
    shop.chain.anvil.mine(FINALIZED_LAG).await;
    assert_eq!(shop.chain.anvil.head().await - FINALIZED_LAG, safe);
    shop.reader().poll().await.expect("poll");
    assert_eq!(shop.db.order(order.id).await.status, "finalized");
    assert_eq!(alerts.take(), vec![]);

    shop.chain.anvil.mine(1).await;
    for _ in 0..2 {
        shop.reader().poll().await.expect("poll");
        let raised = alerts.take();
        assert_eq!(names(&raised), vec!["safe_below_finalized"]);
        assert_eq!(raised[0].field("safe"), safe.to_string());
        assert_eq!(raised[0].field("finalized"), (safe + 1).to_string());
    }
}

/// The finality step reads at most `MAX_ORDERS_PER_STEP` `unsafe` orders per poll. The secondary
/// returns another hash for the block that pays the first `MAX_ORDERS_PER_STEP` of them, so none
/// of them can be finalized, and one order more is paid in the next block: the step goes on past
/// the first ones, and that order is finalized within two polls.
#[tokio::test]
async fn an_order_behind_a_full_step_of_unsafe_orders_that_cannot_move_is_finalized_within_two_polls()
 {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Fake).await;
    let payer = shop.checkout.payer;
    let mut stuck = Vec::new();
    let mut steps = Vec::new();
    for _ in 0..MAX_ORDERS_PER_STEP {
        let order = shop.order().await;
        steps.push(order_paid(&order.terms, payer));
        steps.push(paying_transfer(&order.terms, payer));
        stuck.push(order);
    }
    let block = shop.fake.run(&shop.chain.anvil, steps).await.block;
    let last = shop.order().await;
    shop.fake_pay(&last).await;
    shop.chain.anvil.mine(1).await;
    // A provider call that runs out of time on a busy machine ends its poll early, and a later
    // poll stores the two blocks.
    let started = Instant::now();
    loop {
        shop.poll().await;
        let mut moved = 0;
        for order in stuck.iter().chain([&last]) {
            if shop.db.order(order.id).await.status == "unsafe" {
                moved += 1;
            }
        }
        if moved == stuck.len() + 1 {
            break;
        }
        assert!(started.elapsed() < BUSY_LIMIT, "{moved} orders are unsafe");
        tokio::time::sleep(POLL_PAUSE).await;
    }
    alerts.take();

    replace_hash(&shop.chain.secondary, block);
    shop.chain.anvil.mine(FINALIZED_LAG).await;
    let mut disagreements = Vec::new();
    for poll in 0..3 {
        shop.reader().poll().await.expect("poll");
        if poll == 1 {
            assert_eq!(shop.db.order(last.id).await.status, "finalized");
        }
        let raised = alerts.take();
        assert!(
            raised
                .iter()
                .all(|raised| raised.name == "providers_disagree"
                    && raised.field("number") == block.to_string()),
            "{raised:?}"
        );
        disagreements.push(raised.len());
    }
    // The first orders' block in the first poll, the last order in the second, and the first
    // orders' block again in the third.
    assert_eq!(disagreements, vec![1, 0, 1]);
    for order in &stuck {
        assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    }
}

/// One provider returns another hash for the payment's block: a disagreement, and the order stays
/// `unsafe` until both return the record's hash.
#[tokio::test]
async fn one_provider_with_another_hash_finalizes_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    let block = made_unsafe(&mut shop, &order).await;
    replace_hash(&shop.chain.secondary, block);
    shop.chain.anvil.mine(FINALIZED_LAG - 1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["providers_disagree"]);
    assert_eq!(raised[0].field("number"), block.to_string());

    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "finalized");
    assert_eq!(alerts.take(), vec![]);
}

/// Both providers return the same other hash for the payment's block at the finalized level: the
/// reader finalizes nothing, alerts, and stops, and stops again after a restart.
#[tokio::test]
async fn a_replaced_payment_block_at_the_finalized_level_stops_the_reader() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    let block = made_unsafe(&mut shop, &order).await;
    let record = shop.db.order(order.id).await.payment_record_id;
    replace_hash(&shop.chain.primary, block);
    replace_hash(&shop.chain.secondary, block);
    shop.chain.anvil.mine(FINALIZED_LAG - 1).await;
    for run in ["first run", "after a restart"] {
        let error = shop.reader().poll().await.expect_err("the reader stops");
        let ReaderError::PaymentBlockReplaced {
            chain,
            number,
            finalized,
        } = error
        else {
            panic!("{run}: {error}");
        };
        assert!(finalized >= block, "{run}");
        assert_eq!((chain, number), (CHAIN.get(), block), "{run}");
        let state = shop.db.order(order.id).await;
        assert_eq!(
            (state.status.as_str(), state.payment_record_id),
            ("unsafe", record),
            "{run}"
        );
        assert_eq!(shop.db.messages(order.id).await.len(), 1, "{run}");
        let raised = alerts.take();
        assert_eq!(names(&raised), vec!["finalized_block_replaced"], "{run}");
        assert_eq!(raised[0].field("number"), block.to_string());
        assert_eq!(raised[0].field("order"), order.id.as_uuid().to_string());
        shop.restart().await;
    }
}

/// A reorg replaces the payment's block before the finalized level reaches it: the payment is
/// dropped, and the order is never finalized.
#[tokio::test]
async fn a_payment_in_a_replaced_block_is_never_finalized() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    made_unsafe(&mut shop, &order).await;
    // The payment's block and the block after it.
    shop.chain.anvil.reorg(2).await;
    shop.poll().await;
    shop.chain.anvil.mine(FINALIZED_LAG + 1).await;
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

/// While the finality step's hash read is held, another session moves the `unsafe` order on: back
/// to waiting (its record dropped), to expired after that, or to finalized. The step reads the
/// order again under its lock: waiting/e and expired/e record the illegal event and alert, keeping
/// the status; finalized/e changes nothing.
#[tokio::test]
async fn waiting_expired_and_finalized_e_meet_the_order_as_its_lock_shows_it() {
    let (alerts, _guard) = Alerts::catch();
    for status in ["waiting", "expired", "finalized"] {
        let mut shop = Shop::open_moving(InUse::Checkout).await;
        let order = shop.order().await;
        let block = made_unsafe(&mut shop, &order).await;
        let record = shop
            .db
            .order(order.id)
            .await
            .payment_record_id
            .expect("unsafe");
        shop.chain.anvil.mine(FINALIZED_LAG - 1).await;
        let gate = shop
            .chain
            .hold(move |method, params| is_header(method, params, block));
        let (db, reader) = shop.db_and_reader();
        poll_held(reader, &gate, async {
            match status {
                "waiting" => db.reverse(order.id).await,
                "expired" => {
                    db.reverse(order.id).await;
                    db.seed_status(order.id, "expired").await;
                }
                _ => db.seed_status(order.id, "finalized").await,
            }
        })
        .await;
        shop.chain.primary.pass();
        shop.chain.secondary.pass();

        let history = shop.db.history(order.id).await;
        let state = shop.db.order(order.id).await;
        assert_eq!(state.status, status);
        let messages = shop.db.messages(order.id).await.len();
        let raised = alerts.take();
        if status == "finalized" {
            assert_eq!(history.len(), 2, "{status}");
            assert_eq!(raised, vec![], "{status}");
        } else {
            assert_eq!(
                history.last(),
                Some(&History::new(
                    state.sequence,
                    "illegal",
                    status,
                    status,
                    record
                )),
                "{status}"
            );
            assert_eq!(names(&raised), vec!["illegal_status_event"], "{status}");
            assert_eq!(raised[0].field("status"), status);
            assert_eq!(raised[0].field("fact"), "PaymentFinalized");
            assert_eq!(raised[0].field("record"), record.to_string());
        }

        // The step wrote no message, and later polls write nothing.
        let written = if status == "finalized" {
            2
        } else {
            history.len() - 1
        };
        assert_eq!(messages, written, "{status}");
        shop.chain.anvil.mine(1).await;
        shop.poll().await;
        assert_eq!(shop.db.history(order.id).await, history, "{status}");
        assert_eq!(alerts.take(), vec![], "{status}");
    }
}

/// The finality step's transaction fails on its message insert, as a crash after the provider
/// calls and before the commit: the order stays `unsafe`, and the next reader finalizes it once.
#[tokio::test]
async fn a_crash_before_the_finality_step_commits_changes_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    made_unsafe(&mut shop, &order).await;
    shop.db.crash_on_message().await;
    shop.chain.anvil.mine(FINALIZED_LAG - 1).await;
    shop.reader().poll().await.expect_err("the session ended");
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("unsafe", 1));
    assert_eq!(shop.db.messages(order.id).await.len(), 1);

    shop.db.stop_crashing_on_message().await;
    shop.restart().await;
    shop.poll().await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("finalized", 2));
    assert_eq!(shop.db.history(order.id).await.len(), 2);
    assert_eq!(shop.db.messages(order.id).await.len(), 2);
    assert_eq!(alerts.take(), vec![]);
}

/// How one provider answers the header request of the block the test spoils.
#[derive(Clone, Copy, Debug)]
enum BadHeader {
    /// With an error of its own.
    Refused,
    /// With a result that is no header.
    Undecodable,
}

/// A JSON-RPC server error code, as a provider answers a call it cannot serve.
const SERVER_ERROR_CODE: i64 = -32_000;
/// The message of the error a provider answers a header request with.
const REFUSED: &str = "the node refuses this request";
/// A header answer that does not decode as a header.
const NO_HEADER: &str = "0x";
/// Polls a test runs to bring the reader up to the head, far more than it needs.
const POLLS_TO_IDLE: usize = 100;

/// Makes `proxy` answer the header request of block `number` as `bad` says.
fn spoil_header(proxy: &Proxy, number: u64, bad: BadHeader) {
    proxy.rewrite_answers(move |method, params, answer| {
        if !is_header(method, params, number) {
            return;
        }
        match bad {
            BadHeader::Refused => {
                let id = answer["id"].clone();
                *answer = json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": SERVER_ERROR_CODE, "message": REFUSED}});
            }
            BadHeader::Undecodable => answer["result"] = json!(NO_HEADER),
        }
    });
}

/// Polls until a poll leaves nothing more to read. A poll that stops the reader fails the test
/// with what it returned.
async fn poll_without_stop(shop: &mut Shop) {
    for _ in 0..POLLS_TO_IDLE {
        match shop.reader().poll().await {
            Ok(Polled::Idle) => return,
            Ok(Polled::Behind) => {}
            Err(error) => panic!("a header one provider failed stopped the reader: {error:?}"),
        }
    }
    panic!("the reader is still behind after {POLLS_TO_IDLE} polls");
}

/// Each block's header answers of the finality step stand alone. Two `unsafe` orders, each in a
/// block of its own, and one provider answers the header request of the first payment's block with
/// an error of its own, or with a result that is no header. Once the finalized level passes both
/// blocks, the second order is finalized, the first stays `unsafe` with `provider_unreachable`, and
/// the reader goes on: the failed header neither finalizes the order nor counts as a replaced
/// block. Once the provider answers, the first order is finalized.
#[tokio::test]
async fn a_header_one_provider_fails_leaves_only_its_order_unsafe() {
    let (alerts, _guard) = Alerts::catch();
    for (proxy, bad) in [
        ("primary", BadHeader::Refused),
        ("secondary", BadHeader::Undecodable),
    ] {
        let mut shop = Shop::open_moving(InUse::Checkout).await;
        let first = shop.order().await;
        let second = shop.order().await;
        let first_block = made_unsafe(&mut shop, &first).await;
        let second_block = made_unsafe(&mut shop, &second).await;
        assert!(second_block > first_block);
        let spoiled = if proxy == "primary" {
            &shop.chain.primary
        } else {
            &shop.chain.secondary
        };
        spoil_header(spoiled, first_block, bad);
        shop.chain.anvil.mine(FINALIZED_LAG + 1).await;
        poll_without_stop(&mut shop).await;

        assert_eq!(
            shop.db.order(second.id).await.status,
            "finalized",
            "{bad:?}"
        );
        assert_eq!(shop.db.order(first.id).await.status, "unsafe", "{bad:?}");
        let raised = alerts.take();
        assert!(!raised.is_empty(), "{bad:?}");
        for raised in &raised {
            assert_eq!(raised.name, "provider_unreachable", "{bad:?}: {raised:?}");
            assert_eq!(raised.field("provider"), proxy, "{bad:?}: {raised:?}");
        }

        shop.chain.primary.pass();
        shop.chain.secondary.pass();
        shop.chain.anvil.mine(1).await;
        poll_without_stop(&mut shop).await;
        assert_eq!(shop.db.order(first.id).await.status, "finalized", "{bad:?}");
        assert_eq!(alerts.take(), vec![], "{bad:?}");
    }
}
