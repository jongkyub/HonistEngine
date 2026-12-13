//! No order is signed while the engine cannot see the chain: while the newest stored block of the
//! token's chain is more than 30 seconds old by the database's clock, `POST /v1/orders` refuses a
//! new purchase or send with 503 `chain_reader_behind`, signs nothing, and stores nothing. The age
//! is read again in the insert's transaction, after the row's insert, so an order whose newest
//! block ages past those 30 seconds while it is signed or inserted is not stored either. A request
//! whose order is already stored gets that order.

use std::time::Duration;

use honist_db::HTTP_ROLE;
use serde_json::Value;
use sqlx::AssertSqlSafe;

use crate::keys::waiting_on;
use crate::link_pages::{link, wait_until};
use crate::sends::send_body;
use crate::support::{
    CHAIN, ControlledKey, ONE_USDC, ORDER_LIFETIME_SECONDS, OTHER_CHAIN, Reply, TestApi, TestApp,
    verified_digest,
};

const PAYER: &str = "alice";
const RECEIVER: &str = "bob";
/// Within the 30 seconds of `MAX_NEWEST_BLOCK_AGE`.
const FRESH_BLOCK_AGE: Duration = Duration::from_secs(20);
/// Past them.
const STALE_BLOCK_AGE: Duration = Duration::from_secs(31);
/// The newest block's age when a request that the test stalls at a lock starts: 8 seconds within
/// the bound, so a request that counts the age from its transaction's start still signs.
const STALL_START_AGE: Duration = Duration::from_secs(22);
/// The newest block's age, by the database's clock, when the test lets the stalled statement on:
/// 3 seconds past the bound.
const STALLED_AGE: Duration = Duration::from_secs(33);
/// How far ahead of the database's clock a block's time lies in the test of a clock behind the
/// chain's.
const BLOCK_AHEAD: Duration = Duration::from_secs(60 * 60);
/// The newest block's ages, by a database clock the test sets, around the bound of 30 seconds: 1
/// microsecond inside it, exactly on it, and 1 microsecond past it.
const AGE_INSIDE_BY_A_MICROSECOND: Duration = Duration::from_micros(29_999_999);
const AGE_OF_EXACTLY_30_SECONDS: Duration = Duration::from_micros(30_000_000);
const AGE_PAST_BY_A_MICROSECOND: Duration = Duration::from_micros(30_000_001);
/// How long `pg_terminate_backend` waits for each connection it ends to close, in milliseconds.
const CONNECTION_END_WAIT_MS: i64 = 10_000;

/// An engine whose signer the test can make fail, an app, and a receiving user with a link.
async fn engine() -> (std::sync::Arc<ControlledKey>, TestApi, TestApp) {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    link(&api, &app, RECEIVER).await;
    (key, api, app)
}

#[tokio::test]
async fn a_purchase_and_a_send_are_signed_while_the_newest_block_is_20_seconds_old() {
    let (_key, api, app) = engine().await;
    api.add_block_aged(CHAIN, FRESH_BLOCK_AGE).await;
    for (kind, body) in [
        ("purchase", api.purchase(PAYER, ONE_USDC)),
        ("send", send_body(&api, PAYER, RECEIVER)),
    ] {
        let reply = api.post_order(&app.key, Some(kind), &body).await;
        assert_eq!(reply.status, 201, "{kind}: {}", reply.text());
        verified_digest(&reply.order());
    }
}

/// The token's chain's newest block is 31 seconds old, and another chain's is new. The signer
/// fails every call, so a refusal that came after a signature was asked for would be
/// `signer_failed`.
#[tokio::test]
async fn a_purchase_and_a_send_are_refused_unsigned_while_the_newest_block_is_31_seconds_old() {
    let (key, api, app) = engine().await;
    api.add_block_aged(CHAIN, STALE_BLOCK_AGE).await;
    api.add_block_aged(OTHER_CHAIN, Duration::ZERO).await;
    key.set_failing(true);
    for (kind, body) in [
        ("purchase", api.purchase(PAYER, ONE_USDC)),
        ("send", send_body(&api, PAYER, RECEIVER)),
    ] {
        let reply = api.post_order(&app.key, Some(kind), &body).await;
        assert_eq!(reply.code(503), "chain_reader_behind", "{kind}");
    }
    assert_eq!(api.order_count().await, 0);
}

