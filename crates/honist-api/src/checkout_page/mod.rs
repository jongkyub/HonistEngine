//! The checkout page (`docs/requirements.md` items 6 and 8, decisions 3 and 14): the page's files,
//! embedded in the binary from `checkout-page/` and served from the engine's own origin at the
//! address an order's `checkout_url` names, and the two JSON routes the page's script calls.
//!
//! The routes take no API key, because the user's browser calls them. Each runs as
//! `honist_http` in a transaction begun for the app its address names, so row-level security
//! shows it that app's rows only, and an order id of another app reads as no order at all. The
//! route rolls that transaction back before it replies, on every path (`transaction::roll_back`).

use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{Address, hex};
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

const PAGE_HTML: &str = include_str!("../../../../checkout-page/index.html");
/// The files the page loads, by name: its modules and its style. Nothing else in
/// `checkout-page/` is served.
const FILES: [(&str, &str, &str); 9] = [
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
    /// engine's own origin only, no inline script, connections to the engine's origin and this
    /// node only, no framing, and no string written into the page as HTML.
    fn page_policy(&self) -> String {
        format!(
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self' {}; \
             base-uri 'none'; form-action 'none'; frame-ancestors 'none'; \
             require-trusted-types-for 'script'; trusted-types 'none'",
            self.0.origin().ascii_serialization()
        )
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

/// The page at `{base}/{app_id}/{order_id}`, its files at `{base}/files/{name}`, and the two JSON
/// routes, where `{base}` is the path of `checkout_page_base`.
pub(crate) fn routes(checkout_page_base: &str) -> Router<Arc<Api>> {
    let base = base_path(checkout_page_base);
    Router::new()
        .route(&format!("{base}/{{app_id}}/{{order_id}}"), get(page))
        .route(&format!("{base}/{FILES_FOLDER}/{{name}}"), get(file))
        .route(ORDER_PATH, get(order))
        .route(RECEIVER_PATH, get(receiver))
}

/// The headers of the page and of each of its files.
fn page_headers(api: &Api, content_type: &'static str) -> [(axum::http::HeaderName, String); 6] {
    [
        (CONTENT_TYPE, content_type.to_owned()),
        (CACHE_CONTROL, NO_STORE.to_owned()),
        (CONTENT_SECURITY_POLICY, api.page_node.page_policy()),
        (REFERRER_POLICY, "no-referrer".to_owned()),
        (X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        (X_FRAME_OPTIONS, "DENY".to_owned()),
    ]
}

/// `GET {base}/{app_id}/{order_id}`: the page. Its script reads the app id and the order id from
/// the address and asks the order route for the rest, so every address under the base gets the
/// same page.
async fn page(State(api): State<Arc<Api>>) -> impl IntoResponse {
    (page_headers(&api, HTML), PAGE_HTML)
}

/// `GET {base}/files/{name}`: one of the page's files.
async fn file(
    State(api): State<Arc<Api>>,
    name: Result<Path<String>, PathRejection>,
) -> Result<impl IntoResponse, Refusal> {
    let Ok(Path(name)) = name else {
        return Err(Refusal::NotFound);
    };
    let (_, content_type, body) = FILES
        .iter()
        .find(|(file, _, _)| *file == name)
        .ok_or(Refusal::NotFound)?;
    Ok((page_headers(&api, content_type), *body))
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

#[derive(Serialize)]
struct ReceiverAnswer {
    receiver_current: bool,
}

/// `GET /v1/checkout/{app_id}/{order_id}/receiver`: whether the order's stored receiver equals,
/// in the database at this moment, the app's payout wallet for a purchase or the receiving user's
/// linked wallet for a send. Nothing stores the answer.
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
    let (app, id) = named_order(ids)?;
    let mut tx = api.pool.begin(app).await?;
    let current: Result<Option<bool>, sqlx::Error> = sqlx::query_scalar(
        "SELECT COALESCE(o.receiver = CASE o.kind \
                 WHEN 'purchase' THEN (SELECT a.payout_wallet FROM apps a WHERE a.id = o.app_id) \
                 WHEN 'send' THEN (SELECT l.address FROM wallet_links l \
                     WHERE l.app_id = o.app_id AND l.user_id = o.receiving_user_id) \
             END, false) \
         FROM orders o WHERE o.app_id = $1 AND o.id = $2",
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
}
