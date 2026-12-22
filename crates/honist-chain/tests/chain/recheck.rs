//! A block whose log answer may lack a payment: its `logsBloom` may hold a checkout contract row's
//! address and the `OrderPaid` topic while neither provider's log answer holds an `OrderPaid` log
//! of a checkout contract row. Anyone's logs can set those bloom bits, so the reader stores such a
//! block at once, like any other block, and holds no later block back. It asks both providers for
//! the block's logs again by its hash at each delay of `LOG_RECHECK_DELAYS`, and stores the missing
//! payment when both return it for the hash still stored at that number. After the last delay it
//! forgets the block, and it remembers at most `MAX_RECHECKED_BLOCKS` blocks.

use std::time::{Duration, Instant};

use alloy_primitives::{Address, B256, Bloom, BloomInput, U256};
use honist_chain::{LOG_RECHECK_DELAYS, MAX_RECHECKED_BLOCKS, Polled};
use honist_checkout::ORDER_PAID_TOPIC0;
use serde_json::json;

use crate::hidden_payment::leave_out_payment_logs;
use crate::support::CHAIN;
use crate::support::alerts::Alerts;
use crate::support::anvil::{Anvil, quantity};
use crate::support::checkout::{Payment, raw_log};
use crate::support::orders::Order;
use crate::support::proxy::Proxy;
use crate::support::shop::{InUse, Shop};

const POLL_PAUSE: Duration = Duration::from_millis(100);
/// How many polls a test runs after a block's last recheck, in which no recheck may come: two
/// seconds of polls.
const POLLS_AFTER_LAST_RECHECK: usize = 20;
/// Polls besides one per recheck that came due, for a poll that ended before its recheck because
/// a provider did not answer on a busy machine.
const SPARE_POLLS: usize = 3;
/// How long past the last delay the cap test waits for the newest block's rechecks, with room for
/// a slow machine.
const RECHECK_LIMIT: Duration = Duration::from_secs(30);
const LAST_DELAY: Duration = LOG_RECHECK_DELAYS[LOG_RECHECK_DELAYS.len() - 1];

/// A stranger's contract whose runtime code emits one log with no data per 32-byte word of its call
/// data, with the word as the log's one topic.
///
/// Runtime code: PUSH0; loop: JUMPDEST, DUP1, CALLDATASIZE, GT, ISZERO, PUSH1 end, JUMPI, DUP1,
/// CALLDATALOAD, PUSH0, PUSH0, LOG1, PUSH1 32, ADD, PUSH1 loop, JUMP; end: JUMPDEST, STOP.
pub const TOPIC_EMITTER: &str = "5f5b80361115601457\
                             80355f5fa1602001600156\
                             5b00";
/// The safety review's spam contract: its runtime code emits `SPAM_LOGS` logs with no data, the
/// log index as each one's topic.
///
/// Runtime code: PUSH0; loop: JUMPDEST, DUP1, PUSH0, PUSH0, LOG1, PUSH1 1, ADD, PUSH2 count, DUP2,
/// LT, PUSH1 loop, JUMPI, STOP.
const SPAMMER: &str = "5f5b805f5fa16001016117708110600157 00";
/// How many logs the spam block holds, as in the safety review, where they set all 2,048 bits of
/// the block's `logsBloom`. `SPAMMER` holds it as PUSH2 0x1770.
const SPAM_LOGS: usize = 6_000;
/// The spam transaction's gas limit, as the review sent it: 24,000,000, below anvil's block gas
/// limit of 30,000,000.
const SPAM_GAS: u64 = 24_000_000;

/// Deploys `runtime`, hex, behind init code that returns it: PUSH1 length, DUP1, PUSH1 9, PUSH0,
/// CODECOPY, PUSH0, RETURN. Returns its address.
pub async fn deploy_runtime(anvil: &Anvil, runtime: &str) -> Address {
    let runtime = alloy_primitives::hex::decode(runtime.replace(' ', "")).expect("runtime hex");
    let length = u8::try_from(runtime.len()).expect("a runtime of one PUSH1 length");
    let mut init =
        alloy_primitives::hex::decode(format!("60{length:02x}8060095f395ff3")).expect("init hex");
    init.extend(runtime);
    anvil.deploy(&init).await.0
}

