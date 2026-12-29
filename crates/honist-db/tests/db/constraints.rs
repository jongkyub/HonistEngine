//! The rows the database refuses (docs/data-model.md, "Rules that keep the data correct", and
//! its appendix), each next to a row it accepts, so a refusal is not an accident of the fixture.

use alloy_primitives::{Address, B256};
use honist_checkout::OrderId;
use honist_db::Db;

use crate::support::{
    CHAIN, CHECK_VIOLATION, CREATED_BLOCK, FOREIGN_KEY_VIOLATION, NewHistory, NewOrder,
    NewPaymentRecord, OTHER_CHAIN, RECEIVING_USER, SEEDED_SEQUENCE, TestDb, UNIQUE_VIOLATION, USER,
    change_order, constraint, insert_app, insert_contract, insert_history, insert_link_page,
    insert_message, insert_order, insert_payment_record, insert_token, insert_wallet_link,
    mark_dropped, new_app_id, seed_app, seed_bare_app, seed_engine, sqlstate, unique_address,
    unique_hash, update_order,
};

/// A row id no table holds.
const MISSING_ID: i64 = i64::MAX;

#[tokio::test]
async fn a_send_needs_a_receiving_user_and_a_purchase_has_none() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let link = unique_address();
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_wallet_link(&mut *tx, app.id, RECEIVING_USER, link)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let send_without = NewOrder {
        receiving_user_id: None,
        ..NewOrder::send(app, engine, link)
    };
    let purchase_with = NewOrder {
        receiving_user_id: Some(RECEIVING_USER),
        ..NewOrder::purchase(app, engine)
    };
    for refused in [send_without, purchase_with] {
        let mut tx = db.http.begin(app.id).await.unwrap();
        assert_eq!(
            constraint(insert_order(&mut *tx, &refused).await),
            "orders_receiving_user_id_check",
            "{refused:?}"
        );
    }
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_order(&mut *tx, &NewOrder::send(app, engine, link))
        .await
        .unwrap();
    insert_order(&mut *tx, &NewOrder::purchase(app, engine))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_request_id_creates_at_most_one_order_per_app() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let other_app = seed_bare_app(&db).await;
    let first = NewOrder::purchase(app, engine);
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_order(&mut *tx, &first).await.unwrap();
    tx.commit().await.unwrap();

    let repeat = NewOrder {
        request_id: first.request_id.clone(),
        ..NewOrder::purchase(app, engine)
    };
    let mut tx = db.http.begin(app.id).await.unwrap();
    assert_eq!(
        sqlstate(insert_order(&mut *tx, &repeat).await),
        UNIQUE_VIOLATION
    );

    let same_id_other_app = NewOrder {
        request_id: first.request_id.clone(),
        ..NewOrder::purchase(other_app, engine)
    };
    let mut tx = db.http.begin(other_app.id).await.unwrap();
    insert_order(&mut *tx, &same_id_other_app).await.unwrap();
}

/// A payment record carries only the order id, so an id names one order across every app.
#[tokio::test]
async fn an_order_id_is_stored_once_across_apps() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let other_app = seed_bare_app(&db).await;
    let first = NewOrder::purchase(app, engine);
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_order(&mut *tx, &first).await.unwrap();
    tx.commit().await.unwrap();
    for owner in [app, other_app] {
        let same_id = NewOrder {
            id: first.id,
            ..NewOrder::purchase(owner, engine)
        };
        let mut tx = db.http.begin(owner.id).await.unwrap();
        assert_eq!(
            sqlstate(insert_order(&mut *tx, &same_id).await),
            UNIQUE_VIOLATION
        );
    }
}

