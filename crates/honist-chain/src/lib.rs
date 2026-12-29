//! Chain reading: one chain followed through two independent node providers. The reader stores
//! a block fingerprint for every block both providers return with the same block facts, turns the
//! block's checkout contract logs into payment records, applies each record to its order through
//! the one write path of an order's status, recovers from a reorg, and runs once per chain
//! (`docs/data-model.md`, "Rules that keep the data correct"). An app delivers goods when the
//! engine says an order is `unsafe`, so the reader never stores a block that one provider alone
//! vouches for.

mod alert;
mod facts;
mod message;
mod orders;
mod payments;
mod provider;
mod reader;
mod settle;
mod store;
mod write;

use std::time::Duration;

pub use alert::{Alert, Level, PaymentAlert, Step, Waited};
pub use provider::{Endpoints, ProviderError, ProviderName, SameOrigin};
pub use reader::{ChainReader, Polled, ReaderError, StartError};

/// The most blocks one read asks a provider for, the re-read stored tip included, and the most
/// blocks one poll stores, a recovery included. Base Sepolia makes one block every 0.2 s
/// (`docs/requirements.md`, appendix "Finality"), so a reader that made a round trip per block
/// could not catch up after a pause. Providers limit batches below this: measured on 2026-12-17,
/// `https://sepolia.base.org` answers 25 requests a second, counted per request inside a batch, and
/// gives an error to the requests past that or HTTP 429 to the whole batch; thirdweb refuses a
/// batch above 25 with HTTP 413, and one of its nodes above 10; Tenderly answers 10 headers in a
/// batch and refuses 100 with HTTP 429; PublicNode answers a batch of 100. So the reader starts
/// each kind of batch at this size and halves it after a refusal, and 100 stays the most it ever
/// asks for.
pub const MAX_BLOCKS_PER_POLL: u64 = 100;

/// How long the reader waits after a poll that left nothing more to read. One second is five
/// Base Sepolia blocks, so a block is stored about a second after both providers have it. A
/// starting value until unit U15 measures the providers.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The longest one provider call may take before the provider counts as unreachable for that
/// poll. The read of a poll range is one call: the batch of header requests and the batch of log
/// requests that follows it share one bound. Two poll intervals:
/// a provider that answers slower than that holds every `unsafe` message back by more than ten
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

/// The most orders, or payment records, that each step at the `safe` or the `finalized` level
/// reads in one poll: the order id used with other terms, the expiry for the deadline, and the
/// finality step. An order takes a few statements, so 100 stay far below `DATABASE_STEP_TIMEOUT`,
/// like the check's 100 records. The expiry step sends each provider three batches in turn: the
/// `paidBy` batch, one call per due order, so at most this many; then the search batch of the
/// second fetch, at most `MAX_REFETCH_WINDOWS_PER_POLL` windows for at most
/// `MAX_REFETCH_ORDERS_PER_POLL` orders, unless one order's range alone needs more windows; then
/// the by-hash log batch, one request per block the searches found, and a checkout contract emits
/// one `OrderPaid` log per order id, so at most `MAX_REFETCH_ORDERS_PER_POLL`. The expiry and the
/// finality step go on in the next poll from where this one stopped and start over once they
/// reach the end, as the check does, so an order a step cannot move never keeps a later one from
/// its turn. Each step's own batch, which halves after a provider refuses a batch of that step,
/// caps the orders of the expiry and the finality step further: providers refuse batches above 10
/// or 25 requests (measured on 2026-12-17, see `MAX_BLOCKS_PER_POLL`).
pub const MAX_ORDERS_PER_STEP: u32 = 100;

/// The most blocks one `eth_getLogs` request of the second fetch spans: the fetch of a checkout
/// contract's `OrderPaid` logs for one order id, made when the contract shows a payer the engine
/// holds no payment record for. One request per window, all in one batch. Measured on 2026-12-17,
/// Tenderly answers five windows of 1,000 blocks in a batch, and `https://sepolia.base.org` spans
/// at most 200 blocks, so `honist run` checks at its start that each provider answers one request
/// over this many blocks.
pub const REFETCH_WINDOW_BLOCKS: u64 = 1_000;

