//! Chain reading: one chain followed through two independent node providers. The reader stores
//! a block fingerprint for every block both providers return with the same block facts, turns the
//! block's checkout contract logs into payment records, applies each record to its order through
//! the one write path of an order's status, recovers from a reorg, and runs once per chain
//! (`docs/data-model.md`, "Rules that keep the data correct"). An app delivers goods when the
//! engine says an order is paid, so the reader never stores a block that one provider alone
//! vouches for.

mod alert;
mod facts;
mod message;
mod orders;
mod payments;
mod provider;
mod reader;
mod store;
mod write;

use std::time::Duration;

pub use alert::{Alert, PaymentAlert, Waited};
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

/// The longest one database step of the reader may take: a read, or a transaction from its first
/// statement to its commit. The reader bounds it itself, so the bound also holds for a statement
/// that is slow for a reason other than a lock and for a connection that never answers. The
/// slowest step is a recovery's transaction: with `MAX_BLOCKS_PER_POLL` blocks that each hold a
/// payment, it drops 100 payment records, decides their 100 orders, and stores and applies 100
/// new records. The whole poll of that recovery, provider reads included, took 0.18 s to 0.94 s
/// in five runs on a laptop with other test runs beside it
/// (`reorg_payments::the_slowest_recovery_step_ends_far_within_the_database_step_bound`). Ten
/// seconds is ten times the slowest run, and a step that runs out of it stops the reader.
pub const DATABASE_STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// `client_connection_check_interval` of the reader's session: how often the server checks, while
/// a statement of the reader runs, that the reader still holds the connection. When a step runs
/// out of `DATABASE_STEP_TIMEOUT`, the reader closes its connection, and the server ends the
/// session within this interval even while the statement still runs, which frees the chain's lock
/// for the next reader.
pub const CLIENT_CONNECTION_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// The most payment records the check of every poll applies. The check goes on from where the
/// last one stopped and starts over once it reaches the end, so a record that stays not applied
/// never keeps a later one from its turn. One record takes a few statements, so 100 records stay
/// far below `DATABASE_STEP_TIMEOUT`, like the 100 blocks of a poll.
pub const MAX_RECORDS_PER_CHECK: u32 = 100;
