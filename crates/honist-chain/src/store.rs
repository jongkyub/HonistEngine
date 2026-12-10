//! The reader's statements on the database. Every statement runs on the reader's own connection,
//! whose session [`set_session_limits`] bounds, and every write runs in a transaction from
//! [`begin_write`].

use alloy_primitives::{Address, B256, Bloom, BloomInput, U256};
use honist_checkout::{Amount, ChainId, CheckoutDeployment, Deadline, OrderId};
use honist_db::{AppId, Db};
use honist_order::OrderStatus;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::facts::BlockFacts;
use crate::payments::NewRecord;
use crate::write::{Change, HistoryEvent, Pointer};
use crate::{CLIENT_CONNECTION_CHECK_INTERVAL, LOCK_TIMEOUT};

/// Postgres's SQLSTATE for a statement that waited `lock_timeout` for a lock (lock_not_available).
const LOCK_NOT_AVAILABLE: &str = "55P03";
/// Postgres's SQLSTATE for a transaction it ended to break a deadlock (deadlock_detected).
const DEADLOCK_DETECTED: &str = "40P01";

/// The chain's highest stored block fingerprint: the reading position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tip {
    pub number: u64,
    pub hash: B256,
}

/// A checkout contract row of the chain: its id and the deployment its logs are decoded with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CheckoutRow {
    pub id: i64,
    pub deployment: CheckoutDeployment,
}

/// The contracts whose logs the reader reads: every checkout contract row of the chain, retired
/// or not, and every token row of the chain, each in id order.
#[derive(Clone, Debug)]
pub(crate) struct Contracts {
    /// Never empty.
    pub checkouts: Vec<CheckoutRow>,
    pub tokens: Vec<Address>,
    pub lowest_deployed_block: u64,
}

impl Contracts {
    /// Whether `self` and `other` hold the same rows: each checkout contract row's id, address,
    /// and signing address, and each token address, in id order. A row's `verified_at` and
    /// `retired_at` are no part of either.
    pub fn same_rows(&self, other: &Self) -> bool {
        self.checkouts == other.checkouts && self.tokens == other.tokens
    }

    /// Whether a block with `bloom` may hold a log of a checkout contract row. A bloom holds every
    /// address that logged in its block, so a false answer means the block holds no checkout
    /// contract log. Token addresses are left out, because a token logs in almost every block.
    pub fn may_hold_checkout_log(&self, bloom: &Bloom) -> bool {
        self.checkout_addresses()
            .any(|address| bloom.contains_input(BloomInput::Raw(address.as_slice())))
    }

    /// The addresses of the log request: every checkout contract row and every token row.
    pub fn log_addresses(&self) -> Vec<Address> {
        self.checkout_addresses()
            .chain(self.tokens.iter().copied())
            .collect()
    }

    fn checkout_addresses(&self) -> impl Iterator<Item = Address> {
        self.checkouts.iter().map(|row| row.deployment.contract)
    }
}

/// The chain's checkout contracts and tokens, each in id order, or `None` when the chain has no
/// checkout contract row.
pub(crate) async fn contracts(
    conn: &mut PgConnection,
    chain: ChainId,
) -> Result<Option<Contracts>, sqlx::Error> {
    let rows: Vec<(i64, Db<Address>, Db<Address>, i64)> = sqlx::query_as(
        "SELECT id, address, signer, deployed_block FROM checkout_contracts WHERE chain_id = $1 \
         ORDER BY id",
    )
    .bind(Db(chain))
    .fetch_all(&mut *conn)
    .await?;
    let Some(lowest) = rows.iter().map(|(_, _, _, block)| *block).min() else {
        return Ok(None);
    };
    let tokens: Vec<Db<Address>> =
        sqlx::query_scalar("SELECT address FROM tokens WHERE chain_id = $1 ORDER BY id")
            .bind(Db(chain))
            .fetch_all(conn)
            .await?;
    Ok(Some(Contracts {
        checkouts: rows
            .into_iter()
            .map(|(id, address, signer, _)| CheckoutRow {
                id,
                deployment: CheckoutDeployment {
                    chain_id: chain,
                    contract: address.0,
                    signer: signer.0,
                },
            })
            .collect(),
        tokens: tokens.into_iter().map(|address| address.0).collect(),
        lowest_deployed_block: from_db(lowest)?,
    }))
}

