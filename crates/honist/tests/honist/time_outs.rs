//! The HTTP role's time-outs: every connection of the HTTP pool runs with a `lock_timeout` and a
//! `statement_timeout`, the lock one shorter. A request whose statement waits for a lock fails
//! with the lock time-out, a request whose statement runs long fails with the statement time-out,
//! and the same request id gets its one order once the cause is gone. The worker role connections
//! that serve the payout pages run with the same time-outs. A session of either role in which
//! either time-out is not in force refuses the start.

use std::time::Duration;

use serde_json::Value;
use sqlx::{Connection, Executor, PgConnection};
use tokio::time::Instant;

use crate::support::engine::{Engine, field};
use crate::support::hook::Hook;
use crate::support::{App, Deployment, admin_options, post_order};

/// `honist run`'s `HTTP_LOCK_TIMEOUT` and `HTTP_STATEMENT_TIMEOUT`.
const HTTP_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const HTTP_STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a statement of the slow insert sleeps: twice the statement time-out.
const SLOW_INSERT: Duration = Duration::from_secs(10);
/// How long the test waits for a reply: past the statement time-out, short of the slow insert.
const REPLY_LIMIT: Duration = Duration::from_secs(8);
const SIGNED: u16 = 201;
const INTERNAL_ERROR: u16 = 500;
const REQUEST_ID: &str = "order-1";
/// HTTP 404: the payout page routes' answer for a page they do not find.
const PAGE_UNAVAILABLE: u16 = 404;
/// Hex digits of a page token after its `hp_` prefix.
const PAGE_TOKEN_HEX_DIGITS: usize = 64;

/// The text of each time-out's error.
const LOCK_TIMED_OUT: &str = "canceling statement due to lock timeout";
const STATEMENT_TIMED_OUT: &str = "canceling statement due to statement timeout";

async fn running() -> (Deployment, Engine, String, App) {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    (deployment, engine, address, app)
}

/// Posts the order of `REQUEST_ID` and returns its status, its reply, and how long it took. A
/// reply that does not come within `REPLY_LIMIT` fails the test.
async fn timed_order(address: &str, app: &App) -> (u16, Value, Duration) {
    let started = Instant::now();
    let (status, reply) = tokio::time::timeout(REPLY_LIMIT, post_order(address, app, REQUEST_ID))
        .await
        .unwrap_or_else(|_| panic!("no reply within {REPLY_LIMIT:?}: a statement ran unbounded"));
    (status, reply, started.elapsed())
}

/// The `error` field of each of the engine's events that has one.
fn database_errors(engine: &Engine) -> Vec<String> {
    engine
        .events()
        .iter()
        .map(|event| field(event, "error").to_owned())
        .filter(|error| !error.is_empty())
        .collect()
}

async fn orders_of(deployment: &Deployment) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM orders WHERE request_id = $1")
        .bind(REQUEST_ID)
        .fetch_one(&deployment.db.superuser)
        .await
        .expect("count")
}

#[tokio::test]
async fn an_order_that_waits_for_a_lock_fails_with_the_lock_time_out_and_succeeds_after() {
    let (deployment, engine, address, app) = running().await;
    let mut holder = PgConnection::connect_with(&admin_options().database(&deployment.db.name))
        .await
        .expect("connect");
    holder.execute("BEGIN").await.expect("begin");
    holder
        .execute("LOCK TABLE block_fingerprints IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock");

    let (status, reply, took) = timed_order(&address, &app).await;
    assert_eq!(status, INTERNAL_ERROR, "{reply}");
    assert!(
        took >= HTTP_LOCK_TIMEOUT && took < HTTP_STATEMENT_TIMEOUT,
        "the reply came after {took:?}, and the lock time-out is {HTTP_LOCK_TIMEOUT:?}"
    );
    let errors = database_errors(&engine);
    assert!(
        errors.iter().any(|error| error.contains(LOCK_TIMED_OUT)),
        "no lock time-out: {errors:?}"
    );
    assert_eq!(orders_of(&deployment).await, 0);

    holder.execute("ROLLBACK").await.expect("rollback");
    holder.close().await.expect("close");
    let (status, reply, _) = timed_order(&address, &app).await;
    assert_eq!(status, SIGNED, "{reply}");
    assert_eq!(orders_of(&deployment).await, 1);
    deployment.stop(engine).await;
}

