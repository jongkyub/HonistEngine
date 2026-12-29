//! The one write path of an order's status: [`plan`] turns a fact of the grid into the change
//! `honist_order::transition` decides, and [`write`] writes a change as the order update, its
//! history row, and the message that row calls for, in that order, in the caller's transaction.

use alloy_primitives::Address;
use honist_order::{ChainFact, ExpiryReason, Move, OrderStatus, Outcome, transition};
use sqlx::{Postgres, Transaction};

use crate::message::{MessageData, Payment, body};
use crate::payments::PaymentFact;
use crate::store::{self, OrderRow, RecordRow};

/// A fact of the grid, with what caused it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fact<'a> {
    /// a, b, d, e, f, or g: a fact that payment record `.1` makes.
    Payment(&'a PaymentFact, &'a RecordRow),
    /// c: the order's deadline does not admit the time of the usable safe block `block`.
    DeadlinePassed { block: u64 },
}

impl Fact<'_> {
    pub fn chain_fact(self) -> ChainFact {
        match self {
            Self::Payment(fact, _) => fact.chain_fact(),
            Self::DeadlinePassed { .. } => ChainFact::DeadlinePassedAtSafe,
        }
    }

    /// What a history row of the fact names as its cause.
    pub fn cause(self) -> Cause {
        match self {
            Self::Payment(_, record) => Cause::Record(record.id),
            Self::DeadlinePassed { block } => Cause::Block(block),
        }
    }
}

/// What caused a history row: a payment record, or the block whose time the order's deadline does
/// not admit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    Record(i64),
    Block(u64),
}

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
    OrderIdUsed,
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

