//! A check's decision never depends on an object a run-time role made. Postgres lets a role make
//! a temporary table when it holds TEMPORARY on the database, and a search_path that does not end
//! in pg_temp searches temporary tables first. A role that holds CREATE on the database can make a
//! schema named after itself, which the default search_path ("$user", public) searches before
//! public. The schema gives a run-time role neither privilege, so each test here grants one, as an
//! operator might by mistake, makes a table that hides a real one, and shows that each check still
//! reads the real table.

use alloy_primitives::Address;
use honist_db::{Db, HTTP_ROLE, WORKER_ROLE};
use sqlx::{AssertSqlSafe, PgConnection};

use crate::support::{
    CREATED_BLOCK, NewHistory, NewOrder, NewPaymentRecord, OTHER_CHAIN, RECEIVING_USER, TestApp,
    TestDb, change_order, constraint, create_order, insert_fingerprint, insert_history,
    insert_order, insert_payment_record, insert_wallet_link, mark_dropped, seed_app, seed_bare_app,
    seed_engine, seed_engine_on, unique_address, unique_hash, update_order,
};

/// Grants `privilege` on the test's database to `role`.
async fn grant(db: &TestDb, privilege: &str, role: &str) {
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&db.superuser)
        .await
        .unwrap();
    sqlx::query(AssertSqlSafe(format!(
        "GRANT {privilege} ON DATABASE {name} TO {role}"
    )))
    .execute(&db.superuser)
    .await
    .unwrap();
}

/// Runs statements that make the hiding tables, as the role of `conn`.
async fn hide(conn: &mut PgConnection, sql: &'static str) {
    sqlx::raw_sql(sql).execute(conn).await.unwrap();
}

