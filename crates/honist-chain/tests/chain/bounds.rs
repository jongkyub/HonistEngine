//! How long the reader may wait. A statement that waits for a lock ends the poll within one poll
//! interval, a provider that does not answer ends it within two, and a database step that does
//! not end within `DATABASE_STEP_TIMEOUT` stops the reader and frees the chain's lock for the
//! next one. The bounds here come from the requirement each constant serves, not from the
//! constants, so a constant changed past its requirement fails a test.

use std::time::{Duration, Instant};

use honist_chain::{
    ChainReader, DATABASE_STEP_TIMEOUT, POLL_INTERVAL, Polled, ReaderError, StartError,
};

use crate::support::alerts::Alerts;
use crate::support::anvil::FAR_FINALIZED;
use crate::support::db_relay::DbRelay;
use crate::support::proxy::Behavior;
use crate::support::{CHAIN, TestChain, TestDb};

/// How much longer than its bound a poll may take: the poll's own statements and calls, on a
/// machine that runs other tests at the same time.
const SLACK: Duration = Duration::from_secs(2);
/// Text of the first statement a starting reader sends on its connection: its session limits.
const FIRST_STATEMENT_OF_START: &[u8] = b"lock_timeout";
/// How long the slow insert sleeps: far longer than `DATABASE_STEP_TIMEOUT`.
const SLEEP_SECONDS: u64 = 60;

/// A wait of one poll interval for a lock means a stuck session elsewhere (`LOCK_TIMEOUT`).
#[tokio::test]
async fn a_statement_that_waits_for_a_lock_ends_the_poll_within_one_poll_interval() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    let mut holder = db.superuser.begin().await.expect("begin");
    sqlx::query("LOCK TABLE checkout_contracts IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .expect("lock the table");
    let started = Instant::now();
    let polled = tokio::time::timeout(POLL_INTERVAL + SLACK, reader.poll())
        .await
        .expect("the poll waited more than one poll interval");
    assert_eq!(polled.expect("poll"), Polled::Idle);
    holder.rollback().await.expect("let go");
    assert!(started.elapsed() <= POLL_INTERVAL + SLACK);
    let raised = alerts.take();
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "lock_timeout");
}

/// A provider that does not answer holds the next poll, and every `unsafe` message it would write,
/// back by at most two poll intervals (`PROVIDER_CALL_TIMEOUT`).
#[tokio::test]
async fn a_provider_that_does_not_answer_ends_the_poll_within_two_poll_intervals() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    let bound = POLL_INTERVAL * 2 + SLACK;
    chain.secondary.set(Behavior::Delay(bound * 2));
    let started = Instant::now();
    let polled = tokio::time::timeout(bound, reader.poll())
        .await
        .expect("the poll waited more than two poll intervals");
    assert_eq!(polled.expect("poll"), Polled::Idle);
    assert!(started.elapsed() <= bound);
    let raised = alerts.take();
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "provider_unreachable");
    assert_eq!(raised[0].field("provider"), "secondary");
}

/// The fingerprint insert of the next block sleeps far longer than `DATABASE_STEP_TIMEOUT`: the
/// reader gives up the step on its own clock, alerts, closes its connection, and stops. The
/// server then ends the session, which frees the chain's lock, and a second reader starts and
/// stores the block.
#[tokio::test]
async fn a_database_step_that_does_not_end_in_time_stops_the_reader_and_frees_the_lock() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let stored = db.stored(CHAIN).await;

    chain.anvil.mine(1).await;
    let next = chain.anvil.head().await;
    db.slow_at(next, SLEEP_SECONDS).await;
    let started = Instant::now();
    let error = tokio::time::timeout(DATABASE_STEP_TIMEOUT + SLACK, reader.poll())
        .await
        .expect("the step outlasted its bound")
        .expect_err("the reader stops");
    assert!(started.elapsed() >= DATABASE_STEP_TIMEOUT);
    let ReaderError::DatabaseStepTimedOut { chain: id, waited } = error else {
        panic!("{error}");
    };
    assert_eq!((id, waited), (CHAIN.get(), "write"));
    let raised = alerts.take_besides_emitter(emitter);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "database_step_timeout");
    assert_eq!(raised[0].field("waited"), "write");
    assert_eq!(raised[0].field("number"), next.to_string());
    let error = reader.poll().await.expect_err("the reader is stopped");
    assert!(matches!(error, ReaderError::Closed { .. }), "{error}");
    drop(reader);

    let mut second = db.start_reader_when_free(&chain).await;
    db.stop_slowing().await;
    assert_eq!(db.stored(CHAIN).await, stored);
    second.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take_besides_emitter(emitter), vec![]);
}

/// The connection of a starting reader stalls right after it opens, at the reader's first
/// statement on it. Start ends within `DATABASE_STEP_TIMEOUT` and names the step.
#[tokio::test]
async fn a_start_whose_connection_stalls_after_it_opens_ends_within_the_database_step_bound() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let relay = DbRelay::start(&db, FIRST_STATEMENT_OF_START).await;
    let worker = db.worker_through(relay.dir()).await;
    let started = Instant::now();
    let result = tokio::time::timeout(
        DATABASE_STEP_TIMEOUT + SLACK,
        ChainReader::start(&worker, CHAIN, chain.endpoints()),
    )
    .await
    .unwrap_or_else(|_| panic!("start waited without a bound"));
    match result {
        Err(StartError::DatabaseStepTimedOut { chain }) => assert_eq!(chain, CHAIN.get()),
        Err(other) => panic!("start failed otherwise: {other}"),
        Ok(_) => panic!("start took the lock through a stalled connection"),
    }
    assert!(started.elapsed() >= DATABASE_STEP_TIMEOUT);
}
