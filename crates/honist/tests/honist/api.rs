//! The whole HTTP API in the binary: every route answers, and every setting of the API's state
//! reaches the route that uses it: the public origin, the checkout page's base address derived
//! from it, the checkout page's node, the pay cutoff, the link page lifetime, and the wallet
//! proof's two providers.

use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use hyper::StatusCode;
use serde_json::{Value, json};

use crate::support::hook::Hook;
use crate::support::proxy::Behavior;
use crate::support::{CHECKOUT_PAGE_BASE, Deployment, PUBLIC_ORIGIN, post_order};

const SIGNED: u16 = 201;
/// A link page lifetime and a pay cutoff other than their defaults.
const LINK_PAGE_TTL_SECONDS: i64 = 120;
const PAY_CUTOFF_SECONDS: &str = "30";
/// The code of a JSON-RPC error answer of a provider that failed, which is no revert.
const PROVIDER_FAULT_CODE: i64 = -32000;
/// The length of a signature that no key makes, so the proof asks the wallet's contract.
const NOT_A_KEY_SIGNATURE_BYTES: usize = 66;

fn text<'a>(object: &'a Value, name: &str) -> &'a str {
    object[name]
        .as_str()
        .unwrap_or_else(|| panic!("no {name} in {object}"))
}

/// The page token, the part of a page address after `#`.
fn token(page_address: &str) -> &str {
    page_address.split_once('#').expect("a #").1
}

async fn post(address: &str, path: &str, body: &Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("http://{address}{path}"))
        .json(body)
        .send()
        .await
        .expect("request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// Opens a link page for `user` with `api_key` and returns its address.
async fn open_link_page(address: &str, api_key: &str, user: &str) -> String {
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/users/{user}/link-page"))
        .bearer_auth(api_key)
        .send()
        .await
        .expect("request");
    assert_eq!(response.status().as_u16(), 201);
    let opened: Value = response.json().await.expect("reply");
    text(&opened, "url").to_owned()
}

#[tokio::test]
async fn every_setting_of_the_api_reaches_its_route() {
    let mut deployment = Deployment::new().await;
    deployment.set("LINK_PAGE_TTL", &LINK_PAGE_TTL_SECONDS.to_string());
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

    // A link page lives `LINK_PAGE_TTL` and is served under the public origin.
    let link = open_link_page(&address, &app.api_key, "user-1").await;
    deployment.markers.add(token(&link));
    assert!(
        link.starts_with(&format!("{PUBLIC_ORIGIN}/v1/link-page?app_id={app_id}#")),
        "the link page address is under the public origin"
    );
    let lifetime: i64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM expires_at - created_at)::bigint FROM link_pages",
    )
    .fetch_one(&deployment.db.superuser)
    .await
    .expect("link page");
    assert_eq!(lifetime, LINK_PAGE_TTL_SECONDS);

    for page in ["/v1/link-page", "/v1/payout-page"] {
        let status = reqwest::get(format!("http://{address}{page}"))
            .await
            .expect("request")
            .status();
        assert_eq!(status, StatusCode::OK, "{page}");
    }
    deployment.stop(engine).await;
}

/// The link page's proof with a signature no key makes asks the wallet's contract through both
/// providers: with both answering, the wallet is not proven; with either one failing the call, the
/// proof cannot be checked.
#[tokio::test]
async fn the_wallet_proof_reads_the_chain_through_both_providers() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    let link = open_link_page(&address, &app.api_key, "user-1").await;
    let page = token(&link).to_owned();
    deployment.markers.add(&page);
    let wallet = PrivateKeySigner::random();
    let body = json!({
        "app_id": app.id.as_uuid().to_string(),
        "page": page,
        "address": wallet.address().to_checksum(None),
    });
    let (status, reply) = post(&address, "/v1/link-page/message", &body).await;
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

    let (status, reply) = post(&address, "/v1/link-page/proof", &proof).await;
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
        let (status, reply) = post(&address, "/v1/link-page/proof", &proof).await;
        assert_eq!(status, 503, "{name}: {reply}");
        assert_eq!(reply["code"], "providers_unavailable", "{name}: {reply}");
        proxy.set(Behavior::Pass);
    }
    deployment.stop(engine).await;
}
