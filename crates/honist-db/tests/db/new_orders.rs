//! A new order row, whoever inserts it, pays a token through a checkout contract in use on the
//! token's chain, and pays the receiver the app's rows name: the payout wallet for a purchase, the
//! receiving user's wallet link for a send, and never a checkout contract or a token.

use alloy_primitives::Address;
use honist_db::{AppId, Db};

use crate::support::{
    CHAIN, ContractTime, NewOrder, OTHER_CHAIN, RECEIVING_USER, TestApp, TestDb, constraint,
    insert_contract, insert_order, insert_token, seed_bare_app, seed_engine, seed_engine_on,
    set_contract_time, unique_address, wait_until_blocked,
};

async fn insert_as_http(db: &TestDb, order: &NewOrder) -> Result<(), sqlx::Error> {
    let mut tx = db.http.begin(order.app).await?;
    insert_order(&mut *tx, order).await?;
    tx.commit().await
}

async fn set_payout(db: &TestDb, app: AppId, payout: Address) {
    sqlx::query("UPDATE apps SET payout_wallet = $2 WHERE id = $1")
        .bind(Db(app))
        .bind(Db(payout))
        .execute(&db.worker)
        .await
        .unwrap();
}

async fn link_wallet(db: &TestDb, app: AppId, address: Address) {
    let mut tx = db.http.begin(app).await.unwrap();
    sqlx::query(
        "INSERT INTO wallet_links (app_id, user_id, address, proven_at) VALUES ($1, $2, $3, now()) \
         ON CONFLICT (app_id, user_id) DO UPDATE SET address = excluded.address, proven_at = now()",
    )
    .bind(Db(app))
    .bind(RECEIVING_USER)
    .bind(Db(address))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// Rule 6.
#[tokio::test]
async fn a_new_order_pays_a_token_of_its_checkout_contracts_chain() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let other_chain = seed_engine_on(&db, OTHER_CHAIN).await;
    let app = seed_bare_app(&db).await;
    let crossed = NewOrder {
        token_id: other_chain.token_id,
        ..NewOrder::purchase(app, engine)
    };
    assert_eq!(
        constraint(insert_as_http(&db, &crossed).await),
        "orders_one_chain"
    );
    insert_as_http(&db, &NewOrder::purchase(app, engine))
        .await
        .unwrap();
    insert_as_http(&db, &NewOrder::purchase(app, other_chain))
        .await
        .unwrap();
}

/// Rule 7: the checkout contract is verified and not retired.
#[tokio::test]
async fn a_new_order_names_a_checkout_contract_in_use() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let unverified = insert_contract(&db.worker, CHAIN, unique_address())
        .await
        .unwrap();
    let order = NewOrder {
        contract_id: unverified,
        ..NewOrder::purchase(app, engine)
    };
    assert_eq!(
        constraint(insert_as_http(&db, &order).await),
        "orders_contract_in_use"
    );
    insert_as_http(&db, &NewOrder::purchase(app, engine))
        .await
        .unwrap();
    set_contract_time(&db.worker, engine.contract_id, ContractTime::Retired)
        .await
        .unwrap();
    assert_eq!(
        constraint(insert_as_http(&db, &NewOrder::purchase(app, engine)).await),
        "orders_contract_in_use"
    );
}

/// Rule 7, at the same moment: an order inserted while a retire of its contract is uncommitted
/// waits for the retire, and is refused once the retire commits.
#[tokio::test]
async fn a_retire_running_at_the_same_moment_does_not_slip_past() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let mut retire = db.worker.begin().await.unwrap();
    set_contract_time(&mut *retire, engine.contract_id, ContractTime::Retired)
        .await
        .unwrap();

    let http = db.http.clone();
    let order = NewOrder::purchase(app, engine);
    let insert = tokio::spawn(async move {
        let mut tx = http.begin(order.app).await?;
        insert_order(&mut *tx, &order).await?;
        tx.commit().await
    });
    wait_until_blocked(&db, &insert).await;
    retire.commit().await.unwrap();
    assert_eq!(constraint(insert.await.unwrap()), "orders_contract_in_use");
}

