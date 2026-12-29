//! The chain reader: one per chain, holding the chain's lock on a connection of its own, storing
//! the fingerprint of every block both providers agree on with the block's payment records and
//! the order changes they cause, recovering from reorgs, and running the steps at the `safe` and
//! the `finalized` level (`levels`).

mod levels;
mod recheck;

use std::future::Future;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use alloy_primitives::B256;
use honist_checkout::{ChainId, OrderId};
use honist_db::{WorkerConnection, WorkerPool};
use sqlx::PgConnection;

use crate::alert::{Alert, Waited, raise};
use crate::facts::{BlockFacts, agree};
use crate::orders::{self, FinalizedDrop, Pending};
use crate::provider::{
    Endpoints, HeaderAnswers, Levels, Pair, Provider, ProviderError, ProviderName,
};
use crate::store::{
    self, CHECK_START, CheckPosition, Contracts, EXPIRY_START, ExpiryPosition, Tip,
};
use crate::{
    DATABASE_STEP_TIMEOUT, MAX_BLOCKS_PER_POLL, MAX_RECORDS_PER_CHECK, NULL_HEADER_ALERT_POLLS,
    POLL_INTERVAL,
};

/// Reads one chain. While it lives, no other reader of the chain can start.
#[derive(Debug)]
pub struct ChainReader {
    chain: ChainId,
    /// Holds the chain's lock for the reader's whole life. Every statement of the reader runs on
    /// it, so a reader that lost its lock has lost its only way to write too. `None` once a
    /// database step ran out of `DATABASE_STEP_TIMEOUT`: the reader closed the connection.
    conn: Option<WorkerConnection>,
    providers: Pair<Provider>,
    /// The blocks the current poll has raised `providers_disagree` for.
    disagreed: Vec<u64>,
    /// Where the next check of every poll goes on from.
    checked: CheckPosition,
    /// Where the next expiry step goes on from.
    expiry_from: ExpiryPosition,
    /// Where the next finality step goes on from.
    finality_from: CheckPosition,
    /// The current poll's read of the two levels.
    levels: LevelRead,
    /// The stored blocks whose log answer may lack a payment, which the reader asks for again.
    rechecks: recheck::Rechecks,
    /// For each provider, how many polls in a row it answered null for a header below its own
    /// newest block.
    null_header_polls: Pair<u32>,
    /// The most items the next batch of each step's reads asks for.
    batches: Batches,
    /// Where the next walk-back goes on from.
    walked: Option<Walked>,
}

/// The most items the next batch of one step's reads asks a provider for. A provider may refuse a
/// batch above its own size limit, as a whole or in part, and the requests past its limit of
/// requests a second. A read of the step that fails, or that a provider refused in part, halves the
/// number at once, never below 1. A poll whose reads of the step all passed doubles it at its end,
/// never above `MAX_BLOCKS_PER_POLL`. The number grows only between polls: one poll sends several
/// reads of a step in turn, and a number doubled after the first would make the later ones too big
/// for a provider's limit of requests a second in every poll. The step goes on in a later poll from
/// where its smaller read stopped.
#[derive(Debug)]
struct Batch {
    size: AtomicU64,
    /// A `BatchReads` as its number: what this poll's reads of this kind did.
    reads: AtomicU8,
}

/// What the reads of one step in one poll did, in rising order: a failed read
/// outweighs any number of reads that passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum BatchReads {
    None = 0,
    Passed = 1,
    Failed = 2,
}

impl Batch {
    const SMALLEST: u64 = 1;

    fn new() -> Self {
        Self {
            size: AtomicU64::new(MAX_BLOCKS_PER_POLL),
            reads: AtomicU8::new(BatchReads::None as u8),
        }
    }

    fn get(&self) -> u64 {
        self.size.load(Ordering::Relaxed)
    }

    /// Notes one read that passed.
    fn passed(&self) {
        self.reads
            .fetch_max(BatchReads::Passed as u8, Ordering::Relaxed);
    }

    /// Notes one read that failed, and halves the number.
    fn failed(&self) {
        self.reads
            .fetch_max(BatchReads::Failed as u8, Ordering::Relaxed);
        self.size
            .store((self.get() / 2).max(Self::SMALLEST), Ordering::Relaxed);
    }

    /// Ends a poll: doubles the number when every read of the poll passed.
    fn end_poll(&self) {
        let reads = self.reads.swap(BatchReads::None as u8, Ordering::Relaxed);
        if reads == BatchReads::Passed as u8 {
            self.size.store(
                self.get().saturating_mul(2).min(MAX_BLOCKS_PER_POLL),
                Ordering::Relaxed,
            );
        }
    }
}

/// The batch of each step of a poll. A read that fails in one step halves only that step's batch,
/// so a provider that keeps failing one kind of request never slows the reading of blocks.
#[derive(Debug)]
struct Batches {
    /// The blocks of a poll and of a recovery, and the heights of a walk-back: the reads that store
    /// blocks.
    blocks: Batch,
    /// The due orders of the stored-payer read, and the windows and the by-hash log requests of the
    /// second fetch: the expiry step, whose second fetch takes its orders from the same due orders.
    expiry: Batch,
    /// The `unsafe` orders of the finality step, with the header at the finalized block.
    finality: Batch,
    /// The blocks of a log recheck.
    recheck: Batch,
}

