//! The one write path of an order's status: [`plan`] turns a fact of the grid into the change
//! `honist_order::transition` decides, and [`write`] writes a change as the order update, its
//! history row, and the message that row calls for, in that order, in the caller's transaction.

use alloy_primitives::Address;
use honist_order::{Move, OrderStatus, Outcome, transition};
use sqlx::{Postgres, Transaction};

use crate::message::{MessageData, Payment, body};
use crate::payments::PaymentFact;
use crate::store::{self, OrderRow, RecordRow};

/// The `order_history_event` of a history row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HistoryEvent {
    StatusChange,
    RecordDropped,
    RecordRestored,
    DuplicatePayment,
    PaymentHeld,
    OrderIdUsed,
    Illegal,
}

/// The payment record an order points at after a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pointer {
    Keep,
    Set { record: i64, payer: Address },
    Clear,
}

/// One change to an order: the status after it, the record it points at, the history row's event,
/// and the message the row calls for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub event: HistoryEvent,
    pub status: OrderStatus,
    pub pointer: Pointer,
    pub message: Option<MessageData>,
}

impl Change {
    /// A change that keeps the status and the record and sends no message: a dropped or restored
    /// record, or an illegal event.
    pub const fn record_only(event: HistoryEvent, status: OrderStatus) -> Self {
        Self {
            event,
            status,
            pointer: Pointer::Keep,
            message: None,
        }
    }
}

/// The operator alert a fact of the grid raises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FactAlert {
    DuplicatePayment,
    TokenTransferMissing,
    IllegalStatusEvent,
}

/// What one fact of the grid does to an order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub change: Change,
    pub alert: Option<FactAlert>,
    /// The grid's finalized/b cell: the engine stops reading the chain.
    pub stops: bool,
}

/// The history event `fact` writes when the grid allows it, which [`plan`]'s `recorded` is about.
pub(crate) const fn event_of(fact: &PaymentFact) -> HistoryEvent {
    match fact {
        PaymentFact::Matching | PaymentFact::Dropped => HistoryEvent::StatusChange,
        PaymentFact::Second { .. } => HistoryEvent::DuplicatePayment,
        PaymentFact::Held => HistoryEvent::PaymentHeld,
    }
}

/// What `fact` of payment record `record` does to an order in `status`, as
/// `honist_order::transition` decides it, or `None` when the grid says no change. An illegal pair
/// records the event, alerts, and keeps the status. `recorded` says whether the order's history
/// already holds a row of [`event_of`]`(fact)` that `record` caused. An event that changes no
/// status, a held payment or a second payment, is recorded and sent once per payment record, so
/// with `recorded` it is no change. A status change is planned whatever `recorded` says.
pub(crate) fn plan(
    status: OrderStatus,
    fact: &PaymentFact,
    record: &RecordRow,
    recorded: bool,
) -> Option<Plan> {
    let outcome = match transition(status, fact.chain_fact()) {
        Ok(outcome) => outcome,
        Err(illegal) => {
            return Some(Plan {
                change: Change::record_only(HistoryEvent::Illegal, status),
                alert: Some(FactAlert::IllegalStatusEvent),
                stops: illegal.stops_chain_reading(),
            });
        }
    };
    let event = match outcome {
        Outcome::NoChange => return None,
        Outcome::Move(_) => HistoryEvent::StatusChange,
        Outcome::NoChangeAlert => HistoryEvent::OrderIdUsed,
        Outcome::DuplicatePayment => HistoryEvent::DuplicatePayment,
        Outcome::PaymentHeld => HistoryEvent::PaymentHeld,
    };
    if recorded && event != HistoryEvent::StatusChange {
        return None;
    }
    let pointer = match outcome {
        Outcome::Move(Move::Paid) => Pointer::Set {
            record: record.id,
            payer: record.payer,
        },
        Outcome::Move(Move::Reversed) => Pointer::Clear,
        Outcome::Move(Move::Finalized | Move::Expired(_))
        | Outcome::NoChange
        | Outcome::NoChangeAlert
        | Outcome::DuplicatePayment
        | Outcome::PaymentHeld => Pointer::Keep,
    };
    let data = match fact {
        PaymentFact::Matching => MessageData::Paid {
            payer: record.payer,
        },
        PaymentFact::Dropped => MessageData::Reversed,
        PaymentFact::Second { first } => MessageData::DuplicatePayment {
            first: Payment::of(first),
            second: Payment::of(record),
        },
        PaymentFact::Held => MessageData::PaymentHeld {
            payment: Payment::of(record),
        },
    };
    let alert = match fact {
        PaymentFact::Matching | PaymentFact::Dropped => None,
        PaymentFact::Second { .. } => Some(FactAlert::DuplicatePayment),
        PaymentFact::Held => Some(FactAlert::TokenTransferMissing),
    };
    Some(Plan {
        change: Change {
            event,
            status: outcome.new_status().unwrap_or(status),
            pointer,
            message: outcome.message().map(|_| data),
        },
        alert: alert.filter(|_| outcome.alerts_operator()),
        stops: false,
    })
}

