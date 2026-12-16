//! A provider that answers null for the header of a block below its own newest block, in
//! `NULL_HEADER_ALERT_POLLS` polls in a row, raises `provider_null_headers` once for that stretch.
//! The alert names the chain, the provider's position, and the number of polls, and no part of a
//! provider URL. A poll in which the provider answers every such header ends the stretch, a poll
//! that asks it for none leaves the count as it is, and a null for the newest block itself counts
//! for nothing. Each of the three header reads counts: the read of new blocks, the read of hashes,
//! and the read of the usable safe block.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use honist_chain::{ChainReader, NULL_HEADER_ALERT_POLLS};
use serde_json::{Value, json};

use crate::support::alerts::{Alerts, Raised};
use crate::support::anvil::quantity;
use crate::support::proxy::Proxy;
use crate::support::shop::{FINALIZED_LAG, SAFE_LAG, SLOTS_IN_AN_EPOCH};
use crate::support::{CHAIN, TestChain, TestDb, poll_until_idle};

const ALERT: &str = "provider_null_headers";
/// Blocks anvil mines after the emitter's deploy before the reader starts, so the `finalized`
/// level lies above the deployed block.
const PREMINED: u64 = 2 * FINALIZED_LAG;
/// Polls a test makes past the alert, in which no second alert of the stretch may come.
const POLLS_PAST_THE_ALERT: u32 = 3;
/// The polls of a stretch that ends one poll short of the alert.
const ONE_SHORT: u32 = NULL_HEADER_ALERT_POLLS - 1;

/// The block numbers a provider answers null for, which a test sets before each poll.
type Nulls = Arc<Mutex<BTreeSet<u64>>>;

/// A chain whose `safe` and `finalized` levels follow the head, with an emitter row whose blocks
/// the reader has stored.
async fn start() -> (TestDb, TestChain, ChainReader) {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, SLOTS_IN_AN_EPOCH).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(PREMINED).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    poll_until_idle(&mut reader).await;
    (db, chain, reader)
}

/// Makes `proxy` answer null for the header of each block the returned set holds.
fn answer_null(proxy: &Proxy) -> Nulls {
    let nulls = Nulls::default();
    let held = Arc::clone(&nulls);
    proxy.rewrite(move |method, params, result| {
        if method == "eth_getBlockByNumber"
            && params[0].as_str().is_some_and(|tag| tag.starts_with("0x"))
            && held.lock().expect("nulls").contains(&quantity(&params[0]))
        {
            *result = Value::Null;
        }
    });
    nulls
}

/// The `provider_null_headers` alerts raised since the last call.
fn null_header_alerts(alerts: &Alerts) -> Vec<Raised> {
    alerts
        .take()
        .into_iter()
        .filter(|raised| raised.name == ALERT)
        .collect()
}

/// Mines `blocks` blocks, makes the provider answer null for the blocks `pick` names from the new
/// head, and polls once.
async fn poll_with(
    chain: &TestChain,
    reader: &mut ChainReader,
    nulls: &Nulls,
    blocks: u64,
    pick: impl Fn(u64) -> Vec<u64>,
) {
    chain.anvil.mine(blocks).await;
    let head = chain.anvil.head().await;
    *nulls.lock().expect("nulls") = pick(head).into_iter().collect();
    reader.poll().await.expect("poll");
}

/// Every block from the deployed block up to the one below the head: each read of the poll that
/// asks for a header below the head gets null.
fn every_block_below(head: u64) -> Vec<u64> {
    (0..head).collect()
}

/// Polls `polls` times with nulls for every block below the head, and returns the alerts.
async fn stretch(
    chain: &TestChain,
    reader: &mut ChainReader,
    nulls: &Nulls,
    alerts: &Alerts,
    polls: u32,
) -> Vec<Raised> {
    for _ in 0..polls {
        poll_with(chain, reader, nulls, 1, every_block_below).await;
    }
    null_header_alerts(alerts)
}

fn assert_alert(raised: &[Raised], provider: &str, proxies: [&Proxy; 2]) {
    assert_eq!(raised.len(), 1, "{raised:?}");
    let alert = &raised[0];
    assert_eq!(alert.field("chain"), CHAIN.get().to_string());
    assert_eq!(alert.field("provider"), provider);
    assert_eq!(alert.field("polls"), NULL_HEADER_ALERT_POLLS.to_string());
    for proxy in proxies {
        let address = proxy.url.authority().to_owned();
        for value in alert.fields.values() {
            assert!(!value.contains(&address), "{alert:?}");
        }
    }
}

