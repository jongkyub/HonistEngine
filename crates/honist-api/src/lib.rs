//! The HTTP API for app servers (`docs/requirements.md`, items 1, 2, 4, 7, 8, and 11): API keys,
//! order creation with a request id for purchases and for sends, order lookup, a user's orders,
//! and the link pages, on which a user's wallet proves itself to become the wallet a send to that
//! user pays (`link_page`). Beside it, the payout pages, on which a wallet proves itself to become
//! an app's payout wallet, with the operator's functions that open them (`payout_page`,
//! `wallet_proof`).
//!
//! `router` builds the routes from their state. Reading settings and binding a port belong to the
//! engine's binary. Every request but a payout page's runs as `honist_http` in transactions begun
//! for one app: the app its API key names, or the app a link page request names. So the database
//! shows it that app's rows only (`docs/adr/0002-row-level-security-on-http-path-only.md`).
//!
//! An order's signature leaves the engine only in a reply sent after the transaction that stored
//! the order has committed, and every order reply is read back from the stored row.

mod checkout_page;
mod key;
pub mod link_page;
mod origin;
pub mod payout_page;
mod public;
mod refusal;
mod request;
mod store;
mod transaction;
pub mod wallet_proof;

use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{Address, B256, hex};
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use honist_checkout::{
    ChainId, Deadline, OrderId, OrderSigner, OrderTerms, SignOrderError, WalletAddress,
};
use honist_db::{AppId, HttpPool, WorkerPool};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

pub use checkout_page::{
    BASE_ACCOUNT_SHA256, DEFAULT_PAY_CUTOFF, PageNode, PageNodeError, ProjectId,
    WALLETCONNECT_SHA256, WalletConnect, pinned_file, pinned_walletconnect_file,
};
pub use key::{ApiKey, ApiKeyHash, RandomSourceError, new_api_key};
pub use origin::{OriginError, PublicOrigin};
pub use public::{MAX_PUBLIC_REQUESTS, PUBLIC_RETRY_AFTER};

use checkout_page::ReceiverChecks;
use key::authenticate;
use payout_page::PageLifetime;
use public::PublicRequests;
use refusal::{Refusal, internal};
use request::{OrderKind, OrderRequest, RequestId, UserId};
use store::{NewOrder, StoredOrder};
use transaction::roll_back;
use wallet_proof::Providers;

/// The most orders one page of a user's orders holds.
pub const ORDERS_PAGE_SIZE: u16 = 50;

/// What the routes need.
pub struct ApiState {
    pub pool: HttpPool,
    /// The key of the checkout contract in use. An order is created only when this signer's
    /// deployment is that contract's row: chain, address, and signer all equal. The checkout
    /// page's receiver route signs with this key for each order's own contract.
    pub signer: OrderSigner,
    /// A new order's deadline is the newest stored block's time plus this, in whole seconds.
    pub order_lifetime: Duration,
    /// The checkout page's address. An order's link is this, then the app id, then the order id.
    pub checkout_page_base: String,
    /// The payout pages' connections. No other route uses them. The engine gives them the HTTP
    /// role's lock and statement time-outs, apart from the connections of the chain reader and of
    /// message delivery.
    pub worker: WorkerPool,
    /// Where the engine's payout pages and link pages are served, which the message a wallet
    /// signs names.
    pub public_origin: PublicOrigin,
    /// The node providers a wallet proof reads the chain through.
    pub providers: Providers,
    /// How long a link page waits for its proof (`LINK_PAGE_TTL`), in whole seconds from the
    /// database's clock. `link_page::DEFAULT_LINK_PAGE_LIFETIME` unless the deployment sets one.
    pub link_page_lifetime: PageLifetime,
    /// How long before an order's deadline the checkout page stops offering payment
    /// (`PAY_CUTOFF_SECONDS`, `DEFAULT_PAY_CUTOFF`), in whole seconds.
    pub pay_cutoff: Duration,
    /// The node the checkout page reads the chain through from the user's browser.
    pub page_node: PageNode,
    /// WalletConnect on the checkout page and the link page, when the operator turned it on.
    pub walletconnect: Option<WalletConnect>,
}