impl Batches {
    fn new() -> Self {
        Self {
            blocks: Batch::new(),
            expiry: Batch::new(),
            finality: Batch::new(),
            recheck: Batch::new(),
        }
    }

    /// Ends a poll for each step's batch.
    fn end_poll(&self) {
        for batch in [&self.blocks, &self.expiry, &self.finality, &self.recheck] {
            batch.end_poll();
        }
    }
}

/// The last block of a read of at most `count` blocks from `from`, at most `head`.
fn last_block(from: u64, count: u64, head: u64) -> u64 {
    head.min(from.saturating_add(count.saturating_sub(1)))
}

/// How far a walk-back went down, kept for the next poll's walk-back.
#[derive(Clone, Copy, Debug)]
struct Walked {
    /// The stored tip when it walked.
    tip: Tip,
    /// The lowest height at which it found both providers' block other than the stored one.
    lowest: u64,
}

/// The read of the `safe` and the `finalized` level, made once per poll, at its first use.
#[derive(Clone, Copy, Debug)]
enum LevelRead {
    NotRead,
    /// A provider failed, and its alert is raised: nothing at either level in this poll.
    Failed,
    /// Each provider's numbers.
    Read(Pair<Levels>),
}

/// The lower of the two providers' numbers for each level, so one provider alone cannot raise a
/// level.
fn lower(read: Pair<Levels>) -> Levels {
    Levels {
        safe: read.primary.safe.min(read.secondary.safe),
        finalized: read.primary.finalized.min(read.secondary.finalized),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("another chain reader of chain {chain} runs: it holds the chain's lock")]
    AlreadyRunning { chain: u64 },
    #[error("chain id {chain} is above {}, the largest lock key", i64::MAX)]
    ChainIdTooLarge { chain: u64 },
    #[error("the {provider} provider for chain {chain} reports chain {reported}")]
    WrongChain {
        chain: u64,
        provider: ProviderName,
        reported: u64,
    },
    #[error("the {provider} provider for chain {chain} failed: {error}")]
    Provider {
        chain: u64,
        provider: ProviderName,
        error: ProviderError,
    },
    #[error("chain {chain}: taking the chain's lock did not end within {DATABASE_STEP_TIMEOUT:?}")]
    DatabaseStepTimedOut { chain: u64 },
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum ReaderError {
    #[error(
        "chain {chain}: a reorg replaced stored blocks and no split point is above the finalized \
         block {finalized}; the reader stopped and the stored tip {tip} is unchanged"
    )]
    FinalizedBlockReplaced {
        chain: u64,
        finalized: u64,
        tip: u64,
    },
    #[error(
        "chain {chain}: a reorg replaced the block of the payment record of finalized orders \
         {orders:?}; the reader stored nothing of the recovery and stopped"
    )]
    FinalizedPaymentReplaced { chain: u64, orders: Vec<OrderId> },
    #[error(
        "chain {chain}: both providers return another hash than the stored one for block \
         {number}, which holds an unsafe order's payment record and lies at or below the finalized \
         block {finalized}; the reader finalized nothing and stopped"
    )]
    PaymentBlockReplaced {
        chain: u64,
        number: u64,
        finalized: u64,
    },
    #[error(
        "chain {chain}: a database step ({waited}) did not end within {DATABASE_STEP_TIMEOUT:?}; \
         the reader closed its connection and stopped"
    )]
    DatabaseStepTimedOut { chain: u64, waited: &'static str },
    #[error(
        "chain {chain}: the reader closed its connection after a database step ran out of time"
    )]
    Closed { chain: u64 },
    /// A write transaction found that its own database session does not hold the chain's lock,
    /// as behind a connection pooler that hands out a server session per transaction. It wrote
    /// nothing.
    #[error(
        "chain {chain}: a write of the chain reader ran on a database session that does not hold \
         the chain's lock, so it wrote nothing and the reader stopped; the worker URL must give \
         each connection a session of its own"
    )]
    LockNotHeld { chain: u64 },
    /// The database refused a statement or the connection is lost, and with it the chain's lock.
    #[error("the database refused a statement of the chain reader or lost its connection: {0}")]
    Database(#[from] sqlx::Error),
}

/// What one poll leaves for the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polled {
    /// Nothing more to read before `POLL_INTERVAL` has passed: the poll stored every block up
    /// to the head both providers agree on, or it stopped at a lag, a disagreement, a failed
    /// provider, or a statement that waited too long for a lock.
    Idle,
    /// The poll stored every block of its read, which the blocks' batch bounds, and the head is
    /// further on, or a checkout contract row or token row was added after the poll read the rows.
    Behind,
}

/// What one poll did: what it leaves for the next poll, how many blocks it stored, and the number
/// of the last one.
struct Progress {
    polled: Polled,
    stored: usize,
    last: Option<u64>,
}

impl Progress {
    /// A poll that stored nothing and leaves nothing to read before `POLL_INTERVAL` has passed.
    const NONE: Self = Self {
        polled: Polled::Idle,
        stored: 0,
        last: None,
    };

