//! Replies that do not accept a message, and the time bound of one attempt.

use std::time::{Duration, Instant};

use crate::support::{
    Behavior, Captured, FAILING_ALERT, Receiver, TestDb, TestKey, add_app, add_message,
    refusing_url, seconds,
};

const BODY: &str = "{\"type\":\"wallet_linked\"}";

/// One attempt's bound, from `docs/requirements.md` (appendix line "Webhooks").
const TIME_BOUND: Duration = Duration::from_secs(15);
/// How long after the bound an attempt that met it may end, its record included.
const SLACK: Duration = Duration::from_secs(2);
/// Well under the bound: how long an attempt that needs no waiting may take.
const QUICK: Duration = Duration::from_secs(5);
/// A claim leases its message for four time bounds.
const LEASE_SECONDS: i64 = 60;
/// How far the database's clock runs ahead of the host's in the test of a wrong host clock: far
/// more than a lease, so a lease counted from the host's clock ends long before the database's
/// now.
const DATABASE_CLOCK_AHEAD: Duration = Duration::from_secs(3600);
/// The attempt before the first one that alerts.
const ATTEMPTS_BEFORE_ALERTING: i32 = 4;

/// The message is not delivered, has one attempt, and is due again now, since the wait after a
/// first failed attempt is 0 s. A claim that was never recorded would leave it leased instead,
/// due only after more than the time bound. The test then moves the message a day ahead, so the
/// next case's poll finds only its own message.
async fn assert_failed_once(db: &TestDb, event_id: uuid::Uuid, case: &str) {
    let row = db.message(event_id).await;
    assert_eq!(row.attempts, 1, "{case}");
    assert_eq!(row.delivered_at, None, "{case}");
    assert!(
        row.next_attempt_at <= db.now_micros().await,
        "{case}: not due again at once"
    );
    sqlx::query(
        "UPDATE messages SET next_attempt_at = now() + interval '1 day' WHERE event_id = $1",
    )
    .bind(event_id)
    .execute(&db.worker)
    .await
    .expect("move ahead");
}

#[tokio::test]
async fn a_reply_that_is_not_2xx_or_no_reply_leaves_the_message_undelivered() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let target = Receiver::start(Behavior::Status(200)).await;
    let dispatcher = db.dispatcher(&key).await;
    let cases = [
        ("500", Behavior::Status(500)),
        ("404", Behavior::Status(404)),
        ("301", Behavior::Redirect(301, target.url())),
        ("302", Behavior::Redirect(302, target.url())),
        ("303", Behavior::Redirect(303, target.url())),
        ("307", Behavior::Redirect(307, target.url())),
        ("308", Behavior::Redirect(308, target.url())),
        ("closed connection", Behavior::Close),
    ];
    for (case, behavior) in cases {
        let close = matches!(behavior, Behavior::Close);
        let receiver = Receiver::start(behavior).await;
        let app = add_app(&db, &key, &receiver.url()).await;
        let event_id = add_message(&db, app.id, BODY).await;
        let polled = tokio::time::timeout(QUICK, dispatcher.poll())
            .await
            .unwrap_or_else(|_| panic!("{case}: the attempt did not end"));
        assert_eq!(polled.expect("poll"), 1, "{case}");
        assert_eq!(receiver.count(), usize::from(!close), "{case}");
        assert_failed_once(&db, event_id, case).await;
    }

    let app = add_app(&db, &key, &refusing_url().await).await;
    let event_id = add_message(&db, app.id, BODY).await;
    assert_eq!(dispatcher.poll().await.expect("poll"), 1);
    assert_failed_once(&db, event_id, "refused connection").await;

    assert_eq!(target.count(), 0, "a redirect was followed");
}

#[tokio::test]
async fn each_reply_status_accepts_the_message_only_when_it_is_2xx() {
    const STATUSES: [(u16, bool); 12] = [
        (200, true),
        (204, true),
        (299, true),
        (300, false),
        (304, false),
        (308, false),
        (400, false),
        (404, false),
        (410, false),
        (429, false),
        (500, false),
        (503, false),
    ];
    let db = TestDb::new().await;
    let key = TestKey::random();
    let dispatcher = db.dispatcher(&key).await;
    for (status, accepted) in STATUSES {
        let case = format!("status {status}");
        let receiver = Receiver::start(Behavior::Status(status)).await;
        let app = add_app(&db, &key, &receiver.url()).await;
        let event_id = add_message(&db, app.id, BODY).await;
        assert_eq!(dispatcher.poll().await.expect("poll"), 1, "{case}");
        assert_eq!(receiver.count(), 1, "{case}");
        if accepted {
            let row = db.message(event_id).await;
            assert!(row.delivered_at.is_some(), "{case}: not delivered");
        } else {
            assert_failed_once(&db, event_id, &case).await;
        }
    }
}