pub(crate) async fn tip(
    conn: &mut PgConnection,
    chain: ChainId,
) -> Result<Option<Tip>, sqlx::Error> {
    let row: Option<(i64, Db<B256>)> = sqlx::query_as(
        "SELECT number, hash FROM block_fingerprints WHERE chain_id = $1 \
         ORDER BY number DESC LIMIT 1",
    )
    .bind(Db(chain))
    .fetch_optional(conn)
    .await?;
    row.map(|(number, hash)| {
        Ok(Tip {
            number: from_db(number)?,
            hash: hash.0,
        })
    })
    .transpose()
}

/// The number of the chain's lowest stored block.
pub(crate) async fn lowest(
    conn: &mut PgConnection,
    chain: ChainId,
) -> Result<Option<u64>, sqlx::Error> {
    let lowest: Option<i64> =
        sqlx::query_scalar("SELECT min(number) FROM block_fingerprints WHERE chain_id = $1")
            .bind(Db(chain))
            .fetch_one(conn)
            .await?;
    lowest.map(from_db).transpose()
}

/// The stored hash of each block from `from` to `to`, `None` where no block is stored.
pub(crate) async fn hashes(
    conn: &mut PgConnection,
    chain: ChainId,
    from: u64,
    to: u64,
) -> Result<Vec<Option<B256>>, sqlx::Error> {
    let rows: Vec<(i64, Db<B256>)> = sqlx::query_as(
        "SELECT number, hash FROM block_fingerprints \
         WHERE chain_id = $1 AND number BETWEEN $2 AND $3",
    )
    .bind(Db(chain))
    .bind(to_db(from)?)
    .bind(to_db(to)?)
    .fetch_all(conn)
    .await?;
    let mut hashes = vec![None; usize::try_from(to - from + 1).map_err(decode_error)?];
    for (number, hash) in rows {
        let position = usize::try_from(from_db(number)? - from).map_err(decode_error)?;
        hashes[position] = Some(hash.0);
    }
    Ok(hashes)
}

/// Sets the session's `lock_timeout` to `LOCK_TIMEOUT` and its `client_connection_check_interval`
/// to `CLIENT_CONNECTION_CHECK_INTERVAL` for the rest of the session. From then on, a statement
/// that waits longer than `LOCK_TIMEOUT` for a lock fails, and [`is_lock_wait`] says so, and a
/// statement that runs after the reader closed the connection ends within the check interval,
/// which ends the session and frees the chain's lock.
pub(crate) async fn set_session_limits(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT set_config('lock_timeout', $1, false), \
             set_config('client_connection_check_interval', $2, false)",
    )
    .bind(format!("{}ms", LOCK_TIMEOUT.as_millis()))
    .bind(format!(
        "{}ms",
        CLIENT_CONNECTION_CHECK_INTERVAL.as_millis()
    ))
    .execute(conn)
    .await?;
    Ok(())
}

/// Begins a write transaction at READ COMMITTED, the only level at which the database accepts a
/// fingerprint change or a dropped payment record.
pub(crate) async fn begin_write(
    conn: &mut PgConnection,
) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    sqlx::Connection::begin_with(conn, "BEGIN ISOLATION LEVEL READ COMMITTED").await
}

/// A statement that waited `LOCK_TIMEOUT` for a lock, or a transaction the server ended to break a
/// deadlock: either stored nothing, and the next poll tries again.
pub(crate) fn is_lock_wait(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|e| e.code())
        .is_some_and(|code| code == LOCK_NOT_AVAILABLE || code == DEADLOCK_DETECTED)
}

