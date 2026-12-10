//! A reorg that reaches the finalized block stops the reader, changes no row, and stops it again
//! after a restart. The walk-back's floor is the lower of the two providers' finalized blocks.

use serde_json::json;

use crate::support::alerts::Alerts;
use crate::support::{CHAIN, TestChain, TestDb};
use honist_chain::ReaderError;

/// anvil's finalized block is the head minus twice this.
const SLOTS_IN_AN_EPOCH: u64 = 1;
const FINALIZED_LAG: u64 = 2 * SLOTS_IN_AN_EPOCH;
const MINED: u64 = 20;
/// A JSON-RPC server error code, as a provider answers a call it cannot serve.
const SERVER_ERROR_CODE: i64 = -32_000;

#[tokio::test]
async fn a_reorg_that_reaches_the_finalized_block_stops_the_reader_again_after_a_restart() {
    let (alerts, _guard) = Alerts::catch();
    // The split point at the finalized block (every block above it replaced), and three blocks
    // below it (the finalized block replaced too). No split point is above the finalized block.
    for depth in [FINALIZED_LAG, FINALIZED_LAG + 3] {
        let db = TestDb::new().await;
        let chain = TestChain::start(CHAIN, SLOTS_IN_AN_EPOCH).await;
        let (emitter, deployed) = chain.anvil.deploy_emitter().await;
        db.add_contract(CHAIN, emitter, deployed).await;
        chain.anvil.mine(MINED).await;
        let mut reader = db.start_reader(&chain).await.expect("start");
        reader.poll().await.expect("poll");
        let before = db.stored(CHAIN).await;
        let tip = before.last().expect("tip").number;

        chain.anvil.reorg(depth).await;
        let finalized = tip - FINALIZED_LAG;
        for run in ["first run", "after a restart"] {
            match reader.poll().await {
                Err(ReaderError::FinalizedBlockReplaced {
                    chain: stopped,
                    finalized: at,
                    tip: kept,
                }) => assert_eq!(
                    (stopped, at, kept),
                    (CHAIN.get(), finalized, tip),
                    "depth {depth}, {run}"
                ),
                other => panic!("depth {depth}, {run}: expected the reader to stop, got {other:?}"),
            }
            assert_eq!(db.stored(CHAIN).await, before, "depth {depth}, {run}");
            let raised = alerts.take();
            assert_eq!(raised.len(), 1, "depth {depth}, {run}: {raised:?}");
            assert_eq!(raised[0].name, "finalized_block_replaced");
            assert_eq!(raised[0].field("chain"), CHAIN.get().to_string());
            assert_eq!(raised[0].field("finalized"), finalized.to_string());
            drop(reader);
            reader = db.start_reader_when_free(&chain).await;
        }
    }
}

/// The lowest stored block is the finalized block, and every stored block above it is replaced.
/// The walk-back looks for a split point above the finalized block only and finds none, so the
/// reader stops rather than replace the stored chain from its lowest block, the finalized one.
#[tokio::test]
async fn a_reorg_of_every_block_above_a_finalized_lowest_block_stops_the_reader() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, SLOTS_IN_AN_EPOCH).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(FINALIZED_LAG).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let before = db.stored(CHAIN).await;
    assert_eq!(before.first().expect("lowest").number, deployed);

    chain.anvil.reorg(FINALIZED_LAG).await;
    match reader.poll().await {
        Err(ReaderError::FinalizedBlockReplaced { finalized, .. }) => {
            assert_eq!(finalized, deployed);
        }
        other => panic!("expected the reader to stop, got {other:?}"),
    }
    assert_eq!(db.stored(CHAIN).await, before);
    let raised = alerts.take_besides_emitter(emitter);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "finalized_block_replaced");
}

/// A provider whose finalized call answers null has no finalized block to give, which fails it
/// for the poll: the walk-back never goes below a finalized block it does not know.
#[tokio::test]
async fn a_finalized_call_answered_with_null_holds_the_recovery_back() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, SLOTS_IN_AN_EPOCH).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(MINED).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let before = db.stored(CHAIN).await;

    // A reorg that replaces the finalized block.
    chain.anvil.reorg(FINALIZED_LAG + 3).await;
    chain.secondary.rewrite(|method, params, result| {
        if method == "eth_getBlockByNumber" && params[0] == json!("finalized") {
            *result = json!(null);
        }
    });
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, before);
    let raised = alerts.take_besides_emitter(emitter);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "provider_unreachable");
    assert_eq!(raised[0].field("provider"), "secondary");
}

/// Without a finalized number from both providers, the reader does not know how far down a
/// walk-back may go, so a reorg waits for both.
#[tokio::test]
async fn a_provider_that_fails_the_finalized_call_holds_the_recovery_back() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, SLOTS_IN_AN_EPOCH).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(MINED).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let before = db.stored(CHAIN).await;
    let tip = before.last().expect("tip").number;

    // A reorg that replaces the finalized block.
    chain.anvil.reorg(FINALIZED_LAG + 3).await;
    chain
        .secondary
        .rewrite_answers(move |method, params, answer| {
            if method == "eth_getBlockByNumber" && params[0] == json!("finalized") {
                *answer = json!({
                    "jsonrpc": "2.0",
                    "id": answer["id"].clone(),
                    "error": {"code": SERVER_ERROR_CODE, "message": "finalized block unavailable"},
                });
            }
        });
    for poll in 0..2 {
        reader.poll().await.expect("poll");
        assert_eq!(db.stored(CHAIN).await, before, "poll {poll}");
        let raised = alerts.take();
        assert_eq!(raised.len(), 1, "poll {poll}: {raised:?}");
        assert_eq!(raised[0].name, "provider_unreachable");
        assert_eq!(raised[0].field("provider"), "secondary");
    }

    chain.secondary.pass();
    match reader.poll().await {
        Err(ReaderError::FinalizedBlockReplaced { finalized, .. }) => {
            assert_eq!(finalized, tip - FINALIZED_LAG);
        }
        other => panic!("expected the reader to stop, got {other:?}"),
    }
    assert_eq!(db.stored(CHAIN).await, before);
}

#[tokio::test]
async fn the_walk_back_goes_down_to_the_lower_of_the_two_finalized_blocks() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, SLOTS_IN_AN_EPOCH).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(MINED).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    // The primary's finalized block is replaced, the secondary's lies below the split point.
    let depth = FINALIZED_LAG + 3;
    let split = chain.anvil.head().await - depth;
    let lower = split - 1;
    chain.anvil.reorg(depth).await;
    chain.secondary.rewrite(move |method, params, result| {
        if method == "eth_getBlockByNumber" && params[0] == json!("finalized") {
            result["number"] = json!(format!("{lower:#x}"));
        }
    });
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}
