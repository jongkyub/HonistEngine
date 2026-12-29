//! The steps of a poll at the `safe` and the `finalized` level, after the poll's blocks: the order
//! id used with other terms (fact d), the expiry for the deadline (fact c), the mark of a checkout
//! contract retired on chain, finality (fact e), and the prune. Each step makes its provider calls
//! first, with no transaction open, then writes in one transaction of its own (`crate::settle`).
//! Before them the poll raises `level_behind` for a level whose number stopped rising.

use std::collections::BTreeMap;

use alloy_primitives::{Address, B256};
use honist_checkout::OrderId;

use super::{Batch, ChainReader, ReaderError, Stop, lower};
use crate::alert::{Alert, Level, Step, Waited, raise};
use crate::facts::BlockFacts;
use crate::provider::{CallAnswer, Levels, Pair, ProviderName, Refetch, window_count};
use crate::store::{
    self, CHECK_START, CheckoutRow, Contracts, EXPIRY_START, SafeBlock, UnsafeOrder, Waiting,
};
use crate::{
    MAX_FINALIZED_LAG_BLOCKS, MAX_ORDERS_PER_STEP, MAX_PRUNED_PER_POLL,
    MAX_REFETCH_ORDERS_PER_POLL, MAX_REFETCH_WINDOWS_PER_POLL, MAX_SAFE_LAG_BLOCKS, settle,
};

/// Whether both providers return the stored hash at the usable safe block's number. The two
/// headers alone decide it: no `retired()` answer does.
#[derive(Debug)]
enum Held {
    /// With each provider's answer to `retired()` of each checkout contract row read at that hash,
    /// in the rows' order.
    Both(Pair<Vec<CallAnswer<bool>>>),
    /// A provider lacks the block, failed, or returns another hash.
    Not,
}

/// Whether the second fetch of one poll takes one more order, whose range needs `needs` windows,
/// after `orders` orders whose ranges need `windows` windows in all, with the expiry step's batch
/// of `batch`. The windows stay within the lower of `MAX_REFETCH_WINDOWS_PER_POLL` and that batch.
/// The first order of a poll is always taken, so an order whose range alone needs more windows is
/// fetched in a poll of its own.
fn takes(orders: usize, windows: u64, needs: u64, batch: u64) -> bool {
    orders == 0
        || (orders < MAX_REFETCH_ORDERS_PER_POLL
            && windows.saturating_add(needs) <= MAX_REFETCH_WINDOWS_PER_POLL.min(batch))
}

/// The most orders a step at the `safe` or the `finalized` level reads in this poll: the lower of
/// `MAX_ORDERS_PER_STEP` and the step's `batch`, as each order takes one request of a batch.
fn order_limit(batch: &Batch) -> u32 {
    u32::try_from(batch.get()).map_or(MAX_ORDERS_PER_STEP, |batch| batch.min(MAX_ORDERS_PER_STEP))
}

impl ChainReader {
    /// Runs the steps at the `safe` and the `finalized` level, in that order. A level whose lower
    /// number lies too far below `highest`, the highest stored block after the poll's blocks,
    /// raises `level_behind` first, and a lower `safe` number below the lower `finalized` number
    /// raises `safe_below_finalized`.
    pub(super) async fn settle(
        &mut self,
        contracts: &Contracts,
        highest: Option<u64>,
    ) -> Result<(), Stop> {
        let Some(read) = self.read_levels().await else {
            return Ok(());
        };
        if let Some(highest) = highest {
            self.behind(highest, read);
        }
        let levels = lower(read);
        if levels.safe < levels.finalized {
            raise(&Alert::SafeBelowFinalized {
                chain: self.chain,
                safe: levels.safe,
                finalized: levels.finalized,
            });
        }
        self.at_safe(levels, contracts).await?;
        self.at_finalized(levels.finalized).await
    }

