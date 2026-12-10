//! What one node provider says about one block. Two providers agree on a block exactly when their
//! block facts are equal.

use alloy_primitives::{Address, B256, Bloom, Bytes};

/// One log of a block that a checkout contract or a token of the chain emitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChainLog {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Bytes,
    pub transaction_hash: B256,
    /// The log's position in its block.
    pub log_index: u64,
}

/// One provider's answer for one block: its header fields, its logs bloom, and its logs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlockFacts {
    pub number: u64,
    pub hash: B256,
    pub parent_hash: B256,
    /// The block's timestamp in unix seconds.
    pub time: u64,
    /// The header's `logsBloom`: every address and topic that logged in the block is in it.
    pub logs_bloom: Bloom,
    /// When `logs_bloom` may hold the address of a checkout contract row of the chain: every log
    /// that a checkout contract row or a token row of the chain emitted in the block, in log index
    /// order. Otherwise empty, since the block then holds no checkout contract log.
    pub logs: Vec<ChainLog>,
}

/// The first height at which the two providers' block facts differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Conflict {
    pub number: u64,
    pub primary_hash: B256,
    pub secondary_hash: B256,
}

/// The blocks both providers returned with equal facts, from the first block of the two views up
/// to the height where one view ends or the two differ, and the conflict at that height, if any.
/// Both views start at the same height.
pub(crate) fn agree(
    primary: Vec<BlockFacts>,
    secondary: Vec<BlockFacts>,
) -> (Vec<BlockFacts>, Option<Conflict>) {
    let mut agreed = Vec::with_capacity(primary.len().min(secondary.len()));
    for (ours, theirs) in primary.into_iter().zip(secondary) {
        if ours != theirs {
            let conflict = Conflict {
                number: ours.number,
                primary_hash: ours.hash,
                secondary_hash: theirs.hash,
            };
            return (agreed, Some(conflict));
        }
        agreed.push(ours);
    }
    (agreed, None)
}
