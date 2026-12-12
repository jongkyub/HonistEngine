//! The reader reads the logs of every checkout contract row of the chain, retired or not, and of
//! no checkout contract row of another chain: a log of a retired row is part of the block facts
//! the providers must agree on, and a log of an address that is no row of the chain is not. It
//! reads the rows again in every poll, and names every one of them in the log request.

use std::collections::BTreeSet;

use alloy_primitives::Address;
use honist_checkout::ChainId;
use serde_json::{Value, json};

use crate::support::alerts::Alerts;
use crate::support::anvil::{FAR_FINALIZED, quantity};
use crate::support::{CHAIN, OTHER_CHAIN, TestChain, TestDb};

const LOG_REQUEST: &str = "eth_getLogs";
/// Enough checkout contract rows that an address list cut at a round size, such as 1,000, leaves
/// the last row out.
const MANY_ROWS: i64 = 1_500;
/// How many polls in a row may end on a log request of `MANY_ROWS` addresses that ran out of
/// time before the test gives up.
const SLOW_POLLS: usize = 5;

/// The addresses of each log request the secondary received.
fn requested_addresses(chain: &TestChain) -> Vec<BTreeSet<Address>> {
    chain
        .secondary
        .calls(LOG_REQUEST)
        .iter()
        .map(|params| serde_json::from_value(params[0]["address"].clone()).expect("addresses"))
        .collect()
}

/// Adds `count` checkout contract rows of `chain`, deployed at block `deployed`, with addresses no
/// contract has.
async fn add_rows(db: &TestDb, chain: ChainId, count: i64, deployed: u64) {
    sqlx::query(
        "INSERT INTO checkout_contracts (chain_id, address, signer, deployed_block, code_hash) \
         SELECT $1, decode(lpad(to_hex(n), 40, '0'), 'hex'), decode(repeat('51', 20), 'hex'), $3, \
             decode(repeat('c0', 32), 'hex') \
         FROM generate_series(1, $2) AS n",
    )
    .bind(i64::try_from(chain.get()).expect("chain id"))
    .bind(count)
    .bind(i64::try_from(deployed).expect("block"))
    .execute(&db.superuser)
    .await
    .expect("rows");
}

/// Changes the data of the secondary's logs of block `number`.
fn change_logs_of(number: u64) -> impl Fn(&str, &Value, &mut Value) + Send + Sync + 'static {
    move |method, _, result| {
        if method == "eth_getLogs" {
            for log in result.as_array_mut().expect("logs") {
                if quantity(&log["blockNumber"]) == number {
                    log["data"] = json!("0xdead");
                }
            }
        }
    }
}

#[tokio::test]
async fn a_log_of_a_retired_contract_row_is_in_the_block_facts() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (in_use, deployed) = chain.anvil.deploy_emitter().await;
    let (retired, _) = chain.anvil.deploy_emitter().await;
    let (elsewhere, _) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, in_use, deployed).await;
    let retired_row = db.add_contract(CHAIN, retired, deployed).await;
    db.retire(retired_row).await;
    // A row of another chain with the address of a contract on this chain.
    db.add_contract(OTHER_CHAIN, elsewhere, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    let stored = db.stored(CHAIN).await;
    let number = chain.anvil.emit(retired, b"retired").await;
    chain.secondary.rewrite(change_logs_of(number));
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, stored);
    let raised = alerts.take_besides_emitter(retired);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "providers_disagree");
    assert_eq!(raised[0].field("number"), number.to_string());
    chain.secondary.pass();
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);

    let number = chain.anvil.emit(elsewhere, b"elsewhere").await;
    chain.secondary.rewrite(change_logs_of(number));
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take_besides_emitter(retired), vec![]);
}

/// A checkout contract row and a token row added while the reader runs are read by the next
/// poll: a log of the new checkout contract is read, and the request names both new rows.
#[tokio::test]
async fn rows_added_while_the_reader_runs_are_in_the_next_log_request() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (first, deployed) = chain.anvil.deploy_emitter().await;
    let (added, _) = chain.anvil.deploy_emitter().await;
    let (token, _) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, first, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    db.add_contract(CHAIN, added, deployed).await;
    db.add_token(CHAIN, token).await;
    let number = chain.anvil.emit(added, b"added").await;
    chain.secondary.rewrite(change_logs_of(number));
    reader.poll().await.expect("poll");
    assert_eq!(
        requested_addresses(&chain),
        vec![BTreeSet::from([first, added, token])]
    );
    let raised = alerts.take_besides_emitter(added);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "providers_disagree");
    assert_eq!(raised[0].field("number"), number.to_string());

    chain.secondary.pass();
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}

/// The log request names every checkout contract row, however many there are, so a log of the
/// last row is read like a log of the first.
#[tokio::test]
async fn the_log_request_names_every_one_of_many_rows() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    // The emitter's row is added last.
    add_rows(&db, CHAIN, MANY_ROWS, deployed).await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    let number = chain.anvil.emit(emitter, b"last row").await;
    reader.poll().await.expect("poll");
    // On a busy machine a poll with this many rows can run past `PROVIDER_CALL_TIMEOUT`: the poll
    // then ends with `provider_unreachable` and stores nothing, and the next poll asks again.
    let mut slow = 0;
    while db.stored(CHAIN).await != chain.blocks(deployed).await {
        let raised = alerts.take();
        eprintln!("many rows: a poll stored nothing and raised {raised:?}");
        assert!(
            !raised.is_empty()
                && raised
                    .iter()
                    .all(|raised| raised.name == "provider_unreachable"),
            "{raised:?}"
        );
        slow += 1;
        assert!(slow < SLOW_POLLS, "the block is still not stored");
        reader.poll().await.expect("poll");
    }
    let requests = requested_addresses(&chain);
    assert!(!requests.is_empty());
    let rows: Vec<Address> =
        sqlx::query_scalar("SELECT address FROM checkout_contracts WHERE chain_id = $1")
            .bind(honist_db::Db(CHAIN))
            .fetch_all(&db.superuser)
            .await
            .map(|rows: Vec<honist_db::Db<Address>>| rows.into_iter().map(|row| row.0).collect())
            .expect("rows");
    let rows: BTreeSet<Address> = rows.into_iter().collect();
    for request in &requests {
        assert_eq!(*request, rows);
    }
    // The emitter's log, which is no `OrderPaid` log, was read: it raised its alert. A step after
    // the store can run past `PROVIDER_CALL_TIMEOUT` as well on a busy machine.
    let raised: Vec<_> = alerts
        .take()
        .into_iter()
        .filter(|raised| raised.name != "provider_unreachable")
        .collect();
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "unreadable_checkout_log");
    assert_eq!(raised[0].field("contract"), emitter.to_string());
    assert_eq!(raised[0].field("number"), number.to_string());
}