/// Writes `change` to `order`, caused by payment record `cause`: updates the order only while it
/// still has the status and sequence `order` holds, then inserts the history row of that update,
/// then the message the row calls for, in that order, in `tx`. When the update changes no row, it
/// writes nothing and returns false. The database refuses every other order of these writes when
/// the transaction commits.
pub(crate) async fn write(
    tx: &mut Transaction<'_, Postgres>,
    order: &OrderRow,
    change: &Change,
    cause: i64,
) -> Result<bool, sqlx::Error> {
    let Some(sequence) = store::update_order(tx, order, change).await? else {
        return Ok(false);
    };
    store::insert_history(tx, order, sequence, change, cause).await?;
    if let Some(data) = &change.message {
        let text = body(order, change.status, sequence, data, jiff::Timestamp::now());
        store::insert_message(tx, order, sequence, data.kind(), &text).await?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, B256};
    use honist_checkout::OrderId;
    use honist_order::OrderStatus::{Expired, Finalized, Paid, Waiting};

    use super::*;

    const RECORD_ID: i64 = 7;
    const FIRST_ID: i64 = 3;

    fn record(id: i64, byte: u8) -> RecordRow {
        RecordRow {
            id,
            contract_id: 1,
            block_number: 10,
            log_index: 0,
            transaction: B256::repeat_byte(byte),
            order_id: OrderId::from_uuid(uuid::Uuid::nil()),
            payer: Address::repeat_byte(byte),
            terms_digest: B256::repeat_byte(0xdd),
            has_transfer: true,
        }
    }

    fn change(
        event: HistoryEvent,
        status: OrderStatus,
        pointer: Pointer,
        message: MessageData,
    ) -> Option<Plan> {
        Some(Plan {
            change: Change {
                event,
                status,
                pointer,
                message: Some(message),
            },
            alert: None,
            stops: false,
        })
    }

    fn alerting(plan: Option<Plan>, alert: FactAlert) -> Option<Plan> {
        plan.map(|plan| Plan {
            alert: Some(alert),
            ..plan
        })
    }

    fn illegal(status: OrderStatus, stops: bool) -> Option<Plan> {
        Some(Plan {
            change: Change::record_only(HistoryEvent::Illegal, status),
            alert: Some(FactAlert::IllegalStatusEvent),
            stops,
        })
    }

    /// Every cell of the grid for the facts a payment record makes, with what the write path
    /// writes for it. Four of them no chain state reaches, because an order without a payment
    /// record (waiting, expired) has no own record to drop and no first record for a second one.
    #[test]
    fn each_cell_of_the_payment_facts_plans_what_the_grid_says() {
        let this = record(RECORD_ID, 0x22);
        let first = record(FIRST_ID, 0x11);
        let paid_pointer = Pointer::Set {
            record: RECORD_ID,
            payer: this.payer,
        };
        let paid = MessageData::Paid { payer: this.payer };
        let duplicate = MessageData::DuplicatePayment {
            first: Payment::of(&first),
            second: Payment::of(&this),
        };
        let held = MessageData::PaymentHeld {
            payment: Payment::of(&this),
        };
        let a = PaymentFact::Matching;
        let b = PaymentFact::Dropped;
        let f = PaymentFact::Second {
            first: first.clone(),
        };
        let g = PaymentFact::Held;
        let moved = HistoryEvent::StatusChange;
        let duplicate_event = HistoryEvent::DuplicatePayment;
        let held_event = HistoryEvent::PaymentHeld;
        let cells = [
            (Waiting, &a, change(moved, Paid, paid_pointer, paid.clone())),
            (Waiting, &b, illegal(Waiting, false)),
            (Waiting, &f, illegal(Waiting, false)),
            (
                Waiting,
                &g,
                alerting(
                    change(held_event, Waiting, Pointer::Keep, held.clone()),
                    FactAlert::TokenTransferMissing,
                ),
            ),
            (Paid, &a, None),
            (
                Paid,
                &b,
                change(moved, Waiting, Pointer::Clear, MessageData::Reversed),
            ),
            (
                Paid,
                &f,
                alerting(
                    change(duplicate_event, Paid, Pointer::Keep, duplicate.clone()),
                    FactAlert::DuplicatePayment,
                ),
            ),
            (Paid, &g, illegal(Paid, false)),
            (Finalized, &a, None),
            (Finalized, &b, illegal(Finalized, true)),
            (
                Finalized,
                &f,
                alerting(
                    change(duplicate_event, Finalized, Pointer::Keep, duplicate),
                    FactAlert::DuplicatePayment,
                ),
            ),
            (Finalized, &g, illegal(Finalized, false)),
            (Expired, &a, change(moved, Paid, paid_pointer, paid)),
            (Expired, &b, illegal(Expired, false)),
            (Expired, &f, illegal(Expired, false)),
            (
                Expired,
                &g,
                alerting(
                    change(held_event, Expired, Pointer::Keep, held),
                    FactAlert::TokenTransferMissing,
                ),
            ),
        ];
        for (status, fact, expected) in cells {
            assert_eq!(
                plan(status, fact, &this, false),
                expected,
                "{status:?} {fact:?}"
            );
            // The once-per-record read looks for the event the cell writes.
            if let Some(event) = expected
                .as_ref()
                .map(|plan| plan.change.event)
                .filter(|event| *event != HistoryEvent::Illegal)
            {
                assert_eq!(event_of(fact), event, "{status:?} {fact:?}");
            }
            // A held payment or a second payment already in the history is no change. Every other
            // cell, a status change or an illegal pair, plans the same again.
            let again = expected.filter(|plan| {
                !matches!(
                    plan.change.event,
                    HistoryEvent::DuplicatePayment | HistoryEvent::PaymentHeld
                )
            });
            assert_eq!(
                plan(status, fact, &this, true),
                again,
                "{status:?} {fact:?}"
            );
        }
    }
}
