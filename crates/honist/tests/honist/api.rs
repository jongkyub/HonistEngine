//! The whole HTTP API in the binary: every route answers, and every setting of the API's state
//! reaches the route that uses it: the public origin, the checkout page's base address derived
//! from it, the checkout page's node, the pay cutoff, and the wallet proof's two providers.

use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use hyper::StatusCode;
use serde_json::{Value, json};

use crate::app::{PAYOUT_PAGE, payout_change, post, text};
use crate::support::hook::Hook;
use crate::support::proxy::Behavior;
use crate::support::{CHECKOUT_PAGE_BASE, Deployment, PUBLIC_ORIGIN, post_order};

const SIGNED: u16 = 201;
/// A pay cutoff other than its default.
const PAY_CUTOFF_SECONDS: &str = "30";
/// The code of a JSON-RPC error answer of a provider that failed, which is no revert.
const PROVIDER_FAULT_CODE: i64 = -32000;
/// The length of a signature that no key makes, so the proof asks the wallet's contract.
const NOT_A_KEY_SIGNATURE_BYTES: usize = 66;

#[tokio::test]
async fn every_setting_of_the_api_reaches_its_route() {
    let mut deployment = Deployment::new().await;
    deployment.set("PAY_CUTOFF_SECONDS", PAY_CUTOFF_SECONDS);
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let app_id = app.id.as_uuid();

    let (status, order) = post_order(&address, &app, "order-1").await;
    assert_eq!(status, SIGNED, "{order}");
    let id = text(&order, "id");
    let checkout_url = text(&order, "checkout_url");
    assert_eq!(checkout_url, format!("{CHECKOUT_PAGE_BASE}/{app_id}/{id}"));

    // The checkout page the order names is served at the path of its address, and its content
    // security policy lets the page reach the page node and no other.
    let path = checkout_url
        .strip_prefix(PUBLIC_ORIGIN)
        .expect("the checkout page under the public origin");
    let page = reqwest::get(format!("http://{address}{path}"))
        .await
        .expect("request");
    assert_eq!(page.status(), StatusCode::OK);
    let node = deployment.setting("PAGE_NODE_URL").to_owned();
    let node_origin = url::Url::parse(&node)
        .expect("node url")
        .origin()
        .ascii_serialization();
    let policy = page.headers()["content-security-policy"]
        .to_str()
        .expect("policy")
        .to_owned();
    assert!(policy.contains(&node_origin), "{policy}");

    // The page's order route names the page node and the pay cutoff of the settings.
    let shown: Value = reqwest::get(format!("http://{address}/v1/checkout/{app_id}/{id}"))
        .await
        .expect("request")
        .json()
        .await
        .expect("order");
    assert_eq!(text(&shown, "node"), node, "{shown}");
    assert_eq!(
        text(&shown, "pay_cutoff_seconds"),
        PAY_CUTOFF_SECONDS,
        "{shown}"
    );
    let receiver: Value = reqwest::get(format!(
        "http://{address}/v1/checkout/{app_id}/{id}/receiver"
    ))
    .await
    .expect("request")
    .json()
    .await
    .expect("receiver");
    assert_eq!(receiver["receiver_current"], true, "{receiver}");

    let payout_page = reqwest::get(format!("http://{address}/v1/payout-page"))
        .await
        .expect("request");
    assert_eq!(payout_page.status(), StatusCode::OK);
    deployment.stop(engine).await;
}

/// The payout page's proof with a signature no key makes asks the wallet's contract through both
/// providers: with both answering, the wallet is not proven; with either one failing the call, the
/// proof cannot be checked.
#[tokio::test]
async fn the_wallet_proof_reads_the_chain_through_both_providers() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    let page = payout_change(&mut deployment, &app.id.as_uuid().to_string()).await;
    let wallet = PrivateKeySigner::random();
    let body = json!({"page": page, "address": wallet.address().to_checksum(None)});
    let (status, reply) = post(&address, PAYOUT_PAGE.0, &body).await;
    assert_eq!(status, 200, "{reply}");
    // A key's signature of another text, one byte longer than a key's signature.
    let mut signature = wallet
        .sign_message_sync(b"another text")
        .expect("sign")
        .as_bytes()
        .to_vec();
    signature.resize(NOT_A_KEY_SIGNATURE_BYTES, 0);
    let mut proof = body.clone();
    proof["signature"] = json!(format!("0x{}", alloy_primitives::hex::encode(&signature)));

    let (status, reply) = post(&address, PAYOUT_PAGE.1, &proof).await;
    assert_eq!(status, 422, "{reply}");
    for (name, proxy) in deployment.proxies() {
        eprintln!("the {name} provider fails eth_call");
        // The wallet proof sends its call in a batch, whose each answer the proxy rewrites.
        proxy.set(Behavior::Rewrite(std::sync::Arc::new(
            |method, _, answer| {
                if method == "eth_call" {
                    *answer = json!({
                        "jsonrpc": "2.0",
                        "id": answer["id"],
                        "error": {"code": PROVIDER_FAULT_CODE, "message": "fault"},
                    });
                }
            },
        )));
        let (status, reply) = post(&address, PAYOUT_PAGE.1, &proof).await;
        assert_eq!(status, 503, "{name}: {reply}");
        assert_eq!(reply["code"], "providers_unavailable", "{name}: {reply}");
        proxy.set(Behavior::Pass);
    }
    deployment.stop(engine).await;
}