    /// A poll that stored `blocks` of a read that ended at `to`, below or at the lower head
    /// `head`. More is left to read at once when it stored every block up to `to` and `to` is
    /// below `head`.
    fn stored(blocks: &[BlockFacts], to: u64, head: u64) -> Self {
        let full = blocks.last().is_some_and(|block| block.number == to);
        Self {
            polled: if full && to < head {
                Polled::Behind
            } else {
                Polled::Idle
            },
            stored: blocks.len(),
            last: blocks.last().map(|block| block.number),
        }
    }
}

/// Why a poll ended early.
enum Stop {
    /// A statement waited `LOCK_TIMEOUT` for a lock: the poll ends with an alert, and the next
    /// poll tries again.
    Waited(Waited),
    /// The checkout contract rows or token rows are not the ones the poll's log requests named:
    /// the poll ends without an alert, and the next poll starts at once and reads the blocks
    /// again with the rows as they are.
    RowsChanged,
    /// The reader must stop.
    Error(ReaderError),
}

impl From<ReaderError> for Stop {
    fn from(error: ReaderError) -> Self {
        Self::Error(error)
    }
}

/// Tells a statement that waited too long for a lock from a database error that stops the reader.
trait Statement<T> {
    fn waited(self, waited: Waited) -> Result<T, Stop>;
}

impl<T> Statement<T> for Result<T, sqlx::Error> {
    fn waited(self, waited: Waited) -> Result<T, Stop> {
        self.map_err(|error| {
            if store::is_lock_wait(&error) {
                Stop::Waited(waited)
            } else {
                Stop::Error(error.into())
            }
        })
    }
}

/// A database step that did not end within `DATABASE_STEP_TIMEOUT`.
struct OutOfTime;

/// Runs one database step on `conn`: a read, or a transaction from its first statement to its
/// commit. Every database step of the reader runs through here, so none outlasts
/// `DATABASE_STEP_TIMEOUT`, which the reader measures itself and which therefore also holds for a
/// connection that never answers. After `OutOfTime` the state of the connection is unknown, and
/// the caller closes it.
async fn bounded<T>(
    conn: &mut PgConnection,
    step: impl AsyncFnOnce(&mut PgConnection) -> Result<T, sqlx::Error>,
) -> Result<Result<T, sqlx::Error>, OutOfTime> {
    tokio::time::timeout(DATABASE_STEP_TIMEOUT, step(conn))
        .await
        .map_err(|_| OutOfTime)
}

/// How a write transaction ended.
enum Written {
    /// It committed. The alerts its changes raise.
    Committed(Vec<Alert>),
    /// It rolled back, because a reorg dropped the payment record of these finalized orders.
    FinalizedDrops(Vec<FinalizedDrop>),
    /// It stored nothing, because the checkout contract rows or token rows changed after the poll
    /// read them.
    RowsChanged,
}

/// How a walk-back ended.
enum Walk {
    /// The highest height whose stored hash equals the hash both providers return.
    Split(Tip),
    /// No stored height from the floor up holds a hash both providers return.
    NotFound,
    /// A provider lacks a block, failed, or disagrees with the other. The next poll walks again.
    Interrupted,
}

/// The leading blocks of `blocks` of which each names the block before it as its parent, and
/// the first names `parent` when it is set.
fn linked(blocks: Vec<BlockFacts>, mut parent: Option<B256>) -> Vec<BlockFacts> {
    let mut chain = Vec::with_capacity(blocks.len());
    for block in blocks {
        if parent.is_some_and(|hash| hash != block.parent_hash) {
            break;
        }
        parent = Some(block.hash);
        chain.push(block);
    }
    chain
}

impl ChainReader {
    /// Takes the chain's lock on a connection of its own from `pool`, sets that session's
    /// `lock_timeout` and `client_connection_check_interval`, and checks that both providers
    /// read `chain`.
    pub async fn start(
        pool: &WorkerPool,
        chain: ChainId,
        endpoints: Endpoints,
    ) -> Result<Self, StartError> {
        // The lock key is the chain id itself, so two chains never share a key. A key derived
        // from the id with fewer values, such as a hash, would give two chains one key, and a
        // running reader of one chain would then keep every reader of the other from starting.
        let key = i64::try_from(chain.get())
            .map_err(|_| StartError::ChainIdTooLarge { chain: chain.get() })?;
        let mut conn = pool.detach().await?;
        // A session-level lock, held until the connection ends. Postgres keeps this one-key lock
        // apart from the two-key transaction lock that the database's fingerprint checks take
        // (`docs/data-model.md`, appendix), so it never blocks the reader's own writes.
        let locked: bool = bounded(&mut conn, async |conn| {
            store::set_session_limits(&mut *conn).await?;
            sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                .bind(key)
                .fetch_one(conn)
                .await
        })
        .await
        .map_err(|OutOfTime| StartError::DatabaseStepTimedOut { chain: chain.get() })??;
        if !locked {
            return Err(StartError::AlreadyRunning { chain: chain.get() });
        }
        let providers = endpoints.connect(chain);
        for provider in [&providers.primary, &providers.secondary] {
            let reported = provider
                .chain_id()
                .await
                .map_err(|error| StartError::Provider {
                    chain: chain.get(),
                    provider: provider.name,
                    error,
                })?;
            if reported != chain.get() {
                return Err(StartError::WrongChain {
                    chain: chain.get(),
                    provider: provider.name,
                    reported,
                });
            }
        }
        Ok(Self {
            chain,
            conn: Some(conn),
            providers,
            disagreed: Vec::new(),
            checked: CHECK_START,
            expiry_from: EXPIRY_START,
            finality_from: CHECK_START,
            levels: LevelRead::NotRead,
            rechecks: recheck::Rechecks::default(),
            null_header_polls: Pair {
                primary: 0,
                secondary: 0,
            },
            batches: Batches::new(),
            walked: None,
        })
    }

