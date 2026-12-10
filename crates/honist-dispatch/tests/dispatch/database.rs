//! A database error under the dispatcher. In the first two tests the record of one attempt fails
//! while another attempt of the same poll is still in flight: the test holds the message's row
//! locked, lets its reply come, waits until the record waits on that lock, and ends every session
//! of the dispatcher's role, so the record fails with the error the server sends a session it
//! ends. In the others the database refuses the dispatcher's claims or its records with an error
//! (`TestDb::refuse_writes`).

use std::time::Duration;

use honist_dispatch::{DispatchError, MAX_IN_FLIGHT, MAX_IN_FLIGHT_PER_APP};
use tracing::Level;
use uuid::Uuid;

use crate::support::{
    Behavior, Captured, CapturedEvent, DATABASE_ALERT, Receiver, Refuse, TestDb, TestKey, add_app,
    add_message, seconds, wait_until,
};

const BODY: &str = "{\"type\":\"wallet_linked\"}";
const OK: u16 = 200;
const SERVER_ERROR: u16 = 500;
/// One attempt's bound, from `docs/requirements.md` (appendix line "Webhooks").
const TIME_BOUND_SECONDS: i64 = 15;
/// How long a test waits for what should take well under a second.
const QUICK: Duration = Duration::from_secs(5);
/// What Postgres tells a session it ends with `pg_terminate_backend`.
const ENDED_SESSION: &str = "terminating connection due to administrator command";

/// The place of `event_id`'s request among those the server received.
fn place(receiver: &Receiver, event_id: Uuid) -> usize {
    let id = event_id.to_string();
    receiver
        .requests()
        .iter()
        .position(|request| request.header("webhook-id") == id)
        .unwrap_or_else(|| panic!("no request for {id}"))
}

/// Lets the held request of `event_id` reply 200 and makes the record of that reply fail.
async fn fail_the_record_of(db: &TestDb, receiver: &Receiver, event_id: Uuid) {
    let mut holder = db.superuser.begin().await.expect("begin");
    sqlx::query("SELECT FROM messages WHERE event_id = $1 FOR UPDATE")
        .bind(event_id)
        .execute(&mut *holder)
        .await
        .expect("lock the row");
    receiver.release(place(receiver, event_id), OK);
    wait_until("the record waits on the row lock", QUICK, || async {
        db.worker_lock_waits().await == 1
    })
    .await;
    db.end_worker_sessions().await;
    holder.rollback().await.expect("rollback");
}

/// The message has one attempt, is not delivered, and stays leased: the 2xx of its attempt was
/// not recorded, and it goes out again when the lease ends.
async fn assert_leased_and_undelivered(db: &TestDb, event_id: Uuid) {
    let row = db.message(event_id).await;
    assert_eq!((row.attempts, row.delivered_at), (1, None));
    assert!(row.next_attempt_at - db.now_micros().await > seconds(TIME_BOUND_SECONDS));
}

/// The events `run` raised for database errors so far.
fn database_alerts(captured: &Captured) -> Vec<CapturedEvent> {
    captured
        .all()
        .into_iter()
        .filter(|event| event.fields.get("alert").map(String::as_str) == Some(DATABASE_ALERT))
        .collect()
}

async fn delivered(db: &TestDb, event_ids: &[Uuid]) -> bool {
    for event_id in event_ids {
        if db.message(*event_id).await.delivered_at.is_none() {
            return false;
        }
    }
    true
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_that_arrives_while_another_attempts_record_fails_is_recorded() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Hold).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let failing = add_message(&db, app.id, BODY).await;
    let accepted = add_message(&db, app.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    let poll = tokio::spawn(async move { dispatcher.poll().await });
    receiver.wait_for(2, QUICK).await;
    fail_the_record_of(&db, &receiver, failing).await;
    // The other attempt of the poll is still in flight, and its reply comes now.
    receiver.release(place(&receiver, accepted), OK);
    let polled = poll.await.expect("task");

    assert!(
        matches!(&polled, Err(DispatchError::Database(_))),
        "{polled:?}"
    );
    let row = db.message(accepted).await;
    assert_eq!(row.attempts, 1);
    assert!(row.delivered_at.is_some(), "the 2xx was not recorded");
    assert_leased_and_undelivered(&db, failing).await;
}

