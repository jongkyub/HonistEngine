//! The dispatcher's two short transactions on `messages`: the claim before an attempt and the
//! record after it. Every time comes from the database's `now()`, so one clock decides what is
//! due.

use std::time::Duration;

use honist_db::{AppId, Db, WorkerPool};
use sqlx::Row;
use uuid::Uuid;

use crate::secret::SealedSecret;

/// One claimed message and what its attempt needs from its app's row.
#[derive(Debug)]
pub(crate) struct Claimed {
    pub event_id: Uuid,
    pub app: AppId,
    pub body: String,
    /// The attempt count with this attempt, which also marks the claim as this dispatcher's.
    pub attempts: i32,
    pub webhook_url: String,
    pub sealed: SealedSecret,
}

/// Claims due messages: at most `limit` in total, and per app at most `per_app` minus what that
/// app has in `busy`, taking each app's oldest first and every app's first message before any
/// app's second. Each claimed row gets one more attempt and is leased: it is due again only when
/// `lease` has passed, so another dispatcher skips it now, while the row lock is held, and after
/// the commit. Rows another transaction holds locked are skipped, never waited for.
pub(crate) async fn claim(
    pool: &WorkerPool,
    busy: &[(AppId, usize)],
    per_app: usize,
    limit: usize,
    lease: Duration,
) -> Result<Vec<Claimed>, sqlx::Error> {
    let busy_apps: Vec<Uuid> = busy.iter().map(|(app, _)| app.as_uuid()).collect();
    let busy_counts = busy
        .iter()
        .map(|(_, count)| i64::try_from(*count))
        .collect::<Result<Vec<i64>, _>>()
        .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    let per_app = i64::try_from(per_app).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    let limit = i64::try_from(limit).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    let mut tx = pool.begin().await?;
    let rows = sqlx::query(
        "WITH busy AS ( \
             SELECT * FROM unnest($1::uuid[], $2::bigint[]) AS busy (app_id, in_flight) \
         ), \
         due AS ( \
             SELECT event_id, app_id, \
                 row_number() OVER (PARTITION BY app_id ORDER BY next_attempt_at, event_id) \
                     AS place, \
                 min(next_attempt_at) OVER (PARTITION BY app_id) AS app_due_since \
             FROM messages \
             WHERE delivered_at IS NULL AND next_attempt_at <= now() \
         ), \
         picked AS ( \
             SELECT due.event_id FROM due LEFT JOIN busy USING (app_id) \
             WHERE due.place + coalesce(busy.in_flight, 0) <= $3 \
             ORDER BY due.place, due.app_due_since, due.app_id \
             LIMIT $4 \
         ), \
         claimed AS ( \
             SELECT m.event_id FROM messages m JOIN picked USING (event_id) \
             WHERE m.delivered_at IS NULL AND m.next_attempt_at <= now() \
             FOR UPDATE OF m SKIP LOCKED \
         ) \
         UPDATE messages m \
         SET attempts = m.attempts + 1, next_attempt_at = now() + $5 \
         FROM claimed, apps a \
         WHERE m.event_id = claimed.event_id AND a.id = m.app_id \
         RETURNING m.event_id, m.app_id, m.body, m.attempts, a.webhook_url, a.webhook_secret, \
             a.webhook_secret_nonce",
    )
    .bind(busy_apps)
    .bind(busy_counts)
    .bind(per_app)
    .bind(limit)
    .bind(lease)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    rows.iter()
        .map(|row| {
            Ok(Claimed {
                event_id: row.try_get("event_id")?,
                app: row.try_get::<Db<AppId>, _>("app_id")?.0,
                body: row.try_get("body")?,
                attempts: row.try_get("attempts")?,
                webhook_url: row.try_get("webhook_url")?,
                sealed: SealedSecret {
                    ciphertext: row.try_get("webhook_secret")?,
                    nonce: row.try_get("webhook_secret_nonce")?,
                },
            })
        })
        .collect()
}

/// Marks the message delivered. An app server that accepted it has it, so this holds even when
/// the lease ran out and another dispatcher claimed the row in the meantime.
pub(crate) async fn record_delivered(pool: &WorkerPool, event_id: Uuid) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE messages SET delivered_at = now() WHERE event_id = $1 AND delivered_at IS NULL",
    )
    .bind(event_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Makes the message due again after `wait`, unless another dispatcher claimed it after this
/// attempt's lease ran out: its attempt count is then higher, and its own lease stands.
pub(crate) async fn record_failed(
    pool: &WorkerPool,
    event_id: Uuid,
    attempts: i32,
    wait: Duration,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE messages SET next_attempt_at = now() + $3 \
         WHERE event_id = $1 AND attempts = $2 AND delivered_at IS NULL",
    )
    .bind(event_id)
    .bind(attempts)
    .bind(wait)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}