    /// Polls until the reader must stop, and returns why.
    pub async fn run(mut self) -> ReaderError {
        loop {
            match self.poll().await {
                Ok(Polled::Behind) => {}
                Ok(Polled::Idle) => tokio::time::sleep(POLL_INTERVAL).await,
                Err(error) => return error,
            }
        }
    }

    /// Reads the chain's contract rows and the stored tip, then applies the payment records that
    /// are not applied yet, from where the last poll's check stopped. Then reads the head of both
    /// providers, then the stored tip's block again and the blocks after it, and stores each block
    /// both providers agree on in a transaction of its own, with its payment records and the
    /// order changes they cause. When both providers replaced a stored block, it recovers from
    /// the reorg instead.
    ///
    /// A poll that stores no block raises the `reader_stalled` alert when the head of the
    /// provider further ahead is more than `MAX_BLOCKS_PER_POLL` blocks above the stored tip, one
    /// poll range more than a provider's usual lag behind the other, or below the stored tip. A
    /// reader that is only catching up stores blocks in every poll. Two providers below the stored
    /// tip look the same as two providers that are both behind for a moment, so the reader keeps
    /// the stored blocks until the new chain holds a block the stored chain does not, and alerts
    /// in every poll until then.
    ///
    /// A statement that waits `LOCK_TIMEOUT` for a lock ends the poll with the `lock_timeout`
    /// alert. The blocks stored before it stay stored. A database step that runs out of
    /// `DATABASE_STEP_TIMEOUT` stops the reader.
    ///
    /// Each write transaction, a block's or a recovery's, reads the checkout contract rows and
    /// token rows again before it stores anything. When they are not the rows read at the start of
    /// the poll, which named the addresses of the blocks' log requests, it stores nothing, and the
    /// poll ends without an alert and leaves `Polled::Behind`, so the next poll reads the blocks
    /// again with the new rows. A row that commits after that read can carry only orders signed
    /// after it, whose payments lie in blocks produced after the blocks the poll had read by then.
    ///
    /// After the blocks, the poll asks again for the logs of the stored blocks whose log answer may
    /// lack a payment and whose next delay of `LOG_RECHECK_DELAYS` has passed. Then it runs the
    /// steps at the `safe` and the `finalized` level: the order id used with other terms, the
    /// expiry for the deadline, the mark of a retired checkout contract, finality, and the prune.
    ///
    /// Last, it counts the polls in a row in which each provider answered null for the header of
    /// a block below its own newest block, and raises `provider_null_headers` once such a stretch
    /// reaches `NULL_HEADER_ALERT_POLLS` polls. A poll in which the provider answered every such
    /// header ends the stretch; a poll that asked it for none leaves the count as it is. Then it
    /// doubles each step's batch when every read of that step in the poll passed.
    ///
    /// A read that a provider refused halves its step's batch, and the step goes on in a later
    /// poll from where it stopped. A walk-back goes on from the lowest height it found replaced.
    pub async fn poll(&mut self) -> Result<Polled, ReaderError> {
        self.disagreed.clear();
        self.levels = LevelRead::NotRead;
        let polled = self.poll_once().await;
        self.count_null_headers();
        self.batches.end_poll();
        match polled {
            Ok(polled) => Ok(polled),
            Err(Stop::Waited(statement)) => {
                raise(&Alert::LockTimeout {
                    chain: self.chain,
                    waited: statement,
                });
                Ok(Polled::Idle)
            }
            Err(Stop::RowsChanged) => Ok(Polled::Behind),
            Err(Stop::Error(error)) => Err(error),
        }
    }

    /// Runs one database step on the reader's connection through [`bounded`]. A step that runs
    /// out of time raises `database_step_timeout`, closes the connection, which ends the session
    /// and so frees the chain's lock, and stops the reader. A write whose session does not hold
    /// the chain's lock ([`store::begin_write`]) stops the reader with `LockNotHeld`.
    async fn step<T>(
        &mut self,
        waited: Waited,
        step: impl AsyncFnOnce(&mut PgConnection) -> Result<T, sqlx::Error>,
    ) -> Result<T, Stop> {
        let chain = self.chain;
        let Some(conn) = self.conn.as_deref_mut() else {
            return Err(ReaderError::Closed { chain: chain.get() }.into());
        };
        let result = bounded(conn, step).await;
        match result {
            Ok(Err(error)) if store::is_lock_not_held(&error) => {
                Err(ReaderError::LockNotHeld { chain: chain.get() }.into())
            }
            Ok(result) => result.waited(waited),
            Err(OutOfTime) => {
                self.conn = None;
                raise(&Alert::DatabaseStepTimeout { chain, waited });
                Err(ReaderError::DatabaseStepTimedOut {
                    chain: chain.get(),
                    waited: waited.as_str(),
                }
                .into())
            }
        }
    }

