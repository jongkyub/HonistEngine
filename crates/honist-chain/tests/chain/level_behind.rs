//! A level that stands still: in each poll, the reader raises `level_behind` for the `safe` level
//! when the highest stored block lies more than `MAX_SAFE_LAG_BLOCKS` above the lower of the two
//! providers' `safe` numbers, and for the `finalized` level when it lies more than
//! `MAX_FINALIZED_LAG_BLOCKS` above the lower of their `finalized` numbers. The alert names each
//! provider's number.

use honist_chain::{ChainReader, MAX_FINALIZED_LAG_BLOCKS, MAX_SAFE_LAG_BLOCKS};
use serde_json::json;

use crate::support::alerts::{Alerts, Raised};
use crate::support::proxy::Proxy;
use crate::support::shop::{FINALIZED_LAG, SAFE_LAG, SLOTS_IN_AN_EPOCH, names};
use crate::support::{CHAIN, TestChain, TestDb, poll_until_idle};

/// How many blocks anvil mines before the test deploys its contract: more than
/// `MAX_FINALIZED_LAG_BLOCKS`, so a level a test freezes can lie that far below the stored tip
/// while the reader stores only the few blocks from the deploy on.
const PREMINED: u64 = MAX_FINALIZED_LAG_BLOCKS + FINALIZED_LAG;

/// A chain of `PREMINED` blocks and an emitter row deployed after them, whose blocks the reader
/// has stored. The `safe` and `finalized` levels follow the head.
async fn start() -> (TestDb, TestChain, ChainReader) {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, SLOTS_IN_AN_EPOCH).await;
    chain.anvil.mine(PREMINED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    poll_until_idle(&mut reader).await;
    (db, chain, reader)
}

/// Makes `proxy` answer the `safe` and `finalized` header requests with the headers of blocks
/// `safe` and `finalized`.
async fn freeze(chain: &TestChain, proxy: &Proxy, safe: u64, finalized: u64) {
    let header = async |number: u64| {
        chain
            .anvil
            .rpc(
                "eth_getBlockByNumber",
                json!([format!("{number:#x}"), false]),
            )
            .await
    };
    let safe = header(safe).await;
    let finalized = header(finalized).await;
    proxy.rewrite(move |method, params, result| {
        if method == "eth_getBlockByNumber" && params[0] == json!("safe") {
            *result = safe.clone();
        } else if method == "eth_getBlockByNumber" && params[0] == json!("finalized") {
            *result = finalized.clone();
        }
    });
}

fn assert_behind(raised: &Raised, level: &str, tip: u64, primary: u64, secondary: u64) {
    assert_eq!(raised.name, "level_behind");
    assert_eq!(raised.field("level"), level);
    assert_eq!(raised.field("tip"), tip.to_string());
    assert_eq!(raised.field("primary_number"), primary.to_string());
    assert_eq!(raised.field("secondary_number"), secondary.to_string());
}

/// The primary's `safe` and `finalized` numbers stand still while the chain grows. While the
/// stored tip lies exactly the bound above each frozen number, no alert; one block more, and the
/// reader raises `level_behind` for both levels, each naming the primary's frozen number and the
/// secondary's live one.
#[tokio::test]
async fn a_level_one_provider_holds_still_is_behind_past_its_bound() {
    let (alerts, _guard) = Alerts::catch();
    let (_db, chain, mut reader) = start().await;
    let tip = chain.anvil.head().await;
    let safe = tip - MAX_SAFE_LAG_BLOCKS;
    let finalized = tip - MAX_FINALIZED_LAG_BLOCKS;
    freeze(&chain, &chain.primary, safe, finalized).await;
    poll_until_idle(&mut reader).await;
    assert_eq!(alerts.take(), vec![]);

    chain.anvil.mine(1).await;
    poll_until_idle(&mut reader).await;
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["level_behind", "level_behind"]);
    let tip = tip + 1;
    assert_behind(&raised[0], "safe", tip, safe, tip - SAFE_LAG);
    assert_behind(&raised[1], "finalized", tip, finalized, tip - FINALIZED_LAG);
}

/// Both providers' numbers stand still: the same as with one, and the alert names the frozen
/// number for each provider.
#[tokio::test]
async fn a_level_both_providers_hold_still_is_behind_past_its_bound() {
    let (alerts, _guard) = Alerts::catch();
    let (_db, chain, mut reader) = start().await;
    let tip = chain.anvil.head().await;
    let safe = tip - MAX_SAFE_LAG_BLOCKS;
    let finalized = tip - MAX_FINALIZED_LAG_BLOCKS;
    for proxy in [&chain.primary, &chain.secondary] {
        freeze(&chain, proxy, safe, finalized).await;
    }
    poll_until_idle(&mut reader).await;
    assert_eq!(alerts.take(), vec![]);

    chain.anvil.mine(1).await;
    poll_until_idle(&mut reader).await;
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["level_behind", "level_behind"]);
    assert_behind(&raised[0], "safe", tip + 1, safe, safe);
    assert_behind(&raised[1], "finalized", tip + 1, finalized, finalized);
}
