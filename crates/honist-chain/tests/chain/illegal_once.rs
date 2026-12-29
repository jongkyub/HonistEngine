//! One `illegal` history row per payment record and grid cell: a record whose block drops and
//! comes back with the same hash meets the same cell again, and the reader writes no second row
//! and raises no second `illegal_status_event`, whatever restarts lie between. A finalized
//! order's dropped record stops the reader on every start, with its alert, and its `illegal` row
//! is written once.

use honist_chain::ReaderError;

use crate::support::CHAIN;
use crate::support::alerts::Alerts;
use crate::support::anvil::Block;
use crate::support::checkout::{abi, order_paid};
use crate::support::orders::History;
use crate::support::shop::{InUse, Shop, names};

/// Takes the newest block away and polls, then mines it again from `steps`, at its time on its
/// parent, so it comes back with its hash, and polls.
async fn drop_and_bring_back(shop: &mut Shop, steps: Vec<abi::FakeCheckout::Step>, block: &Block) {
    shop.chain.anvil.reorg(1).await;
    shop.poll().await;
    shop.chain.anvil.rollback(1).await;
    shop.chain.anvil.set_next_block_time(block.time).await;
    shop.fake.run(&shop.chain.anvil, steps).await;
    assert_eq!(shop.chain.anvil.block(block.number).await, *block);
    shop.poll().await;
}

/// `unsafe`/g and finalized/g: a held payment of an `unsafe` or a finalized order, over one and two
/// drop-and-return cycles, with a restart between the two.
#[tokio::test]
async fn a_held_payment_of_an_unsafe_or_finalized_order_is_illegal_once() {
    let (alerts, _guard) = Alerts::catch();
    for status in ["unsafe", "finalized"] {
        let mut shop = Shop::open(InUse::Fake).await;
        let order = shop.order().await;
        shop.fake_pay(&order).await;
        shop.poll().await;
        if status == "finalized" {
            shop.db.seed_status(order.id, "finalized").await;
        }
        let steps = vec![order_paid(&order.terms, shop.checkout.payer)];
        let held = shop.fake.run(&shop.chain.anvil, steps.clone()).await;
        let block = shop.chain.anvil.block(held.block).await;
        shop.poll().await;
        let record = shop.record_of(held.transaction).await;
        let raised = alerts.take();
        assert_eq!(names(&raised), vec!["illegal_status_event"], "{status}");
        assert_eq!(raised[0].field("record"), record.id.to_string());
        let illegal = shop.db.history(order.id).await.len();
        let sequence = i64::try_from(illegal).expect("sequence");

        for cycle in ["first cycle", "second cycle, after a restart"] {
            if cycle != "first cycle" {
                shop.restart().await;
            }
            drop_and_bring_back(&mut shop, steps.clone(), &block).await;
            assert!(shop.record_of(held.transaction).await.applied, "{cycle}");
            let history = shop.db.history(order.id).await;
            assert_eq!(
                history[illegal - 1],
                History::new(sequence, "illegal", status, status, record.id),
                "{status}, {cycle}"
            );
            let illegal_rows = history.iter().filter(|row| row.event == "illegal").count();
            assert_eq!(illegal_rows, 1, "{status}, {cycle}: {history:?}");
            assert_eq!(
                history.last().map(|row| row.event.as_str()),
                Some("record_restored"),
                "{status}, {cycle}"
            );
            assert_eq!(shop.db.order(order.id).await.status, status);
            assert_eq!(alerts.take(), vec![], "{status}, {cycle}");
        }

        if status == "unsafe" {
            // The same record then meets the order finalized: another cell of the grid, so one
            // more `illegal` row and alert.
            shop.db.seed_status(order.id, "finalized").await;
            drop_and_bring_back(&mut shop, steps.clone(), &block).await;
            let history = shop.db.history(order.id).await;
            let cells: Vec<&str> = history
                .iter()
                .filter(|row| row.event == "illegal")
                .map(|row| row.old_status.as_str())
                .collect();
            assert_eq!(cells, vec!["unsafe", "finalized"]);
            let raised = alerts.take();
            assert_eq!(names(&raised), vec!["illegal_status_event"]);
            assert_eq!(raised[0].field("status"), "finalized");
        }
    }
}

/// finalized/b: the reorg that drops a finalized order's payment stops the reader on every start,
/// with `finalized_block_replaced`, and its `illegal` row and alert are written once.
#[tokio::test]
async fn a_dropped_finalized_payment_is_illegal_once_and_stops_every_start() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Checkout).await;
    let order = shop.order().await;
    shop.pay(&order).await;
    shop.poll().await;
    shop.db.seed_status(order.id, "finalized").await;
    shop.chain.anvil.reorg(1).await;
    for start in ["first start", "second start", "third start"] {
        let error = shop.reader().poll().await.expect_err("the reader stops");
        assert!(
            matches!(error, ReaderError::FinalizedPaymentReplaced { .. }),
            "{start}: {error}"
        );
        let history = shop.db.history(order.id).await;
        assert_eq!(history.len(), 3, "{start}: {history:?}");
        assert_eq!(history[2].event, "illegal", "{start}");
        let raised = alerts.take();
        let expected = if start == "first start" {
            vec!["illegal_status_event", "finalized_block_replaced"]
        } else {
            vec!["finalized_block_replaced"]
        };
        assert_eq!(names(&raised), expected, "{start}");
        assert_eq!(shop.db.records(CHAIN).await.len(), 1);
        shop.restart().await;
    }
}
