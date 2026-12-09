//! Stored values: a payment record holds whatever the checkout contract can emit, every other
//! address the Rust types refuse as zero is refused, counts are never negative, and a transfer log
//! follows its payment log.

use alloy_primitives::Address;
use honist_checkout::Deadline;
use honist_db::Db;
use sqlx::AssertSqlSafe;

use crate::support::{
    CHAIN, Engine, NOT_NULL_VIOLATION, NewOrder, NewPaymentRecord, RECEIVING_USER, TestDb,
    constraint, insert_app, insert_contract, insert_message, insert_order, insert_payment_record,
    insert_token, insert_wallet_link, new_app_id, seed_bare_app, seed_engine, sqlstate,
    unique_address, unique_hash,
};

/// 2^64, one above the largest uint64.
const TWO_POW_64: &str = "18446744073709551616";

/// A payment record whose deadline is `deadline`, written as numeric text.
async fn insert_record_with_deadline(
    db: &TestDb,
    engine: Engine,
    deadline: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO payment_records (chain_id, checkout_contract_id, block_number, block_hash, \
             tx_hash, log_index, order_id, payer, receiver, token, amount, deadline, terms_digest) \
         VALUES ($1, $2, 1, $3, $4, 0, gen_random_uuid(), $5, $5, $5, 1, $6::numeric, $3) \
         RETURNING id",
    )
    .bind(Db(CHAIN))
    .bind(engine.contract_id)
    .bind(Db(unique_hash()))
    .bind(Db(unique_hash()))
    .bind(Db(unique_address()))
    .bind(deadline)
    .fetch_one(&db.worker)
    .await
}

/// Rule 10: with a stolen signing key the contract can emit any uint64 deadline, a zero payer or
/// receiver, and any token address, and the chain reader stores each such log.
#[tokio::test]
async fn a_payment_record_holds_every_value_the_contract_can_emit() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    for seconds in [0, u64::MAX] {
        let record = NewPaymentRecord {
            payer: Address::ZERO,
            receiver: Address::ZERO,
            token: Address::ZERO,
            deadline: Deadline::from_unix_seconds(seconds),
            ..NewPaymentRecord::new(engine)
        };
        let id = insert_payment_record(&db.worker, &record).await.unwrap();
        let stored: (Db<Deadline>, Db<Address>, Db<Address>, Db<Address>) = sqlx::query_as(
            "SELECT deadline, payer, receiver, token FROM payment_records WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&db.worker)
        .await
        .unwrap();
        assert_eq!(
            stored,
            (
                Db(record.deadline),
                Db(Address::ZERO),
                Db(Address::ZERO),
                Db(Address::ZERO)
            )
        );
    }
    for (deadline, refused_by) in [
        (TWO_POW_64, "uint64_range"),
        ("-1", "uint64_range"),
        ("1.5", "uint64_whole"),
        // Zeros after the point are refused too, so a stored value prints as the integer it is.
        ("1700000000.0", "uint64_whole"),
    ] {
        assert_eq!(
            constraint(insert_record_with_deadline(&db, engine, deadline).await),
            refused_by,
            "{deadline}"
        );
    }
    insert_record_with_deadline(&db, engine, &u64::MAX.to_string())
        .await
        .unwrap();
}

/// Rule 10, on orders: the order's deadline is the signed uint64 too.
#[tokio::test]
async fn an_order_holds_every_uint64_deadline() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    for seconds in [0, u64::MAX] {
        let order = NewOrder {
            deadline: Deadline::from_unix_seconds(seconds),
            ..NewOrder::purchase(app, engine)
        };
        let mut tx = db.http.begin(app.id).await.unwrap();
        insert_order(&mut *tx, &order).await.unwrap();
        let stored: Db<Deadline> = sqlx::query_scalar("SELECT deadline FROM orders WHERE id = $1")
            .bind(Db(order.id))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(stored, Db(order.deadline));
    }
    let order = NewOrder::purchase(app, engine);
    let mut tx = db.http.begin(app.id).await.unwrap();
    let too_late = sqlx::query(
        "INSERT INTO orders (id, app_id, kind, user_id, receiver, token_id, amount, deadline, \
             checkout_contract_id, terms_digest, signature, request_id, request_hash, created_block) \
         VALUES ($1, $2, 'purchase', 'user-1', $3, $4, 1, $5::numeric, $6, $7, '\\x00', 'r', $7, 1)",
    )
    .bind(Db(order.id))
    .bind(Db(app.id))
    .bind(Db(app.payout))
    .bind(engine.token_id)
    .bind(TWO_POW_64)
    .bind(engine.contract_id)
    .bind(Db(unique_hash()))
    .execute(&mut *tx)
    .await;
    assert_eq!(constraint(too_late), "uint64_range");
}

