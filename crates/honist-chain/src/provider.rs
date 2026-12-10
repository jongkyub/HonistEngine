//! One node provider's JSON-RPC endpoint and the reads the reader makes through it. Every call
//! is bounded by `PROVIDER_CALL_TIMEOUT`. A provider URL carries the provider's API key in its
//! path or query, so no error and no `Debug` output of this module holds the URL or a part of it.

use std::fmt;
use std::future::Future;

use alloy_primitives::{Address, B256, Bloom};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_eth::{BlockNumberOrTag, Filter, Log};
use alloy_transport::TransportError;
use honist_checkout::ChainId;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use url::Url;

use crate::PROVIDER_CALL_TIMEOUT;
use crate::facts::{BlockFacts, ChainLog};
use crate::store::Contracts;

/// What stands for a part of a provider URL in a text.
const REDACTED: &str = "***";

/// The two JSON-RPC endpoints the reader reads one chain through, `RPC_URL_PRIMARY` and
/// `RPC_URL_SECONDARY` in the deployment settings. Its `Debug` output shows neither URL.
#[derive(Clone)]
pub struct Endpoints {
    primary: Url,
    secondary: Url,
}

impl fmt::Debug for Endpoints {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoints").finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("the primary and the secondary provider are the same endpoint")]
pub struct SameEndpoint;

impl Endpoints {
    /// Refuses two equal endpoints: one provider read twice is not two providers that agree.
    pub fn new(primary: Url, secondary: Url) -> Result<Self, SameEndpoint> {
        if primary == secondary {
            return Err(SameEndpoint);
        }
        Ok(Self { primary, secondary })
    }

    pub(crate) fn connect(self, chain: ChainId) -> Pair<Provider> {
        Pair {
            primary: Provider::new(chain, ProviderName::Primary, self.primary),
            secondary: Provider::new(chain, ProviderName::Secondary, self.secondary),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderName {
    Primary,
    Secondary,
}

impl ProviderName {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
        }
    }
}

impl fmt::Display for ProviderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One value from each provider.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pair<T> {
    pub primary: T,
    pub secondary: T,
}

/// Every text of a provider error has each part of the provider's URL replaced by `***`.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("no answer within {PROVIDER_CALL_TIMEOUT:?}")]
    TimedOut,
    /// No answer reached the reader, or the provider answered with an error.
    #[error("{0}")]
    Rpc(String),
    /// The answer does not answer the request, such as a block of another number than the one
    /// asked for, a log of another block than the one asked for, or a quantity that is not a hex
    /// string.
    #[error("{0}")]
    BadAnswer(String),
}

impl ProviderError {
    fn redacted(self, url: &UrlParts) -> Self {
        match self {
            Self::TimedOut => Self::TimedOut,
            Self::Rpc(text) => Self::Rpc(url.redact(&text)),
            Self::BadAnswer(text) => Self::BadAnswer(url.redact(&text)),
        }
    }
}

/// A JSON-RPC quantity: a JSON string of `0x` and at least one hex digit, whose value fits in a
/// `u64`. Any other answer, such as `"0x"` or a JSON number, does not answer the request.
#[derive(Clone, Copy, Debug)]
struct Quantity(u64);

impl<'de> Deserialize<'de> for Quantity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        // `from_str_radix` refuses no digits and more than 64 bits, and takes a leading sign,
        // which the digit check refuses.
        text.strip_prefix("0x")
            .filter(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|digits| u64::from_str_radix(digits, 16).ok())
            .map(Self)
            .ok_or_else(|| D::Error::custom(format!("{text:?} is not a hex quantity of 64 bits")))
    }
}

/// The header fields the reader keeps, read from `eth_getBlockByNumber`. Only these are parsed,
/// so a chain whose blocks carry fields an Ethereum header lacks reads the same.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Header {
    number: Quantity,
    hash: B256,
    parent_hash: B256,
    timestamp: Quantity,
    logs_bloom: Bloom,
}

/// The parts of a provider URL, any of which may carry the provider's API key: the URL itself,
/// its host with and without its port, user name, password, path, query, and fragment, each
/// segment of the path, and each name and value of the query, as written and decoded. Longest
/// first, so a part is replaced whole before a shorter part inside it.
struct UrlParts(Vec<String>);

