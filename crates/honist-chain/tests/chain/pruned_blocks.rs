//! Payment records whose block fingerprint the database no longer holds, as after a prune below
//! the finalized block. A record is read from its own row: the order's own record, the earliest
//! live record that matches an order, and the records the check of every poll applies are each
//! found without their block's fingerprint, and the poll goes on.

use crate::support::CHAIN;
use crate::support::alerts::Alerts;
use crate::support::checkout::{order_paid, paying_transfer};
use crate::support::orders::History;
use crate::support::poll_held;
use crate::support::proxy::is_header;
use crate::support::shop::{InUse, Shop, names};

async fn kinds(shop: &Shop, order: &crate::support::orders::Order) -> Vec<String> {
    shop.db
        .messages(order.id)
        .await
        .into_iter()
        .map(|message| message.kind)
        .collect()
}

/// The finalized order's own record lies in a pruned block. A second payment reads that record
/// as the first one.
#[tokio::test]
async fn a_second_payment_of_a_finalized_order_whose_own_block_is_pruned_alerts_once() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let first = shop.fake_pay(&order).await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    shop.db.seed_status(order.id, "finalized").await;
    shop.db.delete_fingerprints_up_to(CHAIN, first.block).await;
    assert_eq!(alerts.take(), vec![]);

    let second = shop.fake_pay(&order).await;
    shop.poll().await;
    let record = shop.record_of(second.transaction).await;
    assert!(record.applied);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["duplicate_payment"]);
    assert_eq!(raised[0].field("record"), record.id.to_string());
    assert_eq!(
        kinds(&shop, &order).await,
        vec!["paid", "finalized", "duplicate_payment"]
    );

    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let stored = shop.db.stored(CHAIN).await;
    assert_eq!(stored, shop.chain.blocks(stored[0].number).await);
    assert_eq!(alerts.take(), vec![]);
}

/// The order is created while the poll is held at the block of its second payment, after the
/// check of that poll, so the second payment pays the order and the first one, older, is applied
/// by the next check as a second payment. The first payment's block is then pruned, and a reorg
/// drops the order's own record.
#[tokio::test]
async fn a_paid_order_whose_record_is_dropped_moves_to_an_older_record_of_a_pruned_block() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let terms = shop.terms().await;
    let payer = shop.checkout.payer;
    let steps = vec![order_paid(&terms, payer), paying_transfer(&terms, payer)];
    let older = shop.fake.run(&shop.chain.anvil, steps.clone()).await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(names(&alerts.take()), vec!["payment_for_unknown_order_id"]);
    let newer = shop.fake.run(&shop.chain.anvil, steps).await;

    let gate = shop
        .chain
        .hold(move |method, params| is_header(method, params, newer.block));
    let (app, row, deployment) = (shop.app, shop.fake_row, shop.deployment());
    let (db, reader) = shop.db_and_reader();
    let (_, order) = poll_held(
        reader,
        &gate,
        db.create_order(app, row, &deployment, &terms),
    )
    .await;
    shop.poll().await;
    let older_record = shop.record_of(older.transaction).await;
    let newer_record = shop.record_of(newer.transaction).await;
    assert_eq!(
        shop.db.order(order.id).await.payment_record_id,
        Some(newer_record.id)
    );
    assert_eq!(
        kinds(&shop, &order).await,
        vec!["paid", "duplicate_payment"]
    );
    assert_eq!(names(&alerts.take()), vec!["duplicate_payment"]);

    shop.db.delete_fingerprints_up_to(CHAIN, older.block).await;
    shop.chain.anvil.reorg(1).await;
    shop.poll().await;
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (state.status.as_str(), state.payment_record_id),
        ("paid", Some(older_record.id))
    );
    assert_eq!(
        shop.db.history(order.id).await.last(),
        Some(&History::new(
            3,
            "record_dropped",
            "paid",
            "paid",
            newer_record.id
        ))
    );
    assert_eq!(
        kinds(&shop, &order).await,
        vec!["paid", "duplicate_payment"]
    );
    assert_eq!(alerts.take(), vec![]);
}

/// The payment is stored before its order exists, and its block is pruned before the order is
/// created. The check of the next poll pays the order.
#[tokio::test]
async fn the_check_pays_an_order_with_a_payment_of_a_pruned_block() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let terms = shop.terms().await;
    let payer = shop.checkout.payer;
    let paid = shop
        .fake
        .run(
            &shop.chain.anvil,
            vec![order_paid(&terms, payer), paying_transfer(&terms, payer)],
        )
        .await;
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(names(&alerts.take()), vec!["payment_for_unknown_order_id"]);
    shop.db.delete_fingerprints_up_to(CHAIN, paid.block).await;

    let order = shop.order_for(&terms).await;
    shop.reader().poll().await.expect("poll");
    let record = shop.record_of(paid.transaction).await;
    assert!(record.applied);
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (state.status.as_str(), state.payment_record_id),
        ("paid", Some(record.id))
    );
    assert_eq!(kinds(&shop, &order).await, vec!["paid"]);
    assert_eq!(alerts.take(), vec![]);
}