/// Rule 11: every address the engine writes from its own choice or a user's proof is refused as
/// zero: a payout wallet, a wallet link, a token, a checkout contract and its signer, and an
/// order's receiver.
#[tokio::test]
async fn zero_is_refused_where_the_engine_chooses_the_address() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let zero = Address::ZERO;

    assert_eq!(
        constraint(insert_app(&db.worker, new_app_id(), unique_hash(), zero).await),
        "nonzero_address_check",
        "payout wallet"
    );
    let mut tx = db.http.begin(app.id).await.unwrap();
    assert_eq!(
        constraint(insert_wallet_link(&mut *tx, app.id, RECEIVING_USER, zero).await),
        "nonzero_address_check",
        "wallet link"
    );
    drop(tx);
    assert_eq!(
        constraint(insert_token(&db.worker, CHAIN, zero).await),
        "nonzero_address_check",
        "token"
    );
    assert_eq!(
        constraint(insert_contract(&db.worker, CHAIN, zero).await),
        "nonzero_address_check",
        "checkout contract"
    );
    let zero_signer = sqlx::query(
        "INSERT INTO checkout_contracts (chain_id, address, signer, deployed_block, code_hash) \
         VALUES ($1, $2, $3, 1, $4)",
    )
    .bind(Db(CHAIN))
    .bind(Db(unique_address()))
    .bind(Db(zero))
    .bind(Db(unique_hash()))
    .execute(&db.worker)
    .await;
    assert_eq!(constraint(zero_signer), "nonzero_address_check", "signer");
    let order = NewOrder {
        receiver: zero,
        ..NewOrder::purchase(app, engine)
    };
    let mut tx = db.http.begin(app.id).await.unwrap();
    assert_eq!(
        constraint(insert_order(&mut *tx, &order).await),
        "nonzero_address_check",
        "receiver"
    );
    drop(tx);

    // The same rows with an address of 19 zero bytes and a one go in.
    let one = Address::with_last_byte(1);
    insert_app(&db.worker, new_app_id(), unique_hash(), one)
        .await
        .unwrap();
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_wallet_link(&mut *tx, app.id, RECEIVING_USER, one)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    insert_token(&db.worker, CHAIN, unique_address())
        .await
        .unwrap();
    insert_contract(&db.worker, CHAIN, unique_address())
        .await
        .unwrap();
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_order(&mut *tx, &NewOrder::purchase(app, engine))
        .await
        .unwrap();
}

/// Rule 12: no chain id, block number, log index, sequence, attempt count, or created block below
/// zero, and token decimals from 0 to 255.
#[tokio::test]
async fn counts_are_never_negative_and_decimals_fit_a_uint8() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let negative_log = NewPaymentRecord {
        log_index: -1,
        transfer_log_index: None,
        ..NewPaymentRecord::new(engine)
    };
    assert_eq!(
        constraint(insert_payment_record(&db.worker, &negative_log).await),
        "nonnegative_bigint_check"
    );
    let first_log = NewPaymentRecord {
        log_index: 0,
        transfer_log_index: None,
        ..NewPaymentRecord::new(engine)
    };
    insert_payment_record(&db.worker, &first_log).await.unwrap();

    let insert_token_sql = |chain: &str, decimals: &str| {
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO tokens (chain_id, address, decimals) VALUES ({chain}, $1, {decimals})"
        )))
        .bind(Db(unique_address()))
        .execute(&db.worker)
    };
    assert_eq!(
        constraint(insert_token_sql("-1", "6").await),
        "nonnegative_bigint_check"
    );
    for decimals in ["-1", "256"] {
        assert_eq!(
            constraint(insert_token_sql("1", decimals).await),
            "tokens_decimals_check",
            "{decimals}"
        );
    }
    for decimals in ["0", "255"] {
        insert_token_sql("0", decimals).await.unwrap();
    }

    insert_message(&db.worker, app.id, "wallet_linked", None, None)
        .await
        .unwrap();
    let set_attempts = |attempts: i32| {
        sqlx::query("UPDATE messages SET attempts = $2 WHERE app_id = $1")
            .bind(Db(app.id))
            .bind(attempts)
            .execute(&db.worker)
    };
    assert_eq!(
        constraint(set_attempts(-1).await),
        "messages_attempts_check"
    );
    set_attempts(1).await.unwrap();
}

/// Rule 14: a payment record keeps the terms digest the engine computed from its log.
#[tokio::test]
async fn a_payment_record_keeps_its_terms_digest() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let record = NewPaymentRecord::new(engine);
    let id = insert_payment_record(&db.worker, &record).await.unwrap();
    let stored: Db<alloy_primitives::B256> =
        sqlx::query_scalar("SELECT terms_digest FROM payment_records WHERE id = $1")
            .bind(id)
            .fetch_one(&db.worker)
            .await
            .unwrap();
    assert_eq!(stored, Db(record.terms_digest));
    let without = sqlx::query(
        "INSERT INTO payment_records (chain_id, checkout_contract_id, block_number, block_hash, \
             tx_hash, log_index, order_id, payer, receiver, token, amount, deadline) \
         VALUES ($1, $2, 1, $3, $3, 0, gen_random_uuid(), $4, $4, $4, 1, 1)",
    )
    .bind(Db(CHAIN))
    .bind(engine.contract_id)
    .bind(Db(unique_hash()))
    .bind(Db(unique_address()))
    .execute(&db.worker)
    .await;
    assert_eq!(sqlstate(without), NOT_NULL_VIOLATION);
}

/// Rule 15: the matching Transfer log has a higher log index than the OrderPaid log.
#[tokio::test]
async fn a_transfer_log_follows_its_payment_log() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    for transfer in [4, 5] {
        let record = NewPaymentRecord {
            log_index: 5,
            transfer_log_index: Some(transfer),
            ..NewPaymentRecord::new(engine)
        };
        assert_eq!(
            constraint(insert_payment_record(&db.worker, &record).await),
            "payment_records_transfer_after_payment",
            "{transfer}"
        );
    }
    for transfer in [None, Some(6)] {
        let record = NewPaymentRecord {
            log_index: 5,
            transfer_log_index: transfer,
            ..NewPaymentRecord::new(engine)
        };
        insert_payment_record(&db.worker, &record).await.unwrap();
    }
}
