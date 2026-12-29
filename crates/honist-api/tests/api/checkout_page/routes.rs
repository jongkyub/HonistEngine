//! The checkout page's routes over HTTP: the order for the page, the receiver check, the page,
//! and its files.

use std::time::Duration;

use alloy_primitives::{B256, hex};
use honist_api::wallet_proof::Providers;
use honist_api::{PageNode, PageNodeError, ProjectId, WalletConnect, pinned_file};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use super::{order_path, page_url, receiver_path};
use crate::support::{
    CHAIN, CONTRACT, ONE_USDC, ORDER_LIFETIME_SECONDS, PageSettings, Reply, TestApi, unique_address,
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
/// A project ID and a file the tests give the engine as WalletConnect's.
const PROJECT_ID: &str = "00112233445566778899aabbccddeeff";
const WALLETCONNECT_BYTES: &[u8] = b"globalThis.walletconnectStandIn = 1;\n";
const WALLETCONNECT_FILE: &str = "vendor/walletconnect.js";

/// The pinned file of Base Account's SDK in the page's file folder, its size in bytes, and its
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

    let mut answers = vec![
        get(&api, &order_path(app.id, id)).await,
        get(&api, &receiver_path(app.id, id)).await,
        fetch(&page_url(&api, &order)).await,
    ];
    for (file, _) in FILES {
        answers.push(get(&api, &format!("/checkout/files/{file}")).await);
    }
    for answer in answers {
        assert_eq!(answer.reply.status, 200, "{:?}", answer.reply);
        let text = format!("{:?} {}", answer.headers, answer.reply.text());
        for secret in [user, PROVIDER_KEY, "primary.example", "secondary.example"] {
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
    assert_eq!(check().await, json!({"receiver_current": true}));
    api.set_payout(app.id, unique_address()).await;
    assert_eq!(check().await, json!({"receiver_current": false}));
    // The order for the page still names the receiver it was signed for.
    let page = get(&api, &order_path(app.id, id)).await.reply.json();
    assert_eq!(page["terms"]["receiver"], order["receiver"]);
    api.set_payout(app.id, app.payout).await;
    assert_eq!(check().await, json!({"receiver_current": true}));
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
    assert_eq!(
        get(&api, &receiver_path(app.id, id)).await.reply.json(),
        json!({"receiver_current": true})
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
        "/checkout/files/test/checkout.test.mjs",
    ] {
        assert_eq!(get(&api, missing).await.reply.status, 404, "{missing}");
    }
}

/// The page gets the pinned file of Base Account's SDK, byte for byte the file of
/// `@base-org/account` 2.6.0, from the engine's own origin.
#[tokio::test]
async fn the_page_gets_the_pinned_base_account_file() {
    let api = TestApi::with_page(settings()).await;
    let served = get(&api, &format!("/checkout/files/{BASE_ACCOUNT_FILE}")).await;
    assert_eq!(served.reply.status, 200);
    assert_eq!(served.reply.body.len(), BASE_ACCOUNT_BYTES);
    assert_eq!(
        hex::encode(Sha256::digest(&served.reply.body)),
        BASE_ACCOUNT_SHA256
    );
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

/// With WalletConnect on, the page names the project ID, the engine serves the operator's file as
/// it read it, under the page's headers, and the page's policy adds the relay to `connect-src` and
/// the verify page as `frame-src`, and nothing else. With it off, the page names no project ID, the
/// file's address answers 404, and the policy is `PAGE_POLICY`.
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
    for (api, policy, project) in [
        (&on, WALLETCONNECT_PAGE_POLICY, PROJECT_ID),
        (&off, PAGE_POLICY, ""),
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
        let served = get(api, &format!("/checkout/files/{WALLETCONNECT_FILE}")).await;
        if project.is_empty() {
            assert_eq!(served.reply.status, 404);
        } else {
            assert_eq!(served.reply.status, 200);
            assert_eq!(served.reply.body, WALLETCONNECT_BYTES);
            assert_eq!(
                served.header("content-type"),
                "text/javascript; charset=utf-8"
            );
            assert_eq!(served.header("cache-control"), "no-store");
            assert_eq!(served.header("x-content-type-options"), "nosniff");
        }
    }
}

/// The binary holds the pinned file once: the start of the file the engine serves occurs exactly
/// once in this test binary, which links the engine's library.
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
