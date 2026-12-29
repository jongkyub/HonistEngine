//! The batch: a node provider that refuses a batch above its size limit, gives an error to each
//! request past its limit of requests a second, or answers nothing for a while still lets the
//! reader catch up. A read that a provider refused, as a whole or in part, halves the most items
//! the reader asks for in one batch, and a poll whose reads all passed doubles it. Each block is
//! stored once and each payment reported once, a reorg deeper than one poll's limit is recovered,
//! and every due order gets its turn. A refusal is never an answer: no null header, no empty list.
//!
//! A test stands for one second of `Limit::PerTick` with one poll: it calls `tick` after each.

use std::time::Duration;

use alloy_primitives::B256;
use honist_chain::{MAX_BLOCKS_PER_POLL, PROVIDER_CALL_TIMEOUT, Polled};
use honist_checkout::Deadline;
use serde_json::{Value, json};

use crate::support::alerts::{Alerts, Raised};
use crate::support::checkout::{Payment, is_paid_by};
use crate::support::orders::Order;
use crate::support::proxy::{Limit, Proxy};
use crate::support::shop::{InUse, Shop, names};
use crate::support::{CHAIN, poll_until_idle};

/// How far behind its providers the reader is when a test limits them.
const BEHIND: u64 = 500;
/// The payments in the blocks the reader is behind, one in every `BEHIND / PAYMENTS` blocks.
const PAYMENTS: u64 = 10;
/// The largest batch the limit of `Refusal::BatchesAbove` takes, as one thirdweb node does.
const BATCH_LIMIT: usize = 10;
/// The requests the limit of `Refusal::PerSecond` takes in one second, as
/// `https://sepolia.base.org` does.
const PER_SECOND: usize = 25;
/// How long a silent provider holds a header request: past the reader's time bound.
const SILENCE: Duration = PROVIDER_CALL_TIMEOUT.saturating_add(Duration::from_secs(1));
/// The polls a provider stays silent: enough failed reads to halve 100 to 1 (6) and once more.
const SILENT_POLLS: usize = 7;
/// More polls than a limited reader needs to catch up `BEHIND` blocks: with batches of 5 blocks
/// that pass every other poll, 200.
const POLL_LIMIT: usize = 1_000;
/// The depth of the reorg of the recovery test: three seconds' worth of `PER_SECOND` heights, so
/// the walk-back cannot reach the split point within one poll.
const DEEP: u64 = 3 * PER_SECOND as u64;
/// Blocks mined after a limit is lifted: a batch of 6 doubles to 100 over five polls, which store
/// 5 + 11 + 23 + 47 + 95 = 181 blocks, and a read of a full 100 needs 100 more.
const GROW_BACK_BLOCKS: u64 = 4 * MAX_BLOCKS_PER_POLL;
/// The rounds of `GROW_BACK_BLOCKS` mined blocks a test waits for a read of a full batch. On a
/// busy machine a read can outlast `PROVIDER_CALL_TIMEOUT` and halve the batch again; one round
/// without such a read is enough.
const GROW_BACK_ROUNDS: usize = 5;
/// Due orders whose payer the providers disagree on, which stay waiting, ahead of the orders that
/// expire: more than one batch of the limit of `Refusal::BatchesAbove`.
const STUCK: usize = 3 * BATCH_LIMIT;
/// Due orders behind the stuck ones, which expire.
const EXPIRING: usize = 2 * BATCH_LIMIT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// A batch above `BATCH_LIMIT` calls gets HTTP 413 as a whole.
    BatchesAbove,
    /// Each call past `PER_SECOND` in one second gets an error of its own.
    PerSecond,
    /// Every request for a block by its number gets no answer within the time bound, for
    /// `SILENT_POLLS` polls.
    Silent,
}

/// The providers a test limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Limited {
    Primary,
    Both,
}

fn limited(shop: &Shop, which: Limited) -> Vec<&Proxy> {
    match which {
        Limited::Primary => vec![&shop.chain.primary],
        Limited::Both => vec![&shop.chain.primary, &shop.chain.secondary],
    }
}

/// Whether a call asks for a block by its number.
fn is_numbered_header(method: &str, params: &Value) -> bool {
    method == "eth_getBlockByNumber"
        && params[0]
            .as_str()
            .is_some_and(|number| number.starts_with("0x"))
}

fn limit(proxies: &[&Proxy], refusal: Refusal) {
    for proxy in proxies {
        match refusal {
            Refusal::BatchesAbove => proxy.limit(Limit::BatchesAbove(BATCH_LIMIT)),
            Refusal::PerSecond => proxy.limit(Limit::PerTick(PER_SECOND)),
            Refusal::Silent => proxy.delay_calls(SILENCE, is_numbered_header),
        }
    }
}

