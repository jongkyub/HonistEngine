//! The chain reader inside `honist run`: it restarts after a database error and after a database
//! step that ran out of time, with an alert each time; it stays stopped after a replaced finalized
//! block and after a replaced block of a finalized order's payment; a second engine takes over
//! reading when the first exits; and a chain lock that another session holds raises an alert
//! again and again.
//!
//! The reader's third stop, `ReaderError::Closed`, has no test here: the reader returns it from a
//! poll after a step ran out of time, and the engine never polls that reader again, since `run`
//! returns at its first error.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use honist_chain::DATABASE_STEP_TIMEOUT;
use serde_json::Value;
use sqlx::{Connection, Executor, PgConnection};
use tokio::time::Instant;

use crate::support::engine::field;
use crate::support::hook::Hook;
use crate::support::proxy::{Behavior, Fault, Read};
use crate::support::{CHAIN, Deployment, SOON, checkout, post_order};

/// `honist run`'s `READER_RESTART_PAUSE`.
const RESTART_PAUSE: Duration = Duration::from_secs(5);
/// Blocks a test mines for the reader to store.
const NEW_BLOCKS: u64 = 3;
/// The reader's lock alert interval these tests set, in seconds.
const LOCK_ALERT_AFTER_SECONDS: u64 = 2;
/// anvil's finalized block is the head minus twice this.
const SLOTS_IN_AN_EPOCH: u64 = 1;
/// Deeper than the finalized block's distance below the head, `2 * SLOTS_IN_AN_EPOCH`.
const PAST_FINALIZED: u64 = 5;
const READER_HOLDS_LOCK: &str = "the chain reader holds the chain's lock";
/// Restart alerts a test waits for, so it sees two pauses between them.
const RESTARTS_WATCHED: usize = 3;
/// How much less than `RESTART_PAUSE` two restart alerts may lie apart: each alert's time is
/// taken after its failed statement, whose own time varies.
const PAUSE_SLACK: Duration = Duration::from_millis(500);
/// Milliseconds in a day.
const DAY_MILLIS: i64 = 24 * 60 * 60 * 1000;
/// How much longer than `DATABASE_STEP_TIMEOUT` a stalled write of the reader sleeps.
const PAST_STEP_TIMEOUT: Duration = Duration::from_secs(2);
const STAYS_STOPPED: &str = "the chain reader stays stopped until the engine is started again";
/// The status code of a new signed order.
const SIGNED: u16 = 201;
const CHECK_PAUSE: Duration = Duration::from_millis(50);
/// `honist_api`'s `MAX_NEWEST_BLOCK_AGE`: the API refuses a new order once the newest stored block
/// of its chain is older than this by the database's clock.
const MAX_NEWEST_BLOCK_AGE: Duration = Duration::from_secs(30);
/// How often a test asks for an order while it waits for the API to refuse one.
const ORDER_RETRY: Duration = Duration::from_secs(1);
/// The status and code of the API's refusal while the chain reader is behind.
const READER_BEHIND: u16 = 503;
const READER_BEHIND_CODE: &str = "chain_reader_behind";
/// The chain id reads of each provider in `honist run`'s start checks, before the reader starts.
const START_CHECK_CHAIN_ID_READS: usize = 1;

/// The time of day of an event, in milliseconds, from its RFC 3339 `timestamp` in UTC, such as
/// `2026-12-10T05:22:24.373624Z`.
fn time_of_day_millis(event: &Value) -> i64 {
    let timestamp = event["timestamp"].as_str().expect("timestamp");
    let (_, time) = timestamp
        .split_once('T')
        .unwrap_or_else(|| panic!("no time of day in {timestamp}"));
    let parts: Vec<f64> = time
        .trim_end_matches('Z')
        .split(':')
        .map(|part| {
            part.parse()
                .unwrap_or_else(|_| panic!("not a number in {timestamp}"))
        })
        .collect();
    let [hours, minutes, seconds] = parts[..] else {
        panic!("not hours, minutes, and seconds in {timestamp}");
    };
    (((hours * 60.0 + minutes) * 60.0 + seconds) * 1000.0) as i64
}

/// The age of the newest stored block of the chain by the database's clock.
async fn newest_block_age(deployment: &Deployment) -> Duration {
    let seconds: f64 = sqlx::query_scalar(
        "SELECT (extract(epoch FROM clock_timestamp()) - max(block_time))::float8 \
         FROM block_fingerprints WHERE chain_id = $1",
    )
    .bind(i64::try_from(CHAIN.get()).expect("chain"))
    .fetch_one(&deployment.db.superuser)
    .await
    .expect("newest block age");
    Duration::from_secs_f64(seconds.max(0.0))
}

