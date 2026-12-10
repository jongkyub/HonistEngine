//! An attempt that panics. The test's `tracing` subscriber panics inside the event an attempt
//! raises when its app's secret does not open (`panic_on_alert`), so that attempt's task panics
//! where a bug in the attempt would, and the source has no hook for the test.

use std::time::Duration;

use honist_dispatch::DispatchError;

use crate::support::{
    Behavior, Receiver, Refuse, SECRET_ALERT, TestDb, TestKey, add_app, add_message,
    panic_on_alert, wait_until,
};

const BODY: &str = "{\"type\":\"wallet_linked\"}";
const OK: u16 = 200;
/// How long a test waits for what should take well under a second.
const QUICK: Duration = Duration::from_secs(5);

fn is_panic(result: &Result<impl std::fmt::Debug, DispatchError>) -> bool {
    matches!(result, Err(DispatchError::Task(error)) if error.is_panic())
}

#[tokio::test(flavor = "current_thread")]
async fn a_poll_with_an_attempt_that_panics_returns_the_task_error_even_beside_a_database_error() {
    let _guard = panic_on_alert(SECRET_ALERT);
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(OK)).await;
    // Its secret is sealed under another key, so its attempt raises the secret alert and panics.
    let panicking = add_app(&db, &TestKey::random(), &receiver.url()).await;
    let healthy = add_app(&db, &key, &receiver.url()).await;
    let panicking_message = add_message(&db, panicking.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    let polled = dispatcher.poll().await;
    assert!(is_panic(&polled), "a panicking attempt alone: {polled:?}");

    // The same poll also makes an attempt whose record the database refuses.
    db.make_due(panicking_message).await;
    add_message(&db, healthy.id, BODY).await;
    db.refuse_writes(Refuse::Records).await;
    let polled = dispatcher.poll().await;
    assert!(
        is_panic(&polled),
        "a panicking attempt beside a database error: {polled:?}"
    );
    assert_eq!(db.refused_writes().await, 1);
    assert_eq!(receiver.count(), 1);
    db.allow_writes().await;
}

/// After the panic the test adds a message for the next poll, so a `run` that went on polling
/// delivers it, and one that returned does not.
#[tokio::test(flavor = "current_thread")]
async fn run_returns_the_task_error_when_an_attempt_panics() {
    let _guard = panic_on_alert(SECRET_ALERT);
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(OK)).await;
    let panicking = add_app(&db, &TestKey::random(), &receiver.url()).await;
    let healthy = add_app(&db, &key, &receiver.url()).await;
    let panicking_message = add_message(&db, panicking.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    let run = tokio::spawn(async move { dispatcher.run().await });
    wait_until("the panicking message claimed", QUICK, || async {
        db.message(panicking_message).await.attempts == 1
    })
    .await;
    let later = add_message(&db, healthy.id, BODY).await;
    wait_until(
        "run returned or delivered the later message",
        QUICK,
        || async { run.is_finished() || db.message(later).await.delivered_at.is_some() },
    )
    .await;

    assert!(
        run.is_finished(),
        "run went on polling after an attempt panicked"
    );
    let ran = run.await.expect("run's task");
    assert!(is_panic(&ran), "{ran:?}");
    assert_eq!(receiver.count(), 0);
}
