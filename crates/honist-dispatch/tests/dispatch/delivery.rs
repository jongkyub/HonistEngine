//! A message that the app server accepts.

use crate::support::{
    Behavior, Receiver, TestDb, TestKey, add_app, add_message, add_unsafe_order_message, unix_now,
    verify,
};

/// Spacing, key order, an escape, non-ASCII text, a number form, and a trailing newline, all of
/// which a JSON round trip would change.
const BODY: &str = "{\"z\": 1,  \"a\":\"caf\\u00e9 é\",\n\"n\":1.0e2}\n";

const OK: u16 = 200;

#[tokio::test]
async fn a_delivered_message_verifies_carries_the_stored_body_and_is_delivered_once() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(OK)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let event_id = add_message(&db, app.id, BODY).await;
    let dispatcher = db.dispatcher(&key).await;

    let before = unix_now();
    assert_eq!(dispatcher.poll().await.expect("poll"), 1);
    let after = unix_now();

    let requests = receiver.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/hook");
    assert_eq!(request.body, BODY.as_bytes());
    assert_eq!(request.header("content-type"), "application/json");
    assert_eq!(request.header("webhook-id"), event_id.to_string());
    let timestamp: u64 = request
        .header("webhook-timestamp")
        .parse()
        .expect("seconds");
    assert!(before <= timestamp && timestamp <= after, "{timestamp}");
    assert!(request.header("webhook-signature").starts_with("v1,"));
    verify(&app.secret, request).expect("the signature verifies");

    let row = db.message(event_id).await;
    assert_eq!(row.attempts, 1);
    assert!(row.delivered_at.is_some());

    assert_eq!(dispatcher.poll().await.expect("second poll"), 0);
    assert_eq!(receiver.count(), 1);
    assert_eq!(db.message(event_id).await, row);

    // Long after the claim's lease and every wait of the schedule, it still goes out no more.
    db.make_due(event_id).await;
    assert_eq!(dispatcher.poll().await.expect("later poll"), 0);
    assert_eq!(receiver.count(), 1);
    let later = db.message(event_id).await;
    assert_eq!(
        (later.attempts, later.delivered_at),
        (row.attempts, row.delivered_at)
    );
}

#[tokio::test]
async fn an_unsafe_message_seeded_with_its_order_and_history_is_delivered() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(OK)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let body = "{\"type\":\"unsafe\",\"request_id\":\"request-1\",\"sequence\":1}";
    let event_id = add_unsafe_order_message(&db, &app, body).await;

    assert_eq!(db.dispatcher(&key).await.poll().await.expect("poll"), 1);

    let requests = receiver.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, body.as_bytes());
    assert_eq!(requests[0].header("webhook-id"), event_id.to_string());
    verify(&app.secret, &requests[0]).expect("the signature verifies");
    assert!(db.message(event_id).await.delivered_at.is_some());
}

#[tokio::test]
async fn each_app_gets_only_its_own_messages_signed_with_its_own_secret() {
    const PER_APP: usize = 3;
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver_a = Receiver::start(Behavior::Status(OK)).await;
    let receiver_b = Receiver::start(Behavior::Status(OK)).await;
    let app_a = add_app(&db, &key, &receiver_a.url()).await;
    let app_b = add_app(&db, &key, &receiver_b.url()).await;
    let mut sent_a = Vec::new();
    let mut sent_b = Vec::new();
    for n in 0..PER_APP {
        sent_a.push(add_message(&db, app_a.id, &format!("{{\"app\":\"a\",\"n\":{n}}}")).await);
        sent_b.push(add_message(&db, app_b.id, &format!("{{\"app\":\"b\",\"n\":{n}}}")).await);
    }

    assert_eq!(
        db.dispatcher(&key).await.poll().await.expect("poll"),
        2 * PER_APP
    );

    for (receiver, sent, own, other) in [
        (&receiver_a, &sent_a, &app_a, &app_b),
        (&receiver_b, &sent_b, &app_b, &app_a),
    ] {
        let requests = receiver.requests();
        let mut received: Vec<String> = requests
            .iter()
            .map(|request| request.header("webhook-id").to_owned())
            .collect();
        received.sort();
        let mut expected: Vec<String> = sent.iter().map(ToString::to_string).collect();
        expected.sort();
        assert_eq!(received, expected);
        for request in &requests {
            verify(&own.secret, request).expect("signed with its own app's secret");
            assert!(
                verify(&other.secret, request).is_err(),
                "a message verifies under the other app's secret"
            );
        }
    }
}
