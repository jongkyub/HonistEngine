//! The prune: after the finality step, the reader deletes the lowest stored block fingerprints
//! below the lower `finalized` number, at most `MAX_PRUNED_PER_POLL` per poll, only in a poll in
//! which both providers return the stored hash at that number, and never a row at or above the
//! block of a live record that is not applied and whose order id an order holds, the block of a
//! record an `unsafe` order points at, or the `created_block` of a waiting order of the chain.

use alloy_primitives::{B256, U256};
use honist_chain::MAX_PRUNED_PER_POLL;
use honist_checkout::{Amount, CheckoutDeployment};
use serde_json::json;

use crate::support::alerts::Alerts;
use crate::support::proxy::{Proxy, is_header};
use crate::support::shop::{FINALIZED_LAG, InUse, Shop, names};
use crate::support::{CHAIN, OTHER_CHAIN};

async fn lowest(shop: &Shop) -> u64 {
    shop.db.stored(CHAIN).await.first().expect("stored").number
}

/// The stored blocks are the chain's, from the lowest stored block up.
async fn assert_stored_chain(shop: &Shop) {
    let stored = shop.db.stored(CHAIN).await;
    let chain = shop.chain.blocks(stored[0].number).await;
    assert_eq!(stored[..], chain[..stored.len()]);
}

fn replace_hash(proxy: &Proxy, number: u64) {
    let other = B256::repeat_byte(0x5a);
    proxy.rewrite(move |method, params, result| {
        if is_header(method, params, number) {
            result["hash"] = json!(other);
        }
    });
}

/// More rows than one poll prunes lie below the finalized block. Each poll deletes at most
/// `MAX_PRUNED_PER_POLL` of them from the low end, never the row at the finalized number, and a
/// reorg above the finalized block is still recovered from afterwards.
#[tokio::test]
async fn the_prune_takes_at_most_its_limit_per_poll_and_keeps_the_finalized_row() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    shop.chain.anvil.mine(MAX_PRUNED_PER_POLL + 10).await;
    let finalized = shop.chain.anvil.head().await - FINALIZED_LAG;
    let mut pruned_most = 0;
    while lowest(&shop).await < finalized {
        let before = lowest(&shop).await;
        shop.reader().poll().await.expect("poll");
        let after = lowest(&shop).await;
        assert!(after - before <= MAX_PRUNED_PER_POLL, "{before} to {after}");
        assert!(after <= finalized);
        pruned_most = pruned_most.max(after - before);
        assert_stored_chain(&shop).await;
    }
    assert_eq!(pruned_most, MAX_PRUNED_PER_POLL);
    assert_eq!(lowest(&shop).await, finalized);

    shop.chain.anvil.reorg(FINALIZED_LAG - 1).await;
    shop.poll().await;
    assert_eq!(lowest(&shop).await, finalized);
    assert_stored_chain(&shop).await;
    assert_eq!(alerts.take(), vec![]);
}

/// One provider returns another hash at the finalized number: nothing is pruned in that poll.
#[tokio::test]
async fn no_prune_while_a_provider_returns_another_hash_at_the_finalized_number() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let tip = shop.chain.anvil.head().await;
    let before = lowest(&shop).await;
    let other = B256::repeat_byte(0x5a);
    shop.chain.secondary.rewrite(move |method, params, result| {
        let below_tip = (before..tip).any(|number| is_header(method, params, number));
        if below_tip {
            result["hash"] = json!(other);
        }
    });
    shop.chain.anvil.mine(FINALIZED_LAG - 1).await;
    shop.poll().await;
    assert_eq!(lowest(&shop).await, before);
    let finalized = shop.chain.anvil.head().await - FINALIZED_LAG;
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["providers_disagree"]);
    assert_eq!(raised[0].field("number"), finalized.to_string());

    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(lowest(&shop).await, finalized + 1);
    assert_eq!(alerts.take(), vec![]);
}

