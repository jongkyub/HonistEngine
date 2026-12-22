//! The real checkout contract, `contracts/src/Checkout.sol`; `ImpostorCheckout` in
//! `contracts/test/utils/Impostor.sol`, which answers every check as the real one does and has other
//! code; and the token the Foundry tests pay with, `MockERC20Permit` in
//! `contracts/test/utils/Tokens.sol`, whose runtime code the tests place at the fixed USDC address.
//! `forge build` compiles the three once per test process, into a folder of that process's own.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, OnceLock};

use alloy_primitives::{Address, B256, Bytes, FixedBytes, U256, keccak256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, SolValue};
use honist_checkout::{CheckoutDeployment, OrderSigner};
use honist_db::AppId;
use serde_json::{Value, json};

use super::anvil::{Anvil, quantity};
use super::{CHAIN, USDC};

pub mod abi {
    // The path is relative to this crate's manifest directory.
    alloy_sol_types::sol!("../../contracts/src/ICheckout.sol");

    alloy_sol_types::sol! {
        interface Erc20 {
            function decimals() external view returns (uint8);
            function approve(address spender, uint256 amount) external returns (bool);
        }

        /// `MockERC20Permit`, whose `mint` anyone may call.
        interface Mintable {
            function mint(address to, uint256 amount) external;
        }
    }
}

const CONTRACTS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../contracts");
const CHECKOUT_SOURCE: &str = "src/Checkout.sol";
const TOKEN_SOURCE: &str = "test/utils/Tokens.sol";
const IMPOSTOR_SOURCE: &str = "test/utils/Impostor.sol";
const CHECKOUT_ARTIFACT: &str = "Checkout.sol/Checkout.json";
const IMPOSTOR_ARTIFACT: &str = "Impostor.sol/ImpostorCheckout.json";
const TOKEN_ARTIFACT: &str = "Tokens.sol/MockERC20Permit.json";

/// Runtime code that answers every call with the word 18: PUSH1 18, PUSH0, MSTORE, PUSH1 32,
/// PUSH0, RETURN. At the token address it is a token whose `decimals()` is 18, not USDC's 6.
pub const EIGHTEEN_DECIMALS_CODE: [u8; 8] = [0x60, 0x12, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3];

struct InitCode {
    checkout: Vec<u8>,
    impostor: Vec<u8>,
    token: Vec<u8>,
}

static INIT_CODE: OnceLock<InitCode> = OnceLock::new();

fn init_code() -> &'static InitCode {
    INIT_CODE.get_or_init(|| {
        let build = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("honist-contracts-{}", std::process::id()));
        let output = Command::new("forge")
            .current_dir(CONTRACTS_DIR)
            .args(["build", "--no-lint", "--out"])
            .arg(build.join("out"))
            .arg("--cache-path")
            .arg(build.join("cache"))
            .args([CHECKOUT_SOURCE, IMPOSTOR_SOURCE, TOKEN_SOURCE])
            .output()
            .expect("run forge (Foundry 1.10.1 on PATH)");
        assert!(
            output.status.success(),
            "forge build failed (run `just setup` when contracts/dependencies is missing):\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let read = |artifact: &str| {
            let json: Value = serde_json::from_slice(
                &std::fs::read(build.join("out").join(artifact)).expect("artifact"),
            )
            .expect("artifact json");
            let object = json["bytecode"]["object"].as_str().expect("bytecode");
            alloy_primitives::hex::decode(object).expect("bytecode hex")
        };
        let init_code = InitCode {
            checkout: read(CHECKOUT_ARTIFACT),
            impostor: read(IMPOSTOR_ARTIFACT),
            token: read(TOKEN_ARTIFACT),
        };
        std::fs::remove_dir_all(&build).expect("remove the build folder");
        init_code
    })
}

/// One deployed checkout contract.
#[derive(Clone, Copy, Debug)]
pub struct Contract {
    pub address: Address,
    pub signer: Address,
    pub deployed: u64,
    /// `keccak256` of its runtime code, read from the chain.
    pub code_hash: B256,
}

/// Deploys `Checkout.sol` with `signer` as its `SIGNER`.
pub async fn deploy_checkout(anvil: &Anvil, signer: Address) -> Contract {
    deploy(anvil, &init_code().checkout, signer).await
}

/// `contract` as a row whose stored code hash is the one the engine computes for its chain,
/// address, and signer, as `contract add` stores it: the start compares the stored hash with that
/// one before any other check.
pub fn with_expected_code_hash(contract: Contract) -> Contract {
    let code_hash = CheckoutDeployment {
        chain_id: CHAIN,
        contract: contract.address,
        signer: contract.signer,
    }
    .expected_code_hash()
    .expect("expected code hash");
    Contract {
        code_hash,
        ..contract
    }
}

