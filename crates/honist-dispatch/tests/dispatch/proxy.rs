//! The dispatcher sends through no proxy, whatever the environment names. An HTTP client reads
//! the proxy variables when it is built, and the environment belongs to the whole test process,
//! so the poll of each case runs in a child process: this test binary again, running only
//! `one_poll_in_this_process`, with one proxy variable set, both proxy exception variables set or
//! not, and every other one removed.

use std::env;
use std::process::Command;

use crate::support::{
    Behavior, Receiver, TestDb, TestKey, add_app, add_message, dispatcher_on, refusing_url, verify,
};

const BODY: &str = "{\"type\":\"wallet_linked\"}";

/// The test the child process runs, by its full name in this binary.
const CHILD_TEST: &str = "proxy::one_poll_in_this_process";
const CHILD_DATABASE_VAR: &str = "HONIST_DISPATCH_CHILD_DATABASE";
const CHILD_KEY_VAR: &str = "HONIST_DISPATCH_CHILD_KEY";

/// Each case sets one of these to the proxy: every spelling the HTTP client reads a proxy from.
const PROXY_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];
/// Each proxy variable runs once with neither of these set, and once with both set to
/// `EXCEPTION`, a host none of the case's URLs name, so a client that took the proxy would still
/// send the case's messages through it.
const EXCEPTION_VARS: [&str; 2] = ["NO_PROXY", "no_proxy"];
const EXCEPTION: &str = "example.invalid";
/// What the child starts without: every variable an HTTP client takes a proxy or a proxy
/// exception from, and `REQUEST_METHOD`, with which a client ignores `HTTP_PROXY` as a CGI
/// script must.
const CLEARED_VARS: [&str; 9] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "REQUEST_METHOD",
];

/// The messages of one case: one to an app server that is up, and one each to an `http://` and
/// an `https://` URL where nothing listens.
const MESSAGES: usize = 3;

/// The cases share one database. After its checks each case moves its undelivered messages a day
/// ahead, so the next case's poll finds only its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_proxy_variable_sends_a_message_through_a_proxy() {
    let proxy = Receiver::start(Behavior::Status(200)).await;
    let db = TestDb::new().await;
    let key = TestKey::random();
    let cases = PROXY_VARS
        .into_iter()
        .flat_map(|variable| [(variable, false), (variable, true)]);
    for (variable, exceptions) in cases {
        let case = if exceptions {
            format!("{variable} with NO_PROXY and no_proxy set")
        } else {
            variable.to_owned()
        };
        let server = Receiver::start(Behavior::Status(200)).await;
        let up = add_app(&db, &key, &server.url()).await;
        let down = add_app(&db, &key, &refusing_url().await).await;
        let https_url = refusing_url().await.replacen("http://", "https://", 1);
        let https_down = add_app(&db, &key, &https_url).await;
        let delivered = add_message(&db, up.id, BODY).await;
        let undelivered = [
            add_message(&db, down.id, BODY).await,
            add_message(&db, https_down.id, BODY).await,
        ];

        let mut child = Command::new(env::current_exe().expect("this test binary"));
        child.args(["--exact", CHILD_TEST, "--ignored", "--test-threads=1"]);
        for cleared in CLEARED_VARS {
            child.env_remove(cleared);
        }
        if exceptions {
            for exception in EXCEPTION_VARS {
                child.env(exception, EXCEPTION);
            }
        }
        child
            .env(variable, proxy.base())
            .env(CHILD_DATABASE_VAR, db.name())
            .env(CHILD_KEY_VAR, key.to_hex());
        let output = tokio::task::spawn_blocking(move || child.output())
            .await
            .expect("task")
            .expect("run the child");
        assert!(
            output.status.success(),
            "{case}: the child's poll failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        assert_eq!(proxy.count(), 0, "{case}: a request went to the proxy");
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{case}");
        assert_eq!(requests[0].header("webhook-id"), delivered.to_string());
        verify(&up.secret, &requests[0]).expect("the signature verifies");
        assert!(db.message(delivered).await.delivered_at.is_some(), "{case}");
        for event_id in undelivered {
            let row = db.message(event_id).await;
            assert_eq!(
                (row.attempts, row.delivered_at),
                (1, None),
                "{case}: a message to a server that is down"
            );
        }
        sqlx::query(
            "UPDATE messages SET next_attempt_at = now() + interval '1 day' \
             WHERE event_id = ANY($1)",
        )
        .bind(undelivered.as_slice())
        .execute(&db.worker)
        .await
        .expect("move ahead");
    }
}

/// The child of `no_proxy_variable_sends_a_message_through_a_proxy`, which sets its inputs.
#[tokio::test]
#[ignore = "runs only as the child process of no_proxy_variable_sends_a_message_through_a_proxy"]
async fn one_poll_in_this_process() {
    let database = env::var(CHILD_DATABASE_VAR).expect("the database, from the parent test");
    let key = TestKey::from_hex(&env::var(CHILD_KEY_VAR).expect("the key, from the parent test"));
    let dispatcher = dispatcher_on(&database, &key).await;
    assert_eq!(dispatcher.poll().await.expect("poll"), MESSAGES);
}
