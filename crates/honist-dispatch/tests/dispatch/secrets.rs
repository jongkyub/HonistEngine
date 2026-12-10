//! Webhook secrets: how they are made, sealed, and opened, a ciphertext in the wrong app's row,
//! and what never shows in a log line, an error, or `Debug`.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE};
use honist_db::{AppId, Db};
use honist_dispatch::{SealedSecret, SecretError, new_webhook_secret, open_webhook_secret};
use tracing::Level;
use uuid::Uuid;

use crate::support::{
    Behavior, Captured, Receiver, SECRET_ALERT, TestDb, TestKey, add_app, add_message,
    random_bytes, secret_bytes, verify,
};

const SECRET_LEN: usize = 32;
/// AES-GCM's 96-bit nonce.
const NONCE_LEN: usize = 12;
/// AES-GCM appends a 16-byte tag.
const TAG_LEN: usize = 16;
const BODY: &str = "{\"type\":\"wallet_linked\"}";
/// A webhook URL's path that no alert field holds by chance, so an alert can be searched for it.
const URL_PATH: &str = "path-of-the-webhook-url";

fn new_app_id() -> AppId {
    AppId::from_uuid(Uuid::now_v7())
}

#[test]
fn a_new_secret_is_whsec_and_the_base64_of_32_random_bytes() {
    let key = TestKey::random().key();
    let app = new_app_id();
    let (first, _) = new_webhook_secret(&key, app).expect("secret");
    let (second, _) = new_webhook_secret(&key, app).expect("secret");
    for secret in [&first, &second] {
        let text = secret.reveal();
        assert!(text.starts_with("whsec_"), "{}", text.len());
        assert_eq!(secret_bytes(&text).len(), SECRET_LEN);
    }
    assert_ne!(*first.reveal(), *second.reveal());
}

#[test]
fn a_sealed_secret_opens_under_its_key_for_its_app_only() {
    let key_bytes = TestKey::random();
    let key = key_bytes.key();
    let app = new_app_id();
    let (secret, sealed) = new_webhook_secret(&key, app).expect("secret");
    let plain = secret_bytes(&secret.reveal());
    assert_eq!(sealed.nonce.len(), NONCE_LEN);
    assert_eq!(sealed.ciphertext.len(), SECRET_LEN + TAG_LEN);
    assert!(
        !sealed
            .ciphertext
            .windows(SECRET_LEN)
            .any(|window| window == plain),
        "the ciphertext holds the secret"
    );

    let opened = open_webhook_secret(&key_bytes.key(), app, &sealed).expect("opens");
    assert_eq!(*opened.reveal(), *secret.reveal());

    let mut flipped_ciphertext = sealed.clone();
    flipped_ciphertext.ciphertext[0] ^= 1;
    let mut flipped_tag = sealed.clone();
    flipped_tag.ciphertext[SECRET_LEN] ^= 1;
    let mut flipped_nonce = sealed.clone();
    flipped_nonce.nonce[0] ^= 1;
    let mut short_nonce = sealed.clone();
    short_nonce.nonce.pop();
    let mut long_nonce = sealed.clone();
    long_nonce.nonce.push(0);
    let cases = [
        ("another key", TestKey::random().key(), app, sealed.clone()),
        ("another app", key_bytes.key(), new_app_id(), sealed.clone()),
        (
            "a changed ciphertext",
            key_bytes.key(),
            app,
            flipped_ciphertext,
        ),
        ("a changed tag", key_bytes.key(), app, flipped_tag),
        ("a changed nonce", key_bytes.key(), app, flipped_nonce),
        ("a short nonce", key_bytes.key(), app, short_nonce),
        ("a long nonce", key_bytes.key(), app, long_nonce),
    ];
    for (case, key, app, sealed) in cases {
        assert!(
            matches!(
                open_webhook_secret(&key, app, &sealed),
                Err(SecretError::DoesNotOpen)
            ),
            "{case}"
        );
    }
}

