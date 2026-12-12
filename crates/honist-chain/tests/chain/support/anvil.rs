//! An anvil node per test, and the JSON-RPC calls a test makes to it directly.

use std::process::Stdio;
use std::time::Duration;

use alloy_primitives::{Address, B256, U64};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use url::Url;

/// A log emitter: its runtime code copies the call data to memory and emits it as one log with
/// the topic `EMITTER_TOPIC`, so each call makes a block with one log of the call's data. Each
/// call returns 32 zero bytes, so the reader's `retired()` read of an emitter row answers false.
///
/// Init code: PUSH1 46, DUP1, PUSH1 9, PUSH0, CODECOPY, PUSH0, RETURN (returns the 46 bytes of
/// runtime code that follow its 9 bytes). Runtime code: CALLDATASIZE, PUSH0, PUSH0, CALLDATACOPY,
/// PUSH32 topic, CALLDATASIZE, PUSH0, LOG1, PUSH1 32, PUSH2 4096, RETURN (32 bytes of memory far
/// above any call data, still zero).
const EMITTER_INIT: &str = "602e8060095f395ff3";
pub const EMITTER_TOPIC: B256 = B256::repeat_byte(0x7e);

/// Finalized is the head minus twice this many blocks, so a large value keeps the finalized block
/// at genesis while a test runs.
pub const FAR_FINALIZED: u64 = 1_000_000;

/// anvil mines a sent transaction a moment after it answers, so the receipt is asked for again.
const RECEIPT_ATTEMPTS: usize = 500;
const RECEIPT_PAUSE: Duration = Duration::from_millis(10);

pub struct Anvil {
    pub url: Url,
    http: reqwest::Client,
    _process: Child,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub number: u64,
    pub hash: B256,
    pub parent_hash: B256,
    pub time: u64,
}

