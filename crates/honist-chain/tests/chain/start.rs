//! Where reading starts, and what the reader refuses at start.

use alloy_primitives::Address;
use honist_chain::{Endpoints, Polled, ProviderName, SameOrigin, StartError};
use serde_json::json;
use url::Url;

use crate::support::anvil::FAR_FINALIZED;
use crate::support::{CHAIN, OTHER_CHAIN, TestChain, TestDb};

const MINED: u64 = 10;

#[tokio::test]
async fn a_chain_without_a_contract_row_stores_nothing() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    chain.anvil.mine(MINED).await;
    // A row of another chain is not a row of this one.
    db.add_contract(OTHER_CHAIN, Address::repeat_byte(0x11), 1)
        .await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, vec![]);
}

#[tokio::test]
async fn the_first_stored_block_is_the_lowest_deployed_block() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    chain.anvil.mine(MINED).await;
    db.add_contract(CHAIN, Address::repeat_byte(0x11), 7).await;
    db.add_contract(CHAIN, Address::repeat_byte(0x22), 4).await;
    db.add_contract(OTHER_CHAIN, Address::repeat_byte(0x33), 2)
        .await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(4).await);
}

#[tokio::test]
async fn a_chain_below_its_deployed_block_stores_nothing_yet() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    chain.anvil.mine(MINED).await;
    db.add_contract(CHAIN, Address::repeat_byte(0x11), MINED + 2)
        .await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, vec![]);
    chain.anvil.mine(2).await;
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(MINED + 2).await);
}

/// Two endpoints of one scheme, host, and port are one provider, whatever their paths, queries,
/// fragments, or user names: one provider read twice is not two providers that agree. Two
/// endpoints that differ only in the port are two providers.
#[test]
fn endpoints_of_one_origin_are_refused() {
    let primary = "http://127.0.0.1:8545/v2/key0?apikey=one";
    for (name, primary, secondary) in [
        ("identical", primary, primary),
        (
            "a / before the query",
            primary,
            "http://127.0.0.1:8545/v2/key0/?apikey=one",
        ),
        (
            "an empty fragment",
            primary,
            "http://127.0.0.1:8545/v2/key0?apikey=one#",
        ),
        (
            "a & at the end of the query",
            primary,
            "http://127.0.0.1:8545/v2/key0?apikey=one&",
        ),
        (
            "another path",
            primary,
            "http://127.0.0.1:8545/v2/key1?apikey=one",
        ),
        (
            "another query",
            primary,
            "http://127.0.0.1:8545/v2/key0?apikey=two",
        ),
        (
            "another user name",
            primary,
            "http://user@127.0.0.1:8545/v2/key0?apikey=one",
        ),
        (
            "the scheme's default port written out",
            "http://node.example/v2/key0",
            "http://node.example:80/v2/key1",
        ),
    ] {
        let primary: Url = primary.parse().expect("url");
        let secondary: Url = secondary.parse().expect("url");
        assert_eq!(
            Endpoints::new(primary, secondary).map(|_| ()),
            Err(SameOrigin),
            "{name}"
        );
    }
    let primary: Url = primary.parse().expect("url");
    let other_port: Url = "http://127.0.0.1:8546/v2/key0?apikey=one"
        .parse()
        .expect("url");
    assert!(Endpoints::new(primary, other_port).is_ok());
}

#[tokio::test]
async fn a_provider_of_another_chain_is_refused_at_start() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    for (proxy, name) in [
        (&chain.primary, ProviderName::Primary),
        (&chain.secondary, ProviderName::Secondary),
    ] {
        proxy.rewrite(|method, _, result| {
            if method == "eth_chainId" {
                *result = json!(format!("{:#x}", OTHER_CHAIN.get()));
            }
        });
        match db.start_reader(&chain).await {
            Err(StartError::WrongChain {
                chain: asked,
                provider,
                reported,
            }) => {
                assert_eq!(
                    (asked, provider, reported),
                    (CHAIN.get(), name, OTHER_CHAIN.get())
                );
            }
            other => panic!("expected WrongChain from the {name} provider, got {other:?}"),
        }
        proxy.pass();
    }
    db.start_reader(&chain).await.expect("start");
}