/// Over `SEALS` new secrets, each byte of the secret and of its nonce takes more than one value.
/// A random byte keeps one value over all of them with a chance of 256 to the power of
/// 1 - `SEALS`.
#[test]
fn every_byte_of_a_new_secret_and_of_its_nonce_varies() {
    const SEALS: usize = 64;
    let key = TestKey::random().key();
    let app = new_app_id();
    let mut secrets = Vec::new();
    let mut nonces = Vec::new();
    for _ in 0..SEALS {
        let (secret, sealed) = new_webhook_secret(&key, app).expect("secret");
        secrets.push(secret_bytes(&secret.reveal()));
        nonces.push(sealed.nonce);
    }
    for (what, values, len) in [
        ("secret", &secrets, SECRET_LEN),
        ("nonce", &nonces, NONCE_LEN),
    ] {
        for place in 0..len {
            let first = values[0][place];
            assert!(
                values.iter().any(|value| value[place] != first),
                "byte {place} of every {what} is {first}"
            );
        }
        let mut distinct = values.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), SEALS, "a {what} repeats");
    }
}

/// A secret the test seals on its own, as the column is documented (`docs/data-model.md`):
/// AES-256-GCM under the key, a random 96-bit nonce, and the app id's 16 bytes as associated data.
/// The dispatcher opens it and signs the message with it.
#[tokio::test]
async fn a_secret_sealed_with_aes_256_gcm_and_the_app_ids_bytes_signs_the_delivered_message() {
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(200)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    let secret: [u8; SECRET_LEN] = random_bytes();
    let nonce: [u8; NONCE_LEN] = random_bytes();
    let app_id = app.id.as_uuid();
    let payload = Payload {
        msg: secret.as_slice(),
        aad: app_id.as_bytes(),
    };
    let ciphertext = Aes256Gcm::new((&key.0).into())
        .encrypt(&Nonce::from(nonce), payload)
        .expect("seal");
    assert_eq!(ciphertext.len(), SECRET_LEN + TAG_LEN);
    sqlx::query("UPDATE apps SET webhook_secret = $2, webhook_secret_nonce = $3 WHERE id = $1")
        .bind(Db(app.id))
        .bind(&ciphertext)
        .bind(nonce.as_slice())
        .execute(&db.worker)
        .await
        .expect("store the sealed secret");
    let event_id = add_message(&db, app.id, BODY).await;

    assert_eq!(db.dispatcher(&key).await.poll().await.expect("poll"), 1);

    let requests = receiver.requests();
    assert_eq!(requests.len(), 1, "the message was not sent");
    let whsec = format!("whsec_{}", STANDARD.encode(secret));
    verify(&whsec, &requests[0]).expect("signed with the secret the test sealed");
    assert!(db.message(event_id).await.delivered_at.is_some());
}

#[tokio::test(flavor = "current_thread")]
async fn a_ciphertext_copied_into_another_apps_row_does_not_open_alerts_and_sends_nothing() {
    let (captured, _guard) = Captured::start();
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver_a = Receiver::start(Behavior::Status(200)).await;
    let receiver_b = Receiver::start(Behavior::Status(200)).await;
    let app_a = add_app(&db, &key, &receiver_a.url()).await;
    let url_b = receiver_b.url_for(URL_PATH);
    let app_b = add_app(&db, &key, &url_b).await;
    sqlx::query(
        "UPDATE apps SET (webhook_secret, webhook_secret_nonce) = \
             (SELECT webhook_secret, webhook_secret_nonce FROM apps WHERE id = $1) \
         WHERE id = $2",
    )
    .bind(app_a.id.as_uuid())
    .bind(app_b.id.as_uuid())
    .execute(&db.worker)
    .await
    .expect("copy the ciphertext");
    let event_id = add_message(&db, app_b.id, BODY).await;
    let host = receiver_b.base().trim_start_matches("http://").to_owned();
    let dispatcher = db.dispatcher(&key).await;

    for attempt in 1..=2 {
        if attempt > 1 {
            db.make_due(event_id).await;
        }
        assert_eq!(dispatcher.poll().await.expect("poll"), 1);
        assert_eq!(
            receiver_b.count(),
            0,
            "a message left without its app's signature"
        );
        assert_eq!(receiver_a.count(), 0);
        let row = db.message(event_id).await;
        assert_eq!(row.attempts, attempt);
        assert_eq!(row.delivered_at, None);
        // A failed attempt: due again after the schedule's wait, which is 0 s after attempt 1
        // and 5 s after attempt 2, not leased for longer than the time bound.
        assert!(row.next_attempt_at <= db.now_micros().await + crate::support::seconds(6));

        let alerts = captured.take_alerts();
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        let alert = &alerts[0];
        assert_eq!(alert.level, Level::ERROR);
        assert_eq!(alert.field("alert"), SECRET_ALERT);
        assert_eq!(alert.field("app"), app_b.id.as_uuid().to_string());
        assert_eq!(alert.field("event_id"), event_id.to_string());
        assert_eq!(alert.field("attempts"), attempt.to_string());
        let text = alert.to_string();
        for part in [url_b.as_str(), host.as_str(), URL_PATH] {
            assert!(!text.contains(part), "the alert holds {part}: {text}");
        }
    }

    let delivered = add_message(&db, app_a.id, BODY).await;
    assert_eq!(dispatcher.poll().await.expect("poll"), 1);
    assert_eq!(receiver_a.count(), 1);
    verify(&app_a.secret, &receiver_a.requests()[0]).expect("app A's own secret still works");
    assert!(db.message(delivered).await.delivered_at.is_some());
}

