//! Message delivery (`docs/requirements.md` item 10 and the appendix line "Webhooks"). Other
//! units write a message row in the same transaction as the change it reports. The dispatcher
//! signs each due message with its app's webhook secret, posts it to the app's webhook URL, and
//! retries on the schedule in `schedule.rs` until the app server replies 2xx.
//!
//! One attempt is two short transactions with the HTTP call between them: the claim adds the
//! attempt and leases the row for `CLAIM_LEASE`, and the record marks it delivered or due again.
//! A dispatcher that stops between the two leaves the row due again when the lease ends.

#![forbid(unsafe_code)]
// A test cannot see a secret printed to the terminal, so this crate prints nothing.
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

mod schedule;
mod secret;
mod send;
mod store;

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use honist_db::{AppId, WorkerPool};
use tokio::task::{JoinError, JoinSet};
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

pub use secret::{
    KEY_LEN, SealedSecret, SecretError, WebhookSecret, WebhookSecretKey, new_webhook_secret,
    open_webhook_secret,
};

use send::{ATTEMPT_TIME_BOUND, Reply};
use store::Claimed;

/// How long a claimed message stays leased to its dispatcher: four time bounds, so an attempt
/// ends long before another dispatcher may claim the row again.
const CLAIM_LEASE: Duration = Duration::from_secs(4 * ATTEMPT_TIME_BOUND.as_secs());

/// How often `run` claims due messages.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The most attempts one dispatcher has in flight at once.
pub const MAX_IN_FLIGHT: usize = 64;

/// The most attempts one dispatcher has in flight at once for one app, so an app server that
/// hangs holds at most this many of `MAX_IN_FLIGHT`.
pub const MAX_IN_FLIGHT_PER_APP: usize = 8;

/// The `alert` field of the event raised when an app's webhook secret does not open. The message
/// is not sent, and the attempt counts as failed.
pub const SECRET_ALERT: &str = "webhook_secret_unopenable";

/// The `alert` field of the event raised on each failed attempt from attempt 5 on, the first
/// attempt after the 30-minute wait.
pub const FAILING_ALERT: &str = "webhook_delivery_failing";

/// The `alert` field of the event `run` raises for a poll that met a database error. `run` goes
/// on with the next poll, and each message whose claim or record failed comes due again when its
/// lease ends.
pub const DATABASE_ALERT: &str = "dispatch_database_error";

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("cannot build the HTTP client: {0}")]
    HttpClient(#[source] reqwest::Error),
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("a delivery task ended early: {0}")]
    Task(#[from] JoinError),
}

/// Delivers messages. Clones share one HTTP client and one count of attempts in flight.
#[derive(Clone, Debug)]
pub struct Dispatcher(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    pool: WorkerPool,
    key: WebhookSecretKey,
    client: reqwest::Client,
    /// Held across a claim, so two polls of one dispatcher never count the same free slot.
    claiming: tokio::sync::Mutex<()>,
    in_flight: Mutex<InFlight>,
}

/// The attempts this dispatcher has in flight, in total and per app.
#[derive(Debug, Default)]
struct InFlight {
    total: usize,
    per_app: HashMap<AppId, usize>,
}

/// One attempt's place in `InFlight`, given back when the attempt ends or is dropped.
struct Slot {
    inner: Arc<Inner>,
    app: AppId,
}

impl Slot {
    fn take(inner: &Arc<Inner>, app: AppId) -> Self {
        let mut in_flight = inner.in_flight();
        in_flight.total += 1;
        *in_flight.per_app.entry(app).or_default() += 1;
        Self {
            inner: Arc::clone(inner),
            app,
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut in_flight = self.inner.in_flight();
        in_flight.total = in_flight.total.saturating_sub(1);
        if let Some(count) = in_flight.per_app.get_mut(&self.app) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                in_flight.per_app.remove(&self.app);
            }
        }
    }
}

impl Dispatcher {
    /// A dispatcher on `pool` that opens every app's webhook secret with `key`.
    pub fn new(pool: WorkerPool, key: WebhookSecretKey) -> Result<Self, DispatchError> {
        let client = send::client().map_err(DispatchError::HttpClient)?;
        Ok(Self(Arc::new(Inner {
            pool,
            key,
            client,
            claiming: tokio::sync::Mutex::new(()),
            in_flight: Mutex::new(InFlight::default()),
        })))
    }

