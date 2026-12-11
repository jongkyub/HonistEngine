//! The operator's two ways to open a payout page: the registration of a new app, and a payout
//! wallet change of an existing one. Each returns the page's address, which carries the page
//! token, for the developer to open in a browser with the wallet.

use std::time::Duration;

use honist_db::{AppId, Db, WorkerPool};
use honist_dispatch::{SecretError, WebhookSecret, WebhookSecretKey, new_webhook_secret};
use url::Url;
use uuid::Uuid;

use super::{PageAddress, PageToken};
use crate::key::{ApiKey, RandomSourceError, new_api_key};
use crate::origin::{PublicOrigin, https_or_loopback};

/// How long a page waits for its proof unless the operator names another time.
pub const DEFAULT_PAGE_LIFETIME: Duration = Duration::from_secs(15 * 60);
/// The longest a page may wait for its proof. Whoever holds the page's address can choose the
/// app's payout wallet until the page is used or expires.
pub const MAX_PAGE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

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
    sqlx::query(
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
    .await?;
    tx.commit().await?;
    Ok(Registration {
        app_id,
        page: PageAddress::new(origin, &token),
        api_key,
        webhook_secret,
    })
}

/// Opens a page that makes the wallet proven on it `app`'s payout wallet, for `lifetime`.
pub async fn start_payout_change(
    pool: &WorkerPool,
    origin: &PublicOrigin,
    lifetime: Duration,
    app: AppId,
) -> Result<PageAddress, StartError> {
    let seconds = lifetime_seconds(lifetime)?;
    let token = PageToken::new()?;
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO payout_pages (token_hash, app_id, created_at, expires_at) \
         SELECT $1, apps.id, created_at, created_at + $3 * interval '1 second' \
         FROM apps, date_trunc('second', now()) AS created_at \
         WHERE apps.id = $2",
    )
    .bind(Db(token.hash()))
    .bind(Db(app))
    .bind(seconds)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(StartError::NoSuchApp);
    }
    tx.commit().await?;
    Ok(PageAddress::new(origin, &token))
}

/// The page's lifetime in whole seconds, at least one and at most `MAX_PAGE_LIFETIME`.
fn lifetime_seconds(lifetime: Duration) -> Result<i64, StartError> {
    i64::try_from(lifetime.as_secs())
        .ok()
        .filter(|&seconds| seconds > 0 && lifetime <= MAX_PAGE_LIFETIME)
        .ok_or(StartError::Lifetime)
}