struct Api {
    pool: HttpPool,
    signer: OrderSigner,
    order_lifetime_seconds: u64,
    checkout_page_base: String,
    worker: WorkerPool,
    public_origin: PublicOrigin,
    providers: Providers,
    link_page_lifetime: PageLifetime,
    pay_cutoff_seconds: u64,
    page_node: PageNode,
    walletconnect: Option<WalletConnect>,
    /// The places of the public routes' requests.
    public: PublicRequests,
    /// The receiver checks the checkout page's receiver route signed last.
    receiver_checks: ReceiverChecks,
}

pub fn router(state: ApiState) -> Router {
    let api = Api {
        pool: state.pool,
        signer: state.signer,
        order_lifetime_seconds: state.order_lifetime.as_secs(),
        checkout_page_base: state.checkout_page_base.trim_end_matches('/').to_owned(),
        worker: state.worker,
        public_origin: state.public_origin,
        providers: state.providers,
        link_page_lifetime: state.link_page_lifetime,
        pay_cutoff_seconds: state.pay_cutoff.as_secs(),
        page_node: state.page_node,
        walletconnect: state.walletconnect,
        public: PublicRequests::new(),
        receiver_checks: ReceiverChecks::new(),
    };
    Router::new()
        .route("/v1/orders", post(create_order))
        .route("/v1/orders/{order_id}", get(get_order))
        .route("/v1/users/{user_id}/orders", get(list_user_orders))
        .merge(link_page::routes())
        .merge(payout_page::routes())
        .merge(checkout_page::routes(&api.checkout_page_base))
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(not_found)
        .with_state(Arc::new(api))
}

async fn not_found() -> Refusal {
    Refusal::NotFound
}

async fn method_not_allowed() -> Refusal {
    Refusal::MethodNotAllowed
}

/// A chain and an address on it.
#[derive(Serialize)]
struct OnChain {
    chain_id: u64,
    address: String,
}

/// The one order shape of every reply. Addresses are checksummed hex, and the amount is a string
/// of decimal digits, never a JSON number.
#[derive(Serialize)]
struct OrderReply {
    id: Uuid,
    kind: String,
    /// The paying user.
    user_id: String,
    /// A send's receiving user. A purchase's reply has no such field.
    #[serde(skip_serializing_if = "Option::is_none")]
    receiving_user_id: Option<String>,
    token: OnChain,
    amount: String,
    receiver: String,
    /// Unix seconds.
    deadline: u64,
    status: String,
    request_id: String,
    checkout_contract: OnChain,
    signature: String,
    checkout_url: String,
    payer: Option<String>,
    /// Unix seconds.
    created_at: i64,
}

fn checksummed(address: Address) -> String {
    address.to_checksum(None)
}

fn on_chain(chain_id: ChainId, address: Address) -> OnChain {
    OnChain {
        chain_id: chain_id.get(),
        address: checksummed(address),
    }
}

impl OrderReply {
    fn new(api: &Api, app: AppId, order: StoredOrder) -> Self {
        let id = order.id.as_uuid();
        Self {
            id,
            kind: order.kind,
            user_id: order.user_id,
            receiving_user_id: order.receiving_user_id,
            token: on_chain(order.token_chain_id, order.token),
            amount: order.amount.get().to_string(),
            receiver: checksummed(order.receiver),
            deadline: order.deadline.unix_seconds(),
            status: order.status,
            request_id: order.request_id,
            checkout_contract: on_chain(order.contract_chain_id, order.contract),
            signature: hex::encode_prefixed(&order.signature),
            checkout_url: format!("{}/{}/{id}", api.checkout_page_base, app.as_uuid()),
            payer: order.payer.map(checksummed),
            created_at: order.created_at,
        }
    }
}