impl UrlParts {
    fn of(url: &Url) -> Self {
        let mut parts = vec![url.as_str().to_owned(), url.username().to_owned()];
        parts.extend(url.host_str().map(str::to_owned));
        parts.extend(
            url.host_str()
                .zip(url.port())
                .map(|(host, port)| format!("{host}:{port}")),
        );
        parts.extend(url.password().map(str::to_owned));
        parts.push(url.path().trim_matches('/').to_owned());
        parts.extend(url.path_segments().into_iter().flatten().map(str::to_owned));
        parts.extend(url.query().map(str::to_owned));
        parts.extend(
            url.query()
                .into_iter()
                .flat_map(|query| query.split(['&', '=']))
                .map(str::to_owned),
        );
        parts.extend(
            url.query_pairs()
                .flat_map(|(name, value)| [name.into_owned(), value.into_owned()]),
        );
        parts.extend(url.fragment().map(str::to_owned));
        parts.retain(|part| !part.is_empty());
        parts.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        parts.dedup();
        Self(parts)
    }

    fn redact(&self, text: &str) -> String {
        self.0.iter().fold(text.to_owned(), |text, part| {
            text.replace(part.as_str(), REDACTED)
        })
    }
}

pub(crate) struct Provider {
    chain: ChainId,
    pub name: ProviderName,
    client: RpcClient,
    url: UrlParts,
}

impl fmt::Debug for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Provider")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl Provider {
    fn new(chain: ChainId, name: ProviderName, url: Url) -> Self {
        Self {
            chain,
            name,
            url: UrlParts::of(&url),
            client: RpcClient::new_http(url),
        }
    }

    /// Runs `call` within `PROVIDER_CALL_TIMEOUT`. Every error of the provider leaves through
    /// here, with each part of the URL replaced.
    async fn bounded<T>(
        &self,
        call: impl Future<Output = Result<T, ProviderError>>,
    ) -> Result<T, ProviderError> {
        tokio::time::timeout(PROVIDER_CALL_TIMEOUT, call)
            .await
            .unwrap_or(Err(ProviderError::TimedOut))
            .map_err(|error| error.redacted(&self.url))
    }

    pub async fn chain_id(&self) -> Result<u64, ProviderError> {
        self.bounded(async {
            let id: Quantity = self
                .client
                .request_noparams("eth_chainId")
                .await
                .map_err(rpc)?;
            Ok(id.0)
        })
        .await
    }

    /// The number of the newest block.
    pub async fn head(&self) -> Result<u64, ProviderError> {
        self.bounded(async {
            let head: Quantity = self
                .client
                .request_noparams("eth_blockNumber")
                .await
                .map_err(rpc)?;
            Ok(head.0)
        })
        .await
    }

    /// The number of the newest block at the `finalized` level.
    pub async fn finalized(&self) -> Result<u64, ProviderError> {
        self.bounded(async {
            let header: Option<Header> = self
                .client
                .request("eth_getBlockByNumber", (BlockNumberOrTag::Finalized, false))
                .await
                .map_err(rpc)?;
            let header =
                header.ok_or_else(|| ProviderError::BadAnswer("no finalized block".to_owned()))?;
            Ok(header.number.0)
        })
        .await
    }

    /// The hash of each block from `from` to `to`, `None` where the provider lacks the block.
    pub async fn hashes(&self, from: u64, to: u64) -> Result<Vec<Option<B256>>, ProviderError> {
        self.bounded(async {
            let mut batch = self.client.new_batch();
            let headers = add_headers(&mut batch, from, to)?;
            batch.send().await.map_err(rpc)?;
            let mut hashes = Vec::with_capacity(headers.len());
            for (number, header) in (from..=to).zip(headers) {
                let header = header.await.map_err(rpc)?;
                hashes.push(
                    header
                        .map(|h| checked(number, h))
                        .transpose()?
                        .map(|h| h.hash),
                );
            }
            Ok(hashes)
        })
        .await
    }

    /// The block facts of the blocks from `from` to `to`, read in at most two batches within one
    /// time bound: a header request per block, then a log request by block hash for each block
    /// whose bloom may hold the address of one of `contracts`' checkout contracts. The answer
    /// stops before the first block whose header the provider answers with null, or whose log
    /// request it answers with an error: the provider lacks that block. A later poll reads that
    /// block again.
    pub async fn blocks(
        &self,
        from: u64,
        to: u64,
        contracts: &Contracts,
    ) -> Result<Vec<BlockFacts>, ProviderError> {
        self.bounded(async {
            let mut batch = self.client.new_batch();
            let headers = add_headers(&mut batch, from, to)?;
            batch.send().await.map_err(rpc)?;
            let mut blocks: Vec<BlockFacts> = Vec::with_capacity(headers.len());
            for (number, header) in (from..=to).zip(headers) {
                let Some(header) = header.await.map_err(rpc)? else {
                    break;
                };
                let header = checked(number, header)?;
                blocks.push(BlockFacts {
                    number,
                    hash: header.hash,
                    parent_hash: header.parent_hash,
                    time: header.timestamp.0,
                    logs_bloom: header.logs_bloom,
                    logs: Vec::new(),
                });
            }
            self.add_logs(&mut blocks, contracts).await?;
            Ok(blocks)
        })
        .await
    }

    /// Reads, in one batch, the logs of each block of `blocks` whose bloom may hold a checkout
    /// contract's address: one `eth_getLogs` request per block, by the block's hash (EIP-234),
    /// from every address of `contracts`. A node that does not hold the block a hash names answers
    /// with an error, so `blocks` is cut before the first block whose request gets one, and that
    /// error is one warn event, with each part of the URL replaced, and no alert: a node that
    /// lags behind its own head answers so for a moment.
    async fn add_logs(
        &self,
        blocks: &mut Vec<BlockFacts>,
        contracts: &Contracts,
    ) -> Result<(), ProviderError> {
        let reads: Vec<usize> = (0..blocks.len())
            .filter(|&position| contracts.may_hold_checkout_log(&blocks[position].logs_bloom))
            .collect();
        if reads.is_empty() {
            return Ok(());
        }
        let addresses = contracts.log_addresses();
        let mut batch = self.client.new_batch();
        let answers = reads
            .iter()
            .map(|&position| {
                let filter = Filter::new()
                    .at_block_hash(blocks[position].hash)
                    .address(addresses.clone());
                batch
                    .add_call::<_, Vec<Log>>("eth_getLogs", &(filter,))
                    .map_err(rpc)
            })
            .collect::<Result<Vec<_>, _>>()?;
        batch.send().await.map_err(rpc)?;
        for (position, answer) in reads.into_iter().zip(answers) {
            let logs = match answer.await {
                Ok(logs) => logs,
                Err(error) if error.is_error_resp() => {
                    tracing::warn!(
                        warning = "log_request_failed",
                        chain = self.chain.get(),
                        number = blocks[position].number,
                        provider = self.name.as_str(),
                        error = %self.url.redact(&error.to_string()),
                        "a provider refused the log request of a block; the poll stops before it"
                    );
                    blocks.truncate(position);
                    return Ok(());
                }
                Err(error) => return Err(rpc(error)),
            };
            let block = &mut blocks[position];
            let mut chain_logs = logs
                .into_iter()
                .map(|log| chain_log(block, log, &addresses))
                .collect::<Result<Vec<_>, _>>()?;
            // A provider may list a block's logs in another order, which changes nothing in the
            // block.
            chain_logs.sort_by_key(|log| log.log_index);
            block.logs = chain_logs;
        }
        Ok(())
    }
}

