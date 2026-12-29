//! The reader's statements on the database. Every statement runs on the reader's own connection,
//! whose session [`set_session_limits`] bounds, and every write runs in a transaction from
//! [`begin_write`].

use alloy_primitives::{Address, B256, Bloom, BloomInput, U256};
use honist_checkout::{Amount, ChainId, CheckoutDeployment, Deadline, ORDER_PAID_TOPIC0, OrderId};
use honist_db::{AppId, Db};
use honist_order::OrderStatus;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::facts::BlockFacts;
use crate::payments::NewRecord;
use crate::write::{Cause, Change, HistoryEvent, Pointer};
use crate::{CLIENT_CONNECTION_CHECK_INTERVAL, LOCK_TIMEOUT};

/// Postgres's SQLSTATE for a statement that waited `lock_timeout` for a lock (lock_not_available).
const LOCK_NOT_AVAILABLE: &str = "55P03";
/// Postgres's SQLSTATE for a transaction it ended to break a deadlock (deadlock_detected).
const DEADLOCK_DETECTED: &str = "40P01";
/// The SQLSTATE a write transaction raises when its session does not hold the chain's lock. Its
/// class, `RL`, is one no SQL standard and no Postgres error uses.
const READER_LOCK_NOT_HELD: &str = "RL001";

/// The chain's highest stored block fingerprint: the reading position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tip {
    pub number: u64,
    pub hash: B256,
}

/// A checkout contract row of the chain: its id, the deployment its logs are decoded with, and its
/// `deployed_block`, the block its contract was deployed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CheckoutRow {
    pub id: i64,
    pub deployment: CheckoutDeployment,
    pub deployed_block: u64,
}

/// The contracts whose logs the reader reads: every checkout contract row of the chain, retired
/// or not, and every token row of the chain, each in id order.
#[derive(Clone, Debug)]
pub(crate) struct Contracts {
    /// Never empty.
    pub checkouts: Vec<CheckoutRow>,
    pub tokens: Vec<Address>,
    pub lowest_deployed_block: u64,
    /// The ids of the checkout contract rows not marked retired when the poll read the rows.
    pub unretired: Vec<i64>,
}

impl Contracts {
    /// Whether `self` and `other` hold the same rows: each checkout contract row's id, address,
    /// signing address, and deployed block, and each token address, in id order. A row's
    /// `verified_at` and `retired_at` are no part of either.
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

    /// Whether `block`'s logs hold an `OrderPaid` log of a checkout contract row.
    pub fn holds_payment_log(&self, block: &BlockFacts) -> bool {
        block.logs.iter().any(|log| {
            log.topics.first() == Some(&ORDER_PAID_TOPIC0)
                && self
                    .checkout_addresses()
                    .any(|address| address == log.address)
        })
    }

    /// Whether `block`'s bloom may hold a checkout contract row's address and the `OrderPaid`
    /// topic while its logs hold no `OrderPaid` log of a checkout contract row: a log answer that
    /// may lack a payment the block holds.
    pub fn lacks_payment_log(&self, block: &BlockFacts) -> bool {
        self.may_hold_checkout_log(&block.logs_bloom)
            && block
                .logs_bloom
                .contains_input(BloomInput::Raw(ORDER_PAID_TOPIC0.as_slice()))
            && !self.holds_payment_log(block)
    }