/// `POST /v1/orders`: creates a purchase order or a send order, or returns the one this request id
/// created.
///
/// The API key is checked before the body is read, so a caller without a key cannot make the
/// server buffer a body, and the body is read with no transaction open, so a slow body holds no
/// database connection. Once the body has arrived, the key is checked again in the transaction
/// the reads then run in, so the key is valid when the order's terms are read: the check and the
/// reads run back to back on one connection, with no wait for the body or for a connection
/// between them. A key replaced after that point, while the signer is called, is not checked a
/// third time. The reads' transaction ends before the signer is called. A new order is signed
/// only when the reads find the newest stored block of the token's chain at most
/// `MAX_NEWEST_BLOCK_AGE` old by the database's clock, and its row is committed only when a second
/// read in the insert's transaction, after the row's insert, finds that chain's newest stored
/// block at most that old too; otherwise the request is refused with no row stored. A request
/// whose order is already stored, by this request or by another one with its request id, gets
/// that order at any age.
///
/// A purchase pays the app's payout wallet and a send pays the receiving user's wallet link, each
/// read in the reads' transaction with no lock. The insert runs in a second, short transaction
/// begun after the signer is called, so no transaction stays open while a cloud key service
/// signs. The database checks the insert itself: it locks the checkout contract row and, for a
/// purchase, the app row or, for a send, the receiving user's wallet link row until that
/// transaction ends. So a retire, or a payout wallet change or a relink to another address,
/// committed after the reads makes the insert fail, with no order stored and no signature sent,
/// and one that starts after the insert waits for that short transaction alone. The app server
/// sends the refused request again with the same request id and gets an order for the new
/// receiver.
async fn create_order(
    State(api): State<Arc<Api>>,
    request: Request,
) -> Result<(StatusCode, Json<OrderReply>), Refusal> {
    let (head, body) = request.into_parts();
    let (app, key_check) = authenticate(&api.pool, &head.headers).await?;
    key_check.rollback().await?;
    let request_id = RequestId::from_headers(&head.headers)?;
    let order = OrderRequest::read(body).await?;
    let request_hash = order.request_hash();

    let (_, mut reads) = authenticate(&api.pool, &head.headers).await?;
    let read = read_terms(&mut reads, app, &request_id, &order).await;
    let Terms {
        token,
        contract,
        receiver,
        block,
    } = match roll_back(reads, read).await? {
        Read::Stored(stored) => return created(&api, app, stored, request_hash),
        Read::New(terms) => terms,
    };

    if *api.signer.deployment() != contract.deployment {
        tracing::error!(
            signer = ?api.signer.deployment(),
            in_use = ?contract.deployment,
            "the order signer is not for the checkout contract in use"
        );
        return Err(Refusal::SignerNotForContract);
    }
    let deadline = u64::try_from(block.time)
        .ok()
        .and_then(|time| time.checked_add(api.order_lifetime_seconds))
        .map(Deadline::from_unix_seconds)
        .ok_or_else(|| internal("deadline above 2^64 - 1", &block.time))?;
    let terms = OrderTerms {
        order_id: OrderId::new_v7(),
        token: token.address,
        amount: order.amount,
        receiver,
        deadline,
    };
    let signed = api.signer.sign_order(terms).await.map_err(sign_refusal)?;

    let mut insert = api.pool.begin(app).await?;
    let new_order = NewOrder {
        app,
        kind: &order.kind,
        user_id: &order.user_id,
        token_id: token.id,
        contract_id: contract.id,
        signed: &signed,
        request_id: &request_id,
        request_hash,
        created_block: block.number,
    };
    let stored = match insert_and_read_back(&mut insert, &new_order, order.chain_id).await {
        Ok(stored) => stored,
        Err(refusal) => return roll_back(insert, Err(refusal)).await,
    };
    insert
        .commit()
        .await
        .map_err(|error| insert_refusal(&order.kind, error))?;
    created(&api, app, stored, request_hash)
}

/// The oldest the newest stored block of the token's chain may be, by the database's clock, when
/// an order is signed and when it is stored. Each poll of the chain reader (`honist_chain`) stores
/// every block after its stored tip up to the head both providers agree on, at most
/// `MAX_BLOCKS_PER_POLL` (100), and after a poll that reached that head the reader waits
/// `POLL_INTERVAL`, one second, before the next. Base makes five blocks a second, so a poll stores
/// about five, and the newest stored block trails that head by about that second and one poll.
/// One restart of the reader after a database statement's time-out takes up to about 18 seconds:
/// the 10-second statement time-out, the 5-second pause before the restart, and one poll with its
/// 2-second provider limit and its write (an estimate, not a measurement). So one such restart
/// refuses no order, and once the reader has stopped for good, order creation refuses every new
/// order from this long after the reader's last block.
const MAX_NEWEST_BLOCK_AGE: Duration = Duration::from_secs(30);

