//! The API's SQL. Every statement runs in a transaction `HttpPool::begin` began for the calling
//! app, so row-level security shows it that app's rows only, and every app-owned query names the
//! app as well.

use std::time::Duration;

use alloy_primitives::{Address, B256, U256};
use honist_checkout::{
    Amount, ChainId, CheckoutDeployment, Deadline, OrderId, SignedOrder, TokenAddress,
    WalletAddress,
};
use honist_db::{AppId, Db};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};

use crate::request::{OrderKind, RequestId, UserId};

/// An order as stored, with its token's and checkout contract's chain and address.
#[derive(Debug)]
pub struct StoredOrder {
    pub id: OrderId,
    pub kind: String,
    pub user_id: String,
    /// A send's receiving user. A purchase has none.
    pub receiving_user_id: Option<String>,
    pub token_chain_id: ChainId,
    pub token: Address,
    pub amount: Amount,
    pub receiver: Address,
    pub deadline: Deadline,
    pub status: String,
    pub request_id: String,
    pub request_hash: B256,
    pub contract_chain_id: ChainId,
    pub contract: Address,
    pub signature: Vec<u8>,
    pub payer: Option<Address>,
    /// Unix seconds.
    pub created_at: i64,
}

/// The order columns every order query reads, followed by its own condition.
macro_rules! select_orders {
    ($condition:literal) => {
        concat!(
            "SELECT o.id, o.kind::text AS kind, o.user_id, o.receiving_user_id, \
                 t.chain_id AS token_chain_id, \
                 t.address AS token, o.amount, o.receiver, o.deadline, o.status::text AS status, \
                 o.request_id, o.request_hash, c.chain_id AS contract_chain_id, \
                 c.address AS contract, o.signature, o.payer, \
                 floor(extract(epoch FROM o.created_at))::bigint AS created_at \
             FROM orders o \
             JOIN tokens t ON t.id = o.token_id \
             JOIN checkout_contracts c ON c.id = o.checkout_contract_id \
             WHERE o.app_id = $1 AND ",
            $condition
        )
    };
}

fn stored_order(row: &PgRow) -> Result<StoredOrder, sqlx::Error> {
    Ok(StoredOrder {
        id: row.try_get::<Db<OrderId>, _>("id")?.0,
        kind: row.try_get("kind")?,
        user_id: row.try_get("user_id")?,
        receiving_user_id: row.try_get("receiving_user_id")?,
        token_chain_id: row.try_get::<Db<ChainId>, _>("token_chain_id")?.0,
        token: row.try_get::<Db<Address>, _>("token")?.0,
        amount: row.try_get::<Db<Amount>, _>("amount")?.0,
        receiver: row.try_get::<Db<Address>, _>("receiver")?.0,
        deadline: row.try_get::<Db<Deadline>, _>("deadline")?.0,
        status: row.try_get("status")?,
        request_id: row.try_get("request_id")?,
        request_hash: row.try_get::<Db<B256>, _>("request_hash")?.0,
        contract_chain_id: row.try_get::<Db<ChainId>, _>("contract_chain_id")?.0,
        contract: row.try_get::<Db<Address>, _>("contract")?.0,
        signature: row.try_get("signature")?,
        payer: row
            .try_get::<Option<Db<Address>>, _>("payer")?
            .map(|payer| payer.0),
        created_at: row.try_get("created_at")?,
    })
}

pub async fn order_by_request_id(
    conn: &mut PgConnection,
    app: AppId,
    request_id: &RequestId,
) -> Result<Option<StoredOrder>, sqlx::Error> {
    sqlx::query(select_orders!("o.request_id = $2"))
        .bind(Db(app))
        .bind(request_id.as_str())
        .fetch_optional(conn)
        .await?
        .as_ref()
        .map(stored_order)
        .transpose()
}

pub async fn order_by_id(
    conn: &mut PgConnection,
    app: AppId,
    id: OrderId,
) -> Result<Option<StoredOrder>, sqlx::Error> {
    sqlx::query(select_orders!("o.id = $2"))
        .bind(Db(app))
        .bind(Db(id))
        .fetch_optional(conn)
        .await?
        .as_ref()
        .map(stored_order)
        .transpose()
}

/// Up to `limit` of the user's orders, newest first, each older than `before` when it is set.
/// Order ids are UUID version 7, so ordering by id orders by creation time.
pub async fn user_orders(
    conn: &mut PgConnection,
    app: AppId,
    user_id: &UserId,
    before: Option<OrderId>,
    limit: i64,
) -> Result<Vec<StoredOrder>, sqlx::Error> {
    sqlx::query(select_orders!(
        "o.user_id = $2 AND ($3::uuid IS NULL OR o.id < $3) ORDER BY o.id DESC LIMIT $4"
    ))
    .bind(Db(app))
    .bind(user_id.as_str())
    .bind(before.map(Db))
    .bind(limit)
    .fetch_all(conn)
    .await?
    .iter()
    .map(stored_order)
    .collect()
}

pub struct Token {
    pub id: i64,
    pub address: TokenAddress,
}

/// The accepted token at `address` on `chain_id`, if the `tokens` table lists it.
pub async fn accepted_token(
    conn: &mut PgConnection,
    chain_id: ChainId,
    address: Address,
) -> Result<Option<Token>, sqlx::Error> {
    // A chain id above the largest bigint names no stored token.
    if i64::try_from(chain_id.get()).is_err() {
        return Ok(None);
    }
    let row: Option<(i64, Db<TokenAddress>)> =
        sqlx::query_as("SELECT id, address FROM tokens WHERE chain_id = $1 AND address = $2")
            .bind(Db(chain_id))
            .bind(Db(address))
            .fetch_optional(conn)
            .await?;
    Ok(row.map(|(id, address)| Token {
        id,
        address: address.0,
    }))
}

