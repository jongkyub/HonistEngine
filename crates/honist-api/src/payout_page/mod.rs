//! Payout pages (`docs/requirements.md` item 1, decision 12): a page the engine hosts, on which a
//! wallet proves itself by signing a message, once, and so becomes an app's payout wallet. A
//! registration page inserts the new app's row with that wallet; a change page sets an existing
//! app's payout wallet. The routes take no API key: the page token is the page's only key.
//!
//! The token rides in the page address's fragment, which a browser never sends to a server, so it
//! reaches no request line, log, or `Referer`; the page's script sends it in the body of its two
//! requests. Only `honist_worker` reads and writes `payout_pages`.

mod operator;

use std::fmt;
use std::sync::Arc;

use alloy_primitives::{Address, B256, hex};
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use honist_db::{AppId, Db};
use http_body_util::LengthLimitError;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Postgres, Transaction};

pub use operator::{
    DEFAULT_PAGE_LIFETIME, MAX_PAGE_LIFETIME, MIN_PAGE_LIFETIME, PageLifetime, Registration,
    StartError, start_payout_change, start_registration,
};

use crate::Api;
use crate::key::RandomSourceError;
use crate::refusal::{Refusal, internal};
use crate::request::parse_address;
use crate::transaction::{commit_or_roll_back, roll_back};
use crate::wallet_proof::{Nonce, ProofError, SignInMessage, SignInTime, Statement, prove};

/// The page. Its address ends with `#` and the page token.
pub const PAGE_PATH: &str = "/v1/payout-page";
/// `POST {"page", "address"}`: the message the wallet at `address` signs on the page.
pub const MESSAGE_PATH: &str = "/v1/payout-page/message";
/// `POST {"page", "address", "signature"}`: the proof.
pub const PROOF_PATH: &str = "/v1/payout-page/proof";
/// The largest body the message route reads. The body holds a page token of 67 characters and an
/// address of 42: under 1 KiB of JSON even with every character of every string written as a `\u`
/// escape.
pub const MAX_MESSAGE_BODY_BYTES: usize = 1024;
/// The largest body the proof route reads. A smart wallet's signature may wrap the call that
/// deploys the wallet (ERC-6492), so it is larger than a key's 65 bytes.
pub const MAX_PROOF_BODY_BYTES: usize = 64 * 1024;
/// The most proofs one payout page or link page takes. Each proof may cost a call to both node
/// providers, so a page whose token leaked cannot make the engine call them without end. A user
/// whose wallet works proves on the first try; ten leave room for a wrong wallet picked and a
/// signature asked again. After the last, the page answers as an expired page.
pub const MAX_PROOF_ATTEMPTS: i16 = 10;

const TOKEN_PREFIX: &str = "hp_";
/// 256 bits from the operating system's random source.
pub(crate) const TOKEN_BYTES: usize = 32;
/// What the nonce's hash covers before the token, so the nonce is no part of the token's hash.
const NONCE_DOMAIN: &[u8] = b"honist payout page nonce\n";
/// The nonce is this many bytes of its hash, as hex.
pub(crate) const NONCE_BYTES: usize = 16;

const PAGE_HTML: &str = include_str!("page.html");
/// The page runs its own inline script and style, talks to the engine only, and cannot be framed.
pub(crate) const PAGE_POLICY: &str = "default-src 'none'; script-src 'unsafe-inline'; \
                           style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; \
                           form-action 'none'; frame-ancestors 'none'";

/// A page's key, shown once in the page address. `Debug` shows none of it.
struct PageToken(String);

impl PageToken {
    fn new() -> Result<Self, RandomSourceError> {
        let mut secret = [0u8; TOKEN_BYTES];
        crate::key::fill_random(&mut secret)?;
        Ok(Self(format!("{TOKEN_PREFIX}{}", hex::encode(secret))))
    }

    fn hash(&self) -> B256 {
        sha256(self.0.as_bytes())
    }
}

/// The SHA-256 of a page token, the page's key in `payout_pages`.
pub(crate) fn sha256(bytes: &[u8]) -> B256 {
    B256::from(<[u8; B256::len_bytes()]>::from(Sha256::digest(bytes)))
}

/// The message's nonce, made from the page token by a one-way function: it needs no column,
/// cannot be guessed without the token, and is good only while the page is.
fn nonce(token: &str) -> Option<Nonce> {
    let digest = Sha256::new()
        .chain_update(NONCE_DOMAIN)
        .chain_update(token.as_bytes())
        .finalize();
    Nonce::new(hex::encode(&digest[..NONCE_BYTES]))
}