/// What the reads' transaction found for a request.
enum Read {
    /// The order this request id already holds.
    Stored(StoredOrder),
    /// The terms of a new order.
    New(Terms),
}

struct Terms {
    token: store::Token,
    contract: store::ContractInUse,
    receiver: WalletAddress,
    block: store::Block,
}

/// The order `request_id` already holds, or the terms of a new order for `order`: the token, the
/// checkout contract in use, the receiver, and the newest stored block of the token's chain, which
/// is at most `MAX_NEWEST_BLOCK_AGE` old.
async fn read_terms(
    reads: &mut PgConnection,
    app: AppId,
    request_id: &RequestId,
    order: &OrderRequest,
) -> Result<Read, Refusal> {
    if let Some(stored) = store::order_by_request_id(reads, app, request_id).await? {
        return Ok(Read::Stored(stored));
    }
    let token = store::accepted_token(reads, order.chain_id, order.token)
        .await?
        .ok_or(Refusal::TokenNotAccepted)?;
    let contract = store::contract_in_use(reads, order.chain_id)
        .await?
        .ok_or(Refusal::NoCheckoutContract)?;
    let receiver = match &order.kind {
        OrderKind::Purchase => store::payout_wallet(reads, app).await?,
        OrderKind::Send { receiving_user_id } => store::wallet_link(reads, app, receiving_user_id)
            .await?
            .ok_or(Refusal::NoWalletLink)?,
    };
    let block = store::newest_block(reads, order.chain_id)
        .await?
        .ok_or(Refusal::NoBlock)?;
    if block.age > MAX_NEWEST_BLOCK_AGE {
        return Err(Refusal::ChainReaderBehind);
    }
    Ok(Read::New(Terms {
        token,
        contract,
        receiver,
        block,
    }))
}

/// Inserts `order` and reads back the order its request id holds: the one this request inserted,
/// or, when no row was inserted, the one another request with the same request id stored first.
/// The insert waited for that request to end. When the order read back is the one this request
/// inserted, the function reads the newest stored block of `chain_id` once more, after the insert
/// and its lock waits, and refuses the order when that block is older than `MAX_NEWEST_BLOCK_AGE`
/// by the database's clock; the caller then rolls the row back.
async fn insert_and_read_back(
    insert: &mut PgConnection,
    order: &NewOrder<'_>,
    chain_id: ChainId,
) -> Result<StoredOrder, Refusal> {
    store::insert_order(insert, order)
        .await
        .map_err(|error| insert_refusal(order.kind, error))?;
    let stored = store::order_by_request_id(insert, order.app, order.request_id)
        .await?
        .ok_or_else(|| internal("no order after the insert", &order.request_id.as_str()))?;
    if stored.id == order.signed.terms().order_id {
        let newest = store::newest_block(insert, chain_id)
            .await?
            .ok_or(Refusal::NoBlock)?;
        if newest.age > MAX_NEWEST_BLOCK_AGE {
            return Err(Refusal::ChainReaderBehind);
        }
    }
    Ok(stored)
}

/// The reply for the order a request id created: refused when that order came from another
/// request.
fn created(
    api: &Api,
    app: AppId,
    stored: StoredOrder,
    request_hash: B256,
) -> Result<(StatusCode, Json<OrderReply>), Refusal> {
    if stored.request_hash != request_hash {
        return Err(Refusal::RequestIdReused);
    }
    Ok((StatusCode::CREATED, Json(OrderReply::new(api, app, stored))))
}

fn sign_refusal(error: SignOrderError) -> Refusal {
    match error {
        SignOrderError::ReceiverIsCheckout(_) | SignOrderError::ReceiverIsToken(_) => {
            Refusal::ReceiverRefused
        }
        SignOrderError::Sign(error) => {
            tracing::error!(%error, "the order signer gave no signature");
            Refusal::SignerFailed
        }
    }
}

