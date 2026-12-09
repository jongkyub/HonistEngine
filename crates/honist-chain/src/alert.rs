//! The alerts the chain reader raises for the operator (`docs/runbook.md`).

use alloy_primitives::B256;
use honist_checkout::ChainId;

use crate::provider::ProviderName;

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
    /// A statement of the reader waited `LOCK_TIMEOUT` for a lock another session holds. The poll
    /// ended there and stored nothing more, and the next poll tries again.
    LockTimeout { chain: ChainId, waited: Waited },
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
}

/// The statement that waited for a lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waited {
    /// The read of the chain's checkout contract rows and token rows.
    ContractRows,
    /// A read of the chain's stored block fingerprints.
    StoredBlocks,
    /// The write transaction that stores block `number`, or in a recovery deletes the replaced
    /// blocks and stores the new chain from `number`.
    Write { number: u64 },
}

impl Waited {
    /// The `waited` field of the `lock_timeout` alert.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ContractRows => "contract_rows",
            Self::StoredBlocks => "stored_blocks",
            Self::Write { .. } => "write",
        }
    }

    const fn number(self) -> Option<u64> {
        match self {
            Self::Write { number } => Some(number),
            Self::ContractRows | Self::StoredBlocks => None,
        }
    }
}

impl Alert {
    /// The alert's stable name, the `alert` field of its event.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::ProviderUnreachable { .. } => "provider_unreachable",
            Self::ProvidersDisagree { .. } => "providers_disagree",
            Self::FinalizedBlockReplaced { .. } => "finalized_block_replaced",
            Self::LockTimeout { .. } => "lock_timeout",
            Self::ReaderStalled { .. } => "reader_stalled",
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
        Alert::LockTimeout { chain, waited } => tracing::error!(
            alert = name,
            chain = chain.get(),
            waited = waited.as_str(),
            number = waited.number(),
            "a statement waited too long for a database lock; the poll stored nothing more"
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
    }
}