    /// The checkout contract rows whose `retired()` the steps at the `safe` level read at the
    /// usable safe block `safe`: the rows not marked retired when the poll read the rows, of those
    /// only the rows with a `deployed_block` at or below `safe`. The contract of a row deployed
    /// above `safe` has no code at `safe` to answer with.
    pub fn rows_asked_at(&self, safe: u64) -> Vec<CheckoutRow> {
        self.checkouts
            .iter()
            .filter(|row| self.unretired.contains(&row.id) && row.deployed_block <= safe)
            .copied()
            .collect()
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

/// One checkout contract row as [`contracts`] reads it: its id, address, signer, deployed block,
/// and whether it is not marked retired.
type ContractRow = (i64, Db<Address>, Db<Address>, i64, bool);

/// The chain's checkout contracts and tokens, each in id order, or `None` when the chain has no
/// checkout contract row.
pub(crate) async fn contracts(
    conn: &mut PgConnection,
    chain: ChainId,
) -> Result<Option<Contracts>, sqlx::Error> {
    let rows: Vec<ContractRow> = sqlx::query_as(
        "SELECT id, address, signer, deployed_block, retired_at IS NULL \
         FROM checkout_contracts WHERE chain_id = $1 \
         ORDER BY id",
    )
    .bind(Db(chain))
    .fetch_all(&mut *conn)
    .await?;
    let Some(lowest) = rows.iter().map(|(_, _, _, block, _)| *block).min() else {
        return Ok(None);
    };
    let unretired = rows
        .iter()
        .filter(|(_, _, _, _, unretired)| *unretired)
        .map(|(id, _, _, _, _)| *id)
        .collect();
    let tokens: Vec<Db<Address>> =
        sqlx::query_scalar("SELECT address FROM tokens WHERE chain_id = $1 ORDER BY id")
            .bind(Db(chain))
            .fetch_all(conn)
            .await?;
    Ok(Some(Contracts {
        checkouts: rows
            .into_iter()
            .map(|(id, address, signer, deployed_block, _)| {
                Ok(CheckoutRow {
                    id,
                    deployment: CheckoutDeployment {
                        chain_id: chain,
                        contract: address.0,
                        signer: signer.0,
                    },
                    deployed_block: from_db(deployed_block)?,
                })
            })
            .collect::<Result<_, sqlx::Error>>()?,
        tokens: tokens.into_iter().map(|address| address.0).collect(),
        lowest_deployed_block: from_db(lowest)?,
        unretired,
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

/// A stored block the steps at the `safe` level act at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SafeBlock {
    pub number: u64,
    pub hash: B256,
    pub time: u64,
}

/// The chain's highest stored block at or below `number`: with no gap between stored blocks, the
/// stored block at the lower of `number` and the stored tip.
pub(crate) async fn highest_at_or_below(
    conn: &mut PgConnection,
    chain: ChainId,
    number: u64,
) -> Result<Option<SafeBlock>, sqlx::Error> {
    let row: Option<(i64, Db<B256>, Db<U256>)> = sqlx::query_as(
        "SELECT number, hash, block_time FROM block_fingerprints \
         WHERE chain_id = $1 AND number <= $2 ORDER BY number DESC LIMIT 1",
    )
    .bind(Db(chain))
    .bind(to_db(number)?)
    .fetch_optional(conn)
    .await?;
    row.map(|(number, hash, time)| {
        Ok(SafeBlock {
            number: from_db(number)?,
            hash: hash.0,
            time: time_from_db(time.0)?,
        })
    })
    .transpose()
}

/// A stored fingerprint: number, hash, parent hash, and block time.
type FingerprintTuple = (i64, Db<B256>, Db<B256>, Db<U256>);

/// The stored fingerprint of each block of `numbers` that the database holds, as block facts
/// without logs: number, hash, parent hash, and time, with an empty logs bloom.
pub(crate) async fn fingerprints(
    conn: &mut PgConnection,
    chain: ChainId,
    numbers: &[u64],
) -> Result<Vec<BlockFacts>, sqlx::Error> {
    let numbers = numbers
        .iter()
        .map(|&number| to_db(number))
        .collect::<Result<Vec<_>, _>>()?;
    let rows: Vec<FingerprintTuple> = sqlx::query_as(
        "SELECT number, hash, parent_hash, block_time FROM block_fingerprints \
         WHERE chain_id = $1 AND number = ANY($2) ORDER BY number",
    )
    .bind(Db(chain))
    .bind(numbers)
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|(number, hash, parent_hash, time)| {
            Ok(BlockFacts {
                number: from_db(number)?,
                hash: hash.0,
                parent_hash: parent_hash.0,
                time: time_from_db(time.0)?,
                logs_bloom: Bloom::ZERO,
                logs: Vec::new(),
            })
        })
        .collect()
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
/// fingerprint change or a dropped payment record, and proves inside it that its own session holds
/// `chain`'s lock. The lock is a session lock, so behind a connection pooler that hands out a
/// server session per transaction, a write could run on a session other than the one that took the
/// lock. `pg_locks` lists that lock with this session's process id only while this session holds
/// it: when another session holds it, or none does, the transaction fails with
/// `READER_LOCK_NOT_HELD` before it writes, and [`is_lock_not_held`] says so. Only the session
/// that holds a session lock can let it go, so the proof holds until the transaction ends.
pub(crate) async fn begin_write(
    conn: &mut PgConnection,
    chain: ChainId,
) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    let mut tx = sqlx::Connection::begin_with(conn, "BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    // The lock's key is the chain id, which `pg_locks` shows split into its high 32 bits
    // (`classid`) and its low 32 bits (`objid`), with `objsubid` 1 for a one-key lock. The id is
    // cast to bigint first: a shift of a 32-bit integer by 32 leaves it as it is.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DO $$ BEGIN \
             IF NOT EXISTS (SELECT FROM pg_locks \
                 WHERE locktype = 'advisory' AND pid = pg_backend_pid() AND granted \
                     AND objsubid = 1 AND classid::bigint = {chain}::bigint >> 32 \
                     AND objid::bigint = {chain}::bigint & 4294967295) THEN \
                 RAISE EXCEPTION 'this session does not hold the reader lock of chain {chain}' \
                     USING ERRCODE = '{READER_LOCK_NOT_HELD}'; \
             END IF; \
         END $$",
        chain = chain.get()
    )))
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

/// A write transaction whose session does not hold the chain's lock ([`begin_write`]): it wrote
/// nothing, and the reader stops.
pub(crate) fn is_lock_not_held(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|e| e.code())
        .is_some_and(|code| code == READER_LOCK_NOT_HELD)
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

/// The first block number the prune keeps, or `None` when nothing holds one: the lowest of the
/// block of a live payment record that is not applied yet and whose order id an order holds, the
/// block of the record an `unsafe` order of the chain points at, and the `created_block` of a
/// waiting order of the chain, where the second fetch of that order starts. The prune does not wait
/// for a record whose order id no order holds: the record carries its own block number and hash,
/// and no reorg drops a block at or below the finalized level.
pub(crate) async fn prune_bound(
    conn: &mut PgConnection,
    chain: ChainId,
) -> Result<Option<u64>, sqlx::Error> {
    let bound: Option<i64> = sqlx::query_scalar(
        "SELECT least( \
             (SELECT min(r.block_number) FROM payment_records r \
                 WHERE r.chain_id = $1 AND r.dropped_at IS NULL AND r.applied_at IS NULL \
                     AND EXISTS (SELECT FROM orders o WHERE o.id = r.order_id)), \
             (SELECT min(r.block_number) FROM orders o \
                 JOIN payment_records r ON r.id = o.payment_record_id \
                 WHERE o.status = 'unsafe' AND r.chain_id = $1), \
             (SELECT min(o.created_block) FROM orders o \
                 JOIN checkout_contracts c ON c.id = o.checkout_contract_id \
                 WHERE o.status = 'waiting' AND c.chain_id = $1))",
    )
    .bind(Db(chain))
    .fetch_one(conn)
    .await?;
    bound.map(from_db).transpose()
}

/// Deletes the chain's lowest stored blocks below `below`, at most `limit` of them, and returns how
/// many it deleted. The database refuses a delete that leaves a gap, so the prune takes the low
/// end.
pub(crate) async fn prune(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    below: u64,
    limit: u64,
) -> Result<u64, sqlx::Error> {
    let deleted = sqlx::query(
        "DELETE FROM block_fingerprints WHERE chain_id = $1 AND number < $2 \
             AND number < (SELECT min(number) FROM block_fingerprints WHERE chain_id = $1) + $3",
    )
    .bind(Db(chain))
    .bind(to_db(below)?)
    .bind(to_db(limit)?)
    .execute(&mut **tx)
    .await?;
    Ok(deleted.rows_affected())
}

/// Marks checkout contract row `contract` retired, when it is not retired yet. Returns whether it
/// marked it. The database refuses to change or clear a mark once set.
pub(crate) async fn retire(
    tx: &mut Transaction<'_, Postgres>,
    contract: i64,
) -> Result<bool, sqlx::Error> {
    let marked = sqlx::query(
        "UPDATE checkout_contracts SET retired_at = now() WHERE id = $1 AND retired_at IS NULL",
    )
    .bind(contract)
    .execute(&mut **tx)
    .await?;
    Ok(marked.rows_affected() > 0)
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

/// Where the check of every poll, or the finality step, goes on from: the block number and log
/// index of the last payment record it tried.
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

/// The read of an [`OrderRow`] by its id.
const ORDER_SELECT: &str = "SELECT o.id, o.app_id, o.kind::text, o.user_id, o.receiving_user_id, \
         t.chain_id, t.address, o.amount, o.receiver, o.deadline, o.status::text, o.request_id, \
         o.sequence, o.checkout_contract_id, o.terms_digest, o.payment_record_id, o.payer \
     FROM orders o JOIN tokens t ON t.id = o.token_id \
     WHERE o.id = $1";

/// The order with id `id`, if the database holds one.
pub(crate) async fn order(
    tx: &mut Transaction<'_, Postgres>,
    id: OrderId,
) -> Result<Option<OrderRow>, sqlx::Error> {
    let row = sqlx::query(ORDER_SELECT)
        .bind(Db(id))
        .fetch_optional(&mut **tx)
        .await?;
    row.map(|row| order_row(&row)).transpose()
}

/// The order with id `id`, if the database holds one, read under the lock of its row, which `tx`
/// holds until it ends: the read of a step at the `safe` or the `finalized` level.
pub(crate) async fn order_locked(
    tx: &mut Transaction<'_, Postgres>,
    id: OrderId,
) -> Result<Option<OrderRow>, sqlx::Error> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{ORDER_SELECT} FOR UPDATE OF o"
    )))
    .bind(Db(id))
    .fetch_optional(&mut **tx)
    .await?;
    row.map(|row| order_row(&row)).transpose()
}