/// Topics whose bloom bits together cover the three bits of `address`, picked one by one from the
/// numbers 0, 1, 2, and on, each covering a bit no earlier pick covers.
fn topics_covering(address: Address) -> Vec<B256> {
    let mut left = Bloom::default();
    left.accrue(BloomInput::Raw(address.as_slice()));
    let mut topics = Vec::new();
    let mut next = 0_u64;
    while left != Bloom::default() {
        let topic = B256::from(U256::from(next));
        next += 1;
        let mut bits = Bloom::default();
        bits.accrue(BloomInput::Raw(topic.as_slice()));
        if (left & bits) != Bloom::default() {
            left &= !bits;
            topics.push(topic);
        }
    }
    topics
}

/// Mines one block whose `logsBloom` holds the bits of `checkout`'s address and of the `OrderPaid`
/// topic, through logs of `stranger`, a `TOPIC_EMITTER`: the block holds no log of `checkout`.
/// Returns the block's number.
pub async fn spoof(anvil: &Anvil, stranger: Address, checkout: Address) -> u64 {
    let mut topics = topics_covering(checkout);
    topics.push(ORDER_PAID_TOPIC0);
    let data: Vec<u8> = topics.iter().flat_map(|topic| topic.0).collect();
    let receipt = anvil
        .send(json!({
            "to": stranger,
            "data": format!("0x{}", alloy_primitives::hex::encode(data)),
        }))
        .await;
    quantity(&receipt["blockNumber"])
}

/// Mines the review's spam block of `SPAM_LOGS` logs of a new `SPAMMER`. Returns its number.
async fn spam(anvil: &Anvil) -> u64 {
    let spammer = deploy_runtime(anvil, SPAMMER).await;
    let receipt = anvil
        .send(json!({"to": spammer, "gas": format!("{SPAM_GAS:#x}")}))
        .await;
    let logs = receipt["logs"].as_array().expect("logs").len();
    assert_eq!(logs, SPAM_LOGS);
    quantity(&receipt["blockNumber"])
}

/// Asserts that block `number`'s `logsBloom` may hold a log of `checkout` and the `OrderPaid`
/// topic while the block holds no log of `checkout`.
async fn assert_looks_paid(anvil: &Anvil, number: u64, checkout: Address) {
    let block = anvil
        .rpc(
            "eth_getBlockByNumber",
            json!([format!("{number:#x}"), false]),
        )
        .await;
    let bloom: Bloom = serde_json::from_value(block["logsBloom"].clone()).expect("bloom");
    assert!(bloom.contains_input(BloomInput::Raw(checkout.as_slice())));
    assert!(bloom.contains_input(BloomInput::Raw(ORDER_PAID_TOPIC0.as_slice())));
    let logs = anvil
        .rpc(
            "eth_getLogs",
            json!([{"blockHash": block["hash"], "address": checkout}]),
        )
        .await;
    assert_eq!(logs, json!([]));
}

async fn tip(shop: &Shop) -> u64 {
    shop.db.stored(CHAIN).await.last().expect("stored").number
}

/// When each `eth_getLogs` call by `block`'s hash that `proxy` received arrived, in order: the
/// reader's first read of the block, then its rechecks.
fn reads_of(proxy: &Proxy, block: B256) -> Vec<Instant> {
    proxy
        .timed_calls("eth_getLogs")
        .into_iter()
        .filter(|(_, params)| params[0]["blockHash"] == json!(block))
        .map(|(at, _)| at)
        .collect()
}

/// How many rechecks of `block` each provider received.
fn rechecks(shop: &Shop, block: B256) -> [usize; 2] {
    [&shop.chain.primary, &shop.chain.secondary].map(|proxy| {
        reads_of(proxy, block)
            .len()
            .checked_sub(1)
            .expect("the reader read the block")
    })
}

