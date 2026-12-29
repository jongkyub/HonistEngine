//! `GET /v1/orders/{order_id}` and `GET /v1/users/{user_id}/orders`: what was stored, with the
//! status the worker role sets, newest first in pages that hold each order once, and only the
//! calling app's orders.

use std::collections::HashSet;

use futures_util::future::join_all;
use honist_api::ORDERS_PAGE_SIZE;
use serde_json::Value;
use uuid::Uuid;

use crate::support::{ControlledKey, ONE_USDC, TestApi, TestApp, address_of, unique_address};

const USER: &str = "user-1";

async fn create(api: &TestApi, app: &TestApp, request_id: &str, user: &str) -> Value {
    api.post_order(&app.key, Some(request_id), &api.purchase(user, ONE_USDC))
        .await
        .order()
}

/// Every page of `user`'s orders, each checked to hold at most a page.
async fn all_pages(api: &TestApi, app: &TestApp, user: &str) -> Vec<Value> {
    let mut orders = Vec::new();
    let mut path = format!("/v1/users/{user}/orders");
    loop {
        let reply = api.get(&app.key, &path).await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        let page = reply.json();
        let page_orders = page["orders"].as_array().expect("orders").clone();
        assert!(page_orders.len() <= usize::from(ORDERS_PAGE_SIZE));
        orders.extend(page_orders);
        match page["next_before"].as_str() {
            Some(next) => path = format!("/v1/users/{user}/orders?before={next}"),
            None => return orders,
        }
    }
}

#[tokio::test]
async fn a_lookup_returns_the_stored_order_and_the_status_the_worker_set() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let created = api
        .post_order(&app.key, Some("look"), &api.purchase(USER, ONE_USDC))
        .await;
    let order = created.order();
    let path = format!("/v1/orders/{}", order["id"].as_str().unwrap());

    let found = api.get(&app.key, &path).await;
    assert_eq!(found.status, 200);
    assert_eq!(found.body, created.body);
    let listed = all_pages(&api, &app, USER).await;
    assert_eq!(listed, vec![order.clone()]);

    let payer = unique_address();
    api.pay(order["id"].as_str().unwrap(), payer).await;
    let paid = api.get(&app.key, &path).await.json();
    assert_eq!(paid["status"], "unsafe");
    assert_eq!(address_of(&paid["payer"]), payer);
    let mut expected = order.clone();
    expected["status"] = "unsafe".into();
    expected["payer"] = paid["payer"].clone();
    assert_eq!(paid, expected);
    assert_eq!(all_pages(&api, &app, USER).await, vec![expected]);
}

/// More than two pages of one user's orders, among other users' orders and another app's orders
/// for the same user id: newest first, each once, and nothing else.
#[tokio::test]
async fn a_users_orders_come_newest_first_in_pages_that_hold_each_order_once() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let other_app = api.create_app().await;
    let count = 2 * usize::from(ORDERS_PAGE_SIZE) + 1;
    let mut created = Vec::new();
    for n in 0..count {
        created.push(create(&api, &app, &format!("mine-{n}"), USER).await);
        if n % 10 == 0 {
            create(&api, &app, &format!("theirs-{n}"), "user-2").await;
            create(&api, &other_app, &format!("other-app-{n}"), USER).await;
        }
    }
    created.reverse();
    let listed = all_pages(&api, &app, USER).await;
    assert_eq!(listed, created);
    let ids: Vec<Uuid> = listed
        .iter()
        .map(|order| Uuid::parse_str(order["id"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), count);
    assert!(ids.windows(2).all(|pair| pair[0] > pair[1]));

    // An exact page count ends with no next page.
    let page = api
        .get(
            &app.key,
            &format!(
                "/v1/users/{USER}/orders?before={}",
                ids[count - 1 - usize::from(ORDERS_PAGE_SIZE)]
            ),
        )
        .await
        .json();
    assert_eq!(
        page["orders"].as_array().unwrap().len(),
        usize::from(ORDERS_PAGE_SIZE)
    );
    assert_eq!(page["next_before"], Value::Null);

    let nobody = api.get(&app.key, "/v1/users/nobody/orders").await.json();
    assert_eq!(
        nobody,
        serde_json::json!({"orders": [], "next_before": null})
    );
    let bad_cursor = api
        .get(
            &app.key,
            &format!("/v1/users/{USER}/orders?before=not-an-id"),
        )
        .await;
    assert_eq!(bad_cursor.code(400), "invalid_cursor");
}

