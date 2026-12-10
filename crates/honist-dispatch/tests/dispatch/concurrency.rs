//! Dispatchers that run at the same moment, a dispatcher that stops mid-attempt, and app servers
//! that hang while other apps' messages wait.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use honist_dispatch::{MAX_IN_FLIGHT, MAX_IN_FLIGHT_PER_APP};

use crate::support::{
    Behavior, Receiver, TestApp, TestDb, TestKey, add_app, add_message, seconds, verify, wait_until,
};

const BODY: &str = "{\"type\":\"wallet_linked\"}";
/// One attempt's bound, from `docs/requirements.md` (appendix line "Webhooks").
const TIME_BOUND_SECONDS: i64 = 15;
/// How long a test waits for what should take well under a second.
const QUICK: Duration = Duration::from_secs(5);
/// How long the 600 deliveries of several dispatchers may take on a busy test machine.
const ALL_DELIVERED: Duration = Duration::from_secs(60);
/// How long a test lets dispatchers keep polling after the work is done, to see nothing more go
/// out: three polls of `run`.
const AFTERWARDS: Duration = Duration::from_secs(3);

/// Each dispatcher polls again as soon as its poll ends, so their claims overlap all the time.
/// The messages of a failing app stay due by the thousand and lengthen every claim's read of
/// the due rows, while the per-app bound keeps all but a few of them unclaimed: one claim often
/// reads the due rows before another claim commits and reaches their row locks after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn several_dispatchers_on_one_database_deliver_each_of_600_messages_exactly_once() {
    const DISPATCHERS: usize = 3;
    const APPS: usize = 6;
    const PER_APP: usize = 100;
    const FAILING_MESSAGES: i64 = 10_000;
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(200)).await;
    let failing = Receiver::start(Behavior::Status(500)).await;
    let mut apps: Vec<TestApp> = Vec::new();
    for n in 0..APPS {
        apps.push(add_app(&db, &key, &receiver.url_for(&format!("app-{n}"))).await);
    }
    let mut sent = HashSet::new();
    for n in 0..PER_APP {
        for app in &apps {
            sent.insert(
                add_message(&db, app.id, &format!("{{\"n\":{n}}}"))
                    .await
                    .to_string(),
            );
        }
    }
    let failing_app = add_app(&db, &key, &failing.url()).await;
    sqlx::query(
        "INSERT INTO messages (event_id, app_id, kind, body) \
         SELECT gen_random_uuid(), $1, 'wallet_linked', $2 FROM generate_series(1, $3)",
    )
    .bind(failing_app.id.as_uuid())
    .bind(BODY)
    .bind(FAILING_MESSAGES)
    .execute(&db.worker)
    .await
    .expect("failing app's messages");
    let undelivered = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM messages WHERE delivered_at IS NULL AND app_id <> $1",
        )
        .bind(failing_app.id.as_uuid())
        .fetch_one(&db.superuser)
        .await
        .expect("count")
    };

    let mut loops = Vec::new();
    for _ in 0..DISPATCHERS {
        let dispatcher = db.dispatcher(&key).await;
        loops.push(tokio::spawn(async move {
            loop {
                if let Err(error) = dispatcher.poll().await {
                    return error;
                }
            }
        }));
    }
    wait_until("every message delivered", ALL_DELIVERED, || async {
        undelivered().await == 0
    })
    .await;
    tokio::time::sleep(AFTERWARDS).await;
    for polls in &loops {
        assert!(!polls.is_finished(), "a dispatcher's poll failed");
        polls.abort();
    }

    let requests = receiver.requests();
    let received: HashSet<String> = requests
        .iter()
        .map(|request| request.header("webhook-id").to_owned())
        .collect();
    assert_eq!(requests.len(), APPS * PER_APP, "a message went out twice");
    assert_eq!(received, sent);
    let attempts: Vec<i32> =
        sqlx::query_scalar("SELECT DISTINCT attempts FROM messages WHERE app_id <> $1")
            .bind(failing_app.id.as_uuid())
            .fetch_all(&db.superuser)
            .await
            .expect("attempts");
    assert_eq!(attempts, vec![1]);
    assert!(failing.count() > 0, "no claim reached the failing app");
}