fn lift(proxies: &[&Proxy]) {
    for proxy in proxies {
        proxy.limit(Limit::None);
        proxy.pass();
    }
}

/// A shop whose reader is `BEHIND` blocks behind the head, with `PAYMENTS` paid orders in them.
async fn behind() -> (Shop, Vec<(Order, Payment)>) {
    let shop = Shop::open(InUse::Checkout).await;
    let mut paid = Vec::new();
    for _ in 0..PAYMENTS {
        let order = shop.order().await;
        let payment = shop.pay(&order).await;
        shop.chain.anvil.mine(BEHIND / PAYMENTS - 1).await;
        paid.push((order, payment));
    }
    (shop, paid)
}

/// The highest stored block number.
async fn stored_tip(shop: &Shop) -> Option<u64> {
    shop.db.stored(CHAIN).await.last().map(|block| block.number)
}

/// The alerts of `raised` that a refusal may raise: a provider that failed a read, and a poll that
/// stored nothing while far behind.
fn refusal_alert(raised: &Raised) -> bool {
    matches!(
        raised.name.as_str(),
        "provider_unreachable" | "reader_stalled"
    )
}

/// The reader catches up `BEHIND` blocks behind `which` limited by `refusal`: it stores every
/// block of the chain once, each payment pays its order once with one `unsafe` message, and a
/// refusal raises no alert that a refusal is not, such as `provider_null_headers` for an error
/// taken as a null header. Once the limit is lifted, the reader's header batches grow back to
/// `MAX_BLOCKS_PER_POLL`.
async fn catches_up(refusal: Refusal, which: Limited) {
    let (alerts, _guard) = Alerts::catch();
    let (mut shop, paid) = behind().await;
    limit(&limited(&shop, which), refusal);
    let silent = if refusal == Refusal::Silent {
        SILENT_POLLS
    } else {
        0
    };
    let polls = catch_up(&mut shop, which, silent, refusal == Refusal::BatchesAbove).await;
    if refusal != Refusal::Silent {
        let refused: usize = limited(&shop, which)
            .iter()
            .map(|proxy| proxy.refused())
            .sum();
        assert!(refused > 0, "the limit refused nothing in {polls} polls");
    }

    assert_eq!(
        shop.db.stored(CHAIN).await,
        shop.chain.blocks(shop.checkout.deployed).await
    );
    let records = shop.db.records(CHAIN).await;
    assert_eq!(records.len(), paid.len(), "{records:?}");
    for (order, payment) in &paid {
        let record = shop.record_of(payment.transaction).await;
        let state = shop.db.order(order.id).await;
        assert_eq!(
            (
                state.status.as_str(),
                state.sequence,
                state.payment_record_id
            ),
            ("unsafe", 1, Some(record.id))
        );
        let messages = shop.db.messages(order.id).await;
        let kinds: Vec<&str> = messages.iter().map(|m| m.kind.as_str()).collect();
        assert_eq!(kinds, vec!["unsafe"]);
    }
    let raised = alerts.take();
    let other: Vec<&Raised> = raised.iter().filter(|r| !refusal_alert(r)).collect();
    assert!(other.is_empty(), "{:?}", other);

    // Lifted: the batches grow back.
    lift(&limited(&shop, which));
    for proxy in limited(&shop, which) {
        proxy.forget_calls();
    }
    let mut largest = Vec::new();
    for _ in 0..GROW_BACK_ROUNDS {
        shop.chain.anvil.mine(GROW_BACK_BLOCKS).await;
        poll_until_idle(shop.reader()).await;
        largest = limited(&shop, which)
            .iter()
            .map(|proxy| {
                let sizes = proxy.batch_sizes("eth_getBlockByNumber");
                sizes.into_iter().max().unwrap_or(0) as u64
            })
            .collect();
        if largest.iter().all(|size| *size == MAX_BLOCKS_PER_POLL) {
            break;
        }
    }
    assert!(
        largest.iter().all(|size| *size == MAX_BLOCKS_PER_POLL),
        "{largest:?}"
    );
    assert_eq!(
        shop.db.stored(CHAIN).await,
        shop.chain.blocks(shop.checkout.deployed).await
    );
}

