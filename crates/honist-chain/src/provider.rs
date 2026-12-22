//! One node provider's JSON-RPC endpoint and the reads the reader makes through it. Every call
//! is bounded by `PROVIDER_CALL_TIMEOUT`. A provider URL carries the provider's API key in its
//! path or query, so no error and no `Debug` output of this module holds the URL or a part of it.

use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use alloy_primitives::{Address, B256, Bloom, Bytes};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_eth::{BlockNumberOrTag, Filter, Log};
use alloy_sol_types::SolCall;
use alloy_sol_types::abi::AbiDecoderConfig;
use alloy_transport::TransportError;
use honist_checkout::{ChainId, ORDER_PAID_TOPIC0, OrderId};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::json;
use url::{Host, Url};

use crate::facts::{BlockFacts, ChainLog};
use crate::store::Contracts;
use crate::{PROVIDER_CALL_TIMEOUT, REFETCH_WINDOW_BLOCKS};

mod abi {
    // The path is relative to this crate's manifest directory, as in `honist-checkout`, so the
    // `paidBy` call is the one solc compiles into the checkout contract.
    alloy_sol_types::sol!("../../contracts/src/ICheckout.sol");
}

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
#[error("the primary and the secondary provider have one scheme, host, and port")]
pub struct SameOrigin;

/// The scheme, the host, and the port of `url`, with the scheme's default port when the URL names
/// none. Two providers differ in these. A path, a query, a fragment, or a user name does not make
/// another provider: one provider reached with two API keys on one host is still one provider.
fn origin(url: &Url) -> (&str, Option<Host<&str>>, Option<u16>) {
    (url.scheme(), url.host(), url.port_or_known_default())
}

impl Endpoints {
    /// Refuses two endpoints of one origin: one provider read twice is not two providers that
    /// agree.
    pub fn new(primary: Url, secondary: Url) -> Result<Self, SameOrigin> {
        if origin(&primary) == origin(&secondary) {
            return Err(SameOrigin);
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

/// The numbers of one provider's newest blocks at the `safe` and the `finalized` level, or the
/// lower of the two providers' numbers for each level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Levels {
    pub safe: u64,
    pub finalized: u64,
}

/// What one provider returns at a stored block, read by [`Provider::at_block`].
#[derive(Debug)]
pub(crate) struct AtBlock {
    /// The hash of the provider's block at the asked number, `None` when it lacks the block.
    pub hash: Option<B256>,
    /// The answer to `retired()` of each asked contract at the asked hash, in the asked order.
    /// Empty when `hash` is not the asked hash: a provider that holds another block at that number
    /// may refuse a call by the asked hash.
    pub retired: Vec<CallAnswer<bool>>,
}

/// One provider's answer to one `eth_call` of a batch, whose function returns a `T`. Each call's
/// answer stands alone: one that is not a `T` leaves the other answers of the batch as they are.
#[derive(Debug)]
pub(crate) enum CallAnswer<T> {
    /// The answer decodes: what the function returns.
    Read(T),
    /// The answer is not exactly the ABI encoding of one `T`, such as `0x`, which a call to an
    /// address without code at the block answers, or a `T` with more bytes after it.
    Unreadable(Bytes),
    /// The provider answered the call with an error of its own, gave no answer to it, or gave an
    /// answer that is not hex bytes. The text has each part of the URL replaced.
    Failed(ProviderError),
}

/// One read of the second fetch: the `OrderPaid` logs of checkout contract `contract` whose topic
/// 1 is `order`'s id, from block `from` to block `to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Refetch {
    pub contract: Address,
    pub order: OrderId,
    pub from: u64,
    pub to: u64,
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
    /// The block number of the provider's last `eth_blockNumber` answer, 0 before one.
    newest: AtomicU64,
    /// A `HeaderAnswers` as its number: what the provider's header answers for blocks below
    /// `newest` said since [`Provider::take_header_answers`] last ran.
    header_answers: AtomicU8,
    /// Whether the provider answered one request of a batch with an error, or gave no answer to
    /// it, since [`Provider::take_refused`] last ran.
    refused: AtomicBool,
}

/// What a provider's header answers for blocks below its own newest block said over one poll, in
/// rising order: a null answer outweighs any number of headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum HeaderAnswers {
    /// The provider was asked for no header below its newest block.
    NotAsked = 0,
    /// The provider answered every header it was asked for below its newest block.
    Answered = 1,
    /// The provider answered null for at least one header below its newest block.
    Null = 2,
}