#[tokio::test]
async fn a_claim_skips_a_message_another_transaction_holds_locked() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(200)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let locked = add_message(&db, app.id, BODY).await;
    let free = add_message(&db, app.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    let mut holder = db.superuser.begin().await.expect("begin");
    sqlx::query("SELECT FROM messages WHERE event_id = $1 FOR UPDATE")
        .bind(locked)
        .execute(&mut *holder)
        .await
        .expect("lock");
    let polled = tokio::time::timeout(QUICK, dispatcher.poll())
        .await
        .expect("the claim does not wait for the lock");
    assert_eq!(polled.expect("poll"), 1);
    assert!(db.message(free).await.delivered_at.is_some());
    assert_eq!(db.message(locked).await.attempts, 0);

    holder.rollback().await.expect("rollback");
    assert_eq!(dispatcher.poll().await.expect("poll"), 1);
    assert!(db.message(locked).await.delivered_at.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dispatcher_stopped_between_claim_and_record_sends_again_after_the_lease_and_not_before()
{
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Hold).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;

    let stopped = db.dispatcher(&key).await;
    let run = tokio::spawn(async move { stopped.run().await });
    receiver.wait_for(1, QUICK).await;
    run.abort();
    assert!(run.await.expect_err("stopped").is_cancelled());
    let row = db.message(event_id).await;
    assert_eq!(row.attempts, 1);
    assert_eq!(row.delivered_at, None);
    assert!(
        row.next_attempt_at - db.now_micros().await > seconds(TIME_BOUND_SECONDS),
        "the lease ends within the time bound"
    );

    receiver.set(Behavior::Status(200));
    let dispatcher = db.dispatcher(&key).await;
    assert_eq!(
        dispatcher.poll().await.expect("poll"),
        0,
        "sent during the lease"
    );
    assert_eq!(receiver.count(), 1);

    db.make_due(event_id).await;
    assert_eq!(dispatcher.poll().await.expect("poll"), 1);
    let requests = receiver.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("webhook-id"), event_id.to_string());
    assert_eq!(requests[1].body, requests[0].body);
    verify(&app.secret, &requests[1]).expect("the second attempt verifies");
    let row = db.message(event_id).await;
    assert_eq!(row.attempts, 2);
    assert!(row.delivered_at.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_failure_does_not_cut_short_the_lease_of_a_newer_claim() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Hold).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;

    let late = db.dispatcher(&key).await;
    let late_poll = tokio::spawn(async move { late.poll().await });
    receiver.wait_for(1, QUICK).await;
    // The first claim's lease ends while its attempt still runs, and a second claim takes it.
    db.make_due(event_id).await;
    let current = db.dispatcher(&key).await;
    let current_poll = tokio::spawn(async move { current.poll().await });
    receiver.wait_for(2, QUICK).await;

    receiver.release(0, 500);
    assert_eq!(late_poll.await.expect("task").expect("poll"), 1);
    let row = db.message(event_id).await;
    assert_eq!(row.attempts, 2);
    assert!(
        row.next_attempt_at - db.now_micros().await > seconds(TIME_BOUND_SECONDS),
        "the first attempt's failure made the message due while the second runs"
    );

    receiver.release(1, 200);
    assert_eq!(current_poll.await.expect("task").expect("poll"), 1);
    assert!(db.message(event_id).await.delivered_at.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_2xx_that_arrives_after_the_lease_ran_out_still_marks_the_message_delivered() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Hold).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    let poll = tokio::spawn(async move { dispatcher.poll().await });
    receiver.wait_for(1, QUICK).await;
    // The lease runs out while the reply is on its way, and no other dispatcher claims the row.
    db.make_due(event_id).await;
    receiver.release(0, 200);
    assert_eq!(poll.await.expect("task").expect("poll"), 1);
    let row = db.message(event_id).await;
    assert_eq!(row.attempts, 1);
    assert!(row.delivered_at.is_some(), "the late 2xx was not recorded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn polls_of_one_dispatcher_started_at_once_stay_within_its_bounds() {
    const POLLS: usize = 8;
    // Twice the apps that fill the total bound, each with twice its own bound due.
    const APPS: usize = 2 * MAX_IN_FLIGHT / MAX_IN_FLIGHT_PER_APP;
    const PER_APP: usize = 2 * MAX_IN_FLIGHT_PER_APP;
    let db = TestDb::new().await;
    let key = TestKey::random();
    let hanging = Receiver::start(Behavior::Hang).await;
    let mut names = Vec::new();
    for n in 0..APPS {
        let name = format!("app-{n}");
        let app = add_app(&db, &key, &hanging.url_for(&name)).await;
        for _ in 0..PER_APP {
            add_message(&db, app.id, BODY).await;
        }
        names.push(name);
    }

    // With one database connection the claims run one after another, each after the commit of
    // the one before, while every poll starts at once and counts its free slots at once.
    let dispatcher = db.dispatcher_with_connections(&key, 1).await;
    let polls: Vec<_> = (0..POLLS)
        .map(|_| {
            let dispatcher = dispatcher.clone();
            tokio::spawn(async move { dispatcher.poll().await })
        })
        .collect();
    hanging.wait_for(MAX_IN_FLIGHT, QUICK).await;
    // Every claim has ended well before this.
    tokio::time::sleep(AFTERWARDS).await;
    for poll in &polls {
        poll.abort();
    }

    assert_eq!(hanging.most_total_in_flight(), MAX_IN_FLIGHT);
    assert_eq!(hanging.count(), MAX_IN_FLIGHT);
    for name in &names {
        let most = hanging.most_in_flight(name);
        assert!(most <= MAX_IN_FLIGHT_PER_APP, "{name} had {most} in flight");
    }
}

#[tokio::test]
async fn a_claim_takes_the_messages_of_an_app_that_have_been_due_longest() {
    const MESSAGES: usize = 2 * MAX_IN_FLIGHT_PER_APP;
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(200)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let mut event_ids = Vec::new();
    for _ in 0..MESSAGES {
        event_ids.push(add_message(&db, app.id, BODY).await);
    }
    // Each message became due one second before the message added before it, so the ones
    // added last have been due longest.
    for (place, event_id) in event_ids.iter().enumerate() {
        sqlx::query(
            "UPDATE messages SET next_attempt_at = now() - make_interval(secs => $2) \
             WHERE event_id = $1",
        )
        .bind(event_id)
        .bind(f64::from(u32::try_from(place).expect("place")))
        .execute(&db.worker)
        .await
        .expect("due since");
    }

    assert_eq!(
        db.dispatcher(&key).await.poll().await.expect("poll"),
        MAX_IN_FLIGHT_PER_APP
    );
    let mut sent: Vec<String> = receiver
        .requests()
        .iter()
        .map(|request| request.header("webhook-id").to_owned())
        .collect();
    sent.sort();
    let mut longest_due: Vec<String> = event_ids[MESSAGES - MAX_IN_FLIGHT_PER_APP..]
        .iter()
        .map(ToString::to_string)
        .collect();
    longest_due.sort();
    assert_eq!(sent, longest_due);
}

/// Delivered rows stay in `messages` for good, with the `next_attempt_at` of their last lease,
/// which lies in the past once that lease has ended. As many of them as the per-app bound, all
/// older than the app's next message, do not hold that message back.
#[tokio::test]
async fn an_app_with_as_many_delivered_messages_as_its_bound_still_gets_its_next_message() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(200)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    for _ in 0..MAX_IN_FLIGHT_PER_APP {
        add_message(&db, app.id, BODY).await;
    }
    let dispatcher = db.dispatcher(&key).await;
    assert_eq!(
        dispatcher.poll().await.expect("poll"),
        MAX_IN_FLIGHT_PER_APP
    );
    let moved = sqlx::query(
        "UPDATE messages SET next_attempt_at = now() - interval '1 hour' \
         WHERE app_id = $1 AND delivered_at IS NOT NULL",
    )
    .bind(app.id.as_uuid())
    .execute(&db.worker)
    .await
    .expect("leases ended an hour ago");
    assert_eq!(
        moved.rows_affected(),
        u64::try_from(MAX_IN_FLIGHT_PER_APP).expect("count")
    );

    let next = add_message(&db, app.id, BODY).await;
    assert_eq!(
        dispatcher.poll().await.expect("poll"),
        1,
        "the next message of an app with {MAX_IN_FLIGHT_PER_APP} delivered messages"
    );
    assert!(db.message(next).await.delivered_at.is_some());
    let requests = receiver.requests();
    assert_eq!(requests.len(), MAX_IN_FLIGHT_PER_APP + 1);
    assert_eq!(
        requests[MAX_IN_FLIGHT_PER_APP].header("webhook-id"),
        next.to_string()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_app_server_that_hangs_holds_back_no_other_apps_message() {
    const HANGING_MESSAGES: usize = 100;
    let db = TestDb::new().await;
    let key = TestKey::random();
    let hanging = Receiver::start(Behavior::Hang).await;
    let healthy = Receiver::start(Behavior::Status(200)).await;
    let hanging_app = add_app(&db, &key, &hanging.url()).await;
    let healthy_app = add_app(&db, &key, &healthy.url()).await;
    for _ in 0..HANGING_MESSAGES {
        add_message(&db, hanging_app.id, BODY).await;
    }

    let dispatcher = db.dispatcher(&key).await;
    let run = tokio::spawn(async move { dispatcher.run().await });
    hanging.wait_for(MAX_IN_FLIGHT_PER_APP, QUICK).await;
    let event_id = add_message(&db, healthy_app.id, BODY).await;
    let added = Instant::now();
    wait_until("the other app's message delivered", QUICK, || async {
        db.message(event_id).await.delivered_at.is_some()
    })
    .await;
    let took = added.elapsed();
    run.abort();

    assert_eq!(healthy.count(), 1);
    assert_eq!(hanging.most_in_flight("hook"), MAX_IN_FLIGHT_PER_APP);
    assert_eq!(hanging.count(), MAX_IN_FLIGHT_PER_APP, "took {took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_bounds_the_attempts_in_flight_and_shares_them_among_apps() {
    // One app more than the total bound holds at the per-app bound.
    const APPS: usize = MAX_IN_FLIGHT / MAX_IN_FLIGHT_PER_APP + 1;
    const PER_APP: usize = 2 * MAX_IN_FLIGHT_PER_APP;
    let db = TestDb::new().await;
    let key = TestKey::random();
    let hanging = Receiver::start(Behavior::Hang).await;
    let mut names = Vec::new();
    // Every message of an earlier app has waited longer than any of a later app.
    for n in 0..APPS {
        let name = format!("app-{n}");
        let app = add_app(&db, &key, &hanging.url_for(&name)).await;
        for _ in 0..PER_APP {
            add_message(&db, app.id, BODY).await;
        }
        names.push(name);
    }

    let dispatcher = db.dispatcher(&key).await;
    let run = tokio::spawn(async move { dispatcher.run().await });
    hanging.wait_for(MAX_IN_FLIGHT, QUICK).await;
    // Later polls find no free slot and claim nothing more.
    tokio::time::sleep(AFTERWARDS).await;
    run.abort();

    assert_eq!(hanging.most_total_in_flight(), MAX_IN_FLIGHT);
    assert_eq!(hanging.count(), MAX_IN_FLIGHT);
    let share = MAX_IN_FLIGHT / APPS;
    for name in &names {
        let most = hanging.most_in_flight(name);
        assert!(
            (share..=MAX_IN_FLIGHT_PER_APP).contains(&most),
            "{name} had {most} in flight"
        );
    }
}
