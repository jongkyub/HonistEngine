//! The checkout page (`docs/requirements.md` item 6, decisions 3 and 14): the page's files,
//! embedded in the binary from `checkout-page/` and served from the engine's own origin at the
//! address an order's `checkout_url` names, and the two JSON routes the page's script calls. The
//! engine serves WalletConnect's file beside them when the operator supplied one
//! (`WalletConnect`).
//!
//! The routes take no API key, because the user's browser calls them. Each runs as
//! `honist_http` in a transaction begun for the app its address names, so row-level security
//! shows it that app's rows only, and an order id of another app reads as no order at all. The
//! route rolls that transaction back before it replies, on every path (`transaction::roll_back`).

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use alloy_primitives::{Address, B256, b256, hex};
use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use honist_checkout::{Amount, ChainId, Deadline, OrderId};
use honist_db::{AppId, Db};
use serde::Serialize;
use url::Url;
use uuid::Uuid;

use crate::Api;
use crate::origin::https_or_loopback;
use crate::payout_page::sha256;
use crate::refusal::{Refusal, internal};
use crate::transaction::roll_back;

/// The pay cutoff of `docs/requirements.md` (`PAY_CUTOFF_SECONDS`): zero until the time from a pay
/// click to a block is measured, so the page offers payment up to the deadline.
pub const DEFAULT_PAY_CUTOFF: Duration = Duration::ZERO;

/// `GET`: the order as the page shows and pays it.
pub const ORDER_PATH: &str = "/v1/checkout/{app_id}/{order_id}";
/// `GET`: whether the order's receiver is still the current one.
pub const RECEIVER_PATH: &str = "/v1/checkout/{app_id}/{order_id}/receiver";
/// Under the checkout page's own path, the folder the page loads its script and style from. An
/// app id is a UUID, so no page address takes this name.
const FILES_FOLDER: &str = "files";

const HTML: &str = "text/html; charset=utf-8";
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const NO_STORE: &str = "no-store";

/// The pinned file of Base Account's SDK: `package/dist/base-account.min.js` of
/// `@base-org/account` 2.6.0, unchanged (`checkout-page/vendor/NOTES.md`). The page loads it at
/// the user's click on Base Account.
static BASE_ACCOUNT_FILE: &str =
    include_str!("../../../../checkout-page/vendor/base-account.min.js");
/// The SHA-256 of the pinned file, as `checkout-page/vendor/NOTES.md` names it.
pub const BASE_ACCOUNT_SHA256: B256 =
    b256!("efca68f8f99e74fbef4fd54e700e67bdb8564480da804c21608e672cb70754ea");
/// The pinned file's path in the page's file folder, as `checkout-page/wallets.mjs` imports it.
const BASE_ACCOUNT_PATH: &str = "vendor/base-account.min.js";
/// The styles the pinned file writes into the page, each allowed by its SHA-256: the dialog it shows
/// when the browser blocks its window, and that dialog's font. The dialog's font and images are
/// `data:` addresses.
const BASE_ACCOUNT_STYLES: &str = "'sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=' \
                                   'sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk='";

/// The SHA-256 of WalletConnect's file, the one file the operator may supply: `dist/index.umd.js`
/// of `@walletconnect/universal-provider` 2.26.1, 468,545 bytes, from the tarball
/// `https://registry.npmjs.org/@walletconnect/universal-provider/-/universal-provider-2.26.1.tgz`,
/// whose SHA-512 equals the registry's `dist.integrity`. `honist run` refuses to start with any
/// other file.
pub const WALLETCONNECT_SHA256: B256 =
    b256!("d9bd07b591a00652e40f2d4008fe96fb6ec3728457464d42087b0cead4456a84");