/// A purchase and a send stored while the newest block was new are returned byte for byte once it
/// is 31 seconds old.
#[tokio::test]
async fn a_stored_order_is_returned_while_the_newest_block_is_31_seconds_old() {
    let (_key, api, app) = engine().await;
    let bodies = [
        ("purchase", api.purchase(PAYER, ONE_USDC)),
        ("send", send_body(&api, PAYER, RECEIVER)),
    ];
    let mut first = Vec::new();
    for (kind, body) in &bodies {
        let reply = api.post_order(&app.key, Some(kind), body).await;
        assert_eq!(reply.status, 201, "{kind}: {}", reply.text());
        first.push(reply);
    }
    api.add_block_aged(CHAIN, STALE_BLOCK_AGE).await;
    for ((kind, body), first) in bodies.iter().zip(first) {
        let again = api.post_order(&app.key, Some(kind), body).await;
        assert_eq!(again, first, "{kind}");
    }
    assert_eq!(api.order_count().await, 2);
}

/// A newest block whose time is ahead of the database's clock is no time old: the order is
/// signed, with its deadline counted from that block.
#[tokio::test]
async fn a_block_ahead_of_the_databases_clock_is_no_time_old() {
    let (_key, api, app) = engine().await;
    let ahead = api.first_block_time + BLOCK_AHEAD.as_secs();
    api.add_block(CHAIN, ahead).await;
    let reply = api
        .post_order(&app.key, Some("ahead"), &api.purchase(PAYER, ONE_USDC))
        .await;
    let order = reply.order();
    assert_eq!(order["deadline"], ahead + ORDER_LIFETIME_SECONDS);
    verified_digest(&order);
}

/// The newest block ages past 30 seconds while the signer works, and another chain's newest block
/// is new: the signed order is not stored, and its transaction has ended when the reply arrives.
/// Once a new block is stored, the same request id gets an order.
#[tokio::test]
async fn an_order_whose_newest_block_ages_past_30_seconds_while_it_is_signed_is_not_stored() {
    let (key, api, app) = engine().await;
    let body = api.purchase(PAYER, ONE_USDC);
    key.hold_next(1);
    let (refused, ()) = tokio::join!(api.post_order(&app.key, Some("aged"), &body), async {
        key.wait_held(1).await;
        api.add_block_aged(CHAIN, STALE_BLOCK_AGE).await;
        api.add_block_aged(OTHER_CHAIN, Duration::ZERO).await;
        api.db.gate.shut();
        key.release(1);
    });
    let open = api.backends_in_a_transaction().await;
    api.db.gate.reopen();
    assert_eq!(refused.code(503), "chain_reader_behind");
    assert!(
        open.is_empty(),
        "when the reply arrived, these backends were in a transaction: {open:#?}"
    );
    assert_eq!(api.order_count().await, 0);

    api.add_block_aged(CHAIN, Duration::ZERO).await;
    let stored = api.post_order(&app.key, Some("aged"), &body).await;
    verified_digest(&stored.order());
    assert_eq!(api.order_count().await, 1);
}

/// The newest block is 20 seconds old when the signed order is inserted, and another chain's
/// newest block is 31 seconds old: the order is stored.
#[tokio::test]
async fn an_order_whose_newest_block_is_20_seconds_old_at_its_insert_is_stored() {
    let (key, api, app) = engine().await;
    let body = api.purchase(PAYER, ONE_USDC);
    key.hold_next(1);
    let (reply, ()) = tokio::join!(api.post_order(&app.key, Some("fresh"), &body), async {
        key.wait_held(1).await;
        api.add_block_aged(CHAIN, FRESH_BLOCK_AGE).await;
        api.add_block_aged(OTHER_CHAIN, STALE_BLOCK_AGE).await;
        key.release(1);
    });
    verified_digest(&reply.order());
    assert_eq!(api.order_count().await, 1);
}

/// Two requests with one request id wait for the signer. The first stores the order, then the
/// newest block ages past 30 seconds, then the second inserts nothing and gets the stored order.
#[tokio::test]
async fn a_request_gets_the_order_another_request_with_its_id_stored_while_it_was_signed() {
    let (key, api, app) = engine().await;
    let body = api.purchase(PAYER, ONE_USDC);
    key.hold_next(2);
    let (one, two, ()) = tokio::join!(
        api.post_order(&app.key, Some("twice"), &body),
        api.post_order(&app.key, Some("twice"), &body),
        async {
            key.wait_held(2).await;
            key.release(1);
            wait_until("the first request's commit", || async {
                api.order_count().await == 1
            })
            .await;
            api.add_block_aged(CHAIN, STALE_BLOCK_AGE).await;
            key.release(1);
        }
    );
    verified_digest(&one.order());
    assert_eq!(two, one);
    assert_eq!(api.order_count().await, 1);
}