type HeaderWaiter = alloy_rpc_client::Waiter<Option<Header>>;

fn add_headers(
    batch: &mut alloy_rpc_client::BatchRequest<'_>,
    from: u64,
    to: u64,
) -> Result<Vec<HeaderWaiter>, ProviderError> {
    (from..=to)
        .map(|number| {
            batch
                .add_call(
                    "eth_getBlockByNumber",
                    &(BlockNumberOrTag::Number(number), false),
                )
                .map_err(rpc)
        })
        .collect()
}

fn checked(number: u64, header: Header) -> Result<Header, ProviderError> {
    if header.number.0 != number {
        return Err(ProviderError::BadAnswer(format!(
            "asked for block {number}, got block {}",
            header.number.0
        )));
    }
    Ok(header)
}

/// One log of the answer to the log request of `block` from `addresses`. A log that names another
/// block hash or block number, is marked removed, or comes from an address the request did not
/// name does not answer that request.
fn chain_log(
    block: &BlockFacts,
    log: Log,
    addresses: &[Address],
) -> Result<ChainLog, ProviderError> {
    let (Some(block_hash), Some(number), Some(transaction_hash), Some(log_index)) = (
        log.block_hash,
        log.block_number,
        log.transaction_hash,
        log.log_index,
    ) else {
        return Err(ProviderError::BadAnswer(format!(
            "log without its block, transaction, or index: {log:?}"
        )));
    };
    let address = log.inner.address;
    if block_hash != block.hash
        || number != block.number
        || log.removed
        || !addresses.contains(&address)
    {
        return Err(ProviderError::BadAnswer(format!(
            "asked for the logs of block {} {} from {addresses:?}, got a log of block {number} \
             {block_hash} from {address}, removed: {}",
            block.number, block.hash, log.removed
        )));
    }
    Ok(ChainLog {
        address,
        topics: log.inner.data.topics().to_vec(),
        data: log.inner.data.data,
        transaction_hash,
        log_index,
    })
}

/// An answer that does not parse as the requested type does not answer the request.
fn rpc(error: TransportError) -> ProviderError {
    if error.is_deser_error() {
        ProviderError::BadAnswer(error.to_string())
    } else {
        ProviderError::Rpc(error.to_string())
    }
}
