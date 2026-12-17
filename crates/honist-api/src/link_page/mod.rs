//! Link pages (`docs/requirements.md` items 7 and 8, decision 13): a page the engine hosts, on
//! which a user's wallet proves itself by signing a message, once, and so becomes the wallet
//! linked to that user in one app. Every send to that user in that app pays the linked wallet.
//!
//! The app server opens a page with its API key. The page's own three routes take no API key: the
//! app id and the page token in each request's body are the page's key. They run as `honist_http`
//! in transactions begun for that app id, as an API key request does, so a page token of one app
//! shows nothing under another app's id.
//!
//! The token rides in the page address's fragment, which a browser never sends to a server, so it
//! reaches no request line, log, or `Referer`; the page's script sends it in the body of its two
//! requests, and takes it out of the address before any wallet is found or loaded.
//!
//! The page's script and style are files of `checkout-page/` (`link.mjs`, `link.css`), served at
//! `/v1/link-page/files/`, with the files the checkout page loads too
//! (`checkout_page::shared_file`): the module that finds the wallets, the pinned file of Base
//! Account's SDK, and, when the operator turned WalletConnect on, its modules and its file.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{Address, B256, hex};
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use honist_db::{AppId, Db};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::Api;
use crate::checkout_page::{self, CSS, JAVASCRIPT, WalletConnect, with_project_id};
use crate::key::authenticate;
use crate::payout_page::{
    self, MAX_PROOF_ATTEMPTS, NONCE_BYTES, TOKEN_BYTES, contract_address, proof_refusal, sha256,
    wallet_address,
};
use crate::refusal::{Refusal, internal};
use crate::request::{UserId, read_body};
use crate::transaction::{commit_or_roll_back, roll_back};
use crate::wallet_proof::{Nonce, SignInMessage, SignInTime, Statement, prove};

/// `POST` with the API key: opens a link page for the user of the path.
pub const OPEN_PATH: &str = "/v1/users/{user_id}/link-page";
/// The page. Its address carries `?app_id=` and the app id, then `#` and the page token.
pub const PAGE_PATH: &str = "/v1/link-page";
/// `POST {"app_id", "page", "address"}`: the message the wallet at `address` signs on the page.
pub const MESSAGE_PATH: &str = "/v1/link-page/message";
/// `POST {"app_id", "page", "address", "signature"}`: the proof.
pub const PROOF_PATH: &str = "/v1/link-page/proof";
/// How long a link page waits for its proof unless the deployment sets `LINK_PAGE_TTL`.
pub const DEFAULT_LINK_PAGE_LIFETIME: Duration = Duration::from_secs(15 * 60);
/// The largest body the message route reads. Its three strings, an app id, a page token, and an
/// address, are under 150 characters, and under 1 KiB of JSON even with every character written
/// as a `\u` escape.
pub const MAX_MESSAGE_BODY_BYTES: usize = 1024;
/// The largest body the proof route reads: the payout pages' bound, for the same signatures.
pub const MAX_PROOF_BODY_BYTES: usize = payout_page::MAX_PROOF_BODY_BYTES;

const TOKEN_PREFIX: &str = "hl_";
/// What the nonce's hash covers before the token. It differs from the payout pages' text, so a
/// link page and a payout page never share a nonce.
const NONCE_DOMAIN: &[u8] = b"honist link page nonce\n";
/// RFC 3339 in UTC with microseconds, as `to_char` writes it.
const RFC3339_MICROS: &str = "YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"";
/// The `type` of the message an app gets for every used link page.
const WALLET_LINKED: &str = "wallet_linked";

const PAGE_HTML: &str = include_str!("page.html");
/// The text in `PAGE_HTML` that the page's chain id replaces: the chain whose node proves a
/// signature, for which Base Account signs.
const CHAIN_ID_MARKER: &str = "{chain_id}";
/// `GET`: one of the page's files.
pub const FILES_PATH: &str = "/v1/link-page/files/{*name}";
/// The page's own files, by name, besides the two it shares with the checkout page.
const FILES: [(&str, &str, &str); 2] = [
    (
        "link.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/link.mjs"),
    ),
    (
        "link.css",
        CSS,
        include_str!("../../../../checkout-page/link.css"),
    ),
];

/// A page's key, shown once in the page address. `Debug` shows none of it.
struct PageToken(String);