/// Polls, with one `tick` of the proxies `which` names after each poll, until the stored tip is
/// the head and `silent` polls have passed. A silent provider answers again after them. With
/// `whole` set, a provider refuses a batch only as a whole, so every read of a poll is full or
/// fails, and a poll that stored blocks and left the head further on leaves `Polled::Behind`.
/// Returns the polls.
async fn catch_up(shop: &mut Shop, which: Limited, silent: usize, whole: bool) -> usize {
    let head = shop.chain.anvil.head().await;
    for polls in 1..=POLL_LIMIT {
        if silent > 0 && polls == silent + 1 {
            lift(&limited(shop, which));
        }
        let before = stored_tip(shop).await;
        let polled = shop.reader().poll().await.expect("poll");
        for proxy in limited(shop, which) {
            proxy.tick();
        }
        let after = stored_tip(shop).await;
        if whole && after != before && after < Some(head) {
            assert_eq!(polled, Polled::Behind, "stored up to {after:?} of {head}");
        }
        if polls > silent && stored_tip(shop).await == Some(head) {
            return polls;
        }
    }
    panic!(
        "the reader stored up to {:?} of {head} after {POLL_LIMIT} polls",
        stored_tip(shop).await
    );
}

#[tokio::test]
async fn the_reader_catches_up_behind_a_primary_that_refuses_big_batches() {
    catches_up(Refusal::BatchesAbove, Limited::Primary).await;
}

#[tokio::test]
async fn the_reader_catches_up_behind_two_providers_that_refuse_big_batches() {
    catches_up(Refusal::BatchesAbove, Limited::Both).await;
}

#[tokio::test]
async fn the_reader_catches_up_behind_a_primary_that_limits_requests_a_second() {
    catches_up(Refusal::PerSecond, Limited::Primary).await;
}

#[tokio::test]
async fn the_reader_catches_up_behind_two_providers_that_limit_requests_a_second() {
    catches_up(Refusal::PerSecond, Limited::Both).await;
}

#[tokio::test]
async fn the_reader_catches_up_after_a_primary_answered_nothing_for_a_while() {
    catches_up(Refusal::Silent, Limited::Primary).await;
}

#[tokio::test]
async fn the_reader_catches_up_after_two_providers_answered_nothing_for_a_while() {
    catches_up(Refusal::Silent, Limited::Both).await;
}

/// A reorg `DEEP` blocks deep, one payment in the replaced blocks, behind two providers that limit
/// requests a second: the walk-back goes on over several polls from where it stopped, the
/// recovery stores the new chain, and the dropped payment reverses its order once.
#[tokio::test]
async fn a_reorg_deeper_than_a_second_of_requests_is_recovered_behind_the_limit() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    shop.chain.anvil.mine(DEEP).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    shop.chain.anvil.mine(DEEP / 2).await;
    // On a busy machine a read can outlast `PROVIDER_CALL_TIMEOUT`, and a poll ends idle.
    let mut polls = 0;
    while shop.db.stored(CHAIN).await != shop.chain.blocks(shop.checkout.deployed).await {
        polls += 1;
        assert!(polls <= POLL_LIMIT, "not stored after {POLL_LIMIT} polls");
        shop.reader().poll().await.expect("poll");
    }
    let record = shop.record_of(payment.transaction).await;
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");

    let head = shop.chain.anvil.head().await;
    assert!(head - payment.block < DEEP);
    shop.chain.anvil.reorg(DEEP).await;
    limit(&limited(&shop, Limited::Both), Refusal::PerSecond);
    let new_chain = shop.chain.blocks(shop.checkout.deployed).await;
    let mut polls = 0;
    while shop.db.stored(CHAIN).await != new_chain {
        polls += 1;
        assert!(
            polls <= POLL_LIMIT,
            "not recovered after {POLL_LIMIT} polls"
        );
        shop.reader().poll().await.expect("poll");
        for proxy in limited(&shop, Limited::Both) {
            proxy.tick();
        }
    }
    // More than one poll: the walk-back alone spans more heights than a second's requests.
    assert!(polls > 1, "{polls}");

    let records = shop.db.records(CHAIN).await;
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].dropped && records[0].id == record.id);
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 2));
    let kinds: Vec<String> = shop
        .db
        .messages(order.id)
        .await
        .into_iter()
        .map(|m| m.kind)
        .collect();
    assert_eq!(kinds.len(), 2, "{kinds:?}");
    let raised = alerts.take();
    let other: Vec<&Raised> = raised.iter().filter(|r| !refusal_alert(r)).collect();
    assert!(other.is_empty(), "{:?}", names(&raised));
}

