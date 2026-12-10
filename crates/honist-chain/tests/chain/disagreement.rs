//! Disagreement and failure: a block whose block facts differ between the providers is not
//! stored, nor any block after it, and the alert names the chain, the block, and both hashes. A
//! provider that fails, answers too slowly, or answers a quantity that is not a hex string stores
//! nothing and raises its own alert.

use std::time::{Duration, Instant};

use alloy_primitives::{Address, B256, Bloom, BloomInput};
use honist_chain::{PROVIDER_CALL_TIMEOUT, Polled};
use serde_json::{Value, json};

use crate::support::alerts::Alerts;
use crate::support::anvil::{FAR_FINALIZED, quantity};
use crate::support::proxy::{Behavior, is_header};
use crate::support::{CHAIN, TestChain, TestDb};

/// Blocks mined after the block a fault changes, which must not be stored either.
const BLOCKS_AFTER: u64 = 2;
/// How much longer than `PROVIDER_CALL_TIMEOUT` a test lets a poll take.
const SLACK: Duration = Duration::from_secs(2);
/// A delay that takes a poll without a time bound on the delayed call past the test's bound.
const TOO_SLOW: Duration = PROVIDER_CALL_TIMEOUT
    .saturating_add(SLACK)
    .saturating_add(SLACK);

const OTHER_HASH: B256 = B256::repeat_byte(0xee);
/// A checkout contract row of the chain with no code, so a log may name it.
const OTHER_CONTRACT: Address = Address::repeat_byte(0xaa);

/// Each log of block `number` in a result of `eth_getLogs`.
fn logs_of<'a>(method: &str, result: &'a mut Value, number: u64) -> Vec<&'a mut Value> {
    if method != "eth_getLogs" {
        return Vec::new();
    }
    result
        .as_array_mut()
        .expect("logs")
        .iter_mut()
        .filter(|log| quantity(&log["blockNumber"]) == number)
        .collect()
}

type Fault = fn(&str, &Value, &mut Value, u64);

/// Each way the secondary provider's block facts of one block can differ from the primary's.
const FAULTS: [(&str, Fault); 9] = [
    ("another hash", |method, params, result, n| {
        if is_header(method, params, n) {
            result["hash"] = json!(OTHER_HASH);
        }
        // The provider's logs of that block name the same other hash, as a real provider's do.
        for log in logs_of(method, result, n) {
            log["blockHash"] = json!(OTHER_HASH);
        }
    }),
    ("another parent hash", |method, params, result, n| {
        if is_header(method, params, n) {
            result["parentHash"] = json!(OTHER_HASH);
        }
    }),
    ("another block time", |method, params, result, n| {
        if is_header(method, params, n) {
            let time = quantity(&result["timestamp"]) + 1;
            result["timestamp"] = json!(format!("{time:#x}"));
        }
    }),
    // The bloom still holds the checkout contract's address, so both providers read the same
    // logs, and the bloom is the only difference.
    ("another logs bloom", |method, params, result, n| {
        if is_header(method, params, n) {
            let mut bloom: Bloom =
                serde_json::from_value(result["logsBloom"].clone()).expect("bloom");
            bloom.accrue(BloomInput::Raw(OTHER_HASH.as_slice()));
            result["logsBloom"] = json!(bloom);
        }
    }),
    ("a log with other data", |method, _, result, n| {
        for log in logs_of(method, result, n) {
            log["data"] = json!("0xdead");
        }
    }),
    ("a log with other topics", |method, _, result, n| {
        for log in logs_of(method, result, n) {
            log["topics"] = json!([OTHER_HASH]);
        }
    }),
    (
        "a log of another checkout contract",
        |method, _, result, n| {
            for log in logs_of(method, result, n) {
                log["address"] = json!(OTHER_CONTRACT);
            }
        },
    ),
    ("a log with another log index", |method, _, result, n| {
        for log in logs_of(method, result, n) {
            let index = quantity(&log["logIndex"]) + 1;
            log["logIndex"] = json!(format!("{index:#x}"));
        }
    }),
    ("a log of another transaction", |method, _, result, n| {
        for log in logs_of(method, result, n) {
            log["transactionHash"] = json!(OTHER_HASH);
        }
    }),
];