/// The reads' statement that reads the newest block waits on a lock the test holds, from when the
/// block is about 22 seconds old until it is 33 seconds old by the database's clock. The signer
/// fails every call, so a refusal that came after a signature was asked for would be
/// `signer_failed`.
#[tokio::test]
async fn a_block_read_that_waits_until_the_block_is_33_seconds_old_signs_nothing() {
    let (key, api, app) = engine().await;
    key.set_failing(true);
    let (_, time) = api.add_block_aged(CHAIN, STALL_START_AGE).await;
    let mut lock = api.db.superuser.begin().await.expect("begin");
    sqlx::query("LOCK TABLE block_fingerprints IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .expect("lock block_fingerprints");
    let body = api.purchase(PAYER, ONE_USDC);
    let (refused, ()) = tokio::join!(
        api.post_order(&app.key, Some("stalled-read"), &body),
        async {
            waiting_on(&api, "block_fingerprints").await;
            wait_for_age(&api, time, STALLED_AGE).await;
            lock.rollback().await.expect("unlock block_fingerprints");
        }
    );
    assert_eq!(refused.code(503), "chain_reader_behind");
    assert_eq!(api.order_count().await, 0);
}

/// The signed order's insert waits on a lock the test holds on the checkout contracts, from when
/// the newest block is about 22 seconds old until it is 33 seconds old by the database's clock:
/// the order is not stored.
#[tokio::test]
async fn an_insert_that_waits_until_the_newest_block_is_33_seconds_old_stores_nothing() {
    let (_key, api, app) = engine().await;
    let (_, time) = api.add_block_aged(CHAIN, STALL_START_AGE).await;
    let mut lock = api.db.superuser.begin().await.expect("begin");
    sqlx::query("LOCK TABLE checkout_contracts IN EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .expect("lock checkout_contracts");
    let body = api.purchase(PAYER, ONE_USDC);
    let (refused, ()) = tokio::join!(
        api.post_order(&app.key, Some("stalled-insert"), &body),
        async {
            waiting_on(&api, "checkout_contracts").await;
            wait_for_age(&api, time, STALLED_AGE).await;
            lock.rollback().await.expect("unlock checkout_contracts");
        }
    );
    assert_eq!(refused.code(503), "chain_reader_behind");
    assert_eq!(api.order_count().await, 0);
}

/// The database's clock stands still from the first read of the newest block to the second, at
/// 29.999999 seconds and then at exactly 30 seconds past the block: each purchase is signed and
/// stored. At 30.000001 seconds the purchase is refused and nothing is stored. The signer then
/// fails every call, so a refusal that came after a signature was asked for would be
/// `signer_failed`. A send reads the newest block in the same code as a purchase.
#[tokio::test]
async fn a_purchase_is_signed_at_a_newest_block_29_999999_or_30_000000_seconds_old_and_refused_unsigned_at_30_000001()
 {
    let (key, api, app) = engine().await;
    let (_, time) = api.add_block_aged(CHAIN, Duration::ZERO).await;
    stop_the_databases_clock(&api).await;
    let body = api.purchase(PAYER, ONE_USDC);
    for (request_id, age, stored) in [
        ("inside", AGE_INSIDE_BY_A_MICROSECOND, 1),
        ("exactly", AGE_OF_EXACTLY_30_SECONDS, 2),
    ] {
        set_clock(&api, time, age).await;
        let reply = api.post_order(&app.key, Some(request_id), &body).await;
        verified_digest(&reply.order());
        assert_eq!(api.order_count().await, stored, "{request_id}");
    }
    set_clock(&api, time, AGE_PAST_BY_A_MICROSECOND).await;
    key.set_failing(true);
    let refused = api.post_order(&app.key, Some("past"), &body).await;
    assert_eq!(refused.code(503), "chain_reader_behind");
    assert_eq!(api.order_count().await, 2);
}

/// The newest block is no time old by the database's clock at the first read. While the signer
/// holds the order, the test moves the clock to 29.999999 seconds, exactly 30 seconds, or
/// 30.000001 seconds past the block, then lets the signer on: the order is stored at the first
/// two, and at 30.000001 seconds it is refused and nothing is stored.
#[tokio::test]
async fn an_order_is_stored_when_its_newest_block_is_29_999999_or_30_000000_seconds_old_at_its_insert_and_not_at_30_000001()
 {
    let (key, api, app) = engine().await;
    let (_, time) = api.add_block_aged(CHAIN, Duration::ZERO).await;
    stop_the_databases_clock(&api).await;
    let body = api.purchase(PAYER, ONE_USDC);
    for (request_id, age, stored) in [
        ("inside", AGE_INSIDE_BY_A_MICROSECOND, 1),
        ("exactly", AGE_OF_EXACTLY_30_SECONDS, 2),
    ] {
        let reply = aged_while_signed(&api, &key, &app, request_id, &body, time, age).await;
        verified_digest(&reply.order());
        assert_eq!(api.order_count().await, stored, "{request_id}");
    }
    let refused = aged_while_signed(
        &api,
        &key,
        &app,
        "past",
        &body,
        time,
        AGE_PAST_BY_A_MICROSECOND,
    )
    .await;
    assert_eq!(refused.code(503), "chain_reader_behind");
    assert_eq!(api.order_count().await, 2);
}

/// Posts `body` with the database's clock at `block_time`, a block's time in Unix seconds, and
/// moves the clock to `age` past it while the signer holds the order.
async fn aged_while_signed(
    api: &TestApi,
    key: &ControlledKey,
    app: &TestApp,
    request_id: &str,
    body: &Value,
    block_time: u64,
    age: Duration,
) -> Reply {
    set_clock(api, block_time, Duration::ZERO).await;
    key.hold_next(1);
    let (reply, ()) = tokio::join!(api.post_order(&app.key, Some(request_id), body), async {
        key.wait_held(1).await;
        set_clock(api, block_time, age).await;
        key.release(1);
    });
    reply
}

/// Makes `clock_timestamp()` in the API's statements, in this test's database only, return the
/// time `set_clock` last set, to the microsecond, standing still in between. A function of that
/// name in the schema `test_clock` stands ahead of `pg_catalog` in the `search_path` of the API's
/// role in this database. The database's own functions pin their `search_path`, so they keep the
/// real clock. A connection takes its role's `search_path` when it opens, so the function ends the
/// role's open connections, and the pool opens new ones.
async fn stop_the_databases_clock(api: &TestApi) {
    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE SCHEMA test_clock; \
         CREATE TABLE test_clock.shown (unix_micros bigint NOT NULL); \
         INSERT INTO test_clock.shown VALUES (0); \
         CREATE FUNCTION test_clock.clock_timestamp() RETURNS timestamptz LANGUAGE sql VOLATILE \
             AS $$ SELECT 'epoch'::timestamptz + unix_micros * interval '1 microsecond' \
                   FROM test_clock.shown $$; \
         GRANT USAGE ON SCHEMA test_clock TO {HTTP_ROLE}; \
         GRANT SELECT ON test_clock.shown TO {HTTP_ROLE}; \
         DO $$ BEGIN EXECUTE format('ALTER ROLE {HTTP_ROLE} IN DATABASE %I \
             SET search_path = test_clock, pg_catalog, public', current_database()); END $$"
    )))
    .execute(&api.db.superuser)
    .await
    .expect("the test's clock");
    let ended: Vec<bool> = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid, $2) FROM pg_stat_activity \
         WHERE datname = current_database() AND usename = $1",
    )
    .bind(HTTP_ROLE)
    .bind(CONNECTION_END_WAIT_MS)
    .fetch_all(&api.db.superuser)
    .await
    .expect("end the API's connections");
    assert!(
        ended.iter().all(|&ended| ended),
        "a connection of the API's role did not close: {ended:?}"
    );
}

/// Sets the clock that `stop_the_databases_clock` stopped to `age` past `block_time`, a block's
/// time in Unix seconds.
async fn set_clock(api: &TestApi, block_time: u64, age: Duration) {
    let shown = Duration::from_secs(block_time) + age;
    sqlx::query("UPDATE test_clock.shown SET unix_micros = $1")
        .bind(i64::try_from(shown.as_micros()).expect("a time before 2^63 microseconds"))
        .execute(&api.db.superuser)
        .await
        .expect("set the test's clock");
}

/// Waits until the database's clock is `age` past `time`, a block's time in Unix seconds.
async fn wait_for_age(api: &TestApi, time: u64, age: Duration) {
    let until = i64::try_from(time + age.as_secs()).expect("a time before 2^63 seconds");
    wait_until(
        "the database's clock passing the block's age",
        || async move {
            sqlx::query_scalar("SELECT clock_timestamp() >= to_timestamp($1)")
                .bind(until)
                .fetch_one(&api.db.superuser)
                .await
                .expect("the database's clock")
        },
    )
    .await;
}
