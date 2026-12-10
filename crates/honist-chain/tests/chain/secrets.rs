//! A provider URL carries the provider's API key in its path or query, so no text the reader
//! produces holds a part of one: no error that names a provider, no alert, and no `Debug` output.

use alloy_primitives::Address;
use honist_chain::{ChainReader, Endpoints, Polled, StartError};
use serde_json::json;
use tokio::net::TcpListener;
use url::Url;

use crate::support::alerts::Alerts;
use crate::support::anvil::FAR_FINALIZED;
use crate::support::proxy::{Behavior, Proxy};
use crate::support::{CHAIN, TestChain, TestDb};

const PATH_KEY: &str = "pathkey7f3a9c";
const QUERY_KEY: &str = "querykey5d1e8b";
/// The HTTP status of a web server's page for a path it does not serve.
const NOT_FOUND: u16 = 404;
/// A JSON-RPC server error code.
const SERVER_ERROR_CODE: i64 = -32_000;

/// `url` with a key in its path and one in its query, as hosted providers write them. The test
/// proxies answer on any path.
fn with_keys(url: &Url) -> Url {
    url.join(&format!("v2/{PATH_KEY}?apikey={QUERY_KEY}"))
        .expect("url")
}

fn assert_no_key(what: &str, text: &str) {
    for key in [PATH_KEY, QUERY_KEY] {
        assert!(
            !text.contains(key),
            "{what} holds a part of a provider URL: {text}"
        );
    }
}

/// A URL at which nothing listens.
async fn closed_url() -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    drop(listener);
    format!("http://{address}/").parse().expect("url")
}

#[test]
fn equal_endpoints_and_the_debug_output_of_endpoints_show_no_url() {
    let primary = with_keys(&"http://127.0.0.1:8545/".parse().expect("url"));
    let secondary = with_keys(&"http://127.0.0.1:8546/".parse().expect("url"));
    let error = Endpoints::new(primary.clone(), primary.clone()).expect_err("equal");
    assert_no_key("the error", &error.to_string());
    assert_no_key("the error's Debug output", &format!("{error:?}"));
    let endpoints = Endpoints::new(primary, secondary).expect("endpoints");
    assert_no_key("the Debug output", &format!("{endpoints:?}"));
}

#[tokio::test]
async fn a_provider_that_fails_at_start_is_named_without_its_url() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let endpoints = Endpoints::new(
        with_keys(&chain.primary.url),
        with_keys(&closed_url().await),
    )
    .expect("endpoints");
    match ChainReader::start(&db.worker, CHAIN, endpoints).await {
        Err(error @ StartError::Provider { .. }) => {
            assert_no_key("the error", &error.to_string());
            assert_no_key("the error's Debug output", &format!("{error:?}"));
        }
        other => panic!("expected the secondary to fail the start, got {other:?}"),
    }
}

type Fault = fn(&Proxy);

/// Each way a provider can fail with a text that holds its URL or a part of it.
const FAULTS: [(&str, Fault); 4] = [
    ("no answer", |proxy| proxy.set(Behavior::Drop)),
    ("an error page that names the path", |proxy| {
        proxy.set(Behavior::Refuse(NOT_FOUND));
    }),
    ("an error answer that names the keys", |proxy| {
        proxy.rewrite_answers(|_, _, answer| {
            *answer = json!({
                "jsonrpc": "2.0",
                "id": answer["id"].clone(),
                "error": {
                    "code": SERVER_ERROR_CODE,
                    "message": format!("unknown key {PATH_KEY} or {QUERY_KEY}"),
                },
            });
        });
    }),
    ("a head that is the keys", |proxy| {
        proxy.rewrite(|method, _, result| {
            if method == "eth_blockNumber" {
                *result = json!(format!("{PATH_KEY}{QUERY_KEY}"));
            }
        });
    }),
];

#[tokio::test]
async fn a_failing_provider_raises_its_alert_without_its_url() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    db.add_contract(CHAIN, Address::repeat_byte(0x11), 1).await;
    let endpoints = Endpoints::new(
        with_keys(&chain.primary.url),
        with_keys(&chain.secondary.url),
    )
    .expect("endpoints");
    let mut reader = ChainReader::start(&db.worker, CHAIN, endpoints)
        .await
        .expect("start");
    assert_eq!(reader.poll().await.expect("poll"), Polled::Idle);
    assert_no_key("the reader's Debug output", &format!("{reader:?}"));
    assert_eq!(alerts.take(), vec![]);

    for (name, fault) in FAULTS {
        fault(&chain.secondary);
        reader.poll().await.expect("poll");
        let raised = alerts.take();
        assert_eq!(raised.len(), 1, "{name}: {raised:?}");
        assert_eq!(raised[0].name, "provider_unreachable", "{name}");
        assert_eq!(raised[0].field("provider"), "secondary", "{name}");
        for (field, text) in &raised[0].fields {
            assert_no_key(&format!("{name}: the alert's {field}"), text);
        }
        chain.secondary.pass();
    }
}

/// A provider that answers a block's log request with an error lacks that block for the poll:
/// one warn event names the chain, the block, the provider, and the error, without a part of the
/// URL, and no alert is raised.
#[tokio::test]
async fn a_failed_log_request_warns_once_without_the_url() {
    let (alerts, _guard) = Alerts::catch();
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let secondary = with_keys(&chain.secondary.url);
    let endpoints =
        Endpoints::new(with_keys(&chain.primary.url), secondary.clone()).expect("endpoints");
    let mut reader = ChainReader::start(&db.worker, CHAIN, endpoints)
        .await
        .expect("start");
    reader.poll().await.expect("poll");
    let stored = db.stored(CHAIN).await;

    let lacking = chain.anvil.emit(emitter, b"lacking").await;
    chain.secondary.rewrite_answers(move |method, _, answer| {
        if method == "eth_getLogs" {
            *answer = json!({
                "jsonrpc": "2.0",
                "id": answer["id"].clone(),
                "error": {"code": SERVER_ERROR_CODE, "message": format!("unknown block at {secondary}")},
            });
        }
    });
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, stored);
    assert_eq!(alerts.take_besides_emitter(emitter), vec![]);
    let warnings = alerts.take_warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].name, "log_request_failed");
    assert_eq!(warnings[0].field("chain"), CHAIN.get().to_string());
    assert_eq!(warnings[0].field("number"), lacking.to_string());
    assert_eq!(warnings[0].field("provider"), "secondary");
    assert!(warnings[0].field("error").contains("unknown block at"));
    for (field, text) in &warnings[0].fields {
        assert_no_key(&format!("the warning's {field}"), text);
    }

    chain.secondary.pass();
    reader.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
    assert_eq!(alerts.take_warnings(), vec![]);
}