/// Asks for an order with a new request id each `ORDER_RETRY`, after anvil makes a block, until
/// the API refuses one because the reader is behind. Each order before it is signed. Returns the
/// newest stored block's age right after the refusal.
async fn order_until_reader_behind(
    deployment: &Deployment,
    address: &str,
    app: &crate::support::App,
    limit: Duration,
) -> Duration {
    let deadline = Instant::now() + limit;
    for attempt in 0.. {
        deployment.anvil.mine(1).await;
        let (status, reply) = post_order(address, app, &format!("waiting-{attempt}")).await;
        if status == READER_BEHIND {
            assert_eq!(reply["code"], READER_BEHIND_CODE, "{reply}");
            return newest_block_age(deployment).await;
        }
        assert_eq!(status, SIGNED, "{reply}");
        assert!(
            Instant::now() < deadline,
            "the API still signs orders {limit:?} after the reader stopped"
        );
        tokio::time::sleep(ORDER_RETRY).await;
    }
    unreachable!("the loop returns or fails")
}

async fn running() -> (Deployment, crate::support::engine::Engine) {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let (engine, _) = deployment.start().await;
    deployment.wait_stored_head().await;
    (deployment, engine)
}

#[tokio::test]
async fn the_reader_restarts_after_its_connection_is_ended() {
    let (deployment, engine) = running().await;
    let first = deployment.wait_lock_holder(None).await;
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(first)
        .execute(&deployment.db.superuser)
        .await
        .expect("terminate");
    let alert = engine.wait_alert(SOON, "reader_restarted").await;
    assert_eq!(alert["level"], "ERROR");
    let second = deployment.wait_lock_holder(Some(first)).await;
    assert_ne!(first, second);
    deployment.anvil.mine(NEW_BLOCKS).await;
    deployment.wait_stored_head().await;
    deployment.stop(engine).await;
}