/// Rule 8, for a purchase: the receiver is the app's payout wallet when the order is inserted.
#[tokio::test]
async fn a_purchase_pays_the_apps_current_payout_wallet() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let elsewhere = NewOrder {
        receiver: unique_address(),
        ..NewOrder::purchase(app, engine)
    };
    assert_eq!(
        constraint(insert_as_http(&db, &elsewhere).await),
        "orders_current_receiver"
    );
    insert_as_http(&db, &NewOrder::purchase(app, engine))
        .await
        .unwrap();

    let new_payout = unique_address();
    set_payout(&db, app.id, new_payout).await;
    assert_eq!(
        constraint(insert_as_http(&db, &NewOrder::purchase(app, engine)).await),
        "orders_current_receiver"
    );
    let moved = TestApp {
        payout: new_payout,
        ..app
    };
    insert_as_http(&db, &NewOrder::purchase(moved, engine))
        .await
        .unwrap();
}

/// Rule 8, for a send: the receiver is the receiving user's wallet link when the order is
/// inserted, so a send to a user without a link is refused.
#[tokio::test]
async fn a_send_pays_the_receiving_users_current_wallet_link() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let first = unique_address();
    assert_eq!(
        constraint(insert_as_http(&db, &NewOrder::send(app, engine, first)).await),
        "orders_current_receiver"
    );
    link_wallet(&db, app.id, first).await;
    insert_as_http(&db, &NewOrder::send(app, engine, first))
        .await
        .unwrap();
    assert_eq!(
        constraint(insert_as_http(&db, &NewOrder::send(app, engine, app.payout)).await),
        "orders_current_receiver"
    );

    let relinked = unique_address();
    link_wallet(&db, app.id, relinked).await;
    assert_eq!(
        constraint(insert_as_http(&db, &NewOrder::send(app, engine, first)).await),
        "orders_current_receiver"
    );
    insert_as_http(&db, &NewOrder::send(app, engine, relinked))
        .await
        .unwrap();

    // Another user's link of the same app does not count.
    let unlinked_user = NewOrder {
        receiving_user_id: Some("user-without-link"),
        ..NewOrder::send(app, engine, relinked)
    };
    assert_eq!(
        constraint(insert_as_http(&db, &unlinked_user).await),
        "orders_current_receiver"
    );

    // Another app's link for the same user id does not count.
    let other = seed_bare_app(&db).await;
    assert_eq!(
        constraint(insert_as_http(&db, &NewOrder::send(other, engine, relinked)).await),
        "orders_current_receiver"
    );
}

/// Rule 9: a receiver that is the address of a checkout contract row or of a token row, of any
/// chain, is refused, even when it is the app's payout wallet or the user's wallet link.
#[tokio::test]
async fn a_new_order_pays_no_checkout_contract_and_no_token() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let contract = unique_address();
    insert_contract(&db.worker, OTHER_CHAIN, contract)
        .await
        .unwrap();
    let token = unique_address();
    insert_token(&db.worker, OTHER_CHAIN, token).await.unwrap();

    for engine_address in [contract, token, engine.contract, engine.token] {
        set_payout(&db, app.id, engine_address).await;
        let purchase = NewOrder::purchase(
            TestApp {
                payout: engine_address,
                ..app
            },
            engine,
        );
        assert_eq!(
            constraint(insert_as_http(&db, &purchase).await),
            "orders_receiver_is_wallet",
            "{engine_address}"
        );
        link_wallet(&db, app.id, engine_address).await;
        assert_eq!(
            constraint(insert_as_http(&db, &NewOrder::send(app, engine, engine_address)).await),
            "orders_receiver_is_wallet",
            "{engine_address}"
        );
    }

    set_payout(&db, app.id, app.payout).await;
    insert_as_http(&db, &NewOrder::purchase(app, engine))
        .await
        .unwrap();
    let wallet = unique_address();
    let mut tx = db.http.begin(app.id).await.unwrap();
    sqlx::query("UPDATE wallet_links SET address = $2 WHERE app_id = $1")
        .bind(Db(app.id))
        .bind(Db(wallet))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    insert_as_http(&db, &NewOrder::send(app, engine, wallet))
        .await
        .unwrap();
}