/// At most `limit` live payment records of the chain that are not applied, in blocks up to
/// `safe`, in block and log order, that each carry the id of an order signed for the record's own
/// checkout contract with another terms digest than that order's: the order id used with other
/// terms.
pub(crate) async fn other_terms_records(
    conn: &mut PgConnection,
    chain: ChainId,
    safe: u64,
    limit: i64,
) -> Result<Vec<RecordRow>, sqlx::Error> {
    let rows: Vec<RecordTuple> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {RECORD_COLUMNS} FROM payment_records r JOIN orders o ON o.id = r.order_id \
         WHERE r.chain_id = $1 AND r.dropped_at IS NULL AND r.applied_at IS NULL \
             AND r.block_number <= $2 AND o.checkout_contract_id = r.checkout_contract_id \
             AND o.terms_digest <> r.terms_digest \
         ORDER BY r.block_number, r.log_index LIMIT $3"
    )))
    .bind(Db(chain))
    .bind(to_db(safe)?)
    .bind(limit)
    .fetch_all(conn)
    .await?;
    rows.into_iter().map(record_row).collect()
}

/// A waiting order of the chain that no live payment record carries the terms of, with or without
/// a transfer: a candidate for the expiry for the deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub order: OrderId,
    pub deadline: Deadline,
    /// The checkout contract row the order was signed for, and its address.
    pub contract_id: i64,
    pub contract: Address,
    /// The highest stored block number when the order was created.
    pub created_block: u64,
}