impl HeaderAnswers {
    fn from_number(number: u8) -> Self {
        match number {
            0 => Self::NotAsked,
            1 => Self::Answered,
            _ => Self::Null,
        }
    }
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
            newest: AtomicU64::new(0),
            header_answers: AtomicU8::new(HeaderAnswers::NotAsked as u8),
            refused: AtomicBool::new(false),
        }
    }

    /// Notes that the provider refused one request of a batch.
    fn note_refusal(&self) {
        self.refused.store(true, Ordering::Relaxed);
    }

    /// `answer`, one request's answer of a batch, after it notes an error as a refusal.
    fn noted<T, E>(&self, answer: Result<T, E>) -> Result<T, E> {
        if answer.is_err() {
            self.note_refusal();
        }
        answer
    }

    /// Whether the provider refused one request of a batch since the last call.
    pub(crate) fn take_refused(&self) -> bool {
        self.refused.swap(false, Ordering::Relaxed)
    }

    /// Notes the provider's answer for the header of block `number`: a header, or null. Only a
    /// block below the provider's last newest block counts: the newest block itself may still be
    /// on its way to the node that answers a header request.
    fn saw_header(&self, number: u64, header: bool) {
        if number >= self.newest.load(Ordering::Relaxed) {
            return;
        }
        let answer = if header {
            HeaderAnswers::Answered
        } else {
            HeaderAnswers::Null
        };
        self.header_answers
            .fetch_max(answer as u8, Ordering::Relaxed);
    }

    /// What the provider's header answers below its newest block said since the last call.
    pub(crate) fn take_header_answers(&self) -> HeaderAnswers {
        HeaderAnswers::from_number(
            self.header_answers
                .swap(HeaderAnswers::NotAsked as u8, Ordering::Relaxed),
        )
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

    /// The number of the newest block, which the provider's later header answers are measured
    /// against.
    pub async fn head(&self) -> Result<u64, ProviderError> {
        let head = self
            .bounded(async {
                let head: Quantity = self
                    .client
                    .request_noparams("eth_blockNumber")
                    .await
                    .map_err(rpc)?;
                Ok(head.0)
            })
            .await?;
        self.newest.store(head, Ordering::Relaxed);
        Ok(head)
    }

    /// The numbers of the newest blocks at the `safe` and the `finalized` level, read in one
    /// batch. A provider that answers either with null has no such block to give, which fails it.
    pub async fn levels(&self) -> Result<Levels, ProviderError> {
        self.bounded(async {
            let mut batch = self.client.new_batch();
            let safe: HeaderWaiter = batch
                .add_call("eth_getBlockByNumber", &(BlockNumberOrTag::Safe, false))
                .map_err(rpc)?;
            let finalized: HeaderWaiter = batch
                .add_call(
                    "eth_getBlockByNumber",
                    &(BlockNumberOrTag::Finalized, false),
                )
                .map_err(rpc)?;
            batch.send().await.map_err(rpc)?;
            let safe = safe.await.map_err(rpc)?;
            let finalized = finalized.await.map_err(rpc)?;
            let safe = safe.ok_or_else(|| ProviderError::BadAnswer("no safe block".to_owned()))?;
            let finalized = finalized
                .ok_or_else(|| ProviderError::BadAnswer("no finalized block".to_owned()))?;
            Ok(Levels {
                safe: safe.number.0,
                finalized: finalized.number.0,
            })
        })
        .await
    }

    /// The hash of each block of `numbers`, read in one batch, `None` where the provider lacks the
    /// block. Each block's answer stands alone: a header request the provider answered with an
    /// error of its own, gave no answer to, or answered with a header that does not answer it is
    /// that error, with each part of the URL replaced, and the other blocks are as their own
    /// answers say. The call fails only when the batch does.
    pub async fn hashes(
        &self,
        numbers: &[u64],
    ) -> Result<Vec<Result<Option<B256>, ProviderError>>, ProviderError> {
        self.bounded(async {
            if numbers.is_empty() {
                return Ok(Vec::new());
            }
            let mut batch = self.client.new_batch();
            let headers = add_headers(&mut batch, numbers.iter().copied())?;
            batch.send().await.map_err(rpc)?;
            let mut hashes = Vec::with_capacity(headers.len());
            for (&number, header) in numbers.iter().zip(headers) {
                let hash = header.await.map_err(rpc).and_then(|header| {
                    self.saw_header(number, header.is_some());
                    Ok(header
                        .map(|h| checked(number, h))
                        .transpose()?
                        .map(|h| h.hash))
                });
                hashes.push(self.noted(hash).map_err(|error| error.redacted(&self.url)));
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
            let headers = add_headers(&mut batch, from..=to)?;
            batch.send().await.map_err(rpc)?;
            let mut blocks: Vec<BlockFacts> = Vec::with_capacity(headers.len());
            for (number, header) in (from..=to).zip(headers) {
                let header = header.await.map_err(rpc)?;
                self.saw_header(number, header.is_some());
                let Some(header) = header else {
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

    /// `blocks`, stored blocks that each hold their header fields and no log, each with every log
    /// of its log request: the log request of [`Provider::blocks`] for every block, without the
    /// bloom test, in one batch. Each block's answer stands alone: a log request the provider
    /// answered with an error of its own, gave no answer to, or answered with a log that does not
    /// answer it is that error, with each part of the URL replaced, and the other blocks are as
    /// their own answers say. The call fails only when the batch does.
    pub async fn logs_of(
        &self,
        blocks: Vec<BlockFacts>,
        contracts: &Contracts,
    ) -> Result<Vec<Result<BlockFacts, ProviderError>>, ProviderError> {
        self.bounded(async {
            let addresses = contracts.log_addresses();
            let answers = self.log_answers(&blocks, &addresses).await?;
            Ok(blocks
                .into_iter()
                .zip(answers)
                .map(|(mut block, answer)| {
                    let logs = answer
                        .map_err(rpc)
                        .and_then(|logs| chain_logs(&block, logs, &addresses));
                    block.logs = self
                        .noted(logs)
                        .map_err(|error| error.redacted(&self.url))?;
                    Ok(block)
                })
                .collect())
        })
        .await
    }

    /// The hash of block `number`, and the answer to `retired()` of each contract of `contracts` at
    /// the block whose hash is `block` (EIP-1898), in one batch. The call fails only when the batch
    /// or its header request does: each contract's answer is a [`CallAnswer`] of its own.
    pub async fn at_block(
        &self,
        number: u64,
        block: B256,
        contracts: &[Address],
    ) -> Result<AtBlock, ProviderError> {
        self.bounded(async {
            let by_hash = json!({ "blockHash": block });
            let mut batch = self.client.new_batch();
            let header = add_header(&mut batch, number)?;
            let data = Bytes::from(abi::ICheckout::retiredCall {}.abi_encode());
            let answers = contracts
                .iter()
                .map(|contract| {
                    let request = json!({ "to": contract, "data": data });
                    batch
                        .add_call::<_, Bytes>("eth_call", &(request, by_hash.clone()))
                        .map_err(rpc)
                })
                .collect::<Result<Vec<_>, _>>()?;
            batch.send().await.map_err(rpc)?;
            let header = header.await.map_err(rpc)?;
            self.saw_header(number, header.is_some());
            let hash = header
                .map(|header| checked(number, header))
                .transpose()?
                .map(|header| header.hash);
            if hash != Some(block) {
                return Ok(AtBlock {
                    hash,
                    retired: Vec::new(),
                });
            }
            let mut retired = Vec::with_capacity(answers.len());
            for answer in answers {
                retired.push(
                    self.call_answer::<abi::ICheckout::retiredCall>(answer)
                        .await,
                );
            }
            Ok(AtBlock { hash, retired })
        })
        .await
    }

    /// The payer `paidBy(orderId)` returns for each read of `reads`, a checkout contract and an
    /// order id, at the block whose hash is `block` (EIP-1898), in one batch. The zero address
    /// means the contract holds no payer for the order id. Each read's answer stands alone, as a
    /// [`CallAnswer`] of its own. The call fails only when the batch does.
    pub async fn paid_by(
        &self,
        reads: &[(Address, OrderId)],
        block: B256,
    ) -> Result<Vec<CallAnswer<Address>>, ProviderError> {
        self.bounded(async {
            if reads.is_empty() {
                return Ok(Vec::new());
            }
            let at = json!({ "blockHash": block });
            let mut batch = self.client.new_batch();
            let answers = reads
                .iter()
                .map(|(contract, order)| {
                    let call = abi::ICheckout::paidByCall {
                        orderId: order.to_bytes16(),
                    };
                    let request = json!({
                        "to": contract,
                        "data": Bytes::from(call.abi_encode()),
                    });
                    batch
                        .add_call::<_, Bytes>("eth_call", &(request, at.clone()))
                        .map_err(rpc)
                })
                .collect::<Result<Vec<_>, _>>()?;
            batch.send().await.map_err(rpc)?;
            let mut payers = Vec::with_capacity(answers.len());
            for answer in answers {
                payers.push(self.call_answer::<abi::ICheckout::paidByCall>(answer).await);
            }
            Ok(payers)
        })
        .await
    }

    /// `answer`, the answer to one `eth_call` of `C` in a batch, as a [`CallAnswer`] of what `C`
    /// returns. Strict decoding reads only the exact ABI encoding of one value of `C`'s return
    /// type: an answer with a byte missing, a byte after the value, or padding that is not zero is
    /// unreadable.
    async fn call_answer<C: SolCall>(
        &self,
        answer: alloy_rpc_client::Waiter<Bytes>,
    ) -> CallAnswer<C::Return> {
        match answer.await {
            Ok(answer) => {
                C::abi_decode_returns_with_config(&answer, AbiDecoderConfig::new().strict(true))
                    .map_or(CallAnswer::Unreadable(answer), CallAnswer::Read)
            }
            Err(error) => {
                self.note_refusal();
                CallAnswer::Failed(rpc(error).redacted(&self.url))
            }
        }
    }

    /// The second fetch: for each read of `reads`, the number and hash of the block of each
    /// `OrderPaid` log of the read's contract whose topic 1 is the read's order id, in the
    /// provider's order. Each read asks in windows of `REFETCH_WINDOW_BLOCKS` blocks, and every
    /// window of every read goes out in one batch. Each read's answer stands alone: a read with a
    /// window the provider answered with an error of its own, gave no answer to, or answered with
    /// a log that does not answer it is the first such error, with each part of the URL replaced,
    /// and the other reads are as their own answers say. The call fails only when the batch does.
    pub async fn order_paid_blocks(
        &self,
        reads: &[Refetch],
    ) -> Result<Vec<Result<Vec<(u64, B256)>, ProviderError>>, ProviderError> {
        self.bounded(async {
            let windows: Vec<(usize, u64, u64)> = reads
                .iter()
                .enumerate()
                .flat_map(|(read, refetch)| {
                    windows(refetch.from, refetch.to).map(move |(from, to)| (read, from, to))
                })
                .collect();
            let mut found: Vec<Result<Vec<(u64, B256)>, ProviderError>> =
                reads.iter().map(|_| Ok(Vec::new())).collect();
            if windows.is_empty() {
                return Ok(found);
            }
            let mut batch = self.client.new_batch();
            let answers = windows
                .iter()
                .map(|&(read, from, to)| {
                    let filter = Filter::new()
                        .address(reads[read].contract)
                        .event_signature(ORDER_PAID_TOPIC0)
                        .topic1(reads[read].order.to_topic())
                        .from_block(from)
                        .to_block(to);
                    batch
                        .add_call::<_, Vec<Log>>("eth_getLogs", &(filter,))
                        .map_err(rpc)
                })
                .collect::<Result<Vec<_>, _>>()?;
            batch.send().await.map_err(rpc)?;
            for (&(read, from, to), answer) in windows.iter().zip(answers) {
                let blocks = self.noted(answer.await.map_err(rpc).and_then(|logs| {
                    logs.iter()
                        .map(|log| refetched(&reads[read], from, to, log))
                        .collect::<Result<Vec<_>, _>>()
                }));
                match (&mut found[read], blocks) {
                    (Ok(earlier), Ok(blocks)) => earlier.extend(blocks),
                    (answer @ Ok(_), Err(error)) => *answer = Err(error.redacted(&self.url)),
                    (Err(_), _) => {}
                }
            }
            Ok(found)
        })
        .await
    }

    /// Reads, in one batch, the logs of each block of `blocks` whose bloom may hold a checkout
    /// contract's address: the log request of each, by the block's hash, from every address of
    /// `contracts`. A node that does not hold the block a hash names answers with an error, so
    /// `blocks` is cut before the first block whose request gets one, and that error is one warn
    /// event, with each part of the URL replaced, and no alert: a node that lags behind its own
    /// head answers so for a moment. A provider past its limit of requests a second answers so too,
    /// so the error counts as a refusal of the batch ([`Provider::take_refused`]).
    async fn add_logs(
        &self,
        blocks: &mut Vec<BlockFacts>,
        contracts: &Contracts,
    ) -> Result<(), ProviderError> {
        let reads: Vec<usize> = (0..blocks.len())
            .filter(|&position| contracts.may_hold_checkout_log(&blocks[position].logs_bloom))
            .collect();
        let addresses = contracts.log_addresses();
        let answers = self
            .log_answers(reads.iter().map(|&position| &blocks[position]), &addresses)
            .await?;
        for (position, answer) in reads.into_iter().zip(answers) {
            let logs = match answer {
                Ok(logs) => logs,
                Err(error) if error.is_error_resp() => {
                    self.note_refusal();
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
            block.logs = chain_logs(block, logs, &addresses)?;
        }
        Ok(())
    }

    /// Sends the log request of each block of `blocks`, by the block's hash (EIP-234), from
    /// `addresses`, in one batch, and returns the answer to each, in order.
    async fn log_answers<'a>(
        &self,
        blocks: impl IntoIterator<Item = &'a BlockFacts>,
        addresses: &[Address],
    ) -> Result<Vec<Result<Vec<Log>, TransportError>>, ProviderError> {
        let mut batch = self.client.new_batch();
        let answers = blocks
            .into_iter()
            .map(|block| {
                let filter = Filter::new()
                    .at_block_hash(block.hash)
                    .address(addresses.to_vec());
                batch
                    .add_call::<_, Vec<Log>>("eth_getLogs", &(filter,))
                    .map_err(rpc)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if answers.is_empty() {
            return Ok(Vec::new());
        }
        batch.send().await.map_err(rpc)?;
        let mut logs = Vec::with_capacity(answers.len());
        for answer in answers {
            logs.push(answer.await);
        }
        Ok(logs)
    }
}

type HeaderWaiter = alloy_rpc_client::Waiter<Option<Header>>;

fn add_headers(
    batch: &mut alloy_rpc_client::BatchRequest<'_>,
    numbers: impl IntoIterator<Item = u64>,
) -> Result<Vec<HeaderWaiter>, ProviderError> {
    numbers
        .into_iter()
        .map(|number| add_header(batch, number))
        .collect()
}

fn add_header(
    batch: &mut alloy_rpc_client::BatchRequest<'_>,
    number: u64,
) -> Result<HeaderWaiter, ProviderError> {
    batch
        .add_call(
            "eth_getBlockByNumber",
            &(BlockNumberOrTag::Number(number), false),
        )
        .map_err(rpc)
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

/// `logs`, the answer to the log request of `block` from `addresses`, in log index order. A log
/// that does not answer that request fails the answer.
fn chain_logs(
    block: &BlockFacts,
    logs: Vec<Log>,
    addresses: &[Address],
) -> Result<Vec<ChainLog>, ProviderError> {
    let mut chain_logs = logs
        .into_iter()
        .map(|log| chain_log(block, log, addresses))
        .collect::<Result<Vec<_>, _>>()?;
    // A provider may list a block's logs in another order, which changes nothing in the block.
    chain_logs.sort_by_key(|log| log.log_index);
    Ok(chain_logs)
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

/// The windows of at most `REFETCH_WINDOW_BLOCKS` blocks that cover the blocks from `from` to `to`,
/// lowest first: none when `from` is above `to`.
fn windows(from: u64, to: u64) -> impl Iterator<Item = (u64, u64)> {
    std::iter::successors(Some(from).filter(|&start| start <= to), move |&start| {
        start
            .checked_add(REFETCH_WINDOW_BLOCKS)
            .filter(|&next| next <= to)
    })
    .map(move |start| {
        (
            start,
            to.min(start.saturating_add(REFETCH_WINDOW_BLOCKS - 1)),
        )
    })
}

/// How many windows [`windows`] gives for the blocks from `from` to `to`.
pub(crate) fn window_count(from: u64, to: u64) -> u64 {
    to.checked_sub(from)
        .map_or(0, |span| span / REFETCH_WINDOW_BLOCKS + 1)
}

/// The number and hash of the block of `log`, one log of the answer to the window from block
/// `from` to block `to` of the second fetch `refetch`. A log that is not an `OrderPaid` log of the
/// read's contract with the read's order id as topic 1, lies outside the window, is marked removed,
/// or names no block does not answer that request.
fn refetched(
    refetch: &Refetch,
    from: u64,
    to: u64,
    log: &Log,
) -> Result<(u64, B256), ProviderError> {
    let topics = log.inner.data.topics();
    let (Some(number), Some(hash)) = (log.block_number, log.block_hash) else {
        return Err(ProviderError::BadAnswer(format!(
            "log without its block: {log:?}"
        )));
    };
    if log.inner.address != refetch.contract
        || topics.first() != Some(&ORDER_PAID_TOPIC0)
        || topics.get(1) != Some(&refetch.order.to_topic())
        || !(from..=to).contains(&number)
        || log.removed
    {
        return Err(ProviderError::BadAnswer(format!(
            "asked for the OrderPaid logs of {} with order id {} from block {from} to {to}, got \
             {log:?}",
            refetch.contract,
            refetch.order.as_uuid()
        )));
    }
    Ok((number, hash))
}

/// An answer that does not parse as the requested type does not answer the request.
fn rpc(error: TransportError) -> ProviderError {
    if error.is_deser_error() {
        ProviderError::BadAnswer(error.to_string())
    } else {
        ProviderError::Rpc(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second fetch from `created_block` to the usable safe block asks in windows of
    /// `REFETCH_WINDOW_BLOCKS` blocks, lowest first, with the last window cut at the safe block.
    #[test]
    fn the_second_fetch_asks_in_windows_that_cover_the_range_once() {
        let window = REFETCH_WINDOW_BLOCKS;
        assert_eq!(windows(5, 4).collect::<Vec<_>>(), vec![]);
        assert_eq!(windows(7, 7).collect::<Vec<_>>(), vec![(7, 7)]);
        assert_eq!(
            windows(0, window - 1).collect::<Vec<_>>(),
            vec![(0, window - 1)]
        );
        assert_eq!(
            windows(0, window).collect::<Vec<_>>(),
            vec![(0, window - 1), (window, window)]
        );
        assert_eq!(
            windows(3, 2 * window + 5).collect::<Vec<_>>(),
            vec![
                (3, window + 2),
                (window + 3, 2 * window + 2),
                (2 * window + 3, 2 * window + 5),
            ]
        );
        assert_eq!(
            windows(u64::MAX - 1, u64::MAX).collect::<Vec<_>>(),
            vec![(u64::MAX - 1, u64::MAX)]
        );
        for (from, to) in [
            (5, 4),
            (7, 7),
            (0, window - 1),
            (0, window),
            (3, 2 * window + 5),
            (u64::MAX - 1, u64::MAX),
        ] {
            assert_eq!(
                window_count(from, to),
                windows(from, to).count() as u64,
                "{from} to {to}"
            );
        }
    }
}
