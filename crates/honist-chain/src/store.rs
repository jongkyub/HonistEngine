//! The reader's statements on the database. Every statement runs on the reader's own connection,
//! whose session [`set_lock_timeout`] bounds, and every write runs in a transaction from
//! [`begin_write`].

use alloy_primitives::{Address, B256, Bloom, BloomInput, U256};
use honist_checkout::ChainId;
use honist_db::Db;
use sqlx::{PgConnection, Postgres, Transaction};

use crate::LOCK_TIMEOUT;
use crate::facts::BlockFacts;

/// Postgres's SQLSTATE for a statement that waited `lock_timeout` for a lock (lock_not_available).
const LOCK_NOT_AVAILABLE: &str = "55P03";

/// The chain's highest stored block fingerprint: the reading position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tip {
    pub number: u64,
    pub hash: B256,
}

/// The contracts whose logs the reader reads: every checkout contract row of the chain, retired
/// or not, and every token row of the chain.
#[derive(Clone, Debug)]
pub(crate) struct Contracts {
    /// Never empty.
    pub checkouts: Vec<Address>,
    pub tokens: Vec<Address>,
    pub lowest_deployed_block: u64,
}

impl Contracts {
    /// Whether a block with `bloom` may hold a log of a checkout contract row. A bloom holds every
    /// address that logged in its block, so a false answer means the block holds no checkout
    /// contract log. Token addresses are left out, because a token logs in almost every block.
    pub fn may_hold_checkout_log(&self, bloom: &Bloom) -> bool {
        self.checkouts
            .iter()
            .any(|address| bloom.contains_input(BloomInput::Raw(address.as_slice())))
    }

    /// The addresses of the log request: every checkout contract row and every token row.
    pub fn log_addresses(&self) -> Vec<Address> {
        self.checkouts.iter().chain(&self.tokens).copied().collect()
    }
}

/// The chain's checkout contracts and tokens, or `None` when the chain has no checkout contract
/// row.
pub(crate) async fn contracts(
    conn: &mut PgConnection,
    chain: ChainId,
) -> Result<Option<Contracts>, sqlx::Error> {
    let rows: Vec<(Db<Address>, i64)> = sqlx::query_as(
        "SELECT address, deployed_block FROM checkout_contracts WHERE chain_id = $1",
    )
    .bind(Db(chain))
    .fetch_all(&mut *conn)
    .await?;
    let Some(lowest) = rows.iter().map(|(_, block)| *block).min() else {
        return Ok(None);
    };
    let tokens: Vec<Db<Address>> =
        sqlx::query_scalar("SELECT address FROM tokens WHERE chain_id = $1")
            .bind(Db(chain))
            .fetch_all(conn)
            .await?;
    Ok(Some(Contracts {
        checkouts: rows.into_iter().map(|(address, _)| address.0).collect(),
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

/// Sets `lock_timeout` to `LOCK_TIMEOUT` for the rest of the session: from then on, a statement
/// that waits longer than that for a lock fails, and [`is_lock_timeout`] says so.
pub(crate) async fn set_lock_timeout(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT set_config('lock_timeout', $1, false)")
        .bind(format!("{}ms", LOCK_TIMEOUT.as_millis()))
        .execute(conn)
        .await?;
    Ok(())
}

/// Begins a write transaction at the server's default isolation, READ COMMITTED, the only level
/// at which the database accepts a fingerprint change.
pub(crate) async fn begin_write(
    conn: &mut PgConnection,
) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    sqlx::Connection::begin(conn).await
}

pub(crate) fn is_lock_timeout(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|e| e.code())
        .is_some_and(|code| code == LOCK_NOT_AVAILABLE)
}

/// Stores one block that both providers agree on, as the next block after the stored tip. Unit U7
/// adds the block's payment records and order changes to the same transaction.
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