    /// Raises `level_behind` for the `safe` level when the highest stored block `tip` lies more than
    /// `MAX_SAFE_LAG_BLOCKS` above the lower of `read`'s two `safe` numbers, and for the
    /// `finalized` level when it lies more than `MAX_FINALIZED_LAG_BLOCKS` above the lower of the
    /// two `finalized` numbers.
    fn behind(&self, tip: u64, read: Pair<Levels>) {
        for (level, bound, primary, secondary) in [
            (
                Level::Safe,
                MAX_SAFE_LAG_BLOCKS,
                read.primary.safe,
                read.secondary.safe,
            ),
            (
                Level::Finalized,
                MAX_FINALIZED_LAG_BLOCKS,
                read.primary.finalized,
                read.secondary.finalized,
            ),
        ] {
            if tip.saturating_sub(primary.min(secondary)) > bound {
                raise(&Alert::LevelBehind {
                    chain: self.chain,
                    level,
                    tip,
                    primary_number: primary,
                    secondary_number: secondary,
                });
            }
        }
    }

    /// Facts d and c and the mark of a retired checkout contract, at the usable safe block: the
    /// stored block at the lower of the lower `safe` number and the stored tip. Both providers
    /// must return its stored hash at its number.
    async fn at_safe(&mut self, levels: Levels, contracts: &Contracts) -> Result<(), Stop> {
        let chain = self.chain;
        let limit = i64::from(MAX_ORDERS_PER_STEP);
        let Some(safe) = self
            .step(Waited::Step(Step::OrderIdUsed), async |conn| {
                store::highest_at_or_below(conn, chain, levels.safe).await
            })
            .await?
        else {
            return Ok(());
        };
        let rows = contracts.rows_asked_at(safe.number);
        let held = self.held_at(safe, &rows).await;
        let used = self
            .step(Waited::Step(Step::OrderIdUsed), async |conn| {
                store::other_terms_records(conn, chain, safe.number, limit).await
            })
            .await?;
        if !used.is_empty() && matches!(held, Held::Both(_)) {
            let alerts = self
                .step(Waited::Step(Step::OrderIdUsed), async |conn| {
                    let mut tx = store::begin_write(conn, chain).await?;
                    let mut alerts = Vec::new();
                    settle::order_id_used(&mut tx, chain, &used, &mut alerts).await?;
                    tx.commit().await?;
                    Ok(alerts)
                })
                .await?;
            alerts.iter().for_each(raise);
        }
        let after = self.expiry_from;
        let due_limit = order_limit(&self.batches.expiry);
        let due = self
            .step(Waited::Step(Step::Expiry), async |conn| {
                store::waiting_orders(conn, chain, safe.time, after, i64::from(due_limit)).await
            })
            .await?;
        if due.is_empty() {
            self.expiry_from = EXPIRY_START;
        } else if matches!(held, Held::Both(_)) {
            self.expire(safe, &due, due_limit, contracts).await?;
        }
        if let Held::Both(retired) = held {
            self.retire(safe, &rows, retired).await?;
        }
        Ok(())
    }

    /// Whether both providers return `safe`'s stored hash at its number, read once per poll with
    /// `retired()` of each row of `rows` at that hash, in one batch per provider. Two different
    /// hashes raise `providers_disagree`. Two equal hashes other than the stored one are a reorg,
    /// which the next poll's blocks recover from. A provider whose batch or header request fails
    /// raises `provider_unreachable`, and the block is not held.
    async fn held_at(&mut self, safe: SafeBlock, rows: &[CheckoutRow]) -> Held {
        let addresses: Vec<Address> = rows.iter().map(|row| row.deployment.contract).collect();
        let Some(read) = self
            .both(|p| p.at_block(safe.number, safe.hash, &addresses))
            .await
        else {
            return Held::Not;
        };
        match (read.primary.hash, read.secondary.hash) {
            (Some(primary), Some(secondary)) if primary != secondary => {
                self.disagree(safe.number, primary, secondary);
                Held::Not
            }
            (Some(primary), Some(_)) if primary == safe.hash => Held::Both(Pair {
                primary: read.primary.retired,
                secondary: read.secondary.retired,
            }),
            _ => Held::Not,
        }
    }