impl PageToken {
    fn new() -> Result<Self, Refusal> {
        let mut secret = [0u8; TOKEN_BYTES];
        crate::key::fill_random(&mut secret)
            .map_err(|error| internal("the random source gave no page token", &error))?;
        Ok(Self(format!("{TOKEN_PREFIX}{}", hex::encode(secret))))
    }
}

impl fmt::Debug for PageToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PageToken(..)")
    }
}

/// The SHA-256 of a page token, the page's key in `link_pages`.
fn token_hash(token: &str) -> B256 {
    sha256(token.as_bytes())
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

pub(crate) fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route(OPEN_PATH, post(open))
        .route(PAGE_PATH, get(page))
        .route(FILES_PATH, get(file))
        .route(MESSAGE_PATH, post(message))
        .route(PROOF_PATH, post(proof))
}

#[derive(Serialize)]
struct OpenReply {
    /// The page's address, for the app to send its user to.
    url: String,
    /// Unix seconds.
    expires_at: i64,
}

/// `POST /v1/users/{user_id}/link-page`: opens a page on which a wallet links itself to the user
/// in the calling app. The page lives the deployment's link page lifetime, from the database's
/// clock, in whole seconds.
async fn open(
    State(api): State<Arc<Api>>,
    headers: HeaderMap,
    user_id: Result<Path<String>, PathRejection>,
) -> Result<(StatusCode, Json<OpenReply>), Refusal> {
    let (app, mut tx) = authenticate(&api.pool, &headers).await?;
    let lifetime = api.link_page_lifetime.seconds();
    let opened = insert_page(&mut tx, app, user_id, lifetime).await;
    let (token, expires_at) = commit_or_roll_back(tx, opened).await?;
    tracing::info!(app = %app.as_uuid(), "a link page was opened");
    Ok((
        StatusCode::CREATED,
        Json(OpenReply {
            url: format!(
                "{}?app_id={}#{}",
                api.public_origin.join(PAGE_PATH),
                app.as_uuid(),
                token.0
            ),
            expires_at,
        }),
    ))
}

/// Inserts a page of `app` for the user of the path that lives `lifetime` whole seconds from the
/// database's clock. Returns its token and its expiry in unix seconds.
async fn insert_page(
    conn: &mut PgConnection,
    app: AppId,
    user_id: Result<Path<String>, PathRejection>,
    lifetime: i64,
) -> Result<(PageToken, i64), Refusal> {
    let Ok(Path(user_id)) = user_id else {
        return Err(Refusal::InvalidUserId);
    };
    let user_id = UserId::parse(user_id)?;
    let token = PageToken::new()?;
    let expires_at: i64 = sqlx::query_scalar(
        "INSERT INTO link_pages (token_hash, app_id, user_id, created_at, expires_at) \
         SELECT $1, $2, $3, created_at, created_at + $4 * interval '1 second' \
         FROM date_trunc('second', now()) AS created_at \
         RETURNING extract(epoch FROM expires_at)::bigint",
    )
    .bind(Db(token_hash(&token.0)))
    .bind(Db(app))
    .bind(user_id.as_str())
    .bind(lifetime)
    .fetch_one(conn)
    .await?;
    Ok((token, expires_at))
}

