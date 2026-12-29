//! The checkout page's routes over HTTP: the order for the page, the receiver check, the page,
//! and its files.

use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{Address, B256, FixedBytes, Signature, address, hex};
use alloy_sol_types::{SolStruct, eip712_domain};
use honist_api::wallet_proof::Providers;
use honist_api::{PageNode, PageNodeError, ProjectId, WalletConnect, pinned_file};
use honist_checkout::CheckoutDeployment;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use super::chain::abi;
use super::{insert_send, link_wallet, order_path, page_url, receiver_path};
use crate::support::{
    CHAIN, CONTRACT, ControlledKey, DEPLOYMENT, ONE_USDC, ORDER_LIFETIME_SECONDS, OTHER_CHAIN,
    OTHER_SIGNER, OTHER_SIGNER_KEY, PageSettings, Reply, SIGNER, SIGNER_KEY, TestApi, address_of,
    insert_contract, logs, set_contract_time, unique_address,
};

/// A public node address, the one the page reads the chain through.
const PAGE_NODE: &str = "https://node.example/rpc";
/// Provider addresses that carry a key, as a paid node provider's do.
const PROVIDER_KEY: &str = "k3y-of-the-engine-provider";
const PAY_CUTOFF_SECONDS: u64 = 45;
/// The files the page loads, each with its content type: its own, the module that finds the
/// wallets, and the pinned file of Base Account's SDK, which the page loads at a click alone.
const FILES: [(&str, &str); 12] = [
    ("main.mjs", "text/javascript; charset=utf-8"),
    ("checkout.mjs", "text/javascript; charset=utf-8"),
    ("abi.mjs", "text/javascript; charset=utf-8"),
    ("keccak.mjs", "text/javascript; charset=utf-8"),
    ("amount.mjs", "text/javascript; charset=utf-8"),
    ("eip712.mjs", "text/javascript; charset=utf-8"),
    ("rpc.mjs", "text/javascript; charset=utf-8"),
    ("wallets.mjs", "text/javascript; charset=utf-8"),
    ("walletconnect.mjs", "text/javascript; charset=utf-8"),
    ("qr.mjs", "text/javascript; charset=utf-8"),
    ("page.css", "text/css; charset=utf-8"),
    (BASE_ACCOUNT_FILE, "text/javascript; charset=utf-8"),
];
/// The content security policy of the page and its files with `PAGE_NODE` as the node.
const PAGE_POLICY: &str = "default-src 'none'; script-src 'self'; \
                           style-src 'self' 'sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=' \
                           'sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk='; \
                           font-src data:; img-src data:; \
                           connect-src 'self' https://node.example; base-uri 'none'; \
                           form-action 'none'; frame-ancestors 'none'; \
                           require-trusted-types-for 'script'; trusted-types 'none'";
/// `PAGE_POLICY` with WalletConnect on: its relay in `connect-src`, and its verify page as the one
/// frame source.
const WALLETCONNECT_PAGE_POLICY: &str = "default-src 'none'; script-src 'self'; \
                           style-src 'self' 'sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=' \
                           'sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk='; \
                           font-src data:; img-src data:; \
                           connect-src 'self' https://node.example wss://relay.walletconnect.org; \
                           frame-src https://verify.walletconnect.org; base-uri 'none'; \
                           form-action 'none'; frame-ancestors 'none'; \
                           require-trusted-types-for 'script'; trusted-types 'none'";
/// The link page's policy with WalletConnect on.
const WALLETCONNECT_LINK_POLICY: &str = "default-src 'none'; script-src 'self'; \
                           style-src 'self' 'sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=' \
                           'sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk='; \
                           font-src data:; img-src data:; \
                           connect-src 'self' wss://relay.walletconnect.org; \
                           frame-src https://verify.walletconnect.org; base-uri 'none'; \
                           form-action 'none'; frame-ancestors 'none'; \
                           require-trusted-types-for 'script'; trusted-types 'none'";
/// The link page's policy with WalletConnect off.
const LINK_POLICY_OFF: &str = "default-src 'none'; script-src 'self'; \
                           style-src 'self' 'sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=' \
                           'sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk='; \
                           font-src data:; img-src data:; connect-src 'self'; base-uri 'none'; \
                           form-action 'none'; frame-ancestors 'none'; \
                           require-trusted-types-for 'script'; trusted-types 'none'";
/// A project ID and a file the tests give the engine as WalletConnect's.
const PROJECT_ID: &str = "00112233445566778899aabbccddeeff";
const WALLETCONNECT_BYTES: &[u8] = b"globalThis.walletconnectStandIn = 1;\n";
const WALLETCONNECT_FILE: &str = "vendor/walletconnect.js";

/// The pinned file of Base Account's SDK in a page's file folder, its size in bytes, and its
/// SHA-256 (`checkout-page/vendor/NOTES.md`).
pub const BASE_ACCOUNT_FILE: &str = "vendor/base-account.min.js";
const BASE_ACCOUNT_BYTES: usize = 823_297;
const BASE_ACCOUNT_SHA256: &str =
    "efca68f8f99e74fbef4fd54e700e67bdb8564480da804c21608e672cb70754ea";
