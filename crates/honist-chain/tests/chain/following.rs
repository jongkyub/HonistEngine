//! Following the chain: the reader stores every block both providers agree on, in order, with the
//! hash, parent hash, and time anvil reports, `MAX_BLOCKS_PER_POLL` blocks per poll at most, each
//! in a transaction of its own.

use honist_chain::{MAX_BLOCKS_PER_POLL, Polled, ReaderError};

use crate::support::anvil::FAR_FINALIZED;
use crate::support::{CHAIN, TestChain, TestDb};

/// New blocks mined after the stored tip in the crash test.
const NEW_BLOCKS: u64 = 5;

#[tokio::test]
async fn the_reader_stores_every_block_of_a_mined_range_in_order() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.emit(emitter, b"first").await;
    // Two and a half polls' worth of blocks after the deploy block.
    chain.anvil.mine(MAX_BLOCKS_PER_POLL * 5 / 2).await;
    let mut reader = db.start_reader(&chain).await.expect("start");

    let mut polls = Vec::new();
    loop {
        let before = db.stored(CHAIN).await.len();
        let polled = reader.poll().await.expect("poll");
        let after = db.stored(CHAIN).await.len();
        polls.push(after - before);
        if polled == Polled::Idle {
            break;
        }
    }
    let expected = chain.blocks(deployed).await;
    assert_eq!(db.stored(CHAIN).await, expected);
    // The first poll reads MAX_BLOCKS_PER_POLL blocks from the deploy block. Each later one reads
    // the stored tip again and stores the blocks after it.
    let full = usize::try_from(MAX_BLOCKS_PER_POLL).expect("fits");
    assert_eq!(polls[0], full);
    assert!(
        polls[1..polls.len() - 1].iter().all(|&n| n == full - 1),
        "{polls:?}"
    );
    assert!(polls.len() >= 3, "{polls:?}");

    // A later block is stored on the next poll, and a poll with nothing new stores nothing.
    chain.anvil.mine(1).await;
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}

/// A crash while the reader stores the second new block of a poll keeps the first one stored:
/// each block is committed on its own.
#[tokio::test]
async fn a_crash_while_storing_a_block_keeps_every_block_stored_before_it() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let tip = db.stored(CHAIN).await.last().expect("tip").number;

    chain.anvil.mine(NEW_BLOCKS).await;
    db.crash_at(tip + 2).await;
    match reader.poll().await {
        Err(ReaderError::Database(_)) => {}
        other => panic!("expected the crash to end the reader, got {other:?}"),
    }
    let mut expected = chain.blocks(deployed).await;
    expected.retain(|block| block.number <= tip + 1);
    assert_eq!(db.stored(CHAIN).await, expected);

    db.stop_crashing().await;
    drop(reader);
    let mut reader = db.start_reader_when_free(&chain).await;
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}
