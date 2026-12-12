//! Payment records inside the reader's transactions: storing a block's records, applying the live
//! records that are not applied to their orders, and deciding the orders whose records a reorg
//! dropped. Every order change goes through [`crate::write::write`].

use honist_checkout::{ChainId, OrderId};
use sqlx::{Postgres, Transaction};

use crate::alert::{Alert, PaymentAlert};
use crate::facts::BlockFacts;
use crate::payments::{
    BlockLogs, Decision, Meaning, PaymentFact, block_logs, carries_terms, decide, is_late, meaning,
};
use crate::store::{self, CheckoutRow, OrderRow, RecordRow, Stored};
use crate::write::{Cause, Change, Fact, FactAlert, HistoryEvent, Pointer, plan, write};

/// A live payment record that is not applied, whether it was stored for the first time in this
/// transaction, and the time of its block: from the block in hand when the record is stored, and
/// from the block's fingerprint when the check applies it, `None` once the database no longer
/// holds that fingerprint.
#[derive(Clone, Debug)]
pub(crate) struct Pending {
    pub record: RecordRow,
    pub new: bool,
    pub block_time: Option<u64>,
}

/// A finalized order whose payment record a reorg dropped: the grid's finalized/b cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FinalizedDrop {
    pub order: OrderId,
    pub record: i64,
}

/// What one fact did through the one write path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    /// The change is written, or the grid says no change.
    Done,
    /// The order's history already holds the fact's event for the record and the order's status,
    /// written with its alerts when the record was first applied in that status, so nothing is
    /// written and nothing is raised.
    Recorded,
    /// The order no longer has the status and sequence it was read with, so nothing is written.
    NotWritten,
    /// The grid's finalized/b cell: the illegal event is written, and the reader must stop.
    Stops,
}

/// Stores the payment records of `block` and returns the ones to apply, in log order: each new
/// record, and each dropped record that is live again. A record that is live again counts as not
/// applied, and the order whose terms it carries gets a history row for the restore. A checkout
/// contract log that gives no record and is no `Retired` log adds its alert to `alerts`.
pub(crate) async fn store_records(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    block: &BlockFacts,
    checkouts: &[CheckoutRow],
    alerts: &mut Vec<Alert>,
) -> Result<Vec<Pending>, sqlx::Error> {
    let BlockLogs {
        records,
        unreadable,
    } = block_logs(chain, block, checkouts);
    alerts.extend(unreadable);
    let mut pending = Vec::with_capacity(records.len());
    for record in &records {
        let (id, new) = match store::store_record(tx, chain, block, record).await? {
            Stored::New(id) => (id, true),
            Stored::Restored(id) => (id, false),
            Stored::Live => continue,
        };
        let row = RecordRow {
            id,
            contract_id: record.contract_id,
            block_number: block.number,
            log_index: record.log_index,
            transaction: record.transaction,
            order_id: record.payment.order_id,
            payer: record.payment.payer,
            terms_digest: record.terms_digest,
            has_transfer: record.transfer.is_some(),
        };
        if !new {
            record_event(tx, &row, HistoryEvent::RecordRestored).await?;
        }
        pending.push(Pending {
            record: row,
            new,
            block_time: Some(block.time),
        });
    }
    Ok(pending)
}

/// Applies each record of `pending`, in order, by what it means for its order, and marks it
/// applied, except a record whose order id no order holds, which raises its alert when it is new,
/// and a record with the order id used with other terms, which the step of fact d applies once its
/// block is at or below the usable safe block. A paying record
/// past the order's deadline raises its late alert with the event it writes, so a record whose
/// event the order's history already holds raises it no more. A record without its block time
/// gets no late test.
pub(crate) async fn apply_records(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    pending: &[Pending],
    alerts: &mut Vec<Alert>,
) -> Result<(), sqlx::Error> {
    for Pending {
        record,
        new,
        block_time,
    } in pending
    {
        let order = store::order(tx, record.order_id).await?;
        let current = match order.as_ref().and_then(|order| order.payment_record_id) {
            Some(id) => Some(store::record(tx, id).await?),
            None => None,
        };
        match meaning(record, order.as_ref(), current.as_ref()) {
            Meaning::UnknownOrder => {
                if *new {
                    alerts.push(Alert::PaymentForUnknownOrderId(PaymentAlert::of(
                        chain, record,
                    )));
                }
            }
            Meaning::OtherTerms => {}
            Meaning::OtherContract(_) => {
                alerts.push(Alert::KnownOrderIdOnAnotherCheckoutContract(
                    PaymentAlert::of(chain, record),
                ));
                store::mark_applied(tx, record.id).await?;
            }
            Meaning::Fact(order, fact) => {
                let matching = matches!(fact, PaymentFact::Matching | PaymentFact::Second { .. });
                let applied = apply(tx, chain, order, Fact::Payment(&fact, record), alerts).await?;
                match applied {
                    Applied::NotWritten => continue,
                    Applied::Done | Applied::Recorded | Applied::Stops => {}
                }
                if matching
                    && applied != Applied::Recorded
                    && let Some(block_time) = *block_time
                    && is_late(block_time, order)
                {
                    alerts.push(Alert::LatePaymentAfterDeadline {
                        payment: PaymentAlert::of(chain, record),
                        block_time,
                        deadline: order.deadline.unix_seconds(),
                    });
                }
                store::mark_applied(tx, record.id).await?;
            }
        }
    }
    Ok(())
}