/// The `unsafe` order's payment block is not finalized, because one provider returns another hash
/// for it: the prune keeps that block and every block above it.
#[tokio::test]
async fn the_prune_keeps_the_block_of_an_unfinalized_unsafe_order() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let order = shop.order().await;
    let payment = shop.pay(&order).await;
    // The stored tip lies above the payment's block, so the poll reads that block's header only
    // in the finality step.
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    replace_hash(&shop.chain.secondary, payment.block);
    shop.chain.anvil.mine(FINALIZED_LAG + 2).await;
    shop.poll().await;
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    assert_eq!(lowest(&shop).await, payment.block);
    assert_eq!(names(&alerts.take()), vec!["providers_disagree"]);
}

/// A record of the order id with other terms waits for the safe level, which the secondary holds
/// below it, while the finalized level passes it: the prune keeps the record's block. The order is
/// created after that block is stored, so the order's own `created_block` lies above the block.
#[tokio::test]
async fn the_prune_keeps_the_block_of_a_record_that_is_not_applied() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let terms = shop.terms().await;
    let mut other = terms;
    other.amount = Amount::new(terms.amount.get() + U256::from(1)).expect("above zero");
    let below = shop.chain.anvil.head().await;
    shop.chain.secondary.rewrite(move |method, params, result| {
        if method == "eth_getBlockByNumber" && params[0] == json!("safe") {
            result["number"] = json!(format!("{below:#x}"));
        }
    });
    let payment = shop.checkout.pay_terms(&shop.chain.anvil, &other).await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(names(&alerts.take()), vec!["payment_for_unknown_order_id"]);
    shop.order_for(&terms).await;

    shop.chain.anvil.mine(FINALIZED_LAG + 2).await;
    shop.poll().await;
    assert!(!shop.record_of(payment.transaction).await.applied);
    assert_eq!(lowest(&shop).await, payment.block);
    // The secondary's safe block lies below the finalized block now.
    assert_eq!(names(&alerts.take()), vec!["safe_below_finalized"]);
}

/// A payment whose order id no order holds stays not applied, and the prune goes past its block
/// once the finalized level has passed it: the record carries its own block number and hash.
#[tokio::test]
async fn the_prune_passes_the_block_of_a_record_no_order_holds() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let terms = shop.terms().await;
    let payment = shop.checkout.pay_terms(&shop.chain.anvil, &terms).await;
    shop.poll().await;
    assert_eq!(names(&alerts.take()), vec!["payment_for_unknown_order_id"]);

    shop.chain.anvil.mine(FINALIZED_LAG + 2).await;
    shop.poll().await;
    assert!(!shop.record_of(payment.transaction).await.applied);
    assert!(lowest(&shop).await > payment.block);
    assert_eq!(alerts.take(), vec![]);
}

/// A waiting order keeps every block from its `created_block` up, where its second fetch starts,
/// while the finalized level passes them. A waiting order of another chain keeps nothing on this
/// one. Once the order leaves waiting, the prune goes on to the finalized level.
#[tokio::test]
async fn the_prune_keeps_the_blocks_from_a_waiting_orders_created_block() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let elsewhere = shop
        .db
        .add_contract(OTHER_CHAIN, shop.checkout.address, shop.checkout.deployed)
        .await;
    shop.db.add_token(OTHER_CHAIN, shop.checkout.token).await;
    shop.db.verify(elsewhere).await;
    let other_chain = CheckoutDeployment {
        chain_id: OTHER_CHAIN,
        ..shop.checkout.deployment()
    };
    let terms = shop.terms().await;
    shop.db
        .create_order(shop.app, elsewhere, &other_chain, &terms)
        .await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let created = shop.db.stored(CHAIN).await.last().expect("stored").number;
    let order = shop.order().await;

    shop.chain.anvil.mine(FINALIZED_LAG + 2).await;
    shop.poll().await;
    assert_eq!(lowest(&shop).await, created);
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(lowest(&shop).await, created);

    shop.db.seed_status(order.id, "expired").await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let finalized = shop.chain.anvil.head().await - FINALIZED_LAG;
    assert_eq!(lowest(&shop).await, finalized);
    assert_eq!(alerts.take(), vec![]);
}