/// Polls every `POLL_PAUSE` until the delay of recheck `count` of `block` has passed since
/// `stored`, when the reader had stored and remembered the block. Then it polls until each
/// provider received `count` rechecks of the block, at most once for each recheck that came due
/// and `SPARE_POLLS` times besides, since the reader asks a remembered block again at most once
/// per poll. It asserts that each provider received exactly `count` rechecks.
async fn poll_until_rechecked(shop: &mut Shop, block: B256, stored: Instant, count: usize) {
    if let Some(last) = count.checked_sub(1) {
        while stored.elapsed() < LOG_RECHECK_DELAYS[last] {
            tokio::time::sleep(POLL_PAUSE).await;
            shop.poll().await;
        }
        for _ in 0..count + SPARE_POLLS {
            if rechecks(shop, block).iter().all(|asked| *asked >= count) {
                break;
            }
            shop.poll().await;
        }
    }
    assert_eq!(rechecks(shop, block), [count; 2], "rechecks of {block}");
}

/// Runs `POLLS_AFTER_LAST_RECHECK` polls, `POLL_PAUSE` apart.
async fn poll_on(shop: &mut Shop) {
    for _ in 0..POLLS_AFTER_LAST_RECHECK {
        tokio::time::sleep(POLL_PAUSE).await;
        shop.poll().await;
    }
}

/// Pays a new order while both providers leave the payment's `OrderPaid` log out of their log
/// answers by hash, mines one block more, and polls once: the reader stores the payment's block
/// and the next one at once, without a record and without an alert. Returns the order, the
/// payment, and when that poll ended, by which time the reader remembered the payment's block.
async fn pay_hidden(shop: &mut Shop, alerts: &Alerts) -> (Order, Payment, Instant) {
    let order = shop.order().await;
    leave_out_payment_logs(&shop.chain.primary);
    leave_out_payment_logs(&shop.chain.secondary);
    let payment = shop.pay(&order).await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let stored = Instant::now();
    assert_eq!(tip(shop).await, payment.block + 1);
    assert_eq!(shop.db.records(CHAIN).await, vec![]);
    assert_eq!(alerts.take(), vec![]);
    (order, payment, stored)
}

/// A block whose bloom may hold a payment and whose logs hold none, made by a stranger's logs with
/// chosen topics, then by the review's spam block: the next block's payment is stored and pays its
/// order in the same run of polls, with no alert.
#[tokio::test]
async fn a_block_whose_bloom_may_hold_a_payment_holds_back_no_later_block() {
    let (alerts, _guard) = Alerts::catch();
    for spoofed in ["chosen topics", "the review's spam block"] {
        let mut shop = Shop::open(InUse::Checkout).await;
        let order = shop.order().await;
        let anvil = &shop.chain.anvil;
        let block = if spoofed == "chosen topics" {
            let stranger = deploy_runtime(anvil, TOPIC_EMITTER).await;
            spoof(anvil, stranger, shop.checkout.address).await
        } else {
            spam(anvil).await
        };
        assert_looks_paid(anvil, block, shop.checkout.address).await;
        let payment = shop.pay(&order).await;
        assert_eq!(payment.block, block + 1, "{spoofed}");

        shop.poll().await;
        assert_eq!(tip(&shop).await, payment.block, "{spoofed}");
        let record = shop.record_of(payment.transaction).await;
        assert_eq!(
            shop.db.order(order.id).await.payment_record_id,
            Some(record.id),
            "{spoofed}"
        );
        assert_eq!(alerts.take(), vec![], "{spoofed}");
    }
}