pub struct ContractInUse {
    pub id: i64,
    pub deployment: CheckoutDeployment,
}

/// A `checkout_contracts` row's id, chain, address, and signer.
type ContractRow = (i64, Db<ChainId>, Db<Address>, Db<Address>);

/// The checkout contract in use on `chain_id`: verified and not retired. The database allows at
/// most one per chain.
pub async fn contract_in_use(
    conn: &mut PgConnection,
    chain_id: ChainId,
) -> Result<Option<ContractInUse>, sqlx::Error> {
    let row: Option<ContractRow> = sqlx::query_as(
        "SELECT id, chain_id, address, signer FROM checkout_contracts \
         WHERE chain_id = $1 AND verified_at IS NOT NULL AND retired_at IS NULL",
    )
    .bind(Db(chain_id))
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(id, chain_id, contract, signer)| ContractInUse {
        id,
        deployment: CheckoutDeployment {
            chain_id: chain_id.0,
            contract: contract.0,
            signer: signer.0,
        },
    }))
}

pub async fn payout_wallet(
    conn: &mut PgConnection,
    app: AppId,
) -> Result<WalletAddress, sqlx::Error> {
    let payout: Db<WalletAddress> =
        sqlx::query_scalar("SELECT payout_wallet FROM apps WHERE id = $1")
            .bind(Db(app))
            .fetch_one(conn)
            .await?;
    Ok(payout.0)
}

/// The wallet `user_id` linked in `app`, read with no lock. The database checks a send's receiver
/// against the link again when the order is inserted.
pub async fn wallet_link(
    conn: &mut PgConnection,
    app: AppId,
    user_id: &UserId,
) -> Result<Option<WalletAddress>, sqlx::Error> {
    let link: Option<Db<WalletAddress>> =
        sqlx::query_scalar("SELECT address FROM wallet_links WHERE app_id = $1 AND user_id = $2")
            .bind(Db(app))
            .bind(user_id.as_str())
            .fetch_optional(conn)
            .await?;
    Ok(link.map(|address| address.0))
}

/// The newest stored block of a chain: the engine's reading position.
pub struct Block {
    pub number: i64,
    /// Unix seconds.
    pub time: U256,
    /// How long before the database's clock the block's time lies, with the clock read as this
    /// statement runs (`clock_timestamp()`), after any lock wait, and not at its transaction's
    /// start (`now()`). A block time ahead of the database's clock counts as no time at all.
    pub age: Duration,
}

pub async fn newest_block(
    conn: &mut PgConnection,
    chain_id: ChainId,
) -> Result<Option<Block>, sqlx::Error> {
    let row: Option<(i64, Db<U256>, f64)> = sqlx::query_as(
        "SELECT number, block_time, \
             greatest(extract(epoch FROM clock_timestamp()) - block_time, 0)::float8 \
         FROM block_fingerprints WHERE chain_id = $1 \
         ORDER BY number DESC LIMIT 1",
    )
    .bind(Db(chain_id))
    .fetch_optional(conn)
    .await?;
    row.map(|(number, time, age)| {
        Ok(Block {
            number,
            time: time.0,
            age: Duration::try_from_secs_f64(age)
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
        })
    })
    .transpose()
}

pub struct NewOrder<'a> {
    pub app: AppId,
    pub kind: &'a OrderKind,
    pub user_id: &'a UserId,
    pub token_id: i64,
    pub contract_id: i64,
    pub signed: &'a SignedOrder,
    pub request_id: &'a RequestId,
    pub request_hash: B256,
    pub created_block: i64,
}

/// Inserts the order unless the app already has one with this request id. The terms and the
/// signature come from `signed`, so the row holds exactly what was signed.
///
/// The reply that carries the signature goes out once the commit returns, so the transaction makes
/// its commit wait for the disk, whatever `synchronous_commit` the server or the role sets.
pub async fn insert_order(
    conn: &mut PgConnection,
    order: &NewOrder<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query("SET LOCAL synchronous_commit = on")
        .execute(&mut *conn)
        .await?;
    let terms = order.signed.terms();
    sqlx::query(
        "INSERT INTO orders (id, app_id, kind, receiving_user_id, user_id, receiver, token_id, \
             amount, deadline, checkout_contract_id, terms_digest, signature, request_id, \
             request_hash, created_block) \
         VALUES ($1, $2, $3::order_kind, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
         ON CONFLICT (app_id, request_id) DO NOTHING",
    )
    .bind(Db(terms.order_id))
    .bind(Db(order.app))
    .bind(order.kind.label())
    .bind(order.kind.receiving_user_id().map(UserId::as_str))
    .bind(order.user_id.as_str())
    .bind(Db(terms.receiver))
    .bind(order.token_id)
    .bind(Db(terms.amount))
    .bind(Db(terms.deadline))
    .bind(order.contract_id)
    .bind(Db(order.signed.terms_digest()))
    .bind(order.signed.signature().as_slice())
    .bind(order.request_id.as_str())
    .bind(Db(order.request_hash))
    .bind(order.created_block)
    .execute(conn)
    .await?;
    Ok(())
}
