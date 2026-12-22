//! The recheck of a stored block whose log answer may lack a payment: its `logsBloom` may hold a
//! checkout contract row's address and the `OrderPaid` topic while neither provider's log answer
//! held an `OrderPaid` log of a checkout contract row. A bloom entry is three bits, so a stranger's
//! logs can make any block look like that, and the reader holds no block back for it. It stores
//! the block at once, like any other block, remembers it in memory, and asks both providers for
//! its logs again by its hash at each delay of `LOG_RECHECK_DELAYS`.

use std::time::Instant;

use alloy_primitives::B256;

use super::{ChainReader, Stop};
use crate::alert::{Waited, raise};
use crate::facts::BlockFacts;
use crate::provider::ProviderName;
use crate::store::{self, Contracts};
use crate::{LOG_RECHECK_DELAYS, MAX_RECHECKED_BLOCKS, settle};

/// A stored block the reader asks for again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Remembered {
    number: u64,
    hash: B256,
    /// When the reader first got the log answer that may lack a payment.
    first_read: Instant,
    /// How many delays of `LOG_RECHECK_DELAYS` it was asked at.
    asked: usize,
}

/// The blocks the reader asks for again, oldest first, at most `MAX_RECHECKED_BLOCKS`. Held in
/// memory only, so a restart forgets them.
#[derive(Debug, Default)]
pub(super) struct Rechecks(Vec<Remembered>);

impl Rechecks {
    /// Remembers block `number` with hash `hash`, whose log answer the reader got at `now`. When the
    /// list is full, it forgets the oldest block.
    pub(super) fn remember(&mut self, number: u64, hash: B256, now: Instant) {
        if self.0.len() >= MAX_RECHECKED_BLOCKS {
            self.0.remove(0);
        }
        self.0.push(Remembered {
            number,
            hash,
            first_read: now,
            asked: 0,
        });
    }

    /// The number and hash of each remembered block whose next delay has passed at `now`, oldest
    /// first and at most `limit`, each of which counts as asked at that delay. A block left out is
    /// due again at the next call. A block asked at the last delay is forgotten.
    fn due(&mut self, now: Instant, limit: usize) -> Vec<(u64, B256)> {
        let mut due = Vec::new();
        for block in &mut self.0 {
            if due.len() == limit {
                break;
            }
            let elapsed = now.saturating_duration_since(block.first_read);
            if LOG_RECHECK_DELAYS
                .get(block.asked)
                .is_some_and(|delay| elapsed >= *delay)
            {
                block.asked += 1;
                due.push((block.number, block.hash));
            }
        }
        self.0
            .retain(|block| block.asked < LOG_RECHECK_DELAYS.len());
        due
    }

    fn forget(&mut self, hash: B256) {
        self.0.retain(|block| block.hash != hash);
    }
}

impl ChainReader {
    /// Remembers each block of `stored`, just stored, whose `logsBloom` may hold an `OrderPaid` log
    /// of a checkout contract row that its logs lack.
    pub(super) fn remember(&mut self, stored: &[BlockFacts], contracts: &Contracts) {
        let now = Instant::now();
        for block in stored {
            if contracts.lacks_payment_log(block) {
                self.rechecks.remember(block.number, block.hash, now);
            }
        }
    }

