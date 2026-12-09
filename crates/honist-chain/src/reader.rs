//! The chain reader: one per chain, holding the chain's lock on a connection of its own, storing
//! the fingerprint of every block both providers agree on, and recovering from reorgs.

use std::future::Future;

use alloy_primitives::B256;
use honist_checkout::ChainId;
use honist_db::{WorkerConnection, WorkerPool};

use crate::alert::{Alert, Waited, raise};
use crate::facts::{BlockFacts, agree};
use crate::provider::{Endpoints, Pair, Provider, ProviderError, ProviderName};
use crate::store::{self, Contracts, Tip};
use crate::{MAX_BLOCKS_PER_POLL, POLL_INTERVAL};

/// Reads one chain. While it lives, no other reader of the chain can start.
#[derive(Debug)]
pub struct ChainReader {
    chain: ChainId,
    /// Holds the chain's lock for the reader's whole life. Every statement of the reader runs on
    /// it, so a reader that lost its lock has lost its only way to write too.
    conn: WorkerConnection,
    providers: Pair<Provider>,
    /// The blocks the current poll has raised `providers_disagree` for.
    disagreed: Vec<u64>,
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
    /// The poll stored a full range of `MAX_BLOCKS_PER_POLL` blocks and the head is further on.
    Behind,
}

/// What one poll did: what it leaves for the next poll, and how many blocks it stored.
struct Progress {
    polled: Polled,
    stored: usize,
}

impl Progress {
    /// A poll that stored nothing and leaves nothing to read before `POLL_INTERVAL` has passed.
    const NONE: Self = Self {
        polled: Polled::Idle,
        stored: 0,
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
        }
    }
}