    /// Marks each row of `rows` whose `retired()` both providers answer with true at the usable
    /// safe block `safe`, in `answers`, retired, in a transaction of its own, with an alert for
    /// each row it marked. Two different answers for a row raise `providers_disagree`, and the row
    /// stays as it is. A row with an answer that is not a `bool` stays as it is in this poll, after
    /// the alert [`ChainReader::read_retired`] raises, and the other rows go on.
    async fn retire(
        &mut self,
        safe: SafeBlock,
        rows: &[CheckoutRow],
        answers: Pair<Vec<CallAnswer<bool>>>,
    ) -> Result<(), Stop> {
        let chain = self.chain;
        let mut retired = Vec::new();
        for ((row, primary), secondary) in rows.iter().zip(answers.primary).zip(answers.secondary) {
            let primary = self.read_retired(safe, row, ProviderName::Primary, primary);
            let secondary = self.read_retired(safe, row, ProviderName::Secondary, secondary);
            let (Some(primary), Some(secondary)) = (primary, secondary) else {
                continue;
            };
            if primary != secondary {
                raise(&Alert::ProvidersDisagreeOnRetired {
                    chain,
                    contract_id: row.id,
                    contract: row.deployment.contract,
                    number: safe.number,
                    primary_retired: primary,
                    secondary_retired: secondary,
                });
            } else if primary {
                retired.push(*row);
            }
        }
        if retired.is_empty() {
            return Ok(());
        }
        let alerts = self
            .step(Waited::Step(Step::Retire), async |conn| {
                let mut tx = store::begin_write(conn, chain).await?;
                let mut alerts = Vec::new();
                for row in &retired {
                    if store::retire(&mut tx, row.id).await? {
                        alerts.push(Alert::CheckoutContractRetired {
                            chain,
                            contract_id: row.id,
                            contract: row.deployment.contract,
                            number: safe.number,
                        });
                    }
                }
                tx.commit().await?;
                Ok(alerts)
            })
            .await?;
        alerts.iter().for_each(raise);
        Ok(())
    }

    /// The `bool` of `provider`'s `answer` to `retired()` of `row` at the usable safe block `safe`,
    /// or `None` after its alert: `checkout_contract_unreadable` for an answer that does not decode,
    /// and `provider_unreachable` for a call that failed.
    fn read_retired(
        &self,
        safe: SafeBlock,
        row: &CheckoutRow,
        provider: ProviderName,
        answer: CallAnswer<bool>,
    ) -> Option<bool> {
        match answer {
            CallAnswer::Read(retired) => Some(retired),
            CallAnswer::Unreadable(answer) => {
                raise(&Alert::CheckoutContractUnreadable {
                    chain: self.chain,
                    contract_id: row.id,
                    contract: row.deployment.contract,
                    number: safe.number,
                    provider,
                    answer,
                });
                None
            }
            CallAnswer::Failed(error) => {
                self.unreachable(provider, &error);
                None
            }
        }
    }

    /// The payer of `provider`'s `answer` to `paidBy` of `waiting`'s order id at the usable safe
    /// block `safe`, or `None` after its alert: `stored_payer_unreadable` for an answer that does
    /// not decode, and `provider_unreachable` for a call that failed.
    fn read_payer(
        &self,
        safe: SafeBlock,
        waiting: &Waiting,
        provider: ProviderName,
        answer: CallAnswer<Address>,
    ) -> Option<Address> {
        match answer {
            CallAnswer::Read(payer) => Some(payer),
            CallAnswer::Unreadable(answer) => {
                raise(&Alert::StoredPayerUnreadable {
                    chain: self.chain,
                    order: waiting.order,
                    contract_id: waiting.contract_id,
                    contract: waiting.contract,
                    number: safe.number,
                    provider,
                    answer,
                });
                None
            }
            CallAnswer::Failed(error) => {
                self.unreachable(provider, &error);
                None
            }
        }
    }