    async fn poll_once(&mut self) -> Result<Polled, Stop> {
        let chain = self.chain;
        let Some(contracts) = self
            .step(Waited::ContractRows, async |conn| {
                store::contracts(conn, chain).await
            })
            .await?
        else {
            return Ok(Polled::Idle);
        };
        let tip = self
            .step(Waited::StoredBlocks, async |conn| {
                store::tip(conn, chain).await
            })
            .await?;
        self.check().await?;
        let Some(heads) = self.both(Provider::head).await else {
            return Ok(Polled::Idle);
        };
        let progress = self.advance(&contracts, tip, heads).await?;
        let ahead = heads.primary.max(heads.secondary);
        // The first block the reader has not stored.
        let next = tip.map_or(contracts.lowest_deployed_block, |tip| tip.number + 1);
        let far_behind = ahead >= next.saturating_add(MAX_BLOCKS_PER_POLL);
        let below_tip = tip.is_some_and(|tip| ahead < tip.number);
        if progress.stored == 0 && (far_behind || below_tip) {
            raise(&Alert::ReaderStalled {
                chain,
                tip: tip.map(|tip| tip.number),
                primary_head: heads.primary,
                secondary_head: heads.secondary,
            });
        }
        self.recheck(&contracts).await?;
        let highest = progress.last.or(tip.map(|tip| tip.number));
        self.settle(&contracts, highest).await?;
        Ok(progress.polled)
    }

    /// Each provider's numbers for the `safe` and the `finalized` level, read once per poll at its
    /// first use. `None` when a provider failed this poll's read, whose alert it raised then.
    async fn read_levels(&mut self) -> Option<Pair<Levels>> {
        match self.levels {
            LevelRead::Read(read) => return Some(read),
            LevelRead::Failed => return None,
            LevelRead::NotRead => {}
        }
        let read = self.both(Provider::levels).await;
        self.levels = read.map_or(LevelRead::Failed, LevelRead::Read);
        read
    }

    /// The [`lower`] of the two providers' numbers for each level, read once per poll.
    async fn levels(&mut self) -> Option<Levels> {
        self.read_levels().await.map(lower)
    }

    /// The check of every poll: applies at most `MAX_RECORDS_PER_CHECK` live payment records that
    /// are not applied, from where the last check stopped, in a transaction of its own, and
    /// starts over from the first record once it reaches the last. A record whose order id was
    /// unknown is applied here once its order row appears.
    async fn check(&mut self) -> Result<(), Stop> {
        let chain = self.chain;
        let after = self.checked;
        let limit = i64::from(MAX_RECORDS_PER_CHECK);
        let (alerts, next) = self
            .step(Waited::Records, async |conn| {
                let mut tx = store::begin_write(conn, chain).await?;
                let records = store::unapplied(&mut tx, chain, after, limit).await?;
                let next = match records.last() {
                    Some(last) if records.len() == MAX_RECORDS_PER_CHECK as usize => (
                        i64::try_from(last.0.block_number).unwrap_or(i64::MAX),
                        i64::try_from(last.0.log_index).unwrap_or(i64::MAX),
                    ),
                    Some(_) | None => CHECK_START,
                };
                let pending: Vec<Pending> = records
                    .into_iter()
                    .map(|(record, block_time)| Pending {
                        record,
                        new: false,
                        block_time,
                    })
                    .collect();
                let mut alerts = Vec::new();
                orders::apply_records(&mut tx, chain, &pending, &mut alerts).await?;
                tx.commit().await?;
                Ok((alerts, next))
            })
            .await?;
        self.checked = next;
        alerts.iter().for_each(raise);
        Ok(())
    }