/// The file's path in the page's file folder, as `checkout-page/walletconnect.mjs` imports it.
const WALLETCONNECT_PATH: &str = "vendor/walletconnect.js";
/// The hosts WalletConnect's file reaches from the page: the relay, through one WebSocket, and the
/// verify server, in a hidden frame the file adds to the page.
const WALLETCONNECT_RELAY: &str = "wss://relay.walletconnect.org";
const WALLETCONNECT_VERIFY: &str = "https://verify.walletconnect.org";
/// The number of hex digits of a WalletConnect project ID.
const PROJECT_ID_DIGITS: usize = 32;
/// The text in the page's HTML that the project ID replaces, or nothing when WalletConnect is off.
const PROJECT_ID_MARKER: &str = "{walletconnect_project_id}";

/// The ID of the operator's project at WalletConnect: 32 hex digits. A page that offers
/// WalletConnect sends it to the relay, so it is no secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectId(String);

impl ProjectId {
    /// `text` when it is 32 hex digits, and None otherwise.
    pub fn parse(text: &str) -> Option<Self> {
        (text.len() == PROJECT_ID_DIGITS && text.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// WalletConnect, when the operator turned it on: the bytes of the file the engine read once at
/// start, which it serves to the page from its own origin, and the project ID. The start of
/// `honist run` checks the file's SHA-256 against `WALLETCONNECT_SHA256` before it builds this.
#[derive(Clone)]
pub struct WalletConnect {
    file: Bytes,
    project_id: ProjectId,
}

impl WalletConnect {
    pub fn new(file: Vec<u8>, project_id: ProjectId) -> Self {
        Self {
            file: Bytes::from(file),
            project_id,
        }
    }
}

/// `bytes` when their SHA-256 is `WALLETCONNECT_SHA256`, and None for any other bytes: the check
/// the start of `honist run` makes on the file the operator names before the engine serves it.
pub fn pinned_walletconnect_file(bytes: Vec<u8>) -> Option<Vec<u8>> {
    (sha256(&bytes) == WALLETCONNECT_SHA256).then_some(bytes)
}

const PAGE_HTML: &str = include_str!("../../../../checkout-page/index.html");
/// The files the page loads, by name, besides the two vendored ones (`vendored_file`): its modules
/// and its style. The page's route serves no other file in `checkout-page/`.
const FILES: [(&str, &str, &str); 11] = [
    (
        "main.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/main.mjs"),
    ),
    (
        "checkout.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/checkout.mjs"),
    ),
    (
        "abi.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/abi.mjs"),
    ),
    (
        "keccak.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/keccak.mjs"),
    ),
    (
        "amount.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/amount.mjs"),
    ),
    (
        "eip712.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/eip712.mjs"),
    ),
    (
        "rpc.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/rpc.mjs"),
    ),
    (
        "wallets.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/wallets.mjs"),
    ),
    (
        "walletconnect.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/walletconnect.mjs"),
    ),
    (
        "qr.mjs",
        JAVASCRIPT,
        include_str!("../../../../checkout-page/qr.mjs"),
    ),
    (
        "page.css",
        CSS,
        include_str!("../../../../checkout-page/page.css"),
    ),
];

/// The node the checkout page reads the chain through, from the user's browser: a public
/// address meant for browsers. It is never one of the engine's own node providers, whose
/// addresses can carry keys, and it has no user name or password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageNode(Url);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PageNodeError {
    #[error("the page's node address is not a URL")]
    NotAUrl,
    #[error("the page's node address must be https://, or http:// to a loopback host")]
    NotHttps,
    #[error("the page's node address must carry no user name, password, or fragment")]
    NotPublic,
}

