//! Reorgs: the reader walks back to the split point, and one transaction deletes the replaced
//! fingerprints and stores at most `MAX_BLOCKS_PER_POLL` blocks of the new chain, so the stored
//! chain is a prefix of anvil's new chain after every poll and equals it once the polls after the
//! recovery have stored the rest.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use alloy_primitives::B256;
use honist_chain::{MAX_BLOCKS_PER_POLL, Polled, ReaderError};
use serde_json::json;

use crate::support::alerts::Alerts;
use crate::support::anvil::{Block, FAR_FINALIZED, quantity};
use crate::support::proxy::is_header;
use crate::support::{CHAIN, TestChain, TestDb, poll_until_idle};

/// Enough blocks for the deepest reorg below, which is deeper than one poll reads.
const MINED: u64 = 3 * MAX_BLOCKS_PER_POLL;
/// A reorg deeper than one poll stores.
const DEEP: u64 = MAX_BLOCKS_PER_POLL + MAX_BLOCKS_PER_POLL / 2;
/// The depth of a reorg the tests below make when the depth does not matter.
const DEPTH: u64 = 5;
/// Blocks mined after the block a test looks at, so it is not the head.
const BLOCKS_AFTER: u64 = 2;
const OTHER_HASH: B256 = B256::repeat_byte(0xee);
/// The most blocks one poll may store.
const POLL_RANGE: usize = MAX_BLOCKS_PER_POLL as usize;

/// The stored blocks above `split` before a reorg, none of which may stay stored after it.
fn replaced(before: &[Block], split: u64) -> Vec<Block> {
    before
        .iter()
        .filter(|b| b.number > split)
        .copied()
        .collect()
}

fn assert_gone(stored: &[Block], replaced: &[Block]) {
    for block in replaced {
        assert!(
            !stored.iter().any(|s| s.hash == block.hash),
            "the replaced block {} is still stored",
            block.number
        );
    }
}

/// How many blocks of `after` were not stored in `before`.
fn newly_stored(before: &[Block], after: &[Block]) -> usize {
    after
        .iter()
        .filter(|block| !before.iter().any(|b| b.hash == block.hash))
        .count()
}

/// Polls until a poll leaves nothing more to read, and checks after each poll that it stored at
/// most `MAX_BLOCKS_PER_POLL` blocks and left a prefix of `chain` stored. Returns how many blocks
/// each poll stored.
async fn poll_in_bounded_steps(
    reader: &mut honist_chain::ChainReader,
    db: &TestDb,
    chain: &[Block],
) -> Vec<usize> {
    let mut stored_per_poll = Vec::new();
    loop {
        let before = db.stored(CHAIN).await;
        let polled = reader.poll().await.expect("poll");
        let after = db.stored(CHAIN).await;
        let stored = newly_stored(&before, &after);
        assert!(stored <= POLL_RANGE, "one poll stored {stored} blocks");
        assert_eq!(after[..], chain[..after.len()], "not a prefix of the chain");
        stored_per_poll.push(stored);
        if polled == Polled::Idle {
            return stored_per_poll;
        }
    }
}

#[tokio::test]
async fn reorgs_of_1_3_and_a_poll_range_of_blocks_are_recovered_in_one_poll() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(MINED).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    poll_until_idle(&mut reader).await;

    for depth in [1, 3, MAX_BLOCKS_PER_POLL] {
        let before = db.stored(CHAIN).await;
        let head = chain.anvil.head().await;
        let split = head - depth;
        chain.anvil.reorg(depth).await;
        // One poll walks back and recovers, in one transaction.
        assert_eq!(
            reader.poll().await.expect("poll"),
            Polled::Idle,
            "depth {depth}"
        );
        let after = db.stored(CHAIN).await;
        assert_eq!(after, chain.blocks(deployed).await, "depth {depth}");
        // Every stored block up to the split point is the one stored before.
        let kept: Vec<Block> = before
            .iter()
            .filter(|b| b.number <= split)
            .copied()
            .collect();
        assert_eq!(after[..kept.len()], kept[..], "depth {depth}");
        assert_gone(&after, &replaced(&before, split));
    }
}

/// The walk-back goes down more than one read, and the recovery stores one poll range of the new
/// chain with the delete. The next poll stores the rest.
#[tokio::test]
async fn a_reorg_deeper_than_a_poll_range_is_stored_over_several_polls() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(MINED).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    poll_until_idle(&mut reader).await;
    let before = db.stored(CHAIN).await;

    let split = chain.anvil.head().await - DEEP;
    chain.anvil.reorg(DEEP).await;
    let new_chain = chain.blocks(deployed).await;
    let stored_per_poll = poll_in_bounded_steps(&mut reader, &db, &new_chain).await;
    assert_eq!(stored_per_poll[0], POLL_RANGE, "{stored_per_poll:?}");
    let after = db.stored(CHAIN).await;
    assert_eq!(after, new_chain);
    assert_gone(&after, &replaced(&before, split));
}