impl Anvil {
    /// Starts anvil on a free port. Its `finalized` block is the head minus
    /// `2 * slots_in_an_epoch` (genesis while the chain is shorter).
    pub async fn start(chain_id: u64, slots_in_an_epoch: u64) -> Self {
        let mut process = Command::new("anvil")
            .args(["--port", "0", "--chain-id", &chain_id.to_string()])
            .args(["--slots-in-an-epoch", &slots_in_an_epoch.to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("start anvil (Foundry 1.10.1 on PATH)");
        let mut lines = BufReader::new(process.stdout.take().expect("stdout")).lines();
        let address = loop {
            let line = lines
                .next_line()
                .await
                .expect("anvil output")
                .expect("anvil ended before it listened");
            if let Some(address) = line.strip_prefix("Listening on ") {
                break address.trim().to_owned();
            }
        };
        // anvil writes a line per request, and a full pipe would stop it.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        Self {
            url: format!("http://{address}/").parse().expect("anvil url"),
            http: reqwest::Client::new(),
            _process: process,
        }
    }

    pub async fn rpc(&self, method: &str, params: Value) -> Value {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let answer: Value = serde_json::from_slice(
            &self
                .http
                .post(self.url.clone())
                .header("content-type", "application/json")
                .body(body.to_string())
                .send()
                .await
                .expect("anvil request")
                .bytes()
                .await
                .expect("anvil answer"),
        )
        .expect("anvil json");
        if let Some(error) = answer.get("error") {
            panic!("anvil {method}: {error}");
        }
        answer["result"].clone()
    }

    pub async fn mine(&self, blocks: u64) {
        self.rpc("anvil_mine", json!([format!("{blocks:#x}")]))
            .await;
    }

    /// Replaces the newest `depth` blocks with new blocks of other hashes, to the same height.
    pub async fn reorg(&self, depth: u64) {
        self.rpc("anvil_reorg", json!([depth, []])).await;
    }

    /// Removes the newest `depth` blocks.
    pub async fn rollback(&self, depth: u64) {
        self.rpc("anvil_rollback", json!([depth])).await;
    }

    /// Replaces the newest `depth` blocks with new blocks of other hashes, to the same height,
    /// the first of which holds `transactions`.
    pub async fn reorg_with(&self, depth: u64, transactions: Vec<Value>) {
        let pairs: Vec<Value> = transactions
            .into_iter()
            .map(|transaction| json!([transaction, 0]))
            .collect();
        self.rpc("anvil_reorg", json!([depth, pairs])).await;
    }

    /// Sets the time of the next block.
    pub async fn set_next_block_time(&self, time: u64) {
        self.rpc("evm_setNextBlockTimestamp", json!([time])).await;
    }

    pub async fn head(&self) -> u64 {
        quantity(&self.rpc("eth_blockNumber", json!([])).await)
    }

    pub async fn block(&self, number: u64) -> Block {
        let block = self
            .rpc(
                "eth_getBlockByNumber",
                json!([format!("{number:#x}"), false]),
            )
            .await;
        Block {
            number: quantity(&block["number"]),
            hash: hash(&block["hash"]),
            parent_hash: hash(&block["parentHash"]),
            time: quantity(&block["timestamp"]),
        }
    }

    /// Every block from `from` to the head.
    pub async fn chain(&self, from: u64) -> Vec<Block> {
        let head = self.head().await;
        let mut blocks = Vec::new();
        for number in from..=head {
            blocks.push(self.block(number).await);
        }
        blocks
    }

    /// Deploys a log emitter and returns its address and the block it was deployed in.
    pub async fn deploy_emitter(&self) -> (Address, u64) {
        let runtime = format!(
            "365f5f377f{}365fa16020611000f3",
            alloy_primitives::hex::encode(EMITTER_TOPIC)
        );
        let init = alloy_primitives::hex::decode(format!("{EMITTER_INIT}{runtime}")).expect("hex");
        self.deploy(&init).await
    }

    /// Deploys a contract from anvil's first account with `init_code`, and returns its address and
    /// the block it was deployed in.
    pub async fn deploy(&self, init_code: &[u8]) -> (Address, u64) {
        let receipt = self
            .send(json!({"data": format!("0x{}", alloy_primitives::hex::encode(init_code))}))
            .await;
        let address = receipt["contractAddress"]
            .as_str()
            .unwrap_or_else(|| panic!("no contract address in the receipt {receipt}"))
            .parse()
            .expect("address");
        (address, quantity(&receipt["blockNumber"]))
    }

    /// anvil's accounts, whose transactions anvil signs.
    pub async fn accounts(&self) -> Vec<Address> {
        serde_json::from_value(self.rpc("eth_accounts", json!([])).await).expect("accounts")
    }

    /// Calls `emitter` with `data`, which mines one block holding one log. Returns that block.
    pub async fn emit(&self, emitter: Address, data: &[u8]) -> u64 {
        let receipt = self
            .send(json!({
                "to": emitter.to_string(),
                "data": format!("0x{}", alloy_primitives::hex::encode(data)),
            }))
            .await;
        quantity(&receipt["blockNumber"])
    }

    /// Sends a transaction from its `from` account, or from anvil's first account when it names
    /// none, which anvil signs. Returns its receipt once anvil has mined it, and panics when the
    /// transaction reverted.
    pub async fn send(&self, mut transaction: Value) -> Value {
        if transaction.get("from").is_none() {
            let accounts = self.rpc("eth_accounts", json!([])).await;
            transaction["from"] = accounts[0].clone();
        }
        let hash = self.rpc("eth_sendTransaction", json!([transaction])).await;
        for _ in 0..RECEIPT_ATTEMPTS {
            let receipt = self.rpc("eth_getTransactionReceipt", json!([hash])).await;
            if !receipt.is_null() {
                assert_eq!(receipt["status"], json!("0x1"), "reverted: {receipt}");
                return receipt;
            }
            tokio::time::sleep(RECEIPT_PAUSE).await;
        }
        panic!("anvil mined no block for transaction {hash}");
    }

    /// Sends each of `transactions`, each with its `from` account, and mines them all in one
    /// block, in order. Returns their receipts in order, and panics when one reverted.
    pub async fn send_in_one_block(&self, transactions: Vec<Value>) -> Vec<Value> {
        self.rpc("evm_setAutomine", json!([false])).await;
        let mut hashes = Vec::with_capacity(transactions.len());
        for transaction in transactions {
            hashes.push(self.rpc("eth_sendTransaction", json!([transaction])).await);
        }
        self.rpc("evm_mine", json!([])).await;
        self.rpc("evm_setAutomine", json!([true])).await;
        let mut receipts = Vec::with_capacity(hashes.len());
        for hash in hashes {
            let receipt = self.rpc("eth_getTransactionReceipt", json!([hash])).await;
            assert_eq!(receipt["status"], json!("0x1"), "reverted: {receipt}");
            receipts.push(receipt);
        }
        let block = &receipts[0]["blockNumber"];
        assert!(
            receipts
                .iter()
                .all(|receipt| &receipt["blockNumber"] == block),
            "the transactions are in more than one block: {receipts:?}"
        );
        receipts
    }
}

pub fn quantity(value: &Value) -> u64 {
    let quantity: U64 = serde_json::from_value(value.clone()).expect("quantity");
    quantity.to()
}

pub fn hash(value: &Value) -> B256 {
    serde_json::from_value(value.clone()).expect("hash")
}