/// Decides, once each, every order whose terms a record of `dropped` carries, after the recovery
/// has stored the new chain's records. For an order whose own record is dropped, [`decide`] picks
/// the earliest live record that matches it, or the grid's fact b. Every other dropped record that
/// carries the order's terms gets a history row for the drop and no message. Returns the
/// finalized orders whose own record is dropped: the recovery must store nothing.
pub(crate) async fn settle_drops(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    dropped: &[RecordRow],
    alerts: &mut Vec<Alert>,
) -> Result<Vec<FinalizedDrop>, sqlx::Error> {
    let mut stops = Vec::new();
    let mut decided: Vec<OrderId> = Vec::new();
    for first in dropped {
        if decided.contains(&first.order_id) {
            continue;
        }
        decided.push(first.order_id);
        let Some(order) = store::order(tx, first.order_id).await? else {
            continue;
        };
        let carried: Vec<&RecordRow> = dropped
            .iter()
            .filter(|record| record.order_id == order.id && carries_terms(record, &order))
            .collect();
        let own = order
            .payment_record_id
            .and_then(|id| carried.iter().find(|record| record.id == id).copied());
        if let Some(own) = own {
            let own_live = store::is_live(tx, own.id).await?;
            let earliest = store::earliest_match(tx, &order).await?;
            match decide(order.status, own_live, earliest) {
                Decision::Keep => {}
                Decision::MoveTo(other) => {
                    let change = Change {
                        event: HistoryEvent::RecordDropped,
                        status: order.status,
                        pointer: Pointer::Set {
                            record: other.id,
                            payer: other.payer,
                        },
                        message: None,
                    };
                    write(tx, &order, &change, Cause::Record(own.id)).await?;
                }
                Decision::Dropped => {
                    let fact = Fact::Payment(&PaymentFact::Dropped, own);
                    if apply(tx, chain, &order, fact, alerts).await? == Applied::Stops {
                        stops.push(FinalizedDrop {
                            order: order.id,
                            record: own.id,
                        });
                        continue;
                    }
                }
            }
        }
        for record in carried {
            if Some(record.id) != own.map(|own| own.id) {
                record_event(tx, record, HistoryEvent::RecordDropped).await?;
            }
        }
    }
    Ok(stops)
}

/// Records the grid's finalized/b cell for `drop` in `tx`, a transaction of its own: the illegal
/// event in the order history and its alert, once per dropped record.
pub(crate) async fn record_finalized_drop(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    drop: FinalizedDrop,
    alerts: &mut Vec<Alert>,
) -> Result<(), sqlx::Error> {
    let record = store::record(tx, drop.record).await?;
    if let Some(order) = store::order(tx, drop.order).await? {
        let fact = Fact::Payment(&PaymentFact::Dropped, &record);
        apply(tx, chain, &order, fact, alerts).await?;
    }
    Ok(())
}

/// Applies `fact` to `order` through the one write path, and adds the alert the grid names to
/// `alerts` once the change is written. An event that changes no status, a held payment, a second
/// payment, the order id used with other terms, or an illegal event, is written once per payment
/// record and cell: when the order's history already holds it for the fact's record in the
/// order's status, nothing is written and nothing is raised, and the grid's finalized/b cell
/// still stops the reader.
pub(crate) async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    chain: ChainId,
    order: &OrderRow,
    fact: Fact<'_>,
    alerts: &mut Vec<Alert>,
) -> Result<Applied, sqlx::Error> {
    let Some(plan) = plan(order.status, fact) else {
        return Ok(Applied::Done);
    };
    if let Cause::Record(record) = fact.cause()
        && plan.change.event != HistoryEvent::StatusChange
        && store::recorded(tx, order, record, plan.change.event).await?
    {
        return Ok(if plan.stops {
            Applied::Stops
        } else {
            Applied::Recorded
        });
    }
    if !write(tx, order, &plan.change, fact.cause()).await? {
        return Ok(Applied::NotWritten);
    }
    alerts.extend(
        plan.alert
            .map(|alert| fact_alert(chain, order, fact, alert)),
    );
    Ok(if plan.stops {
        Applied::Stops
    } else {
        Applied::Done
    })
}

/// The operator alert `alert` of `fact` on `order`. The deadline fact names no alert of its own,
/// so an alert of it is an illegal event.
fn fact_alert(chain: ChainId, order: &OrderRow, fact: Fact<'_>, alert: FactAlert) -> Alert {
    let record = match fact {
        Fact::Payment(_, record) => record,
        Fact::DeadlinePassed { block } => {
            return Alert::IllegalStatusEventAtBlock {
                chain,
                order: order.id,
                block,
                status: order.status,
                fact: fact.chain_fact(),
            };
        }
    };
    let payment = PaymentAlert::of(chain, record);
    match alert {
        FactAlert::DuplicatePayment => Alert::DuplicatePayment(payment),
        FactAlert::TokenTransferMissing => Alert::TokenTransferMissing(payment),
        FactAlert::OrderIdUsed => Alert::OrderIdUsedWithOtherTerms {
            payment,
            status: order.status,
        },
        FactAlert::IllegalStatusEvent => Alert::IllegalStatusEvent {
            payment,
            status: order.status,
            fact: fact.chain_fact(),
        },
    }
}

/// Adds a history row with `event` and no message to the order whose terms `record` carries, when
/// the database holds that order.
async fn record_event(
    tx: &mut Transaction<'_, Postgres>,
    record: &RecordRow,
    event: HistoryEvent,
) -> Result<(), sqlx::Error> {
    let Some(order) = store::order(tx, record.order_id).await? else {
        return Ok(());
    };
    if carries_terms(record, &order) {
        write(
            tx,
            &order,
            &Change::record_only(event, order.status),
            Cause::Record(record.id),
        )
        .await?;
    }
    Ok(())
}