/// The bytes the needle of the one-copy test takes from the start of the pinned file: long enough
/// that nothing else in a binary holds them.
const NEEDLE_BYTES: usize = 4_096;

fn settings() -> PageSettings {
    PageSettings {
        node: PageNode::parse(PAGE_NODE).expect("node"),
        pay_cutoff: Duration::from_secs(PAY_CUTOFF_SECONDS),
        walletconnect: None,
    }
}

/// A reply with its headers, fetched with no API key.
struct Fetched {
    reply: Reply,
    headers: reqwest::header::HeaderMap,
}

async fn fetch(url: &str) -> Fetched {
    let response = reqwest::get(url).await.expect("request");
    let headers = response.headers().clone();
    let status = response.status().as_u16();
    let body = response.bytes().await.expect("body").to_vec();
    Fetched {
        reply: Reply { status, body },
        headers,
    }
}

impl Fetched {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .unwrap_or_else(|| panic!("no {name} header"))
            .to_str()
            .expect("header text")
    }
}

async fn get(api: &TestApi, path: &str) -> Fetched {
    fetch(&format!("{}{path}", api.origin)).await
}

/// The checkout contract that replaces `CONTRACT` in the tests of a replaced contract.
const NEXT_CONTRACT: Address = address!("ff00000000000000000000000000000000000002");

/// The receiver check's EIP-712 digest, computed here from the checkout contract's domain
/// (`EIP712("HonistCheckout", "1")` at `contract` on anvil's chain) and the type
/// `ReceiverCheck(bytes16 orderId,address receiver,uint64 checkedAt)`.
fn receiver_check_digest(
    contract: Address,
    order_id: &str,
    receiver: Address,
    checked_at: u64,
) -> B256 {
    let domain = eip712_domain! {
        name: "HonistCheckout",
        version: "1",
        chain_id: CHAIN.get(),
        verifying_contract: contract,
    };
    let id = Uuid::parse_str(order_id).expect("id");
    abi::ICheckout::ReceiverCheck {
        orderId: FixedBytes::from(*id.as_bytes()),
        receiver,
        checkedAt: checked_at,
    }
    .eip712_signing_hash(&domain)
}

/// Checks that `answer` is a current receiver with a check and nothing else, whose signature is
/// `SIGNER`'s over the digest for `CONTRACT` of `order_id`, `receiver`, and the check's own
/// `checked_at`, and returns that `checked_at` and the signature.
fn verified_check(answer: &Value, order_id: &str, receiver: Address) -> (u64, String) {
    verified_check_for(CONTRACT, answer, order_id, receiver)
}

/// `verified_check` with the digest for the checkout contract at `contract`.
fn verified_check_for(
    contract: Address,
    answer: &Value,
    order_id: &str,
    receiver: Address,
) -> (u64, String) {
    let check = &answer["receiver_check"];
    assert_eq!(
        answer,
        &json!({"receiver_current": true, "receiver_check": {
            "checked_at": check["checked_at"],
            "signature": check["signature"],
        }}),
        "the answer of a current receiver"
    );
    let text = check["checked_at"].as_str().expect("checked_at text");
    assert!(
        !text.is_empty() && text.bytes().all(|digit| digit.is_ascii_digit()),
        "checked_at is not decimal digits: {text}"
    );
    let checked_at: u64 = text.parse().expect("checked_at");
    let signature = check["signature"].as_str().expect("signature").to_owned();
    let bytes = hex::decode(&signature).expect("hex");
    assert_eq!(bytes.len(), 65, "a signature of {} bytes", bytes.len());
    let digest = receiver_check_digest(contract, order_id, receiver, checked_at);
    assert_eq!(
        Signature::from_raw(&bytes)
            .expect("signature")
            .recover_address_from_prehash(&digest)
            .ok(),
        Some(SIGNER),
        "the receiver check is not the signer's over the order, its receiver, and checked_at"
    );
    (checked_at, signature)
}

async fn purchase(api: &TestApi, key: &str, user_id: &str) -> Value {
    api.post_order(
        key,
        Some(&Uuid::now_v7().to_string()),
        &api.purchase(user_id, ONE_USDC),
    )
    .await
    .order()
}