impl PageNode {
    pub fn parse(text: &str) -> Result<Self, PageNodeError> {
        let url = Url::parse(text).map_err(|_| PageNodeError::NotAUrl)?;
        if !https_or_loopback(&url) {
            return Err(PageNodeError::NotHttps);
        }
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err(PageNodeError::NotPublic);
        }
        Ok(Self(url))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The content security policy of the page and its files: scripts and styles from the
    /// engine's own origin only, besides the styles of Base Account's dialog by their hashes, no
    /// inline script, connections to the engine's origin and this node only, no framing, and no
    /// string written into the page as HTML. With WalletConnect on, connections to its relay too,
    /// and frames from its verify server; nothing else changes.
    fn page_policy(&self, walletconnect: Option<&WalletConnect>) -> String {
        let (relay, frames) = match walletconnect {
            Some(_) => (
                format!(" {WALLETCONNECT_RELAY}"),
                format!(" frame-src {WALLETCONNECT_VERIFY};"),
            ),
            None => (String::new(), String::new()),
        };
        format!(
            "default-src 'none'; script-src 'self'; style-src 'self' {BASE_ACCOUNT_STYLES}; \
             font-src data:; img-src data:; connect-src 'self' {}{relay};{frames} \
             base-uri 'none'; form-action 'none'; frame-ancestors 'none'; \
             require-trusted-types-for 'script'; trusted-types 'none'",
            self.0.origin().ascii_serialization()
        )
    }
}

/// `bytes` when their SHA-256 is `expected`, and None for any other bytes: the check the engine
/// runs on the pinned file of Base Account's SDK before it serves the file.
pub fn pinned_file(bytes: &str, expected: B256) -> Option<&str> {
    (sha256(bytes.as_bytes()) == expected).then_some(bytes)
}

/// The pinned file of Base Account's SDK, once its bytes are checked against
/// `BASE_ACCOUNT_SHA256`, or None when they are other bytes: then the page does not get the file.
/// The check runs once, at the first request for the file.
fn base_account_file() -> Option<&'static str> {
    static CHECKED: LazyLock<Option<&'static str>> = LazyLock::new(|| {
        let checked = pinned_file(BASE_ACCOUNT_FILE, BASE_ACCOUNT_SHA256);
        if checked.is_none() {
            tracing::error!(
                "the embedded Base Account file is not the pinned one; it is not served"
            );
        }
        checked
    });
    *CHECKED
}

/// A vendored script the page loads, by its path in the page's file folder: the pinned file of
/// Base Account's SDK once its bytes are checked, and WalletConnect's file, the bytes the engine
/// read at start, only while `walletconnect` is on.
fn vendored_file(name: &str, walletconnect: Option<&WalletConnect>) -> Option<Bytes> {
    match name {
        BASE_ACCOUNT_PATH => base_account_file().map(|file| Bytes::from_static(file.as_bytes())),
        WALLETCONNECT_PATH => walletconnect.map(|on| on.file.clone()),
        _ => None,
    }
}

/// The path part of the checkout page's base address: what follows its scheme and host, with no
/// trailing slash. `https://pay.example/checkout/` gives `/checkout`, and a bare origin gives
/// the empty path.
fn base_path(base: &str) -> &str {
    let after_scheme = base.split_once("://").map_or(base, |(_, rest)| rest);
    after_scheme
        .find('/')
        .map_or("", |slash| &after_scheme[slash..])
        .trim_end_matches('/')
}

/// The page at `{base}/{app_id}/{order_id}`, its files at `{base}/files/{name}`, where a name may
/// hold a folder, and the two JSON routes, where `{base}` is the path of `checkout_page_base`.
pub(crate) fn routes(checkout_page_base: &str) -> Router<Arc<Api>> {
    let base = base_path(checkout_page_base);
    Router::new()
        .route(&format!("{base}/{{app_id}}/{{order_id}}"), get(page))
        .route(&format!("{base}/{FILES_FOLDER}/{{*name}}"), get(file))
        .route(ORDER_PATH, get(order))
        .route(RECEIVER_PATH, get(receiver))
}