/// The headers of the page and of each of its files: no inline script or style but Base
/// Account's dialog styles, and connections to the engine's origin only, besides WalletConnect's
/// relay while it is on (`checkout_page::page_policy`).
fn page_headers(
    content_type: &'static str,
    walletconnect: Option<&WalletConnect>,
) -> [(axum::http::HeaderName, String); 6] {
    [
        (CONTENT_TYPE, content_type.to_owned()),
        (CACHE_CONTROL, "no-store".to_owned()),
        (REFERRER_POLICY, "no-referrer".to_owned()),
        (
            CONTENT_SECURITY_POLICY,
            checkout_page::page_policy("'self'", walletconnect),
        ),
        (X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        (X_FRAME_OPTIONS, "DENY".to_owned()),
    ]
}

/// `GET /v1/link-page`: the page, with the chain id of the engine's checkout deployment and
/// WalletConnect's project ID when it is on. Its script (`link.mjs`) reads the app id from the
/// address's query and the token from its fragment, offers the wallets, asks the one the user
/// picks for an account, fetches the message for it, asks the wallet to sign that message, and
/// posts the signature.
async fn page(State(api): State<Arc<Api>>) -> impl IntoResponse {
    let chain_id = api.signer.deployment().chain_id.get().to_string();
    let walletconnect = api.walletconnect.as_ref();
    (
        page_headers("text/html; charset=utf-8", walletconnect),
        with_project_id(
            &PAGE_HTML.replacen(CHAIN_ID_MARKER, &chain_id, 1),
            walletconnect,
        ),
    )
}

/// `GET /v1/link-page/files/{name}`: one of the page's files.
async fn file(
    State(api): State<Arc<Api>>,
    name: Result<Path<String>, PathRejection>,
) -> Result<impl IntoResponse, Refusal> {
    let Ok(Path(name)) = name else {
        return Err(Refusal::NotFound);
    };
    let walletconnect = api.walletconnect.as_ref();
    let (content_type, body) = FILES
        .iter()
        .find(|(file, _, _)| *file == name)
        .map(|(_, content_type, body)| {
            (
                *content_type,
                axum::body::Bytes::from_static(body.as_bytes()),
            )
        })
        .or_else(|| checkout_page::shared_file(&name, walletconnect))
        .ok_or(Refusal::NotFound)?;
    Ok((page_headers(content_type, walletconnect), body))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageBody {
    app_id: String,
    page: String,
    address: String,
}

#[derive(Serialize)]
struct MessageReply {
    message: String,
}

/// `POST /v1/link-page/message`: the exact text the wallet at `address` signs on this page.
async fn message(
    State(api): State<Arc<Api>>,
    request: Request,
) -> Result<Json<MessageReply>, Refusal> {
    let body: MessageBody = read_json(
        request.into_body(),
        MAX_MESSAGE_BODY_BYTES,
        "{\"app_id\", \"page\", \"address\"}",
    )
    .await?;
    let address = wallet_address(&body.address)?;
    let app = page_app(&body.app_id)?;
    let _place = api.public.admit()?;
    let mut tx = api.pool.begin(app).await?;
    let page = open_page(&mut tx, app, &body.page).await;
    let page = roll_back(tx, page).await?;
    let message = sign_in_message(&api, app, &body.page, &page, address)?;
    Ok(Json(MessageReply {
        message: message.text(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofBody {
    app_id: String,
    page: String,
    address: String,
    signature: String,
}

#[derive(Serialize)]
struct ProofReply {
    /// The wallet now linked, in EIP-55 mixed case.
    address: String,
}

/// The `wallet_linked` message's body, in the envelope every engine message has.
#[derive(Serialize)]
struct WalletLinkedBody<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    /// When the message was made, by the database's clock: RFC 3339 in UTC.
    timestamp: &'a str,
    data: WalletLinked<'a>,
}

#[derive(Serialize)]
struct WalletLinked<'a> {
    user_id: &'a str,
    /// The wallet linked before, or null on the user's first link.
    old_address: Option<String>,
    new_address: String,
    /// The link row's proven time: RFC 3339 in UTC. Of two messages for one user, the later
    /// proven time is the later link.
    proven_at: &'a str,
}

/// `POST /v1/link-page/proof`: counts the attempt in the page's row and commits the count
/// (`count_attempt`), then checks that the wallet at `address` signed this page's message, with no
/// transaction open while the chain is read. Then one transaction marks the page used, only while
/// it is unused and unexpired by the database's clock, writes the user's wallet link, and inserts
/// the `wallet_linked` message. A page that was used or expired in between changes nothing, so of
/// any number of proofs of one page, one changes the rows. A proof keeps its attempt as on a payout
/// page (`payout_page::proof`): only a fault of the engine in the last transaction gives it back.
async fn proof(State(api): State<Arc<Api>>, request: Request) -> Result<Json<ProofReply>, Refusal> {
    let body: ProofBody = read_json(
        request.into_body(),
        MAX_PROOF_BODY_BYTES,
        "{\"app_id\", \"page\", \"address\", \"signature\"}",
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
    let app = page_app(&body.app_id)?;
    let _place = api.public.admit()?;
    let mut tx = api.pool.begin(app).await?;
    let page = count_attempt(&mut tx, app, &body.page).await;
    let page = commit_or_roll_back(tx, page).await?;
    let message = sign_in_message(&api, app, &body.page, &page, address)?;
    prove(&api.providers, &message, &signature)
        .await
        .map_err(proof_refusal)?;

    let mut tx = api.pool.begin(app).await?;
    let linked = link(&mut tx, app, &body.page, address).await;
    let linked = commit_or_roll_back(tx, linked).await;
    if matches!(linked, Err(Refusal::Internal)) {
        give_back_attempt(&api, app, &body.page).await;
    }
    linked?;
    tracing::info!(
        app = %app.as_uuid(),
        wallet = %address,
        "a wallet was linked on a link page"
    );
    Ok(Json(ProofReply {
        address: address.to_checksum(None),
    }))
}

/// Marks the page of `token` used, while it is unused and unexpired, links `address` to the page's
/// user, and inserts the `wallet_linked` message.
async fn link(
    tx: &mut Transaction<'static, Postgres>,
    app: AppId,
    token: &str,
    address: Address,
) -> Result<(), Refusal> {
    // The link commits before the page's reply says so, whatever `synchronous_commit` the server
    // or the role sets.
    sqlx::query("SET LOCAL synchronous_commit = on")
        .execute(&mut **tx)
        .await?;
    let user_id: Option<String> = sqlx::query_scalar(
        "UPDATE link_pages SET used_at = now() \
         WHERE token_hash = $1 AND app_id = $2 AND used_at IS NULL AND expires_at > now() \
         RETURNING user_id",
    )
    .bind(Db(token_hash(token)))
    .bind(Db(app))
    .fetch_optional(&mut **tx)
    .await?;
    let Some(user_id) = user_id else {
        return Err(Refusal::LinkPageUnavailable);
    };
    if contract_address(tx, address).await? {
        return Err(Refusal::LinkedWalletRefused);
    }
    // The upsert takes the link row's lock, and only then reads the clock for the proven time, so
    // of two links of one user the one that commits later has the later proven time.
    let (old_address, proven_at, timestamp): (Option<Db<Address>>, String, String) =
        sqlx::query_as(
            "INSERT INTO wallet_links (app_id, user_id, address, proven_at) \
             VALUES ($1, $2, $3, clock_timestamp()) \
             ON CONFLICT (app_id, user_id) \
                 DO UPDATE SET address = EXCLUDED.address, proven_at = clock_timestamp() \
             RETURNING old.address, to_char(new.proven_at AT TIME ZONE 'UTC', $4), \
                 to_char(clock_timestamp() AT TIME ZONE 'UTC', $4)",
        )
        .bind(Db(app))
        .bind(&user_id)
        .bind(Db(address))
        .bind(RFC3339_MICROS)
        .fetch_one(&mut **tx)
        .await?;
    let message_body = serde_json::to_string(&WalletLinkedBody {
        kind: WALLET_LINKED,
        timestamp: &timestamp,
        data: WalletLinked {
            user_id: &user_id,
            old_address: old_address.map(|old| old.0.to_checksum(None)),
            new_address: address.to_checksum(None),
            proven_at: &proven_at,
        },
    })
    .map_err(|error| internal("the wallet_linked body was not written", &error))?;
    sqlx::query(
        "INSERT INTO messages (event_id, app_id, kind, body) \
         VALUES ($1, $2, 'wallet_linked', $3)",
    )
    .bind(Uuid::now_v7())
    .bind(Db(app))
    .bind(&message_body)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Reads at most `limit` bytes of `body` and parses the JSON of `shape`. A refusal never quotes
/// the body, which holds the page token.
async fn read_json<T: DeserializeOwned>(
    body: axum::body::Body,
    limit: usize,
    shape: &str,
) -> Result<T, Refusal> {
    let bytes = read_body(body, limit).await?;
    serde_json::from_slice(&bytes)
        .map_err(|_| Refusal::InvalidBody(format!("the body must be the JSON object {shape}")))
}

/// The app a request names. An app id that is not a UUID names no page, and gets the reply a page
/// that does not exist gets.
fn page_app(text: &str) -> Result<AppId, Refusal> {
    Uuid::try_parse(text)
        .map(AppId::from_uuid)
        .map_err(|_| Refusal::LinkPageUnavailable)
}

/// An unused, unexpired page, as the database's clock tells.
struct OpenPage {
    /// Unix seconds.
    created_at: i64,
    /// Unix seconds.
    expires_at: i64,
}

/// The page of `app` that `token` names, while it is unused, unexpired, and has proof attempts
/// left. A page that does not exist, is another app's, was used, expired, or took
/// `MAX_PROOF_ATTEMPTS` proofs gets one refusal.
async fn open_page(tx: &mut PgConnection, app: AppId, token: &str) -> Result<OpenPage, Refusal> {
    let page: Option<(i64, i64)> = sqlx::query_as(
        "SELECT extract(epoch FROM created_at)::bigint, extract(epoch FROM expires_at)::bigint \
         FROM link_pages \
         WHERE token_hash = $1 AND app_id = $2 AND used_at IS NULL AND expires_at > now() \
             AND proof_attempts < $3",
    )
    .bind(Db(token_hash(token)))
    .bind(Db(app))
    .bind(MAX_PROOF_ATTEMPTS)
    .fetch_optional(tx)
    .await?;
    open_row(page)
}

/// Takes one proof attempt of `app`'s page that `token` names, while it is unused, unexpired, and
/// has an attempt left, and returns the page. The update locks the page's row and checks the count
/// again after any wait for that lock, so two proofs at one moment never both take the last
/// attempt. A page with no attempt left gets the refusal of an expired page.
async fn count_attempt(
    tx: &mut PgConnection,
    app: AppId,
    token: &str,
) -> Result<OpenPage, Refusal> {
    let page: Option<(i64, i64)> = sqlx::query_as(
        "UPDATE link_pages SET proof_attempts = proof_attempts + 1 \
         WHERE token_hash = $1 AND app_id = $2 AND used_at IS NULL AND expires_at > now() \
             AND proof_attempts < $3 \
         RETURNING extract(epoch FROM created_at)::bigint, extract(epoch FROM expires_at)::bigint",
    )
    .bind(Db(token_hash(token)))
    .bind(Db(app))
    .bind(MAX_PROOF_ATTEMPTS)
    .fetch_optional(tx)
    .await?;
    open_row(page)
}

/// Gives back the proof attempt of `app`'s page that `token` names, after a fault of the engine. A
/// failure here is logged and leaves the attempt used.
async fn give_back_attempt(api: &Api, app: AppId, token: &str) {
    let given = async {
        let mut tx = api.pool.begin(app).await?;
        sqlx::query(
            "UPDATE link_pages SET proof_attempts = proof_attempts - 1 \
             WHERE token_hash = $1 AND app_id = $2 AND proof_attempts > 0",
        )
        .bind(Db(token_hash(token)))
        .bind(Db(app))
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    };
    if let Err(error) = given.await {
        tracing::warn!(%error, "a link page's proof attempt was not given back");
    }
}

/// The open page a row of `open_page` or `count_attempt` gives, or the refusal of a missing one.
fn open_row(page: Option<(i64, i64)>) -> Result<OpenPage, Refusal> {
    let (created_at, expires_at) = page.ok_or(Refusal::LinkPageUnavailable)?;
    Ok(OpenPage {
        created_at,
        expires_at,
    })
}

/// The message the wallet at `address` signs on `app`'s page of `token`. It names the app but not
/// the user: an app's user id may hold characters EIP-4361 does not allow in a statement, and the
/// nonce ties the signature to the one page, which is the one user's.
fn sign_in_message(
    api: &Api,
    app: AppId,
    token: &str,
    page: &OpenPage,
    address: Address,
) -> Result<SignInMessage, Refusal> {
    let app = app.as_uuid();
    let statement = format!(
        "Link this wallet to your user account in the app {app}. Every send to that account in \
         that app pays this wallet."
    );
    let time = |seconds: i64| {
        SignInTime::from_unix_seconds(seconds)
            .ok_or_else(|| internal("a page time RFC 3339 cannot write", &seconds))
    };
    Ok(SignInMessage {
        origin: api.public_origin.clone(),
        address,
        statement: Statement::new(statement)
            .ok_or_else(|| internal("a statement EIP-4361 does not allow", &app))?,
        uri: format!("{}?app_id={app}", api.public_origin.join(PAGE_PATH)),
        chain_id: api.signer.deployment().chain_id.get(),
        nonce: nonce(token).ok_or_else(|| internal("a nonce EIP-4361 does not allow", &app))?,
        issued_at: time(page.created_at)?,
        expires_at: time(page.expires_at)?,
    })
}
