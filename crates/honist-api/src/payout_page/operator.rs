//! The operator's two ways to open a payout page: the registration of a new app, and a payout
//! wallet change of an existing one. Each returns the page's address, which carries the page
//! token, for the developer to open in a browser with the wallet.

use std::time::Duration;

use honist_db::{AppId, Db, WorkerPool};
use honist_dispatch::{SecretError, WebhookSecret, WebhookSecretKey, new_webhook_secret};
use sqlx::{Postgres, Transaction};
use url::Url;
use uuid::Uuid;

use super::{PageAddress, PageToken};
use crate::key::{ApiKey, RandomSourceError, new_api_key};
use crate::origin::{PublicOrigin, https_or_loopback};
use crate::transaction::commit_or_roll_back;

/// How long a page waits for its proof unless the operator names another time.
pub const DEFAULT_PAGE_LIFETIME: Duration = Duration::from_secs(15 * 60);
/// The shortest a page may wait for its proof: a page's times are whole seconds.
pub const MIN_PAGE_LIFETIME: Duration = Duration::from_secs(1);
/// The longest a page may wait for its proof. Whoever holds the page's address can choose the
/// app's payout wallet, or a user's linked wallet, until the page is used or expires.
pub const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a payout page or a link page waits for its proof: from `MIN_PAGE_LIFETIME` to
/// `MAX_PAGE_LIFETIME`, both included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageLifetime {
    seconds: i64,
}

impl PageLifetime {
    /// `lifetime`, or `None` when it is shorter than `MIN_PAGE_LIFETIME` or longer than
    /// `MAX_PAGE_LIFETIME`. A page lives the whole seconds of `lifetime`.
    pub fn new(lifetime: Duration) -> Option<Self> {
        if !(MIN_PAGE_LIFETIME..=MAX_PAGE_LIFETIME).contains(&lifetime) {
            return None;
        }
        let seconds = i64::try_from(lifetime.as_secs()).ok()?;
        Some(Self { seconds })
    }

    /// The whole seconds a page lives.
    pub fn seconds(self) -> i64 {
        self.seconds
    }
}

/// What a registration gives the operator, once. Neither secret is stored in the clear: the
/// database holds the API key's hash and the webhook secret sealed for the app id. `Debug` shows
/// neither secret nor the page token.
#[derive(Debug)]
pub struct Registration {
    pub app_id: AppId,
    pub page: PageAddress,
    pub api_key: ApiKey,
    pub webhook_secret: WebhookSecret,
}

/// Why no page was opened. No variant holds a secret or a page token.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("the webhook URL must be https://, or http:// to a loopback host")]
    WebhookUrl,
    #[error("no app has this id")]
    NoSuchApp,
    #[error("the page lifetime must be from 1 to {} whole seconds", MAX_PAGE_LIFETIME.as_secs())]
    Lifetime,
    #[error(transparent)]
    Random(#[from] RandomSourceError),
    #[error(transparent)]
    Secret(#[from] SecretError),
    #[error("the page was not stored: {0}")]
    Database(#[from] sqlx::Error),
}

/// Opens the registration page of a new app named `name` with `webhook_url`, for `lifetime`.
/// The app's row is inserted only when a wallet proves itself on the page.
pub async fn start_registration(
    pool: &WorkerPool,
    origin: &PublicOrigin,
    lifetime: Duration,
    secret_key: &WebhookSecretKey,
    name: &str,
    webhook_url: &str,
) -> Result<Registration, StartError> {
    let webhook_url = Url::parse(webhook_url).map_err(|_| StartError::WebhookUrl)?;
    if !https_or_loopback(&webhook_url) {
        return Err(StartError::WebhookUrl);
    }
    let seconds = lifetime_seconds(lifetime)?;
    let app_id = AppId::from_uuid(Uuid::now_v7());
    let (api_key, api_key_hash) = new_api_key(app_id)?;
    let (webhook_secret, sealed) = new_webhook_secret(secret_key, app_id)?;
    let token = PageToken::new()?;
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at, name, webhook_url, \
             api_key_hash, webhook_secret, webhook_secret_nonce) \
         SELECT $1, $2, created_at, created_at + $3 * interval '1 second', $4, $5, $6, $7, $8 \
         FROM date_trunc('second', now()) AS created_at",
    )
    .bind(Db(token.hash()))
    .bind(Db(app_id))
    .bind(seconds)
    .bind(name)
    .bind(webhook_url.as_str())
    .bind(Db(api_key_hash.get()))
    .bind(&sealed.ciphertext)
    .bind(&sealed.nonce)
    .execute(&mut *tx)
    .await
    .map_err(StartError::from);
    commit_or_roll_back(tx, inserted).await?;
    Ok(Registration {
        app_id,
        page: PageAddress::new(origin, &token),
        api_key,
        webhook_secret,
    })
}

/// Opens a page that makes the wallet proven on it `app`'s payout wallet, for `lifetime`, and
/// closes every other payout change page of `app`, so only the newest page's holder can set the
/// payout wallet.
pub async fn start_payout_change(
    pool: &WorkerPool,
    origin: &PublicOrigin,
    lifetime: Duration,
    app: AppId,
) -> Result<PageAddress, StartError> {
    let seconds = lifetime_seconds(lifetime)?;
    let token = PageToken::new()?;
    let mut tx = pool.begin().await?;
    let inserted = replace_change_pages(&mut tx, &token, app, seconds).await;
    commit_or_roll_back(tx, inserted).await?;
    Ok(PageAddress::new(origin, &token))
}

/// In `tx`, closes each payout change page of `app` that is neither used nor expired, and opens
/// the change page of `token` for `seconds`. A registration page is never closed here, and
/// neither is a page of another app.
async fn replace_change_pages(
    tx: &mut Transaction<'static, Postgres>,
    token: &PageToken,
    app: AppId,
    seconds: i64,
) -> Result<(), StartError> {
    // Two payout changes of one app take this lock in turn: the second waits here until the
    // first commits. The transaction runs at READ COMMITTED, the level the engine's start checks
    // hold the worker role to, where each statement reads the rows committed before it starts, so
    // the second's update below reads the first's page and closes it. A lock on the app's row
    // instead would take the app's row before the pages' rows, in the other order than the proof
    // route takes them.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('payout_pages'), hashtext($1::uuid::text))")
        .bind(Db(app))
        .execute(&mut **tx)
        .await?;
    // A set `used_at` closes a page: the proof route answers a page that is used as it answers
    // one that expired, and the database never clears `used_at`.
    sqlx::query(
        "UPDATE payout_pages SET used_at = now() \
         WHERE app_id = $1 AND name IS NULL AND used_at IS NULL AND expires_at > now()",
    )
    .bind(Db(app))
    .execute(&mut **tx)
    .await?;
    let inserted = sqlx::query(
        "INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at) \
         SELECT $1, apps.id, created_at, created_at + $3 * interval '1 second' \
         FROM apps, date_trunc('second', now()) AS created_at \
         WHERE apps.id = $2",
    )
    .bind(Db(token.hash()))
    .bind(Db(app))
    .bind(seconds)
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(StartError::NoSuchApp);
    }
    Ok(())
}

/// The page's lifetime in whole seconds, refused outside `PageLifetime`'s bounds.
fn lifetime_seconds(lifetime: Duration) -> Result<i64, StartError> {
    PageLifetime::new(lifetime)
        .map(PageLifetime::seconds)
        .ok_or(StartError::Lifetime)
}