#[tokio::test]
async fn the_reader_restarts_after_a_statement_timeout_with_an_alert_each_time() {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    // Shorter than the reader's own `lock_timeout` of a second, so a statement that waits for a
    // lock fails with a statement timeout first.
    let name = deployment.db.name.clone();
    deployment
        .db
        .execute(&format!(
            "ALTER ROLE honist_worker IN DATABASE {name} SET statement_timeout = '300ms'"
        ))
        .await;
    let (engine, _) = deployment.start().await;
    deployment.wait_stored_head().await;

    let options: sqlx::postgres::PgConnectOptions = std::env::var("HONIST_TEST_DATABASE_URL")
        .expect("url")
        .parse()
        .expect("url");
    let mut holder = PgConnection::connect_with(&options.database(&name))
        .await
        .expect("connect");
    holder.execute("BEGIN").await.expect("begin");
    holder
        .execute("LOCK TABLE checkout_contracts IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock");
    let restarts = u32::try_from(RESTARTS_WATCHED).expect("restarts");
    let deadline = Instant::now() + SOON + RESTART_PAUSE * restarts;
    while engine.alerts("reader_restarted").len() < RESTARTS_WATCHED {
        assert!(
            Instant::now() < deadline,
            "{RESTARTS_WATCHED} restarts did not come:\n{}",
            engine.lines().join("\n")
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let alerts = engine.alerts("reader_restarted");
    for alert in &alerts {
        assert!(
            field(alert, "error").contains("statement timeout"),
            "{alert}"
        );
    }
    // The reader waits `RESTART_PAUSE` before each start after the first.
    let shortest = i64::try_from((RESTART_PAUSE - PAUSE_SLACK).as_millis()).expect("millis");
    let times: Vec<i64> = alerts.iter().map(time_of_day_millis).collect();
    for pair in times.windows(2) {
        let gap = (pair[1] - pair[0]).rem_euclid(DAY_MILLIS);
        assert!(
            gap >= shortest,
            "two restart alerts {gap} ms apart, and the pause is {RESTART_PAUSE:?}: {times:?}"
        );
    }
    holder.execute("ROLLBACK").await.expect("rollback");
    holder.close().await.expect("close");
    deployment.anvil.mine(NEW_BLOCKS).await;
    deployment.wait_stored_head().await;
    deployment.stop(engine).await;
}

#[tokio::test]
async fn a_replaced_finalized_block_stops_the_reader_for_good() {
    let deployment = Deployment::with_epoch(SLOTS_IN_AN_EPOCH).await;
    deployment.add_row_in_use(&deployment.contract).await;
    deployment.anvil.mine(PAST_FINALIZED * 2).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;

    deployment.anvil.reorg(PAST_FINALIZED).await;
    engine.wait_message(SOON, STAYS_STOPPED).await;
    tokio::time::sleep(RESTART_PAUSE * 2).await;
    assert!(engine.alerts("reader_restarted").is_empty());
    let holds = engine
        .events()
        .iter()
        .filter(|event| field(event, "message") == READER_HOLDS_LOCK)
        .count();
    assert_eq!(holds, 1, "{}", engine.lines().join("\n"));
    assert_eq!(deployment.lock_holder().await, None);
    // The API still serves.
    let status = reqwest::get(format!("http://{address}/v1/orders/0"))
        .await
        .expect("request")
        .status();
    assert_eq!(status, 401);
    deployment.stop(engine).await;
}

/// The reader stops for good on a replaced finalized block and leaves the newest stored block where
/// it was, while anvil makes new ones. The API signs orders until that block is
/// `MAX_NEWEST_BLOCK_AGE` old, and then refuses them as behind, also after the engine is started
/// again: the new reader stops on the same block.
#[tokio::test]
async fn orders_are_refused_once_the_newest_block_of_a_reader_stopped_for_good_is_old() {
    let mut deployment = Deployment::with_epoch(SLOTS_IN_AN_EPOCH).await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    deployment.anvil.mine(PAST_FINALIZED * 2).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "before").await;
    assert_eq!(status, SIGNED, "{order}");

    deployment.anvil.reorg(PAST_FINALIZED).await;
    engine.wait_message(SOON, STAYS_STOPPED).await;
    let age =
        order_until_reader_behind(&deployment, &address, &app, MAX_NEWEST_BLOCK_AGE + SOON).await;
    assert!(
        age >= MAX_NEWEST_BLOCK_AGE,
        "refused while the newest block was {age:?} old"
    );
    deployment.stop(engine).await;

    let (engine, address) = deployment.start().await;
    engine.wait_message(SOON, STAYS_STOPPED).await;
    let (status, reply) = post_order(&address, &app, "after-the-restart").await;
    assert_eq!(status, READER_BEHIND, "{reply}");
    assert_eq!(reply["code"], READER_BEHIND_CODE, "{reply}");
    deployment.stop(engine).await;
}

/// The reader's session ends: the reader starts again after `RESTART_PAUSE` with its alert, and
/// the API signs orders again with the blocks it stores. The test prints how long the restart took
/// and how old the newest stored block grew, which `MAX_NEWEST_BLOCK_AGE` must exceed.
#[tokio::test]
async fn order_creation_works_again_after_a_reader_restart_for_a_database_error() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let first = deployment.wait_lock_holder(None).await;
    let ended = Instant::now();
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(first)
        .execute(&deployment.db.superuser)
        .await
        .expect("terminate");
    engine.wait_alert(SOON, "reader_restarted").await;
    deployment.wait_lock_holder(Some(first)).await;
    let locked = ended.elapsed();
    deployment.anvil.mine(NEW_BLOCKS).await;
    let age_before = newest_block_age(&deployment).await;
    deployment.wait_stored_head().await;
    let stored = ended.elapsed();
    eprintln!(
        "MEASURED restart after a database error: the lock again after {locked:?}, a new block \
         stored after {stored:?}, the newest stored block {age_before:?} old just before"
    );
    assert!(age_before < MAX_NEWEST_BLOCK_AGE, "{age_before:?}");
    let (status, order) = post_order(&address, &app, "after-the-restart").await;
    assert_eq!(status, SIGNED, "{order}");
    deployment.stop(engine).await;
}

