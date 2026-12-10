//! Logs: the reader asks for a block's logs only when the block's bloom may hold a checkout
//! contract's address, by the block's hash (EIP-234), from every checkout contract row and token
//! row of the chain. A log answer that names another block, a removed log, or an address the
//! request did not name fails the provider.

use std::collections::BTreeSet;

use alloy_primitives::{Address, B256, Bloom, BloomInput};
use serde_json::{Value, json};

use crate::support::alerts::Alerts;
use crate::support::anvil::{FAR_FINALIZED, quantity};
use crate::support::checkout::Checkout;
use crate::support::proxy::{Proxy, is_header};
use crate::support::{CHAIN, OTHER_CHAIN, TestChain, TestDb};

const LOG_REQUEST: &str = "eth_getLogs";
/// Blocks mined after the block a test looks at, so it is not the head.
const BLOCKS_AFTER: u64 = 2;
const OTHER_HASH: B256 = B256::repeat_byte(0xee);
/// An address that is no checkout contract or token row of the chain.
const NOT_ASKED: Address = Address::repeat_byte(0xaa);

/// The block hash and the addresses of each log request a proxy received. A request by block
/// number, rather than by hash, fails here.
fn log_requests(proxy: &Proxy) -> Vec<(B256, BTreeSet<Address>)> {
    proxy
        .calls(LOG_REQUEST)
        .iter()
        .map(|params| {
            let filter = &params[0];
            assert!(
                filter.get("fromBlock").is_none() && filter.get("toBlock").is_none(),
                "a log request by number: {filter}"
            );
            let hash = serde_json::from_value(filter["blockHash"].clone()).expect("blockHash");
            // One address is sent as a value, several as an array.
            let address = filter["address"].clone();
            let addresses: Vec<Address> = if address.is_array() {
                serde_json::from_value(address)
            } else {
                serde_json::from_value(address).map(|address| vec![address])
            }
            .expect("address");
            (hash, addresses.into_iter().collect())
        })
        .collect()
}

#[tokio::test]
async fn a_payment_is_stored_with_its_token_transfer_in_log_index_order() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let checkout = Checkout::deploy(&chain.anvil, CHAIN).await;
    db.add_contract(CHAIN, checkout.address, checkout.deployed)
        .await;
    db.add_token(CHAIN, checkout.token).await;
    // A token row of another chain is no token of this chain.
    db.add_token(OTHER_CHAIN, NOT_ASKED).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    // The token logged its mint and its approval, the checkout contract nothing: no log request.
    assert_eq!(
        db.stored(CHAIN).await,
        chain.blocks(checkout.deployed).await
    );
    for proxy in [&chain.primary, &chain.secondary] {
        assert_eq!(log_requests(proxy), vec![]);
    }

    let payment = checkout.pay(&chain.anvil).await;
    chain.anvil.mine(BLOCKS_AFTER).await;
    // The secondary lists the block's logs in reverse order, which changes nothing in the block.
    chain.secondary.rewrite(|method, _, result| {
        if method == LOG_REQUEST {
            result.as_array_mut().expect("logs").reverse();
        }
    });
    reader.poll().await.expect("poll");
    assert_eq!(
        db.stored(CHAIN).await,
        chain.blocks(checkout.deployed).await
    );
    let paid = chain.anvil.block(payment.block).await;
    let asked = BTreeSet::from([checkout.address, checkout.token]);
    for proxy in [&chain.primary, &chain.secondary] {
        assert_eq!(log_requests(proxy), vec![(paid.hash, asked.clone())]);
    }

    // The block's one payment record: the `OrderPaid` log at index 0, its transfer at index 1.
    let records = db.records(CHAIN).await;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(
        (
            record.block_number,
            record.block_hash,
            record.transaction,
            record.log_index,
            record.transfer,
            record.order_id,
            record.payer,
        ),
        (
            paid.number,
            paid.hash,
            payment.transaction,
            0,
            Some(1),
            payment.order_id,
            checkout.payer,
        )
    );
    // No order holds the payment's order id, so the record waits for one.
    assert!(!record.dropped && !record.applied);
    let raised = alerts.take();
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "payment_for_unknown_order_id");
    assert_eq!(
        raised[0].field("order"),
        payment.order_id.as_uuid().to_string()
    );
}

#[tokio::test]
async fn a_block_whose_bloom_holds_no_checkout_contract_address_causes_no_log_request() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (checkout, deployed) = chain.anvil.deploy_emitter().await;
    let (token, _) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, checkout, deployed).await;
    db.add_token(CHAIN, token).await;
    let mut reader = db.start_reader(&chain).await.expect("start");

    // Empty blocks and a block with a log of the token alone.
    chain.anvil.mine(BLOCKS_AFTER).await;
    chain.anvil.emit(token, b"transfer").await;
    chain.anvil.mine(BLOCKS_AFTER).await;
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    for proxy in [&chain.primary, &chain.secondary] {
        assert_eq!(proxy.calls(LOG_REQUEST), Vec::<Value>::new());
    }

    // A block with a log of the checkout contract is read, by its hash.
    let number = chain.anvil.emit(checkout, b"payment").await;
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    let hash = chain.anvil.block(number).await.hash;
    for proxy in [&chain.primary, &chain.secondary] {
        assert_eq!(
            log_requests(proxy),
            vec![(hash, BTreeSet::from([checkout, token]))]
        );
    }
    assert_eq!(alerts.take_besides_emitter(checkout), vec![]);
}