#[tokio::test]
async fn the_order_for_the_page_holds_the_signed_terms_and_what_the_page_shows() {
    let api = TestApi::with_page(settings()).await;
    let app = api.create_app().await;
    sqlx::query("UPDATE apps SET name = 'Sword shop' WHERE id = $1")
        .bind(app.id.as_uuid())
        .execute(&api.db.worker)
        .await
        .expect("name");
    let order = purchase(&api, &app.key, "user-1").await;
    let id = order["id"].as_str().expect("id");
    let page = get(&api, &order_path(app.id, id)).await;
    assert_eq!(page.reply.status, 200, "{:?}", page.reply);
    assert_eq!(page.header("cache-control"), "no-store");
    let bytes16 = format!("0x{}", id.replace('-', ""));
    assert_eq!(
        page.reply.json(),
        json!({
            "id": id,
            "terms": {
                "order_id": bytes16,
                "token": order["token"]["address"],
                "amount": ONE_USDC,
                "receiver": order["receiver"],
                "deadline": (api.first_block_time + ORDER_LIFETIME_SECONDS).to_string(),
            },
            "signature": order["signature"],
            "checkout_contract": CONTRACT.to_checksum(None),
            "chain_id": CHAIN.get().to_string(),
            "token_decimals": 6,
            "app_name": "Sword shop",
            "kind": "purchase",
            "status": "waiting",
            "pay_cutoff_seconds": PAY_CUTOFF_SECONDS.to_string(),
            "node": PAGE_NODE,
        })
    );

    api.pay(id, unique_address()).await;
    let paid = get(&api, &order_path(app.id, id)).await.reply.json();
    assert_eq!(paid["status"], "unsafe");
}

#[tokio::test]
async fn another_apps_order_and_an_unknown_order_get_the_same_refusal() {
    let api = TestApi::with_page(settings()).await;
    let app = api.create_app().await;
    let other = api.create_app().await;
    let order = purchase(&api, &other.key, "user-1").await;
    let theirs = order["id"].as_str().expect("id");
    let unknown = Uuid::now_v7().to_string();
    for suffix in ["", "/receiver"] {
        let mine = app.id.as_uuid();
        let refusals = [
            get(&api, &format!("/v1/checkout/{mine}/{theirs}{suffix}"))
                .await
                .reply,
            get(&api, &format!("/v1/checkout/{mine}/{unknown}{suffix}"))
                .await
                .reply,
            get(&api, &format!("/v1/checkout/{mine}/not-an-order{suffix}"))
                .await
                .reply,
            get(&api, &format!("/v1/checkout/not-an-app/{theirs}{suffix}"))
                .await
                .reply,
        ];
        assert_eq!(refusals[0].code(404), "order_not_found");
        for refusal in &refusals[1..] {
            assert_eq!(refusal, &refusals[0]);
        }
        // The owner's own address answers.
        let owner = other.id.as_uuid();
        assert_eq!(
            get(&api, &format!("/v1/checkout/{owner}/{theirs}{suffix}"))
                .await
                .reply
                .status,
            200
        );
    }
}

#[tokio::test]
async fn the_answers_never_hold_a_user_id_or_a_provider_address() {
    let primary = format!("https://primary.example/v2/{PROVIDER_KEY}");
    let secondary = format!("https://secondary.example/{PROVIDER_KEY}/rpc");
    let providers = Providers::new(
        primary.parse().expect("url"),
        secondary.parse().expect("url"),
    )
    .expect("two endpoints");
    let api = TestApi::with_providers_and_page(providers, settings()).await;
    let app = api.create_app().await;
    let user = "user-id-that-must-stay-on-the-server";
    let order = purchase(&api, &app.key, user).await;
    let id = order["id"].as_str().expect("id");
    let receiving = "receiving-user-id-that-must-stay-on-the-server";
    link_wallet(&api, app.id, receiving, unique_address()).await;
    let send = insert_send(
        &api,
        &app,
        (user, receiving),
        (api.token_id, api.token),
        1,
        api.first_block_time + ORDER_LIFETIME_SECONDS,
    )
    .await;

    let mut answers = vec![
        get(&api, &order_path(app.id, id)).await,
        get(&api, &receiver_path(app.id, id)).await,
        get(&api, &order_path(app.id, &send)).await,
        get(&api, &receiver_path(app.id, &send)).await,
        fetch(&page_url(&api, &order)).await,
    ];
    for (file, _) in FILES {
        answers.push(get(&api, &format!("/checkout/files/{file}")).await);
    }
    for answer in answers {
        assert_eq!(answer.reply.status, 200, "{:?}", answer.reply);
        let text = format!("{:?} {}", answer.headers, answer.reply.text());
        for secret in [
            user,
            receiving,
            PROVIDER_KEY,
            "primary.example",
            "secondary.example",
        ] {
            assert!(!text.contains(secret), "{secret} reached the page: {text}");
        }
    }
}

#[tokio::test]
async fn the_receiver_check_follows_a_payout_wallet_change_after_the_order_was_signed() {
    let api = TestApi::with_page(settings()).await;
    let app = api.create_app().await;
    let order = purchase(&api, &app.key, "user-1").await;
    let id = order["id"].as_str().expect("id");
    let check = async || {
        let answer = get(&api, &receiver_path(app.id, id)).await;
        assert_eq!(answer.header("cache-control"), "no-store");
        answer.reply.json()
    };
    verified_check(&check().await, id, app.payout);
    api.set_payout(app.id, unique_address()).await;
    assert_eq!(check().await, json!({"receiver_current": false}));
    api.set_payout(app.id, app.payout).await;
    verified_check(&check().await, id, app.payout);
}

