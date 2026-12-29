//! Message bodies. A body is built once, when its message row is written, and every delivery
//! sends it unchanged: a JSON object with `type` (the message kind), `timestamp` (RFC 3339), and
//! `data`, whose `order` is the order snapshot after the change. Addresses are checksummed hex,
//! and an amount is a decimal string, never a JSON number.

use alloy_primitives::{Address, B256};
use honist_order::{ExpiryReason, OrderStatus};
use serde_json::{Value, json};

use crate::store::{OrderRow, RecordRow, status_to_db};

/// A payment record as a message names it: its transaction and its payer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Payment {
    pub transaction: B256,
    pub payer: Address,
}

impl Payment {
    pub fn of(record: &RecordRow) -> Self {
        Self {
            transaction: record.transaction,
            payer: record.payer,
        }
    }

    fn json(self) -> Value {
        json!({
            "transaction_id": self.transaction.to_string(),
            "payer": self.payer.to_checksum(None),
        })
    }
}

/// What a message adds to the order snapshot, one variant per message kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MessageData {
    /// `unsafe`: the payer.
    Unsafe { payer: Address },
    /// `finalized`: the payer.
    Finalized { payer: Address },
    /// `reversed`: nothing.
    Reversed,
    /// `expired`: why the order expired.
    Expired { reason: ExpiryReason },
    /// `duplicate_payment`: the order's own payment record, then the second one.
    DuplicatePayment { first: Payment, second: Payment },
    /// `payment_held`: the record whose transaction holds no matching transfer.
    PaymentHeld { payment: Payment },
}

impl MessageData {
    /// The `message_kind` label, which is also the body's `type`.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Unsafe { .. } => "unsafe",
            Self::Finalized { .. } => "finalized",
            Self::Reversed => "reversed",
            Self::Expired { .. } => "expired",
            Self::DuplicatePayment { .. } => "duplicate_payment",
            Self::PaymentHeld { .. } => "payment_held",
        }
    }

    fn data(&self, order: Value) -> Value {
        match self {
            Self::Unsafe { payer } | Self::Finalized { payer } => {
                json!({"order": order, "payer": payer.to_checksum(None)})
            }
            Self::Reversed => json!({"order": order}),
            Self::Expired { reason } => json!({"order": order, "reason": reason_label(*reason)}),
            Self::DuplicatePayment { first, second } => {
                json!({"order": order, "payments": [first.json(), second.json()]})
            }
            Self::PaymentHeld { payment } => json!({"order": order, "payment": payment.json()}),
        }
    }
}

/// The body of the message `data` for `order` after its update to `status` and `sequence`,
/// written at `at`.
pub(crate) fn body(
    order: &OrderRow,
    status: OrderStatus,
    sequence: i64,
    data: &MessageData,
    at: jiff::Timestamp,
) -> String {
    json!({
        "type": data.kind(),
        "timestamp": at.to_string(),
        "data": data.data(snapshot(order, status, sequence)),
    })
    .to_string()
}

/// The `reason` of an `expired` message.
const fn reason_label(reason: ExpiryReason) -> &'static str {
    match reason {
        ExpiryReason::Deadline => "deadline",
        ExpiryReason::OrderIdUsed => "order_id_used",
    }
}

/// The order snapshot: what the order is after the change the message reports.
fn snapshot(order: &OrderRow, status: OrderStatus, sequence: i64) -> Value {
    let mut snapshot = json!({
        "id": order.id.as_uuid().to_string(),
        "kind": order.kind,
        "user_id": order.user_id,
        "token": {
            "chain_id": order.token_chain.get(),
            "address": order.token.to_checksum(None),
        },
        "amount": order.amount.get().to_string(),
        "receiver": order.receiver.to_checksum(None),
        "deadline": order.deadline.unix_seconds(),
        "status": status_to_db(status),
        "request_id": order.request_id,
        "sequence": sequence,
    });
    if let (Some(receiving), Some(fields)) = (&order.receiving_user_id, snapshot.as_object_mut()) {
        fields.insert("receiving_user_id".to_owned(), json!(receiving));
    }
    snapshot
}