/// Stores one block that both providers agree on, as the next block after the stored tip. The
/// block's payment records and the order changes they cause go into the same transaction.
pub(crate) async fn store_block(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    block: &BlockFacts,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO block_fingerprints (chain_id, number, hash, parent_hash, block_time) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(Db(chain))
    .bind(to_db(block.number)?)
    .bind(Db(block.hash))
    .bind(Db(block.parent_hash))
    .bind(Db(U256::from(block.time)))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Deletes every stored block of the chain from `from` up: the blocks a reorg replaced.
pub(crate) async fn delete_from(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    from: u64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM block_fingerprints WHERE chain_id = $1 AND number >= $2")
        .bind(Db(chain))
        .bind(to_db(from)?)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A stored payment record, as the reader applies it to its order. It is read from its own row
/// alone, so a record stays readable once the database no longer holds its block's fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecordRow {
    pub id: i64,
    pub contract_id: i64,
    pub block_number: u64,
    pub log_index: u64,
    pub transaction: B256,
    pub order_id: OrderId,
    pub payer: Address,
    pub terms_digest: B256,
    /// Whether the record's transaction holds its matching token transfer.
    pub has_transfer: bool,
}

/// The columns of a [`RecordRow`], from `payment_records r`.
const RECORD_COLUMNS: &str = "r.id, r.checkout_contract_id, r.block_number, r.log_index, \
     r.tx_hash, r.order_id, r.payer, r.terms_digest, r.transfer_log_index IS NOT NULL";

/// The join of a record with the fingerprint of its block.
const RECORD_BLOCK: &str =
    "f.chain_id = r.chain_id AND f.number = r.block_number AND f.hash = r.block_hash";

type RecordTuple = (
    i64,
    i64,
    i64,
    i64,
    Db<B256>,
    Db<OrderId>,
    Db<Address>,
    Db<B256>,
    bool,
);

/// A [`RecordTuple`] followed by the time of the record's block, null when the database no longer
/// holds the block's fingerprint.
type TimedRecordTuple = (
    i64,
    i64,
    i64,
    i64,
    Db<B256>,
    Db<OrderId>,
    Db<Address>,
    Db<B256>,
    bool,
    Option<Db<U256>>,
);

fn record_row(row: RecordTuple) -> Result<RecordRow, sqlx::Error> {
    let (id, contract_id, number, log_index, transaction, order, payer, digest, transfer) = row;
    Ok(RecordRow {
        id,
        contract_id,
        block_number: from_db(number)?,
        log_index: from_db(log_index)?,
        transaction: transaction.0,
        order_id: order.0,
        payer: payer.0,
        terms_digest: digest.0,
        has_transfer: transfer,
    })
}

/// How [`store_record`] stored a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stored {
    /// A new row.
    New(i64),
    /// A dropped row of the same block and log index, live again and not applied.
    Restored(i64),
    /// A live row of the same block and log index, left as it is.
    Live,
}

/// Stores `record` of `block` once per chain, block hash, and log index: a new row, or the
/// dropped row of the same block and log index made live and not applied again.
pub(crate) async fn store_record(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    block: &BlockFacts,
    record: &NewRecord,
) -> Result<Stored, sqlx::Error> {
    let payment = &record.payment;
    let row: Option<(i64, bool)> = sqlx::query_as(
        "INSERT INTO payment_records (chain_id, checkout_contract_id, block_number, block_hash, \
             tx_hash, log_index, order_id, payer, receiver, token, amount, deadline, \
             terms_digest, transfer_log_index) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
         ON CONFLICT (chain_id, block_hash, log_index) DO UPDATE \
             SET dropped_at = NULL, applied_at = NULL \
             WHERE payment_records.dropped_at IS NOT NULL \
         RETURNING id, old.id IS NULL",
    )
    .bind(Db(chain))
    .bind(record.contract_id)
    .bind(to_db(block.number)?)
    .bind(Db(block.hash))
    .bind(Db(record.transaction))
    .bind(to_db(record.log_index)?)
    .bind(Db(payment.order_id))
    .bind(Db(payment.payer))
    .bind(Db(payment.receiver))
    .bind(Db(payment.token))
    .bind(Db(payment.amount))
    .bind(Db(payment.deadline))
    .bind(Db(record.terms_digest))
    .bind(record.transfer.map(to_db).transpose()?)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(match row {
        Some((id, true)) => Stored::New(id),
        Some((id, false)) => Stored::Restored(id),
        None => Stored::Live,
    })
}