impl Waiting {
    /// Where the expiry step goes on from after this order.
    pub fn position(&self) -> ExpiryPosition {
        (self.deadline, self.order)
    }
}

/// A [`Waiting`] as its columns: order id, deadline, checkout contract row id and address, and
/// `created_block`.
type WaitingTuple = (Db<OrderId>, Db<Deadline>, i64, Db<Address>, i64);

/// Where the expiry step of every poll goes on from: the deadline and id of the last order it
/// handled.
pub(crate) type ExpiryPosition = (Deadline, OrderId);

/// The position before every order: no order has the nil id.
pub(crate) const EXPIRY_START: ExpiryPosition = (
    Deadline::from_unix_seconds(0),
    OrderId::from_uuid(Uuid::nil()),
);

/// At most `limit` waiting orders of the chain whose deadline does not admit block time `time` and
/// that no live payment record carries the terms of, after `after` in deadline and id order.
pub(crate) async fn waiting_orders(
    conn: &mut PgConnection,
    chain: ChainId,
    time: u64,
    after: ExpiryPosition,
    limit: i64,
) -> Result<Vec<Waiting>, sqlx::Error> {
    let rows: Vec<WaitingTuple> = sqlx::query_as(
        "SELECT o.id, o.deadline, o.checkout_contract_id, c.address, o.created_block \
         FROM orders o JOIN checkout_contracts c ON c.id = o.checkout_contract_id \
         WHERE c.chain_id = $1 AND o.status = 'waiting' AND o.deadline < $2 \
             AND (o.deadline, o.id) > ($3, $4) AND NOT EXISTS ( \
             SELECT FROM payment_records r \
             WHERE r.terms_digest = o.terms_digest AND r.dropped_at IS NULL) \
         ORDER BY o.deadline, o.id LIMIT $5",
    )
    .bind(Db(chain))
    .bind(Db(Deadline::from_unix_seconds(time)))
    .bind(Db(after.0))
    .bind(Db(after.1))
    .bind(limit)
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|(order, deadline, contract_id, contract, created_block)| {
            Ok(Waiting {
                order: order.0,
                deadline: deadline.0,
                contract_id,
                contract: contract.0,
                created_block: from_db(created_block)?,
            })
        })
        .collect()
}