/// The headers of the page and of each of its files.
fn page_headers(api: &Api, content_type: &'static str) -> [(axum::http::HeaderName, String); 6] {
    [
        (CONTENT_TYPE, content_type.to_owned()),
        (CACHE_CONTROL, NO_STORE.to_owned()),
        (
            CONTENT_SECURITY_POLICY,
            api.page_node.page_policy(api.walletconnect.as_ref()),
        ),
        (REFERRER_POLICY, "no-referrer".to_owned()),
        (X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        (X_FRAME_OPTIONS, "DENY".to_owned()),
    ]
}

/// `GET {base}/{app_id}/{order_id}`: the page. In place of `PROJECT_ID_MARKER` its HTML holds the
/// project ID when WalletConnect is on, which makes the page offer it, and nothing when it is off.
/// The page's script reads the app id and the order id from the address and asks the order route
/// for the rest, so every address under the base gets the same page.
async fn page(State(api): State<Arc<Api>>) -> impl IntoResponse {
    let project_id = api
        .walletconnect
        .as_ref()
        .map_or("", |on| on.project_id.as_str());
    (
        page_headers(&api, HTML),
        PAGE_HTML.replacen(PROJECT_ID_MARKER, project_id, 1),
    )
}

/// `GET {base}/files/{name}`: one of the page's files.
async fn file(
    State(api): State<Arc<Api>>,
    name: Result<Path<String>, PathRejection>,
) -> Result<impl IntoResponse, Refusal> {
    let Ok(Path(name)) = name else {
        return Err(Refusal::NotFound);
    };
    let (content_type, body) = FILES
        .iter()
        .find(|(file, _, _)| *file == name)
        .map(|(_, content_type, body)| (*content_type, Bytes::from_static(body.as_bytes())))
        .or_else(|| vendored_file(&name, api.walletconnect.as_ref()).map(|body| (JAVASCRIPT, body)))
        .ok_or(Refusal::NotFound)?;
    Ok((page_headers(&api, content_type), body))
}

/// The app and order an address names, or the refusal an unknown order gets.
fn named_order(
    ids: Result<Path<(String, String)>, PathRejection>,
) -> Result<(AppId, OrderId), Refusal> {
    let Ok(Path((app, order))) = ids else {
        return Err(Refusal::OrderNotFound);
    };
    let app = Uuid::try_parse(&app).map_err(|_| Refusal::OrderNotFound)?;
    let order = Uuid::try_parse(&order).map_err(|_| Refusal::OrderNotFound)?;
    Ok((AppId::from_uuid(app), OrderId::from_uuid(order)))
}

/// The five signed terms, as the checkout contract takes them: the order id as its 16 bytes in
/// hex, and every number as a string of decimal digits.
#[derive(Serialize)]
struct PageTerms {
    order_id: String,
    token: String,
    amount: String,
    receiver: String,
    deadline: String,
}

/// What the page needs to show and pay an order, and nothing about the user it is for.
#[derive(Serialize)]
struct PageOrder {
    id: Uuid,
    terms: PageTerms,
    signature: String,
    checkout_contract: String,
    chain_id: String,
    token_decimals: u8,
    app_name: String,
    status: String,
    pay_cutoff_seconds: String,
    node: String,
}

type PageOrderRow = (
    String,
    Db<Address>,
    Db<Amount>,
    Db<Deadline>,
    Vec<u8>,
    Db<Address>,
    i16,
    Db<ChainId>,
    Db<Address>,
    String,
);

/// `GET /v1/checkout/{app_id}/{order_id}`: the order for the page. An order id the app does not
/// have, whether another app has it or none does, gets the refusal an unknown order gets.
async fn order(
    State(api): State<Arc<Api>>,
    ids: Result<Path<(String, String)>, PathRejection>,
) -> impl IntoResponse {
    ([(CACHE_CONTROL, NO_STORE)], read_order(&api, ids).await)
}

async fn read_order(
    api: &Api,
    ids: Result<Path<(String, String)>, PathRejection>,
) -> Result<Json<PageOrder>, Refusal> {
    let _place = api.public.admit()?;
    let (app, id) = named_order(ids)?;
    let mut tx = api.pool.begin(app).await?;
    let row: Result<Option<PageOrderRow>, sqlx::Error> = sqlx::query_as(
        "SELECT o.status::text, o.receiver, o.amount, o.deadline, o.signature, t.address, \
             t.decimals, c.chain_id, c.address, a.name \
         FROM orders o \
         JOIN tokens t ON t.id = o.token_id \
         JOIN checkout_contracts c ON c.id = o.checkout_contract_id \
         JOIN apps a ON a.id = o.app_id \
         WHERE o.app_id = $1 AND o.id = $2",
    )
    .bind(Db(app))
    .bind(Db(id))
    .fetch_optional(&mut *tx)
    .await;
    let row = roll_back(tx, row).await?;
    let (status, receiver, amount, deadline, signature, token, decimals, chain, contract, name) =
        row.ok_or(Refusal::OrderNotFound)?;
    let checksummed = |address: Db<Address>| address.0.to_checksum(None);
    Ok(Json(PageOrder {
        id: id.as_uuid(),
        terms: PageTerms {
            order_id: hex::encode_prefixed(id.to_bytes16()),
            token: checksummed(token),
            amount: amount.0.get().to_string(),
            receiver: checksummed(receiver),
            deadline: deadline.0.unix_seconds().to_string(),
        },
        signature: hex::encode_prefixed(&signature),
        checkout_contract: checksummed(contract),
        chain_id: chain.0.get().to_string(),
        token_decimals: u8::try_from(decimals)
            .map_err(|_| internal("token decimals above 255", &decimals))?,
        app_name: name,
        status,
        pay_cutoff_seconds: api.pay_cutoff_seconds.to_string(),
        node: api.page_node.as_str().to_owned(),
    }))
}

#[derive(Serialize)]
struct ReceiverAnswer {
    receiver_current: bool,
}

/// `GET /v1/checkout/{app_id}/{order_id}/receiver`: whether the order's stored receiver equals the
/// app's payout wallet in the database at this moment. Nothing stores the answer.
async fn receiver(
    State(api): State<Arc<Api>>,
    ids: Result<Path<(String, String)>, PathRejection>,
) -> impl IntoResponse {
    (
        [(CACHE_CONTROL, NO_STORE)],
        receiver_current(&api, ids).await,
    )
}

async fn receiver_current(
    api: &Api,
    ids: Result<Path<(String, String)>, PathRejection>,
) -> Result<Json<ReceiverAnswer>, Refusal> {
    let _place = api.public.admit()?;
    let (app, id) = named_order(ids)?;
    let mut tx = api.pool.begin(app).await?;
    let current: Result<Option<bool>, sqlx::Error> = sqlx::query_scalar(
        "SELECT o.receiver = a.payout_wallet FROM orders o JOIN apps a ON a.id = o.app_id \
         WHERE o.app_id = $1 AND o.id = $2",
    )
    .bind(Db(app))
    .bind(Db(id))
    .fetch_optional(&mut *tx)
    .await;
    let current = roll_back(tx, current).await?;
    let receiver_current = current.ok_or(Refusal::OrderNotFound)?;
    Ok(Json(ReceiverAnswer { receiver_current }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_path_is_the_part_after_the_host() {
        assert_eq!(base_path("https://pay.example/checkout/"), "/checkout");
        assert_eq!(base_path("https://pay.example/a/b"), "/a/b");
        assert_eq!(base_path("https://pay.example"), "");
        assert_eq!(base_path("http://127.0.0.1:8080/"), "");
    }

    #[test]
    fn a_page_node_is_public() {
        assert!(PageNode::parse("https://sepolia.base.org").is_ok());
        assert!(PageNode::parse("http://127.0.0.1:8545/").is_ok());
        assert_eq!(
            PageNode::parse("http://node.example/"),
            Err(PageNodeError::NotHttps)
        );
        assert_eq!(
            PageNode::parse("https://user:key@node.example/"),
            Err(PageNodeError::NotPublic)
        );
        assert_eq!(PageNode::parse("node"), Err(PageNodeError::NotAUrl));
    }

    #[test]
    fn a_project_id_is_32_hex_digits() {
        assert!(ProjectId::parse("0123456789abcdefABCDEF0123456789").is_some());
        assert!(ProjectId::parse("0123456789abcdef0123456789abcde").is_none());
        assert!(ProjectId::parse("0123456789abcdef0123456789abcdef0").is_none());
        assert!(ProjectId::parse("0123456789abcdef0123456789abcdeg").is_none());
        assert!(ProjectId::parse("").is_none());
    }
}
