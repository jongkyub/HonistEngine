//! Lag: a provider behind the stored tip, or one that lacks a block it should have, stores
//! nothing more and raises no alert. The next poll reads again.

use serde_json::json;

use crate::support::alerts::Alerts;
use crate::support::anvil::FAR_FINALIZED;
use crate::support::{CHAIN, TestChain, TestDb};

const MINED: u64 = 10;
/// The JSON-RPC error code anvil 1.10.1 answers a log request for an unknown block hash with.
const UNKNOWN_BLOCK_CODE: i64 = -32_000;

#[tokio::test]
async fn a_provider_behind_the_stored_tip_stores_nothing_and_raises_no_alert() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(MINED).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let stored = db.stored(CHAIN).await;
    let tip = stored.last().expect("tip").number;

    chain.anvil.emit(emitter, b"later").await;
    chain.anvil.mine(MINED).await;
    for behind in [tip - 1, tip - MINED] {
        chain.secondary.rewrite(move |method, _, result| {
            if method == "eth_blockNumber" {
                *result = json!(format!("{behind:#x}"));
            }
        });
        reader.poll().await.expect("poll");
        assert_eq!(db.stored(CHAIN).await, stored, "head {behind}");
        assert_eq!(alerts.take(), vec![], "head {behind}");
    }

    chain.secondary.pass();
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}

#[tokio::test]
async fn a_provider_that_lacks_the_next_block_stores_nothing_and_raises_no_alert() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let stored = db.stored(CHAIN).await;

    // The secondary reports a head that holds the next block, but answers that block with null,
    // as a load-balanced provider does when its request reaches a node that is behind.
    let next = chain.anvil.emit(emitter, b"next").await;
    chain.anvil.mine(MINED).await;
    chain.secondary.rewrite(move |method, params, result| {
        if method == "eth_getBlockByNumber" && params[0] == json!(format!("{next:#x}")) {
            *result = json!(null);
        }
    });
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, stored);
    assert_eq!(alerts.take(), vec![]);

    chain.secondary.pass();
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take(), vec![]);
}

/// A node that does not hold the block a log request's hash names answers with an error
/// (EIP-234), as a load-balanced provider's node that is a block behind does. The provider lacks
/// that block for this poll, and the blocks before it are stored.
#[tokio::test]
async fn a_provider_whose_log_request_of_a_block_gets_an_unknown_block_error_lacks_that_block() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    // A block before the lacking one also has its logs read, and is stored.
    chain.anvil.emit(emitter, b"before").await;
    chain.anvil.mine(MINED).await;
    let lacking = chain.anvil.emit(emitter, b"lacking").await;
    chain.anvil.mine(MINED).await;
    let lacking_hash = chain.anvil.block(lacking).await.hash;
    chain
        .secondary
        .rewrite_answers(move |method, params, answer| {
            if method == "eth_getLogs" && params[0]["blockHash"] == json!(lacking_hash) {
                *answer = json!({
                    "jsonrpc": "2.0",
                    "id": answer["id"].clone(),
                    "error": {"code": UNKNOWN_BLOCK_CODE, "message": "unknown block"},
                });
            }
        });
    reader.poll().await.expect("poll");
    let mut expected = chain.blocks(deployed).await;
    expected.retain(|block| block.number < lacking);
    assert_eq!(db.stored(CHAIN).await, expected);
    assert_eq!(alerts.take(), vec![]);

    chain.secondary.pass();
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take(), vec![]);
}