    /// Fact c for the orders of `due`, waiting orders whose deadline does not admit the time of
    /// `safe`, read after the expiry step's position. Reads each order's payer from its checkout
    /// contract's `paidBy` at `safe` by hash, from both providers. No payer, or a payer while a
    /// live record of the order id from that contract exists, expires the order. A payer without
    /// such a record means the reader lacks a payment: the second fetch looks for it, and the order
    /// stays waiting unless the payment it stores pays it. The second fetch takes those orders in
    /// turn, as [`takes`] allows. `due` holds at most `limit` orders. Each order's `paidBy` answers stand alone: an order with an
    /// answer that failed or does not decode on either provider stays waiting in this poll, after
    /// the alert [`ChainReader::read_payer`] raises, and the other orders go on. The next poll goes
    /// on from the first order the second fetch left out; when it left none out, after the last
    /// order of a `due` of `limit` orders, or from the first due order.
    async fn expire(
        &mut self,
        safe: SafeBlock,
        due: &[Waiting],
        limit: u32,
        contracts: &Contracts,
    ) -> Result<(), Stop> {
        let chain = self.chain;
        let reads: Vec<(Address, OrderId)> = due
            .iter()
            .map(|waiting| (waiting.contract, waiting.order))
            .collect();
        let Some(payers) = self
            .batched(&self.batches.expiry, |p| p.paid_by(&reads, safe.hash))
            .await
        else {
            return Ok(());
        };
        let mut expiring = Vec::new();
        let mut hidden: Vec<(Waiting, Address)> = Vec::new();
        for ((waiting, primary), secondary) in due.iter().zip(payers.primary).zip(payers.secondary)
        {
            let primary = self.read_payer(safe, waiting, ProviderName::Primary, primary);
            let secondary = self.read_payer(safe, waiting, ProviderName::Secondary, secondary);
            let (Some(primary), Some(secondary)) = (primary, secondary) else {
                continue;
            };
            if primary != secondary {
                raise(&Alert::ProvidersDisagreeOnPayer {
                    chain,
                    order: waiting.order,
                    contract: waiting.contract,
                    block: safe.number,
                    primary_payer: primary,
                    secondary_payer: secondary,
                });
                continue;
            }
            let recorded = primary == Address::ZERO
                || self
                    .step(Waited::Step(Step::Expiry), async |conn| {
                        store::holds_record_of(conn, chain, waiting.order, waiting.contract_id)
                            .await
                    })
                    .await?;
            if recorded {
                expiring.push(waiting.order);
            } else {
                hidden.push((*waiting, primary));
            }
        }
        let turn = self.refetch_turn(safe, &hidden).await?;
        let fetched = self.second_fetch(&turn, contracts).await?;
        let (alerts, stored) = self
            .step(Waited::Step(Step::Expiry), async |conn| {
                let mut tx = store::begin_write(conn, chain).await?;
                let mut alerts = Vec::new();
                let stored = settle::expire(
                    &mut tx,
                    chain,
                    safe.number,
                    &fetched,
                    &contracts.checkouts,
                    &expiring,
                    &mut alerts,
                )
                .await?;
                tx.commit().await?;
                Ok((alerts, stored))
            })
            .await?;
        alerts.iter().for_each(raise);
        for (waiting, payer) in hidden.iter().take(turn.len()) {
            let found = stored.iter().any(|record| {
                record.order_id == waiting.order && record.contract_id == waiting.contract_id
            });
            raise(&Alert::StoredPayerWithoutPaymentEvent {
                chain,
                order: waiting.order,
                contract: waiting.contract,
                payer: *payer,
                safe_block: safe.number,
                found_on_second_fetch: found,
            });
        }
        let left_out = hidden
            .get(turn.len())
            .and_then(|(first, _)| due.iter().position(|waiting| waiting.order == first.order));
        self.expiry_from = match left_out {
            Some(left_out) => left_out
                .checked_sub(1)
                .map_or(self.expiry_from, |handled| due[handled].position()),
            None => match due.last() {
                Some(last) if due.len() == limit as usize => last.position(),
                Some(_) | None => EXPIRY_START,
            },
        };
        Ok(())
    }

    /// The reads of the second fetch for the leading orders of `hidden` that [`takes`] allows in
    /// this poll. The range of each runs from the order's `created_block` to the block before the
    /// first stored block whose time its deadline does not admit, as the contract refuses a payment
    /// in such a block, and never above `safe`.
    async fn refetch_turn(
        &mut self,
        safe: SafeBlock,
        hidden: &[(Waiting, Address)],
    ) -> Result<Vec<Refetch>, Stop> {
        let chain = self.chain;
        let mut turn: Vec<Refetch> = Vec::new();
        let mut windows = 0;
        for (waiting, _) in hidden {
            let (from, deadline) = (waiting.created_block, waiting.deadline);
            let past = self
                .step(Waited::Step(Step::Expiry), async |conn| {
                    store::first_block_past(conn, chain, from, deadline).await
                })
                .await?;
            let to = past.map_or(safe.number, |past| past.saturating_sub(1).min(safe.number));
            let needs = window_count(from, to);
            if !takes(turn.len(), windows, needs, self.batches.expiry.get()) {
                break;
            }
            windows += needs;
            turn.push(Refetch {
                contract: waiting.contract,
                order: waiting.order,
                from,
                to,
            });
        }
        Ok(turn)
    }

