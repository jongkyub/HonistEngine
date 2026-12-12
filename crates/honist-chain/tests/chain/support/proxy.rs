//! A JSON-RPC proxy in front of anvil, one per provider, so the reader under test reaches its
//! providers over HTTP as in production while a test changes, drops, delays, or refuses their
//! answers, changes their requests, and counts them.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::watch;
use url::Url;

/// Changes the answer to one call: the method, its params, and the answer object (with its
/// `result` or `error`) to change in place.
pub type Rewrite = Arc<dyn Fn(&str, &Value, &mut Value) + Send + Sync>;

/// Changes the params of one call before the proxy forwards it: the method and the params.
pub type RequestRewrite = Arc<dyn Fn(&str, &mut Value) + Send + Sync>;

/// Picks calls by their method and params.
pub type CallMatch = Arc<dyn Fn(&str, &Value) -> bool + Send + Sync>;

#[derive(Clone)]
pub enum Behavior {
    /// Forwards every request and answer unchanged.
    Pass,
    /// Forwards every request and changes each answer object of the answer.
    Rewrite(Rewrite),
    /// Closes the connection without an answer.
    Drop,
    /// Waits before it forwards.
    Delay(Duration),
    /// Waits before it forwards a request that holds a call the match picks, single or in a
    /// batch, and forwards every other request at once.
    DelayCalls(CallMatch, Duration),
    /// Holds a request that holds a call the match picks, single or in a batch, at the gate until
    /// the gate opens, and forwards every other request at once.
    HoldCalls(CallMatch, Arc<Gate>),
    /// Answers with this HTTP status and a body that names the request's path and query, as a
    /// web server's error page does.
    Refuse(u16),
}

/// A point where proxies hold requests until the test lets them go, so a test acts at a known
/// point of a poll. Each held request counts itself as arrived, then waits until the gate opens.
/// An open gate holds nothing.
pub struct Gate {
    arrived: watch::Sender<usize>,
    open: watch::Sender<bool>,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            arrived: watch::Sender::new(0),
            open: watch::Sender::new(false),
        })
    }

    /// Waits until `count` requests have arrived at the gate.
    pub async fn arrived(&self, count: usize) {
        self.arrived
            .subscribe()
            .wait_for(|arrived| *arrived >= count)
            .await
            .expect("gate");
    }

    /// Lets every held request through, and every later one.
    pub fn open(&self) {
        self.open.send_replace(true);
    }

    async fn pass(&self) {
        self.arrived.send_modify(|arrived| *arrived += 1);
        self.open
            .subscribe()
            .wait_for(|open| *open)
            .await
            .expect("gate");
    }
}

/// One call the proxy received, as the reader sent it, and when it arrived.
#[derive(Clone, Debug)]
struct Call {
    method: String,
    params: Value,
    at: Instant,
}

pub struct Proxy {
    pub url: Url,
    behavior: Arc<Mutex<Behavior>>,
    requests: Arc<Mutex<Option<RequestRewrite>>>,
    calls: Arc<Mutex<Vec<Call>>>,
}

#[derive(Debug, thiserror::Error)]
#[error("the proxy dropped the answer")]
struct Dropped;

/// What every connection of one proxy shares.
#[derive(Clone)]
struct Shared {
    behavior: Arc<Mutex<Behavior>>,
    requests: Arc<Mutex<Option<RequestRewrite>>>,
    calls: Arc<Mutex<Vec<Call>>>,
    client: reqwest::Client,
    upstream: Url,
}

impl Proxy {
    pub async fn start(upstream: Url) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/", listener.local_addr().expect("address"))
            .parse()
            .expect("proxy url");
        let shared = Shared {
            behavior: Arc::new(Mutex::new(Behavior::Pass)),
            requests: Arc::new(Mutex::new(None)),
            calls: Arc::new(Mutex::new(Vec::new())),
            client: reqwest::Client::new(),
            upstream,
        };
        let proxy = Self {
            url,
            behavior: Arc::clone(&shared.behavior),
            requests: Arc::clone(&shared.requests),
            calls: Arc::clone(&shared.calls),
        };
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = shared.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| forward(request, shared.clone()));
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        proxy
    }

    pub fn set(&self, behavior: Behavior) {
        *self.behavior.lock().expect("behavior") = behavior;
    }

    /// Changes the `result` of each answer that has one.
    pub fn rewrite(&self, rewrite: impl Fn(&str, &Value, &mut Value) + Send + Sync + 'static) {
        self.rewrite_answers(move |method, params, answer| {
            if let Some(result) = answer.get_mut("result") {
                rewrite(method, params, result);
            }
        });
    }

    /// Changes each answer object, which may hold a `result` or an `error`.
    pub fn rewrite_answers(
        &self,
        rewrite: impl Fn(&str, &Value, &mut Value) + Send + Sync + 'static,
    ) {
        self.set(Behavior::Rewrite(Arc::new(rewrite)));
    }

    /// Delays each request that holds a call `matches` picks by `delay`.
    pub fn delay_calls(
        &self,
        delay: Duration,
        matches: impl Fn(&str, &Value) -> bool + Send + Sync + 'static,
    ) {
        self.set(Behavior::DelayCalls(Arc::new(matches), delay));
    }

    /// Holds each request that holds a call `matches` picks at `gate` until it opens.
    pub fn hold_calls(
        &self,
        gate: &Arc<Gate>,
        matches: impl Fn(&str, &Value) -> bool + Send + Sync + 'static,
    ) {
        self.set(Behavior::HoldCalls(Arc::new(matches), Arc::clone(gate)));
    }

    /// Changes the params of each call before it is forwarded, until `pass`.
    pub fn rewrite_requests(&self, rewrite: impl Fn(&str, &mut Value) + Send + Sync + 'static) {
        *self.requests.lock().expect("requests") = Some(Arc::new(rewrite));
    }

    /// Forwards every request and answer unchanged from now on.
    pub fn pass(&self) {
        self.set(Behavior::Pass);
        *self.requests.lock().expect("requests") = None;
    }

    /// The params of every call of `method` the proxy received, in order, as the reader sent them.
    pub fn calls(&self, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .filter(|call| call.method == method)
            .map(|call| call.params.clone())
            .collect()
    }

    /// When each call of `method` the proxy received arrived, with its params, in order.
    pub fn timed_calls(&self, method: &str) -> Vec<(Instant, Value)> {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .filter(|call| call.method == method)
            .map(|call| (call.at, call.params.clone()))
            .collect()
    }

    /// Forgets the calls received so far.
    pub fn forget_calls(&self) {
        self.calls.lock().expect("calls").clear();
    }
}

