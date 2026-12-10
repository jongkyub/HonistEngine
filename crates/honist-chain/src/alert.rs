//! The alerts the chain reader raises for the operator (`docs/runbook.md`).

use alloy_primitives::{Address, B256};
use honist_checkout::{ChainId, OrderId};
use honist_order::{ChainFact, OrderStatus};

use crate::provider::ProviderName;
use crate::store::{RecordRow, status_to_db};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Alert {
    /// A provider gave no answer within `PROVIDER_CALL_TIMEOUT`, a transport error, or an answer
    /// that does not answer the request. The poll stored nothing.
    ProviderUnreachable {
        chain: ChainId,
        provider: ProviderName,
        error: String,
    },
    /// The two providers' block facts for one block differ. The reader stored neither that block
    /// nor any block after it.
    ProvidersDisagree {
        chain: ChainId,
        number: u64,
        primary_hash: B256,
        secondary_hash: B256,
    },
    /// A reorg walk-back found no split point above the finalized block. The reader stopped.
    FinalizedBlockReplaced {
        chain: ChainId,
        /// The lower of the two providers' finalized block numbers.
        finalized: u64,
        /// The stored tip, which is still stored.
        tip: u64,
    },
    /// A reorg replaced the block of a finalized order's payment record. The recovery stored
    /// nothing, the order history holds the illegal event, and the reader stopped.
    FinalizedPaymentReplaced {
        chain: ChainId,
        order: OrderId,
        record: i64,
    },
    /// A statement of the reader waited `LOCK_TIMEOUT` for a lock another session holds, or the
    /// server ended its transaction to break a deadlock. The poll ended there and stored nothing
    /// more, and the next poll tries again.
    LockTimeout { chain: ChainId, waited: Waited },
    /// A database step of the reader did not end within `DATABASE_STEP_TIMEOUT`. The reader closed
    /// its connection, which frees the chain's lock, and stopped.
    DatabaseStepTimeout { chain: ChainId, waited: Waited },
    /// A poll stored no block while the head of the provider further ahead is more than
    /// `MAX_BLOCKS_PER_POLL` blocks above the stored tip, or below the stored tip: the reader has
    /// stopped advancing, or holds blocks that neither provider reports.
    ReaderStalled {
        chain: ChainId,
        /// The stored tip, `None` while no block is stored.
        tip: Option<u64>,
        primary_head: u64,
        secondary_head: u64,
    },
    /// A log of a checkout contract row that is neither an `OrderPaid` log the reader can store
    /// nor a `Retired` log. The block is stored without a payment record for it.
    UnreadableCheckoutLog {
        chain: ChainId,
        number: u64,
        log_index: u64,
        contract: Address,
        reason: String,
    },
    /// A payment record whose order id no order holds. The check of every poll tries it again.
    PaymentForUnknownOrderId(PaymentAlert),
    /// A payment record from one checkout contract that carries the id of an order signed for
    /// another. Nothing changed.
    KnownOrderIdOnAnotherCheckoutContract(PaymentAlert),
    /// A matching payment record whose block time is past the order's deadline.
    LatePaymentAfterDeadline {
        payment: PaymentAlert,
        block_time: u64,
        deadline: u64,
    },
    /// A second matching payment record for a paid or finalized order.
    DuplicatePayment(PaymentAlert),
    /// A payment record that carries an order's terms with no matching token transfer.
    TokenTransferMissing(PaymentAlert),
    /// A chain fact the order status grid marks illegal. The status did not change, and the event
    /// is in the order history.
    IllegalStatusEvent {
        payment: PaymentAlert,
        status: OrderStatus,
        fact: ChainFact,
    },
}

/// The fields of an alert about one payment record and the order its order id names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaymentAlert {
    pub chain: ChainId,
    pub order: OrderId,
    pub record: i64,
    pub transaction: B256,
}

impl PaymentAlert {
    pub(crate) fn of(chain: ChainId, record: &RecordRow) -> Self {
        Self {
            chain,
            order: record.order_id,
            record: record.id,
            transaction: record.transaction,
        }
    }
}

/// The step that waited for a lock or ran out of time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waited {
    /// The read of the chain's checkout contract rows and token rows.
    ContractRows,
    /// A read of the chain's stored block fingerprints.
    StoredBlocks,
    /// The write transaction that stores block `number`, or in a recovery deletes the replaced
    /// blocks and stores the new chain from `number`, with their payment records and the order
    /// changes they cause.
    Write { number: u64 },
    /// The transaction of the check of every poll, which applies payment records that are not
    /// applied.
    Records,
}

impl Waited {
    /// The `waited` field of the `lock_timeout` and `database_step_timeout` alerts.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ContractRows => "contract_rows",
            Self::StoredBlocks => "stored_blocks",
            Self::Write { .. } => "write",
            Self::Records => "records",
        }
    }

    const fn number(self) -> Option<u64> {
        match self {
            Self::Write { number } => Some(number),
            Self::ContractRows | Self::StoredBlocks | Self::Records => None,
        }
    }
}

