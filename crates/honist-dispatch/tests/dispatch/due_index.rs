//! `messages_due_idx`, through which the claim reads the due messages: delivered rows stay in
//! `messages` for good, so a claim that read the whole table would slow down with every message
//! ever sent.

use std::time::Duration;

use honist_dispatch::{MAX_IN_FLIGHT, MAX_IN_FLIGHT_PER_APP};
use sqlx::AssertSqlSafe;
use uuid::Uuid;

use crate::support::{Behavior, Captured, Receiver, TestDb, TestKey, add_app, add_message};

const BODY: &str = "{\"type\":\"wallet_linked\"}";
/// The index as `pg_indexes` shows it: the undelivered messages by `next_attempt_at`.
const DUE_INDEX: &str = "CREATE INDEX messages_due_idx ON public.messages USING btree \
                         (next_attempt_at) WHERE (delivered_at IS NULL)";
/// What only the claim holds among the statements the dispatcher sends.
const CLAIM_MARK: &str = "SKIP LOCKED";
/// A claim leases its message for four time bounds of 15 s.
const LEASE: Duration = Duration::from_secs(60);

#[tokio::test]
async fn messages_due_idx_holds_the_undelivered_messages_by_next_attempt_at() {
    let db = TestDb::new().await;
    let definition: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes \
         WHERE schemaname = 'public' AND tablename = 'messages' AND indexname = 'messages_due_idx'",
    )
    .fetch_optional(&db.superuser)
    .await
    .expect("pg_indexes");
    assert_eq!(definition.as_deref(), Some(DUE_INDEX));
}

/// The indentation of a line of a text plan, which nests each node under its parent.
fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// The claim's plan, captured as the dispatcher sends it and explained with sequential scans
/// turned off, reads the due messages, the part of the claim that numbers each app's messages
/// with a window function, by a range on `next_attempt_at` in `messages_due_idx`.
#[tokio::test(flavor = "current_thread")]
async fn the_claim_as_sent_can_read_the_due_messages_by_a_range_of_messages_due_idx() {
    let (captured, _guard) = Captured::start();
    let db = TestDb::new().await;
    let key = TestKey::random();
    let receiver = Receiver::start(Behavior::Status(200)).await;
    let app = add_app(&db, &key, &receiver.url()).await;
    add_message(&db, app.id, BODY).await;
    assert_eq!(db.dispatcher(&key).await.poll().await.expect("poll"), 1);

    let claims: Vec<String> = captured
        .all()
        .into_iter()
        .filter(|event| event.target == "sqlx::query")
        .filter_map(|event| event.fields.get("db.statement").cloned())
        .filter(|statement| statement.contains(CLAIM_MARK))
        .collect();
    assert_eq!(claims.len(), 1, "{claims:?}");
    let claim = claims[0].trim();

    let mut tx = db.superuser.begin().await.expect("begin");
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .expect("enable_seqscan");
    let plan: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!("EXPLAIN {claim}")))
        .bind(Vec::<Uuid>::new())
        .bind(Vec::<i64>::new())
        .bind(i64::try_from(MAX_IN_FLIGHT_PER_APP).expect("bound"))
        .bind(i64::try_from(MAX_IN_FLIGHT).expect("bound"))
        .bind(LEASE)
        .fetch_all(&mut *tx)
        .await
        .expect("EXPLAIN the claim");
    tx.rollback().await.expect("rollback");
    let shown = plan.join("\n");

    let window = plan
        .iter()
        .position(|line| line.contains("WindowAgg"))
        .unwrap_or_else(|| panic!("no window function in the claim's plan:\n{shown}"));
    let depth = indent(&plan[window]);
    let due: Vec<&str> = plan[window + 1..]
        .iter()
        .take_while(|line| indent(line) > depth)
        .map(|line| line.trim())
        .collect();
    let ranged = due.windows(2).any(|pair| {
        pair[0].contains("messages_due_idx")
            && pair[1].starts_with("Index Cond:")
            && pair[1].contains("next_attempt_at")
    });
    assert!(
        ranged,
        "the due messages are not read by a range of messages_due_idx:\n{shown}"
    );
}