/// Marks every live payment record of the chain's blocks from `from` up dropped, and returns
/// them in block and log order. Runs before those blocks' fingerprints are deleted.
pub(crate) async fn drop_records(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    from: u64,
) -> Result<Vec<RecordRow>, sqlx::Error> {
    let rows: Vec<RecordTuple> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE payment_records r SET dropped_at = now() FROM block_fingerprints f \
         WHERE {RECORD_BLOCK} AND r.chain_id = $1 AND r.block_number >= $2 \
             AND r.dropped_at IS NULL \
         RETURNING {RECORD_COLUMNS}"
    )))
    .bind(Db(chain))
    .bind(to_db(from)?)
    .fetch_all(&mut **tx)
    .await?;
    let mut records = rows
        .into_iter()
        .map(record_row)
        .collect::<Result<Vec<_>, _>>()?;
    records.sort_by_key(|record| (record.block_number, record.log_index));
    Ok(records)
}

/// The stored payment record `id`.
pub(crate) async fn record(
    tx: &mut Transaction<'_, Postgres>,
    id: i64,
) -> Result<RecordRow, sqlx::Error> {
    let row: RecordTuple = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {RECORD_COLUMNS} FROM payment_records r WHERE r.id = $1"
    )))
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    record_row(row)
}

/// Whether payment record `id` is live.
pub(crate) async fn is_live(
    tx: &mut Transaction<'_, Postgres>,
    id: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT dropped_at IS NULL FROM payment_records WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
}

/// The earliest live payment record that matches `order`: it carries the order's terms and its
/// transaction holds the matching transfer.
pub(crate) async fn earliest_match(
    tx: &mut Transaction<'_, Postgres>,
    order: &OrderRow,
) -> Result<Option<RecordRow>, sqlx::Error> {
    let row: Option<RecordTuple> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {RECORD_COLUMNS} FROM payment_records r \
         WHERE r.checkout_contract_id = $1 AND r.terms_digest = $2 AND r.dropped_at IS NULL \
             AND r.transfer_log_index IS NOT NULL \
         ORDER BY r.block_number, r.log_index LIMIT 1"
    )))
    .bind(order.contract_id)
    .bind(Db(order.terms_digest))
    .fetch_optional(&mut **tx)
    .await?;
    row.map(record_row).transpose()
}

/// Where the check of every poll goes on from: the block number and log index of the last record
/// it tried.
pub(crate) type CheckPosition = (i64, i64);

/// The position before every record.
pub(crate) const CHECK_START: CheckPosition = (-1, -1);

/// At most `limit` live payment records of the chain that are not applied, after `after` in
/// block and log order, each with the time of its block, or `None` when the database no longer
/// holds the block's fingerprint.
pub(crate) async fn unapplied(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    after: CheckPosition,
    limit: i64,
) -> Result<Vec<(RecordRow, Option<u64>)>, sqlx::Error> {
    let rows: Vec<TimedRecordTuple> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {RECORD_COLUMNS}, f.block_time FROM payment_records r \
             LEFT JOIN block_fingerprints f ON {RECORD_BLOCK} \
         WHERE r.chain_id = $1 AND r.dropped_at IS NULL AND r.applied_at IS NULL \
             AND (r.block_number, r.log_index) > ($2, $3) \
         ORDER BY r.block_number, r.log_index LIMIT $4"
    )))
    .bind(Db(chain))
    .bind(after.0)
    .bind(after.1)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    rows.into_iter()
        .map(
            |(id, contract, number, index, transaction, order, payer, digest, transfer, time)| {
                let record = record_row((
                    id,
                    contract,
                    number,
                    index,
                    transaction,
                    order,
                    payer,
                    digest,
                    transfer,
                ))?;
                let time = time
                    .map(|time| u64::try_from(time.0).map_err(|e| sqlx::Error::Decode(Box::new(e))))
                    .transpose()?;
                Ok((record, time))
            },
        )
        .collect()
}