#[tokio::test(flavor = "current_thread")]
async fn run_alerts_on_a_database_error_goes_on_and_delivers_every_message() {
    let (captured, _guard) = Captured::start();
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Hold).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let failing = add_message(&db, app.id, BODY).await;
    let accepted = add_message(&db, app.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    let run = tokio::spawn(async move { dispatcher.run().await });
    receiver.wait_for(2, QUICK).await;
    fail_the_record_of(&db, &receiver, failing).await;
    receiver.release(place(&receiver, accepted), OK);
    wait_until("the database alert", QUICK, || async {
        !database_alerts(&captured).is_empty()
    })
    .await;
    let alert = &database_alerts(&captured)[0];
    assert_eq!(alert.level, Level::ERROR);
    assert!(alert.field("error").contains(ENDED_SESSION), "{alert}");
    assert!(!run.is_finished(), "run returned on a database error");
    assert!(db.message(accepted).await.delivered_at.is_some());
    assert_leased_and_undelivered(&db, failing).await;

    // The sessions work again, and the message whose record failed goes out when its lease ends.
    receiver.set(Behavior::Status(OK));
    db.make_due(failing).await;
    wait_until(
        "the message whose record failed delivered",
        QUICK,
        || async { db.message(failing).await.delivered_at.is_some() },
    )
    .await;
    assert!(!run.is_finished(), "run returned");
    run.abort();
    let requests = receiver.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].header("webhook-id"), failing.to_string());
}

#[tokio::test]
async fn a_refused_claim_and_a_refused_record_of_a_failed_attempt_each_end_the_poll_with_it() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(SERVER_ERROR)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    db.refuse_writes(Refuse::Claims).await;
    let polled = dispatcher.poll().await;
    assert!(
        matches!(&polled, Err(DispatchError::Database(_))),
        "a refused claim: {polled:?}"
    );
    assert_eq!(db.refused_writes().await, 1);
    assert_eq!(receiver.count(), 0);
    assert_eq!(db.message(event_id).await.attempts, 0);
    db.allow_writes().await;

    db.refuse_writes(Refuse::Records).await;
    let polled = dispatcher.poll().await;
    assert!(
        matches!(&polled, Err(DispatchError::Database(_))),
        "a refused record of a failed attempt: {polled:?}"
    );
    assert_eq!(db.refused_writes().await, 2);
    assert_eq!(receiver.count(), 1);
    // The failure was not recorded, so the message stays leased instead of due again at once.
    assert_leased_and_undelivered(&db, event_id).await;
    db.allow_writes().await;
}