/// Both providers answer the payment's block without its log until just before one delay of
/// `LOG_RECHECK_DELAYS`, each delay in turn, and with it from then on: the recheck at that delay
/// stores the record and pays the order, with no alert.
#[tokio::test]
async fn a_payment_log_that_arrives_before_a_recheck_pays_its_order() {
    let (alerts, _guard) = Alerts::catch();
    for (before, delay) in LOG_RECHECK_DELAYS.iter().enumerate() {
        let mut shop = Shop::open(InUse::Checkout).await;
        let (order, payment, stored) = pay_hidden(&mut shop, &alerts).await;
        let hash = shop.chain.anvil.block(payment.block).await.hash;
        poll_until_rechecked(&mut shop, hash, stored, before).await;
        assert_eq!(shop.db.records(CHAIN).await, vec![], "{delay:?}");

        shop.chain.primary.pass();
        shop.chain.secondary.pass();
        poll_until_rechecked(&mut shop, hash, stored, before + 1).await;
        let record = shop.record_of(payment.transaction).await;
        assert!(record.applied, "{delay:?}");
        assert_eq!(
            shop.db.order(order.id).await.payment_record_id,
            Some(record.id),
            "{delay:?}"
        );
        assert_eq!(alerts.take(), vec![], "{delay:?}");
    }
}

/// A log of the fake with another topic than `OrderPaid`: the block's bloom holds a checkout
/// contract row's address and not the `OrderPaid` topic, so the reader never asks for its logs
/// again.
#[tokio::test]
async fn a_bloom_with_a_checkout_address_and_no_payment_topic_is_not_asked_again() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let anvil = &shop.chain.anvil;
    let run = shop
        .fake
        .run(anvil, vec![raw_log(B256::repeat_byte(0xab), Vec::new())])
        .await;
    let block = anvil
        .rpc(
            "eth_getBlockByNumber",
            json!([format!("{:#x}", run.block), false]),
        )
        .await;
    let bloom: Bloom = serde_json::from_value(block["logsBloom"].clone()).expect("bloom");
    assert!(bloom.contains_input(BloomInput::Raw(shop.fake.address.as_slice())));
    assert!(!bloom.contains_input(BloomInput::Raw(ORDER_PAID_TOPIC0.as_slice())));
    anvil.mine(1).await;
    let hash = anvil.block(run.block).await.hash;
    shop.poll().await;
    let started = Instant::now();
    while started.elapsed() < LOG_RECHECK_DELAYS[0] {
        tokio::time::sleep(POLL_PAUSE).await;
        shop.poll().await;
    }
    poll_on(&mut shop).await;
    assert_eq!(rechecks(&shop, hash), [0, 0]);
    let raised = alerts.take();
    assert_eq!(
        raised
            .iter()
            .map(|raised| raised.name.as_str())
            .collect::<Vec<_>>(),
        vec!["unreadable_checkout_log"]
    );
}

/// Both providers answer the payment's block without its log for ever: each asks again exactly
/// once at each delay of `LOG_RECHECK_DELAYS`, never before it, and never after the last, and the
/// order stays waiting without an alert.
#[tokio::test]
async fn a_block_is_asked_again_once_at_each_delay_and_then_forgotten() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let (order, payment, stored) = pay_hidden(&mut shop, &alerts).await;
    let hash = shop.chain.anvil.block(payment.block).await.hash;
    poll_until_rechecked(&mut shop, hash, stored, LOG_RECHECK_DELAYS.len()).await;
    poll_on(&mut shop).await;
    for proxy in [&shop.chain.primary, &shop.chain.secondary] {
        let reads = reads_of(proxy, hash);
        assert_eq!(reads.len(), 1 + LOG_RECHECK_DELAYS.len());
        for (at, delay) in reads[1..].iter().zip(LOG_RECHECK_DELAYS) {
            let after = at.duration_since(reads[0]);
            assert!(
                after >= delay,
                "asked {after:?} after the first read, before {delay:?}"
            );
        }
    }
    assert_eq!(shop.db.records(CHAIN).await, vec![]);
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert_eq!(alerts.take(), vec![]);
}

