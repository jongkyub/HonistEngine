//! The listener of `honist run`: a request head and a request body each get a bounded time to
//! arrive, SIGTERM lets a request in flight finish before the engine exits 0, and SIGINT stops the
//! engine as SIGTERM does.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::support::engine::field;
use crate::support::hook::Hook;
use crate::support::{App, CHAIN, Deployment, USDC};

/// `honist run`'s `HEAD_READ_TIMEOUT`.
const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// `honist run`'s `BODY_READ_TIMEOUT`.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How much later than its bound a connection may end on a machine running other tests.
const LATE_SLACK: Duration = Duration::from_secs(3);
/// How much earlier than its bound a connection may end: the timers count from moments a little
/// after the test's own clock starts.
const EARLY_SLACK: Duration = Duration::from_secs(1);
/// How long the test waits with half a body sent before it sends SIGTERM, and again after.
const SETTLE: Duration = Duration::from_millis(500);

async fn serving() -> (Deployment, App, crate::support::engine::Engine, String) {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    (deployment, app, engine, address)
}

fn purchase_body() -> String {
    serde_json::json!({
        "user_id": "user-1",
        "token": {"chain_id": CHAIN.get(), "address": USDC.to_checksum(None)},
        "amount": "1000000",
    })
    .to_string()
}

fn purchase_head(app: &App, body_len: usize) -> String {
    format!(
        "POST /v1/orders HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
         Authorization: Bearer {}\r\nIdempotency-Key: slow-1\r\n\
         Content-Type: application/json\r\nContent-Length: {body_len}\r\n\r\n",
        app.api_key
    )
}

/// Reads until the server closes the connection, and returns what it sent and when it closed.
async fn read_to_close(stream: &mut TcpStream, limit: Duration) -> (String, Instant) {
    let mut reply = Vec::new();
    tokio::time::timeout(limit, stream.read_to_end(&mut reply))
        .await
        .expect("the server kept the connection open")
        .expect("read");
    (String::from_utf8_lossy(&reply).into_owned(), Instant::now())
}

#[tokio::test]
async fn a_request_whose_body_never_comes_ends_within_the_bound() {
    let (deployment, app, engine, address) = serving().await;
    let mut stream = TcpStream::connect(&address).await.expect("connect");
    let started = Instant::now();
    stream
        .write_all(purchase_head(&app, purchase_body().len()).as_bytes())
        .await
        .expect("head");
    let (reply, closed) = read_to_close(&mut stream, BODY_READ_TIMEOUT + LATE_SLACK).await;
    let took = closed - started;
    assert!(
        took >= BODY_READ_TIMEOUT - EARLY_SLACK,
        "ended after {took:?}"
    );
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    deployment.stop(engine).await;
}

#[tokio::test]
async fn a_head_that_never_ends_ends_within_the_bound() {
    let (deployment, _, engine, address) = serving().await;
    let mut stream = TcpStream::connect(&address).await.expect("connect");
    let started = Instant::now();
    stream
        .write_all(b"POST /v1/orders HTTP/1.1\r\nHost: test\r\n")
        .await
        .expect("part of a head");
    let (_, closed) = read_to_close(&mut stream, HEAD_READ_TIMEOUT + LATE_SLACK).await;
    let took = closed - started;
    assert!(
        took >= HEAD_READ_TIMEOUT - EARLY_SLACK,
        "ended after {took:?}"
    );
    deployment.stop(engine).await;
}

#[tokio::test]
async fn sigterm_lets_a_request_in_flight_finish() {
    let (deployment, app, mut engine, address) = serving().await;
    let body = purchase_body();
    let (first, rest) = body.split_at(body.len() / 2);
    let mut stream = TcpStream::connect(&address).await.expect("connect");
    stream
        .write_all(purchase_head(&app, body.len()).as_bytes())
        .await
        .expect("head");
    stream.write_all(first.as_bytes()).await.expect("half");
    tokio::time::sleep(SETTLE).await;

    engine.signal("TERM");
    engine
        .wait_message(
            crate::support::SOON,
            "stopping: no new connection is accepted",
        )
        .await;
    tokio::time::sleep(SETTLE).await;
    assert!(
        TcpStream::connect(&address).await.is_err(),
        "the stopping engine accepted a new connection"
    );
    assert!(
        !engine.has_exited(),
        "the engine exited with a request in flight"
    );
    stream.write_all(rest.as_bytes()).await.expect("rest");
    let (reply, _) = read_to_close(&mut stream, crate::support::SOON).await;
    assert!(reply.starts_with("HTTP/1.1 201"), "{reply}");
    let status = engine.exit(crate::support::engine::COMMAND_LIMIT).await;
    deployment.markers.assert_absent(&engine);
    assert!(status.success(), "exit {status}");
}

#[tokio::test]
async fn sigint_stops_the_engine_with_success() {
    let (deployment, _, mut engine, _) = serving().await;
    engine.signal("INT");
    let stopping = engine
        .wait_message(
            crate::support::SOON,
            "stopping: no new connection is accepted",
        )
        .await;
    assert_eq!(field(&stopping, "signal"), "SIGINT");
    let status = engine.exit(crate::support::engine::COMMAND_LIMIT).await;
    deployment.markers.assert_absent(&engine);
    assert!(status.success(), "exit {status}");
}
