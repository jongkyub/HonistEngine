//! A payment record takes the token transfer that pays it: a `Transfer` log in the same
//! transaction, emitted by the record's token, after the `OrderPaid` log, that moves exactly the
//! record's amount from the record's payer to its receiver. Each transfer counts for one record,
//! taken in log order. A record without one is a held payment: it carries the order's terms, so
//! the order gets `payment_held` and the operator an alert, and nothing is paid.

use alloy_primitives::{B256, U256};
use honist_checkout::OrderTerms;

use crate::support::CHAIN;
use crate::support::alerts::Alerts;
use crate::support::checkout::{
    AMOUNT, abi::FakeCheckout::Step, approve, order_paid, paying_transfer, transfer,
};
use crate::support::orders::{History, Order};
use crate::support::shop::{InUse, Shop, names};

/// Checks that the record of transaction `transaction` has no transfer and that `order` holds
/// the payment, unpaid.
async fn assert_held(shop: &Shop, order: &Order, transaction: B256, case: &str) {
    let record = shop.record_of(transaction).await;
    assert_eq!(record.transfer, None, "{case}");
    let state = shop.db.order(order.id).await;
    assert_eq!(
        (
            state.status.as_str(),
            state.sequence,
            state.payment_record_id
        ),
        ("waiting", 1, None),
        "{case}"
    );
    assert_eq!(
        shop.db.history(order.id).await,
        vec![History::new(
            1,
            "payment_held",
            "waiting",
            "waiting",
            record.id
        )],
        "{case}"
    );
    let messages = shop.db.messages(order.id).await;
    assert_eq!(messages.len(), 1, "{case}");
    assert_eq!(messages[0].kind, "payment_held", "{case}");
}

/// The steps of one wrong payment of `terms`.
type Wrong = Box<dyn Fn(&OrderTerms) -> Vec<Step>>;

#[tokio::test]
async fn a_transfer_that_differs_in_any_field_or_place_leaves_the_payment_held() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let payer = shop.checkout.payer;
    let other_payer = shop.checkout.other_payer;
    let other_token = shop.checkout.other_token(&shop.chain.anvil).await;
    approve(&shop.chain.anvil, other_token, payer, shop.fake.address).await;
    shop.db.add_token(CHAIN, other_token).await;
    let amount = U256::from(AMOUNT);

    let cases: Vec<(&str, Wrong)> = vec![
        (
            "another token",
            Box::new(move |terms| {
                vec![
                    order_paid(terms, payer),
                    transfer(other_token, payer, terms.receiver.get(), amount),
                ]
            }),
        ),
        (
            "one unit less",
            Box::new(move |terms| {
                vec![
                    order_paid(terms, payer),
                    transfer(
                        terms.token.get(),
                        payer,
                        terms.receiver.get(),
                        amount - U256::from(1),
                    ),
                ]
            }),
        ),
        (
            "one unit more",
            Box::new(move |terms| {
                vec![
                    order_paid(terms, payer),
                    transfer(
                        terms.token.get(),
                        payer,
                        terms.receiver.get(),
                        amount + U256::from(1),
                    ),
                ]
            }),
        ),
        (
            "another payer",
            Box::new(move |terms| {
                vec![
                    order_paid(terms, payer),
                    paying_transfer(terms, other_payer),
                ]
            }),
        ),
        (
            "another receiver",
            Box::new(move |terms| {
                vec![
                    order_paid(terms, payer),
                    transfer(terms.token.get(), payer, other_payer, amount),
                ]
            }),
        ),
        (
            "the transfer before the payment",
            Box::new(move |terms| vec![paying_transfer(terms, payer), order_paid(terms, payer)]),
        ),
    ];
    for (case, steps) in cases {
        let order = shop.order().await;
        let run = shop.fake.run(&shop.chain.anvil, steps(&order.terms)).await;
        shop.poll().await;
        assert_held(&shop, &order, run.transaction, case).await;
        let raised = alerts.take();
        assert_eq!(names(&raised), vec!["token_transfer_missing"], "{case}");
        assert_eq!(
            raised[0].field("order"),
            order.id.as_uuid().to_string(),
            "{case}"
        );
    }

    // The same payment and transfer in two transactions of one block.
    let order = shop.order().await;
    let runs = shop
        .fake
        .run_in_one_block(
            &shop.chain.anvil,
            vec![
                vec![order_paid(&order.terms, payer)],
                vec![paying_transfer(&order.terms, payer)],
            ],
        )
        .await;
    shop.poll().await;
    assert_held(&shop, &order, runs[0].transaction, "another transaction").await;
    assert_eq!(names(&alerts.take()), vec!["token_transfer_missing"]);

    // The control: the same steps in the right place pay the order.
    let order = shop.order().await;
    let run = shop.fake_pay(&order).await;
    shop.poll().await;
    let record = shop.record_of(run.transaction).await;
    assert_eq!(record.transfer, Some(record.log_index + 1));
    assert_eq!(shop.db.order(order.id).await.status, "unsafe");
    assert_eq!(alerts.take(), vec![]);
}

/// Two payments of the same amount from the same payer to the same receiver, and one transfer
/// after both: the first payment in log order takes it, and the second is held.
#[tokio::test]
async fn two_payments_competing_for_one_transfer_pay_only_the_first() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open(InUse::Fake).await;
    let payer = shop.checkout.payer;
    let first = shop.order().await;
    let second = shop.order().await;
    let run = shop
        .fake
        .run(
            &shop.chain.anvil,
            vec![
                order_paid(&first.terms, payer),
                order_paid(&second.terms, payer),
                paying_transfer(&first.terms, payer),
            ],
        )
        .await;
    shop.poll().await;

    let records = shop.db.records(CHAIN).await;
    assert_eq!(
        records
            .iter()
            .map(|record| (
                record.order_id,
                record.transaction,
                record.log_index,
                record.transfer
            ))
            .collect::<Vec<_>>(),
        vec![
            (first.id, run.transaction, 0, Some(2)),
            (second.id, run.transaction, 1, None),
        ]
    );
    assert_eq!(shop.db.order(first.id).await.status, "unsafe");
    assert_eq!(shop.db.history(second.id).await[0].event, "payment_held");
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["token_transfer_missing"]);
    assert_eq!(raised[0].field("order"), second.id.as_uuid().to_string());

    // Two transfers for two payments: each takes one.
    let third = shop.order().await;
    let fourth = shop.order().await;
    let run = shop
        .fake
        .run(
            &shop.chain.anvil,
            vec![
                order_paid(&third.terms, payer),
                order_paid(&fourth.terms, payer),
                paying_transfer(&third.terms, payer),
                paying_transfer(&fourth.terms, payer),
            ],
        )
        .await;
    shop.poll().await;
    let transfers: Vec<Option<u64>> = shop
        .db
        .records(CHAIN)
        .await
        .iter()
        .filter(|record| record.transaction == run.transaction)
        .map(|record| record.transfer)
        .collect();
    assert_eq!(transfers, vec![Some(2), Some(3)]);
    assert_eq!(shop.db.order(third.id).await.status, "unsafe");
    assert_eq!(shop.db.order(fourth.id).await.status, "unsafe");
    assert_eq!(alerts.take(), vec![]);
}