#[tokio::test]
async fn a_block_the_providers_disagree_on_is_not_stored_nor_any_block_after_it() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    db.add_contract(CHAIN, OTHER_CONTRACT, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    for (name, fault) in FAULTS {
        let stored = db.stored(CHAIN).await;
        let number = chain.anvil.emit(emitter, name.as_bytes()).await;
        chain.anvil.mine(BLOCKS_AFTER).await;
        let hash = chain.anvil.block(number).await.hash;
        chain
            .secondary
            .rewrite(move |method, params, result| fault(method, params, result, number));
        // The secondary holds a block of hash OTHER_HASH at `number`, with that block's logs.
        chain.secondary.rewrite_requests(move |method, params| {
            if method == "eth_getLogs" && params[0]["blockHash"] == json!(OTHER_HASH) {
                params[0]["blockHash"] = json!(hash);
            }
        });
        assert_eq!(reader.poll().await.expect("poll"), Polled::Idle, "{name}");
        assert_eq!(db.stored(CHAIN).await, stored, "{name}: stored a block");

        let raised = alerts.take_besides_emitter(emitter);
        assert_eq!(raised.len(), 1, "{name}: {raised:?}");
        let alert = &raised[0];
        assert_eq!(alert.name, "providers_disagree", "{name}");
        assert_eq!(alert.field("chain"), CHAIN.get().to_string(), "{name}");
        assert_eq!(alert.field("number"), number.to_string(), "{name}");
        assert_eq!(alert.field("primary_hash"), hash.to_string(), "{name}");
        let secondary = if name == "another hash" {
            OTHER_HASH
        } else {
            hash
        };
        assert_eq!(
            alert.field("secondary_hash"),
            secondary.to_string(),
            "{name}"
        );

        chain.secondary.pass();
        reader.poll().await.expect("poll");
        assert_eq!(
            db.stored(CHAIN).await,
            chain.blocks(deployed).await,
            "{name}"
        );
        assert_eq!(alerts.take_besides_emitter(emitter), vec![], "{name}");
    }
}

#[tokio::test]
async fn a_provider_that_fails_or_answers_too_slowly_stores_nothing_and_alerts() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    let too_slow = Behavior::Delay(PROVIDER_CALL_TIMEOUT + SLACK);
    for (proxy, provider) in [(&chain.primary, "primary"), (&chain.secondary, "secondary")] {
        for (fault, behavior) in [
            ("unreachable", Behavior::Drop),
            ("too slow", too_slow.clone()),
        ] {
            let stored = db.stored(CHAIN).await;
            chain.anvil.emit(emitter, fault.as_bytes()).await;
            proxy.set(behavior);
            let started = Instant::now();
            assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
            assert!(
                started.elapsed() < PROVIDER_CALL_TIMEOUT + SLACK,
                "{provider} {fault}"
            );
            assert_eq!(db.stored(CHAIN).await, stored, "{provider} {fault}");
            let raised = alerts.take_besides_emitter(emitter);
            assert_eq!(raised.len(), 1, "{provider} {fault}: {raised:?}");
            assert_eq!(raised[0].name, "provider_unreachable", "{provider} {fault}");
            assert_eq!(raised[0].field("chain"), CHAIN.get().to_string());
            assert_eq!(raised[0].field("provider"), provider);

            proxy.pass();
            reader.poll().await.expect("poll");
            assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
            assert_eq!(alerts.take_besides_emitter(emitter), vec![]);
        }
    }
}

/// Picks the calls of one kind, given the height of the stored tip, which a recovery replaces.
type Kind = fn(&str, &Value, u64) -> bool;