/// Every way a test can think of to print these bytes.
fn spellings(bytes: &[u8]) -> Vec<String> {
    let hex_lower: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let hex_upper = hex_lower.to_uppercase();
    vec![
        STANDARD.encode(bytes),
        STANDARD_NO_PAD.encode(bytes),
        URL_SAFE.encode(bytes),
        hex_lower,
        hex_upper,
        format!("{bytes:?}"),
        // Any eight bytes in a row as a Debug list, for a list cut short or split.
        format!("{:?}", &bytes[..8])
            .trim_matches(['[', ']'])
            .to_owned(),
    ]
}

#[tokio::test(flavor = "current_thread")]
async fn no_log_line_error_or_debug_output_holds_a_secret_or_the_key() {
    let (captured, _guard) = Captured::start();
    let db = TestDb::new().await;
    let key = TestKey::random();
    let ok = Receiver::start(Behavior::Status(200)).await;
    let failing = Receiver::start(Behavior::Status(500)).await;
    let ok_app = add_app(&db, &key, &ok.url()).await;
    let failing_app = add_app(&db, &key, &failing.url()).await;
    let broken_app = add_app(&db, &key, &ok.url()).await;
    sqlx::query(
        "UPDATE apps SET (webhook_secret, webhook_secret_nonce) = \
             (SELECT webhook_secret, webhook_secret_nonce FROM apps WHERE id = $1) \
         WHERE id = $2",
    )
    .bind(ok_app.id.as_uuid())
    .bind(broken_app.id.as_uuid())
    .execute(&db.worker)
    .await
    .expect("copy the ciphertext");
    add_message(&db, ok_app.id, BODY).await;
    add_message(&db, broken_app.id, BODY).await;
    let failing_message = add_message(&db, failing_app.id, BODY).await;
    // The next attempt is the fifth, which alerts.
    sqlx::query("UPDATE messages SET attempts = 4 WHERE event_id = $1")
        .bind(failing_message)
        .execute(&db.worker)
        .await
        .expect("attempts");
    let dispatcher = db.dispatcher(&key).await;
    assert_eq!(dispatcher.poll().await.expect("poll"), 3);
    assert_eq!(
        captured
            .all()
            .iter()
            .filter(|e| e.fields.contains_key("alert"))
            .count(),
        2
    );

    let wrong_key = TestKey::random();
    let (secret, sealed) = new_webhook_secret(&key.key(), ok_app.id).expect("secret");
    let mut outputs: Vec<String> = captured.all().iter().map(ToString::to_string).collect();
    outputs.extend([
        format!("{:?}", key.key()),
        format!("{secret:?}"),
        format!("{sealed:?}"),
        format!("{dispatcher:?}"),
    ]);
    for error in [
        open_webhook_secret(&wrong_key.key(), ok_app.id, &sealed),
        open_webhook_secret(&key.key(), broken_app.id, &sealed),
        open_webhook_secret(
            &key.key(),
            ok_app.id,
            &SealedSecret {
                ciphertext: sealed.ciphertext.clone(),
                nonce: Vec::new(),
            },
        ),
    ]
    .into_iter()
    .filter_map(Result::err)
    {
        outputs.push(error.to_string());
        outputs.push(format!("{error:?}"));
    }

    let mut needles = spellings(&key.0);
    for text in [
        ok_app.secret.as_str(),
        failing_app.secret.as_str(),
        broken_app.secret.as_str(),
        secret.reveal().as_str(),
    ] {
        needles.push(text.to_owned());
        needles.extend(spellings(&secret_bytes(text)));
    }
    for output in &outputs {
        for needle in &needles {
            assert!(!output.contains(needle.as_str()), "{output} holds {needle}");
        }
    }
}