/// Deploys `ImpostorCheckout` with `signer` as its `SIGNER`.
pub async fn deploy_impostor(anvil: &Anvil, signer: Address) -> Contract {
    deploy(anvil, &init_code().impostor, signer).await
}

async fn deploy(anvil: &Anvil, init_code: &[u8], signer: Address) -> Contract {
    let mut init = init_code.to_vec();
    init.extend(signer.abi_encode());
    let (address, deployed) = anvil.deploy(&init).await;
    let code = anvil.code(address).await;
    Contract {
        address,
        signer,
        deployed,
        code_hash: keccak256(&code),
    }
}

/// Places `MockERC20Permit`'s runtime code, whose `decimals()` is 6, at the fixed USDC address.
pub async fn install_usdc(anvil: &Anvil) {
    let (token, _) = anvil.deploy(&init_code().token).await;
    let code = anvil.code(token).await;
    anvil.set_code(USDC, &code).await;
}

/// Flips the contract's retire switch with a retire signature of `key`, the contract's signer.
pub async fn retire(anvil: &Anvil, contract: &Contract, key: &PrivateKeySigner) {
    let signer = OrderSigner::new(
        CheckoutDeployment {
            chain_id: CHAIN,
            contract: contract.address,
            signer: contract.signer,
        },
        Arc::new(key.clone()),
    )
    .expect("signer");
    let signature = signer.sign_retire().await.expect("retire signature");
    let call = abi::ICheckout::retireCall {
        signature: signature.to_vec().into(),
    };
    anvil
        .send(json!({
            "to": contract.address,
            "data": alloy_primitives::Bytes::from(call.abi_encode()),
        }))
        .await;
}

/// Pays `order`, the reply of `POST /v1/orders` of the engine at `address`, with the checkout
/// contract's `pay` from anvil's first account: mints the amount to that account, lets the
/// contract take it, and takes the receiver check from the engine's checkout page route, as the
/// page does. Returns the block the payment is in.
pub async fn pay(anvil: &Anvil, address: &str, app: AppId, order: &Value) -> u64 {
    let text = |value: &Value| {
        value
            .as_str()
            .unwrap_or_else(|| panic!("not a string in {order}"))
            .to_owned()
    };
    let contract: Address = text(&order["checkout_contract"]["address"])
        .parse()
        .expect("contract");
    let amount: U256 = text(&order["amount"]).parse().expect("amount");
    let id = uuid::Uuid::parse_str(&text(&order["id"])).expect("order id");
    let terms = abi::ICheckout::OrderTerms {
        orderId: FixedBytes::from(*id.as_bytes()),
        token: text(&order["token"]["address"]).parse().expect("token"),
        amount,
        receiver: text(&order["receiver"]).parse().expect("receiver"),
        deadline: order["deadline"].as_u64().expect("deadline"),
    };
    let signature =
        alloy_primitives::hex::decode(text(&order["signature"])).expect("signature hex");
    let payer: Address =
        serde_json::from_value(anvil.rpc("eth_accounts", json!([])).await[0].clone())
            .expect("account");
    let mint = abi::Mintable::mintCall { to: payer, amount };
    anvil
        .send(json!({"to": USDC, "data": Bytes::from(mint.abi_encode())}))
        .await;
    let approve = abi::Erc20::approveCall {
        spender: contract,
        amount,
    };
    anvil
        .send(json!({"to": USDC, "data": Bytes::from(approve.abi_encode())}))
        .await;
    let url = format!(
        "http://{address}/v1/checkout/{}/{id}/receiver",
        app.as_uuid()
    );
    let answer: Value = reqwest::get(url)
        .await
        .expect("receiver route")
        .json()
        .await
        .expect("receiver answer");
    assert_eq!(answer["receiver_current"], true, "{answer}");
    let check = &answer["receiver_check"];
    let pay = abi::ICheckout::payCall {
        terms,
        signature: signature.into(),
        checkedAt: text(&check["checked_at"]).parse().expect("checked_at"),
        receiverCheck: alloy_primitives::hex::decode(text(&check["signature"]))
            .expect("receiver check hex")
            .into(),
    };
    let receipt = anvil
        .send(json!({"to": contract, "data": Bytes::from(pay.abi_encode())}))
        .await;
    quantity(&receipt["blockNumber"])
}

/// `hashOrderTerms(terms)` of `contract`, read from anvil directly.
pub async fn hash_order_terms(
    anvil: &Anvil,
    contract: Address,
    terms: abi::ICheckout::OrderTerms,
) -> B256 {
    let call = abi::ICheckout::hashOrderTermsCall { terms };
    let answer = anvil.call(contract, &call.abi_encode()).await;
    abi::ICheckout::hashOrderTermsCall::abi_decode_returns(&answer).expect("digest")
}
