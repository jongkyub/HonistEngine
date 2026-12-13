//! The checkout page's routes over HTTP: the order for the page, the receiver check, the page,
//! and its files.

use std::time::Duration;

use honist_api::wallet_proof::Providers;
use honist_api::{PageNode, PageNodeError};
use serde_json::{Value, json};
use url::Url;
use uuid::Uuid;

use super::{insert_send, link_wallet, order_path, page_url, receiver_path};
use crate::support::{
    CHAIN, CONTRACT, ONE_USDC, ORDER_LIFETIME_SECONDS, PageSettings, Reply, TestApi, unique_address,
};

/// A public node address, the one the page reads the chain through.
const PAGE_NODE: &str = "https://node.example/rpc";
/// Provider addresses that carry a key, as a paid node provider's do.
const PROVIDER_KEY: &str = "k3y-of-the-engine-provider";
const PAY_CUTOFF_SECONDS: u64 = 45;
/// The files the page loads, each with its content type.
const FILES: [(&str, &str); 9] = [
    ("main.mjs", "text/javascript; charset=utf-8"),
    ("checkout.mjs", "text/javascript; charset=utf-8"),
    ("abi.mjs", "text/javascript; charset=utf-8"),
    ("keccak.mjs", "text/javascript; charset=utf-8"),
    ("amount.mjs", "text/javascript; charset=utf-8"),
    ("eip712.mjs", "text/javascript; charset=utf-8"),
    ("rpc.mjs", "text/javascript; charset=utf-8"),
    ("wallets.mjs", "text/javascript; charset=utf-8"),
    ("page.css", "text/css; charset=utf-8"),
];
/// The content security policy of the page and its files with `PAGE_NODE` as the node.
const PAGE_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                           connect-src 'self' https://node.example; base-uri 'none'; \
                           form-action 'none'; frame-ancestors 'none'; \
                           require-trusted-types-for 'script'; trusted-types 'none'";

fn settings() -> PageSettings {
    PageSettings {
        node: PageNode::parse(PAGE_NODE).expect("node"),
        pay_cutoff: Duration::from_secs(PAY_CUTOFF_SECONDS),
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
            "kind": "purchase",
            "status": "waiting",
            "pay_cutoff_seconds": PAY_CUTOFF_SECONDS.to_string(),
            "node": PAGE_NODE,
        })
    );

    api.pay(id, unique_address()).await;
    let paid = get(&api, &order_path(app.id, id)).await.reply.json();
    assert_eq!(paid["status"], "paid");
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
    assert_eq!(check().await, json!({"receiver_current": true}));
    api.set_payout(app.id, unique_address()).await;
    assert_eq!(check().await, json!({"receiver_current": false}));
    api.set_payout(app.id, app.payout).await;
    assert_eq!(check().await, json!({"receiver_current": true}));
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
    assert_eq!(check().await, json!({"receiver_current": true}));
    // The app's payout wallet plays no part in a send.
    api.set_payout(app.id, unique_address()).await;
    assert_eq!(check().await, json!({"receiver_current": true}));
    link_wallet(&api, app.id, "receiver", unique_address()).await;
    assert_eq!(check().await, json!({"receiver_current": false}));
    link_wallet(&api, app.id, "receiver", first).await;
    assert_eq!(check().await, json!({"receiver_current": true}));
    // A receiving user with no linked wallet has no current receiver.
    sqlx::query("DELETE FROM wallet_links WHERE app_id = $1 AND user_id = 'receiver'")
        .bind(app.id.as_uuid())
        .execute(&api.db.superuser)
        .await
        .expect("unlink");
    assert_eq!(check().await, json!({"receiver_current": false}));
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
    ] {
        assert_eq!(get(&api, missing).await.reply.status, 404, "{missing}");
    }
}