/// The page's address: the engine's public origin, `PAGE_PATH`, `#`, and the page token. `Debug`
/// shows none of it.
pub struct PageAddress(String);

impl PageAddress {
    fn new(origin: &crate::PublicOrigin, token: &PageToken) -> Self {
        Self(format!("{}#{}", origin.join(PAGE_PATH), token.0))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PageAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PageAddress(..)")
    }
}

pub(crate) fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route(PAGE_PATH, get(page))
        .route(MESSAGE_PATH, post(message))
        .route(PROOF_PATH, post(proof))
}

/// `GET /v1/payout-page`: one HTML file with its script inline. The script reads the token from
/// the address's fragment, asks the wallet for an account, fetches the message for it, asks the
/// wallet to sign that message, and posts the signature.
async fn page() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/html; charset=utf-8"),
            (CACHE_CONTROL, "no-store"),
            (REFERRER_POLICY, "no-referrer"),
            (CONTENT_SECURITY_POLICY, PAGE_POLICY),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (X_FRAME_OPTIONS, "DENY"),
        ],
        PAGE_HTML,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageBody {
    page: String,
    address: String,
}

#[derive(Serialize)]
struct MessageReply {
    message: String,
}

/// `POST /v1/payout-page/message`: the exact text the wallet at `address` signs on this page.
async fn message(
    State(api): State<Arc<Api>>,
    request: Request,
) -> Result<Json<MessageReply>, Refusal> {
    let body: MessageBody = read_body(
        request.into_body(),
        MAX_MESSAGE_BODY_BYTES,
        "{\"page\", \"address\"}",
    )
    .await?;
    let address = wallet_address(&body.address)?;
    let _place = api.public.admit()?;
    let mut tx = api.worker.begin().await?;
    let page = open_page(&mut tx, &body.page).await;
    let page = roll_back(tx, page).await?;
    let message = sign_in_message(&api, &body.page, &page, address)?;
    Ok(Json(MessageReply {
        message: message.text(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofBody {
    page: String,
    address: String,
    signature: String,
}

#[derive(Serialize)]
struct ProofReply {
    app_id: uuid::Uuid,
    payout_wallet: String,
}

/// `POST /v1/payout-page/proof`: counts the attempt in the page's row and commits the count
/// (`count_attempt`), then checks that the wallet at `address` signed this page's message, with no
/// transaction open while the chain is read. Then one transaction marks the page used, only while
/// it is unused and unexpired by the database's clock, and in the same transaction inserts the new
/// app's row or sets the app's payout wallet and its proven time. A page that was used or expired
/// in between changes nothing, so of any number of proofs of one page, one changes the rows.
///
/// A proof that fails keeps its attempt, also when a node provider gave no answer or the two
/// disagreed: the signature chooses the call the providers run, so a signature can make them fail.
/// Only a fault of the engine in the last transaction, such as a database error, gives the attempt
/// back (`give_back_attempt`).
async fn proof(State(api): State<Arc<Api>>, request: Request) -> Result<Json<ProofReply>, Refusal> {
    let body: ProofBody = read_body(
        request.into_body(),
        MAX_PROOF_BODY_BYTES,
        "{\"page\", \"address\", \"signature\"}",
    )
    .await?;
    let address = wallet_address(&body.address)?;
    let signature = body
        .signature
        .strip_prefix("0x")
        .and_then(|digits| hex::decode(digits).ok())
        .ok_or_else(|| {
            Refusal::InvalidBody("signature must be 0x followed by pairs of hex digits".to_owned())
        })?;
    let _place = api.public.admit()?;
    let mut tx = api.worker.begin().await?;
    let page = count_attempt(&mut tx, &body.page).await;
    let page = commit_or_roll_back(tx, page).await?;
    let message = sign_in_message(&api, &body.page, &page, address)?;
    prove(&api.providers, &message, &signature)
        .await
        .map_err(proof_refusal)?;

    let mut tx = api.worker.begin().await?;
    let used = use_page(&mut tx, &body.page, address).await;
    let used = commit_or_roll_back(tx, used).await;
    if matches!(used, Err(Refusal::Internal)) {
        give_back_attempt(&api, &body.page).await;
    }
    let (app, registration) = used?;
    tracing::info!(
        app = %app.as_uuid(),
        payout_wallet = %address,
        registration,
        "a wallet proved itself on a payout page"
    );
    Ok(Json(ProofReply {
        app_id: app.as_uuid(),
        payout_wallet: address.to_checksum(None),
    }))
}

/// Marks the page of `token` used, while it is unused and unexpired, and makes `address` its app's
/// payout wallet: the new app's row for a registration page, the app's payout wallet for a change
/// page. Returns the app and whether the page was a registration page.
async fn use_page(
    tx: &mut Transaction<'static, Postgres>,
    token: &str,
    address: Address,
) -> Result<(AppId, bool), Refusal> {
    let used: Option<(Db<AppId>, bool)> = sqlx::query_as(
        "UPDATE payout_pages SET used_at = now() \
         WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now() \
         RETURNING app_id, name IS NOT NULL",
    )
    .bind(Db(sha256(token.as_bytes())))
    .fetch_optional(&mut **tx)
    .await?;
    let Some((Db(app), registration)) = used else {
        return Err(Refusal::PageUnavailable);
    };
    if contract_address(tx, address).await? {
        return Err(Refusal::PayoutWalletRefused);
    }
    if registration {
        insert_app(tx, token, address).await?;
    } else {
        set_payout_wallet(tx, app, address).await?;
    }
    Ok((app, registration))
}

pub(crate) fn proof_refusal(error: ProofError) -> Refusal {
    match error {
        ProofError::NotProven => Refusal::WalletNotProven,
        ProofError::ProvidersDisagree | ProofError::ProviderUnavailable(_) => {
            Refusal::ProvidersUnavailable
        }
    }
}

/// Reads at most `limit` bytes of `body` and parses the JSON of `shape`. A refusal never quotes
/// the body, which holds the page token.
async fn read_body<T: DeserializeOwned>(
    body: Body,
    limit: usize,
    shape: &str,
) -> Result<T, Refusal> {
    let bytes = to_bytes(body, limit).await.map_err(|error| {
        if error.into_inner().is::<LengthLimitError>() {
            Refusal::BodyTooLarge(limit)
        } else {
            Refusal::InvalidBody("the body could not be read".to_owned())
        }
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|_| Refusal::InvalidBody(format!("the body must be the JSON object {shape}")))
}

pub(crate) fn wallet_address(text: &str) -> Result<Address, Refusal> {
    parse_address(text).ok_or_else(|| {
        Refusal::InvalidBody("address must be 0x followed by 40 hex digits".to_owned())
    })
}

/// An unused, unexpired page, as the database's clock tells.
struct OpenPage {
    app: AppId,
    registration: bool,
    /// Unix seconds.
    created_at: i64,
    /// Unix seconds.
    expires_at: i64,
}

/// The page `token` names, while it is unused, unexpired, and has proof attempts left. A page that
/// does not exist, was used, expired, or took `MAX_PROOF_ATTEMPTS` proofs gets one refusal.
async fn open_page(tx: &mut PgConnection, token: &str) -> Result<OpenPage, Refusal> {
    let page: Option<PageRow> = sqlx::query_as(
        "SELECT app_id, name IS NOT NULL, \
             extract(epoch FROM created_at)::bigint, extract(epoch FROM expires_at)::bigint \
         FROM payout_pages \
         WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now() \
             AND proof_attempts < $2",
    )
    .bind(Db(sha256(token.as_bytes())))
    .bind(MAX_PROOF_ATTEMPTS)
    .fetch_optional(tx)
    .await?;
    open_row(page)
}

/// Takes one proof attempt of the page `token` names, while it is unused, unexpired, and has an
/// attempt left, and returns the page. The update locks the page's row and checks the count again
/// after any wait for that lock, so two proofs at one moment never both take the last attempt. A
/// page with no attempt left gets the refusal of an expired page.
async fn count_attempt(tx: &mut PgConnection, token: &str) -> Result<OpenPage, Refusal> {
    let page: Option<PageRow> = sqlx::query_as(
        "UPDATE payout_pages SET proof_attempts = proof_attempts + 1 \
         WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now() \
             AND proof_attempts < $2 \
         RETURNING app_id, name IS NOT NULL, \
             extract(epoch FROM created_at)::bigint, extract(epoch FROM expires_at)::bigint",
    )
    .bind(Db(sha256(token.as_bytes())))
    .bind(MAX_PROOF_ATTEMPTS)
    .fetch_optional(tx)
    .await?;
    open_row(page)
}

/// Gives back the proof attempt of the page `token` names, after a fault of the engine. A failure
/// here is logged and leaves the attempt used.
async fn give_back_attempt(api: &Api, token: &str) {
    let given = async {
        let mut tx = api.worker.begin().await?;
        sqlx::query(
            "UPDATE payout_pages SET proof_attempts = proof_attempts - 1 \
             WHERE token_hash = $1 AND proof_attempts > 0",
        )
        .bind(Db(sha256(token.as_bytes())))
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    };
    if let Err(error) = given.await {
        tracing::warn!(%error, "a payout page's proof attempt was not given back");
    }
}

/// A page's app, whether it is a registration page, and its two times in unix seconds.
type PageRow = (Db<AppId>, bool, i64, i64);

/// The open page a row of `open_page` or `count_attempt` gives, or the refusal of a missing one.
fn open_row(page: Option<PageRow>) -> Result<OpenPage, Refusal> {
    let (Db(app), registration, created_at, expires_at) = page.ok_or(Refusal::PageUnavailable)?;
    Ok(OpenPage {
        app,
        registration,
        created_at,
        expires_at,
    })
}

/// The message the wallet at `address` signs on the page of `token`.
fn sign_in_message(
    api: &Api,
    token: &str,
    page: &OpenPage,
    address: Address,
) -> Result<SignInMessage, Refusal> {
    let app = page.app.as_uuid();
    let statement = if page.registration {
        format!(
            "Make this wallet the payout wallet of the new app {app}. Every purchase in that app \
             pays this wallet."
        )
    } else {
        format!(
            "Make this wallet the payout wallet of the app {app} in place of its current one. \
             Every purchase in that app from now on pays this wallet."
        )
    };
    let time = |seconds: i64| {
        SignInTime::from_unix_seconds(seconds)
            .ok_or_else(|| internal("a page time RFC 3339 cannot write", &seconds))
    };
    Ok(SignInMessage {
        origin: api.public_origin.clone(),
        address,
        statement: Statement::new(statement)
            .ok_or_else(|| internal("a statement EIP-4361 does not allow", &app))?,
        uri: api.public_origin.join(PAGE_PATH),
        chain_id: api.signer.deployment().chain_id.get(),
        nonce: nonce(token).ok_or_else(|| internal("a nonce EIP-4361 does not allow", &app))?,
        issued_at: time(page.created_at)?,
        expires_at: time(page.expires_at)?,
    })
}

/// Whether `address` is a checkout contract's or a token's, on any chain: neither can be a
/// payout wallet.
pub(crate) async fn contract_address(
    tx: &mut Transaction<'static, Postgres>,
    address: Address,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM checkout_contracts WHERE address = $1) \
             OR EXISTS (SELECT 1 FROM tokens WHERE address = $1)",
    )
    .bind(Db(address))
    .fetch_one(&mut **tx)
    .await
}

/// Inserts the app of the registration page `token` with `payout_wallet`, proven now.
async fn insert_app(
    tx: &mut Transaction<'static, Postgres>,
    token: &str,
    payout_wallet: Address,
) -> Result<(), Refusal> {
    let inserted = sqlx::query(
        "INSERT INTO apps (id, name, payout_wallet, payout_wallet_proven_at, webhook_url, \
             api_key_hash, webhook_secret, webhook_secret_nonce) \
         SELECT app_id, name, $2, now(), webhook_url, api_key_hash, webhook_secret, \
             webhook_secret_nonce \
         FROM payout_pages WHERE token_hash = $1",
    )
    .bind(Db(sha256(token.as_bytes())))
    .bind(Db(payout_wallet))
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() != 1 {
        return Err(internal(
            "a registration page inserted no app",
            &inserted.rows_affected(),
        ));
    }
    Ok(())
}

/// Makes `payout_wallet` `app`'s payout wallet, proven now.
async fn set_payout_wallet(
    tx: &mut Transaction<'static, Postgres>,
    app: AppId,
    payout_wallet: Address,
) -> Result<(), Refusal> {
    let updated = sqlx::query(
        "UPDATE apps SET payout_wallet = $2, payout_wallet_proven_at = now() WHERE id = $1",
    )
    .bind(Db(app))
    .bind(Db(payout_wallet))
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(internal("a change page's app has no row", &app.as_uuid()));
    }
    Ok(())
}