#[tokio::test]
async fn the_receiver_check_follows_a_link_change_after_the_order_was_signed() {
    let api = TestApi::with_page(settings()).await;
    let app = api.create_app().await;
    let first = unique_address();
    link_wallet(&api, app.id, "receiver", first).await;
    let send = insert_send(
        &api,
        &app,
        ("sender", "receiver"),
        (api.token_id, api.token),
        1,
        api.first_block_time + ORDER_LIFETIME_SECONDS,
    )
    .await;
    let order = get(&api, &order_path(app.id, &send)).await.reply.json();
    assert_eq!(
        (&order["kind"], &order["terms"]["receiver"]),
        (&json!("send"), &json!(first.to_checksum(None)))
    );
    let check = async || get(&api, &receiver_path(app.id, &send)).await.reply.json();
    verified_check(&check().await, &send, first);
    // The app's payout wallet plays no part in a send.
    api.set_payout(app.id, unique_address()).await;
    verified_check(&check().await, &send, first);
    link_wallet(&api, app.id, "receiver", unique_address()).await;
    assert_eq!(check().await, json!({"receiver_current": false}));
    link_wallet(&api, app.id, "receiver", first).await;
    verified_check(&check().await, &send, first);
    // A receiving user with no linked wallet has no current receiver.
    sqlx::query("DELETE FROM wallet_links WHERE app_id = $1 AND user_id = 'receiver'")
        .bind(app.id.as_uuid())
        .execute(&api.db.superuser)
        .await
        .expect("unlink");
    assert_eq!(check().await, json!({"receiver_current": false}));
}

#[tokio::test]
async fn a_receiver_check_is_dated_ten_seconds_before_the_newest_stored_block_of_the_orders_chain()
{
    let api = TestApi::with_page(settings()).await;
    let app = api.create_app().await;
    let order = purchase(&api, &app.key, "user-1").await;
    let id = order["id"].as_str().expect("id");
    let receiver = address_of(&order["receiver"]);
    let first = unique_address();
    link_wallet(&api, app.id, "receiver", first).await;
    let send = insert_send(
        &api,
        &app,
        ("sender", "receiver"),
        (api.token_id, api.token),
        1,
        api.first_block_time + ORDER_LIFETIME_SECONDS,
    )
    .await;
    let checked_at = async |order_id: &str, receiver: Address| {
        let answer = get(&api, &receiver_path(app.id, order_id)).await;
        assert_eq!(answer.reply.status, 200, "{:?}", answer.reply);
        assert_eq!(answer.header("cache-control"), "no-store");
        verified_check(&answer.reply.json(), order_id, receiver).0
    };

    // Blocks at times far from the database's and the host's clocks: 1_800_000_050 is in
    // January 2027.
    api.add_block(CHAIN, 1_800_000_050).await;
    assert_eq!(checked_at(id, receiver).await, 1_800_000_040);
    assert_eq!(checked_at(&send, first).await, 1_800_000_040);
    // A newer block of another chain changes nothing.
    api.add_block(OTHER_CHAIN, 1_800_000_900).await;
    assert_eq!(checked_at(id, receiver).await, 1_800_000_040);
    // The newest block counts by its number, not by its time.
    api.add_block(CHAIN, 1_800_000_011).await;
    assert_eq!(checked_at(id, receiver).await, 1_800_000_001);
    api.add_block(CHAIN, 1_800_000_060).await;
    assert_eq!(checked_at(id, receiver).await, 1_800_000_050);
    assert_eq!(checked_at(&send, first).await, 1_800_000_050);
}

#[tokio::test]
async fn a_replaced_receiver_gets_no_check_and_never_reaches_the_signer() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(Arc::clone(&key)).await;
    let app = api.create_app().await;
    let order = purchase(&api, &app.key, "user-1").await;
    let id = order["id"].as_str().expect("id");
    link_wallet(&api, app.id, "receiver", unique_address()).await;
    let send = insert_send(
        &api,
        &app,
        ("sender", "receiver"),
        (api.token_id, api.token),
        1,
        api.first_block_time + ORDER_LIFETIME_SECONDS,
    )
    .await;
    // A signer that is called gives no signature, and the route then refuses with 503.
    key.set_failing(true);
    api.set_payout(app.id, unique_address()).await;
    link_wallet(&api, app.id, "receiver", unique_address()).await;
    for order_id in [id, send.as_str()] {
        let answer = get(&api, &receiver_path(app.id, order_id)).await;
        assert_eq!(answer.reply.status, 200, "{:?}", answer.reply);
        assert_eq!(answer.reply.json(), json!({"receiver_current": false}));
    }
}

