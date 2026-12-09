//! Chain reading: one chain followed through two independent node providers. The reader stores
//! a block fingerprint for every block both providers return with the same block facts, recovers
//! from a reorg, and runs once per chain (`docs/data-model.md`, "Rules that keep the data
//! correct"). An app delivers goods when the engine says an order is paid, so the reader never
//! stores a block that one provider alone vouches for.

mod alert;
mod facts;
mod provider;
mod reader;
mod store;

use std::time::Duration;

pub use alert::{Alert, Waited};
pub use facts::{BlockFacts, ChainLog};
pub use provider::{Endpoints, ProviderError, ProviderName, SameEndpoint};
pub use reader::{ChainReader, Polled, ReaderError, StartError};

/// The most blocks one read asks a provider for, the re-read stored tip included, and the most
/// blocks one poll stores, a recovery included. Base Sepolia makes one block every 0.2 s (`docs/requirements.md`, appendix "Finality"), so a reader
/// that made a round trip per block could not catch up after a pause. 100 is a starting value:
/// the providers' batch limits, which fix it, are measured in unit U15.
pub const MAX_BLOCKS_PER_POLL: u64 = 100;

/// How long the reader waits after a poll that left nothing more to read. One second is five
/// Base Sepolia blocks, so a block is stored about a second after both providers have it. A
/// starting value, like `MAX_BLOCKS_PER_POLL`, until unit U15 measures the providers.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The longest one provider call may take before the provider counts as unreachable for that
/// poll. The read of a poll range is one call: the batch of up to `MAX_BLOCKS_PER_POLL` header
/// requests and the batch of log requests that follows it share one bound. Two poll intervals:
/// a provider that answers slower than that holds every `paid` message back by more than ten
/// Base Sepolia blocks. A starting value until unit U15 measures the providers.
pub const PROVIDER_CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// `lock_timeout` of the reader's session, so of every statement the reader runs, reads and
/// writes. A write waits for the lock the database's fingerprint check takes, which another write
/// of the same chain's fingerprints holds for milliseconds, and only this reader writes them. A
/// read waits only for a session that holds a table in ACCESS EXCLUSIVE mode, such as a schema
/// change. A wait of one poll interval therefore means a stuck session elsewhere, and the reader
/// alerts instead of stalling without a sound.
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(1);
