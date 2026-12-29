//! Each step of a poll keeps a batch of its own: the reading of blocks, the expiry step (the
//! stored-payer read with its second fetch), the finality step, and the log recheck. A provider
//! that fails one kind of request in every poll halves only its own step's batch, so the reader
//! keeps storing new blocks while both providers give them. The smallest batch of blocks still
//! stores one new block beside the stored tip it reads again, and a provider that answers a batch
//! of two requests lets the reader catch up.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use honist_chain::{LOG_RECHECK_DELAYS, Polled};
use serde_json::{Value, json};

use crate::hidden_payment::stuck_orders;
use crate::recheck::{TOPIC_EMITTER, deploy_runtime, spoof};
use crate::support::CHAIN;
use crate::support::alerts::{Alerts, Raised};
use crate::support::proxy::{Limit, Proxy};
use crate::support::shop::{InUse, Shop, names};

/// A JSON-RPC server error code, as a provider answers a request it cannot serve.
const SERVER_ERROR_CODE: i64 = -32_000;
/// The message of the error the failing provider answers with.
const REFUSED: &str = "the node refuses this request";
/// The polls of a test whose provider fails one kind of request in every poll, as in the safety
/// review: the shared batch had fallen from 100 to 1 after 7 of them, and stayed there.
const POLLS: usize = 60;
/// The blocks mined before each poll: more than the 2 blocks a batch of 1 stores in a poll, so a
/// reader whose batch of blocks fell behind the head shows it at once, and far fewer than the 100
/// blocks a full batch reads.
const MINED: u64 = 20;
/// The polls whose every read of blocks fails: enough to halve the batch from 100 to 1 (100, 50,
/// 25, 12, 6, 3, 1 takes six), and once more.
const FAILED_POLLS: usize = 7;
/// The largest batch the providers of the small-batch test answer: the least a reader needs, the
/// stored tip and one new block.
const SMALL_BATCH: usize = 2;
/// The rounds of the small-batch test, each `ROUND_BLOCKS` mined blocks and `ROUND_POLLS` polls, as
/// in the safety review.
const ROUNDS: usize = 12;
const ROUND_BLOCKS: u64 = 5;
const ROUND_POLLS: usize = 4;
/// More polls than the small-batch reader needs after the rounds: it stores at least one block in
/// every second poll, and it is at most `ROUNDS * ROUND_BLOCKS` (60) blocks behind, so 120.
const CATCH_UP_POLLS: usize = 400;
/// The fewest failed requests of the expiry or the finality step in `POLLS` polls. At a batch of 1,
/// such a step reads its one order in every second poll: the poll after a full read goes on after
/// that order, finds none, and starts over.
const STEP_FAILURES: usize = POLLS / 2;
/// The rounds of the recheck test, one spoofed block and one poll each, one recheck delay apart:
/// each poll after the first then has a recheck of an earlier spoofed block due.
const RECHECK_ROUNDS: usize = 20;

/// The highest stored block number.
async fn tip(shop: &Shop) -> u64 {
    shop.db
        .stored(CHAIN)
        .await
        .last()
        .map(|block| block.number)
        .expect("a stored block")
}

/// The error answer the failing provider gives to the call `answer` answers.
fn refused(answer: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": answer["id"].clone(),
        "error": {"code": SERVER_ERROR_CODE, "message": REFUSED}})
}

/// Makes `proxy` answer every call that `fails` picks with an error. Returns how many it failed.
fn fail(
    proxy: &Proxy,
    fails: impl Fn(&str, &Value) -> bool + Send + Sync + 'static,
) -> Arc<AtomicUsize> {
    let failed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&failed);
    proxy.rewrite_answers(move |method, params, answer| {
        if fails(method, params) {
            count.fetch_add(1, Ordering::Relaxed);
            *answer = refused(answer);
        }
    });
    failed
}

