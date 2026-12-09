//! Another session that holds a lock a statement of the reader needs makes that statement time
//! out after `LOCK_TIMEOUT`: the poll ends, stores nothing more, alerts with what waited, and a
//! later poll stores the block once that session lets go. A write waits for the lock the
//! database's fingerprint check takes, and a read waits for a table held in ACCESS EXCLUSIVE mode.

use std::time::{Duration, Instant};

use honist_chain::{LOCK_TIMEOUT, Polled};

use crate::support::alerts::Alerts;
use crate::support::anvil::FAR_FINALIZED;
use crate::support::{CHAIN, TestChain, TestDb};

/// How much longer than `LOCK_TIMEOUT` a poll may take.
const SLACK: Duration = Duration::from_secs(2);

#[tokio::test]
async fn a_write_that_waits_for_another_session_alerts_and_stores_the_block_later() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let stored = db.stored(CHAIN).await;

    let mut holder = db.connect(honist_db::HTTP_ROLE).await;
    sqlx::query("SELECT pg_advisory_lock(hashtext('block_fingerprints'), hashint8($1))")
        .bind(i64::try_from(CHAIN.get()).expect("fits"))
        .execute(&mut holder)
        .await
        .expect("take the lock");
    let next = chain.anvil.emit(emitter, b"next").await;

    let started = Instant::now();
    let polled = tokio::time::timeout(LOCK_TIMEOUT + SLACK, reader.poll())
        .await
        .expect("the reader waited without a bound");
    assert_eq!(polled.expect("poll"), Polled::Idle);
    assert!(started.elapsed() >= LOCK_TIMEOUT);
    assert_eq!(db.stored(CHAIN).await, stored);
    let raised = alerts.take();
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "lock_timeout");
    assert_eq!(raised[0].field("chain"), CHAIN.get().to_string());
    assert_eq!(raised[0].field("waited"), "write");
    assert_eq!(raised[0].field("number"), next.to_string());

    sqlx::query("SELECT pg_advisory_unlock(hashtext('block_fingerprints'), hashint8($1))")
        .bind(i64::try_from(CHAIN.get()).expect("fits"))
        .execute(&mut holder)
        .await
        .expect("let go");
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take(), vec![]);
}

/// Each table a poll reads, and what the alert names as waiting when another session holds it.
const READ_TABLES: [(&str, &str); 2] = [
    ("checkout_contracts", "contract_rows"),
    ("block_fingerprints", "stored_blocks"),
];

#[tokio::test]
async fn a_read_that_waits_for_a_table_lock_alerts_and_the_next_poll_stores_the_block() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");

    for (table, waited) in READ_TABLES {
        let stored = db.stored(CHAIN).await;
        chain.anvil.emit(emitter, table.as_bytes()).await;
        // A schema change holds its table in ACCESS EXCLUSIVE mode until it commits.
        let mut holder = db.superuser.begin().await.expect("begin");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"
        )))
        .execute(&mut *holder)
        .await
        .expect("lock the table");

        let started = Instant::now();
        let polled = tokio::time::timeout(LOCK_TIMEOUT + SLACK, reader.poll())
            .await
            .unwrap_or_else(|_| panic!("{table}: the reader waited without a bound"));
        assert_eq!(polled.expect("poll"), Polled::Idle, "{table}");
        assert!(started.elapsed() >= LOCK_TIMEOUT, "{table}");
        holder.rollback().await.expect("let go");
        assert_eq!(db.stored(CHAIN).await, stored, "{table}");
        let raised = alerts.take();
        assert_eq!(raised.len(), 1, "{table}: {raised:?}");
        assert_eq!(raised[0].name, "lock_timeout", "{table}");
        assert_eq!(raised[0].field("chain"), CHAIN.get().to_string());
        assert_eq!(raised[0].field("waited"), waited, "{table}");
        assert!(!raised[0].fields.contains_key("number"), "{table}");

        reader.poll().await.expect("poll");
        assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
        assert_eq!(alerts.take(), vec![]);
    }
}