async fn forward(
    request: Request<Incoming>,
    shared: Shared,
) -> Result<Response<Full<Bytes>>, Dropped> {
    let target = request.uri().to_string();
    let body = request
        .into_body()
        .collect()
        .await
        .map_err(|_| Dropped)?
        .to_bytes();
    // What the reader sent. The answer rewrite sees these params, before any request rewrite.
    let mut sent: Value = serde_json::from_slice(&body).expect("request json");
    let mut request = sent.clone();
    let rewrite_request = shared.requests.lock().expect("requests").clone();
    {
        let at = Instant::now();
        let mut calls = shared.calls.lock().expect("calls");
        for call in calls_of(&mut request) {
            let method = call["method"].as_str().unwrap_or_default().to_owned();
            calls.push(Call {
                method: method.clone(),
                params: call["params"].clone(),
                at,
            });
            if let Some(rewrite) = &rewrite_request {
                rewrite(&method, &mut call["params"]);
            }
        }
    }
    let behavior = shared.behavior.lock().expect("behavior").clone();
    match &behavior {
        Behavior::Drop => return Err(Dropped),
        Behavior::Delay(delay) => tokio::time::sleep(*delay).await,
        Behavior::DelayCalls(matches, delay) => {
            let picked = calls_of(&mut sent.clone())
                .iter()
                .any(|call| matches(call["method"].as_str().unwrap_or_default(), &call["params"]));
            if picked {
                tokio::time::sleep(*delay).await;
            }
        }
        Behavior::HoldCalls(matches, gate) => {
            let picked = calls_of(&mut sent.clone())
                .iter()
                .any(|call| matches(call["method"].as_str().unwrap_or_default(), &call["params"]));
            if picked {
                gate.pass().await;
            }
        }
        Behavior::Refuse(status) => {
            return Ok(Response::builder()
                .status(*status)
                .body(Full::new(Bytes::from(format!("Cannot POST {target}"))))
                .expect("response"));
        }
        Behavior::Pass | Behavior::Rewrite(_) => {}
    }
    let answer = shared
        .client
        .post(shared.upstream)
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .map_err(|_| Dropped)?
        .bytes()
        .await
        .map_err(|_| Dropped)?;
    let answer = match &behavior {
        Behavior::Rewrite(rewrite) => {
            let mut answer: Value = serde_json::from_slice(&answer).expect("answer json");
            rewrite_answer(&mut sent, &mut answer, rewrite);
            Bytes::from(answer.to_string())
        }
        Behavior::Pass
        | Behavior::Drop
        | Behavior::Delay(_)
        | Behavior::DelayCalls(..)
        | Behavior::HoldCalls(..)
        | Behavior::Refuse(_) => answer,
    };
    Ok(Response::builder()
        .header("content-type", "application/json")
        .body(Full::new(answer))
        .expect("response"))
}

/// Whether a call is the `eth_getBlockByNumber` call for block `number`.
pub fn is_header(method: &str, params: &Value, number: u64) -> bool {
    method == "eth_getBlockByNumber" && params[0] == serde_json::json!(format!("{number:#x}"))
}

/// Each call of a single request or a batch request.
fn calls_of(request: &mut Value) -> Vec<&mut Value> {
    if request.is_array() {
        request.as_array_mut().expect("batch").iter_mut().collect()
    } else {
        vec![request]
    }
}

/// Applies `rewrite` to each answer object of a single answer or a batch answer, matched to its
/// call by id.
fn rewrite_answer(request: &mut Value, answer: &mut Value, rewrite: &Rewrite) {
    let calls = calls_of(request);
    for answer in calls_of(answer) {
        let Some(call) = calls.iter().find(|call| call["id"] == answer["id"]) else {
            continue;
        };
        let method = call["method"].as_str().unwrap_or_default();
        rewrite(method, &call["params"], answer);
    }
}