type AnswerFault = fn(&mut Value, u64);

/// Each way the secondary's answer to the log request of block `n` can be wrong, and the alert
/// it raises: two answers that differ by a log are a disagreement, and an answer that does not
/// answer the request fails the provider.
const BAD_ANSWERS: [(&str, &str, AnswerFault); 7] = [
    ("lacks one log", "providers_disagree", |logs, _| {
        logs.as_array_mut().expect("logs").pop();
    }),
    ("holds one more log", "providers_disagree", |logs, _| {
        let logs = logs.as_array_mut().expect("logs");
        let mut extra = logs[0].clone();
        let index = quantity(&extra["logIndex"]) + 1;
        extra["logIndex"] = json!(format!("{index:#x}"));
        logs.push(extra);
    }),
    (
        "holds a log of another block hash",
        "provider_unreachable",
        |logs, _| {
            for log in logs.as_array_mut().expect("logs") {
                log["blockHash"] = json!(OTHER_HASH);
            }
        },
    ),
    (
        "holds a log of another block number",
        "provider_unreachable",
        |logs, n| {
            for log in logs.as_array_mut().expect("logs") {
                log["blockNumber"] = json!(format!("{:#x}", n + 1));
            }
        },
    ),
    ("holds a removed log", "provider_unreachable", |logs, _| {
        for log in logs.as_array_mut().expect("logs") {
            log["removed"] = json!(true);
        }
    }),
    (
        "holds a log without its index",
        "provider_unreachable",
        // A log whose index is null parses, so only the reader's own check refuses it.
        |logs, _| logs[0]["logIndex"] = json!(null),
    ),
    (
        "holds a log of an address not asked for",
        "provider_unreachable",
        |logs, _| {
            for log in logs.as_array_mut().expect("logs") {
                log["address"] = json!(NOT_ASKED);
            }
        },
    ),
];

#[tokio::test]
async fn a_log_answer_that_differs_or_does_not_answer_the_request_stores_nothing_and_alerts() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    for (name, alert, fault) in BAD_ANSWERS {
        let stored = db.stored(CHAIN).await;
        let number = chain.anvil.emit(emitter, name.as_bytes()).await;
        chain.anvil.mine(BLOCKS_AFTER).await;
        chain.secondary.rewrite(move |method, _, result| {
            if method == LOG_REQUEST {
                fault(result, number);
            }
        });
        reader.poll().await.expect("poll");
        assert_eq!(db.stored(CHAIN).await, stored, "{name}: stored a block");
        let raised = alerts.take_besides_emitter(emitter);
        assert_eq!(raised.len(), 1, "{name}: {raised:?}");
        assert_eq!(raised[0].name, alert, "{name}: {raised:?}");
        assert_eq!(raised[0].field("chain"), CHAIN.get().to_string(), "{name}");
        if alert == "providers_disagree" {
            assert_eq!(raised[0].field("number"), number.to_string(), "{name}");
        } else {
            assert_eq!(raised[0].field("provider"), "secondary", "{name}");
        }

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

/// A bloom may hold an address that did not log, since other inputs can set the same bits. Both
/// providers then answer the log request with no log, and the block is stored without one.
#[tokio::test]
async fn a_bloom_that_holds_a_checkout_address_by_chance_stores_the_block_without_a_log() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    chain.anvil.mine(1).await;
    let number = chain.anvil.head().await;
    chain.anvil.mine(BLOCKS_AFTER).await;
    for proxy in [&chain.primary, &chain.secondary] {
        proxy.forget_calls();
        proxy.rewrite(move |method, params, result| {
            if is_header(method, params, number) {
                let mut bloom: Bloom =
                    serde_json::from_value(result["logsBloom"].clone()).expect("bloom");
                bloom.accrue(BloomInput::Raw(emitter.as_slice()));
                result["logsBloom"] = json!(bloom);
            }
        });
    }
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    let hash = chain.anvil.block(number).await.hash;
    for proxy in [&chain.primary, &chain.secondary] {
        assert_eq!(log_requests(proxy), vec![(hash, BTreeSet::from([emitter]))]);
    }
    // A log of the emitter would raise `unreadable_checkout_log`: the block holds none.
    assert_eq!(db.records(CHAIN).await, vec![]);
    assert_eq!(alerts.take(), vec![]);
}
