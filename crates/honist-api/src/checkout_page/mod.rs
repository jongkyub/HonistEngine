//! The checkout page (`docs/requirements.md` items 6 and 8, decisions 3 and 14): the page's files,
//! embedded in the binary from `checkout-page/` and served from the engine's own origin at the
//! address an order's `checkout_url` names, and the two JSON routes the page's script calls. The
//! files the link page shares with it, the module that finds the wallets and the pinned file of
//! Base Account's SDK, are embedded here once and served to both pages, and so is WalletConnect's
//! file when the operator supplied one (`WalletConnect`).
//!
//! The routes take no API key, because the user's browser calls them. Each runs as
//! `honist_http` in a transaction begun for the app its address names, so row-level security
//! shows it that app's rows only, and an order id of another app reads as no order at all. The
//! route rolls that transaction back before it replies, on every path (`transaction::roll_back`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use alloy_primitives::{Address, B256, U256, b256, hex};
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
use honist_checkout::{
    Amount, ChainId, CheckedAt, CheckoutDeployment, Deadline, OrderId, OrderTerms, SIGNATURE_LEN,
    TokenAddress, WalletAddress,
};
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
pub(crate) const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
pub(crate) const CSS: &str = "text/css; charset=utf-8";
const NO_STORE: &str = "no-store";

/// The pinned file of Base Account's SDK: `package/dist/base-account.min.js` of
/// `@base-org/account` 2.6.0, unchanged (`checkout-page/vendor/NOTES.md`). This one copy in the
/// binary is what both pages load, at the user's click on Base Account.
static BASE_ACCOUNT_FILE: &str =
    include_str!("../../../../checkout-page/vendor/base-account.min.js");
/// The SHA-256 of the pinned file, as `checkout-page/vendor/NOTES.md` names it.
pub const BASE_ACCOUNT_SHA256: B256 =
    b256!("efca68f8f99e74fbef4fd54e700e67bdb8564480da804c21608e672cb70754ea");
/// The pinned file's path in a page's file folder, as `checkout-page/wallets.mjs` imports it.
pub(crate) const BASE_ACCOUNT_PATH: &str = "vendor/base-account.min.js";
/// The module that finds the wallets and loads Base Account, for both pages.
static WALLETS_FILE: &str = include_str!("../../../../checkout-page/wallets.mjs");
const WALLETS_PATH: &str = "wallets.mjs";
/// The styles the pinned file writes into a page, each allowed by its SHA-256: the dialog it shows
/// when the browser blocks its window, and that dialog's font. The dialog's font and images are
/// `data:` addresses.
const BASE_ACCOUNT_STYLES: &str = "'sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=' \
                                   'sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk='";
/// The module that connects a phone wallet through WalletConnect's file, and the module that draws
/// the QR code of the address the phone scans, for both pages.
static WALLETCONNECT_MODULE: &str = include_str!("../../../../checkout-page/walletconnect.mjs");
const WALLETCONNECT_MODULE_PATH: &str = "walletconnect.mjs";
static QR_MODULE: &str = include_str!("../../../../checkout-page/qr.mjs");
const QR_MODULE_PATH: &str = "qr.mjs";

/// The SHA-256 of WalletConnect's file, the one file the operator may supply: `dist/index.umd.js`
/// of `@walletconnect/universal-provider` 2.26.1, 468,545 bytes, from the tarball
/// `https://registry.npmjs.org/@walletconnect/universal-provider/-/universal-provider-2.26.1.tgz`,
/// whose SHA-512 equals the registry's `dist.integrity`. `honist run` refuses to start with any
/// other file.
pub const WALLETCONNECT_SHA256: B256 =
    b256!("d9bd07b591a00652e40f2d4008fe96fb6ec3728457464d42087b0cead4456a84");
/// The file's path in a page's file folder, as `checkout-page/walletconnect.mjs` imports it.
const WALLETCONNECT_PATH: &str = "vendor/walletconnect.js";
/// The hosts WalletConnect's file reaches from a page: the relay, through one WebSocket, and the
/// verify server, in a hidden frame the file adds to the page.
const WALLETCONNECT_RELAY: &str = "wss://relay.walletconnect.org";
const WALLETCONNECT_VERIFY: &str = "https://verify.walletconnect.org";
/// The number of hex digits of a WalletConnect project ID.
const PROJECT_ID_DIGITS: usize = 32;
/// The text in each page's HTML that the project ID replaces, or nothing when WalletConnect is off.
pub(crate) const PROJECT_ID_MARKER: &str = "{walletconnect_project_id}";

