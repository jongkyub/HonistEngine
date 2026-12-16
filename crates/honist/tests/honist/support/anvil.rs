//! An anvil node per test, and the JSON-RPC calls a test makes to it directly.

use std::process::Stdio;
use std::time::Duration;

use alloy_primitives::{Address, Bytes, U64};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use url::Url;

/// anvil mines a sent transaction a moment after it answers, so the receipt is asked for again.
const RECEIPT_ATTEMPTS: usize = 500;
const RECEIPT_PAUSE: Duration = Duration::from_millis(10);

pub struct Anvil {
    pub url: Url,
    http: reqwest::Client,
    /// Started with `kill_on_drop`, so dropping the test's `Anvil` stops this process by its PID.
    _process: Child,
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

    pub async fn head(&self) -> u64 {
        quantity(&self.rpc("eth_blockNumber", json!([])).await)
    }

    pub async fn code(&self, address: Address) -> Bytes {
        serde_json::from_value(self.rpc("eth_getCode", json!([address, "latest"])).await)
            .expect("code")
    }

    pub async fn set_code(&self, address: Address, code: &[u8]) {
        self.rpc(
            "anvil_setCode",
            json!([address, Bytes::copy_from_slice(code)]),
        )
        .await;
    }

    pub async fn call(&self, to: Address, data: &[u8]) -> Bytes {
        let call = json!({"to": to, "data": Bytes::copy_from_slice(data)});
        serde_json::from_value(self.rpc("eth_call", json!([call, "latest"])).await).expect("call")
    }

    /// Deploys a contract from anvil's first account with `init_code`, and returns its address and
    /// the block it was deployed in.
    pub async fn deploy(&self, init_code: &[u8]) -> (Address, u64) {
        let receipt = self
            .send(json!({"data": Bytes::copy_from_slice(init_code)}))
            .await;
        let address = receipt["contractAddress"]
            .as_str()
            .unwrap_or_else(|| panic!("no contract address in the receipt {receipt}"))
            .parse()
            .expect("address");
        (address, quantity(&receipt["blockNumber"]))
    }

    /// Sends a transaction from anvil's first account, which anvil signs. Returns its receipt
    /// once anvil has mined it, and panics when the transaction reverted.
    pub async fn send(&self, mut transaction: Value) -> Value {
        let accounts = self.rpc("eth_accounts", json!([])).await;
        transaction["from"] = accounts[0].clone();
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
}

pub fn quantity(value: &Value) -> u64 {
    let quantity: U64 = serde_json::from_value(value.clone()).expect("quantity");
    quantity.to()
}
