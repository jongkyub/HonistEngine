//! An event that changes no status, a held payment or a second payment, is recorded and sent once
//! per payment record (`docs/data-model.md`, "One write path"). A record whose block is dropped and
//! then comes back with the same hash is the same record, live again: the order history notes the
//! drop and the restore, and its event is not written, sent, or alerted again. Another record of
//! the same order is a record of its own and gets its own event.

use honist_checkout::{Deadline, OrderId};

use crate::support::alerts::{Alerts, Raised};
use crate::support::anvil::Block;
use crate::support::checkout::{abi, order_paid, paying_transfer};
use crate::support::orders::History;
use crate::support::shop::{InUse, Shop};

/// How far after the newest block's time a test puts an order's deadline: room for the blocks
/// mined before the first payment, which is mined at the deadline.
const DEADLINE_AFTER_NEWEST_SECONDS: u64 = 100;

/// Replaces the newest block by a reorg and polls.
async fn drop_newest(shop: &mut Shop) {
    shop.chain.anvil.reorg(1).await;
    shop.poll().await;
}

/// Takes the replacement of `block` away and mines `block` again from `steps`, its one
/// transaction through the fake, at its time on its parent, so it comes back with its hash, and
/// polls.
async fn bring_back(shop: &mut Shop, steps: Vec<abi::FakeCheckout::Step>, block: &Block) {
    shop.chain.anvil.rollback(1).await;
    shop.chain.anvil.set_next_block_time(block.time).await;
    shop.fake.run(&shop.chain.anvil, steps).await;
    assert_eq!(shop.chain.anvil.block(block.number).await, *block);
    shop.poll().await;
}

async fn kinds(shop: &Shop, order: OrderId) -> Vec<String> {
    shop.db
        .messages(order)
        .await
        .into_iter()
        .map(|message| message.kind)
        .collect()
}

/// Each alert's name and the payment record it names.
fn by_record(raised: &[Raised]) -> Vec<(&str, i64)> {
    raised
        .iter()
        .map(|raised| {
            let record = raised.field("record").parse().expect("a record id");
            (raised.name.as_str(), record)
        })
        .collect()
}

#[tokio::test]
async fn a_held_payment_that_comes_back_is_sent_once_and_another_held_payment_still_is() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let steps = vec![order_paid(&order.terms, shop.checkout.payer)];
    let held = shop.fake.run(&shop.chain.anvil, steps.clone()).await;
    let block = shop.chain.anvil.block(held.block).await;
    shop.poll().await;
    let record = shop.record_of(held.transaction).await;
    drop_newest(&mut shop).await;
    bring_back(&mut shop, steps.clone(), &block).await;

    let restored = shop.record_of(held.transaction).await;
    assert_eq!((restored.id, restored.applied), (record.id, true));
    let state = shop.db.order(order.id).await;
    assert_eq!((state.status.as_str(), state.sequence), ("waiting", 3));
    assert_eq!(
        shop.db.history(order.id).await,
        vec![
            History::new(1, "payment_held", "waiting", "waiting", record.id),
            History::new(2, "record_dropped", "waiting", "waiting", record.id),
            History::new(3, "record_restored", "waiting", "waiting", record.id),
        ]
    );
    assert_eq!(kinds(&shop, order.id).await, vec!["payment_held"]);
    assert_eq!(
        by_record(&alerts.take()),
        vec![("token_transfer_missing", record.id)]
    );

    // The same log again in a transaction of its own is another payment record.
    let other = shop.fake.run(&shop.chain.anvil, steps).await;
    shop.poll().await;
    let other_record = shop.record_of(other.transaction).await;
    assert_eq!(
        shop.db.history(order.id).await[3..],
        [History::new(
            4,
            "payment_held",
            "waiting",
            "waiting",
            other_record.id
        )]
    );
    assert_eq!(
        kinds(&shop, order.id).await,
        vec!["payment_held", "payment_held"]
    );
    assert_eq!(
        by_record(&alerts.take()),
        vec![("token_transfer_missing", other_record.id)]
    );
}