#[tokio::test]
async fn a_reader_whose_database_step_ran_out_of_time_starts_again_and_stores_later_blocks() {
    let (deployment, engine) = running().await;
    let first = deployment.wait_lock_holder(None).await;
    // The reader's next block write sleeps past its step timeout, once: the sequence keeps its
    // value when the write rolls back.
    let stall = (DATABASE_STEP_TIMEOUT + PAST_STEP_TIMEOUT).as_secs();
    deployment
        .db
        .execute(&format!(
            "CREATE SEQUENCE public.stalls; \
             CREATE FUNCTION public.stall_once() RETURNS trigger LANGUAGE plpgsql \
                 SECURITY DEFINER SET search_path = pg_catalog, public AS $$ \
             BEGIN \
                 IF nextval('public.stalls') = 1 THEN PERFORM pg_sleep({stall}); END IF; \
                 RETURN NEW; \
             END $$; \
             CREATE TRIGGER stall_once BEFORE INSERT ON block_fingerprints \
                 FOR EACH ROW EXECUTE FUNCTION public.stall_once()"
        ))
        .await;
    deployment.anvil.mine(NEW_BLOCKS).await;
    let stalled = Instant::now();
    let timeout = engine
        .wait_alert(SOON + DATABASE_STEP_TIMEOUT, "database_step_timeout")
        .await;
    assert_eq!(field(&timeout, "waited"), "write", "{timeout}");
    let restarted = engine.wait_alert(SOON, "reader_restarted").await;
    assert!(
        field(&restarted, "error").contains("did not end within"),
        "{restarted}"
    );
    let second = deployment.wait_lock_holder(Some(first)).await;
    assert_ne!(first, second);
    let age_before = newest_block_age(&deployment).await;
    deployment.wait_stored_head().await;
    eprintln!(
        "MEASURED restart after a step time-out: the stalled blocks stored {:?} after anvil made \
         them, the newest stored block {age_before:?} old just before",
        stalled.elapsed()
    );
    deployment.anvil.mine(NEW_BLOCKS).await;
    deployment.wait_stored_head().await;
    deployment.stop(engine).await;
}

/// Moves `order`, an `unsafe` order, to finalized as the engine's one write path does: the update,
/// its history row, and its message, in one transaction.
async fn finalize(deployment: &Deployment, order: &str, paid_in: u64) {
    let mut tx = deployment.db.superuser.begin().await.expect("begin");
    let (app, sequence, record): (String, i64, i64) = sqlx::query_as(
        "UPDATE orders SET status = 'finalized', sequence = sequence + 1 \
         WHERE id = $1::uuid AND status = 'unsafe' \
         RETURNING app_id::text, new.sequence, payment_record_id",
    )
    .bind(order)
    .fetch_one(&mut *tx)
    .await
    .expect("an unsafe order");
    sqlx::query(
        "INSERT INTO order_history (app_id, order_id, sequence, event, old_status, new_status, \
             payment_record_id, block_number) \
         VALUES ($1::uuid, $2::uuid, $3, 'status_change', 'unsafe', 'finalized', $4, $5)",
    )
    .bind(&app)
    .bind(order)
    .bind(sequence)
    .bind(record)
    .bind(i64::try_from(paid_in).expect("block"))
    .execute(&mut *tx)
    .await
    .expect("history");
    sqlx::query(
        "INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, 'finalized', '{}')",
    )
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(&app)
    .bind(order)
    .bind(sequence)
    .execute(&mut *tx)
    .await
    .expect("message");
    tx.commit().await.expect("commit");
}

/// Waits until the reader has marked `order` `unsafe`.
async fn wait_unsafe(deployment: &Deployment, order: &str) {
    let deadline = Instant::now() + SOON;
    loop {
        let status: String =
            sqlx::query_scalar("SELECT status::text FROM orders WHERE id = $1::uuid")
                .bind(order)
                .fetch_one(&deployment.db.superuser)
                .await
                .expect("status");
        if status == "unsafe" {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "order {order} is {status} {SOON:?} after its payment"
        );
        tokio::time::sleep(CHECK_PAUSE).await;
    }
}

#[tokio::test]
async fn a_replaced_finalized_payment_stops_the_reader_for_good() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "order-1").await;
    assert_eq!(status, SIGNED, "{order}");
    let id = order["id"].as_str().expect("order id").to_owned();
    let paid_in = checkout::pay(&deployment.anvil, &address, app.id, &order).await;
    wait_unsafe(&deployment, &id).await;
    finalize(&deployment, &id, paid_in).await;

    // anvil's finalized block stays far below the head, so the reader takes the payment's block,
    // the head, as one it may replace, and finds the finalized order's payment in it.
    assert_eq!(deployment.anvil.head().await, paid_in);
    deployment.anvil.reorg(1).await;
    let alert = engine.wait_alert(SOON, "finalized_block_replaced").await;
    assert_eq!(field(&alert, "order"), id, "{alert}");
    engine.wait_message(SOON, STAYS_STOPPED).await;
    tokio::time::sleep(RESTART_PAUSE * 2).await;
    assert!(
        engine.alerts("reader_restarted").is_empty(),
        "{}",
        engine.lines().join("\n")
    );
    let holds = engine
        .events()
        .iter()
        .filter(|event| field(event, "message") == READER_HOLDS_LOCK)
        .count();
    assert_eq!(holds, 1, "{}", engine.lines().join("\n"));
    assert_eq!(deployment.lock_holder().await, None);
    // The API still signs orders.
    let (status, next) = post_order(&address, &app, "order-2").await;
    assert_eq!(status, SIGNED, "{next}");
    deployment.stop(engine).await;
}