#[tokio::test]
async fn an_order_points_only_at_existing_engine_rows() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let missing_token = NewOrder {
        token_id: MISSING_ID,
        ..NewOrder::purchase(app, engine)
    };
    let missing_contract = NewOrder {
        contract_id: MISSING_ID,
        ..NewOrder::purchase(app, engine)
    };
    for refused in [missing_token, missing_contract] {
        let mut tx = db.http.begin(app.id).await.unwrap();
        assert_eq!(
            sqlstate(insert_order(&mut *tx, &refused).await),
            FOREIGN_KEY_VIOLATION,
            "{refused:?}"
        );
    }
    let order = NewOrder::purchase(app, engine);
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_order(&mut *tx, &order).await.unwrap();
    tx.commit().await.unwrap();

    let missing_record = sqlx::query(
        "UPDATE orders SET status = 'unsafe', sequence = sequence + 1, payment_record_id = $2, \
             payer = $3 \
         WHERE id = $1",
    )
    .bind(Db(order.id))
    .bind(MISSING_ID)
    .bind(Db(unique_address()))
    .execute(&db.worker)
    .await;
    assert_eq!(constraint(missing_record), "orders_payment_record_fkey");
}

#[tokio::test]
async fn a_checkout_contract_address_is_stored_once_per_chain() {
    let db = TestDb::new().await;
    let address = unique_address();
    insert_contract(&db.worker, CHAIN, address).await.unwrap();
    assert_eq!(
        sqlstate(insert_contract(&db.worker, CHAIN, address).await),
        UNIQUE_VIOLATION
    );
    insert_contract(&db.worker, OTHER_CHAIN, address)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_token_address_is_stored_once_per_chain() {
    let db = TestDb::new().await;
    let address = unique_address();
    insert_token(&db.worker, CHAIN, address).await.unwrap();
    assert_eq!(
        sqlstate(insert_token(&db.worker, CHAIN, address).await),
        UNIQUE_VIOLATION
    );
    insert_token(&db.worker, OTHER_CHAIN, address)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_payment_record_is_stored_once_per_block_and_position() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let first = NewPaymentRecord::new(engine);
    insert_payment_record(&db.worker, &first).await.unwrap();
    let seen_again = NewPaymentRecord {
        transfer_log_index: Some(first.transfer_log_index.unwrap() + 1),
        ..first.clone()
    };
    assert_eq!(
        sqlstate(insert_payment_record(&db.worker, &seen_again).await),
        UNIQUE_VIOLATION
    );
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM payment_records WHERE block_hash = $1 AND log_index = $2",
    )
    .bind(Db(first.block_hash))
    .bind(first.log_index)
    .fetch_one(&db.worker)
    .await
    .unwrap();
    assert_eq!(stored, 1);

    // The same position in a replacement block is another record.
    let replacement_block = NewPaymentRecord {
        block_hash: unique_hash(),
        ..first.clone()
    };
    insert_payment_record(&db.worker, &replacement_block)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_token_transfer_counts_for_one_payment_record_only() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let first = NewPaymentRecord {
        log_index: 0,
        transfer_log_index: Some(5),
        ..NewPaymentRecord::new(engine)
    };
    insert_payment_record(&db.worker, &first).await.unwrap();
    let same_transfer = NewPaymentRecord {
        log_index: 2,
        ..first.clone()
    };
    assert_eq!(
        sqlstate(insert_payment_record(&db.worker, &same_transfer).await),
        UNIQUE_VIOLATION
    );
    // Records with no matching transfer do not collide.
    for log_index in [10, 11] {
        let no_transfer = NewPaymentRecord {
            log_index,
            transfer_log_index: None,
            ..first.clone()
        };
        insert_payment_record(&db.worker, &no_transfer)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_payment_record_points_at_an_existing_checkout_contract() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let missing_contract = NewPaymentRecord {
        contract_id: MISSING_ID,
        ..NewPaymentRecord::new(engine)
    };
    assert_eq!(
        sqlstate(insert_payment_record(&db.worker, &missing_contract).await),
        FOREIGN_KEY_VIOLATION
    );
    insert_payment_record(&db.worker, &NewPaymentRecord::new(engine))
        .await
        .unwrap();
}

#[tokio::test]
async fn an_app_id_and_an_api_key_hash_are_stored_once() {
    let db = TestDb::new().await;
    let app = new_app_id();
    let key = unique_hash();
    insert_app(&db.worker, app, key, unique_address())
        .await
        .unwrap();
    assert_eq!(
        sqlstate(insert_app(&db.worker, app, unique_hash(), unique_address()).await),
        UNIQUE_VIOLATION
    );
    assert_eq!(
        sqlstate(insert_app(&db.worker, new_app_id(), key, unique_address()).await),
        UNIQUE_VIOLATION
    );
}

#[tokio::test]
async fn a_user_has_at_most_one_wallet_link_per_app() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await.id;
    let other_app = seed_bare_app(&db).await.id;
    let mut tx = db.http.begin(app).await.unwrap();
    insert_wallet_link(&mut *tx, app, USER, unique_address())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = db.http.begin(app).await.unwrap();
    assert_eq!(
        sqlstate(insert_wallet_link(&mut *tx, app, USER, unique_address()).await),
        UNIQUE_VIOLATION
    );
    let mut tx = db.http.begin(other_app).await.unwrap();
    insert_wallet_link(&mut *tx, other_app, USER, unique_address())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_link_page_token_is_stored_once() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await.id;
    let token_hash = unique_hash();
    let mut tx = db.http.begin(app).await.unwrap();
    insert_link_page(&mut *tx, app, USER, token_hash)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = db.http.begin(app).await.unwrap();
    assert_eq!(
        sqlstate(insert_link_page(&mut *tx, app, RECEIVING_USER, token_hash).await),
        UNIQUE_VIOLATION
    );
}