/// `STUCK` due orders whose payer the providers disagree on stay waiting, and `EXPIRING` due
/// orders behind them, behind two providers that refuse a batch above `BATCH_LIMIT`: the expiry
/// step reads a batch of due orders at a time and goes on past a full read of the smaller size,
/// so every order behind the stuck ones expires.
#[tokio::test]
async fn every_due_order_gets_its_turn_behind_providers_that_refuse_big_batches() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let terms = shop.due_terms().await;
    let mut stuck = Vec::new();
    for _ in 0..STUCK {
        let mut next = shop.terms().await;
        next.deadline = terms.deadline;
        stuck.push(shop.order_for(&next).await);
    }
    let mut expiring = Vec::new();
    for _ in 0..EXPIRING {
        let mut next = shop.terms().await;
        next.deadline = Deadline::from_unix_seconds(terms.deadline.unix_seconds() + 1);
        expiring.push(shop.order_for(&next).await);
    }
    let stuck_ids: Vec<String> = stuck
        .iter()
        .map(|order| alloy_primitives::hex::encode(order.id.to_bytes16()))
        .collect();
    let payer = shop.checkout.payer;
    shop.chain.secondary.rewrite(move |method, params, result| {
        let data = params[0]["data"].as_str().unwrap_or_default();
        if is_paid_by(method, params) && stuck_ids.iter().any(|id| data.contains(id)) {
            *result = json!(B256::left_padding_from(payer.as_slice()));
        }
    });
    limit(&limited(&shop, Limited::Both), Refusal::BatchesAbove);
    let last = expiring.last().expect("an order");
    shop.pass_deadline(last).await;

    let mut polls = 0;
    loop {
        let mut waiting = 0;
        for order in &expiring {
            if shop.db.order(order.id).await.status == "waiting" {
                waiting += 1;
            }
        }
        if waiting == 0 {
            break;
        }
        polls += 1;
        assert!(
            polls <= POLL_LIMIT,
            "{waiting} orders still wait after {POLL_LIMIT} polls"
        );
        shop.reader().poll().await.expect("poll");
    }
    for order in &stuck {
        assert_eq!(shop.db.order(order.id).await.status, "waiting");
    }
    for order in &expiring {
        assert_eq!(shop.db.messages(order.id).await.len(), 1);
    }
    let raised = alerts.take();
    assert!(
        raised
            .iter()
            .all(|r| refusal_alert(r) || r.name == "providers_disagree"),
        "{:?}",
        names(&raised)
    );
}

/// How long the measurement follows a chain that makes a block every `BASE_BLOCK_TIME`.
const FOLLOW_FOR: Duration = Duration::from_secs(20);
/// Base's time per block.
const BASE_BLOCK_TIME: Duration = Duration::from_millis(200);
/// The blocks the measurement catches up.
const CATCH_UP_BLOCKS: u64 = 2_000;

/// Measures how many requests a second `ChainReader::run` sends one provider, each request of a
/// batch counted, as `https://sepolia.base.org` counts them: while it follows a local chain that
/// makes a block every `BASE_BLOCK_TIME`, and while it catches up `CATCH_UP_BLOCKS` blocks with a
/// payment in one block of every `BEHIND / PAYMENTS`. `docs/runbook.md` quotes the two numbers.
/// Run with `--ignored --nocapture`.
#[tokio::test]
#[ignore = "a measurement for the runbook"]
async fn measure_the_requests_a_second_a_reader_sends_one_provider() {
    let mut shop = Shop::open(InUse::Checkout).await;
    let mut paid = 0;
    while paid < CATCH_UP_BLOCKS {
        let order = shop.order().await;
        shop.pay(&order).await;
        shop.chain.anvil.mine(BEHIND / PAYMENTS - 1).await;
        paid += BEHIND / PAYMENTS;
    }
    let head = shop.chain.anvil.head().await;
    let reader = shop.take_reader();
    let proxy = &shop.chain.primary;
    proxy.forget_calls();
    let started = std::time::Instant::now();
    let running = tokio::spawn(reader.run());
    while stored_tip(&shop).await < Some(head) {
        assert!(!running.is_finished(), "the reader stopped");
        tokio::time::sleep(BASE_BLOCK_TIME).await;
    }
    let catching_up = proxy.call_count() as f64 / started.elapsed().as_secs_f64();

    proxy.forget_calls();
    let started = std::time::Instant::now();
    while started.elapsed() < FOLLOW_FOR {
        shop.chain.anvil.mine(1).await;
        tokio::time::sleep(BASE_BLOCK_TIME).await;
    }
    let following = proxy.call_count() as f64 / started.elapsed().as_secs_f64();
    running.abort();
    println!(
        "requests a second to one provider: {catching_up:.0} while catching up {CATCH_UP_BLOCKS} \
         blocks, {following:.1} while following a block every {BASE_BLOCK_TIME:?}"
    );
}