pub(crate) async fn mark_applied(
    tx: &mut Transaction<'_, Postgres>,
    record: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE payment_records SET applied_at = now() WHERE id = $1")
        .bind(record)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// An order row, as the write path reads it before it changes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrderRow {
    pub id: OrderId,
    pub app: AppId,
    /// `purchase` or `send`.
    pub kind: String,
    pub user_id: String,
    /// Set for a send.
    pub receiving_user_id: Option<String>,
    pub token_chain: ChainId,
    pub token: Address,
    pub amount: Amount,
    pub receiver: Address,
    pub deadline: Deadline,
    pub status: OrderStatus,
    pub request_id: String,
    pub sequence: i64,
    /// The checkout contract row the order was signed for.
    pub contract_id: i64,
    pub terms_digest: B256,
    pub payment_record_id: Option<i64>,
    pub payer: Option<Address>,
}

/// The order with id `id`, if the database holds one.
pub(crate) async fn order(
    tx: &mut Transaction<'_, Postgres>,
    id: OrderId,
) -> Result<Option<OrderRow>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT o.id, o.app_id, o.kind::text, o.user_id, o.receiving_user_id, t.chain_id, \
             t.address, o.amount, o.receiver, o.deadline, o.status::text, o.request_id, \
             o.sequence, o.checkout_contract_id, o.terms_digest, o.payment_record_id, o.payer \
         FROM orders o JOIN tokens t ON t.id = o.token_id \
         WHERE o.id = $1",
    )
    .bind(Db(id))
    .fetch_optional(&mut **tx)
    .await?;
    row.map(|row| order_row(&row)).transpose()
}

fn order_row(row: &PgRow) -> Result<OrderRow, sqlx::Error> {
    let status: String = row.try_get(10)?;
    Ok(OrderRow {
        id: row.try_get::<Db<OrderId>, _>(0)?.0,
        app: row.try_get::<Db<AppId>, _>(1)?.0,
        kind: row.try_get(2)?,
        user_id: row.try_get(3)?,
        receiving_user_id: row.try_get(4)?,
        token_chain: row.try_get::<Db<ChainId>, _>(5)?.0,
        token: row.try_get::<Db<Address>, _>(6)?.0,
        amount: row.try_get::<Db<Amount>, _>(7)?.0,
        receiver: row.try_get::<Db<Address>, _>(8)?.0,
        deadline: row.try_get::<Db<Deadline>, _>(9)?.0,
        status: status_from_db(&status)?,
        request_id: row.try_get(11)?,
        sequence: row.try_get(12)?,
        contract_id: row.try_get(13)?,
        terms_digest: row.try_get::<Db<B256>, _>(14)?.0,
        payment_record_id: row.try_get(15)?,
        payer: row
            .try_get::<Option<Db<Address>>, _>(16)?
            .map(|payer| payer.0),
    })
}