/// The primary provider answers the start checks, then fails the reader's own chain id read until
/// the test lets it through: the reader starts again after each failure, with an alert, and reads
/// once the provider answers.
#[tokio::test]
async fn a_reader_whose_provider_fails_at_its_start_starts_again() {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let answers = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let (answer, count) = (Arc::clone(&answers), Arc::clone(&reads));
    deployment
        .primary
        .set(Behavior::Faulty(Arc::new(move |method, params| {
            if !Read::ChainId.is(method, params) {
                return None;
            }
            let earlier = count.fetch_add(1, Ordering::SeqCst);
            (earlier >= START_CHECK_CHAIN_ID_READS && !answer.load(Ordering::SeqCst))
                .then_some(Fault::Drop)
        })));
    let (engine, _) = deployment.start().await;
    let alert = engine.wait_alert(SOON, "reader_restarted").await;
    assert!(
        field(&alert, "error").contains("primary provider"),
        "{alert}"
    );
    answers.store(true, Ordering::SeqCst);
    engine
        .wait_message(SOON + RESTART_PAUSE, READER_HOLDS_LOCK)
        .await;
    deployment.wait_stored_head().await;
    deployment.stop(engine).await;
}

#[tokio::test]
async fn a_second_engine_takes_over_reading_when_the_first_exits() {
    let (deployment, first) = running().await;
    let first_pid = deployment.wait_lock_holder(None).await;
    let (second, second_address) = deployment.start().await;
    tokio::time::sleep(RESTART_PAUSE).await;
    assert_eq!(deployment.lock_holder().await, Some(first_pid));
    // The second engine serves the API while the first one reads.
    let status = reqwest::get(format!("http://{second_address}/v1/orders/0"))
        .await
        .expect("request")
        .status();
    assert_eq!(status, 401);
    assert!(
        !second
            .events()
            .iter()
            .any(|event| field(event, "message") == READER_HOLDS_LOCK)
    );
    deployment.stop(first).await;
    second.wait_message(SOON, READER_HOLDS_LOCK).await;
    deployment.wait_lock_holder(Some(first_pid)).await;
    deployment.anvil.mine(NEW_BLOCKS).await;
    deployment.wait_stored_head().await;
    deployment.stop(second).await;
}

#[tokio::test]
async fn a_lock_held_by_another_session_raises_the_alert_again_and_again() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    deployment.set(
        "READER_LOCK_ALERT_AFTER",
        &LOCK_ALERT_AFTER_SECONDS.to_string(),
    );
    let options: sqlx::postgres::PgConnectOptions = std::env::var("HONIST_TEST_DATABASE_URL")
        .expect("url")
        .parse()
        .expect("url");
    let mut holder = PgConnection::connect_with(&options.database(&deployment.db.name))
        .await
        .expect("connect");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(i64::try_from(CHAIN.get()).expect("chain"))
        .execute(&mut holder)
        .await
        .expect("lock");

    let (engine, _) = deployment.start().await;
    let first = engine.wait_alert(SOON, "reader_lock_unavailable").await;
    let deadline = Instant::now() + SOON;
    while engine.alerts("reader_lock_unavailable").len() < 3 {
        assert!(Instant::now() < deadline, "{}", engine.lines().join("\n"));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The nth alert comes once the lock has been out of reach n intervals: not sooner, so the
    // first does not come at once and the next ones do not come at every retry.
    let waited: Vec<u64> = engine
        .alerts("reader_lock_unavailable")
        .iter()
        .map(|alert| alert["fields"]["waited_seconds"].as_u64().expect("waited"))
        .collect();
    for (n, waited) in (1..).zip(&waited) {
        assert!(*waited >= n * LOCK_ALERT_AFTER_SECONDS, "{waited:?}");
    }
    assert_eq!(first["level"], "ERROR");

    holder.close().await.expect("release the lock");
    engine.wait_message(SOON, READER_HOLDS_LOCK).await;
    deployment.wait_stored_head().await;
    let raised = engine.alerts("reader_lock_unavailable").len();
    tokio::time::sleep(Duration::from_secs(LOCK_ALERT_AFTER_SECONDS * 2)).await;
    assert_eq!(engine.alerts("reader_lock_unavailable").len(), raised);
    deployment.stop(engine).await;
}
