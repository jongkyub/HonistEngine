//! A chain for the wallet proof tests: anvil on `CHAIN`, one JSON-RPC proxy in front of it per
//! node provider (anvil and the proxy are the chain reader's test helpers), and the test wallets
//! of `tests/contracts`, which `forge build` compiles once per test process into a folder of that
//! process's own: `TestWallet`, which checks its owner's key or answers as a test sets it, its
//! factory, and `OddWallet`, which answers every call in an odd shape.

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use alloy_primitives::{Address, B256, Bytes, hex};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, SolValue, sol};
use honist_api::wallet_proof::{ERC6492_SUFFIX, Providers};
use serde_json::{Value, json};

use crate::anvil::Anvil;
use crate::proxy::Proxy;
use crate::support::CHAIN;

const CONTRACTS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/contracts");
const WALLET_ARTIFACT: &str = "TestWallet.sol/TestWallet.json";
const FACTORY_ARTIFACT: &str = "TestWallet.sol/TestWalletFactory.json";
const ODD_WALLET_ARTIFACT: &str = "OddWallet.sol/OddWallet.json";
/// anvil's finalized block plays no part in a wallet proof.
pub const SLOTS_IN_AN_EPOCH: u64 = 32;

sol! {
    function deploy(address walletOwner, bytes32 salt) external returns (address);
    function walletAddress(address walletOwner, bytes32 salt) external view returns (address);
    function setAnswer(bytes raw) external;
    function setRevert() external;
    function setMode(uint8 newMode) external;
}

/// How an `OddWallet` of `tests/contracts` answers every call: its `Mode`, in the same order.
#[derive(Clone, Copy, Debug)]
pub enum OddMode {
    Magic,
    Echo,
    MagicToZeroCaller,
    MagicToContractCaller,
    MagicOnEvenBlock,
    BurnGas,
    Invalid,
    RevertWithReason,
}

struct InitCode {
    wallet: Vec<u8>,
    factory: Vec<u8>,
    odd_wallet: Vec<u8>,
}

static INIT_CODE: OnceLock<InitCode> = OnceLock::new();

/// Builds `contracts` with forge into a folder of this process's own, and returns the init code
/// of `artifacts` from it.
pub fn forge_build(contracts: &str, label: &str, artifacts: &[&str]) -> Vec<Vec<u8>> {
    let build = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("honist-api-{label}-{}", std::process::id()));
    let output = Command::new("forge")
        .current_dir(contracts)
        .args(["build", "--no-lint", "--out"])
        .arg(build.join("out"))
        .arg("--cache-path")
        .arg(build.join("cache"))
        .output()
        .expect("run forge (Foundry 1.10.1 on PATH)");
    assert!(
        output.status.success(),
        "forge build failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let codes = artifacts
        .iter()
        .map(|artifact| {
            let json: Value = serde_json::from_slice(
                &std::fs::read(build.join("out").join(artifact)).expect("artifact"),
            )
            .expect("artifact json");
            let object = json["bytecode"]["object"].as_str().expect("bytecode");
            hex::decode(object).expect("bytecode hex")
        })
        .collect();
    std::fs::remove_dir_all(&build).expect("remove the build folder");
    codes
}

fn init_code() -> &'static InitCode {
    INIT_CODE.get_or_init(|| {
        let mut codes = forge_build(
            CONTRACTS_DIR,
            "wallets",
            &[WALLET_ARTIFACT, FACTORY_ARTIFACT, ODD_WALLET_ARTIFACT],
        )
        .into_iter();
        InitCode {
            wallet: codes.next().expect("wallet"),
            factory: codes.next().expect("factory"),
            odd_wallet: codes.next().expect("odd wallet"),
        }
    })
}

/// A new `OddWallet` on `anvil`. anvil deploys from its first account, so the address depends on
/// that account's nonce only: two anvils that deploy the same contracts in the same order give
/// each one address.
pub async fn deploy_odd_wallet(anvil: &Anvil) -> Address {
    anvil.deploy(&init_code().odd_wallet).await.0
}

/// From now on the `OddWallet` at `wallet` answers every call as `mode` says.
pub async fn set_odd_mode(anvil: &Anvil, wallet: Address, mode: OddMode) {
    let call = setModeCall {
        newMode: mode as u8,
    };
    transact(anvil, wallet, call.abi_encode()).await;
}