impl Alert {
    /// The alert's stable name, the `alert` field of its event.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::ProviderUnreachable { .. } => "provider_unreachable",
            Self::ProvidersDisagree { .. } => "providers_disagree",
            Self::FinalizedBlockReplaced { .. } | Self::FinalizedPaymentReplaced { .. } => {
                "finalized_block_replaced"
            }
            Self::LockTimeout { .. } => "lock_timeout",
            Self::DatabaseStepTimeout { .. } => "database_step_timeout",
            Self::ReaderStalled { .. } => "reader_stalled",
            Self::UnreadableCheckoutLog { .. } => "unreadable_checkout_log",
            Self::PaymentForUnknownOrderId(_) => "payment_for_unknown_order_id",
            Self::KnownOrderIdOnAnotherCheckoutContract(_) => {
                "known_order_id_on_another_checkout_contract"
            }
            Self::LatePaymentAfterDeadline { .. } => "late_payment_after_deadline",
            Self::DuplicatePayment(_) => "duplicate_payment",
            Self::TokenTransferMissing(_) => "token_transfer_missing",
            Self::IllegalStatusEvent { .. } => "illegal_status_event",
        }
    }
}

/// Raises `alert` as one `tracing` event at error level, with the alert's name in the `alert`
/// field and each of its fields beside it. Every alert of the reader leaves through here.
pub(crate) fn raise(alert: &Alert) {
    let name = alert.name();
    match alert {
        Alert::ProviderUnreachable {
            chain,
            provider,
            error,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            provider = provider.as_str(),
            error = %error,
            "a node provider failed"
        ),
        Alert::ProvidersDisagree {
            chain,
            number,
            primary_hash,
            secondary_hash,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            number,
            primary_hash = %primary_hash,
            secondary_hash = %secondary_hash,
            "the node providers disagree on a block"
        ),
        Alert::FinalizedBlockReplaced {
            chain,
            finalized,
            tip,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            finalized,
            tip,
            "a reorg reaches the finalized block; the reader stopped"
        ),
        Alert::FinalizedPaymentReplaced {
            chain,
            order,
            record,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            order = %order.as_uuid(),
            record,
            "a reorg replaces the block of a finalized order's payment; the reader stopped"
        ),
        Alert::LockTimeout { chain, waited } => tracing::error!(
            alert = name,
            chain = chain.get(),
            waited = waited.as_str(),
            number = waited.number(),
            "a statement waited too long for a database lock; the poll stored nothing more"
        ),
        Alert::DatabaseStepTimeout { chain, waited } => tracing::error!(
            alert = name,
            chain = chain.get(),
            waited = waited.as_str(),
            number = waited.number(),
            "a database step did not end in time; the reader closed its connection and stopped"
        ),
        Alert::ReaderStalled {
            chain,
            tip,
            primary_head,
            secondary_head,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            tip,
            primary_head,
            secondary_head,
            "the reader stores no block while the chain moves on"
        ),
        Alert::UnreadableCheckoutLog {
            chain,
            number,
            log_index,
            contract,
            reason,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            number,
            log_index,
            contract = %contract,
            reason = %reason,
            "a checkout contract log gives no payment record"
        ),
        Alert::PaymentForUnknownOrderId(payment) => {
            raise_payment(
                name,
                payment,
                "a payment record names an order id no order holds",
            );
        }
        Alert::KnownOrderIdOnAnotherCheckoutContract(payment) => raise_payment(
            name,
            payment,
            "a payment record names an order signed for another checkout contract",
        ),
        Alert::LatePaymentAfterDeadline {
            payment,
            block_time,
            deadline,
        } => tracing::error!(
            alert = name,
            chain = payment.chain.get(),
            order = %payment.order.as_uuid(),
            record = payment.record,
            transaction = %payment.transaction,
            block_time,
            deadline,
            "a matching payment lies in a block past the order's deadline"
        ),
        Alert::DuplicatePayment(payment) => {
            raise_payment(name, payment, "a second matching payment for one order");
        }
        Alert::TokenTransferMissing(payment) => raise_payment(
            name,
            payment,
            "a payment record carries an order's terms without its token transfer",
        ),
        Alert::IllegalStatusEvent {
            payment,
            status,
            fact,
        } => tracing::error!(
            alert = name,
            chain = payment.chain.get(),
            order = %payment.order.as_uuid(),
            record = payment.record,
            transaction = %payment.transaction,
            status = status_to_db(*status),
            fact = ?fact,
            "a chain fact the order status grid marks illegal; the status is unchanged"
        ),
    }
}

fn raise_payment(name: &'static str, payment: &PaymentAlert, message: &'static str) {
    tracing::error!(
        alert = name,
        chain = payment.chain.get(),
        order = %payment.order.as_uuid(),
        record = payment.record,
        transaction = %payment.transaction,
        "{message}"
    );
}