/// Whether a live payment record of the chain carries order id `order` and comes from checkout
/// contract row `contract`, whatever its terms.
pub(crate) async fn holds_record_of(
    conn: &mut PgConnection,
    chain: ChainId,
    order: OrderId,
    contract: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM payment_records WHERE chain_id = $1 AND order_id = $2 \
             AND checkout_contract_id = $3 AND dropped_at IS NULL)",
    )
    .bind(Db(chain))
    .bind(Db(order))
    .bind(contract)
    .fetch_one(conn)
    .await
}

/// Whether a live payment record carries `order`'s terms digest, with or without a transfer: the
/// database then refuses the order's expiry.
pub(crate) async fn terms_live(
    tx: &mut Transaction<'_, Postgres>,
    order: &OrderRow,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM payment_records \
             WHERE terms_digest = $1 AND dropped_at IS NULL)",
    )
    .bind(Db(order.terms_digest))
    .fetch_one(&mut **tx)
    .await
}

/// The number of the first stored block of the chain from `from` up whose time `deadline` does not
/// admit. Block times never go down along a chain, so every stored block from `from` up to the one
/// before it has a time the deadline admits.
pub(crate) async fn first_block_past(
    conn: &mut PgConnection,
    chain: ChainId,
    from: u64,
    deadline: Deadline,
) -> Result<Option<u64>, sqlx::Error> {
    let number: Option<i64> = sqlx::query_scalar(
        "SELECT number FROM block_fingerprints \
         WHERE chain_id = $1 AND number >= $2 AND block_time > $3 ORDER BY number LIMIT 1",
    )
    .bind(Db(chain))
    .bind(to_db(from)?)
    .bind(Db(deadline))
    .fetch_optional(conn)
    .await?;
    number.map(from_db).transpose()
}

/// An `unsafe` order of the chain and the payment record it points at: a candidate for finality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnsafeOrder {
    pub order: OrderId,
    pub record: i64,
    /// The number and hash of the record's block.
    pub number: u64,
    pub hash: B256,
    /// Where the finality step goes on from after this order.
    pub position: CheckPosition,
}

