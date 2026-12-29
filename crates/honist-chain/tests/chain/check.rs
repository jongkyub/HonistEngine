//! The check of every poll. It applies at most `MAX_RECORDS_PER_CHECK` live payment records that
//! are not applied, in block and log order, from where the last check stopped, and starts over
//! once it reaches the last. It raises the alerts of what it applies, reads a held payment as
//! held, and runs before the poll reads the providers' heads, so a provider that does not answer
//! keeps no order from its payment.

use honist_chain::MAX_RECORDS_PER_CHECK;

use crate::support::alerts::Alerts;
use crate::support::checkout::{order_paid, paying_transfer};
use crate::support::orders::Order;
use crate::support::proxy::Behavior;
use crate::support::shop::{InUse, Shop, names};

async fn state(shop: &Shop, order: &Order) -> (String, Vec<String>) {
    let kinds = shop
        .db
        .messages(order.id)
        .await
        .into_iter()
        .map(|message| message.kind)
        .collect();
    (shop.db.order(order.id).await.status, kinds)
}

/// One block holds two transactions: the first emits `MAX_RECORDS_PER_CHECK` held payments that no
/// order holds, and the second a payment with its transfer, then a held payment. The orders of the
/// last two are created after the payments are stored, so only the check applies them, and the
/// first check fills its batch with the payments before them. A transfer pays a payment of its
/// own transaction only, so none of the first transaction's payments takes it.
#[tokio::test]
async fn the_check_goes_on_after_a_full_batch_and_alerts_what_it_applies() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let payer = shop.checkout.payer;
    let mut unknown_steps = Vec::new();
    for _ in 0..MAX_RECORDS_PER_CHECK {
        unknown_steps.push(order_paid(&shop.terms().await, payer));
    }
    let paid_terms = shop.terms().await;
    let held_terms = shop.terms().await;
    let steps = vec![
        order_paid(&paid_terms, payer),
        paying_transfer(&paid_terms, payer),
        order_paid(&held_terms, payer),
    ];
    let runs = shop
        .fake
        .run_in_one_block(&shop.chain.anvil, vec![unknown_steps, steps])
        .await;
    let run = runs[1];
    shop.poll().await;
    let unknown = alerts.take();
    let batch = usize::try_from(MAX_RECORDS_PER_CHECK).expect("batch");
    assert_eq!(unknown.len(), batch + 2);
    assert!(
        unknown
            .iter()
            .all(|raised| raised.name == "payment_for_unknown_order_id")
    );
    let paid = shop.order_for(&paid_terms).await;
    let held = shop.order_for(&held_terms).await;

    shop.reader().poll().await.expect("poll");
    assert_eq!(state(&shop, &paid).await, ("waiting".to_owned(), vec![]));
    assert_eq!(state(&shop, &held).await, ("waiting".to_owned(), vec![]));
    assert_eq!(alerts.take(), vec![]);

    shop.reader().poll().await.expect("poll");
    assert_eq!(
        state(&shop, &paid).await,
        ("unsafe".to_owned(), vec!["unsafe".to_owned()])
    );
    assert_eq!(
        state(&shop, &held).await,
        ("waiting".to_owned(), vec!["payment_held".to_owned()])
    );
    let records = shop.db.records(crate::support::CHAIN).await;
    let held_record = records
        .iter()
        .filter(|record| record.transaction == run.transaction)
        .max_by_key(|record| record.log_index)
        .expect("the held record");
    assert_eq!(held_record.transfer, None);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["token_transfer_missing"]);
    assert_eq!(raised[0].field("record"), held_record.id.to_string());
}

/// The order is created after its payment is stored, and the secondary provider closes every
/// connection during the poll that follows.
#[tokio::test]
async fn the_check_pays_an_order_in_a_poll_whose_provider_does_not_answer() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let terms = shop.terms().await;
    let payer = shop.checkout.payer;
    shop.fake
        .run(
            &shop.chain.anvil,
            vec![order_paid(&terms, payer), paying_transfer(&terms, payer)],
        )
        .await;
    shop.poll().await;
    assert_eq!(names(&alerts.take()), vec!["payment_for_unknown_order_id"]);
    let order = shop.order_for(&terms).await;

    shop.chain.secondary.set(Behavior::Drop);
    shop.reader().poll().await.expect("poll");
    assert_eq!(
        state(&shop, &order).await,
        ("unsafe".to_owned(), vec!["unsafe".to_owned()])
    );
}