/// The worker's checks, each with a temporary table that would let the refused row through.
#[tokio::test]
async fn a_temporary_table_of_the_worker_changes_no_check() {
    let db = TestDb::new().await;
    grant(&db, "TEMPORARY", WORKER_ROLE).await;
    let engine = seed_engine(&db).await;
    let paid = seed_app(&db, engine).await;
    let app = seed_bare_app(&db).await;
    let waiting = NewOrder::purchase(app, engine);
    create_order(&db, &waiting).await;
    let mut tx = db.worker.begin().await.unwrap();
    let dropped = insert_payment_record(&mut *tx, &NewPaymentRecord::paying(&waiting, engine))
        .await
        .unwrap();
    mark_dropped(&mut tx, dropped, true).await;
    let held = NewPaymentRecord {
        transfer_log_index: None,
        ..NewPaymentRecord::paying(&waiting, engine)
    };
    let held = insert_payment_record(&mut *tx, &held).await.unwrap();
    tx.commit().await.unwrap();
    let every_record_live = "CREATE TEMP TABLE payment_records AS SELECT * FROM public.payment_records; \
         UPDATE pg_temp.payment_records SET dropped_at = NULL, transfer_log_index = 1";

    // An order starts pointing only at a live record with its transfer.
    for (record, refused_by) in [
        (dropped, "orders_record_live"),
        (held, "orders_record_has_transfer"),
    ] {
        let mut tx = db.worker.begin().await.unwrap();
        hide(&mut tx, every_record_live).await;
        assert_eq!(
            constraint(update_order(&mut *tx, waiting.id, "unsafe", Some(record)).await),
            refused_by
        );
    }

    // A waiting order expires only while no live record carries its terms.
    let mut tx = db.worker.begin().await.unwrap();
    hide(
        &mut tx,
        "CREATE TEMP TABLE payment_records (LIKE public.payment_records)",
    )
    .await;
    assert_eq!(
        constraint(update_order(&mut *tx, waiting.id, "expired", None).await),
        "orders_expired_no_live_record"
    );
    drop(tx);

    // An `unsafe` order goes back to waiting only from a dropped record.
    let mut tx = db.worker.begin().await.unwrap();
    hide(
        &mut tx,
        "CREATE TEMP TABLE payment_records AS SELECT * FROM public.payment_records; \
         UPDATE pg_temp.payment_records SET dropped_at = now()",
    )
    .await;
    change_order(&mut tx, paid.order, "status_change", "waiting", None)
        .await
        .unwrap();
    assert_eq!(
        constraint(tx.commit().await),
        "orders_reversed_record_dropped"
    );

    // No `unsafe` order points at a dropped record at commit.
    let mut tx = db.worker.begin().await.unwrap();
    hide(&mut tx, "CREATE TEMP TABLE orders (LIKE public.orders)").await;
    mark_dropped(&mut tx, paid.record, true).await;
    assert_eq!(constraint(tx.commit().await), "orders_unsafe_record_live");

    // Every update has its history row at commit.
    let other = NewOrder::purchase(app, engine);
    create_order(&db, &other).await;
    let mut tx = db.worker.begin().await.unwrap();
    hide(
        &mut tx,
        "CREATE TEMP TABLE order_history AS SELECT id AS order_id, sequence + 1 AS sequence, \
             status AS old_status, 'expired'::order_status AS new_status FROM public.orders",
    )
    .await;
    update_order(&mut *tx, other.id, "expired", None)
        .await
        .unwrap();
    assert_eq!(constraint(tx.commit().await), "orders_update_has_history");

    // Every history row that calls for a message has it at commit.
    let expired = NewHistory {
        app: app.id,
        order: other.id,
        sequence: 1,
        event: "status_change",
        old_status: "waiting",
        new_status: "expired",
        payment_record_id: None,
        block_number: Some(CREATED_BLOCK),
    };
    let mut tx = db.worker.begin().await.unwrap();
    hide(
        &mut tx,
        "CREATE TEMP TABLE messages AS SELECT id AS order_id, sequence + 1 AS sequence \
         FROM public.orders",
    )
    .await;
    update_order(&mut *tx, other.id, "expired", None)
        .await
        .unwrap();
    insert_history(&mut *tx, &expired).await.unwrap();
    assert_eq!(constraint(tx.commit().await), "order_history_has_message");

    // A history row carries its order's current sequence.
    let mut tx = db.worker.begin().await.unwrap();
    update_order(&mut *tx, other.id, "expired", None)
        .await
        .unwrap();
    hide(
        &mut tx,
        "CREATE TEMP TABLE orders AS SELECT id, app_id, sequence + 1 AS sequence, status \
         FROM public.orders",
    )
    .await;
    let skipped = NewHistory {
        sequence: 2,
        ..expired.clone()
    };
    assert_eq!(
        constraint(insert_history(&mut *tx, &skipped).await),
        "order_history_current_sequence"
    );
    drop(tx);

    // A new fingerprint extends the stored chain by one block, and a delete leaves no hole.
    let first = unique_hash();
    let second = unique_hash();
    insert_fingerprint(&db.worker, OTHER_CHAIN, 1, first, unique_hash())
        .await
        .unwrap();
    insert_fingerprint(&db.worker, OTHER_CHAIN, 2, second, first)
        .await
        .unwrap();
    insert_fingerprint(&db.worker, OTHER_CHAIN, 3, unique_hash(), second)
        .await
        .unwrap();
    let no_fingerprints = "CREATE TEMP TABLE block_fingerprints (LIKE public.block_fingerprints)";
    let mut tx = db.worker.begin().await.unwrap();
    hide(&mut tx, no_fingerprints).await;
    // The statement names the real table, which the hiding table would hide from it too.
    let skipping = sqlx::query(
        "INSERT INTO public.block_fingerprints (chain_id, number, hash, parent_hash, block_time) \
         VALUES ($1, 5, $2, $3, 0)",
    )
    .bind(Db(OTHER_CHAIN))
    .bind(Db(unique_hash()))
    .bind(Db(unique_hash()))
    .execute(&mut *tx)
    .await;
    assert_eq!(constraint(skipping), "block_fingerprints_next_number");
    drop(tx);
    let mut tx = db.worker.begin().await.unwrap();
    hide(&mut tx, no_fingerprints).await;
    sqlx::query("DELETE FROM public.block_fingerprints WHERE chain_id = $1 AND number = 2")
        .bind(Db(OTHER_CHAIN))
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(constraint(tx.commit().await), "block_fingerprints_no_gap");
}

/// A schema named after the worker, which the default search_path searches first.
#[tokio::test]
async fn a_schema_named_after_the_worker_changes_no_check() {
    let db = TestDb::new().await;
    grant(&db, "CREATE", WORKER_ROLE).await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let waiting = NewOrder::purchase(app, engine);
    create_order(&db, &waiting).await;
    insert_payment_record(&db.worker, &NewPaymentRecord::paying(&waiting, engine))
        .await
        .unwrap();
    let mut tx = db.worker.begin().await.unwrap();
    hide(
        &mut tx,
        "CREATE SCHEMA honist_worker; \
         CREATE TABLE honist_worker.payment_records (LIKE public.payment_records)",
    )
    .await;
    assert_eq!(
        constraint(update_order(&mut *tx, waiting.id, "expired", None).await),
        "orders_expired_no_live_record"
    );
}

