//! The transactions of the steps at the `safe` and the `finalized` level. Each runs after its
//! step's provider calls, re-reads each order under the lock of its row, and changes it through
//! the one write path.

use honist_checkout::{ChainId, OrderId};
use honist_order::OrderStatus;
use sqlx::{Postgres, Transaction};

use crate::alert::Alert;
use crate::facts::BlockFacts;
use crate::orders;
use crate::payments::PaymentFact;
use crate::store::{self, CheckoutRow, RecordRow, UnsafeOrder};
use crate::write::Fact;

/// Fact d: applies each record of `records`, a live record of an order's own checkout contract
/// with other terms in a block at or below the usable safe block, to its order, and marks it
/// applied. A record dropped or applied since it was read is left as it is.
pub(crate) async fn order_id_used(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    records: &[RecordRow],
    alerts: &mut Vec<Alert>,
) -> Result<(), sqlx::Error> {
    for record in records {
        if !store::is_pending(tx, record.id).await? {
            continue;
        }
        if let Some(order) = store::order_locked(tx, record.order_id).await? {
            let fact = Fact::Payment(&PaymentFact::OrderIdUsed, record);
            orders::apply(tx, chain, &order, fact, alerts).await?;
        }
        store::mark_applied(tx, record.id).await?;
    }
    Ok(())
}

/// Stores the payment records of `found`, stored blocks read again with their logs by their stored
/// hashes, and applies the new ones, so an order they pay is no longer waiting. Returns the records
/// it stored, new or live again. The second fetch and the recheck of a block whose log answer may
/// lack a payment both store through here.
pub(crate) async fn store_found(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    found: &[BlockFacts],
    checkouts: &[CheckoutRow],
    alerts: &mut Vec<Alert>,
) -> Result<Vec<RecordRow>, sqlx::Error> {
    let mut pending = Vec::new();
    for block in found {
        pending.extend(orders::store_records(tx, chain, block, checkouts, alerts).await?);
    }
    orders::apply_records(tx, chain, &pending, alerts).await?;
    Ok(pending.into_iter().map(|pending| pending.record).collect())
}

/// Fact c: first stores the payment records of `found`, the stored blocks the second fetch found
/// a payment in, through [`store_found`]. Then moves each order of `due` whose deadline does not
/// admit the time of the usable safe block `safe` to the status the grid names, unless a live
/// record carries its terms. Returns the records it stored.
pub(crate) async fn expire(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    safe: u64,
    found: &[BlockFacts],
    checkouts: &[CheckoutRow],
    due: &[OrderId],
    alerts: &mut Vec<Alert>,
) -> Result<Vec<RecordRow>, sqlx::Error> {
    let stored = store_found(tx, chain, found, checkouts, alerts).await?;
    for &id in due {
        let Some(order) = store::order_locked(tx, id).await? else {
            continue;
        };
        if store::terms_live(tx, &order).await? {
            continue;
        }
        orders::apply(
            tx,
            chain,
            &order,
            Fact::DeadlinePassed { block: safe },
            alerts,
        )
        .await?;
    }
    Ok(stored)
}

/// Fact e: applies finality to each order of `finalized`, whose payment record's block both
/// providers return at its number at or below the lower `finalized` number. An `unsafe` order that
/// points at another record since it was read is left for a later poll.
pub(crate) async fn finalize(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    finalized: &[UnsafeOrder],
    alerts: &mut Vec<Alert>,
) -> Result<(), sqlx::Error> {
    for read in finalized {
        let Some(order) = store::order_locked(tx, read.order).await? else {
            continue;
        };
        if order.status == OrderStatus::Unsafe && order.payment_record_id != Some(read.record) {
            continue;
        }
        let record = store::record(tx, read.record).await?;
        let fact = Fact::Payment(&PaymentFact::Finalized, &record);
        orders::apply(tx, chain, &order, fact, alerts).await?;
    }
    Ok(())
}

/// Deletes the chain's lowest stored blocks below `finalized`, at most `limit` of them, and never
/// a block at or above what [`store::prune_bound`] keeps. Returns how many it deleted.
pub(crate) async fn prune(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    finalized: u64,
    limit: u64,
) -> Result<u64, sqlx::Error> {
    let below = store::prune_bound(tx, chain)
        .await?
        .map_or(finalized, |bound| bound.min(finalized));
    store::prune(tx, chain, below, limit).await
}