async fn transact(anvil: &Anvil, to: Address, data: Vec<u8>) {
    anvil
        .send(json!({"to": to.to_string(), "data": hex::encode_prefixed(data)}))
        .await;
}

/// The call that makes a test wallet answer `isValidSignature` with exactly `raw`.
pub fn set_answer_call(raw: &[u8]) -> Vec<u8> {
    setAnswerCall {
        raw: Bytes::copy_from_slice(raw),
    }
    .abi_encode()
}

/// `signature` wrapped by ERC-6492 with a call of `factory` that runs before the check.
pub fn wrap_erc6492(factory: Address, call: Vec<u8>, signature: &[u8]) -> Vec<u8> {
    let mut wrapped = (
        factory,
        Bytes::from(call),
        Bytes::copy_from_slice(signature),
    )
        .abi_encode_params();
    wrapped.extend_from_slice(ERC6492_SUFFIX.as_slice());
    wrapped
}

pub struct Chain {
    pub anvil: Anvil,
    pub primary: Proxy,
    pub secondary: Proxy,
    factory: Address,
}

impl Chain {
    /// anvil with the wallet factory deployed, behind a proxy per provider.
    pub async fn start() -> Self {
        let anvil = Anvil::start(CHAIN.get(), SLOTS_IN_AN_EPOCH).await;
        let primary = Proxy::start(anvil.url.clone()).await;
        let secondary = Proxy::start(anvil.url.clone()).await;
        let (factory, _) = anvil.deploy(&init_code().factory).await;
        Self {
            anvil,
            primary,
            secondary,
            factory,
        }
    }

    /// The two proxies as the engine's node providers.
    pub fn providers(&self) -> Providers {
        Providers::new(self.primary.url.clone(), self.secondary.url.clone()).expect("two proxies")
    }

    /// A deployed test wallet of `owner`'s key.
    pub async fn deploy_wallet(&self, owner: Address) -> Address {
        let init = [init_code().wallet.as_slice(), &owner.abi_encode()].concat();
        self.anvil.deploy(&init).await.0
    }

    /// From now on `wallet` answers `isValidSignature` with exactly `raw`.
    pub async fn set_answer(&self, wallet: Address, raw: &[u8]) {
        transact(&self.anvil, wallet, set_answer_call(raw)).await;
    }

    /// From now on `wallet` reverts on `isValidSignature`.
    pub async fn set_revert(&self, wallet: Address) {
        transact(&self.anvil, wallet, setRevertCall {}.abi_encode()).await;
    }

    /// The address of the wallet the factory deploys for `owner` with `salt`, and the call that
    /// deploys it. The wallet is not deployed.
    pub async fn undeployed_wallet(&self, owner: Address, salt: B256) -> (Address, Vec<u8>) {
        let query = walletAddressCall {
            walletOwner: owner,
            salt,
        };
        let answer = self
            .anvil
            .rpc(
                "eth_call",
                json!([
                    {"to": self.factory.to_string(), "data": hex::encode_prefixed(query.abi_encode())},
                    "latest"
                ]),
            )
            .await;
        let bytes: Bytes = serde_json::from_value(answer).expect("bytes");
        let address = Address::abi_decode(&bytes).expect("address");
        let deploy = deployCall {
            walletOwner: owner,
            salt,
        };
        (address, deploy.abi_encode())
    }

    /// `signature` wrapped by ERC-6492 with the factory call that deploys the wallet.
    pub fn wrap_erc6492(&self, deploy_call: Vec<u8>, signature: &[u8]) -> Vec<u8> {
        wrap_erc6492(self.factory, deploy_call, signature)
    }

    /// The runtime code at `address`.
    pub async fn code(&self, address: Address) -> Bytes {
        let answer = self
            .anvil
            .rpc("eth_getCode", json!([address.to_string(), "latest"]))
            .await;
        serde_json::from_value(answer).expect("code")
    }
}

/// `key`'s EIP-191 signature of `text`: r, s, and v as 65 bytes.
pub fn sign(key: &PrivateKeySigner, text: &str) -> Vec<u8> {
    key.sign_message_sync(text.as_bytes())
        .expect("sign")
        .as_bytes()
        .to_vec()
}