/// Rule 7 across transactions: a retire that commits after the order's transaction began, and
/// before the order is inserted, refuses the order. The check reads whether the contract is
/// retired, not when.
#[tokio::test]
async fn a_retire_committed_after_the_order_transaction_began_refuses_the_order() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let mut tx = db.http.begin(app.id).await.unwrap();
    let began: String = sqlx::query_scalar("SELECT now()::text")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    set_contract_time(&db.worker, engine.contract_id, ContractTime::Retired)
        .await
        .unwrap();
    let retired_later: bool = sqlx::query_scalar(
        "SELECT retired_at > $1::timestamptz FROM checkout_contracts WHERE id = $2",
    )
    .bind(&began)
    .bind(engine.contract_id)
    .fetch_one(&db.worker)
    .await
    .unwrap();
    assert!(retired_later);
    assert_eq!(
        constraint(insert_order(&mut *tx, &NewOrder::purchase(app, engine)).await),
        "orders_contract_in_use"
    );
}

/// Whether `order` is stored, and the receiver it pays.
async fn stored_receiver(db: &TestDb, order: &NewOrder) -> Option<Address> {
    sqlx::query_scalar::<_, Db<Address>>("SELECT receiver FROM orders WHERE id = $1")
        .bind(Db(order.id))
        .fetch_optional(&db.worker)
        .await
        .unwrap()
        .map(|receiver| receiver.0)
}

/// Rule 7, the order first: an uncommitted order holds its checkout contract row, so a retire
/// waits for the order to commit, and then commits too.
#[tokio::test]
async fn a_retire_waits_for_an_uncommitted_order() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let order = NewOrder::purchase(app, engine);
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_order(&mut *tx, &order).await.unwrap();
    let worker = db.worker.clone();
    let retire = tokio::spawn(async move {
        set_contract_time(&worker, engine.contract_id, ContractTime::Retired).await
    });
    wait_until_blocked(&db, &retire).await;
    assert!(!retire.is_finished(), "the retire did not wait");
    tx.commit().await.unwrap();
    retire.await.unwrap().unwrap();
    assert_eq!(stored_receiver(&db, &order).await, Some(app.payout));
}

/// Sets the payout wallet of `app` and commits, as an operator command does.
async fn change_payout(
    worker: sqlx::PgPool,
    app: AppId,
    payout: Address,
) -> Result<(), sqlx::Error> {
    let mut tx = worker.begin().await?;
    sqlx::query("UPDATE apps SET payout_wallet = $2 WHERE id = $1")
        .bind(Db(app))
        .bind(Db(payout))
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Rule 8 at the same moment, for a purchase. A new order holds its app row until it commits, so a
/// payout wallet change waits for an uncommitted order, and the order keeps the wallet it was
/// checked against. An order inserted while a change is uncommitted waits, and is then checked
/// against the new wallet.
#[tokio::test]
async fn a_payout_wallet_change_at_the_same_moment_does_not_slip_past() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;

    let first = NewOrder::purchase(app, engine);
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_order(&mut *tx, &first).await.unwrap();
    let new_payout = unique_address();
    let change = tokio::spawn(change_payout(db.worker.clone(), app.id, new_payout));
    wait_until_blocked(&db, &change).await;
    assert!(!change.is_finished(), "the change did not wait");
    tx.commit().await.unwrap();
    change.await.unwrap().unwrap();
    assert_eq!(stored_receiver(&db, &first).await, Some(app.payout));

    let mut change = db.worker.begin().await.unwrap();
    sqlx::query("UPDATE apps SET payout_wallet = $2 WHERE id = $1")
        .bind(Db(app.id))
        .bind(Db(unique_address()))
        .execute(&mut *change)
        .await
        .unwrap();
    let second = NewOrder::purchase(
        TestApp {
            payout: new_payout,
            ..app
        },
        engine,
    );
    let http = db.http.clone();
    let order = second.clone();
    let insert = tokio::spawn(async move {
        let mut tx = http.begin(order.app).await?;
        insert_order(&mut *tx, &order).await?;
        tx.commit().await
    });
    wait_until_blocked(&db, &insert).await;
    change.commit().await.unwrap();
    assert_eq!(constraint(insert.await.unwrap()), "orders_current_receiver");
    assert_eq!(stored_receiver(&db, &second).await, None);
}