/// Each kind of call a recovery poll makes, in the order the poll makes them.
const CALL_KINDS: [(&str, Kind); 5] = [
    ("the head", |method, _, _| method == "eth_blockNumber"),
    (
        "the header read of the tip's height",
        |method, params, tip| is_header(method, params, tip),
    ),
    ("the log read", |method, _, _| method == "eth_getLogs"),
    ("the finalized block", |method, params, _| {
        method == "eth_getBlockByNumber" && params[0] == json!("finalized")
    }),
    ("the walk-back's hash read", |method, params, tip| {
        method == "eth_getBlockByNumber"
            && params[0].as_str().is_some_and(|tag| tag.starts_with("0x"))
            && quantity(&params[0]) < tip
    }),
];

/// Every kind of call is bounded on its own: the secondary delays one kind at a time while the
/// stored tip is replaced by a block with a checkout contract log, so the poll would recover
/// with each kind of call.
#[tokio::test]
async fn each_kind_of_provider_call_is_bounded_on_its_own() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(BLOCKS_AFTER).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    for (kind, picks) in CALL_KINDS {
        let stored = db.stored(CHAIN).await;
        let tip = stored.last().expect("tip").number;
        chain.anvil.rollback(1).await;
        chain.anvil.emit(emitter, kind.as_bytes()).await;
        chain
            .secondary
            .delay_calls(TOO_SLOW, move |method, params| picks(method, params, tip));
        let polled = tokio::time::timeout(PROVIDER_CALL_TIMEOUT + SLACK, reader.poll())
            .await
            .unwrap_or_else(|_| panic!("{kind}: the poll waited without a bound"));
        assert_eq!(polled.expect("poll"), Polled::Idle, "{kind}");
        assert_eq!(db.stored(CHAIN).await, stored, "{kind}");
        let raised = alerts.take_besides_emitter(emitter);
        assert_eq!(raised.len(), 1, "{kind}: {raised:?}");
        assert_eq!(raised[0].name, "provider_unreachable", "{kind}");
        assert_eq!(raised[0].field("provider"), "secondary", "{kind}");

        chain.secondary.pass();
        reader.poll().await.expect("poll");
        assert_eq!(
            db.stored(CHAIN).await,
            chain.blocks(deployed).await,
            "{kind}"
        );
        assert_eq!(alerts.take_besides_emitter(emitter), vec![], "{kind}");
    }
}

type Answer = fn() -> Value;

/// Each answer that is not a quantity of `0x` and at least one hex digit.
const NOT_QUANTITIES: [(&str, Answer); 6] = [
    ("no digit", || json!("0x")),
    ("a JSON number", || json!(16)),
    ("no 0x", || json!("10")),
    ("a sign", || json!("0x+1")),
    ("more than 64 bits", || json!("0x10000000000000000")),
    ("null", || Value::Null),
];

#[tokio::test]
async fn a_quantity_that_is_not_a_hex_string_fails_the_provider() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    for (name, answer) in NOT_QUANTITIES {
        for field in ["head", "number", "timestamp"] {
            let stored = db.stored(CHAIN).await;
            let next = chain.anvil.emit(emitter, name.as_bytes()).await;
            chain.secondary.rewrite(move |method, params, result| {
                if field == "head" {
                    if method == "eth_blockNumber" {
                        *result = answer();
                    }
                } else if is_header(method, params, next) {
                    result[field] = answer();
                }
            });
            reader.poll().await.expect("poll");
            assert_eq!(db.stored(CHAIN).await, stored, "{field} {name}");
            let raised = alerts.take_besides_emitter(emitter);
            assert_eq!(raised.len(), 1, "{field} {name}: {raised:?}");
            assert_eq!(raised[0].name, "provider_unreachable", "{field} {name}");
            assert_eq!(raised[0].field("provider"), "secondary", "{field} {name}");

            chain.secondary.pass();
            reader.poll().await.expect("poll");
            assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
            assert_eq!(alerts.take_besides_emitter(emitter), vec![]);
        }
    }
}
