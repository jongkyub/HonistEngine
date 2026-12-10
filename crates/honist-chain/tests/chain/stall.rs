//! A reader that stops advancing says so: a poll that stores no block while the head of the
//! provider further ahead is more than `MAX_BLOCKS_PER_POLL` blocks above the stored tip, or below
//! the stored tip, raises `reader_stalled`, which names the chain, the stored tip, and both heads.

use honist_chain::{MAX_BLOCKS_PER_POLL, Polled};
use serde_json::json;

use crate::support::alerts::Alerts;
use crate::support::anvil::{FAR_FINALIZED, quantity};
use crate::support::{CHAIN, TestChain, TestDb, poll_until_idle};

/// Two and a half poll ranges: the first polls store blocks while the head is more than a poll
/// range above the stored tip.
const CATCH_UP: u64 = MAX_BLOCKS_PER_POLL * 5 / 2;
const MINED: u64 = 10;
/// The blocks a rollback removes from the chain.
const ROLLED_BACK: u64 = 5;
/// Polls made while both providers are below the stored tip.
const POLLS_BELOW_TIP: usize = 3;

#[tokio::test]
async fn a_provider_that_never_gets_past_a_height_raises_reader_stalled_once_the_other_is_a_poll_range_ahead()
 {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(CATCH_UP).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    // A reader that is catching up stores blocks in every poll, and raises nothing.
    assert!(poll_until_idle(&mut reader).await > 1);
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take_besides_emitter(emitter), vec![]);

    // The secondary never gets past `frozen`: its head stays there, and it lacks every block
    // above it.
    let frozen = chain.anvil.head().await;
    chain.secondary.rewrite(move |method, params, result| {
        if method == "eth_blockNumber" {
            *result = json!(format!("{frozen:#x}"));
        }
        if method == "eth_getBlockByNumber"
            && params[0].as_str().is_some_and(|tag| tag.starts_with("0x"))
            && quantity(&params[0]) > frozen
        {
            *result = json!(null);
        }
    });
    let stored = db.stored(CHAIN).await;

    // The primary's head a full poll range above the stored tip: no alert yet.
    chain.anvil.mine(MAX_BLOCKS_PER_POLL).await;
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, stored);
    assert_eq!(alerts.take_besides_emitter(emitter), vec![]);

    // One block more.
    chain.anvil.mine(1).await;
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, stored);
    let raised = alerts.take_besides_emitter(emitter);
    assert_eq!(raised.len(), 1, "{raised:?}");
    let alert = &raised[0];
    assert_eq!(alert.name, "reader_stalled");
    assert_eq!(alert.field("chain"), CHAIN.get().to_string());
    assert_eq!(alert.field("tip"), frozen.to_string());
    assert_eq!(
        alert.field("primary_head"),
        (frozen + MAX_BLOCKS_PER_POLL + 1).to_string()
    );
    assert_eq!(alert.field("secondary_head"), frozen.to_string());

    // Once the secondary moves on, the reader stores the rest and raises nothing.
    chain.secondary.pass();
    poll_until_idle(&mut reader).await;
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take_besides_emitter(emitter), vec![]);
}

/// The chain drops its newest blocks and makes no new one, so both providers report a head below
/// the stored tip while the stored block at that head is theirs. Two providers that are both
/// behind for a moment look the same, so the reader changes no row, and it raises the alert in
/// every poll until the new chain holds a block the stored chain does not.
#[tokio::test]
async fn both_providers_below_the_stored_tip_raise_reader_stalled_in_every_poll() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(MINED).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    // Both heads at the stored tip: nothing to say.
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_eq!(alerts.take_besides_emitter(emitter), vec![]);
    let stored = db.stored(CHAIN).await;
    let tip = stored.last().expect("tip").number;

    chain.anvil.rollback(ROLLED_BACK).await;
    let head = tip - ROLLED_BACK;
    for poll in 0..POLLS_BELOW_TIP {
        assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
        assert_eq!(db.stored(CHAIN).await, stored, "poll {poll}");
        let raised = alerts.take_besides_emitter(emitter);
        assert_eq!(raised.len(), 1, "poll {poll}: {raised:?}");
        let alert = &raised[0];
        assert_eq!(alert.name, "reader_stalled");
        assert_eq!(alert.field("chain"), CHAIN.get().to_string());
        assert_eq!(alert.field("tip"), tip.to_string());
        assert_eq!(alert.field("primary_head"), head.to_string());
        assert_eq!(alert.field("secondary_head"), head.to_string());
    }

    // The first block of the new chain differs from the stored block at its height.
    chain.anvil.emit(emitter, b"new chain").await;
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take_besides_emitter(emitter), vec![]);
}