#[tokio::test]
async fn a_receiver_check_with_no_stored_block_of_the_orders_chain_is_refused() {
    let api = TestApi::with_page(settings()).await;
    let app = api.create_app().await;
    let order = purchase(&api, &app.key, "user-1").await;
    let id = order["id"].as_str().expect("id");
    sqlx::query("DELETE FROM block_fingerprints WHERE chain_id = $1")
        .bind(i64::try_from(CHAIN.get()).expect("chain id"))
        .execute(&api.db.superuser)
        .await
        .expect("delete the chain's blocks");
    // A block of another chain is no block of the order's chain.
    api.add_block(OTHER_CHAIN, 1_800_000_050).await;
    let answer = get(&api, &receiver_path(app.id, id)).await;
    assert_eq!(answer.reply.code(503), "no_block");
    assert_eq!(answer.header("cache-control"), "no-store");
    // A replaced receiver needs no block to say so.
    api.set_payout(app.id, unique_address()).await;
    assert_eq!(
        get(&api, &receiver_path(app.id, id)).await.reply.json(),
        json!({"receiver_current": false})
    );
}

#[tokio::test]
async fn a_signer_that_gives_no_receiver_check_is_refused_and_no_log_holds_a_check() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(Arc::clone(&key)).await;
    let app = api.create_app().await;
    let order = purchase(&api, &app.key, "user-1").await;
    let id = order["id"].as_str().expect("id");
    let answer = get(&api, &receiver_path(app.id, id)).await.reply.json();
    let (checked_at, signature) = verified_check(&answer, id, app.payout);
    key.set_failing(true);
    // A newer block, so the route has no kept check of this time and calls the signer.
    api.add_block(CHAIN, checked_at + 60).await;
    let refused = get(&api, &receiver_path(app.id, id)).await;
    assert_eq!(refused.reply.code(503), "signer_failed");
    assert_eq!(refused.header("cache-control"), "no-store");
    let logged = logs();
    assert!(
        !logged.contains(signature.trim_start_matches("0x")),
        "a log line holds the receiver check's signature"
    );
}

#[tokio::test]
async fn a_receiver_check_is_signed_after_its_read_ends_and_holds_for_that_read() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(Arc::clone(&key)).await;
    let app = api.create_app().await;
    let order = purchase(&api, &app.key, "user-1").await;
    let id = order["id"].as_str().expect("id");
    key.hold_next(1);
    let path = receiver_path(app.id, id);
    let answer = tokio::spawn({
        let url = format!("{}{path}", api.origin);
        async move { fetch(&url).await.reply }
    });
    key.wait_held(1).await;
    assert_eq!(
        api.backends_in_a_transaction().await,
        Vec::<String>::new(),
        "the route holds a transaction while the signer signs"
    );
    // The receiver is replaced while the signer holds the check. The check still says the
    // receiver was current at its checked_at, which it was in the read it came from: the contract
    // takes it for 120 seconds of chain time after checked_at, and the page's next check reads
    // the replaced receiver.
    api.set_payout(app.id, unique_address()).await;
    key.release(1);
    let answer = answer.await.expect("the request's task");
    assert_eq!(answer.status, 200, "{answer:?}");
    verified_check(&answer.json(), id, app.payout);
    assert_eq!(
        get(&api, &path).await.reply.json(),
        json!({"receiver_current": false})
    );
}

/// Retires the checkout contract in use on `api`'s database and puts the one at `address` with
/// `signer` in use, as a contract rotation does; returns the new row's id.
async fn replace_the_contract(api: &TestApi, address: Address, signer: Address) -> i64 {
    set_contract_time(&api.db, api.contract_id, "retired_at").await;
    let next = insert_contract(&api.db, CHAIN, address, signer).await;
    set_contract_time(&api.db, next, "verified_at").await;
    next
}

/// Who signed a receiver check: the address its signature recovers to over the digest for the
/// checkout contract at `contract`, if any.
fn check_signer(
    contract: Address,
    answer: &Value,
    order_id: &str,
    receiver: Address,
) -> Option<Address> {
    let check = &answer["receiver_check"];
    let checked_at: u64 = check["checked_at"]
        .as_str()
        .expect("checked_at text")
        .parse()
        .expect("checked_at");
    let bytes = hex::decode(check["signature"].as_str().expect("signature")).expect("hex");
    let digest = receiver_check_digest(contract, order_id, receiver, checked_at);
    Signature::from_raw(&bytes)
        .expect("signature")
        .recover_address_from_prehash(&digest)
        .ok()
}