/// The first statement of the one write path: moves `order` to `change`'s status and payment
/// record and raises its sequence by one, only while the order still has the status and sequence
/// `order` holds. Returns the new sequence, or `None` when the update changed no row.
pub(crate) async fn update_order(
    tx: &mut Transaction<'_, Postgres>,
    order: &OrderRow,
    change: &Change,
) -> Result<Option<i64>, sqlx::Error> {
    let (record, payer) = match change.pointer {
        Pointer::Keep => (order.payment_record_id, order.payer),
        Pointer::Set { record, payer } => (Some(record), Some(payer)),
        Pointer::Clear => (None, None),
    };
    sqlx::query_scalar(
        "UPDATE orders SET status = $4::order_status, sequence = sequence + 1, \
             payment_record_id = $5, payer = $6 \
         WHERE id = $1 AND status = $2::order_status AND sequence = $3 \
         RETURNING sequence",
    )
    .bind(Db(order.id))
    .bind(status_to_db(order.status))
    .bind(order.sequence)
    .bind(status_to_db(change.status))
    .bind(record)
    .bind(payer.map(Db))
    .fetch_optional(&mut **tx)
    .await
}

/// The history row of the update that gave `order` sequence `sequence`.
pub(crate) async fn insert_history(
    tx: &mut Transaction<'_, Postgres>,
    order: &OrderRow,
    sequence: i64,
    change: &Change,
    cause: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO order_history (app_id, order_id, sequence, event, old_status, new_status, \
             payment_record_id) \
         VALUES ($1, $2, $3, $4::order_history_event, $5::order_status, $6::order_status, $7)",
    )
    .bind(Db(order.app))
    .bind(Db(order.id))
    .bind(sequence)
    .bind(change.event.as_str())
    .bind(status_to_db(order.status))
    .bind(status_to_db(change.status))
    .bind(cause)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Whether `order`'s history holds a row of `event` that payment record `record` caused.
pub(crate) async fn recorded(
    tx: &mut Transaction<'_, Postgres>,
    order: &OrderRow,
    record: i64,
    event: HistoryEvent,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM order_history \
             WHERE order_id = $1 AND payment_record_id = $2 AND event = $3::order_history_event)",
    )
    .bind(Db(order.id))
    .bind(record)
    .bind(event.as_str())
    .fetch_one(&mut **tx)
    .await
}

/// The message of kind `kind` that the history row of `order` at `sequence` calls for.
pub(crate) async fn insert_message(
    tx: &mut Transaction<'_, Postgres>,
    order: &OrderRow,
    sequence: i64,
    kind: &str,
    body: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
         VALUES ($1, $2, $3, $4, $5::message_kind, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(Db(order.app))
    .bind(Db(order.id))
    .bind(sequence)
    .bind(kind)
    .bind(body)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

impl HistoryEvent {
    /// The `order_history_event` label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StatusChange => "status_change",
            Self::RecordDropped => "record_dropped",
            Self::RecordRestored => "record_restored",
            Self::DuplicatePayment => "duplicate_payment",
            Self::PaymentHeld => "payment_held",
            Self::OrderIdUsed => "order_id_used",
            Self::Illegal => "illegal",
        }
    }
}

/// The `order_status` label.
pub(crate) const fn status_to_db(status: OrderStatus) -> &'static str {
    match status {
        OrderStatus::Waiting => "waiting",
        OrderStatus::Paid => "paid",
        OrderStatus::Finalized => "finalized",
        OrderStatus::Expired => "expired",
    }
}

fn status_from_db(label: &str) -> Result<OrderStatus, sqlx::Error> {
    [
        OrderStatus::Waiting,
        OrderStatus::Paid,
        OrderStatus::Finalized,
        OrderStatus::Expired,
    ]
    .into_iter()
    .find(|status| status_to_db(*status) == label)
    .ok_or_else(|| sqlx::Error::Decode(format!("order status {label:?}").into()))
}

/// Block numbers are `bigint` in the database.
fn to_db(number: u64) -> Result<i64, sqlx::Error> {
    i64::try_from(number).map_err(|e| sqlx::Error::Encode(Box::new(e)))
}

fn from_db(number: i64) -> Result<u64, sqlx::Error> {
    u64::try_from(number).map_err(decode_error)
}

fn decode_error(error: std::num::TryFromIntError) -> sqlx::Error {
    sqlx::Error::Decode(Box::new(error))
}
