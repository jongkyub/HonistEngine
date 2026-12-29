//! Checkout contract rows and token rows that change while a poll runs. A poll names the rows it
//! read at its start in the log request of each block, and each block's transaction reads the rows
//! again before it stores anything. A row added in between makes that transaction store nothing,
//! the poll ends without an alert and leaves `Polled::Behind`, and the next poll reads the blocks
//! again with the new row, through a reorg recovery too. A row verified or retired in between is
//! the same row and stops nothing.
//!
//! Each test holds the poll at a provider call after its read of the rows, at a gate of the test
//! proxies, changes the rows while the call is held, and then opens the gate. The payment's block
//! is mined before the poll, through a contract or in a token that has no row yet, and the order
//! is created while the poll is held. In production the row comes first: it is added after the
//! poll's read of the rows, and the payment is mined before the poll's read of the heads, which
//! sets the blocks the poll reads. The reader sees the same rows and the same blocks either way.

use alloy_primitives::Address;
use honist_chain::{ChainReader, Polled};
use honist_checkout::{OrderTerms, TokenAddress};
use honist_db::AppId;
use serde_json::json;

use crate::support::alerts::Alerts;
use crate::support::anvil::FAR_FINALIZED;
use crate::support::checkout::{Checkout, Fake, Run, order_paid, paying_transfer};
use crate::support::orders::Order;
use crate::support::proxy::is_header;
use crate::support::{CHAIN, TestChain, TestDb, poll_held, poll_until_idle};

/// The address of a checkout contract row no contract has, which a test deletes.
const SPARE_ADDRESS: Address = Address::repeat_byte(0x5a);

/// A chain with the real checkout contract and its token, a second token, and the fake checkout
/// contract. The database holds an unverified row of the real contract, a row of its token, and an
/// app, and the reader has stored every block. The second token and the fake have no row.
struct Setup {
    db: TestDb,
    chain: TestChain,
    checkout: Checkout,
    fake: Fake,
    other_token: Address,
    checkout_row: i64,
    app: AppId,
    reader: ChainReader,
}

impl Setup {
    async fn open() -> Self {
        let db = TestDb::new().await;
        let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
        let checkout = Checkout::deploy(&chain.anvil, CHAIN).await;
        let other_token = checkout.other_token(&chain.anvil).await;
        let fake = Fake::deploy(&chain.anvil, &checkout, &[checkout.token, other_token]).await;
        let checkout_row = db
            .add_contract(CHAIN, checkout.address, checkout.deployed)
            .await;
        db.add_token(CHAIN, checkout.token).await;
        let app = db.add_app(checkout.receiver).await;
        let mut reader = db.start_reader(&chain).await.expect("start");
        poll_until_idle(&mut reader).await;
        Self {
            db,
            chain,
            checkout,
            fake,
            other_token,
            checkout_row,
            app,
            reader,
        }
    }
}

/// Pays `terms` through the fake from the payer, in a new block: the `OrderPaid` log, then the
/// transfer that pays it.
async fn pay(chain: &TestChain, checkout: &Checkout, fake: &Fake, terms: &OrderTerms) -> Run {
    fake.run(
        &chain.anvil,
        vec![
            order_paid(terms, checkout.payer),
            paying_transfer(terms, checkout.payer),
        ],
    )
    .await
}

/// Checks that every block up to the head is stored, the block of `paid` with its one payment
/// record, which holds its transfer and pays `order`, and that the order has one message, `unsafe`.
async fn assert_unsafe(db: &TestDb, chain: &TestChain, order: &Order, paid: Run) {
    let stored = db.stored(CHAIN).await;
    assert_eq!(stored, chain.blocks(stored[0].number).await);
    let records = db.records(CHAIN).await;
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(
        (
            record.block_number,
            record.transaction,
            record.dropped,
            record.applied
        ),
        (paid.block, paid.transaction, false, true)
    );
    assert!(record.transfer.is_some(), "{record:?}");
    let state = db.order(order.id).await;
    assert_eq!(
        (state.status.as_str(), state.payment_record_id),
        ("unsafe", Some(record.id))
    );
    let kinds: Vec<String> = db
        .messages(order.id)
        .await
        .into_iter()
        .map(|message| message.kind)
        .collect();
    assert_eq!(kinds, vec!["unsafe"]);
}