/// `NEXT_CONTRACT` replaces `CONTRACT` with the same signer while an order of `CONTRACT` waits.
/// The engine whose signer is for `NEXT_CONTRACT` signs that order's receiver check for
/// `CONTRACT`, the contract the order was signed for and settles on: the check recovers to
/// `SIGNER` over `CONTRACT`'s digest, and not over `NEXT_CONTRACT`'s. An order of `NEXT_CONTRACT`
/// gets a check for `NEXT_CONTRACT`, and the engine of `CONTRACT` signs as before.
#[tokio::test]
async fn an_order_of_a_contract_replaced_with_the_same_key_gets_a_check_for_its_own_contract() {
    let api = TestApi::with_page(settings()).await;
    let app = api.create_app().await;
    let old = purchase(&api, &app.key, "user-1").await;
    let old_id = old["id"].as_str().expect("id");
    replace_the_contract(&api, NEXT_CONTRACT, SIGNER).await;
    let next_engine = api
        .another_engine(
            SIGNER_KEY,
            CheckoutDeployment {
                contract: NEXT_CONTRACT,
                ..DEPLOYMENT
            },
        )
        .await;
    let new = purchase(&next_engine, &app.key, "user-2").await;
    let new_id = new["id"].as_str().expect("id");
    assert_eq!(
        address_of(&new["checkout_contract"]["address"]),
        NEXT_CONTRACT
    );

    for engine in [&next_engine, &api] {
        let answer = get(engine, &receiver_path(app.id, old_id)).await;
        assert_eq!(answer.reply.status, 200, "{:?}", answer.reply);
        assert_eq!(answer.header("cache-control"), "no-store");
        let answer = answer.reply.json();
        verified_check_for(CONTRACT, &answer, old_id, app.payout);
        assert_ne!(
            check_signer(NEXT_CONTRACT, &answer, old_id, app.payout),
            Some(SIGNER),
            "the check of an order of CONTRACT was signed for NEXT_CONTRACT"
        );
    }
    let answer = get(&next_engine, &receiver_path(app.id, new_id))
        .await
        .reply;
    assert_eq!(answer.status, 200, "{answer:?}");
    let answer = answer.json();
    verified_check_for(NEXT_CONTRACT, &answer, new_id, app.payout);
    assert_ne!(
        check_signer(CONTRACT, &answer, new_id, app.payout),
        Some(SIGNER)
    );
}

/// `NEXT_CONTRACT` with the signer `OTHER_SIGNER` replaces `CONTRACT`, and an order of
/// `NEXT_CONTRACT` waits. The engine whose key is `SIGNER`'s refuses that order's receiver check
/// with 409 `signing_key_rotated` before it calls its key, which gives 503 if called; with a
/// replaced receiver, the refusal stays the same. The engine of `NEXT_CONTRACT`, whose key is
/// `OTHER_SIGNER`'s, signs that order's check, and refuses an order of `CONTRACT` with the same
/// 409.
#[tokio::test]
async fn an_order_of_a_contract_replaced_with_another_key_is_refused_and_never_reaches_the_signer()
{
    let key = ControlledKey::new();
    let api = TestApi::with_key(Arc::clone(&key)).await;
    let app = api.create_app().await;
    let old = purchase(&api, &app.key, "user-1").await;
    let old_id = old["id"].as_str().expect("id");
    replace_the_contract(&api, NEXT_CONTRACT, OTHER_SIGNER).await;
    let next_engine = api
        .another_engine(
            OTHER_SIGNER_KEY,
            CheckoutDeployment {
                contract: NEXT_CONTRACT,
                signer: OTHER_SIGNER,
                ..DEPLOYMENT
            },
        )
        .await;
    let new = purchase(&next_engine, &app.key, "user-2").await;
    let new_id = new["id"].as_str().expect("id");

    key.set_failing(true);
    let refused = get(&api, &receiver_path(app.id, new_id)).await;
    assert_eq!(refused.reply.code(409), "signing_key_rotated");
    assert_eq!(refused.header("cache-control"), "no-store");
    let signed = get(&next_engine, &receiver_path(app.id, new_id))
        .await
        .reply;
    assert_eq!(signed.status, 200, "{signed:?}");
    assert_eq!(
        check_signer(NEXT_CONTRACT, &signed.json(), new_id, app.payout),
        Some(OTHER_SIGNER)
    );
    assert_eq!(
        get(&next_engine, &receiver_path(app.id, old_id))
            .await
            .reply
            .code(409),
        "signing_key_rotated"
    );
    api.set_payout(app.id, unique_address()).await;
    assert_eq!(
        get(&api, &receiver_path(app.id, new_id))
            .await
            .reply
            .code(409),
        "signing_key_rotated"
    );
}

#[test]
fn a_page_node_is_https_or_loopback_and_carries_no_credentials() {
    for node in [
        PAGE_NODE,
        "https://sepolia.base.org",
        "http://127.0.0.1:8545/",
        "http://[::1]:8545/",
    ] {
        let parsed = PageNode::parse(node).map(|node| node.as_str().to_owned());
        assert_eq!(
            parsed,
            Ok(Url::parse(node).expect("url").to_string()),
            "{node}"
        );
    }
    for (node, refusal) in [
        ("http://node.example/rpc", PageNodeError::NotHttps),
        ("ws://127.0.0.1:8545/", PageNodeError::NotHttps),
        (
            "https://user:key@node.example/rpc",
            PageNodeError::NotPublic,
        ),
        ("https://key@node.example/rpc", PageNodeError::NotPublic),
        ("https://node.example/rpc#key", PageNodeError::NotPublic),
        ("node.example", PageNodeError::NotAUrl),
    ] {
        assert_eq!(PageNode::parse(node), Err(refusal), "{node}");
    }
}