/// More than two pages of one user's orders created at the same moment list once each, in falling
/// id order. The first order's signing call waits until all the others are stored, so that order
/// has the lowest id and the latest creation time.
#[tokio::test]
async fn orders_created_at_the_same_moment_list_once_each_in_falling_id_order() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    let (api, app) = (&api, &app);
    let count = 2 * usize::from(ORDERS_PAGE_SIZE) + 1;

    key.hold_next(1);
    let (first, mut created) = tokio::join!(create(api, app, "held", USER), async {
        key.wait_held(1).await;
        let created = join_all(
            (0..count)
                .map(|n| async move { create(api, app, &format!("at-once-{n}"), USER).await }),
        )
        .await;
        key.release(1);
        created
    });
    created.push(first);
    let mut expected: Vec<Uuid> = created.iter().map(order_id).collect();
    expected.sort_unstable_by(|a, b| b.cmp(a));

    let listed: Vec<Uuid> = all_pages(api, app, USER)
        .await
        .iter()
        .map(order_id)
        .collect();
    assert_eq!(listed, expected);
}

fn order_id(order: &Value) -> Uuid {
    Uuid::parse_str(order["id"].as_str().expect("id")).expect("order id")
}

/// User ids and request ids are kept as sent, case and spaces included. Each comes back and is
/// stored as sent, the request id in its bare form and in the draft's quoted form, the only form
/// that can carry a leading or a trailing space. `Alice`, `alice`, and ` alice ` are three users
/// with lists of their own, and request ids that differ only in case or in a leading and a
/// trailing space create one order each, even for the same purchase.
#[tokio::test]
async fn user_ids_and_request_ids_are_kept_as_sent() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    // The Idempotency-Key header as sent, the request id it carries, and the user id.
    let sent = [
        ("Order-1", "Order-1", "Alice"),
        ("order-1", "order-1", "alice"),
        ("ORDER-1", "ORDER-1", "Alice"),
        ("\" order-1 \"", " order-1 ", "alice"),
        ("\"Order-2\"", "Order-2", " alice "),
        ("\"order-2\"", "order-2", " alice "),
    ];
    let mut created = Vec::new();
    for (header, request_id, user) in sent {
        let order = create(&api, &app, header, user).await;
        assert_eq!(order["request_id"], request_id, "{header}");
        assert_eq!(order["user_id"], user, "{header}");
        let stored = api.stored(order["id"].as_str().unwrap()).await;
        assert_eq!(
            (stored.request_id.as_str(), stored.user_id.as_str()),
            (request_id, user)
        );
        created.push((user, order));
    }
    assert_eq!(api.order_count().await, i64::try_from(sent.len()).unwrap());
    for user in ["Alice", "alice", " alice "] {
        let newest_first: Vec<Value> = created
            .iter()
            .rev()
            .filter(|(owner, _)| *owner == user)
            .map(|(_, order)| order.clone())
            .collect();
        assert_eq!(all_pages(&api, &app, user).await, newest_first, "{user:?}");
    }
}

/// App A's key cannot read, list, or retry app B's order, and B's request id is free for A.
#[tokio::test]
async fn one_apps_key_cannot_read_list_or_retry_another_apps_order() {
    let api = TestApi::new().await;
    let a = api.create_app().await;
    let b = api.create_app().await;
    let b_reply = api
        .post_order(&b.key, Some("shared-id"), &api.purchase(USER, ONE_USDC))
        .await;
    let b_order = b_reply.order();
    let b_path = format!("/v1/orders/{}", b_order["id"].as_str().unwrap());

    let not_found = api.get(&a.key, &b_path).await;
    assert_eq!(not_found.code(404), "order_not_found");
    for path in [
        format!("/v1/orders/{}", Uuid::now_v7()),
        "/v1/orders/not-an-id".to_owned(),
    ] {
        assert_eq!(api.get(&a.key, &path).await, not_found, "{path}");
    }
    assert!(all_pages(&api, &a, USER).await.is_empty());

    let a_order = api
        .post_order(&a.key, Some("shared-id"), &api.purchase(USER, ONE_USDC))
        .await
        .order();
    assert_ne!(a_order["id"], b_order["id"]);
    assert_eq!(address_of(&a_order["receiver"]), a.payout);
    assert_eq!(api.stored(a_order["id"].as_str().unwrap()).await.app, a.id);
    assert_eq!(all_pages(&api, &a, USER).await, vec![a_order]);
    assert_eq!(
        api.post_order(&b.key, Some("shared-id"), &api.purchase(USER, ONE_USDC))
            .await,
        b_reply
    );
    assert_eq!(api.get(&b.key, &b_path).await.body, b_reply.body);
    assert_eq!(api.order_count().await, 2);
}