    /// Claims the due messages that fit in this dispatcher's free slots, makes one attempt at
    /// each at the same time, and records each. A database error ends only the attempt that met
    /// it: every other attempt runs to its end and is recorded. Returns the number of attempts
    /// made or, once every attempt has ended, the first failed task, else the first database
    /// error.
    pub async fn poll(&self) -> Result<usize, DispatchError> {
        let claimed = self.claim().await?;
        let count = claimed.len();
        let mut attempts = JoinSet::new();
        for (message, slot) in claimed {
            attempts.spawn(async move {
                let inner = Arc::clone(&slot.inner);
                inner.attempt(message).await
            });
        }
        let mut failed_task = None;
        let mut database_error = None;
        while let Some(done) = attempts.join_next().await {
            match done {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    database_error.get_or_insert(error);
                }
                Err(error) => {
                    failed_task.get_or_insert(error);
                }
            }
        }
        if let Some(error) = failed_task {
            return Err(DispatchError::Task(error));
        }
        if let Some(error) = database_error {
            return Err(DispatchError::Database(error));
        }
        Ok(count)
    }

    /// Starts a poll every `POLL_INTERVAL` and lets polls overlap, so an attempt that waits for
    /// a slow app server holds back no other message. A poll that met a database error raises
    /// `DATABASE_ALERT`, and the next poll goes on, so delivery resumes by itself when the
    /// database is back. Returns when a poll or a delivery task panics. Dropping the returned
    /// future stops every attempt in flight, and their messages come due again when their
    /// leases end.
    pub async fn run(&self) -> Result<Infallible, DispatchError> {
        let mut polls = JoinSet::new();
        let mut ticks = tokio::time::interval(POLL_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticks.tick() => {
                    let dispatcher = self.clone();
                    polls.spawn(async move { dispatcher.poll().await });
                }
                Some(done) = polls.join_next() => match done? {
                    Ok(_) => {}
                    Err(DispatchError::Database(error)) => tracing::error!(
                        alert = DATABASE_ALERT,
                        error = %error,
                        "a database error ended a claim or an attempt; the next poll goes on"
                    ),
                    Err(error @ (DispatchError::Task(_) | DispatchError::HttpClient(_))) => {
                        return Err(error);
                    }
                },
            }
        }
    }

    async fn claim(&self) -> Result<Vec<(Claimed, Slot)>, DispatchError> {
        let _claiming = self.0.claiming.lock().await;
        let (free, busy) = {
            let in_flight = self.0.in_flight();
            let busy: Vec<(AppId, usize)> = in_flight
                .per_app
                .iter()
                .map(|(app, count)| (*app, *count))
                .collect();
            (MAX_IN_FLIGHT.saturating_sub(in_flight.total), busy)
        };
        if free == 0 {
            return Ok(Vec::new());
        }
        let claimed = store::claim(
            &self.0.pool,
            &busy,
            MAX_IN_FLIGHT_PER_APP,
            free,
            CLAIM_LEASE,
        )
        .await?;
        Ok(claimed
            .into_iter()
            .map(|message| {
                let slot = Slot::take(&self.0, message.app);
                (message, slot)
            })
            .collect())
    }
}

impl Inner {
    fn in_flight(&self) -> MutexGuard<'_, InFlight> {
        // No code panics while holding the lock, and the counts stay right if one did.
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// One attempt at a claimed message: open the app's secret, sign, post, and record.
    async fn attempt(&self, message: Claimed) -> Result<(), sqlx::Error> {
        let Claimed {
            event_id,
            app,
            body,
            attempts: claimed_attempts,
            webhook_url,
            sealed,
        } = message;
        // The column's check keeps the count at zero or above.
        let attempts = claimed_attempts.unsigned_abs();
        let id = event_id.to_string();
        let timestamp = unix_now();
        let signature = open_webhook_secret(&self.key, app, &sealed)
            .and_then(|secret| secret.sign(&id, timestamp, &body));
        let reply = match signature {
            Ok(signature) => {
                send::post(&self.client, &webhook_url, &id, timestamp, &signature, body).await
            }
            Err(error) => {
                tracing::error!(
                    alert = SECRET_ALERT,
                    app = %app.as_uuid(),
                    event_id = %event_id,
                    attempts,
                    error = %error,
                    "an app's webhook secret does not open; the message was not sent"
                );
                return self.record_failure(event_id, claimed_attempts).await;
            }
        };
        let alerts = schedule::alerts_on_failure(attempts);
        match reply {
            Reply::Accepted => return store::record_delivered(&self.pool, event_id).await,
            Reply::Refused(status) if alerts => tracing::error!(
                alert = FAILING_ALERT,
                app = %app.as_uuid(),
                event_id = %event_id,
                attempts,
                status = status.as_u16(),
                "an app server keeps refusing a message"
            ),
            Reply::Failed(error) if alerts => tracing::error!(
                alert = FAILING_ALERT,
                app = %app.as_uuid(),
                event_id = %event_id,
                attempts,
                error,
                "an app server keeps failing to take a message"
            ),
            Reply::Refused(_) | Reply::Failed(_) => {}
        }
        self.record_failure(event_id, claimed_attempts).await
    }

    /// Makes the message due again after the schedule's wait for its attempt count.
    async fn record_failure(&self, event_id: Uuid, attempts: i32) -> Result<(), sqlx::Error> {
        let wait = schedule::retry_wait(attempts.unsigned_abs(), schedule::draw_jitter());
        store::record_failed(&self.pool, event_id, attempts, wait).await
    }
}

/// Unix seconds now, by this machine's clock: the time the attempt is sent.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}