/// The database's refusal of a new order of `kind`, by the rule it names. A receiver that is no
/// longer the current one is the payout wallet's change for a purchase and the receiving user's
/// relink for a send. Two orders with one terms digest (`orders_one_per_terms_digest`) cannot
/// come from a fresh order id, so that is a fault.
fn insert_refusal(kind: &OrderKind, error: sqlx::Error) -> Refusal {
    let rule = error.as_database_error().and_then(|e| e.constraint());
    match rule {
        Some("orders_receiver_is_wallet") => Refusal::ReceiverRefused,
        Some("orders_current_receiver") => match kind {
            OrderKind::Purchase => Refusal::PayoutWalletChanged,
            OrderKind::Send { .. } => Refusal::WalletLinkChanged,
        },
        Some("orders_contract_in_use") => Refusal::NoCheckoutContract,
        _ => internal("the order was not stored", &error),
    }
}

/// `GET /v1/orders/{order_id}`: one order of the calling app. Another app's order and an id no
/// order has get the same reply.
async fn get_order(
    State(api): State<Arc<Api>>,
    headers: HeaderMap,
    order_id: Result<Path<String>, PathRejection>,
) -> Result<Json<OrderReply>, Refusal> {
    let (app, mut tx) = authenticate(&api.pool, &headers).await?;
    let id = order_id
        .ok()
        .and_then(|Path(id)| Uuid::try_parse(&id).ok())
        .map(OrderId::from_uuid);
    let found = match id {
        Some(id) => store::order_by_id(&mut tx, app, id)
            .await
            .map_err(Refusal::from),
        None => Ok(None),
    };
    let order = roll_back(tx, found).await?.ok_or(Refusal::OrderNotFound)?;
    Ok(Json(OrderReply::new(&api, app, order)))
}

#[derive(Deserialize)]
struct PageQuery {
    before: Option<String>,
}

#[derive(Serialize)]
struct OrderPage {
    orders: Vec<OrderReply>,
    /// The `before` that gives the next page, or null on the last page.
    next_before: Option<Uuid>,
}

/// `GET /v1/users/{user_id}/orders[?before={order_id}]`: the user's orders in the calling app,
/// newest first, at most `ORDERS_PAGE_SIZE` per page.
async fn list_user_orders(
    State(api): State<Arc<Api>>,
    headers: HeaderMap,
    user_id: Result<Path<String>, PathRejection>,
    page: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<OrderPage>, Refusal> {
    let (app, mut tx) = authenticate(&api.pool, &headers).await?;
    let read = user_orders_page(&mut tx, app, user_id, page).await;
    let mut orders = roll_back(tx, read).await?;
    let page_size = usize::from(ORDERS_PAGE_SIZE);
    let next_before = if orders.len() > page_size {
        orders.truncate(page_size);
        orders.last().map(|order| order.id.as_uuid())
    } else {
        None
    };
    Ok(Json(OrderPage {
        orders: orders
            .into_iter()
            .map(|order| OrderReply::new(&api, app, order))
            .collect(),
        next_before,
    }))
}

/// The orders of the user of the path on the page `page` asks for.
async fn user_orders_page(
    conn: &mut PgConnection,
    app: AppId,
    user_id: Result<Path<String>, PathRejection>,
    page: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Vec<StoredOrder>, Refusal> {
    let Ok(Path(user_id)) = user_id else {
        return Err(Refusal::InvalidUserId);
    };
    let user_id = UserId::parse(user_id)?;
    let Ok(Query(page)) = page else {
        return Err(Refusal::InvalidCursor);
    };
    let before = page
        .before
        .map(|id| Uuid::try_parse(&id).map(OrderId::from_uuid))
        .transpose()
        .map_err(|_| Refusal::InvalidCursor)?;
    // One more than a page, to know whether another page follows.
    let limit = i64::from(ORDERS_PAGE_SIZE) + 1;
    Ok(store::user_orders(conn, app, &user_id, before, limit).await?)
}