/// A server that sends its reply's head one byte per second and one that never replies: the
/// attempt at each ends between the time bound and `SLACK` after it, counted from the claim on
/// the database's clock to the record's.
#[tokio::test]
async fn an_attempt_ends_within_two_seconds_after_the_time_bound_however_the_server_stalls() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let dripping = Receiver::start(Behavior::DripHead).await;
    let hanging = Receiver::start(Behavior::Hang).await;
    let mut stalled = Vec::new();
    for receiver in [&dripping, &hanging] {
        let app = add_app(&db, &key, &receiver.url()).await;
        stalled.push(add_message(&db, app.id, BODY).await);
    }
    let dispatcher = db.dispatcher(&key).await;

    let before_claim = db.now_micros().await;
    let started = Instant::now();
    let polled = tokio::time::timeout(TIME_BOUND + SLACK, dispatcher.poll())
        .await
        .expect("each attempt ends within its time bound and the slack");
    let took = started.elapsed();
    assert_eq!(polled.expect("poll"), 2);
    assert!(took >= TIME_BOUND, "ended after {took:?}");
    assert_eq!(hanging.count(), 1);
    let bound = i64::try_from(TIME_BOUND.as_micros()).expect("micros");
    let slack = i64::try_from(SLACK.as_micros()).expect("micros");
    for (case, event_id) in ["one byte per second", "no reply"].into_iter().zip(stalled) {
        let row = db.message(event_id).await;
        assert_eq!((row.attempts, row.delivered_at), (1, None), "{case}");
        // The wait after a first failed attempt is 0 s, so the row is due at its record.
        let ended = row.next_attempt_at - before_claim;
        assert!(
            (bound..=bound + slack).contains(&ended),
            "{case}: the attempt ended {ended} µs after the claim"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_server_with_a_self_signed_certificate_is_a_failed_attempt_and_gets_no_request() {
    let (captured, _guard) = Captured::start();
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start_self_signed(Behavior::Status(200)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    assert!(receiver.url().starts_with("https://"));
    let event_id = add_message(&db, app.id, BODY).await;
    // The attempt alerts, so its error shows why it failed.
    sqlx::query("UPDATE messages SET attempts = $2 WHERE event_id = $1")
        .bind(event_id)
        .bind(ATTEMPTS_BEFORE_ALERTING)
        .execute(&db.worker)
        .await
        .expect("attempts");

    assert_eq!(db.dispatcher(&key).await.poll().await.expect("poll"), 1);

    assert_eq!(receiver.count(), 0, "the server received the request");
    let row = db.message(event_id).await;
    assert_eq!(row.delivered_at, None);
    let alerts = captured.take_alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0].field("alert"), FAILING_ALERT);
    assert!(
        alerts[0].field("error").contains("certificate"),
        "{}",
        alerts[0]
    );
}

#[tokio::test]
async fn a_2xx_reply_with_an_endless_body_is_delivered_without_reading_the_body() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::EndlessBody(200)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;

    let polled = tokio::time::timeout(QUICK, db.dispatcher(&key).await.poll())
        .await
        .expect("the attempt does not wait for the body");
    assert_eq!(polled.expect("poll"), 1);
    let row = db.message(event_id).await;
    assert_eq!(row.attempts, 1);
    assert!(row.delivered_at.is_some());
}

/// The attempt is recorded as failed as soon as the 500's head arrives, counted from the claim on
/// the database's clock to the record's: a dispatcher that read the body would wait out the time
/// bound first.
#[tokio::test]
async fn a_500_reply_with_an_endless_body_is_a_failed_attempt_well_before_the_time_bound() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::EndlessBody(500)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    let before_claim = db.now_micros().await;
    let polled = tokio::time::timeout(TIME_BOUND + SLACK, dispatcher.poll())
        .await
        .expect("the attempt ends within its time bound and the slack");
    assert_eq!(polled.expect("poll"), 1);
    assert_eq!(receiver.count(), 1);
    let row = db.message(event_id).await;
    assert_eq!((row.attempts, row.delivered_at), (1, None));
    // The wait after a first failed attempt is 0 s, so the row is due at its record.
    let recorded = row.next_attempt_at - before_claim;
    let quick = i64::try_from(QUICK.as_micros()).expect("micros");
    assert!(
        recorded < quick,
        "the failed attempt was recorded {recorded} µs after the claim, which is not well before \
         the {TIME_BOUND:?} bound"
    );
}

#[tokio::test]
async fn a_claim_leases_the_message_for_sixty_seconds_from_the_databases_now() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Hold).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    let before_claim = db.now_micros().await;
    let poll = tokio::spawn(async move { dispatcher.poll().await });
    receiver.wait_for(1, QUICK).await;
    let after_claim = db.now_micros().await;
    let row = db.message(event_id).await;
    assert_eq!(row.attempts, 1);
    assert_eq!(row.delivered_at, None, "delivered before the reply");
    // The claim's `now()` lies between the two clock reads.
    let lease = seconds(LEASE_SECONDS);
    assert!(
        (before_claim + lease..=after_claim + lease).contains(&row.next_attempt_at),
        "leased until {} µs after the claim began",
        row.next_attempt_at - before_claim
    );

    receiver.release(0, 200);
    assert_eq!(poll.await.expect("task").expect("poll"), 1);
    assert!(db.message(event_id).await.delivered_at.is_some());
}

/// The dispatcher's sessions read a database clock an hour ahead of the host's, so the host's
/// clock is an hour wrong as the database sees it. The lease still ends 60 seconds after the
/// claim by the database's clock.
#[tokio::test]
async fn a_claim_leases_by_the_databases_clock_while_the_hosts_clock_is_an_hour_behind() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Hold).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;
    let dispatcher = db
        .dispatcher_with_clock_ahead(&key, DATABASE_CLOCK_AHEAD)
        .await;
    let ahead = i64::try_from(DATABASE_CLOCK_AHEAD.as_micros()).expect("micros");

    let before_claim = db.now_micros().await + ahead;
    let poll = tokio::spawn(async move { dispatcher.poll().await });
    receiver.wait_for(1, QUICK).await;
    let after_claim = db.now_micros().await + ahead;
    let row = db.message(event_id).await;
    assert_eq!(row.attempts, 1);
    let lease = seconds(LEASE_SECONDS);
    assert!(
        (before_claim + lease..=after_claim + lease).contains(&row.next_attempt_at),
        "leased until {} s after the claim by the database's clock",
        (row.next_attempt_at - before_claim) / seconds(1)
    );

    receiver.release(0, 200);
    assert_eq!(poll.await.expect("task").expect("poll"), 1);
}