#[tokio::test]
async fn an_order_whose_statement_runs_long_fails_with_the_statement_time_out_and_succeeds_after() {
    let (deployment, engine, address, app) = running().await;
    deployment
        .db
        .execute(&format!(
            "CREATE FUNCTION public.slow_insert() RETURNS trigger LANGUAGE plpgsql \
                 SET search_path = pg_catalog, public AS $$ \
             BEGIN PERFORM pg_sleep({}); RETURN NEW; END $$; \
             CREATE TRIGGER slow_insert BEFORE INSERT ON orders \
                 FOR EACH ROW EXECUTE FUNCTION public.slow_insert()",
            SLOW_INSERT.as_secs()
        ))
        .await;

    let (status, reply, took) = timed_order(&address, &app).await;
    assert_eq!(status, INTERNAL_ERROR, "{reply}");
    assert!(
        took >= HTTP_STATEMENT_TIMEOUT,
        "the reply came after {took:?}, before the statement time-out of \
         {HTTP_STATEMENT_TIMEOUT:?}"
    );
    let errors = database_errors(&engine);
    assert!(
        errors
            .iter()
            .any(|error| error.contains(STATEMENT_TIMED_OUT)),
        "no statement time-out: {errors:?}"
    );
    assert_eq!(orders_of(&deployment).await, 0);

    deployment
        .db
        .execute("DROP TRIGGER slow_insert ON orders")
        .await;
    let (status, reply, _) = timed_order(&address, &app).await;
    assert_eq!(status, SIGNED, "{reply}");
    assert_eq!(orders_of(&deployment).await, 1);
    deployment.stop(engine).await;
}

/// A login event trigger sets each time-out in turn to zero, its value when not in force, in
/// every session of the HTTP role, and then of the worker role, after the engine's startup
/// settings: the start refuses with the setting and the role named. This is what a connection
/// pooler that drops a session's startup settings leaves.
#[tokio::test]
async fn a_session_without_either_time_out_refuses_the_start() {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    for role in ["honist_http", "honist_worker"] {
        for setting in ["lock_timeout", "statement_timeout"] {
            eprintln!("the sessions of {role} run without {setting}");
            deployment
                .db
                .execute(&format!(
                    "CREATE FUNCTION public.drop_time_out() RETURNS event_trigger LANGUAGE plpgsql \
                     AS $$ \
                     BEGIN \
                         IF session_user = '{role}' THEN \
                             PERFORM set_config('{setting}', '0', false); \
                         END IF; \
                     END $$; \
                     CREATE EVENT TRIGGER drop_time_out ON login \
                         EXECUTE FUNCTION public.drop_time_out()"
                ))
                .await;
            let engine = deployment.refused("http_time_outs").await;
            let last = engine.events().pop().expect("event");
            let reason = field(&last, "reason");
            assert!(reason.starts_with(setting), "{last}");
            assert!(reason.contains(role), "{last}");
            deployment
                .db
                .execute("DROP EVENT TRIGGER drop_time_out; DROP FUNCTION public.drop_time_out()")
                .await;
        }
    }
}

/// A payout page request whose statement waits for a lock on `payout_pages` fails with the lock
/// time-out of the HTTP role, though a worker role connection serves it, and gets the answer of a
/// missing page once the lock is gone.
#[tokio::test]
async fn a_payout_page_request_that_waits_for_a_lock_fails_with_the_lock_time_out() {
    let (deployment, engine, address, _) = running().await;
    let mut holder = PgConnection::connect_with(&admin_options().database(&deployment.db.name))
        .await
        .expect("connect");
    holder.execute("BEGIN").await.expect("begin");
    holder
        .execute("LOCK TABLE payout_pages IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock");
    let body = serde_json::json!({
        "page": format!("hp_{}", "1".repeat(PAGE_TOKEN_HEX_DIGITS)),
        "address": "0x00000000000000000000000000000000000000aa",
    });
    let request = reqwest::Client::new()
        .post(format!("http://{address}/v1/payout-page/message"))
        .json(&body);

    let started = Instant::now();
    let reply = tokio::time::timeout(REPLY_LIMIT, request.try_clone().expect("request").send())
        .await
        .unwrap_or_else(|_| panic!("no reply within {REPLY_LIMIT:?}: a statement ran unbounded"))
        .expect("reply");
    let took = started.elapsed();
    assert_eq!(reply.status().as_u16(), INTERNAL_ERROR);
    assert!(
        took >= HTTP_LOCK_TIMEOUT && took < HTTP_STATEMENT_TIMEOUT,
        "the reply came after {took:?}, and the lock time-out is {HTTP_LOCK_TIMEOUT:?}"
    );
    let errors = database_errors(&engine);
    assert!(
        errors.iter().any(|error| error.contains(LOCK_TIMED_OUT)),
        "no lock time-out: {errors:?}"
    );

    holder.execute("ROLLBACK").await.expect("rollback");
    holder.close().await.expect("close");
    let reply = request.send().await.expect("reply");
    assert_eq!(reply.status().as_u16(), PAGE_UNAVAILABLE);
    deployment.stop(engine).await;
}