#[tokio::test]
async fn the_routes_never_take_a_worker_connection() {
    let api = TestApi::with_page(settings()).await;
    let app = api.create_app().await;
    let order = purchase(&api, &app.key, "user-1").await;
    let id = order["id"].as_str().expect("id");
    // The worker pool the engine holds is this pool: once it is closed, a route that asks it for
    // a connection fails.
    api.db.worker.close().await;
    assert_eq!(get(&api, &order_path(app.id, id)).await.reply.status, 200);
    verified_check(
        &get(&api, &receiver_path(app.id, id)).await.reply.json(),
        id,
        app.payout,
    );
    assert!(
        api.db.worker_pool.begin().await.is_err(),
        "the worker pool still gives connections"
    );
}

#[tokio::test]
async fn the_page_and_its_files_carry_the_security_headers() {
    let api = TestApi::with_page(settings()).await;
    let app = api.create_app().await;
    let order = purchase(&api, &app.key, "user-1").await;
    let page = fetch(&page_url(&api, &order)).await;
    let mut served = vec![("page", page, "text/html; charset=utf-8")];
    for (file, content_type) in FILES {
        served.push((
            file,
            get(&api, &format!("/checkout/files/{file}")).await,
            content_type,
        ));
    }
    for (name, answer, content_type) in served {
        assert_eq!(answer.reply.status, 200, "{name}");
        assert_eq!(answer.header("content-type"), content_type, "{name}");
        assert_eq!(
            answer.header("content-security-policy"),
            PAGE_POLICY,
            "{name}"
        );
        assert_eq!(answer.header("referrer-policy"), "no-referrer", "{name}");
        assert_eq!(answer.header("x-content-type-options"), "nosniff", "{name}");
        assert_eq!(answer.header("x-frame-options"), "DENY", "{name}");
        assert_eq!(answer.header("cache-control"), "no-store", "{name}");
        // Base Account's window reaches the page through `window.opener`, which a
        // `same-origin` opener policy takes away.
        assert!(
            !answer.headers.contains_key("cross-origin-opener-policy"),
            "{name}"
        );
    }
    let html = fetch(&page_url(&api, &order)).await.reply.text();
    assert!(html.contains("<script type=\"module\" src=\"../files/main.mjs\"></script>"));
    assert!(
        !html.contains("<script>"),
        "the page holds an inline script"
    );
    for missing in [
        "/checkout/files/checkout.test.mjs",
        "/checkout/files/index.html",
        "/checkout/files/",
        "/checkout/files/vendor/",
        "/checkout/files/vendor/LICENSE",
        "/checkout/files/vendor/NOTES.md",
        "/checkout/files/vendor/base-account.min.js.map",
        "/checkout/files/link.mjs",
        "/checkout/files/test/checkout.test.mjs",
    ] {
        assert_eq!(get(&api, missing).await.reply.status, 404, "{missing}");
    }
}

/// Both pages get the pinned file of Base Account's SDK, byte for byte the file of
/// `@base-org/account` 2.6.0, from the engine's own origin.
#[tokio::test]
async fn both_pages_get_the_pinned_base_account_file() {
    let api = TestApi::with_page(settings()).await;
    for path in [
        format!("/checkout/files/{BASE_ACCOUNT_FILE}"),
        format!("/v1/link-page/files/{BASE_ACCOUNT_FILE}"),
    ] {
        let served = get(&api, &path).await;
        assert_eq!(served.reply.status, 200, "{path}");
        assert_eq!(served.reply.body.len(), BASE_ACCOUNT_BYTES, "{path}");
        assert_eq!(
            hex::encode(Sha256::digest(&served.reply.body)),
            BASE_ACCOUNT_SHA256,
            "{path}"
        );
    }
}

/// The engine serves the pinned file only when its bytes have the pinned SHA-256: the check passes
/// the bytes it serves, and refuses those bytes less their last byte, and the same bytes against
/// another hash.
#[tokio::test]
async fn only_the_pinned_bytes_of_the_base_account_file_are_served() {
    let api = TestApi::with_page(settings()).await;
    let served = get(&api, &format!("/checkout/files/{BASE_ACCOUNT_FILE}")).await;
    let file = String::from_utf8(served.reply.body).expect("the file is UTF-8");
    assert_eq!(
        hex::encode(honist_api::BASE_ACCOUNT_SHA256),
        BASE_ACCOUNT_SHA256
    );
    assert_eq!(
        pinned_file(&file, honist_api::BASE_ACCOUNT_SHA256),
        Some(file.as_str())
    );
    let shorter = &file[..file.len() - 1];
    assert_eq!(pinned_file(shorter, honist_api::BASE_ACCOUNT_SHA256), None);
    let other = B256::from(<[u8; 32]>::from(Sha256::digest(shorter.as_bytes())));
    assert_eq!(pinned_file(&file, other), None);
}

