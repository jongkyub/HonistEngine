//! A message whose app server keeps failing, walked through every step of the retry schedule by
//! moving `next_attempt_at` in the database.

use tracing::Level;
use uuid::Uuid;

use crate::support::{
    Behavior, Captured, FAILING_ALERT, Receiver, TestDb, TestKey, add_app, add_message,
    refusing_url, seconds, unix_now, verify,
};

const BODY: &str = "{\"type\":\"wallet_linked\", \"user_id\":\"user-1\"}\n";
const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;

/// The wait after each failed attempt in `docs/requirements.md` (appendix line "Webhooks"),
/// written out here rather than read from the code: attempt n is followed by entry n - 1.
const TABLE: [i64; 10] = [
    0,
    5,
    5 * MINUTE,
    30 * MINUTE,
    2 * HOUR,
    5 * HOUR,
    10 * HOUR,
    14 * HOUR,
    20 * HOUR,
    24 * HOUR,
];
/// Past the table: 24 hours plus a jitter of at most an hour, after every attempt.
const DAILY: (i64, i64) = (24 * HOUR, 25 * HOUR);
/// Attempts past the end of the table that the walk also makes.
const PAST_THE_TABLE: usize = 4;
/// The first attempt after the 30-minute wait, from which each failed attempt alerts.
const FIRST_ALERTING_ATTEMPT: usize = 5;
const STATUS: u16 = 500;
/// How the operating system describes a refused connection, in the text `std::io::Error` shows.
const REFUSED: &str = "Connection refused";

#[tokio::test(flavor = "current_thread")]
async fn a_failing_server_gets_the_same_message_at_every_step_of_the_schedule() {
    let (captured, _guard) = Captured::start();
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(STATUS)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    for attempt in 1..=TABLE.len() + PAST_THE_TABLE {
        if attempt > 1 {
            db.make_due(event_id).await;
        }
        let db_before = db.now_micros().await;
        let before = unix_now();
        assert_eq!(
            dispatcher.poll().await.expect("poll"),
            1,
            "attempt {attempt}"
        );
        let after = unix_now();
        let db_after = db.now_micros().await;

        let requests = receiver.requests();
        assert_eq!(requests.len(), attempt);
        let request = &requests[attempt - 1];
        assert_eq!(request.header("webhook-id"), event_id.to_string());
        assert_eq!(request.body, BODY.as_bytes(), "attempt {attempt}");
        let timestamp: u64 = request
            .header("webhook-timestamp")
            .parse()
            .expect("seconds");
        assert!(
            before <= timestamp && timestamp <= after,
            "attempt {attempt}: {timestamp}"
        );
        verify(&app.secret, request).unwrap_or_else(|e| panic!("attempt {attempt}: {e}"));

        let row = db.message(event_id).await;
        assert_eq!(row.attempts, i32::try_from(attempt).expect("count"));
        assert_eq!(row.delivered_at, None);
        let (shortest, longest) = TABLE.get(attempt - 1).map_or(DAILY, |wait| (*wait, *wait));
        // The record's transaction started between the two clock reads.
        assert!(
            row.next_attempt_at >= db_before + seconds(shortest)
                && row.next_attempt_at <= db_after + seconds(longest),
            "attempt {attempt}: due {} µs after the attempt began, expected {shortest} to {longest} s",
            row.next_attempt_at - db_before
        );

        let alerts = captured.take_alerts();
        if attempt < FIRST_ALERTING_ATTEMPT {
            assert!(alerts.is_empty(), "attempt {attempt}: {alerts:?}");
            continue;
        }
        assert_eq!(alerts.len(), 1, "attempt {attempt}: {alerts:?}");
        let alert = &alerts[0];
        assert_eq!(alert.level, Level::ERROR);
        assert_eq!(alert.field("alert"), FAILING_ALERT);
        assert_eq!(alert.field("app"), app.id.as_uuid().to_string());
        assert_eq!(alert.field("event_id"), event_id.to_string());
        assert_eq!(alert.field("attempts"), attempt.to_string());
        assert_eq!(alert.field("status"), STATUS.to_string());
    }
}

/// Sets the message's attempt count, as if that many attempts had failed already.
async fn set_attempts(db: &TestDb, event_id: Uuid, attempts: i32) {
    sqlx::query("UPDATE messages SET attempts = $2 WHERE event_id = $1")
        .bind(event_id)
        .bind(attempts)
        .execute(&db.worker)
        .await
        .expect("attempts");
}

#[tokio::test(flavor = "current_thread")]
async fn a_message_far_past_the_table_is_claimed_fails_waits_a_day_and_its_jitter_and_alerts() {
    const ATTEMPTS_MADE: [i32; 3] = [20, 1_000, 1_000_000];
    let (captured, _guard) = Captured::start();
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(STATUS)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    for (place, made) in ATTEMPTS_MADE.into_iter().enumerate() {
        set_attempts(&db, event_id, made).await;
        db.make_due(event_id).await;
        let db_before = db.now_micros().await;
        assert_eq!(dispatcher.poll().await.expect("poll"), 1, "after {made}");
        let db_after = db.now_micros().await;

        assert_eq!(receiver.count(), place + 1, "after {made}: not sent");
        let row = db.message(event_id).await;
        assert_eq!(row.attempts, made + 1);
        assert_eq!(row.delivered_at, None, "after {made}: delivered");
        let (shortest, longest) = DAILY;
        assert!(
            row.next_attempt_at >= db_before + seconds(shortest)
                && row.next_attempt_at <= db_after + seconds(longest),
            "after {made}: due {} µs after the attempt began",
            row.next_attempt_at - db_before
        );
        let alerts = captured.take_alerts();
        assert_eq!(alerts.len(), 1, "after {made}: {alerts:?}");
        assert_eq!(alerts[0].field("alert"), FAILING_ALERT);
        assert_eq!(alerts[0].field("attempts"), (made + 1).to_string());
        assert_eq!(alerts[0].field("status"), STATUS.to_string());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_alert_for_a_refused_connection_names_the_cause() {
    let (captured, _guard) = Captured::start();
    let db = TestDb::new().await;
    let key = TestKey::random();
    let url = refusing_url().await;
    let app = add_app(&db, &key, &url).await;
    let event_id = add_message(&db, app.id, BODY).await;
    // Attempts 1 to 4 have failed already.
    set_attempts(
        &db,
        event_id,
        i32::try_from(FIRST_ALERTING_ATTEMPT - 1).expect("count"),
    )
    .await;

    assert_eq!(db.dispatcher(&key).await.poll().await.expect("poll"), 1);

    let alerts = captured.take_alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    let alert = &alerts[0];
    assert_eq!(alert.field("alert"), FAILING_ALERT);
    assert_eq!(alert.field("app"), app.id.as_uuid().to_string());
    assert_eq!(alert.field("event_id"), event_id.to_string());
    assert_eq!(alert.field("attempts"), FIRST_ALERTING_ATTEMPT.to_string());
    // The operating system's own words for the cause, under the HTTP client's.
    assert!(
        alert.field("error").contains(REFUSED),
        "{}",
        alert.field("error")
    );
    assert!(
        !alert.field("error").contains(&url),
        "the alert quotes the webhook URL"
    );
}