    /// The second fetch of each read of `reads`: the `OrderPaid` logs of its checkout contract
    /// whose topic 1 is its order id, over its range, from both providers. Returns the stored
    /// blocks to store the orders' payments from, with their logs: each block that both providers'
    /// searches for an order find, when the two searches find the same blocks, whose stored hash
    /// is the found hash, and whose logs both providers return the same by that hash. Each read
    /// and each block stands alone: a search or a log request that one provider failed leaves only
    /// its order or block out, after `provider_unreachable`, and two different log answers for a
    /// block leave only that block out, after `providers_disagree`.
    async fn second_fetch(
        &mut self,
        reads: &[Refetch],
        contracts: &Contracts,
    ) -> Result<Vec<BlockFacts>, Stop> {
        if reads.is_empty() {
            return Ok(Vec::new());
        }
        let chain = self.chain;
        let Some(answers) = self
            .batched(&self.batches.expiry, |p| p.order_paid_blocks(reads))
            .await
        else {
            return Ok(Vec::new());
        };
        let mut wanted: BTreeMap<u64, B256> = BTreeMap::new();
        for (primary, secondary) in answers.primary.into_iter().zip(answers.secondary) {
            let primary = self.answered(ProviderName::Primary, primary);
            let secondary = self.answered(ProviderName::Secondary, secondary);
            if let (Some(primary), Some(secondary)) = (primary, secondary)
                && !primary.is_empty()
                && primary == secondary
            {
                wanted.extend(primary);
            }
        }
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let numbers: Vec<u64> = wanted.keys().copied().collect();
        let stored = self
            .step(Waited::Step(Step::Expiry), async |conn| {
                store::fingerprints(conn, chain, &numbers).await
            })
            .await?;
        let matching: Vec<BlockFacts> = stored
            .into_iter()
            .filter(|block| wanted.get(&block.number) == Some(&block.hash))
            .collect();
        let Some(views) = self
            .batched(&self.batches.expiry, |p| {
                p.logs_of(matching.clone(), contracts)
            })
            .await
        else {
            return Ok(Vec::new());
        };
        let mut blocks = Vec::new();
        for (primary, secondary) in views.primary.into_iter().zip(views.secondary) {
            let primary = self.answered(ProviderName::Primary, primary);
            let secondary = self.answered(ProviderName::Secondary, secondary);
            let (Some(primary), Some(secondary)) = (primary, secondary) else {
                continue;
            };
            if primary == secondary {
                blocks.push(primary);
            } else {
                self.disagree(primary.number, primary.hash, secondary.hash);
            }
        }
        Ok(blocks)
    }