    /// The part of a poll after the heads: reads from the stored tip up to the lower head and
    /// stores what both providers agree on, or recovers from a reorg.
    async fn advance(
        &mut self,
        contracts: &Contracts,
        tip: Option<Tip>,
        heads: Pair<u64>,
    ) -> Result<Progress, Stop> {
        let chain = self.chain;
        let head = heads.primary.min(heads.secondary);
        // With a stored tip, the poll reads the tip's block again, or the head's block when a
        // provider's head is below the tip, and compares it with the stored hash at that height.
        let from = match tip {
            Some(tip) => tip.number.min(head),
            None => contracts.lowest_deployed_block,
        };
        if from > head {
            return Ok(Progress::NONE);
        }
        // A batch of n reads n blocks the reader has not stored, beside the stored tip it reads
        // again, so the smallest batch still stores a new block. A read stays within
        // `MAX_BLOCKS_PER_POLL` blocks.
        let batch = self.batches.blocks.get();
        let count = match tip {
            Some(_) => batch.saturating_add(1).min(MAX_BLOCKS_PER_POLL),
            None => batch,
        };
        let to = last_block(from, count, head);
        let Some(views) = self
            .batched(&self.batches.blocks, |p| p.blocks(from, to, contracts))
            .await
        else {
            return Ok(Progress::NONE);
        };
        let agreed = self.agreed(views);
        let Some(tip) = tip else {
            return self.store_new(agreed, None, contracts, to, head).await;
        };
        let Some(first_hash) = agreed.first().map(|block| block.hash) else {
            return Ok(Progress::NONE);
        };
        let stored = if from == tip.number {
            Some(tip.hash)
        } else {
            self.step(Waited::StoredBlocks, async |conn| {
                store::hashes(conn, chain, from, from).await
            })
            .await?
            .pop()
            .flatten()
        };
        match stored {
            // Both providers hold the stored block at `from`. Below the tip, a provider lags.
            Some(hash) if hash == first_hash => {
                let new: Vec<BlockFacts> = agreed
                    .into_iter()
                    .filter(|block| block.number > tip.number)
                    .collect();
                // Both providers name another parent for the block after the tip.
                if new
                    .first()
                    .is_some_and(|block| block.parent_hash != tip.hash)
                {
                    return self.recover(tip.number + 1, head, tip, contracts).await;
                }
                self.store_new(new, Some(tip.hash), contracts, to, head)
                    .await
            }
            Some(_) => self.recover(from, head, tip, contracts).await,
            // A provider's head is below the lowest stored block: it lags.
            None => Ok(Progress::NONE),
        }
    }

    /// Stores the leading blocks of `blocks` that each name the block before them, the first
    /// `parent`, as their parent, each in a transaction of its own, in order, and remembers each
    /// whose log answer may lack a payment for a recheck. The next poll reads the first block it
    /// did not store again.
    async fn store_new(
        &mut self,
        blocks: Vec<BlockFacts>,
        parent: Option<B256>,
        contracts: &Contracts,
        to: u64,
        head: u64,
    ) -> Result<Progress, Stop> {
        let blocks = linked(blocks, parent);
        for block in &blocks {
            let stored = std::slice::from_ref(block);
            self.write(None, stored, contracts, block.number).await?;
            self.remember(stored, contracts);
        }
        Ok(Progress::stored(&blocks, to, head))
    }

    /// Both providers replaced the stored block at `replaced`, or name another parent for the
    /// block there when it is the height after the tip. Walks back from the height below it to
    /// the split point and, in one transaction, deletes the stored blocks above the split point
    /// and stores at most a batch of blocks of the new chain after it, as far as both
    /// providers agree on them. The stored chain is then a prefix of the new chain, and the polls
    /// after it store the rest as usual.
    async fn recover(
        &mut self,
        replaced: u64,
        head: u64,
        tip: Tip,
        contracts: &Contracts,
    ) -> Result<Progress, Stop> {
        let chain = self.chain;
        let Some(Levels { finalized, .. }) = self.levels().await else {
            return Ok(Progress::NONE);
        };
        let lowest = self
            .step(Waited::StoredBlocks, async |conn| {
                store::lowest(conn, chain).await
            })
            .await?
            .unwrap_or(tip.number);
        // The walk-back never goes below the finalized block. Both providers returning the stored
        // hash at the finalized number make it the split point. Another hash there stops the
        // reader, as no split point is left above it.
        let floor = lowest.max(finalized);
        // The first height the new chain replaces, and the hash its block names as parent.
        let (start, parent) = match self.split_point(replaced, floor, tip).await? {
            Walk::Split(split) => (split.number + 1, Some(split.hash)),
            Walk::Interrupted => return Ok(Progress::NONE),
            // Every stored block is above the finalized block and replaced, so the whole stored
            // chain is replaced from its lowest block.
            Walk::NotFound if lowest > finalized => (lowest, None),
            Walk::NotFound => {
                raise(&Alert::FinalizedBlockReplaced {
                    chain,
                    finalized,
                    tip: tip.number,
                });
                return Err(ReaderError::FinalizedBlockReplaced {
                    chain: chain.get(),
                    finalized,
                    tip: tip.number,
                }
                .into());
            }
        };
        let to = last_block(start, self.batches.blocks.get(), head);
        let Some(views) = self
            .batched(&self.batches.blocks, |p| p.blocks(start, to, contracts))
            .await
        else {
            return Ok(Progress::NONE);
        };
        let new_chain = linked(self.agreed(views), parent);
        self.write(Some(start), &new_chain, contracts, start)
            .await?;
        self.remember(&new_chain, contracts);
        Ok(Progress::stored(&new_chain, to, head))
    }