/// An [`UnsafeOrder`] as its columns: order id, record id, and the record's block number, block
/// hash, and log index.
type UnsafeTuple = (Db<OrderId>, i64, i64, Db<B256>, i64);

/// At most `limit` `unsafe` orders of the chain whose payment record lies in a block up to
/// `finalized`, after `after` in the block and log order of the records. The record is read from
/// its own row, whether or not the database still holds its block's fingerprint.
pub(crate) async fn unsafe_orders(
    conn: &mut PgConnection,
    chain: ChainId,
    finalized: u64,
    after: CheckPosition,
    limit: i64,
) -> Result<Vec<UnsafeOrder>, sqlx::Error> {
    let rows: Vec<UnsafeTuple> = sqlx::query_as(
        "SELECT o.id, r.id, r.block_number, r.block_hash, r.log_index \
         FROM orders o JOIN payment_records r ON r.id = o.payment_record_id \
         WHERE o.status = 'unsafe' AND r.chain_id = $1 AND r.block_number <= $2 \
             AND (r.block_number, r.log_index) > ($3, $4) \
         ORDER BY r.block_number, r.log_index LIMIT $5",
    )
    .bind(Db(chain))
    .bind(to_db(finalized)?)
    .bind(after.0)
    .bind(after.1)
    .bind(limit)
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|(order, record, number, hash, log_index)| {
            Ok(UnsafeOrder {
                order: order.0,
                record,
                number: from_db(number)?,
                hash: hash.0,
                position: (number, log_index),
            })
        })
        .collect()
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

/// The history row of the update that gave `order` sequence `sequence`, with its cause: the
/// payment record, or the block.
pub(crate) async fn insert_history(
    tx: &mut Transaction<'_, Postgres>,
    order: &OrderRow,
    sequence: i64,
    change: &Change,
    cause: Cause,
) -> Result<(), sqlx::Error> {
    let (record, block) = match cause {
        Cause::Record(record) => (Some(record), None),
        Cause::Block(number) => (None, Some(to_db(number)?)),
    };
    sqlx::query(
        "INSERT INTO order_history (app_id, order_id, sequence, event, old_status, new_status, \
             payment_record_id, block_number) \
         VALUES ($1, $2, $3, $4::order_history_event, $5::order_status, $6::order_status, $7, $8)",
    )
    .bind(Db(order.app))
    .bind(Db(order.id))
    .bind(sequence)
    .bind(change.event.as_str())
    .bind(status_to_db(order.status))
    .bind(status_to_db(change.status))
    .bind(record)
    .bind(block)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Whether `order`'s history holds a row of `event` that payment record `record` caused. An
/// `illegal` row counts only when it was written in `order`'s status, its cell of the grid.
pub(crate) async fn recorded(
    tx: &mut Transaction<'_, Postgres>,
    order: &OrderRow,
    record: i64,
    event: HistoryEvent,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM order_history \
             WHERE order_id = $1 AND payment_record_id = $2 AND event = $3::order_history_event \
                 AND (event <> 'illegal' OR old_status = $4::order_status))",
    )
    .bind(Db(order.id))
    .bind(record)
    .bind(event.as_str())
    .bind(status_to_db(order.status))
    .fetch_one(&mut **tx)
    .await
}

/// Whether payment record `id` is live and not applied.
pub(crate) async fn is_pending(
    tx: &mut Transaction<'_, Postgres>,
    id: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT dropped_at IS NULL AND applied_at IS NULL FROM payment_records WHERE id = $1",
    )
    .bind(id)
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
        OrderStatus::Unsafe => "unsafe",
        OrderStatus::Finalized => "finalized",
        OrderStatus::Expired => "expired",
    }
}

fn status_from_db(label: &str) -> Result<OrderStatus, sqlx::Error> {
    [
        OrderStatus::Waiting,
        OrderStatus::Unsafe,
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

/// Block times are `numeric` in the database.
fn time_from_db(time: U256) -> Result<u64, sqlx::Error> {
    u64::try_from(time).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn decode_error(error: std::num::TryFromIntError) -> sqlx::Error {
    sqlx::Error::Decode(Box::new(error))
}
