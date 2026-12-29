//! The alerts the chain reader raises for the operator (`docs/runbook.md`).

use alloy_primitives::{Address, B256, Bytes};
use honist_checkout::{ChainId, OrderId};
use honist_order::{ChainFact, OrderStatus};

use crate::provider::ProviderName;
use crate::store::{RecordRow, status_to_db};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Alert {
    /// A provider gave no answer within `PROVIDER_CALL_TIMEOUT`, a transport error, or an answer
    /// that does not answer the request. The poll stored nothing. When the failed call is one item
    /// of a batch whose items stand alone, only that item stays as it is in that poll: the
    /// `retired()` call of one checkout contract row, the `paidBy` call of one order, the header
    /// request of one block of the finality step, the search of one order or the log request of
    /// one block of the second fetch, or the log request of one block of a recheck.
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
    /// nor a `Retired` log, which the reader skips. The block is stored without a payment record
    /// for it.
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
    /// A second matching payment record for an `unsafe` or finalized order.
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
    /// A chain fact the order status grid marks illegal, caused by the usable safe block `block`
    /// rather than a payment record. The status did not change, and the event is in the order
    /// history.
    IllegalStatusEventAtBlock {
        chain: ChainId,
        order: OrderId,
        block: u64,
        status: OrderStatus,
        fact: ChainFact,
    },
    /// A live payment record of an order's own checkout contract carries the order's id with other
    /// terms, in a block at or below the usable safe block. A waiting order expired with the
    /// reason order id used, and an order in any other status kept it.
    OrderIdUsedWithOtherTerms {
        payment: PaymentAlert,
        /// The order's status when the record was applied.
        status: OrderStatus,
    },
    /// The order's checkout contract returns a payer for the order id at the usable safe block
    /// `safe_block`, from both providers, while the engine held no live payment record of that
    /// order id from that contract. The order did not expire. `found_on_second_fetch` says whether
    /// the second fetch of the contract's `OrderPaid` logs stored a payment record of that order id
    /// from that contract in this poll.
    StoredPayerWithoutPaymentEvent {
        chain: ChainId,
        order: OrderId,
        contract: Address,
        payer: Address,
        safe_block: u64,
        found_on_second_fetch: bool,
    },
    /// `provider` answers `paidBy` of order `order`, signed for checkout contract row
    /// `contract_id`, at the usable safe block `number`, read by its hash, with `answer`, which
    /// does not decode as an address. The order did not expire and stays waiting in that poll, and
    /// every other order of the expiry step went on.
    StoredPayerUnreadable {
        chain: ChainId,
        order: OrderId,
        contract_id: i64,
        contract: Address,
        number: u64,
        provider: ProviderName,
        answer: Bytes,
    },
    /// The two providers' `paidBy` answers for one order id at the usable safe block `block`
    /// differ. The order did not expire.
    ProvidersDisagreeOnPayer {
        chain: ChainId,
        order: OrderId,
        contract: Address,
        block: u64,
        primary_payer: Address,
        secondary_payer: Address,
    },
    /// Both providers answer `retired()` of checkout contract row `contract_id` with true at the
    /// usable safe block `number`, read by its hash, and the reader marked the row retired.
    CheckoutContractRetired {
        chain: ChainId,
        contract_id: i64,
        contract: Address,
        number: u64,
    },
    /// The two providers' `retired()` answers for checkout contract row `contract_id` at the
    /// usable safe block `number` differ. The row did not change.
    ProvidersDisagreeOnRetired {
        chain: ChainId,
        contract_id: i64,
        contract: Address,
        number: u64,
        primary_retired: bool,
        secondary_retired: bool,
    },
    /// `provider` answers `retired()` of checkout contract row `contract_id` at the usable safe
    /// block `number`, read by its hash, with `answer`, which does not decode as a `bool`: `0x`
    /// when the row's address holds no code at that block. The row did not change, and every other
    /// row and step at the `safe` level went on.
    CheckoutContractUnreadable {
        chain: ChainId,
        contract_id: i64,
        contract: Address,
        number: u64,
        provider: ProviderName,
        answer: Bytes,
    },
    /// Both providers return another hash than the stored one for block `number`, the block of a
    /// `unsafe` order's payment record at or below the lower `finalized` number: the stored chain
    /// is not the finalized chain at that height. Nothing was finalized, and the reader stopped.
    FinalizedPaymentBlockReplaced {
        chain: ChainId,
        number: u64,
        order: OrderId,
        record: i64,
    },
    /// The lower of the two providers' `safe` numbers is below the lower of their `finalized`
    /// numbers. The steps at the `safe` level ran as in any poll.
    SafeBelowFinalized {
        chain: ChainId,
        safe: u64,
        finalized: u64,
    },
    /// `provider` answered null for the header of a block below its own newest block, the number
    /// its `eth_blockNumber` answered in the same poll, in each of `polls` polls in a row, which
    /// is `NULL_HEADER_ALERT_POLLS`. Raised once per such stretch: a poll in which the provider
    /// answers every header it is asked for below its newest block ends the stretch. The steps
    /// that need such a block wait for it, as in any poll.
    ProviderNullHeaders {
        chain: ChainId,
        provider: ProviderName,
        polls: u32,
    },
    /// The highest stored block `tip` lies more than `MAX_SAFE_LAG_BLOCKS` blocks above the lower
    /// of the two providers' `safe` numbers, or more than `MAX_FINALIZED_LAG_BLOCKS` above the lower
    /// of their `finalized` numbers: a provider's number at `level` stopped rising, and the steps at
    /// that level wait for it. The steps ran as in any poll.
    LevelBehind {
        chain: ChainId,
        level: Level,
        tip: u64,
        primary_number: u64,
        secondary_number: u64,
    },
}

