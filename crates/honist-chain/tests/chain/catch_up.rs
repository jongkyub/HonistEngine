//! Catch-up speed: how many blocks per second `ChainReader::run` stores from a local anvil, on a
//! chain where one block in `PAYMENT_EVERY` holds a payment through the checkout contract. Base
//! Sepolia makes five blocks a second, and a reader that stores fewer than ten times that on a
//! local node could not catch up after a pause on the real chain.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use alloy_primitives::B256;

use crate::support::anvil::FAR_FINALIZED;
use crate::support::checkout::Checkout;
use crate::support::{CHAIN, TestChain, TestDb};

const BLOCKS: u64 = 2_000;
/// One block in this many holds a payment, so every poll range of the reader holds several.
const PAYMENT_EVERY: u64 = 20;
/// Base Sepolia's five blocks a second, ten times over.
const LEAST_BLOCKS_PER_SECOND: f64 = 50.0;
const CATCH_UP_LIMIT: Duration = Duration::from_secs(120);
const CHECK_PAUSE: Duration = Duration::from_millis(20);

#[tokio::test]
async fn the_reader_stores_2000_blocks_with_payments_at_50_or_more_blocks_per_second() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let checkout = Checkout::deploy(&chain.anvil, CHAIN).await;
    db.add_contract(CHAIN, checkout.address, checkout.deployed)
        .await;
    db.add_token(CHAIN, checkout.token).await;
    let set_up = chain.anvil.head().await - checkout.deployed + 1;
    let mut paid = BTreeSet::new();
    for _ in 0..(BLOCKS - set_up) / PAYMENT_EVERY {
        let payment = checkout.pay(&chain.anvil).await;
        paid.insert(chain.anvil.block(payment.block).await.hash);
        chain.anvil.mine(PAYMENT_EVERY - 1).await;
    }
    let mined = chain.anvil.head().await - checkout.deployed + 1;
    chain.anvil.mine(BLOCKS - mined).await;
    let head = chain.anvil.head().await;
    assert_eq!(head - checkout.deployed + 1, BLOCKS);
    let reader = db.start_reader(&chain).await.expect("start");

    let started = Instant::now();
    let running = tokio::spawn(reader.run());
    loop {
        let tip: Option<i64> =
            sqlx::query_scalar("SELECT max(number) FROM block_fingerprints WHERE chain_id = $1")
                .bind(i64::try_from(CHAIN.get()).expect("fits"))
                .fetch_one(&db.superuser)
                .await
                .expect("tip");
        if tip == Some(i64::try_from(head).expect("fits")) {
            break;
        }
        assert!(!running.is_finished(), "the reader stopped");
        assert!(
            started.elapsed() < CATCH_UP_LIMIT,
            "stored up to {tip:?} of {head}"
        );
        tokio::time::sleep(CHECK_PAUSE).await;
    }
    let seconds = started.elapsed().as_secs_f64();
    running.abort();
    let rate = BLOCKS as f64 / seconds;
    println!(
        "catch-up: {BLOCKS} blocks, {} with a payment, in {seconds:.2} s, {rate:.0} blocks per second",
        paid.len()
    );
    assert_eq!(
        db.stored(CHAIN).await,
        chain.blocks(checkout.deployed).await
    );
    // The reader asked each provider for the logs of the payment blocks alone.
    for proxy in [&chain.primary, &chain.secondary] {
        let asked: BTreeSet<B256> = proxy
            .calls("eth_getLogs")
            .iter()
            .map(|params| serde_json::from_value(params[0]["blockHash"].clone()).expect("hash"))
            .collect();
        assert_eq!(asked, paid);
    }
    assert!(
        rate >= LEAST_BLOCKS_PER_SECOND,
        "{rate:.0} blocks per second"
    );
}