/// The primary returns the payment's log at every recheck, and the secondary never does: no record,
/// and the order stays waiting.
#[tokio::test]
async fn a_payment_log_one_provider_alone_returns_on_a_recheck_stores_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let (order, payment, stored) = pay_hidden(&mut shop, &alerts).await;
    let hash = shop.chain.anvil.block(payment.block).await.hash;
    shop.chain.primary.pass();
    // A record taken from the primary's answer alone would be stored at the first recheck, so the
    // test looks for one after each poll.
    while stored.elapsed() < LAST_DELAY {
        tokio::time::sleep(POLL_PAUSE).await;
        shop.poll().await;
        assert_eq!(shop.db.records(CHAIN).await, vec![]);
    }
    poll_until_rechecked(&mut shop, hash, stored, LOG_RECHECK_DELAYS.len()).await;
    poll_on(&mut shop).await;
    assert_eq!(shop.db.records(CHAIN).await, vec![]);
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert_eq!(alerts.take(), vec![]);
}

/// A reorg replaces the payment's block, remembered for its rechecks, with a block without the
/// payment, and both providers still answer a log request by the old hash with the payment's logs:
/// the reader never asks by the old hash again, and stores no record.
#[tokio::test]
async fn a_remembered_block_a_reorg_replaces_is_never_asked_again() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let (order, payment, _) = pay_hidden(&mut shop, &alerts).await;
    let anvil = &shop.chain.anvil;
    let old = anvil.block(payment.block).await.hash;
    let logs = anvil.rpc("eth_getLogs", json!([{"blockHash": old}])).await;
    assert_eq!(logs.as_array().expect("logs").len(), 2);
    anvil.reorg(2).await;
    assert_ne!(anvil.block(payment.block).await.hash, old);
    for proxy in [&shop.chain.primary, &shop.chain.secondary] {
        let logs = logs.clone();
        proxy.rewrite_answers(move |method, params, answer| {
            if method == "eth_getLogs" && params[0]["blockHash"] == json!(old) {
                *answer = json!({"jsonrpc": "2.0", "id": answer["id"].clone(), "result": logs});
            }
        });
    }
    let started = Instant::now();
    while started.elapsed() < LAST_DELAY {
        shop.poll().await;
        tokio::time::sleep(POLL_PAUSE).await;
    }
    poll_on(&mut shop).await;
    assert_eq!(rechecks(&shop, old), [0, 0]);
    assert_eq!(shop.db.records(CHAIN).await, vec![]);
    assert_eq!(shop.db.order(order.id).await.status, "waiting");
    assert_eq!(alerts.take(), vec![]);
}

/// One block more than `MAX_RECHECKED_BLOCKS` may hold a payment, each in turn: the reader
/// remembers the newest `MAX_RECHECKED_BLOCKS` of them and forgets the oldest, which it asks
/// again fewer times than each other block.
#[tokio::test]
async fn the_oldest_of_more_blocks_than_the_cap_is_forgotten() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let anvil = &shop.chain.anvil;
    let stranger = deploy_runtime(anvil, TOPIC_EMITTER).await;
    let mut numbers = Vec::with_capacity(MAX_RECHECKED_BLOCKS + 1);
    for _ in 0..=MAX_RECHECKED_BLOCKS {
        numbers.push(spoof(anvil, stranger, shop.checkout.address).await);
    }
    assert_looks_paid(anvil, numbers[0], shop.checkout.address).await;
    // A block with no logs as the last, so the stored tip the later polls read again is no block
    // of a recheck.
    anvil.mine(1).await;
    let mut hashes = Vec::with_capacity(numbers.len());
    for number in &numbers {
        hashes.push(anvil.block(*number).await.hash);
    }
    // Each poll reads the stored tip's block again, so a block that was the stored tip after a
    // poll has one read more than its first read and its rechecks.
    let mut tips = Vec::new();
    loop {
        let polled = shop.reader().poll().await.expect("poll");
        tips.push(tip(&shop).await);
        if polled == Polled::Idle {
            break;
        }
    }
    let asked = |shop: &Shop| -> Vec<[usize; 2]> {
        numbers
            .iter()
            .zip(&hashes)
            .map(|(number, hash)| {
                let reads = 1 + usize::from(tips.contains(number));
                [&shop.chain.primary, &shop.chain.secondary].map(|proxy| {
                    reads_of(proxy, *hash)
                        .len()
                        .checked_sub(reads)
                        .expect("the reader read the block")
                })
            })
            .collect()
    };
    let all = [LOG_RECHECK_DELAYS.len(); 2];
    let started = Instant::now();
    while asked(&shop)[MAX_RECHECKED_BLOCKS] != all {
        assert!(
            started.elapsed() < LAST_DELAY + RECHECK_LIMIT,
            "the newest block was asked {:?} times",
            asked(&shop)[MAX_RECHECKED_BLOCKS]
        );
        tokio::time::sleep(POLL_PAUSE).await;
        shop.poll().await;
    }
    poll_on(&mut shop).await;
    let asked = asked(&shop);
    assert!(
        asked[0]
            .iter()
            .all(|asked| *asked < LOG_RECHECK_DELAYS.len()),
        "the oldest block was asked {:?} times",
        asked[0]
    );
    assert!(asked[1..].iter().all(|asked| *asked == all), "{asked:?}");
    assert_eq!(alerts.take(), vec![]);
}