#[tokio::test]
async fn an_app_owned_row_names_an_existing_app() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let existing = seed_bare_app(&db).await;
    // The HTTP role scoped to an app that has no row, so only the foreign key can refuse.
    let missing = new_app_id();
    let mut tx = db.http.begin(missing).await.unwrap();
    assert_eq!(
        sqlstate(insert_wallet_link(&mut *tx, missing, USER, unique_address()).await),
        FOREIGN_KEY_VIOLATION
    );
    drop(tx);
    let mut tx = db.http.begin(missing).await.unwrap();
    assert_eq!(
        sqlstate(insert_link_page(&mut *tx, missing, USER, unique_hash()).await),
        FOREIGN_KEY_VIOLATION
    );
    drop(tx);
    let missing_order = NewOrder {
        app: missing,
        ..NewOrder::purchase(existing, engine)
    };
    let mut tx = db.http.begin(missing).await.unwrap();
    assert_eq!(
        sqlstate(insert_order(&mut *tx, &missing_order).await),
        FOREIGN_KEY_VIOLATION
    );
    drop(tx);
    let mut tx = db.http.begin(missing).await.unwrap();
    assert_eq!(
        sqlstate(insert_message(&mut *tx, missing, "wallet_linked", None, None).await),
        FOREIGN_KEY_VIOLATION
    );
    drop(tx);
    let mut tx = db.http.begin(existing.id).await.unwrap();
    insert_message(&mut *tx, existing.id, "wallet_linked", None, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_history_row_names_its_cause_and_takes_each_sequence_once() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let rows = seed_app(&db, engine).await;
    let record = insert_payment_record(&db.worker, &NewPaymentRecord::new(engine))
        .await
        .unwrap();
    let next = NewHistory {
        app: rows.app,
        order: rows.order,
        sequence: SEEDED_SEQUENCE + 1,
        event: "illegal",
        old_status: "unsafe",
        new_status: "unsafe",
        payment_record_id: None,
        block_number: Some(CREATED_BLOCK),
    };
    let no_cause = NewHistory {
        block_number: None,
        ..next.clone()
    };
    let missing_record = NewHistory {
        payment_record_id: Some(MISSING_ID),
        ..next.clone()
    };
    for (refused, code) in [
        (no_cause, CHECK_VIOLATION),
        (missing_record, FOREIGN_KEY_VIOLATION),
    ] {
        let mut tx = db.worker.begin().await.unwrap();
        update_order(&mut *tx, rows.order, "unsafe", Some(rows.record))
            .await
            .unwrap();
        assert_eq!(
            sqlstate(insert_history(&mut *tx, &refused).await),
            code,
            "{refused:?}"
        );
    }
    // The seeded order is still at SEEDED_SEQUENCE, whose history row exists.
    let mut tx = db.worker.begin().await.unwrap();
    let taken = NewHistory {
        sequence: SEEDED_SEQUENCE,
        payment_record_id: Some(record),
        ..next.clone()
    };
    assert_eq!(
        sqlstate(insert_history(&mut *tx, &taken).await),
        UNIQUE_VIOLATION
    );
    drop(tx);
    let mut tx = db.worker.begin().await.unwrap();
    update_order(&mut *tx, rows.order, "unsafe", Some(rows.record))
        .await
        .unwrap();
    // A payment record alone is a cause.
    insert_history(
        &mut *tx,
        &NewHistory {
            payment_record_id: Some(record),
            block_number: None,
            ..next
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn an_order_message_names_its_order_and_sequence_and_a_wallet_message_neither() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let rows = seed_app(&db, engine).await;
    let seeded = Some(SEEDED_SEQUENCE);
    let refused = [
        ("wallet_linked", Some(rows.order), None),
        ("wallet_linked", None, seeded),
        ("wallet_linked", Some(rows.order), seeded),
        ("unsafe", None, None),
        ("unsafe", Some(rows.order), None),
        ("unsafe", None, seeded),
    ];
    for (kind, order, sequence) in refused {
        assert_eq!(
            constraint(insert_message(&db.worker, rows.app, kind, order, sequence).await),
            "messages_order_check",
            "{kind} {order:?} {sequence:?}"
        );
    }
    insert_message(&db.worker, rows.app, "wallet_linked", None, None)
        .await
        .unwrap();
    let mut tx = db.worker.begin().await.unwrap();
    mark_dropped(&mut tx, rows.record, true).await;
    change_order(&mut tx, rows.order, "status_change", "waiting", None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn an_order_message_takes_each_sequence_once() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let rows = seed_app(&db, engine).await;
    assert_eq!(
        sqlstate(
            insert_message(
                &db.worker,
                rows.app,
                "unsafe",
                Some(rows.order),
                Some(SEEDED_SEQUENCE)
            )
            .await
        ),
        UNIQUE_VIOLATION
    );
}

#[tokio::test]
async fn a_message_event_id_is_stored_once() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await.id;
    let event_id = uuid::Uuid::now_v7();
    let insert = || {
        sqlx::query(
            "INSERT INTO messages (event_id, app_id, kind, body) VALUES ($1, $2, 'wallet_linked', '{}')",
        )
        .bind(event_id)
        .bind(Db(app))
        .execute(&db.worker)
    };
    insert().await.unwrap();
    assert_eq!(sqlstate(insert().await), UNIQUE_VIOLATION);
}

#[tokio::test]
async fn addresses_are_20_bytes_and_hashes_32() {
    let db = TestDb::new().await;
    for length in [Address::len_bytes() - 1, Address::len_bytes() + 1] {
        let result =
            sqlx::query("INSERT INTO tokens (chain_id, address, decimals) VALUES (1, $1, 6)")
                .bind(vec![1u8; length])
                .execute(&db.worker)
                .await;
        assert_eq!(constraint(result), "evm_address_length", "{length} bytes");
    }
    sqlx::query("INSERT INTO tokens (chain_id, address, decimals) VALUES (1, $1, 6)")
        .bind(vec![1u8; Address::len_bytes()])
        .execute(&db.worker)
        .await
        .unwrap();
    let insert_hash = |hash: Vec<u8>| {
        sqlx::query(
            "INSERT INTO block_fingerprints (chain_id, number, hash, parent_hash, block_time) \
             VALUES (1, 1, $1, $2, 0)",
        )
        .bind(hash)
        .bind(Db(unique_hash()))
        .execute(&db.worker)
    };
    for length in [B256::len_bytes() - 1, B256::len_bytes() + 1] {
        assert_eq!(
            constraint(insert_hash(vec![1u8; length]).await),
            "bytes32_length",
            "{length} bytes"
        );
    }
    insert_hash(vec![1u8; B256::len_bytes()]).await.unwrap();
}

#[tokio::test]
async fn an_order_message_names_an_existing_order() {
    let db = TestDb::new().await;
    let app = seed_bare_app(&db).await.id;
    assert_eq!(
        constraint(
            insert_message(&db.worker, app, "unsafe", Some(OrderId::new_v7()), Some(1)).await
        ),
        "messages_order_history_fkey"
    );
}