    /// Asks both providers again for the logs of each remembered block whose next delay has
    /// passed, by its hash, in one batch per provider of at most the recheck's batch, oldest first;
    /// the next poll asks for the rest. A block whose number holds another stored
    /// hash, or none, was replaced by a reorg, and the reader forgets it unasked. When both
    /// providers return the same logs for a block and they hold an `OrderPaid` log of a checkout
    /// contract row, the reader stores the block's missing payment records in a transaction of its
    /// own, applies them, and forgets the block. Each block's answers stand alone: a block whose
    /// log request one provider failed stores nothing, after `provider_unreachable`, and the other
    /// blocks go on.
    pub(super) async fn recheck(&mut self, contracts: &Contracts) -> Result<(), Stop> {
        let limit = usize::try_from(self.batches.recheck.get()).unwrap_or(usize::MAX);
        let due = self.rechecks.due(Instant::now(), limit);
        if due.is_empty() {
            return Ok(());
        }
        let chain = self.chain;
        let numbers: Vec<u64> = due.iter().map(|(number, _)| *number).collect();
        let stored = self
            .step(Waited::StoredBlocks, async |conn| {
                store::fingerprints(conn, chain, &numbers).await
            })
            .await?;
        let asked: Vec<BlockFacts> = stored
            .into_iter()
            .filter(|block| due.contains(&(block.number, block.hash)))
            .collect();
        for (_, hash) in &due {
            if !asked.iter().any(|block| block.hash == *hash) {
                self.rechecks.forget(*hash);
            }
        }
        if asked.is_empty() {
            return Ok(());
        }
        let Some(views) = self
            .batched(&self.batches.recheck, |p| {
                p.logs_of(asked.clone(), contracts)
            })
            .await
        else {
            return Ok(());
        };
        let mut found: Vec<BlockFacts> = Vec::new();
        for (primary, secondary) in views.primary.into_iter().zip(views.secondary) {
            let primary = self.answered(ProviderName::Primary, primary);
            let secondary = self.answered(ProviderName::Secondary, secondary);
            if let (Some(primary), Some(secondary)) = (primary, secondary)
                && primary == secondary
                && contracts.holds_payment_log(&primary)
            {
                found.push(primary);
            }
        }
        let Some(number) = found.first().map(|block| block.number) else {
            return Ok(());
        };
        let alerts = self
            .step(Waited::Write { number }, async |conn| {
                let mut tx = store::begin_write(conn, chain).await?;
                let mut alerts = Vec::new();
                settle::store_found(&mut tx, chain, &found, &contracts.checkouts, &mut alerts)
                    .await?;
                tx.commit().await?;
                Ok(alerts)
            })
            .await?;
        for block in &found {
            self.rechecks.forget(block.hash);
        }
        alerts.iter().for_each(raise);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alloy_primitives::{Address, Bloom, BloomInput, Bytes};
    use honist_checkout::{CheckoutDeployment, ORDER_PAID_TOPIC0};

    use super::*;
    use crate::facts::ChainLog;
    use crate::store::CheckoutRow;

    const HASH: B256 = B256::repeat_byte(0x11);
    /// Less than any gap between two delays of `LOG_RECHECK_DELAYS`.
    const JUST: Duration = Duration::from_millis(1);

    /// A remembered block is asked once at each delay, at the first look on or after it, never
    /// before it, and never after the last one.
    #[test]
    fn a_block_is_asked_once_at_each_delay_and_never_after_the_last() {
        let start = Instant::now();
        let mut rechecks = Rechecks::default();
        rechecks.remember(7, HASH, start);
        assert_eq!(rechecks.due(start, MAX_RECHECKED_BLOCKS), vec![]);
        for delay in LOG_RECHECK_DELAYS {
            assert_eq!(
                rechecks.due(start + delay - JUST, MAX_RECHECKED_BLOCKS),
                vec![],
                "{delay:?}"
            );
            assert_eq!(
                rechecks.due(start + delay, MAX_RECHECKED_BLOCKS),
                vec![(7, HASH)],
                "{delay:?}"
            );
            assert_eq!(
                rechecks.due(start + delay, MAX_RECHECKED_BLOCKS),
                vec![],
                "{delay:?}"
            );
        }
        let last = LOG_RECHECK_DELAYS[LOG_RECHECK_DELAYS.len() - 1];
        assert_eq!(
            rechecks.due(start + last * 10, MAX_RECHECKED_BLOCKS),
            vec![]
        );
        assert_eq!(rechecks.0, vec![]);
    }

    /// A list of `MAX_RECHECKED_BLOCKS` blocks forgets its oldest block for a new one.
    #[test]
    fn a_full_list_forgets_its_oldest_block() {
        let start = Instant::now();
        let mut rechecks = Rechecks::default();
        let count = u64::try_from(MAX_RECHECKED_BLOCKS).expect("count") + 1;
        for number in 0..count {
            rechecks.remember(number, B256::with_last_byte(number as u8), start);
        }
        let asked: Vec<u64> = rechecks
            .due(start + LOG_RECHECK_DELAYS[0], MAX_RECHECKED_BLOCKS)
            .into_iter()
            .map(|(number, _)| number)
            .collect();
        assert_eq!(asked, (1..count).collect::<Vec<_>>());
    }

    /// A call with a smaller limit asks for the oldest due blocks alone, and the blocks it left
    /// out are due at the next call, still at their first delay.
    #[test]
    fn blocks_past_the_limit_stay_due_for_the_next_call() {
        let start = Instant::now();
        let mut rechecks = Rechecks::default();
        for number in 0..3 {
            rechecks.remember(number, B256::with_last_byte(number as u8), start);
        }
        let first = start + LOG_RECHECK_DELAYS[0];
        let numbers = |due: Vec<(u64, B256)>| due.into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        assert_eq!(numbers(rechecks.due(first, 2)), vec![0, 1]);
        assert_eq!(numbers(rechecks.due(first, 2)), vec![2]);
        assert_eq!(numbers(rechecks.due(first, 2)), Vec::<u64>::new());
        let second = start + LOG_RECHECK_DELAYS[1];
        assert_eq!(
            numbers(rechecks.due(second, MAX_RECHECKED_BLOCKS)),
            vec![0, 1, 2]
        );
    }

    const CHAIN: honist_checkout::ChainId = honist_checkout::ChainId::new(84532);
    const CHECKOUT: Address = Address::repeat_byte(0xc0);
    const STRANGER: Address = Address::repeat_byte(0x5e);
    const OTHER_TOPIC: B256 = B256::repeat_byte(0x99);

    /// One checkout contract row, `CHECKOUT`, and no token row.
    fn contracts() -> Contracts {
        Contracts {
            checkouts: vec![CheckoutRow {
                id: 1,
                deployment: CheckoutDeployment {
                    chain_id: CHAIN,
                    contract: CHECKOUT,
                    signer: STRANGER,
                },
                deployed_block: 1,
            }],
            tokens: Vec::new(),
            lowest_deployed_block: 1,
            unretired: vec![1],
        }
    }

    /// A block whose `logsBloom` holds each of `inputs`, with `logs`.
    fn block(inputs: &[&[u8]], logs: Vec<ChainLog>) -> BlockFacts {
        let mut logs_bloom = Bloom::default();
        for input in inputs {
            logs_bloom.accrue(BloomInput::Raw(input));
        }
        BlockFacts {
            number: 10,
            hash: HASH,
            parent_hash: B256::repeat_byte(0xaa),
            time: 1_000,
            logs_bloom,
            logs,
        }
    }

    fn log(address: Address, topic: B256) -> ChainLog {
        ChainLog {
            address,
            topics: vec![topic],
            data: Bytes::new(),
            transaction_hash: B256::repeat_byte(0x01),
            log_index: 0,
        }
    }

    /// The reader remembers a stored block only when its bloom may hold a checkout contract row's
    /// address and the `OrderPaid` topic, and its logs hold no `OrderPaid` log of a row.
    #[test]
    fn a_block_is_remembered_only_with_a_row_address_and_the_payment_topic_in_its_bloom() {
        let contracts = contracts();
        let row = CHECKOUT.as_slice();
        let paid = ORDER_PAID_TOPIC0.as_slice();
        let stranger = STRANGER.as_slice();
        assert!(contracts.lacks_payment_log(&block(&[row, paid], Vec::new())));
        assert!(contracts.lacks_payment_log(&block(
            &[row, paid, stranger],
            vec![log(STRANGER, ORDER_PAID_TOPIC0)]
        )));
        assert!(!contracts.lacks_payment_log(&block(
            &[row, OTHER_TOPIC.as_slice()],
            vec![log(CHECKOUT, OTHER_TOPIC)]
        )));
        assert!(!contracts.lacks_payment_log(&block(&[stranger, paid], Vec::new())));
        assert!(
            !contracts
                .lacks_payment_log(&block(&[row, paid], vec![log(CHECKOUT, ORDER_PAID_TOPIC0)]))
        );
    }
}