    /// Fact e and the prune, at the lower `finalized` number `finalized`. Both providers returning
    /// the hash of an `unsafe` order's payment record's block at its number finalizes the order.
    /// Both returning the same other hash there stops the reader: the stored chain is not the
    /// finalized chain. Each block's header answers stand alone: a block whose header request one
    /// provider failed finalizes nothing and stops nothing, after `provider_unreachable`, and the
    /// other blocks go on. The `unsafe` orders are read after the finality step's position, and the
    /// next poll goes on after the last one read, or from the first `unsafe` order once this read
    /// is not full. Then, when both providers return the stored hash at `finalized` itself, deletes
    /// the lowest stored blocks below it.
    async fn at_finalized(&mut self, finalized: u64) -> Result<(), Stop> {
        let chain = self.chain;
        let limit = order_limit(&self.batches.finality);
        let after = self.finality_from;
        let unsafe_orders = self
            .step(Waited::Step(Step::Finality), async |conn| {
                store::unsafe_orders(conn, chain, finalized, after, i64::from(limit)).await
            })
            .await?;
        let next = match unsafe_orders.last() {
            Some(last) if unsafe_orders.len() == limit as usize => last.position,
            Some(_) | None => CHECK_START,
        };
        let prunable = self
            .step(Waited::Step(Step::Prune), async |conn| {
                let lowest = store::lowest(&mut *conn, chain).await?;
                let bound = store::prune_bound(conn, chain).await?;
                let below = bound.map_or(finalized, |bound| bound.min(finalized));
                Ok(lowest.is_some_and(|lowest| lowest < below))
            })
            .await?;
        let stored_at_finalized = if prunable {
            self.step(Waited::Step(Step::Prune), async |conn| {
                store::hashes(conn, chain, finalized, finalized).await
            })
            .await?
            .pop()
            .flatten()
        } else {
            None
        };
        let mut numbers: Vec<u64> = unsafe_orders.iter().map(|order| order.number).collect();
        numbers.extend(stored_at_finalized.map(|_| finalized));
        numbers.sort_unstable();
        numbers.dedup();
        if numbers.is_empty() {
            self.finality_from = next;
            return Ok(());
        }
        let Some(read) = self
            .batched(&self.batches.finality, |p| p.hashes(&numbers))
            .await
        else {
            return Ok(());
        };
        let mut returned = BTreeMap::new();
        for ((number, primary), secondary) in numbers.iter().zip(read.primary).zip(read.secondary) {
            let primary = self.answered(ProviderName::Primary, primary);
            let secondary = self.answered(ProviderName::Secondary, secondary);
            match (primary, secondary) {
                (Some(Some(primary)), Some(Some(secondary))) if primary == secondary => {
                    returned.insert(*number, primary);
                }
                (Some(Some(primary)), Some(Some(secondary))) => {
                    self.disagree(*number, primary, secondary);
                }
                _ => {}
            }
        }
        if let Some(replaced) = unsafe_orders.iter().find(|order| {
            returned
                .get(&order.number)
                .is_some_and(|hash| *hash != order.hash)
        }) {
            raise(&Alert::FinalizedPaymentBlockReplaced {
                chain,
                number: replaced.number,
                order: replaced.order,
                record: replaced.record,
            });
            return Err(ReaderError::PaymentBlockReplaced {
                chain: chain.get(),
                number: replaced.number,
                finalized,
            }
            .into());
        }
        let final_orders: Vec<UnsafeOrder> = unsafe_orders
            .into_iter()
            .filter(|order| returned.get(&order.number) == Some(&order.hash))
            .collect();
        if !final_orders.is_empty() {
            let alerts = self
                .step(Waited::Step(Step::Finality), async |conn| {
                    let mut tx = store::begin_write(conn, chain).await?;
                    let mut alerts = Vec::new();
                    settle::finalize(&mut tx, chain, &final_orders, &mut alerts).await?;
                    tx.commit().await?;
                    Ok(alerts)
                })
                .await?;
            alerts.iter().for_each(raise);
        }
        self.finality_from = next;
        let held = stored_at_finalized.is_some()
            && returned.get(&finalized) == stored_at_finalized.as_ref();
        if held && prunable {
            self.step(Waited::Step(Step::Prune), async |conn| {
                let mut tx = store::begin_write(conn, chain).await?;
                settle::prune(&mut tx, chain, finalized, MAX_PRUNED_PER_POLL).await?;
                tx.commit().await
            })
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A poll's second fetch takes orders in turn while both caps hold, and always its first order.
    #[test]
    fn the_second_fetch_of_a_poll_takes_orders_within_both_caps() {
        let all = MAX_REFETCH_WINDOWS_PER_POLL;
        let last = MAX_REFETCH_ORDERS_PER_POLL - 1;
        assert!(takes(0, 0, 1, all));
        assert!(takes(0, 0, all + 1, all));
        assert!(takes(1, all - 1, 1, all));
        assert!(!takes(1, all - 1, 2, all));
        assert!(!takes(1, all, 1, all));
        assert!(takes(last, 0, 1, all));
        assert!(!takes(MAX_REFETCH_ORDERS_PER_POLL, 0, 1, all));
        assert!(!takes(1, u64::MAX, 1, all));
    }

    /// A smaller batch caps the windows of the second fetch as `MAX_REFETCH_WINDOWS_PER_POLL`
    /// does, and the first order is still always taken.
    #[test]
    fn a_smaller_batch_caps_the_windows_of_the_second_fetch() {
        let batch = 4;
        assert!(takes(0, 0, batch + 1, batch));
        assert!(takes(1, batch - 1, 1, batch));
        assert!(!takes(1, batch - 1, 2, batch));
        assert!(!takes(1, batch, 1, batch));
        assert!(takes(1, 1, 1, MAX_REFETCH_WINDOWS_PER_POLL + 1));
        assert!(!takes(
            1,
            MAX_REFETCH_WINDOWS_PER_POLL,
            1,
            MAX_REFETCH_WINDOWS_PER_POLL + 1
        ));
    }
}