/// Inserts `order` as the HTTP role, in a transaction of its app, after `sql` makes the hiding
/// tables and `change`, a statement with one parameter, writes `value` into them. Returns the
/// constraint that refused the order.
async fn refused_with(
    db: &TestDb,
    order: &NewOrder,
    sql: &'static str,
    change: Option<(&'static str, Address)>,
) -> String {
    let mut tx = db.http.begin(order.app).await.unwrap();
    hide(&mut tx, sql).await;
    if let Some((statement, value)) = change {
        sqlx::query(statement)
            .bind(Db(value))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    constraint(insert_order(&mut *tx, order).await)
}

/// Sets the payout wallet of `app`, as an operator command does.
async fn set_payout(db: &TestDb, app: &TestApp, payout: Address) {
    sqlx::query("UPDATE apps SET payout_wallet = $2 WHERE id = $1")
        .bind(Db(app.id))
        .bind(Db(payout))
        .execute(&db.worker)
        .await
        .unwrap();
}

/// The checks of a new order, each with a temporary table of the HTTP role that would let the
/// refused order through.
#[tokio::test]
async fn a_temporary_table_of_the_http_role_changes_no_check() {
    let db = TestDb::new().await;
    grant(&db, "TEMPORARY", HTTP_ROLE).await;
    let engine = seed_engine(&db).await;
    let other_chain = seed_engine_on(&db, OTHER_CHAIN).await;
    let app = seed_bare_app(&db).await;
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_wallet_link(&mut *tx, app.id, RECEIVING_USER, unique_address())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let elsewhere = unique_address();

    // A token of the checkout contract's chain.
    let crossed = NewOrder {
        token_id: other_chain.token_id,
        ..NewOrder::purchase(app, engine)
    };
    assert_eq!(
        refused_with(
            &db,
            &crossed,
            "CREATE TEMP TABLE tokens AS SELECT id, NULL::bigint AS chain_id, address \
             FROM public.tokens",
            None,
        )
        .await,
        "orders_one_chain"
    );

    // The app's current payout wallet, and the receiving user's current wallet link.
    let purchase = NewOrder {
        receiver: elsewhere,
        ..NewOrder::purchase(app, engine)
    };
    assert_eq!(
        refused_with(
            &db,
            &purchase,
            "CREATE TEMP TABLE apps AS SELECT id, payout_wallet FROM public.apps",
            Some(("UPDATE pg_temp.apps SET payout_wallet = $1", elsewhere)),
        )
        .await,
        "orders_current_receiver"
    );
    assert_eq!(
        refused_with(
            &db,
            &NewOrder::send(app, engine, elsewhere),
            "CREATE TEMP TABLE wallet_links AS SELECT app_id, user_id, address \
             FROM public.wallet_links",
            Some(("UPDATE pg_temp.wallet_links SET address = $1", elsewhere)),
        )
        .await,
        "orders_current_receiver"
    );

    // No checkout contract and no token, with the app's payout wallet set to each.
    for (engine_address, sql, change) in [
        (
            engine.contract,
            "CREATE TEMP TABLE checkout_contracts (LIKE public.checkout_contracts)",
            None,
        ),
        (
            engine.token,
            "CREATE TEMP TABLE tokens AS SELECT id, chain_id, address FROM public.tokens",
            Some(("UPDATE pg_temp.tokens SET address = $1", elsewhere)),
        ),
    ] {
        set_payout(&db, &app, engine_address).await;
        let purchase = NewOrder::purchase(
            TestApp {
                payout: engine_address,
                ..app
            },
            engine,
        );
        assert_eq!(
            refused_with(&db, &purchase, sql, change).await,
            "orders_receiver_is_wallet",
            "{engine_address}"
        );
    }
    set_payout(&db, &app, app.payout).await;
    create_order(&db, &NewOrder::purchase(app, engine)).await;
}

/// A schema named after the HTTP role, which the default search_path searches first.
#[tokio::test]
async fn a_schema_named_after_the_http_role_changes_no_check() {
    let db = TestDb::new().await;
    grant(&db, "CREATE", HTTP_ROLE).await;
    let engine = seed_engine(&db).await;
    let other_chain = seed_engine_on(&db, OTHER_CHAIN).await;
    let app = seed_bare_app(&db).await;
    let crossed = NewOrder {
        token_id: other_chain.token_id,
        ..NewOrder::purchase(app, engine)
    };
    assert_eq!(
        refused_with(
            &db,
            &crossed,
            "CREATE SCHEMA honist_http; \
             CREATE TABLE honist_http.tokens AS SELECT id, NULL::bigint AS chain_id, address \
             FROM public.tokens",
            None,
        )
        .await,
        "orders_one_chain"
    );
}