/// With WalletConnect on, the checkout page and the link page name the project ID, serve the
/// operator's file as the engine read it, under the pages' headers, and their policy adds the relay
/// to `connect-src` and the verify page as `frame-src`, and nothing else. With it off, no page
/// names a project ID, the file's address answers 404 on both pages, and the policy is
/// `PAGE_POLICY`.
#[tokio::test]
async fn walletconnect_on_names_the_project_serves_the_file_and_opens_the_policy_to_the_relay() {
    let on = TestApi::with_page(PageSettings {
        walletconnect: Some(WalletConnect::new(
            WALLETCONNECT_BYTES.to_vec(),
            ProjectId::parse(PROJECT_ID).expect("a project ID"),
        )),
        ..settings()
    })
    .await;
    let off = TestApi::with_page(settings()).await;
    for (api, policy, link_policy, project) in [
        (
            &on,
            WALLETCONNECT_PAGE_POLICY,
            WALLETCONNECT_LINK_POLICY,
            PROJECT_ID,
        ),
        (&off, PAGE_POLICY, LINK_POLICY_OFF, ""),
    ] {
        let app = api.create_app().await;
        let order = purchase(api, &app.key, "user-1").await;
        let page = fetch(&page_url(api, &order)).await;
        assert_eq!(page.header("content-security-policy"), policy);
        let html = String::from_utf8(page.reply.body.clone()).expect("the page is UTF-8");
        assert!(
            html.contains(&format!("data-walletconnect=\"{project}\"")),
            "{html}"
        );
        let link = fetch(&format!("{}/v1/link-page", api.origin)).await;
        assert_eq!(link.header("content-security-policy"), link_policy);
        let html = String::from_utf8(link.reply.body.clone()).expect("the page is UTF-8");
        assert!(
            html.contains(&format!("data-walletconnect=\"{project}\"")),
            "{html}"
        );
        for path in [
            format!("/checkout/files/{WALLETCONNECT_FILE}"),
            format!("/v1/link-page/files/{WALLETCONNECT_FILE}"),
        ] {
            let served = get(api, &path).await;
            if project.is_empty() {
                assert_eq!(served.reply.status, 404, "{path}");
            } else {
                assert_eq!(served.reply.status, 200, "{path}");
                assert_eq!(served.reply.body, WALLETCONNECT_BYTES, "{path}");
                assert_eq!(
                    served.header("content-type"),
                    "text/javascript; charset=utf-8",
                    "{path}"
                );
                assert_eq!(served.header("cache-control"), "no-store", "{path}");
                assert_eq!(served.header("x-content-type-options"), "nosniff", "{path}");
            }
        }
    }
}

/// The binary holds the pinned file once, though both pages serve it: the start of the file the
/// engine serves occurs exactly once in this test binary, which links the engine's library.
#[tokio::test]
async fn the_binary_holds_one_copy_of_the_base_account_file() {
    let api = TestApi::with_page(settings()).await;
    let served = get(&api, &format!("/checkout/files/{BASE_ACCOUNT_FILE}")).await;
    let needle = &served.reply.body[..NEEDLE_BYTES];
    let binary = std::fs::read(std::env::current_exe().expect("test binary")).expect("read binary");
    let copies = binary
        .iter()
        .enumerate()
        .filter(|(at, byte)| **byte == needle[0] && binary[*at..].starts_with(needle))
        .count();
    assert_eq!(copies, 1);
}

/// The receiver route signs one check per order, receiver, contract, and time. Within one newest
/// stored block it answers the check it signed before without calling the signer, which here
/// fails every call. A replaced receiver reads as not current at once, and once it is current
/// again the kept check serves. A newer block dates the check later, so the route signs again.
#[tokio::test]
async fn a_receiver_check_is_signed_once_per_order_and_block() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(Arc::clone(&key)).await;
    let app = api.create_app().await;
    let order = purchase(&api, &app.key, "user-1").await;
    let id = order["id"].as_str().expect("id");
    let path = receiver_path(app.id, id);
    let first = get(&api, &path).await.reply.json();
    let (checked_at, signature) = verified_check(&first, id, app.payout);

    key.set_failing(true);
    assert_eq!(get(&api, &path).await.reply.json(), first);
    api.set_payout(app.id, unique_address()).await;
    assert_eq!(
        get(&api, &path).await.reply.json(),
        json!({"receiver_current": false})
    );
    api.set_payout(app.id, app.payout).await;
    assert_eq!(get(&api, &path).await.reply.json(), first);

    api.add_block(CHAIN, checked_at + 60).await;
    assert_eq!(get(&api, &path).await.reply.code(503), "signer_failed");
    key.set_failing(false);
    let next = get(&api, &path).await.reply.json();
    let (next_checked_at, next_signature) = verified_check(&next, id, app.payout);
    assert_eq!(next_checked_at, checked_at + 50);
    assert_ne!(next_signature, signature);
}