/// The ID of the operator's project at WalletConnect: 32 hex digits. Every page that offers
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
/// start, which it serves to both pages from its own origin, and the project ID. The start of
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

/// The text each page's HTML holds in place of `PROJECT_ID_MARKER`: the project ID when
/// WalletConnect is on, which makes the page offer it, and nothing when it is off.
pub(crate) fn with_project_id(html: &str, walletconnect: Option<&WalletConnect>) -> String {
    html.replacen(
        PROJECT_ID_MARKER,
        walletconnect.map_or("", |on| on.project_id.as_str()),
        1,
    )
}

const PAGE_HTML: &str = include_str!("../../../../checkout-page/index.html");
/// The files the page loads, by name, besides those it shares with the link page
/// (`shared_file`): its modules and its style. The page's route serves no other file in
/// `checkout-page/`. The link page's route serves two more from there, `link.mjs` and `link.css`
/// (`link_page::FILES`).
const FILES: [(&str, &str, &str); 8] = [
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

    /// The content security policy of the page and its files (`page_policy`), with connections
    /// to the engine's origin and this node only, and WalletConnect's hosts when it is on.
    fn page_policy(&self, walletconnect: Option<&WalletConnect>) -> String {
        page_policy(
            &format!("'self' {}", self.0.origin().ascii_serialization()),
            walletconnect,
        )
    }
}

/// The content security policy of the checkout page and the link page, and of their files:
/// scripts and styles from the engine's own origin only, besides the styles of Base Account's
/// dialog by their hashes, no inline script, connections to `connect` only, no framing, and no
/// string written into the page as HTML. With WalletConnect on, connections to its relay too, and
/// frames from its verify server; nothing else changes.
pub(crate) fn page_policy(connect: &str, walletconnect: Option<&WalletConnect>) -> String {
    let (relay, frames) = match walletconnect {
        Some(_) => (
            format!(" {WALLETCONNECT_RELAY}"),
            format!(" frame-src {WALLETCONNECT_VERIFY};"),
        ),
        None => (String::new(), String::new()),
    };
    format!(
        "default-src 'none'; script-src 'self'; style-src 'self' {BASE_ACCOUNT_STYLES}; \
         font-src data:; img-src data:; connect-src {connect}{relay};{frames} base-uri 'none'; \
         form-action 'none'; frame-ancestors 'none'; require-trusted-types-for 'script'; \
         trusted-types 'none'"
    )
}

/// `bytes` when their SHA-256 is `expected`, and None for any other bytes: the check the engine
/// runs on the pinned file of Base Account's SDK before it serves the file.
pub fn pinned_file(bytes: &str, expected: B256) -> Option<&str> {
    (sha256(bytes.as_bytes()) == expected).then_some(bytes)
}

/// The pinned file of Base Account's SDK, once its bytes are checked against
/// `BASE_ACCOUNT_SHA256`, or None when they are other bytes: then neither page gets the file.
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