#[tokio::test]
async fn a_contract_row_added_during_a_poll_stops_the_store_and_the_next_poll_pays() {
    let (alerts, _guard) = Alerts::catch();
    let Setup {
        db,
        chain,
        checkout,
        fake,
        app,
        mut reader,
        ..
    } = Setup::open().await;
    let terms = checkout.terms(&chain.anvil).await;
    let paid = pay(&chain, &checkout, &fake, &terms).await;
    let stored = db.stored(CHAIN).await;

    let gate = chain.hold(move |method, params| is_header(method, params, paid.block));
    let (polled, order) = poll_held(&mut reader, &gate, async {
        let row = db.add_contract(CHAIN, fake.address, fake.deployed).await;
        db.verify(row).await;
        db.create_order(app, row, &fake.deployment(CHAIN), &terms)
            .await
    })
    .await;
    assert_eq!(polled, Polled::Behind);
    assert_eq!(db.stored(CHAIN).await, stored);
    assert_eq!(db.records(CHAIN).await, vec![]);
    assert_eq!(alerts.take(), vec![]);

    poll_until_idle(&mut reader).await;
    assert_unsafe(&db, &chain, &order, paid).await;
    assert_eq!(alerts.take(), vec![]);
}

/// The stored tip is replaced, and the block after it holds the payment. The poll recovers from
/// the reorg and is held at the recovery's read of the finalized block.
#[tokio::test]
async fn a_contract_row_added_during_a_recovery_stops_the_store_and_the_next_poll_pays() {
    let (alerts, _guard) = Alerts::catch();
    let Setup {
        db,
        chain,
        checkout,
        fake,
        app,
        mut reader,
        ..
    } = Setup::open().await;
    let stored = db.stored(CHAIN).await;
    chain.anvil.reorg(1).await;
    let terms = checkout.terms(&chain.anvil).await;
    let paid = pay(&chain, &checkout, &fake, &terms).await;

    let gate = chain
        .hold(|method, params| method == "eth_getBlockByNumber" && params[0] == json!("finalized"));
    let (polled, order) = poll_held(&mut reader, &gate, async {
        let row = db.add_contract(CHAIN, fake.address, fake.deployed).await;
        db.verify(row).await;
        db.create_order(app, row, &fake.deployment(CHAIN), &terms)
            .await
    })
    .await;
    assert_eq!(polled, Polled::Behind);
    assert_eq!(db.stored(CHAIN).await, stored);
    assert_eq!(db.records(CHAIN).await, vec![]);
    assert_eq!(alerts.take(), vec![]);

    poll_until_idle(&mut reader).await;
    assert_unsafe(&db, &chain, &order, paid).await;
    assert_eq!(alerts.take(), vec![]);
}

/// The order pays a token whose row is added while the poll is held. A log request without the
/// token leaves the transfer out, and the payment would count as held.
#[tokio::test]
async fn a_token_row_added_during_a_poll_stops_its_store_and_the_next_poll_finds_the_transfer() {
    let (alerts, _guard) = Alerts::catch();
    let Setup {
        db,
        chain,
        checkout,
        fake,
        other_token,
        app,
        mut reader,
        ..
    } = Setup::open().await;
    let fake_row = db.add_contract(CHAIN, fake.address, fake.deployed).await;
    db.verify(fake_row).await;
    let terms = OrderTerms {
        token: TokenAddress::new(other_token).expect("token"),
        ..checkout.terms(&chain.anvil).await
    };
    let paid = pay(&chain, &checkout, &fake, &terms).await;
    let stored = db.stored(CHAIN).await;

    let gate = chain.hold(move |method, params| is_header(method, params, paid.block));
    let (polled, order) = poll_held(&mut reader, &gate, async {
        db.add_token(CHAIN, other_token).await;
        db.create_order(app, fake_row, &fake.deployment(CHAIN), &terms)
            .await
    })
    .await;
    assert_eq!(polled, Polled::Behind);
    assert_eq!(db.stored(CHAIN).await, stored);
    assert_eq!(db.records(CHAIN).await, vec![]);
    assert_eq!(alerts.take(), vec![]);

    poll_until_idle(&mut reader).await;
    assert_unsafe(&db, &chain, &order, paid).await;
    assert_eq!(alerts.take(), vec![]);
}