    /// Goes down from the height below `replaced` to `floor`, a batch of heights per read, to the
    /// highest height whose stored hash equals the hash both providers return.
    ///
    /// A walk-back goes on in the next poll from the lowest height it found replaced, while the
    /// stored tip is `tip` and that height lies above `floor`: after an interruption, and after a
    /// split point whose recovery read failed. That height is
    /// read again first. A height found below it is the split point only because the height above
    /// it, read in the same poll, holds another block: two linked chains that hold the same block
    /// at one height hold the same blocks below it. When the height read again holds the stored
    /// block, the heights above it may too, so the walk-back ends interrupted and starts over from
    /// `replaced` in the next poll.
    async fn split_point(&mut self, replaced: u64, floor: u64, tip: Tip) -> Result<Walk, Stop> {
        let chain = self.chain;
        let resumed = self
            .walked
            .take()
            .filter(|walked| walked.tip == tip && walked.lowest > floor && walked.lowest < replaced)
            .map(|walked| walked.lowest);
        // The lowest height known to hold a replaced block, and the height above the next read.
        let mut lowest = resumed.unwrap_or(replaced);
        let mut above = resumed.map_or(replaced, |lowest| lowest + 1);
        while above > floor {
            let high = above - 1;
            let low = floor.max(high.saturating_sub(self.batches.blocks.get().saturating_sub(1)));
            let stored = self
                .step(Waited::StoredBlocks, async |conn| {
                    store::hashes(conn, chain, low, high).await
                })
                .await?;
            let numbers: Vec<u64> = (low..=high).collect();
            let asked = numbers.as_slice();
            let interrupted = Walked { tip, lowest };
            // The heights are of the one stored chain, so a height a provider failed interrupts
            // the walk, as a failed batch does.
            let Some(read) = self
                .batched(&self.batches.blocks, |p| async move {
                    p.hashes(asked)
                        .await?
                        .into_iter()
                        .collect::<Result<Vec<_>, _>>()
                })
                .await
            else {
                self.walked = Some(interrupted);
                return Ok(Walk::Interrupted);
            };
            for (offset, stored) in stored.into_iter().enumerate().rev() {
                let number = low + offset as u64;
                let (Some(Some(primary)), Some(Some(secondary))) =
                    (read.primary.get(offset), read.secondary.get(offset))
                else {
                    self.walked = Some(interrupted);
                    return Ok(Walk::Interrupted);
                };
                if primary != secondary {
                    self.disagree(number, *primary, *secondary);
                    self.walked = Some(interrupted);
                    return Ok(Walk::Interrupted);
                }
                if stored == Some(*primary) {
                    if resumed == Some(number) {
                        return Ok(Walk::Interrupted);
                    }
                    self.walked = Some(Walked {
                        tip,
                        lowest: number + 1,
                    });
                    return Ok(Walk::Split(Tip {
                        number,
                        hash: *primary,
                    }));
                }
            }
            above = low;
            lowest = low;
        }
        Ok(Walk::NotFound)
    }

    /// Runs one write transaction. First it reads the checkout contract rows and token rows, and
    /// stores nothing when they are not `contracts`, the rows the log requests of `blocks` named.
    /// A recovery, with `replace_from` set, then marks every live payment record of the stored
    /// blocks from `replace_from` up dropped and deletes those blocks. Then it stores `blocks` in
    /// order, each with its payment records, without applying them. Then it decides each order
    /// whose terms a dropped record carries, once. Then it applies every stored record that is new
    /// or live again, in block and log order. Nothing of it is visible before all of it is. When a
    /// statement waits `LOCK_TIMEOUT` for a lock, the transaction stores nothing and the poll ends
    /// with an alert that names `number`.
    async fn write(
        &mut self,
        replace_from: Option<u64>,
        blocks: &[BlockFacts],
        contracts: &Contracts,
        number: u64,
    ) -> Result<(), Stop> {
        let chain = self.chain;
        let written = self
            .step(Waited::Write { number }, async |conn| {
                let mut tx = store::begin_write(conn, chain).await?;
                let rows = store::contracts(&mut tx, chain).await?;
                if !rows.is_some_and(|rows| rows.same_rows(contracts)) {
                    tx.rollback().await?;
                    return Ok(Written::RowsChanged);
                }
                let mut alerts = Vec::new();
                let mut dropped = Vec::new();
                if let Some(from) = replace_from {
                    dropped = store::drop_records(&mut tx, chain, from).await?;
                    store::delete_from(&mut tx, chain, from).await?;
                }
                let mut pending = Vec::new();
                for block in blocks {
                    store::store_block(&mut tx, chain, block).await?;
                    pending.extend(
                        orders::store_records(
                            &mut tx,
                            chain,
                            block,
                            &contracts.checkouts,
                            &mut alerts,
                        )
                        .await?,
                    );
                }
                let finalized = orders::settle_drops(&mut tx, chain, &dropped, &mut alerts).await?;
                if !finalized.is_empty() {
                    tx.rollback().await?;
                    return Ok(Written::FinalizedDrops(finalized));
                }
                orders::apply_records(&mut tx, chain, &pending, &mut alerts).await?;
                tx.commit().await?;
                Ok(Written::Committed(alerts))
            })
            .await?;
        match written {
            Written::Committed(alerts) => {
                alerts.iter().for_each(raise);
                Ok(())
            }
            Written::FinalizedDrops(drops) => self.stop_at_finalized_drops(drops, number).await,
            Written::RowsChanged => Err(Stop::RowsChanged),
        }
    }