#[tokio::test]
async fn a_second_payment_that_comes_back_is_sent_once() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let order = shop.order().await;
    let first = shop.fake_pay(&order).await;
    shop.poll().await;
    let steps = vec![
        order_paid(&order.terms, shop.checkout.payer),
        paying_transfer(&order.terms, shop.checkout.payer),
    ];
    let second = shop.fake.run(&shop.chain.anvil, steps.clone()).await;
    let block = shop.chain.anvil.block(second.block).await;
    shop.poll().await;
    let first_record = shop.record_of(first.transaction).await;
    let second_record = shop.record_of(second.transaction).await;
    drop_newest(&mut shop).await;
    bring_back(&mut shop, steps, &block).await;

    let restored = shop.record_of(second.transaction).await;
    assert_eq!((restored.id, restored.applied), (second_record.id, true));
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (
            state.status.as_str(),
            state.sequence,
            state.payment_record_id
        ),
        ("unsafe", 4, Some(first_record.id))
    );
    assert_eq!(
        shop.db.history(order.id).await,
        vec![
            History::new(1, "status_change", "waiting", "unsafe", first_record.id),
            History::new(2, "duplicate_payment", "unsafe", "unsafe", second_record.id),
            History::new(3, "record_dropped", "unsafe", "unsafe", second_record.id),
            History::new(4, "record_restored", "unsafe", "unsafe", second_record.id),
        ]
    );
    assert_eq!(
        kinds(&shop, order.id).await,
        vec!["unsafe", "duplicate_payment"]
    );
    assert_eq!(
        by_record(&alerts.take()),
        vec![("duplicate_payment", second_record.id)]
    );
}

/// The first payment is on time, at the deadline, and the second lies past it. The late alert
/// comes with the second payment's `duplicate_payment`, once.
#[tokio::test]
async fn a_late_second_payment_that_comes_back_alerts_once() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let newest = shop.chain.anvil.block(shop.chain.anvil.head().await).await;
    let mut terms = shop.terms().await;
    terms.deadline = Deadline::from_unix_seconds(newest.time + DEADLINE_AFTER_NEWEST_SECONDS);
    let order = shop.order_for(&terms).await;
    shop.chain
        .anvil
        .set_next_block_time(terms.deadline.unix_seconds())
        .await;
    shop.fake_pay(&order).await;
    shop.poll().await;
    assert_eq!(alerts.take(), vec![]);
    let steps = vec![
        order_paid(&terms, shop.checkout.payer),
        paying_transfer(&terms, shop.checkout.payer),
    ];
    let second = shop.fake.run(&shop.chain.anvil, steps.clone()).await;
    let block = shop.chain.anvil.block(second.block).await;
    assert!(block.time > terms.deadline.unix_seconds());
    shop.poll().await;
    let record = shop.record_of(second.transaction).await;
    drop_newest(&mut shop).await;
    bring_back(&mut shop, steps, &block).await;

    assert!(shop.record_of(second.transaction).await.applied);
    assert_eq!(
        by_record(&alerts.take()),
        vec![
            ("duplicate_payment", record.id),
            ("late_payment_after_deadline", record.id)
        ]
    );
    assert_eq!(
        kinds(&shop, order.id).await,
        vec!["unsafe", "duplicate_payment"]
    );
}

/// The fake emits a held payment for terms no order holds yet, and the order is created while the
/// payment's block is dropped. When the block comes back, the history already holds the restore
/// of the record, and the held payment is recorded and sent for the first time.
#[tokio::test]
async fn a_held_payment_stored_before_its_order_is_sent_when_its_block_comes_back() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let terms = shop.terms().await;
    let steps = vec![order_paid(&terms, shop.checkout.payer)];
    let held = shop.fake.run(&shop.chain.anvil, steps.clone()).await;
    let block = shop.chain.anvil.block(held.block).await;
    shop.poll().await;
    let record = shop.record_of(held.transaction).await;
    assert!(!record.applied);
    assert_eq!(
        by_record(&alerts.take()),
        vec![("payment_for_unknown_order_id", record.id)]
    );
    drop_newest(&mut shop).await;
    let order = shop.order_for(&terms).await;
    bring_back(&mut shop, steps, &block).await;

    assert!(shop.record_of(held.transaction).await.applied);
    assert_eq!(
        shop.db.history(order.id).await,
        vec![
            History::new(1, "record_restored", "waiting", "waiting", record.id),
            History::new(2, "payment_held", "waiting", "waiting", record.id),
        ]
    );
    assert_eq!(kinds(&shop, order.id).await, vec!["payment_held"]);
    assert_eq!(
        by_record(&alerts.take()),
        vec![("token_transfer_missing", record.id)]
    );
}