/// Why a poll ended early.
enum Stop {
    /// A statement waited `LOCK_TIMEOUT` for a lock: the poll ends with an alert, and the next
    /// poll tries again.
    Waited(Waited),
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
            if store::is_lock_timeout(&error) {
                Stop::Waited(waited)
            } else {
                Stop::Error(error.into())
            }
        })
    }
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
    /// `lock_timeout`, and checks that both providers read `chain`.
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
        store::set_lock_timeout(&mut conn).await?;
        // A session-level lock, held until the connection ends. Postgres keeps this one-key lock
        // apart from the two-key transaction lock that the database's fingerprint checks take
        // (`docs/data-model.md`, appendix), so it never blocks the reader's own writes.
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key)
            .fetch_one(&mut *conn)
            .await?;
        if !locked {
            return Err(StartError::AlreadyRunning { chain: chain.get() });
        }
        let providers = endpoints.connect();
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
            conn,
            providers,
            disagreed: Vec::new(),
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

    /// Reads the head of both providers, then the stored tip's block again and the blocks after
    /// it, and stores each block both providers agree on in a transaction of its own. When both
    /// providers replaced a stored block, it recovers from the reorg instead.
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
    /// alert. The blocks stored before it stay stored.
    pub async fn poll(&mut self) -> Result<Polled, ReaderError> {
        self.disagreed.clear();
        let polled = self.poll_once().await;
        self.settle(polled, Polled::Idle)
    }

    /// The block facts both providers agree on for block `number`, read as a poll reads them,
    /// with the checkout contract and token rows the database holds now. `None` when the chain
    /// has no checkout contract row, or when a provider lacks the block, fails, or disagrees with
    /// the other, or the read of the rows waited too long for a lock, which raises the alert a
    /// poll raises.
    pub async fn block_facts(&mut self, number: u64) -> Result<Option<BlockFacts>, ReaderError> {
        self.disagreed.clear();
        let facts = async {
            let Some(contracts) = store::contracts(&mut self.conn, self.chain)
                .await
                .waited(Waited::ContractRows)?
            else {
                return Ok(None);
            };
            let Some(views) = self.both(|p| p.blocks(number, number, &contracts)).await else {
                return Ok(None);
            };
            Ok(self.agreed(views).pop())
        }
        .await;
        self.settle(facts, None)
    }

    /// The result of a poll or a read for the caller: `waited` when a statement waited too long
    /// for a lock, after the alert.
    fn settle<T>(&self, result: Result<T, Stop>, waited: T) -> Result<T, ReaderError> {
        match result {
            Ok(value) => Ok(value),
            Err(Stop::Waited(statement)) => {
                raise(&Alert::LockTimeout {
                    chain: self.chain,
                    waited: statement,
                });
                Ok(waited)
            }
            Err(Stop::Error(error)) => Err(error),
        }
    }

    async fn poll_once(&mut self) -> Result<Polled, Stop> {
        let chain = self.chain;
        let Some(contracts) = store::contracts(&mut self.conn, chain)
            .await
            .waited(Waited::ContractRows)?
        else {
            return Ok(Polled::Idle);
        };
        let tip = store::tip(&mut self.conn, chain)
            .await
            .waited(Waited::StoredBlocks)?;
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
        Ok(progress.polled)
    }

    /// The part of a poll after the heads: reads from the stored tip up to the lower head and
    /// stores what both providers agree on, or recovers from a reorg.
    async fn advance(
        &mut self,
        contracts: &Contracts,
        tip: Option<Tip>,
        heads: Pair<u64>,
    ) -> Result<Progress, Stop> {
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
        let to = head.min(from.saturating_add(MAX_BLOCKS_PER_POLL - 1));
        let Some(views) = self.both(|p| p.blocks(from, to, contracts)).await else {
            return Ok(Progress::NONE);
        };
        let agreed = self.agreed(views);
        let Some(tip) = tip else {
            return self.store_new(agreed, None, to, head).await;
        };
        let Some(first_hash) = agreed.first().map(|block| block.hash) else {
            return Ok(Progress::NONE);
        };
        let stored = if from == tip.number {
            Some(tip.hash)
        } else {
            store::hashes(&mut self.conn, self.chain, from, from)
                .await
                .waited(Waited::StoredBlocks)?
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
                self.store_new(new, Some(tip.hash), to, head).await
            }
            Some(_) => self.recover(from, head, tip, contracts).await,
            // A provider's head is below the lowest stored block: it lags.
            None => Ok(Progress::NONE),
        }
    }

    /// Stores the leading blocks of `blocks` that each name the block before them, the first
    /// `parent`, as their parent, each in a transaction of its own, in order. The next poll reads
    /// the first block that does not again.
    async fn store_new(
        &mut self,
        blocks: Vec<BlockFacts>,
        parent: Option<B256>,
        to: u64,
        head: u64,
    ) -> Result<Progress, Stop> {
        let blocks = linked(blocks, parent);
        for block in &blocks {
            self.write(None, std::slice::from_ref(block), block.number)
                .await?;
        }
        Ok(Progress::stored(&blocks, to, head))
    }

    /// Both providers replaced the stored block at `replaced`, or name another parent for the
    /// block there when it is the height after the tip. Walks back from the height below it to
    /// the split point and, in one transaction, deletes the stored blocks above the split point
    /// and stores at most `MAX_BLOCKS_PER_POLL` blocks of the new chain after it, as far as both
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
        let Some(finalized) = self.both(Provider::finalized).await else {
            return Ok(Progress::NONE);
        };
        let finalized = finalized.primary.min(finalized.secondary);
        let lowest = store::lowest(&mut self.conn, chain)
            .await
            .waited(Waited::StoredBlocks)?
            .unwrap_or(tip.number);
        // The walk-back never goes to or below the finalized block.
        let floor = lowest.max(finalized.saturating_add(1));
        // The first height the new chain replaces, and the hash its block names as parent.
        let (start, parent) = match self.split_point(replaced, floor).await? {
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
        let to = head.min(start.saturating_add(MAX_BLOCKS_PER_POLL - 1));
        let Some(views) = self.both(|p| p.blocks(start, to, contracts)).await else {
            return Ok(Progress::NONE);
        };
        let new_chain = linked(self.agreed(views), parent);
        self.write(Some(start), &new_chain, start).await?;
        Ok(Progress::stored(&new_chain, to, head))
    }

    /// Goes down from the height below `replaced` to `floor`, `MAX_BLOCKS_PER_POLL` heights per
    /// read, to the highest height whose stored hash equals the hash both providers return.
    async fn split_point(&mut self, replaced: u64, floor: u64) -> Result<Walk, Stop> {
        let mut above = replaced;
        while above > floor {
            let high = above - 1;
            let low = floor.max(high.saturating_sub(MAX_BLOCKS_PER_POLL - 1));
            let stored = store::hashes(&mut self.conn, self.chain, low, high)
                .await
                .waited(Waited::StoredBlocks)?;
            let Some(read) = self.both(|p| p.hashes(low, high)).await else {
                return Ok(Walk::Interrupted);
            };
            for (offset, stored) in stored.into_iter().enumerate().rev() {
                let number = low + offset as u64;
                let (Some(Some(primary)), Some(Some(secondary))) =
                    (read.primary.get(offset), read.secondary.get(offset))
                else {
                    return Ok(Walk::Interrupted);
                };
                if primary != secondary {
                    self.disagree(number, *primary, *secondary);
                    return Ok(Walk::Interrupted);
                }
                if stored == Some(*primary) {
                    return Ok(Walk::Split(Tip {
                        number,
                        hash: *primary,
                    }));
                }
            }
            above = low;
        }
        Ok(Walk::NotFound)
    }

    /// Runs one write transaction: deletes the stored blocks from `replace_from` up when it is
    /// set, then stores `blocks` in order. When a statement waits `LOCK_TIMEOUT` for a lock, the
    /// transaction stores nothing and the poll ends with an alert that names `number`.
    async fn write(
        &mut self,
        replace_from: Option<u64>,
        blocks: &[BlockFacts],
        number: u64,
    ) -> Result<(), Stop> {
        let chain = self.chain;
        async {
            let mut tx = store::begin_write(&mut self.conn).await?;
            if let Some(from) = replace_from {
                store::delete_from(&mut tx, chain, from).await?;
            }
            for block in blocks {
                store::store_block(&mut tx, chain, block).await?;
            }
            tx.commit().await
        }
        .await
        .waited(Waited::Write { number })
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
                        raise(&Alert::ProviderUnreachable {
                            chain: self.chain,
                            provider,
                            error: error.to_string(),
                        });
                    }
                }
                None
            }
        }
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
