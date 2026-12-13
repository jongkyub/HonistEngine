//! API keys. A key is `hk_`, the app id as 32 hex digits, `_`, and 256 random bits as 64 hex
//! digits. The app id rides in the key because the `apps` table is under row-level security: the
//! HTTP role sees an app's row only inside a transaction begun for that app, so it cannot find an
//! app by its key's hash. The database stores only the SHA-256 of the whole key.

use std::fmt;

use alloy_primitives::{B256, hex};
use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use honist_db::{AppId, Db, HttpPool};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Postgres, Transaction};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::refusal::Refusal;
use crate::transaction::roll_back;

const KEY_PREFIX: &str = "hk_";
const SEPARATOR: char = '_';
/// 256 bits from the operating system's random source.
const SECRET_BYTES: usize = 32;
const APP_ID_HEX_LEN: usize = 32;
const BEARER: &str = "bearer";

/// A new API key, shown to the operator once. `Debug` shows none of it.
pub struct ApiKey(String);

impl ApiKey {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(..)")
    }
}

/// The SHA-256 of an API key, the value `apps.api_key_hash` stores. `Debug` shows none of it.
pub struct ApiKeyHash(B256);

impl ApiKeyHash {
    pub const fn get(&self) -> B256 {
        self.0
    }
}

impl fmt::Debug for ApiKeyHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKeyHash(..)")
    }
}

/// The operating system's random source gave no bytes.
#[derive(Debug, thiserror::Error)]
#[error("the operating system's random source failed: {0}")]
pub struct RandomSourceError(getrandom::Error);

/// Fills `bytes` from the operating system's random source.
pub(crate) fn fill_random(bytes: &mut [u8]) -> Result<(), RandomSourceError> {
    getrandom::fill(bytes).map_err(RandomSourceError)
}

/// Makes a key for `app` and the hash to store in its `apps` row.
pub fn new_api_key(app: AppId) -> Result<(ApiKey, ApiKeyHash), RandomSourceError> {
    let mut secret = [0u8; SECRET_BYTES];
    getrandom::fill(&mut secret).map_err(RandomSourceError)?;
    let key = format!(
        "{KEY_PREFIX}{}{SEPARATOR}{}",
        app.as_uuid().simple(),
        hex::encode(secret)
    );
    let hash = ApiKeyHash(hash_key(&key));
    Ok((ApiKey(key), hash))
}

fn hash_key(key: &str) -> B256 {
    B256::from(<[u8; B256::len_bytes()]>::from(Sha256::digest(
        key.as_bytes(),
    )))
}

/// The app a key names, or `None` when the key is not in the form `new_api_key` writes.
fn app_of(key: &str) -> Option<AppId> {
    let (app, _secret) = key.strip_prefix(KEY_PREFIX)?.split_once(SEPARATOR)?;
    let lower_hex = app.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if app.len() != APP_ID_HEX_LEN || !lower_hex {
        return None;
    }
    Uuid::try_parse(app).ok().map(AppId::from_uuid)
}

/// The key of `Authorization: Bearer <key>`.
fn presented_key(headers: &HeaderMap) -> Option<&str> {
    let (scheme, key) = headers.get(AUTHORIZATION)?.to_str().ok()?.split_once(' ')?;
    scheme.eq_ignore_ascii_case(BEARER).then_some(key)
}

/// Checks the request's API key and returns its app with a transaction begun for that app. The
/// key's hash is compared with the app's stored hash in constant time. A missing or malformed
/// key, an unknown app, and a wrong secret all give `Refusal::Unauthorized`, with the transaction
/// rolled back.
pub async fn authenticate(
    pool: &HttpPool,
    headers: &HeaderMap,
) -> Result<(AppId, Transaction<'static, Postgres>), Refusal> {
    let key = presented_key(headers).ok_or(Refusal::Unauthorized)?;
    let app = app_of(key).ok_or(Refusal::Unauthorized)?;
    let mut tx = pool.begin(app).await?;
    match check_key(&mut tx, app, key).await {
        Ok(()) => Ok((app, tx)),
        Err(refusal) => roll_back(tx, Err(refusal)).await,
    }
}

/// Refuses `key` unless it hashes to the hash `app`'s row stores. An app with no row has no key.
async fn check_key(conn: &mut PgConnection, app: AppId, key: &str) -> Result<(), Refusal> {
    let stored: Option<Db<B256>> =
        sqlx::query_scalar("SELECT api_key_hash FROM apps WHERE id = $1")
            .bind(Db(app))
            .fetch_optional(conn)
            .await?;
    let Some(Db(stored)) = stored else {
        return Err(Refusal::Unauthorized);
    };
    if !bool::from(hash_key(key).as_slice().ct_eq(stored.as_slice())) {
        return Err(Refusal::Unauthorized);
    }
    Ok(())
}
