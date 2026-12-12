//! Another session that holds a lock a statement of the reader needs makes that statement time
//! out after `LOCK_TIMEOUT`: the poll ends, stores nothing more, alerts with what waited, and a
//! later poll stores the block once that session lets go. A write waits for the lock the
//! database's fingerprint check takes, and a read waits for a table held in ACCESS EXCLUSIVE mode.

use std::time::{Duration, Instant};

use alloy_primitives::Address;
use honist_chain::{ChainReader, LOCK_TIMEOUT, MAX_BLOCKS_PER_POLL, Polled};

use crate::support::alerts::{Alerts, Raised};
use crate::support::anvil::FAR_FINALIZED;
use crate::support::proxy::is_header;
use crate::support::{CHAIN, TestChain, TestDb};

/// How much longer than `LOCK_TIMEOUT` a poll may take.
const SLACK: Duration = Duration::from_secs(2);
/// Blocks mined past one poll range, so a reorg can reach deeper than one walk-back read.
const DEEP: u64 = 40;
/// Polls a test runs after the lock is let go, for polls that ended at a provider that did not
/// answer within `PROVIDER_CALL_TIMEOUT` on a busy machine.
const BUSY_POLLS: usize = 3;

/// Polls after another session let go of a lock: once, and again after each poll whose only
/// alerts are `provider_unreachable`, as a poll that reaches a provider that did not answer within
/// `PROVIDER_CALL_TIMEOUT` stores nothing more, at most `BUSY_POLLS` polls in all. Returns the
/// alerts of the last poll, besides the `unreadable_checkout_log` alerts of `emitter`.
async fn poll_after_the_lock(
    reader: &mut ChainReader,
    alerts: &Alerts,
    emitter: Address,
) -> Vec<Raised> {
    let mut raised = Vec::new();
    for _ in 0..BUSY_POLLS {
        reader.poll().await.expect("poll");
        raised = alerts.take_besides_emitter(emitter);
        if raised.is_empty()
            || raised
                .iter()
                .any(|raised| raised.name != "provider_unreachable")
        {
            break;
        }
    }
    raised
}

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
    let raised = alerts.take_besides_emitter(emitter);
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
    let raised = poll_after_the_lock(&mut reader, &alerts, emitter).await;
    assert_eq!(
        db.stored(CHAIN).await,
        chain.blocks(deployed).await,
        "{raised:?}"
    );
    assert_eq!(raised, vec![]);
}

/// How long the secondary holds back the call a test takes its table lock during.
const HOLD: Duration = Duration::from_millis(500);
const RETRY_PAUSE: Duration = Duration::from_millis(10);

/// Polls once while, from the moment the secondary receives a call that `held` picks, another
/// session holds `block_fingerprints` in ACCESS EXCLUSIVE mode. The secondary holds that call back
/// by `HOLD`, so the reader's next read of the stored blocks waits for the lock.
async fn poll_with_a_lock_from(
    db: &TestDb,
    chain: &TestChain,
    reader: &mut honist_chain::ChainReader,
    held: impl Fn(&str, &serde_json::Value) -> bool + Send + Sync + Clone + 'static,
) -> Polled {
    let picks = held.clone();
    chain.secondary.delay_calls(HOLD, held);
    let lock = async {
        let started = Instant::now();
        let seen = |calls: Vec<serde_json::Value>| {
            calls
                .iter()
                .any(|params| picks("eth_getBlockByNumber", params))
        };
        while !seen(chain.secondary.calls("eth_getBlockByNumber")) {
            assert!(
                started.elapsed() < HOLD * 10,
                "the secondary got no held call"
            );
            tokio::time::sleep(RETRY_PAUSE).await;
        }
        let mut holder = db.superuser.begin().await.expect("begin");
        sqlx::query("LOCK TABLE block_fingerprints IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *holder)
            .await
            .expect("lock the table");
        holder
    };
    let (polled, holder) = tokio::join!(reader.poll(), lock);
    holder.rollback().await.expect("let go");
    chain.secondary.pass();
    polled.expect("a lock wait ends the poll, not the reader")
}

/// The walk-back of a reorg deeper than one read reads the stored hashes again for its second
/// window. A lock on the stored blocks while it walks ends the poll with an alert, and the next
/// poll recovers.
#[tokio::test]
async fn a_walk_back_read_that_waits_for_a_lock_alerts_and_the_next_poll_recovers() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(MAX_BLOCKS_PER_POLL + DEEP).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    crate::support::poll_until_idle(&mut reader).await;
    let stored = db.stored(CHAIN).await;
    let tip = stored.last().expect("tip").number;

    // The split point lies below the first window of the walk-back, which ends one poll range
    // below the tip.
    chain.anvil.reorg(MAX_BLOCKS_PER_POLL + DEEP / 2).await;
    chain.secondary.forget_calls();
    // The first window of the walk-back is the one read that holds the header below the tip.
    let below_tip = tip - 1;
    let polled = poll_with_a_lock_from(&db, &chain, &mut reader, move |method, params| {
        is_header(method, params, below_tip)
    })
    .await;
    assert_eq!(polled, Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, stored);
    let raised = alerts.take_besides_emitter(emitter);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "lock_timeout");
    assert_eq!(raised[0].field("waited"), "stored_blocks");

    crate::support::poll_until_idle(&mut reader).await;
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}

/// A recovery reads the lowest stored block after both providers' finalized blocks. A lock on the
/// stored blocks then ends the poll with an alert, and the next poll recovers.
#[tokio::test]
async fn a_read_of_the_lowest_block_that_waits_for_a_lock_alerts_and_the_next_poll_recovers() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    chain.anvil.mine(DEEP).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let stored = db.stored(CHAIN).await;

    chain.anvil.reorg(DEEP / 2).await;
    chain.secondary.forget_calls();
    let polled = poll_with_a_lock_from(&db, &chain, &mut reader, |method, params| {
        method == "eth_getBlockByNumber" && params[0] == serde_json::json!("finalized")
    })
    .await;
    assert_eq!(polled, Polled::Idle);
    assert_eq!(db.stored(CHAIN).await, stored);
    let raised = alerts.take_besides_emitter(emitter);
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].name, "lock_timeout");
    assert_eq!(raised[0].field("waited"), "stored_blocks");

    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}

/// Each table a poll reads, and what the alert names as waiting when another session holds it:
/// the contract rows first, then the stored tip, then the check of the payment records that are
/// not applied.
const READ_TABLES: [(&str, &str); 3] = [
    ("checkout_contracts", "contract_rows"),
    ("block_fingerprints", "stored_blocks"),
    ("payment_records", "records"),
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
        let raised = alerts.take_besides_emitter(emitter);
        assert_eq!(raised.len(), 1, "{table}: {raised:?}");
        assert_eq!(raised[0].name, "lock_timeout", "{table}");
        assert_eq!(raised[0].field("chain"), CHAIN.get().to_string());
        assert_eq!(raised[0].field("waited"), waited, "{table}");
        assert!(!raised[0].fields.contains_key("number"), "{table}");

        let raised = poll_after_the_lock(&mut reader, &alerts, emitter).await;
        assert_eq!(
            db.stored(CHAIN).await,
            chain.blocks(deployed).await,
            "{table}: {raised:?}"
        );
        assert_eq!(raised, vec![], "{table}");
    }
}