/// The most `eth_getLogs` windows the second fetch of one poll sends to each provider: the size of
/// the largest header batch a poll sends, `MAX_BLOCKS_PER_POLL`, and never more than the reader's
/// batch. An order whose range alone needs more windows is fetched alone, in a poll of its own, so
/// no order goes without its fetch.
pub const MAX_REFETCH_WINDOWS_PER_POLL: u64 = MAX_BLOCKS_PER_POLL;

/// The most orders the second fetch of one poll fetches for. An order of the default 15-minute
/// lifetime (`docs/requirements.md`, `ORDER_TTL`) spans 4,500 Base Sepolia blocks of 0.2 s, five
/// windows of `REFETCH_WINDOW_BLOCKS`, so 20 such orders fill `MAX_REFETCH_WINDOWS_PER_POLL`. The
/// expiry step goes on with the next order in the next poll.
pub const MAX_REFETCH_ORDERS_PER_POLL: usize = 20;

/// The most block fingerprints one poll deletes below the lower `finalized` block number. A poll
/// stores at most `MAX_BLOCKS_PER_POLL` blocks, so a prune of as many keeps pace with the reader
/// and catches up after a pause.
pub const MAX_PRUNED_PER_POLL: u64 = MAX_BLOCKS_PER_POLL;

/// How many polls in a row a provider answers null for the header of a block below its own newest
/// block before the reader raises `provider_null_headers`: ten, ten seconds at `POLL_INTERVAL`. A
/// provider behind a load balancer can answer `eth_blockNumber` from one node and a header request
/// from another that lacks the newest blocks for a moment, and the next poll asks again. While a
/// provider answers so, every step that needs that block waits: the reader stores no block from
/// that height on, or holds back expiry, finality, or the prune, and no other alert sounds until
/// the stored tip is `MAX_BLOCKS_PER_POLL` blocks behind. Ten seconds is the longest of
/// `LOG_RECHECK_DELAYS`, the time the reader gives a provider to index a block. A starting value
/// until unit U15 measures the providers.
pub const NULL_HEADER_ALERT_POLLS: u32 = 10;

/// How long Base and Base Sepolia take per block: 1,000 blocks span 200 s on each (measured on
/// 2026-12-12).
const BASE_BLOCK_TIME: Duration = Duration::from_millis(200);

/// How many blocks Base makes in `time`.
const fn base_blocks(time: Duration) -> u64 {
    (time.as_millis() / BASE_BLOCK_TIME.as_millis()) as u64
}

/// When the reader asks both providers again for the logs of a stored block whose `logsBloom` may
/// hold an `OrderPaid` log of a checkout contract row while neither provider's log answer held one,
/// counted from when it first got that answer. A provider can answer the log request of its newest
/// block with an empty list while it still indexes that block (Infura's "Fetching block ranges"
/// page advises a retry). The reader stores such a block at once, like any other block, so a
/// stranger who fills a bloom holds nothing back. One second is one poll interval, and ten seconds
/// ten. Starting values until unit U15 measures how long the providers take to index a block.
pub const LOG_RECHECK_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
];

/// The most blocks the reader remembers for a recheck at `LOG_RECHECK_DELAYS`: 100, twice the 50
/// blocks Base makes in the longest delay. When the list is full, the reader forgets the oldest
/// block, whose payment, if it holds one, the expiry step's read of the stored payer finds.
pub const MAX_RECHECKED_BLOCKS: usize =
    2 * base_blocks(LOG_RECHECK_DELAYS[LOG_RECHECK_DELAYS.len() - 1]) as usize;

/// How far the highest stored block may lie above the lower of the two providers' `safe` numbers
/// before the reader raises `level_behind`: 9,000 blocks, thirty minutes of Base blocks. A provider
/// whose `safe` number stops rising holds the lower number with it, and the expiry for the
/// deadline then stops for every order. A starting value until the deploy unit measures the real
/// lag.
pub const MAX_SAFE_LAG_BLOCKS: u64 = base_blocks(Duration::from_secs(30 * 60));

/// How far the highest stored block may lie above the lower of the two providers' `finalized`
/// numbers before the reader raises `level_behind`: 18,000 blocks, sixty minutes of Base blocks. A
/// provider whose `finalized` number stops rising stops finality and the prune for every order. A
/// starting value until the deploy unit measures the real lag.
pub const MAX_FINALIZED_LAG_BLOCKS: u64 = base_blocks(Duration::from_secs(60 * 60));