/// A file both pages load, by its path in a page's file folder, with its content type: the
/// module that finds the wallets, the pinned file of Base Account's SDK once its bytes are
/// checked, the modules of WalletConnect and the QR code, and WalletConnect's file, the bytes the
/// engine read at start, only while `walletconnect` is on.
pub(crate) fn shared_file(
    name: &str,
    walletconnect: Option<&WalletConnect>,
) -> Option<(&'static str, Bytes)> {
    match name {
        WALLETS_PATH => Some((JAVASCRIPT, Bytes::from_static(WALLETS_FILE.as_bytes()))),
        BASE_ACCOUNT_PATH => {
            base_account_file().map(|file| (JAVASCRIPT, Bytes::from_static(file.as_bytes())))
        }
        WALLETCONNECT_MODULE_PATH => Some((
            JAVASCRIPT,
            Bytes::from_static(WALLETCONNECT_MODULE.as_bytes()),
        )),
        QR_MODULE_PATH => Some((JAVASCRIPT, Bytes::from_static(QR_MODULE.as_bytes()))),
        WALLETCONNECT_PATH => walletconnect.map(|on| (JAVASCRIPT, on.file.clone())),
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

/// `GET {base}/{app_id}/{order_id}`: the page, with WalletConnect's project ID when it is on. Its
/// script reads the app id and the order id from the address and asks the order route for the
/// rest, so every address under the base gets the same page.
async fn page(State(api): State<Arc<Api>>) -> impl IntoResponse {
    (
        page_headers(&api, HTML),
        with_project_id(PAGE_HTML, api.walletconnect.as_ref()),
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
        .or_else(|| shared_file(&name, api.walletconnect.as_ref()))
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
    kind: String,
    status: String,
    pay_cutoff_seconds: String,
    node: String,
}

type PageOrderRow = (
    String,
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
        "SELECT o.kind::text, o.status::text, o.receiver, o.amount, o.deadline, o.signature, \
             t.address, t.decimals, c.chain_id, c.address, a.name \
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
    let (
        kind,
        status,
        receiver,
        amount,
        deadline,
        signature,
        token,
        decimals,
        chain,
        contract,
        name,
    ) = row.ok_or(Refusal::OrderNotFound)?;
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
        kind,
        status,
        pay_cutoff_seconds: api.pay_cutoff_seconds.to_string(),
        node: api.page_node.as_str().to_owned(),
    }))
}

/// How long before the newest stored block's time a receiver check is dated. The contract refuses
/// a check dated after the time of the block that holds the payment, and the checkout page's node
/// and the wallet's node each run the payment at their own newest block, which can be a few blocks
/// behind the block the engine holds. 10 seconds are about 50 Base blocks, which come five a
/// second: a first value, to be measured at the Base Sepolia deploy.
const RECEIVER_CHECK_BACKDATE: Duration = Duration::from_secs(10);

/// The most receiver checks the receiver route keeps, one per order. A kept check serves only
/// while the newest stored block stays the same, about one second, so the map needs room for the
/// orders whose pages call the route within that second: 1,024 is far more than the
/// `MAX_PUBLIC_REQUESTS` (16) public requests that run at once can make in it. When the map is
/// full, the check kept longest goes first.
const MAX_KEPT_RECEIVER_CHECKS: usize = 1024;

/// What a receiver check was signed for besides its order: the order's receiver, the order's
/// checkout contract, and the check's time.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CheckedFor {
    receiver: WalletAddress,
    contract: CheckoutDeployment,
    checked_at: CheckedAt,
}

/// The receiver check the route signed last for each order, at most `MAX_KEPT_RECEIVER_CHECKS`,
/// so a call within one block that finds the kept check gets it without a call to the signer,
/// which can be a paid call to a cloud key service. Calls that arrive before the first call's
/// check is kept each call the signer, at most `MAX_PUBLIC_REQUESTS` at once.
pub(crate) struct ReceiverChecks(Mutex<Kept>);

#[derive(Default)]
struct Kept {
    checks: HashMap<OrderId, (CheckedFor, [u8; SIGNATURE_LEN])>,
    /// Each order of `checks` once, the one kept longest first.
    first_kept: VecDeque<OrderId>,
}

impl ReceiverChecks {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(Kept::default()))
    }

    /// The signature kept for `order` when it was signed for exactly `checked_for`.
    fn kept(&self, order: OrderId, checked_for: CheckedFor) -> Option<[u8; SIGNATURE_LEN]> {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.checks
            .get(&order)
            .and_then(|(signed_for, signature)| (*signed_for == checked_for).then_some(*signature))
    }

    /// Keeps `signature` as `order`'s check for `checked_for`, in place of the one kept before.
    fn keep(&self, order: OrderId, checked_for: CheckedFor, signature: [u8; SIGNATURE_LEN]) {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if kept
            .checks
            .insert(order, (checked_for, signature))
            .is_none()
        {
            kept.first_kept.push_back(order);
        }
        while kept.checks.len() > MAX_KEPT_RECEIVER_CHECKS {
            let Some(oldest) = kept.first_kept.pop_front() else {
                break;
            };
            kept.checks.remove(&oldest);
        }
    }
}