/// A JSON-RPC server error code, as a provider answers a call it cannot serve.
const SERVER_ERROR_CODE: i64 = -32_000;
/// The message of the error the secondary answers one block's log request with.
const REFUSED: &str = "the node refuses this request";

/// Each block's log answers of a recheck stand alone. Two orders paid in two blocks while both
/// providers leave the payments' logs out, so the reader remembers both blocks and rechecks them
/// together. The secondary answers the log request of the first payment's block with an error of
/// its own: the first recheck stores the second payment and pays its order, and the first stays
/// unstored with `provider_unreachable`, as the primary's answer alone stores nothing. Once the
/// secondary answers, the next recheck of the first block stores its payment.
#[tokio::test]
async fn a_log_request_one_provider_refuses_on_a_recheck_leaves_only_its_block_unstored() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let first = shop.order().await;
    let second = shop.order().await;
    leave_out_payment_logs(&shop.chain.primary);
    leave_out_payment_logs(&shop.chain.secondary);
    let first_payment = shop.pay(&first).await;
    let second_payment = shop.pay(&second).await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let stored = Instant::now();
    assert_eq!(tip(&shop).await, second_payment.block + 1);
    assert_eq!(shop.db.records(CHAIN).await, vec![]);
    assert_eq!(alerts.take(), vec![]);
    let first_hash = shop.chain.anvil.block(first_payment.block).await.hash;
    let second_hash = shop.chain.anvil.block(second_payment.block).await.hash;

    shop.chain.primary.pass();
    let refused = json!(first_hash);
    shop.chain
        .secondary
        .rewrite_answers(move |method, params, answer| {
            if method == "eth_getLogs" && params[0]["blockHash"] == refused {
                let id = answer["id"].clone();
                *answer = json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": SERVER_ERROR_CODE, "message": REFUSED}});
            }
        });
    poll_until_rechecked(&mut shop, second_hash, stored, 1).await;
    let record = shop.record_of(second_payment.transaction).await;
    assert_eq!(
        shop.db.order(second.id).await.payment_record_id,
        Some(record.id)
    );
    assert_eq!(shop.db.records(CHAIN).await.len(), 1);
    assert_eq!(shop.db.order(first.id).await.status, "waiting");
    let raised = alerts.take();
    assert!(!raised.is_empty());
    for raised in &raised {
        assert_eq!(raised.name, "provider_unreachable", "{raised:?}");
        assert_eq!(raised.field("provider"), "secondary", "{raised:?}");
    }

    let [asked, _] = rechecks(&shop, first_hash);
    assert_eq!(rechecks(&shop, first_hash), [asked; 2]);
    assert!(asked >= 1 && asked < LOG_RECHECK_DELAYS.len(), "{asked}");
    shop.chain.secondary.pass();
    poll_until_rechecked(&mut shop, first_hash, stored, asked + 1).await;
    let record = shop.record_of(first_payment.transaction).await;
    assert_eq!(
        shop.db.order(first.id).await.payment_record_id,
        Some(record.id)
    );
    assert_eq!(alerts.take(), vec![]);
}