/// `POLLS` times: mines `MINED` blocks and polls once, and asserts that the poll stored every block
/// up to the head.
async fn follows_the_head(shop: &mut Shop) {
    for poll in 0..POLLS {
        shop.chain.anvil.mine(MINED).await;
        shop.reader().poll().await.expect("poll");
        let head = shop.chain.anvil.head().await;
        assert_eq!(
            tip(shop).await,
            head,
            "poll {poll}: the stored tip is behind"
        );
    }
}

/// Asserts that `raised` holds alerts and only alerts named in `allowed`, and that each
/// `provider_unreachable` of them names the secondary.
fn assert_only(raised: &[Raised], allowed: &[&str]) {
    assert!(!raised.is_empty());
    assert!(
        names(raised).iter().all(|name| allowed.contains(name)),
        "{:?}",
        names(raised)
    );
    for raised in raised.iter().filter(|r| r.name == "provider_unreachable") {
        assert_eq!(raised.field("provider"), "secondary", "{raised:?}");
    }
}

/// The safety review's first case: the secondary answers every `eth_call` with an error, and a due
/// order waits, so the expiry step's `paidBy` read fails in every poll. The reader stores every
/// new block in every poll, and the order stays waiting with `provider_unreachable`.
#[tokio::test]
async fn a_provider_that_fails_every_eth_call_never_slows_the_blocks() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order_due().await;
    shop.pass_deadline(&order).await;
    let failed = fail(&shop.chain.secondary, |method, _| method == "eth_call");

    follows_the_head(&mut shop).await;

    assert!(failed.load(Ordering::Relaxed) >= POLLS);
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert_only(&alerts.take(), &["provider_unreachable"]);
}

/// The secondary answers every log search of the second fetch with an error, while a due order's
/// checkout contract holds a payer with no payment event: the second fetch fails in every poll.
/// The reader stores every new block in every poll, and the order stays waiting.
#[tokio::test]
async fn a_provider_that_fails_every_second_fetch_window_never_slows_the_blocks() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Fake).await;
    let order = stuck_orders(&shop, 1).await.remove(0);
    shop.pass_deadline(&order).await;
    let failed = fail(&shop.chain.secondary, |method, params| {
        method == "eth_getLogs" && params[0].get("fromBlock").is_some()
    });

    follows_the_head(&mut shop).await;

    assert!(
        failed.load(Ordering::Relaxed) >= STEP_FAILURES,
        "{failed:?}"
    );
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert_only(
        &alerts.take(),
        &["provider_unreachable", "stored_payer_without_payment_event"],
    );
}

/// The secondary answers every header request of an `unsafe` order's block, which only the finality
/// step asks for once the stored tip is past it, with an error: the finality step fails in every
/// poll. The reader stores every new block in every poll, and the order stays `unsafe`.
#[tokio::test]
async fn a_provider_that_fails_every_finality_header_never_slows_the_blocks() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    // The block after the payment's, so the stored tip, which each poll reads again, is past it.
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(tip(&shop).await, payment.block + 1);
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    let number = json!(format!("{:#x}", payment.block));
    let failed = fail(&shop.chain.secondary, move |method, params| {
        method == "eth_getBlockByNumber" && params[0] == number
    });

    follows_the_head(&mut shop).await;

    assert!(
        failed.load(Ordering::Relaxed) >= STEP_FAILURES,
        "{failed:?}"
    );
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    assert_only(&alerts.take(), &["provider_unreachable"]);
}