#[derive(Serialize)]
struct ReceiverAnswer {
    receiver_current: bool,
    /// Only while the receiver is current.
    #[serde(skip_serializing_if = "Option::is_none")]
    receiver_check: Option<ReceiverCheck>,
}

/// The engine's signature that the order's receiver was current at chain time `checked_at`, which
/// `pay` and `payWithPermit` take beside the terms: `checked_at` as a string of decimal digits,
/// the signature as 65 bytes of hex.
#[derive(Serialize)]
struct ReceiverCheck {
    checked_at: String,
    signature: String,
}

/// Whether the order's receiver is current, its signed terms, the time of the newest stored block
/// of its token's chain (none when no block of that chain is stored), and the order's own checkout
/// contract row: its chain, address, and signer.
type ReceiverRow = (
    bool,
    Db<WalletAddress>,
    Db<TokenAddress>,
    Db<Amount>,
    Db<Deadline>,
    Option<Db<U256>>,
    Db<ChainId>,
    Db<Address>,
    Db<Address>,
);

/// `GET /v1/checkout/{app_id}/{order_id}/receiver`: whether the order's stored receiver equals,
/// in the database at this moment, the app's payout wallet for a purchase or the receiving user's
/// linked wallet for a send, and while it does, a receiver check for it, signed for the order's own
/// checkout contract. An order whose contract names another signer than the engine's key gets the
/// refusal `signing_key_rotated` (409). The database stores nothing of the answer.
async fn receiver(
    State(api): State<Arc<Api>>,
    ids: Result<Path<(String, String)>, PathRejection>,
) -> impl IntoResponse {
    (
        [(CACHE_CONTROL, NO_STORE)],
        receiver_current(&api, ids).await,
    )
}