/// A level of the chain whose number a provider reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Safe,
    Finalized,
}

impl Level {
    /// The `level` field of the `level_behind` alert.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Finalized => "finalized",
        }
    }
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
    /// changes they cause, or that stores the payment records a recheck found in stored blocks from
    /// `number` up.
    Write { number: u64 },
    /// The transaction of the check of every poll, which applies payment records that are not
    /// applied.
    Records,
    /// A read or the transaction of a step at the `safe` or the `finalized` level.
    Step(Step),
}

/// A step of a poll at the `safe` or the `finalized` level, in the order a poll runs them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The mark of a checkout contract row that both providers' `retired()` answers call retired.
    Retire,
    /// The order id used with other terms (fact d).
    OrderIdUsed,
    /// The expiry for the deadline (fact c).
    Expiry,
    /// Finality (fact e).
    Finality,
    /// The prune of block fingerprints below the lower `finalized` number.
    Prune,
}

impl Waited {
    /// The `waited` field of the `lock_timeout` and `database_step_timeout` alerts.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ContractRows => "contract_rows",
            Self::StoredBlocks => "stored_blocks",
            Self::Write { .. } => "write",
            Self::Records => "records",
            Self::Step(Step::Retire) => "retire",
            Self::Step(Step::OrderIdUsed) => "order_id_used",
            Self::Step(Step::Expiry) => "expiry",
            Self::Step(Step::Finality) => "finality",
            Self::Step(Step::Prune) => "prune",
        }
    }

    const fn number(self) -> Option<u64> {
        match self {
            Self::Write { number } => Some(number),
            Self::ContractRows | Self::StoredBlocks | Self::Records | Self::Step(_) => None,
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
            Self::IllegalStatusEvent { .. } | Self::IllegalStatusEventAtBlock { .. } => {
                "illegal_status_event"
            }
            Self::OrderIdUsedWithOtherTerms { .. } => "order_id_used_with_other_terms",
            Self::StoredPayerWithoutPaymentEvent { .. } => "stored_payer_without_payment_event",
            Self::StoredPayerUnreadable { .. } => "stored_payer_unreadable",
            Self::ProvidersDisagreeOnPayer { .. } | Self::ProvidersDisagreeOnRetired { .. } => {
                "providers_disagree"
            }
            Self::CheckoutContractRetired { .. } => "checkout_contract_retired_on_chain",
            Self::CheckoutContractUnreadable { .. } => "checkout_contract_unreadable",
            Self::FinalizedPaymentBlockReplaced { .. } => "finalized_block_replaced",
            Self::SafeBelowFinalized { .. } => "safe_below_finalized",
            Self::LevelBehind { .. } => "level_behind",
            Self::ProviderNullHeaders { .. } => "provider_null_headers",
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
        Alert::IllegalStatusEventAtBlock {
            chain,
            order,
            block,
            status,
            fact,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            order = %order.as_uuid(),
            block,
            status = status_to_db(*status),
            fact = ?fact,
            "a chain fact the order status grid marks illegal; the status is unchanged"
        ),
        Alert::OrderIdUsedWithOtherTerms { payment, status } => tracing::error!(
            alert = name,
            chain = payment.chain.get(),
            order = %payment.order.as_uuid(),
            record = payment.record,
            transaction = %payment.transaction,
            status = status_to_db(*status),
            "a safe payment on the order's own checkout contract carries its id with other terms"
        ),
        Alert::StoredPayerWithoutPaymentEvent {
            chain,
            order,
            contract,
            payer,
            safe_block,
            found_on_second_fetch,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            order = %order.as_uuid(),
            contract = %contract,
            payer = %payer,
            safe_block,
            found_on_second_fetch,
            "the checkout contract holds a payer for an order without a payment event"
        ),
        Alert::StoredPayerUnreadable {
            chain,
            order,
            contract_id,
            contract,
            number,
            provider,
            answer,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            order = %order.as_uuid(),
            contract_id,
            contract = %contract,
            number,
            provider = provider.as_str(),
            answer = %answer,
            "an order's paidBy answer does not decode; the order stays waiting"
        ),
        Alert::ProvidersDisagreeOnPayer {
            chain,
            order,
            contract,
            block,
            primary_payer,
            secondary_payer,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            order = %order.as_uuid(),
            contract = %contract,
            number = block,
            primary_payer = %primary_payer,
            secondary_payer = %secondary_payer,
            "the node providers disagree on an order's stored payer"
        ),
        Alert::CheckoutContractRetired {
            chain,
            contract_id,
            contract,
            number,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            contract_id,
            contract = %contract,
            number,
            "a checkout contract was retired on chain; its row is marked retired"
        ),
        Alert::ProvidersDisagreeOnRetired {
            chain,
            contract_id,
            contract,
            number,
            primary_retired,
            secondary_retired,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            contract_id,
            contract = %contract,
            number,
            primary_retired,
            secondary_retired,
            "the node providers disagree on whether a checkout contract is retired"
        ),
        Alert::CheckoutContractUnreadable {
            chain,
            contract_id,
            contract,
            number,
            provider,
            answer,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            contract_id,
            contract = %contract,
            number,
            provider = provider.as_str(),
            answer = %answer,
            "a checkout contract's retired() answer does not decode; its row is unchanged"
        ),
        Alert::FinalizedPaymentBlockReplaced {
            chain,
            number,
            order,
            record,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            number,
            order = %order.as_uuid(),
            record,
            "a finalized block holds no stored payment; the reader stopped"
        ),
        Alert::LevelBehind {
            chain,
            level,
            tip,
            primary_number,
            secondary_number,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            level = level.as_str(),
            tip,
            primary_number,
            secondary_number,
            "a provider's number at a level stopped rising; the steps at that level wait for it"
        ),
        Alert::ProviderNullHeaders {
            chain,
            provider,
            polls,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            provider = provider.as_str(),
            polls,
            "a node provider answers null for blocks below its own newest block; the steps that \
             need those blocks wait"
        ),
        Alert::SafeBelowFinalized {
            chain,
            safe,
            finalized,
        } => tracing::error!(
            alert = name,
            chain = chain.get(),
            safe,
            finalized,
            "the providers' safe block is below their finalized block"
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