/// A reorg of the stored tip found while the head is three poll ranges further on: the recovery
/// stores one poll range of the new chain, not the new chain up to the head.
#[tokio::test]
async fn a_reorg_found_far_behind_the_head_stores_one_poll_range_per_poll() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(DEPTH).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    poll_until_idle(&mut reader).await;
    let before = db.stored(CHAIN).await;
    let tip = before.last().expect("tip").number;

    // The new chain replaces the block below the tip and everything above it.
    chain.anvil.mine(MINED).await;
    let split = tip - 2;
    chain.anvil.reorg(chain.anvil.head().await - split).await;
    let new_chain = chain.blocks(deployed).await;
    let stored_per_poll = poll_in_bounded_steps(&mut reader, &db, &new_chain).await;
    assert_eq!(stored_per_poll[0], POLL_RANGE, "{stored_per_poll:?}");
    let after = db.stored(CHAIN).await;
    assert_eq!(after, new_chain);
    assert_gone(&after, &replaced(&before, split));
}

#[tokio::test]
async fn a_reorg_to_a_shorter_chain_is_found() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(20).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let before = db.stored(CHAIN).await;

    // Five blocks removed and two new ones mined, the first with a transaction the removed one
    // lacked, so both differ from the blocks they replace: the new chain is three blocks shorter.
    let split = chain.anvil.head().await - 5;
    chain.anvil.rollback(5).await;
    chain.anvil.emit(emitter, b"new chain").await;
    chain.anvil.mine(1).await;
    assert!(chain.anvil.head().await < before.last().expect("tip").number);
    reader.poll().await.expect("poll");
    let after = db.stored(CHAIN).await;
    assert_eq!(after, chain.blocks(deployed).await);
    assert_gone(&after, &replaced(&before, split));
}

#[tokio::test]
async fn a_reorg_below_the_first_stored_block_replaces_the_whole_stored_chain() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    chain.anvil.mine(20).await;
    let (emitter, _) = chain.anvil.deploy_emitter().await;
    let first = 5;
    db.add_contract(CHAIN, emitter, first).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let before = db.stored(CHAIN).await;

    let head = chain.anvil.head().await;
    chain.anvil.reorg(head - (first - 2)).await;
    reader.poll().await.expect("poll");
    let after = db.stored(CHAIN).await;
    assert_eq!(after, chain.blocks(first).await);
    assert_gone(&after, &before);
}

#[tokio::test]
async fn providers_that_disagree_during_the_walk_back_change_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(10).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let before = db.stored(CHAIN).await;

    // The poll reads only the tip's height. The walk-back reads the heights below it, where the
    // secondary answers another hash for the block under the tip.
    let below_tip = chain.anvil.head().await - 1;
    chain.anvil.reorg(3).await;
    chain.secondary.rewrite(move |method, params, result| {
        if method == "eth_getBlockByNumber" && params[0] == json!(format!("{below_tip:#x}")) {
            result["hash"] = json!(OTHER_HASH);
        }
    });
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, before);
    let raised = alerts.take_besides_emitter(emitter);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "providers_disagree");
    assert_eq!(raised[0].field("number"), below_tip.to_string());

    chain.secondary.pass();
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}

/// During the walk-back both providers answer the request for the replaced block under the tip
/// with a header of another number that carries the stored hash of the height asked for. That
/// header does not answer the request, so the poll changes nothing and alerts, rather than take
/// the stored block under the tip for the split point.
#[tokio::test]
async fn a_walk_back_header_of_another_number_answers_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(DEPTH * 2).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let before = db.stored(CHAIN).await;

    let below_tip = chain.anvil.head().await - 1;
    let stored_hash = before
        .iter()
        .find(|block| block.number == below_tip)
        .expect("stored")
        .hash;
    chain.anvil.reorg(DEPTH).await;
    for proxy in [&chain.primary, &chain.secondary] {
        proxy.rewrite(move |method, params, result| {
            if is_header(method, params, below_tip) {
                result["hash"] = json!(stored_hash);
                result["number"] = json!(format!("{:#x}", below_tip - 1));
            }
        });
    }
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, before);
    let raised = alerts.take_besides_emitter(emitter);
    assert!(!raised.is_empty());
    assert!(
        raised
            .iter()
            .all(|alert| alert.name == "provider_unreachable"),
        "{raised:?}"
    );

    chain.primary.pass();
    chain.secondary.pass();
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}