/// Rule 8 at the same moment, for a send. A new send holds the receiving user's wallet link until
/// it commits, so a relink waits for an uncommitted send, and the send keeps the link it was
/// checked against. A send inserted while a relink is uncommitted waits, and is then checked
/// against the new link.
#[tokio::test]
async fn a_relink_at_the_same_moment_does_not_slip_past() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let linked = unique_address();
    link_wallet(&db, app.id, linked).await;
    let relink = |address: Address| {
        let http = db.http.clone();
        async move {
            let mut tx = http.begin(app.id).await?;
            sqlx::query(
                "UPDATE wallet_links SET address = $2, proven_at = now() WHERE user_id = $1",
            )
            .bind(RECEIVING_USER)
            .bind(Db(address))
            .execute(&mut *tx)
            .await?;
            tx.commit().await
        }
    };

    let first = NewOrder::send(app, engine, linked);
    let mut tx = db.http.begin(app.id).await.unwrap();
    insert_order(&mut *tx, &first).await.unwrap();
    let relinked = unique_address();
    let change = tokio::spawn(relink(relinked));
    wait_until_blocked(&db, &change).await;
    assert!(!change.is_finished(), "the relink did not wait");
    tx.commit().await.unwrap();
    change.await.unwrap().unwrap();
    assert_eq!(stored_receiver(&db, &first).await, Some(linked));

    let mut change = db.http.begin(app.id).await.unwrap();
    sqlx::query("UPDATE wallet_links SET address = $2, proven_at = now() WHERE user_id = $1")
        .bind(RECEIVING_USER)
        .bind(Db(unique_address()))
        .execute(&mut *change)
        .await
        .unwrap();
    let second = NewOrder::send(app, engine, relinked);
    let http = db.http.clone();
    let order = second.clone();
    let insert = tokio::spawn(async move {
        let mut tx = http.begin(order.app).await?;
        insert_order(&mut *tx, &order).await?;
        tx.commit().await
    });
    wait_until_blocked(&db, &insert).await;
    change.commit().await.unwrap();
    assert_eq!(constraint(insert.await.unwrap()), "orders_current_receiver");
    assert_eq!(stored_receiver(&db, &second).await, None);
}

/// Inserts `order` as `honist_http` and commits it, in a task of its own.
fn insert_in_a_task(
    db: &TestDb,
    order: &NewOrder,
) -> tokio::task::JoinHandle<Result<(), sqlx::Error>> {
    let http = db.http.clone();
    let order = order.clone();
    tokio::spawn(async move {
        let mut tx = http.begin(order.app).await?;
        insert_order(&mut *tx, &order).await?;
        tx.commit().await
    })
}

/// Inserts `first` and holds its transaction open while `second` is inserted and committed, and
/// fails when `second` waits for a lock `first` holds. Both are then stored.
async fn insert_while_another_is_open(db: &TestDb, first: &NewOrder, second: &NewOrder) {
    let mut open = db.http.begin(first.app).await.unwrap();
    insert_order(&mut *open, first).await.unwrap();
    let insert = insert_in_a_task(db, second);
    wait_until_blocked(db, &insert).await;
    assert!(
        insert.is_finished(),
        "the second order waited for the uncommitted first"
    );
    insert.await.unwrap().unwrap();
    open.commit().await.unwrap();
    assert_eq!(stored_receiver(db, first).await, Some(first.receiver));
    assert_eq!(stored_receiver(db, second).await, Some(second.receiver));
}

/// Rule 8 locks the receiving user's wallet link row in share mode, so a send inserted while
/// another send to the same user is uncommitted does not wait for it.
#[tokio::test]
async fn sends_to_one_user_do_not_wait_for_each_other() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let linked = unique_address();
    link_wallet(&db, app.id, linked).await;
    insert_while_another_is_open(
        &db,
        &NewOrder::send(app, engine, linked),
        &NewOrder::send(app, engine, linked),
    )
    .await;
}

/// Rule 8 locks the app row in share mode, so a purchase inserted while another purchase of the
/// same app is uncommitted does not wait for it.
#[tokio::test]
async fn purchases_of_one_app_do_not_wait_for_each_other() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    insert_while_another_is_open(
        &db,
        &NewOrder::purchase(app, engine),
        &NewOrder::purchase(app, engine),
    )
    .await;
}

/// Rule 7 locks the checkout contract row in share mode, so an order inserted while another app's
/// order through the same contract is uncommitted does not wait for it.
#[tokio::test]
async fn orders_through_one_checkout_contract_do_not_wait_for_each_other() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let app = seed_bare_app(&db).await;
    let other = seed_bare_app(&db).await;
    insert_while_another_is_open(
        &db,
        &NewOrder::purchase(app, engine),
        &NewOrder::purchase(other, engine),
    )
    .await;
}
