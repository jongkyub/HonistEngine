//! The public routes' share of the engine: at most 16 requests to the routes a browser calls with
//! no API key run at once. The test fills the places with receiver checks that wait at a signer
//! gate, and then every public route refuses at once with 503 and `Retry-After`, while the pages'
//! static files and the API key routes still answer. The number is written out here rather than
//! read from the crate's constant, so a constant changed in the code fails here.

use std::sync::Arc;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::checkout_page::{order_path, receiver_path};
use crate::support::{ControlledKey, ONE_USDC, Reply, TestApi, TestApp};

/// `docs/requirements.md`, "Public routes": at most 16 requests to the public routes run at once.
const PUBLIC_PLACES: usize = 16;
/// The `Retry-After` of the refusal, in seconds.
const RETRY_AFTER_SECONDS: &str = "1";

/// The six public routes, each as a method and a path, with a body for a post: the order and the
/// receiver check of `order` for the checkout page, and the message and the proof of the link
/// pages and of the payout pages. A body names no page that exists: a request that got past the
/// limit would answer that no such page exists.
fn public_routes(app: &TestApp, order: &str) -> Vec<(reqwest::Method, String, Option<Value>)> {
    let app_id = app.id.as_uuid().to_string();
    let address = "0x00000000000000000000000000000000000000aa";
    let signature = format!("0x{}", "11".repeat(65));
    vec![
        (reqwest::Method::GET, order_path(app.id, order), None),
        (reqwest::Method::GET, receiver_path(app.id, order), None),
        (
            reqwest::Method::POST,
            "/v1/link-page/message".to_owned(),
            Some(json!({"app_id": app_id, "page": "hl_none", "address": address})),
        ),
        (
            reqwest::Method::POST,
            "/v1/link-page/proof".to_owned(),
            Some(
                json!({"app_id": app_id, "page": "hl_none", "address": address,
                        "signature": signature}),
            ),
        ),
        (
            reqwest::Method::POST,
            "/v1/payout-page/message".to_owned(),
            Some(json!({"page": "hp_none", "address": address})),
        ),
        (
            reqwest::Method::POST,
            "/v1/payout-page/proof".to_owned(),
            Some(json!({"page": "hp_none", "address": address, "signature": signature})),
        ),
    ]
}

async fn call(api: &TestApi, method: reqwest::Method, path: &str, body: Option<&Value>) -> Reply {
    let request = api.request(method, path);
    let request = match body {
        Some(body) => request.json(body),
        None => request,
    };
    api.send(request).await
}

/// The status and the `Retry-After` header of a request sent with no body.
async fn status_and_retry_after(api: &TestApi, path: &str) -> (u16, Option<String>) {
    let response = api.get_request(path).send().await.expect("request");
    let retry_after = response
        .headers()
        .get("retry-after")
        .map(|value| value.to_str().expect("text").to_owned());
    (response.status().as_u16(), retry_after)
}

/// The path of an order's checkout page, from its `checkout_url`.
fn page_path(order: &Value) -> String {
    let link = order["checkout_url"].as_str().expect("checkout_url");
    let after_scheme = &link[link.find("://").expect("scheme") + 3..];
    after_scheme[after_scheme.find('/').expect("path")..].to_owned()
}

async fn purchase(api: &TestApi, app: &TestApp) -> Value {
    api.post_order(
        &app.key,
        Some(&Uuid::now_v7().to_string()),
        &api.purchase("user-1", ONE_USDC),
    )
    .await
    .order()
}

/// Sends `count` receiver checks, one per order of `orders`, which wait at the signer gate.
fn held_checks(
    api: &TestApi,
    app: &TestApp,
    orders: &[Value],
) -> Vec<tokio::task::JoinHandle<reqwest::Response>> {
    orders
        .iter()
        .map(|order| {
            let id = order["id"].as_str().expect("id");
            let request = api.get_request(&receiver_path(app.id, id));
            tokio::spawn(async move { request.send().await.expect("request") })
        })
        .collect()
}

#[tokio::test]
async fn a_public_request_past_the_last_place_is_refused_at_once_until_a_place_frees() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(Arc::clone(&key)).await;
    let app = api.create_app().await;
    let mut orders = Vec::new();
    for _ in 0..=PUBLIC_PLACES {
        orders.push(purchase(&api, &app).await);
    }
    let spare = orders.pop().expect("an order of its own");
    let spare_id = spare["id"].as_str().expect("id");

    // One place short of the limit, a public request still runs.
    key.hold_next(PUBLIC_PLACES - 1);
    let mut held = held_checks(&api, &app, &orders[..PUBLIC_PLACES - 1]);
    key.wait_held(u32::try_from(PUBLIC_PLACES - 1).expect("places"))
        .await;
    let read = api
        .send(api.get_request(&order_path(app.id, spare_id)))
        .await;
    assert_eq!(read.status, 200, "{read:?}");

    // The last place taken, every public route refuses at once, before it reads a body, the
    // database, or a node provider.
    key.hold_next(1);
    held.extend(held_checks(&api, &app, &orders[PUBLIC_PLACES - 1..]));
    key.wait_held(1).await;
    for (method, path, body) in public_routes(&app, spare_id) {
        let reply = call(&api, method.clone(), &path, body.as_ref()).await;
        assert_eq!(reply.code(503), "engine_busy", "{method} {path}");
    }
    let (status, retry_after) = status_and_retry_after(&api, &order_path(app.id, spare_id)).await;
    assert_eq!(status, 503);
    assert_eq!(retry_after.as_deref(), Some(RETRY_AFTER_SECONDS));

    // The pages and their files read no database and take no place, and the API key routes have
    // connections of their own.
    for path in [
        page_path(&spare),
        format!(
            "{}/files/page.css",
            page_path(&spare)
                .rsplitn(3, '/')
                .nth(2)
                .expect("the checkout page's base path")
        ),
        "/v1/link-page".to_owned(),
        "/v1/link-page/files/link.css".to_owned(),
        "/v1/payout-page".to_owned(),
    ] {
        let reply = api.send(api.get_request(&path)).await;
        assert_eq!(reply.status, 200, "{path}: {reply:?}");
    }
    let lookup = api.get(&app.key, &format!("/v1/orders/{spare_id}")).await;
    assert_eq!(lookup.status, 200, "{lookup:?}");

    // A place freed, the public routes run again.
    key.release(PUBLIC_PLACES);
    for answer in held {
        assert_eq!(answer.await.expect("task").status().as_u16(), 200);
    }
    let read = api
        .send(api.get_request(&order_path(app.id, spare_id)))
        .await;
    assert_eq!(read.status, 200, "{read:?}");
}