/// The secondary still answers the replaced tip after a one-block reorg: the two providers
/// disagree on the stored tip's own block, which is no reorg both providers show. The stored tip
/// stays, every poll raises the disagreement once, and the reader recovers once both show the
/// new block.
#[tokio::test]
async fn a_reorg_of_the_stored_tip_that_one_provider_alone_shows_changes_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(DEPTH).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let before = db.stored(CHAIN).await;
    let tip = before.last().expect("tip").number;

    let old_tip = chain
        .anvil
        .rpc("eth_getBlockByNumber", json!([format!("{tip:#x}"), false]))
        .await;
    chain.anvil.reorg(1).await;
    chain.secondary.rewrite(move |method, params, result| {
        if is_header(method, params, tip) {
            *result = old_tip.clone();
        }
    });
    for poll in 0..3 {
        assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
        assert_eq!(db.stored(CHAIN).await, before, "poll {poll}");
        let raised = alerts.take_besides_emitter(emitter);
        assert_eq!(raised.len(), 1, "poll {poll}: {raised:?}");
        assert_eq!(raised[0].name, "providers_disagree");
        assert_eq!(raised[0].field("number"), tip.to_string());
    }

    chain.secondary.pass();
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take_besides_emitter(emitter), vec![]);
}

/// The secondary answers another block time for a block of the new chain above the stored tip,
/// which the poll's own read and the recovery's read both cover. The recovery stores the new
/// chain up to the block before it, and the disagreement is raised once.
#[tokio::test]
async fn a_recovery_stores_no_block_the_providers_disagree_on_and_alerts_once() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(DEPTH * 2).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    chain.anvil.reorg(DEPTH).await;
    let differs = chain.anvil.emit(emitter, b"differs").await;
    chain.anvil.mine(BLOCKS_AFTER).await;
    chain.secondary.rewrite(move |method, params, result| {
        if is_header(method, params, differs) {
            let time = quantity(&result["timestamp"]) + 1;
            result["timestamp"] = json!(format!("{time:#x}"));
        }
    });
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    let mut expected = chain.blocks(deployed).await;
    expected.retain(|block| block.number < differs);
    assert_eq!(db.stored(CHAIN).await, expected);
    let raised = alerts.take_besides_emitter(emitter);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "providers_disagree");
    assert_eq!(raised[0].field("number"), differs.to_string());

    chain.secondary.pass();
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take_besides_emitter(emitter), vec![]);
}

/// Both providers name another parent for a block of the new chain: the first block after the
/// split point, or a block inside the new chain. The recovery stores the new chain up to the
/// block before it, so the stored chain stays linked.
#[tokio::test]
async fn a_recovery_stores_no_block_whose_parent_is_not_the_block_before_it() {
    // How far above the split point the block with the other parent is.
    for above_split in [1, 3] {
        let db = TestDb::new().await;
        let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
        let (emitter, deployed) = chain.anvil.deploy_emitter().await;
        db.add_contract(CHAIN, emitter, deployed).await;
        chain.anvil.mine(DEPTH * 2).await;
        let mut reader = db.start_reader(&chain).await.expect("start");
        reader.poll().await.expect("poll");
        let before = db.stored(CHAIN).await;

        let split = chain.anvil.head().await - DEPTH;
        chain.anvil.reorg(DEPTH).await;
        let unlinked = split + above_split;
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
        let after = db.stored(CHAIN).await;
        assert_eq!(after, expected, "{above_split} above the split point");
        assert_gone(&after, &replaced(&before, split));

        for proxy in [&chain.primary, &chain.secondary] {
            proxy.pass();
        }
        reader.poll().await.expect("poll");
        assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    }
}

#[tokio::test]
async fn a_block_whose_parent_is_not_the_stored_tip_starts_the_walk_back() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(10).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let tip = *db.stored(CHAIN).await.last().expect("tip");

    chain.anvil.reorg(2).await;
    chain.anvil.mine(1).await;
    // Both providers answer the poll's first read of the tip's height with the stored block, as
    // a provider does when the reorg lands between its header reads, and every later read with
    // the new chain. The block after the tip then names a parent other than the stored tip.
    for proxy in [&chain.primary, &chain.secondary] {
        let first_read = Arc::new(AtomicBool::new(true));
        proxy.rewrite(move |method, params, result| {
            if method == "eth_getBlockByNumber"
                && params[0] == json!(format!("{:#x}", tip.number))
                && first_read.swap(false, Ordering::SeqCst)
            {
                result["hash"] = json!(tip.hash);
                result["parentHash"] = json!(tip.parent_hash);
            }
        });
    }
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}

#[tokio::test]
async fn a_crash_in_the_middle_of_a_recovery_leaves_the_stored_chain_as_it_was() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(20).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let before = db.stored(CHAIN).await;

    // The crash comes after the recovery has deleted the replaced blocks and stored the one
    // below the crashing block.
    let head = chain.anvil.head().await;
    chain.anvil.reorg(3).await;
    db.crash_at(head - 1).await;
    match reader.poll().await {
        Err(ReaderError::Database(_)) => {}
        other => panic!("expected the crash to end the reader, got {other:?}"),
    }
    assert_eq!(db.stored(CHAIN).await, before);

    db.stop_crashing().await;
    drop(reader);
    let mut reader = db.start_reader_when_free(&chain).await;
    reader.poll().await.expect("poll");
    let after = db.stored(CHAIN).await;
    assert_eq!(after, chain.blocks(deployed).await);
    assert_gone(&after, &replaced(&before, head - 3));
}
