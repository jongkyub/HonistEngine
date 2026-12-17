//! The checkout page: its routes over HTTP (`routes`), its scripts' own tests under Node
//! (`scripts`), and the page in a real browser against the real routes, anvil with the real
//! checkout contract, and Postgres (`pages`, driven over the DevTools protocol by `browser`, with
//! the test wallet of `wallet`, Base Account's window of `popup`, and the chain of `chain`).

mod browser;
mod chain;
mod pages;
mod popup;
mod relay;
mod routes;
mod scripts;
mod wallet;

use alloy_primitives::{Address, B256};
use honist_checkout::{
    Amount, ChainId, Deadline, OrderId, OrderTerms, TokenAddress, WalletAddress,
};
use honist_db::{AppId, Db};
use honist_keys::{KeySource, Secret, open_order_signer};
use serde_json::Value;
use uuid::Uuid;

use crate::support::{CONTRACT, DEPLOYMENT, SIGNER_KEY, TestApi, TestApp, unique_hash};

/// The page's address on the engine for an order reply's `checkout_url`: the same path, on the
/// engine's own origin.
pub fn page_url(api: &TestApi, order: &Value) -> String {
    let link = order["checkout_url"].as_str().expect("checkout_url");
    let path = &link[link.find("://").expect("scheme") + 3..];
    let path = &path[path.find('/').expect("path")..];
    format!("{}{path}", api.origin)
}

/// The path of an order's JSON route for the page.
pub fn order_path(app: AppId, order: &str) -> String {
    format!("/v1/checkout/{}/{order}", app.as_uuid())
}

/// The path of an order's receiver check.
pub fn receiver_path(app: AppId, order: &str) -> String {
    format!("{}/receiver", order_path(app, order))
}

/// Links `address` to `user_id` in `app`, or replaces the user's link, as a link page does.
pub async fn link_wallet(api: &TestApi, app: AppId, user_id: &str, address: Address) {
    sqlx::query(
        "INSERT INTO wallet_links (app_id, user_id, address, proven_at) VALUES ($1, $2, $3, now()) \
         ON CONFLICT (app_id, user_id) DO UPDATE SET address = $3, proven_at = now()",
    )
    .bind(Db(app))
    .bind(user_id)
    .bind(Db(address))
    .execute(&api.db.superuser)
    .await
    .expect("wallet link");
}

/// A send from `user_id` to `receiving_user_id`'s linked wallet of `amount` base units of the
/// token `token_id` at `token`, signed by the checkout contract's signer, stored as the HTTP role
/// stores an order. Returns the order's id.
pub async fn insert_send(
    api: &TestApi,
    app: &TestApp,
    users: (&str, &str),
    token: (i64, Address),
    amount: u64,
    deadline: u64,
) -> String {
    insert_send_with(api, app, users, token, amount, deadline, |_| {}).await
}

/// `insert_send`, with `edit` applied to the signer's signature before the order is stored.
pub async fn insert_send_with(
    api: &TestApi,
    app: &TestApp,
    (user_id, receiving_user_id): (&str, &str),
    (token_id, token): (i64, Address),
    amount: u64,
    deadline: u64,
    edit: impl FnOnce(&mut Vec<u8>),
) -> String {
    let receiver: Db<Address> =
        sqlx::query_scalar("SELECT address FROM wallet_links WHERE app_id = $1 AND user_id = $2")
            .bind(Db(app.id))
            .bind(receiving_user_id)
            .fetch_one(&api.db.superuser)
            .await
            .expect("the receiving user's link");
    let signer = open_order_signer(
        KeySource::PlainKey(Secret::new(SIGNER_KEY.to_owned())),
        DEPLOYMENT,
    )
    .await
    .expect("signer");
    let id = OrderId::new_v7();
    let terms = OrderTerms {
        order_id: id,
        token: TokenAddress::new(token).expect("token"),
        amount: Amount::new(alloy_primitives::U256::from(amount)).expect("amount"),
        receiver: WalletAddress::new(receiver.0).expect("receiver"),
        deadline: Deadline::from_unix_seconds(deadline),
    };
    let signed = signer.sign_order(terms).await.expect("sign");
    let terms = signed.terms();
    let mut signature = signed.signature().as_slice().to_vec();
    edit(&mut signature);
    sqlx::query(
        "INSERT INTO orders (id, app_id, kind, user_id, receiving_user_id, receiver, token_id, \
             amount, deadline, checkout_contract_id, terms_digest, signature, request_id, \
             request_hash, created_block) \
         SELECT $1, $2, 'send', $3, $4, $5, $6, $7, $8, c.id, $9, $10, $11, $12, 0 \
         FROM checkout_contracts c WHERE c.chain_id = $13 AND c.address = $14",
    )
    .bind(Db(id))
    .bind(Db(app.id))
    .bind(user_id)
    .bind(receiving_user_id)
    .bind(Db(receiver.0))
    .bind(token_id)
    .bind(Db(terms.amount))
    .bind(Db(terms.deadline))
    .bind(Db(signed.terms_digest()))
    .bind(signature)
    .bind(Uuid::now_v7().to_string())
    .bind(Db::<B256>(unique_hash()))
    .bind(Db(ChainId::new(DEPLOYMENT.chain_id.get())))
    .bind(Db(CONTRACT))
    .execute(&api.db.superuser)
    .await
    .expect("send order");
    id.as_uuid().to_string()
}