/// A row is deleted and another added while the poll is held, so the number of rows stays the
/// same. Only a superuser can delete a checkout contract row: the engine's roles only add rows.
#[tokio::test]
async fn a_checkout_contract_row_that_takes_the_place_of_another_during_a_poll_stops_its_store() {
    let (alerts, _guard) = Alerts::catch();
    let Setup {
        db,
        chain,
        checkout,
        fake,
        app,
        mut reader,
        ..
    } = Setup::open().await;
    let spare = db
        .add_contract(CHAIN, SPARE_ADDRESS, checkout.deployed)
        .await;
    let terms = checkout.terms(&chain.anvil).await;
    let paid = pay(&chain, &checkout, &fake, &terms).await;
    let stored = db.stored(CHAIN).await;

    let gate = chain.hold(move |method, params| is_header(method, params, paid.block));
    let (polled, order) = poll_held(&mut reader, &gate, async {
        sqlx::query("DELETE FROM checkout_contracts WHERE id = $1")
            .bind(spare)
            .execute(&db.superuser)
            .await
            .expect("delete the spare row");
        let row = db.add_contract(CHAIN, fake.address, fake.deployed).await;
        db.verify(row).await;
        db.create_order(app, row, &fake.deployment(CHAIN), &terms)
            .await
    })
    .await;
    assert_eq!(polled, Polled::Behind);
    assert_eq!(db.stored(CHAIN).await, stored);
    assert_eq!(db.records(CHAIN).await, vec![]);
    assert_eq!(alerts.take(), vec![]);

    poll_until_idle(&mut reader).await;
    assert_unsafe(&db, &chain, &order, paid).await;
    assert_eq!(alerts.take(), vec![]);
}

/// The operator rotates while the poll is held: in one transaction it verifies the fake's row and
/// retires the real contract's row, and then the order is created for the fake. Both rows were in
/// the poll's log request, so the poll stores the payment and pays the order.
#[tokio::test]
async fn a_row_verified_or_retired_during_a_poll_does_not_stop_its_store() {
    let (alerts, _guard) = Alerts::catch();
    let Setup {
        db,
        chain,
        checkout,
        fake,
        checkout_row,
        app,
        mut reader,
        ..
    } = Setup::open().await;
    db.verify(checkout_row).await;
    let fake_row = db.add_contract(CHAIN, fake.address, fake.deployed).await;
    let terms = checkout.terms(&chain.anvil).await;
    let paid = pay(&chain, &checkout, &fake, &terms).await;

    let gate = chain.hold(move |method, params| is_header(method, params, paid.block));
    let (polled, order) = poll_held(&mut reader, &gate, async {
        let mut tx = db.superuser.begin().await.expect("begin");
        sqlx::query("UPDATE checkout_contracts SET verified_at = now() WHERE id = $1")
            .bind(fake_row)
            .execute(&mut *tx)
            .await
            .expect("verify");
        sqlx::query("UPDATE checkout_contracts SET retired_at = now() WHERE id = $1")
            .bind(checkout_row)
            .execute(&mut *tx)
            .await
            .expect("retire");
        tx.commit().await.expect("commit");
        db.create_order(app, fake_row, &fake.deployment(CHAIN), &terms)
            .await
    })
    .await;
    assert_eq!(polled, Polled::Idle);
    assert_unsafe(&db, &chain, &order, paid).await;
    assert_eq!(alerts.take(), vec![]);
}
