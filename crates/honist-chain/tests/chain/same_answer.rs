//! Two providers that give the same wrong answer agree, so their agreement alone stores nothing
//! that does not answer the request or does not follow the block before it: a header of another
//! block than the one asked for fails both providers, and the reader stores no block whose
//! parent is not the block before it.

use alloy_primitives::B256;
use serde_json::json;

use crate::support::alerts::Alerts;
use crate::support::anvil::{FAR_FINALIZED, quantity};
use crate::support::proxy::is_header;
use crate::support::{CHAIN, TestChain, TestDb};

const MINED: u64 = 10;
const OTHER_HASH: B256 = B256::repeat_byte(0xee);
/// How far above the stored tip the block with another parent is.
const UNLINKED_ABOVE_TIP: u64 = 3;

/// Both providers answer each request for block n's header with block n + 1's header, a chain of
/// headers that link up, one height off.
#[tokio::test]
async fn providers_that_both_answer_the_next_block_store_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(MINED).await;
    for proxy in [&chain.primary, &chain.secondary] {
        proxy.rewrite_requests(|method, params| {
            if method == "eth_getBlockByNumber"
                && params[0].as_str().is_some_and(|tag| tag.starts_with("0x"))
            {
                params[0] = json!(format!("{:#x}", quantity(&params[0]) + 1));
            }
        });
    }
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, vec![]);
    let raised = alerts.take();
    let names: Vec<(&str, &str)> = raised
        .iter()
        .map(|alert| (alert.name.as_str(), alert.field("provider")))
        .collect();
    assert_eq!(
        names,
        vec![
            ("provider_unreachable", "primary"),
            ("provider_unreachable", "secondary")
        ]
    );

    for proxy in [&chain.primary, &chain.secondary] {
        proxy.pass();
    }
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}

#[tokio::test]
async fn providers_that_both_name_another_parent_for_a_new_block_store_up_to_the_block_before_it() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let tip = db.stored(CHAIN).await.last().expect("tip").number;

    chain.anvil.mine(MINED).await;
    let unlinked = tip + UNLINKED_ABOVE_TIP;
    for proxy in [&chain.primary, &chain.secondary] {
        proxy.rewrite(move |method, params, result| {
            if is_header(method, params, unlinked) {
                result["parentHash"] = json!(OTHER_HASH);
            }
        });
    }
    reader.poll().await.expect("poll");
    let mut expected = chain.blocks(deployed).await;
    expected.retain(|block| block.number < unlinked);
    assert_eq!(db.stored(CHAIN).await, expected);
    assert_eq!(alerts.take(), vec![]);

    for proxy in [&chain.primary, &chain.secondary] {
        proxy.pass();
    }
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}