/// The secondary answers every log request by hash of a block the reader stored and remembered for
/// a recheck with an error, while each round adds such a block: the recheck fails in every poll
/// after the first. The reader stores every new block in every poll.
#[tokio::test]
async fn a_provider_that_fails_every_recheck_never_slows_the_blocks() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let stranger = deploy_runtime(&shop.chain.anvil, TOPIC_EMITTER).await;
    let remembered: Arc<Mutex<Vec<Value>>> = Arc::default();
    let failing = Arc::clone(&remembered);
    let failed = fail(&shop.chain.secondary, move |method, params| {
        method == "eth_getLogs"
            && params[0]
                .get("blockHash")
                .is_some_and(|hash| failing.lock().expect("hashes").contains(hash))
    });

    for round in 0..RECHECK_ROUNDS {
        let spoofed = spoof(&shop.chain.anvil, stranger, shop.checkout.address).await;
        shop.chain.anvil.mine(MINED).await;
        shop.reader().poll().await.expect("poll");
        let head = shop.chain.anvil.head().await;
        assert_eq!(
            tip(&shop).await,
            head,
            "round {round}: the stored tip is behind"
        );
        // Stored and below the stored tip, so only the recheck asks for its logs from now on.
        let hash = shop
            .db
            .stored(CHAIN)
            .await
            .into_iter()
            .find(|block| block.number == spoofed)
            .expect("the spoofed block")
            .hash;
        remembered
            .lock()
            .expect("hashes")
            .push(json!(format!("{hash:#x}")));
        tokio::time::sleep(LOG_RECHECK_DELAYS[0]).await;
    }

    assert!(failed.load(Ordering::Relaxed) >= RECHECK_ROUNDS - 1);
    assert_only(&alerts.take(), &["provider_unreachable"]);
}

/// Both providers answer every block request by number with an error for `FAILED_POLLS` polls,
/// which halve the batch of blocks to 1. The first poll after that reads the stored tip and one
/// new block, and stores that block.
#[tokio::test]
async fn the_smallest_batch_of_blocks_stores_a_new_block() {
    let (_alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    shop.chain.anvil.mine(MINED).await;
    let before = tip(&shop).await;
    for proxy in [&shop.chain.primary, &shop.chain.secondary] {
        fail(proxy, |method, params| {
            method == "eth_getBlockByNumber"
                && params[0]
                    .as_str()
                    .is_some_and(|number| number.starts_with("0x"))
        });
    }
    for _ in 0..FAILED_POLLS {
        shop.reader().poll().await.expect("poll");
    }
    assert_eq!(tip(&shop).await, before);
    for proxy in [&shop.chain.primary, &shop.chain.secondary] {
        proxy.pass();
    }

    let polled = shop.reader().poll().await.expect("poll");
    assert_eq!(tip(&shop).await, before + 1);
    assert_eq!(polled, Polled::Behind);
    shop.poll().await;
    assert_eq!(tip(&shop).await, shop.chain.anvil.head().await);
}

/// The safety review's second case: both providers refuse every batch above `SMALL_BATCH` calls.
/// The reader stores blocks while new ones come, catches up once they stop, and pays the order
/// paid in between.
#[tokio::test]
async fn providers_that_answer_batches_of_two_let_the_reader_catch_up() {
    let (_alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    for proxy in [&shop.chain.primary, &shop.chain.secondary] {
        proxy.limit(Limit::BatchesAbove(SMALL_BATCH));
    }
    let start = tip(&shop).await;
    let order = shop.order().await;
    shop.pay(&order).await;
    for _ in 0..ROUNDS {
        shop.chain.anvil.mine(ROUND_BLOCKS).await;
        for _ in 0..ROUND_POLLS {
            shop.reader().poll().await.expect("poll");
        }
    }
    assert!(tip(&shop).await > start);

    let head = shop.chain.anvil.head().await;
    for _ in 0..CATCH_UP_POLLS {
        if tip(&shop).await == head {
            break;
        }
        shop.reader().poll().await.expect("poll");
    }
    assert_eq!(tip(&shop).await, head, "the reader did not catch up");
    assert_eq!(
        shop.db.stored(CHAIN).await,
        shop.chain.blocks(shop.checkout.deployed).await
    );
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    let refused: usize = [&shop.chain.primary, &shop.chain.secondary]
        .iter()
        .map(|proxy| proxy.refused())
        .sum();
    assert!(refused > 0, "the limit refused nothing");
}