/// What `fact` does to an order in `status`, as `honist_order::transition` decides it, or `None`
/// when the grid says no change. An illegal pair records the event, alerts, and keeps the status.
/// The caller writes a plan whose event changes no status, an illegal event included, once per
/// payment record and cell (see `store::recorded`).
pub(crate) fn plan(status: OrderStatus, fact: Fact<'_>) -> Option<Plan> {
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
    let pointer = match outcome {
        Outcome::Move(Move::Unsafe) => match fact {
            Fact::Payment(_, record) => Pointer::Set {
                record: record.id,
                payer: record.payer,
            },
            Fact::DeadlinePassed { .. } => Pointer::Keep,
        },
        Outcome::Move(Move::Reversed) => Pointer::Clear,
        Outcome::Move(Move::Finalized | Move::Expired(_))
        | Outcome::NoChange
        | Outcome::NoChangeAlert
        | Outcome::DuplicatePayment
        | Outcome::PaymentHeld => Pointer::Keep,
    };
    let (data, alert) = match fact {
        Fact::Payment(PaymentFact::Matching, record) => (
            MessageData::Unsafe {
                payer: record.payer,
            },
            None,
        ),
        Fact::Payment(PaymentFact::Dropped, _) => (MessageData::Reversed, None),
        Fact::Payment(PaymentFact::Second { first }, record) => (
            MessageData::DuplicatePayment {
                first: Payment::of(first),
                second: Payment::of(record),
            },
            Some(FactAlert::DuplicatePayment),
        ),
        Fact::Payment(PaymentFact::Held, record) => (
            MessageData::PaymentHeld {
                payment: Payment::of(record),
            },
            Some(FactAlert::TokenTransferMissing),
        ),
        Fact::Payment(PaymentFact::OrderIdUsed, _) => (
            MessageData::Expired {
                reason: ExpiryReason::OrderIdUsed,
            },
            Some(FactAlert::OrderIdUsed),
        ),
        Fact::Payment(PaymentFact::Finalized, record) => (
            MessageData::Finalized {
                payer: record.payer,
            },
            None,
        ),
        Fact::DeadlinePassed { .. } => (
            MessageData::Expired {
                reason: ExpiryReason::Deadline,
            },
            None,
        ),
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

/// Writes `change` to `order`, caused by `cause`: updates the order only while it still has the
/// status and sequence `order` holds, then inserts the history row of that update, then the
/// message the row calls for, in that order, in `tx`. When the update changes no row, it writes
/// nothing and returns false. The database refuses every other order of these writes when the
/// transaction commits.
pub(crate) async fn write(
    tx: &mut Transaction<'_, Postgres>,
    order: &OrderRow,
    change: &Change,
    cause: Cause,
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
    use honist_order::OrderStatus::{Expired, Finalized, Unsafe, Waiting};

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

    /// Every cell of the grid, with what the write path writes for it. Some of them no chain
    /// state reaches, such as a dropped own record of an order without a payment record (waiting,
    /// expired); the transaction that meets them still records them.
    #[test]
    fn each_cell_of_the_grid_plans_what_the_grid_says() {
        const SAFE_BLOCK: u64 = 12;
        let this = record(RECORD_ID, 0x22);
        let first = record(FIRST_ID, 0x11);
        let unsafe_pointer = Pointer::Set {
            record: RECORD_ID,
            payer: this.payer,
        };
        let unsafe_message = MessageData::Unsafe { payer: this.payer };
        let duplicate = MessageData::DuplicatePayment {
            first: Payment::of(&first),
            second: Payment::of(&this),
        };
        let held = MessageData::PaymentHeld {
            payment: Payment::of(&this),
        };
        let finalized = MessageData::Finalized { payer: this.payer };
        let deadline = MessageData::Expired {
            reason: ExpiryReason::Deadline,
        };
        let id_used = MessageData::Expired {
            reason: ExpiryReason::OrderIdUsed,
        };
        let a = Fact::Payment(&PaymentFact::Matching, &this);
        let b = Fact::Payment(&PaymentFact::Dropped, &this);
        let c = Fact::DeadlinePassed { block: SAFE_BLOCK };
        let d = Fact::Payment(&PaymentFact::OrderIdUsed, &this);
        let e = Fact::Payment(&PaymentFact::Finalized, &this);
        let second = PaymentFact::Second {
            first: first.clone(),
        };
        let f = Fact::Payment(&second, &this);
        let g = Fact::Payment(&PaymentFact::Held, &this);
        let moved = HistoryEvent::StatusChange;
        let duplicate_event = HistoryEvent::DuplicatePayment;
        let held_event = HistoryEvent::PaymentHeld;
        let id_used_in = |status| {
            Some(Plan {
                change: Change::record_only(HistoryEvent::OrderIdUsed, status),
                alert: Some(FactAlert::OrderIdUsed),
                stops: false,
            })
        };
        let cells = [
            (
                Waiting,
                a,
                change(moved, Unsafe, unsafe_pointer, unsafe_message.clone()),
            ),
            (Waiting, b, illegal(Waiting, false)),
            (Waiting, c, change(moved, Expired, Pointer::Keep, deadline)),
            (
                Waiting,
                d,
                alerting(
                    change(moved, Expired, Pointer::Keep, id_used),
                    FactAlert::OrderIdUsed,
                ),
            ),
            (Waiting, e, illegal(Waiting, false)),
            (Waiting, f, illegal(Waiting, false)),
            (
                Waiting,
                g,
                alerting(
                    change(held_event, Waiting, Pointer::Keep, held.clone()),
                    FactAlert::TokenTransferMissing,
                ),
            ),
            (Unsafe, a, None),
            (
                Unsafe,
                b,
                change(moved, Waiting, Pointer::Clear, MessageData::Reversed),
            ),
            (Unsafe, c, None),
            (Unsafe, d, id_used_in(Unsafe)),
            (
                Unsafe,
                e,
                change(moved, Finalized, Pointer::Keep, finalized),
            ),
            (
                Unsafe,
                f,
                alerting(
                    change(duplicate_event, Unsafe, Pointer::Keep, duplicate.clone()),
                    FactAlert::DuplicatePayment,
                ),
            ),
            (Unsafe, g, illegal(Unsafe, false)),
            (Finalized, a, None),
            (Finalized, b, illegal(Finalized, true)),
            (Finalized, c, None),
            (Finalized, d, id_used_in(Finalized)),
            (Finalized, e, None),
            (
                Finalized,
                f,
                alerting(
                    change(duplicate_event, Finalized, Pointer::Keep, duplicate),
                    FactAlert::DuplicatePayment,
                ),
            ),
            (Finalized, g, illegal(Finalized, false)),
            (
                Expired,
                a,
                change(moved, Unsafe, unsafe_pointer, unsafe_message),
            ),
            (Expired, b, illegal(Expired, false)),
            (Expired, c, None),
            (Expired, d, id_used_in(Expired)),
            (Expired, e, illegal(Expired, false)),
            (Expired, f, illegal(Expired, false)),
            (
                Expired,
                g,
                alerting(
                    change(held_event, Expired, Pointer::Keep, held),
                    FactAlert::TokenTransferMissing,
                ),
            ),
        ];
        for (status, fact, expected) in cells {
            assert_eq!(plan(status, fact), expected, "{status:?} {fact:?}");
        }
        assert_eq!(a.cause(), Cause::Record(RECORD_ID));
        assert_eq!(c.cause(), Cause::Block(SAFE_BLOCK));
    }
}
