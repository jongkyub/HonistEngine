//! Amounts are whole numbers above zero and at most 2^256 - 1 (docs/data-model.md, "Exact money").
//! A fraction is refused, not rounded.

use alloy_primitives::U256;
use honist_checkout::Amount;
use honist_db::Db;

use crate::support::{
    AmountParam, NewOrder, NewPaymentRecord, TestDb, constraint, insert_order,
    insert_payment_record, seed_bare_app, seed_engine,
};

/// 2^256, one above the largest uint256.
const TWO_POW_256: &str =
    "115792089237316195423570985008687907853269984665640564039457584007913129639936";

/// Each amount the database refuses, and the domain constraint that refuses it. A numeric with a
/// precision would round "1.5" to 2 and store it; the domain sees the fraction instead.
fn refused_amounts() -> [(AmountParam, &'static str); 5] {
    [
        (AmountParam::Raw(U256::ZERO), "token_amount_range"),
        (AmountParam::Text(TWO_POW_256), "token_amount_range"),
        (AmountParam::Text("1.5"), "token_amount_whole"),
        (AmountParam::Text("0.5"), "token_amount_whole"),
        (AmountParam::Text("1.0"), "token_amount_whole"),
    ]
}

#[tokio::test]
async fn zero_two_pow_256_and_fractions_are_refused_on_orders() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    for (amount, refused_by) in refused_amounts() {
        let order = NewOrder {
            amount: amount.clone(),
            ..NewOrder::purchase(app, engine)
        };
        let mut tx = db.http.begin(app.id).await.unwrap();
        assert_eq!(
            constraint(insert_order(&mut *tx, &order).await),
            refused_by,
            "{amount:?}"
        );
    }
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_order(
        &mut *tx,
        &NewOrder {
            amount: AmountParam::Text("2"),
            ..NewOrder::purchase(app, engine)
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn zero_two_pow_256_and_fractions_are_refused_on_payment_records() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    for (amount, refused_by) in refused_amounts() {
        let record = NewPaymentRecord {
            amount: amount.clone(),
            ..NewPaymentRecord::new(engine)
        };
        assert_eq!(
            constraint(insert_payment_record(&db.worker, &record).await),
            refused_by,
            "{amount:?}"
        );
    }
    let record = NewPaymentRecord {
        amount: AmountParam::Text("2"),
        ..NewPaymentRecord::new(engine)
    };
    insert_payment_record(&db.worker, &record).await.unwrap();
}

#[tokio::test]
async fn one_and_i64_max_plus_one_and_u256_max_round_trip_through_orders() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let above_i64 = U256::from(i64::MAX.unsigned_abs()) + U256::from(1);
    for value in [U256::from(1), above_i64, U256::MAX] {
        let amount = Amount::new(value).unwrap();
        let order = NewOrder {
            amount: AmountParam::Amount(amount),
            ..NewOrder::purchase(app, engine)
        };
        let mut tx = db.http.begin(app.id).await.unwrap();
        insert_order(&mut *tx, &order).await.unwrap();
        let stored: Db<Amount> = sqlx::query_scalar("SELECT amount FROM orders WHERE id = $1")
            .bind(Db(order.id))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        let text: String = sqlx::query_scalar("SELECT amount::text FROM orders WHERE id = $1")
            .bind(Db(order.id))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(stored, Db(amount));
        assert_eq!(text, value.to_string());
    }
}