#[tokio::test]
async fn a_stretch_of_null_headers_alerts_once_and_a_new_stretch_alerts_again() {
    let (alerts, _guard) = Alerts::catch();
    let (_db, chain, mut reader) = start().await;
    let nulls = answer_null(&chain.secondary);
    let proxies = [&chain.primary, &chain.secondary];

    let raised = stretch(&chain, &mut reader, &nulls, &alerts, ONE_SHORT).await;
    assert_eq!(raised, vec![]);
    let raised = stretch(&chain, &mut reader, &nulls, &alerts, 1).await;
    assert_alert(&raised, "secondary", proxies);
    let raised = stretch(&chain, &mut reader, &nulls, &alerts, POLLS_PAST_THE_ALERT).await;
    assert_eq!(raised, vec![], "a second alert in one stretch");

    // One poll in which the secondary answers every header ends the stretch.
    poll_with(&chain, &mut reader, &nulls, 1, |_| Vec::new()).await;
    assert_eq!(null_header_alerts(&alerts), vec![]);
    let raised = stretch(&chain, &mut reader, &nulls, &alerts, ONE_SHORT).await;
    assert_eq!(raised, vec![]);
    let raised = stretch(&chain, &mut reader, &nulls, &alerts, 1).await;
    assert_alert(&raised, "secondary", proxies);
}

#[tokio::test]
async fn the_alert_names_the_primary_when_the_primary_answers_null() {
    let (alerts, _guard) = Alerts::catch();
    let (_db, chain, mut reader) = start().await;
    let nulls = answer_null(&chain.primary);
    let raised = stretch(
        &chain,
        &mut reader,
        &nulls,
        &alerts,
        NULL_HEADER_ALERT_POLLS,
    )
    .await;
    assert_alert(&raised, "primary", [&chain.primary, &chain.secondary]);
}

/// A null for the newest block alone, which may still be on its way to the node that answers the
/// header request, counts for nothing.
#[tokio::test]
async fn a_null_for_the_newest_block_alone_is_no_alert() {
    let (alerts, _guard) = Alerts::catch();
    let (_db, chain, mut reader) = start().await;
    let nulls = answer_null(&chain.secondary);
    for _ in 0..NULL_HEADER_ALERT_POLLS + POLLS_PAST_THE_ALERT {
        poll_with(&chain, &mut reader, &nulls, 1, |head| vec![head]).await;
    }
    assert_eq!(null_header_alerts(&alerts), vec![]);
}

/// A poll that ends before it asks the secondary for any header, because the primary gives no
/// newest block, leaves the secondary's count as it is.
#[tokio::test]
async fn a_poll_that_asks_for_no_header_keeps_the_count() {
    let (alerts, _guard) = Alerts::catch();
    let (_db, chain, mut reader) = start().await;
    let nulls = answer_null(&chain.secondary);
    let raised = stretch(&chain, &mut reader, &nulls, &alerts, ONE_SHORT).await;
    assert_eq!(raised, vec![]);

    chain.primary.rewrite_answers(|method, _, answer| {
        if method == "eth_blockNumber" {
            *answer = json!({
                "jsonrpc": "2.0",
                "id": answer["id"],
                "error": {"code": -32000, "message": "no head"},
            });
        }
    });
    poll_with(&chain, &mut reader, &nulls, 1, every_block_below).await;
    assert_eq!(null_header_alerts(&alerts), vec![]);
    chain.primary.pass();

    let raised = stretch(&chain, &mut reader, &nulls, &alerts, 1).await;
    assert_alert(&raised, "secondary", [&chain.primary, &chain.secondary]);
}

/// The secondary answers null for one block of one read only, and the reader alerts after the
/// stretch: `blocks` blocks mined before each poll, and `pick` naming that block from the stored
/// tip when the stretch begins and the head.
async fn one_read_alerts(blocks: u64, pick: fn(u64, u64) -> Vec<u64>) {
    let (alerts, _guard) = Alerts::catch();
    let (db, chain, mut reader) = start().await;
    let tip = db
        .stored(CHAIN)
        .await
        .last()
        .expect("a stored block")
        .number;
    let nulls = answer_null(&chain.secondary);
    for _ in 0..ONE_SHORT {
        poll_with(&chain, &mut reader, &nulls, blocks, |head| pick(tip, head)).await;
    }
    assert_eq!(null_header_alerts(&alerts), vec![]);
    poll_with(&chain, &mut reader, &nulls, blocks, |head| pick(tip, head)).await;
    assert_alert(
        &null_header_alerts(&alerts),
        "secondary",
        [&chain.primary, &chain.secondary],
    );
}

/// The read of new blocks: two blocks a poll, and a null for the block above the stored tip, which
/// lies below the head. The reader then stores no new block, so the stored tip stays where the
/// stretch began, and the safe block it holds at or below the `safe` level is that tip.
#[tokio::test]
async fn a_null_in_the_read_of_new_blocks_counts() {
    one_read_alerts(2, |tip, _| vec![tip + 1]).await;
}

/// The read of the usable safe block: one block a poll, so the read of new blocks starts at the
/// block below the head, and a null for the safe block, `SAFE_LAG` below the head.
#[tokio::test]
async fn a_null_in_the_read_of_the_safe_block_counts() {
    one_read_alerts(1, |_, head| vec![head - SAFE_LAG]).await;
}

/// The read of hashes: one block a poll, and a null for the finalized block, `FINALIZED_LAG` below
/// the head, which the prune asks for while a stored block lies below it.
#[tokio::test]
async fn a_null_in_the_read_of_hashes_counts() {
    one_read_alerts(1, |_, head| vec![head - FINALIZED_LAG]).await;
}