/// Each outage ends when the test lets writes through again and the messages it held back are
/// delivered. By then every poll that met a refused write has ended, so its alert is in.
#[tokio::test(flavor = "current_thread")]
async fn run_alerts_once_for_each_poll_that_meets_a_database_error_in_every_outage() {
    let (captured, _guard) = Captured::start();
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(SERVER_ERROR)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let first = [
        add_message(&db, app.id, BODY).await,
        add_message(&db, app.id, BODY).await,
    ];
    let dispatcher = db.dispatcher(&key).await;

    // The first outage: run's first poll makes both attempts, both fail, and the database refuses
    // both records.
    db.refuse_writes(Refuse::Records).await;
    let run = tokio::spawn(async move { dispatcher.run().await });
    wait_until("both records refused", QUICK, || async {
        db.refused_writes().await == 2
    })
    .await;
    db.allow_writes().await;
    receiver.set(Behavior::Status(OK));
    for event_id in first {
        db.make_due(event_id).await;
    }
    wait_until("the first outage's messages delivered", QUICK, || async {
        delivered(&db, &first).await
    })
    .await;
    let alerts = database_alerts(&captured);
    assert_eq!(alerts.len(), 1, "after one poll met two errors: {alerts:?}");

    // The second outage, after the recovery: the database refuses each claim, so every poll in it
    // meets one error.
    db.refuse_writes(Refuse::Claims).await;
    let second = add_message(&db, app.id, BODY).await;
    wait_until("a claim refused", QUICK, || async {
        db.refused_writes().await > 2
    })
    .await;
    db.allow_writes().await;
    let refused_claims = db.refused_writes().await - 2;
    wait_until("the second outage's message delivered", QUICK, || async {
        delivered(&db, &[second]).await
    })
    .await;
    let alerts = database_alerts(&captured);
    assert_eq!(
        i64::try_from(alerts.len()).expect("count"),
        1 + refused_claims,
        "after {refused_claims} polls of the second outage met an error each: {alerts:?}"
    );
    for alert in &alerts {
        assert_eq!(alert.level, Level::ERROR, "{alert}");
        assert_eq!(alert.field("alert"), DATABASE_ALERT);
    }
    assert!(!run.is_finished(), "run returned");
    run.abort();
}

/// Every record is refused until the dispatcher has met more database errors in attempts than
/// it has slots. Each error ends its attempt only, and the slot goes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_more_database_errors_than_slots_a_poll_still_fills_every_slot() {
    // One app more than the total bound holds at the per-app bound, each with its bound due.
    const APPS: usize = MAX_IN_FLIGHT / MAX_IN_FLIGHT_PER_APP + 1;
    const MESSAGES: usize = APPS * MAX_IN_FLIGHT_PER_APP;
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(OK)).await;
    let mut apps = Vec::new();
    for n in 0..APPS {
        let name = format!("app-{n}");
        let app = add_app(&db, &key, &receiver.url_for(&name)).await;
        for _ in 0..MAX_IN_FLIGHT_PER_APP {
            add_message(&db, app.id, BODY).await;
        }
        apps.push((name, app));
    }
    let dispatcher = db.dispatcher(&key).await;

    // The first poll fills every slot and the second takes the rest: each attempt is accepted,
    // and the database refuses its record.
    db.refuse_writes(Refuse::Records).await;
    let first = dispatcher.poll().await;
    assert!(
        matches!(&first, Err(DispatchError::Database(_))),
        "{first:?}"
    );
    let second = dispatcher.poll().await;
    let errors = db.refused_writes().await;
    db.allow_writes().await;
    let sent_before = receiver.count();

    // The messages of all apps but the last come due again: as many as there are slots.
    let refilled: Vec<Uuid> = apps[..APPS - 1]
        .iter()
        .map(|(_, app)| app.id.as_uuid())
        .collect();
    sqlx::query("UPDATE messages SET next_attempt_at = now() WHERE app_id = ANY($1)")
        .bind(&refilled)
        .execute(&db.worker)
        .await
        .expect("due again");
    let made = dispatcher.poll().await.expect("poll");
    assert_eq!(
        made, MAX_IN_FLIGHT,
        "the attempts of one poll after {errors} database errors in attempts"
    );
    let requests = receiver.requests();
    for (name, _) in &apps[..APPS - 1] {
        let path = format!("/{name}");
        let sent = requests[sent_before..]
            .iter()
            .filter(|request| request.path == path)
            .count();
        assert_eq!(sent, MAX_IN_FLIGHT_PER_APP, "{name}");
    }

    // The errors above did happen: every message's record was refused once, over two polls.
    assert!(
        matches!(&second, Err(DispatchError::Database(_))),
        "{second:?}"
    );
    assert_eq!(errors, i64::try_from(MESSAGES).expect("count"));
    assert_eq!(sent_before, MESSAGES);
}