    /// The grid's finalized/b cell: a recovery dropped the payment record of finalized orders, so
    /// it stored nothing. Records each such event in the order history in a transaction of its
    /// own, raises the alerts, and stops the reader.
    async fn stop_at_finalized_drops(
        &mut self,
        drops: Vec<FinalizedDrop>,
        number: u64,
    ) -> Result<(), Stop> {
        let chain = self.chain;
        let alerts = self
            .step(Waited::Write { number }, async |conn| {
                let mut tx = store::begin_write(conn, chain).await?;
                let mut alerts = Vec::new();
                for drop in &drops {
                    orders::record_finalized_drop(&mut tx, chain, *drop, &mut alerts).await?;
                }
                tx.commit().await?;
                Ok(alerts)
            })
            .await?;
        alerts.iter().for_each(raise);
        for drop in &drops {
            raise(&Alert::FinalizedPaymentReplaced {
                chain,
                order: drop.order,
                record: drop.record,
            });
        }
        Err(ReaderError::FinalizedPaymentReplaced {
            chain: chain.get(),
            orders: drops.iter().map(|drop| drop.order).collect(),
        }
        .into())
    }

    /// Counts this poll's header answers of each provider into `null_header_polls`, and raises
    /// `provider_null_headers` for a provider whose count reaches `NULL_HEADER_ALERT_POLLS`.
    fn count_null_headers(&mut self) {
        for (provider, polls) in [
            (&self.providers.primary, &mut self.null_header_polls.primary),
            (
                &self.providers.secondary,
                &mut self.null_header_polls.secondary,
            ),
        ] {
            match provider.take_header_answers() {
                HeaderAnswers::Null => {
                    *polls = polls.saturating_add(1);
                    if *polls == NULL_HEADER_ALERT_POLLS {
                        raise(&Alert::ProviderNullHeaders {
                            chain: self.chain,
                            provider: provider.name,
                            polls: *polls,
                        });
                    }
                }
                HeaderAnswers::Answered => *polls = 0,
                HeaderAnswers::NotAsked => {}
            }
        }
    }

    /// Runs `call`, a read whose size `batch` bounds, on both providers at once, as
    /// [`ChainReader::both`] does, and notes in `batch` whether it passed. A read that fails, or
    /// that a provider refused in part, has not passed.
    async fn batched<'a, T, F>(
        &'a self,
        batch: &Batch,
        call: impl Fn(&'a Provider) -> F,
    ) -> Option<Pair<T>>
    where
        F: Future<Output = Result<T, ProviderError>>,
    {
        let providers = [&self.providers.primary, &self.providers.secondary];
        for provider in providers {
            provider.take_refused();
        }
        let read = self.both(call).await;
        let refused = providers.map(Provider::take_refused).contains(&true);
        if read.is_none() || refused {
            batch.failed();
        } else {
            batch.passed();
        }
        read
    }

    /// Runs `call` on both providers at once. When one fails, raises its alert and returns `None`.
    async fn both<'a, T, F>(&'a self, call: impl Fn(&'a Provider) -> F) -> Option<Pair<T>>
    where
        F: Future<Output = Result<T, ProviderError>>,
    {
        let (primary, secondary) = tokio::join!(
            call(&self.providers.primary),
            call(&self.providers.secondary)
        );
        match (primary, secondary) {
            (Ok(primary), Ok(secondary)) => Some(Pair { primary, secondary }),
            (primary, secondary) => {
                for (provider, failed) in [
                    (ProviderName::Primary, primary.err()),
                    (ProviderName::Secondary, secondary.err()),
                ] {
                    if let Some(error) = failed {
                        self.unreachable(provider, &error);
                    }
                }
                None
            }
        }
    }

    /// `provider`'s answer to one item of a batch whose items stand alone, or `None` after
    /// `provider_unreachable` for an item the provider failed.
    fn answered<T>(&self, provider: ProviderName, answer: Result<T, ProviderError>) -> Option<T> {
        answer
            .map_err(|error| self.unreachable(provider, &error))
            .ok()
    }

    /// Raises `provider_unreachable` for `provider`'s `error`.
    fn unreachable(&self, provider: ProviderName, error: &ProviderError) {
        raise(&Alert::ProviderUnreachable {
            chain: self.chain,
            provider,
            error: error.to_string(),
        });
    }

    /// The blocks both providers agree on. A disagreement raises its alert.
    fn agreed(&mut self, views: Pair<Vec<BlockFacts>>) -> Vec<BlockFacts> {
        let (agreed, conflict) = agree(views.primary, views.secondary);
        if let Some(conflict) = conflict {
            self.disagree(
                conflict.number,
                conflict.primary_hash,
                conflict.secondary_hash,
            );
        }
        agreed
    }

    /// Raises `providers_disagree` for block `number`, once per poll: a recovery reads some
    /// blocks twice.
    fn disagree(&mut self, number: u64, primary_hash: B256, secondary_hash: B256) {
        if self.disagreed.contains(&number) {
            return;
        }
        self.disagreed.push(number);
        raise(&Alert::ProvidersDisagree {
            chain: self.chain,
            number,
            primary_hash,
            secondary_hash,
        });
    }
}