/// One statement reads the receiver comparison, the order's terms, the newest stored block of the
/// order's token's chain, and the order's own checkout contract row, so all four come from one
/// snapshot. Its transaction ends before the signer is called. The check is signed with the
/// engine's key for the order's own contract, the one the order was signed for, whether or not
/// that contract is still in use (`OrderSigner::for_deployment`); when that contract names
/// another signer, the key was replaced with it, and the route signs nothing and refuses with
/// `SigningKeyRotated`. The check is dated `RECEIVER_CHECK_BACKDATE` before the block's time, the
/// chain's own time, which the contract compares the check with; and it signs the stored terms for
/// the stored contract, so nothing in it comes from the request beyond the ids that find the order.
/// A receiver replaced while the signer signs still gets a check, true for the snapshot it was read
/// in: the contract takes such a check for `RECEIVER_CHECK_LIFETIME_SECONDS` of chain time only.
///
/// The route reads the order and its current receiver on every call. It signs only when it keeps
/// no check for the order with the same receiver, contract, and time (`ReceiverChecks`); otherwise
/// it answers the kept check, which is the one it would sign. A replaced receiver reads as not
/// current at the next call, before any kept check is looked at.
async fn receiver_current(
    api: &Api,
    ids: Result<Path<(String, String)>, PathRejection>,
) -> Result<Json<ReceiverAnswer>, Refusal> {
    let _place = api.public.admit()?;
    let (app, id) = named_order(ids)?;
    let mut tx = api.pool.begin(app).await?;
    let read: Result<Option<ReceiverRow>, sqlx::Error> = sqlx::query_as(
        "SELECT COALESCE(o.receiver = CASE o.kind \
                 WHEN 'purchase' THEN (SELECT a.payout_wallet FROM apps a WHERE a.id = o.app_id) \
                 WHEN 'send' THEN (SELECT l.address FROM wallet_links l \
                     WHERE l.app_id = o.app_id AND l.user_id = o.receiving_user_id) \
             END, false), \
             o.receiver, t.address, o.amount, o.deadline, \
             (SELECT b.block_time FROM block_fingerprints b WHERE b.chain_id = t.chain_id \
                 ORDER BY b.number DESC LIMIT 1), \
             c.chain_id, c.address, c.signer \
         FROM orders o JOIN tokens t ON t.id = o.token_id \
         JOIN checkout_contracts c ON c.id = o.checkout_contract_id \
         WHERE o.app_id = $1 AND o.id = $2",
    )
    .bind(Db(app))
    .bind(Db(id))
    .fetch_optional(&mut *tx)
    .await;
    let read = roll_back(tx, read).await?;
    let (current, receiver, token, amount, deadline, block_time, chain_id, contract, signer) =
        read.ok_or(Refusal::OrderNotFound)?;
    let order_contract = CheckoutDeployment {
        chain_id: chain_id.0,
        contract: contract.0,
        signer: signer.0,
    };
    let order_signer = api
        .signer
        .for_deployment(order_contract)
        .map_err(|_| Refusal::SigningKeyRotated)?;
    if !current {
        return Ok(Json(ReceiverAnswer {
            receiver_current: false,
            receiver_check: None,
        }));
    }
    let block_time = block_time.ok_or(Refusal::NoBlock)?.0;
    let checked_at = u64::try_from(block_time)
        .ok()
        .and_then(|time| time.checked_sub(RECEIVER_CHECK_BACKDATE.as_secs()))
        .map(CheckedAt::from_unix_seconds)
        .ok_or_else(|| internal("block time outside a receiver check's range", &block_time))?;
    let checked_for = CheckedFor {
        receiver: receiver.0,
        contract: order_contract,
        checked_at,
    };
    let signature = match api.receiver_checks.kept(id, checked_for) {
        Some(signature) => signature,
        None => {
            let terms = OrderTerms {
                order_id: id,
                token: token.0,
                amount: amount.0,
                receiver: receiver.0,
                deadline: deadline.0,
            };
            let signature = order_signer
                .sign_receiver_check(&terms, checked_at)
                .await
                .map_err(|error| {
                    tracing::error!(%error, "the order signer gave no receiver check");
                    Refusal::SignerFailed
                })?;
            api.receiver_checks.keep(id, checked_for, signature);
            signature
        }
    };
    Ok(Json(ReceiverAnswer {
        receiver_current: true,
        receiver_check: Some(ReceiverCheck {
            checked_at: checked_at.unix_seconds().to_string(),
            signature: hex::encode_prefixed(signature),
        }),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked_for(seconds: u64) -> CheckedFor {
        CheckedFor {
            receiver: WalletAddress::new(Address::repeat_byte(0x11)).expect("a wallet"),
            contract: CheckoutDeployment {
                chain_id: ChainId::new(84532),
                contract: Address::repeat_byte(0x22),
                signer: Address::repeat_byte(0x33),
            },
            checked_at: CheckedAt::from_unix_seconds(seconds),
        }
    }

    fn order(n: u128) -> OrderId {
        OrderId::from_uuid(Uuid::from_u128(n))
    }

    /// The map keeps at most `MAX_KEPT_RECEIVER_CHECKS` checks, one per order, and lets the one
    /// kept longest go first; a check kept again for its order takes no second room.
    #[test]
    fn the_kept_receiver_checks_are_bounded_and_the_oldest_goes_first() {
        let checks = ReceiverChecks::new();
        let at = checked_for(1);
        for n in 0..MAX_KEPT_RECEIVER_CHECKS as u128 {
            checks.keep(order(n), at, [1; SIGNATURE_LEN]);
        }
        checks.keep(order(0), checked_for(2), [2; SIGNATURE_LEN]);
        assert_eq!(
            checks.kept(order(0), checked_for(2)),
            Some([2; SIGNATURE_LEN])
        );
        assert_eq!(checks.kept(order(0), at), None);
        assert_eq!(checks.kept(order(1), at), Some([1; SIGNATURE_LEN]));

        let past = MAX_KEPT_RECEIVER_CHECKS as u128;
        checks.keep(order(past), at, [3; SIGNATURE_LEN]);
        assert_eq!(checks.kept(order(0), checked_for(2)), None);
        assert_eq!(checks.kept(order(1), at), Some([1; SIGNATURE_LEN]));
        assert_eq!(checks.kept(order(past), at), Some([3; SIGNATURE_LEN]));
        let kept = checks.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(kept.checks.len(), MAX_KEPT_RECEIVER_CHECKS);
        assert_eq!(kept.first_kept.len(), MAX_KEPT_RECEIVER_CHECKS);
    }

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
