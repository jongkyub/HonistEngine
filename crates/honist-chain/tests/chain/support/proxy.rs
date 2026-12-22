//! A JSON-RPC proxy in front of anvil, one per provider, so the reader under test reaches its
//! providers over HTTP as in production while a test changes, drops, delays, or refuses their
//! answers, changes their requests, and counts them. Apart from that behavior, a proxy can limit
//! the requests it takes as node providers do (`Limit`).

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

/// How a proxy limits the requests it takes, as node providers do, apart from its `Behavior`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// Takes every request.
    None,
    /// Answers a batch of more than this many calls with HTTP 413 as a whole, as thirdweb does
    /// above 25 or 10.
    BatchesAbove(usize),
    /// Answers each call past this many since the last [`Proxy::tick`] with an error of its own,
    /// as `https://sepolia.base.org` does past 25 requests a second, counted per call of a batch.
    PerTick(usize),
}

/// The status of an answer to a batch above the proxy's limit.
const PAYLOAD_TOO_LARGE: u16 = 413;
/// The error a call past the limit of `Limit::PerTick` gets.
const OVER_LIMIT_CODE: i64 = -32_005;
const OVER_LIMIT_MESSAGE: &str = "25/second request limit reached";

/// What the proxy's limit has taken.
struct Limited {
    limit: Limit,
    /// The calls taken since the last tick.
    taken: usize,
    /// The calls answered with an error or refused for the limit.
    refused: usize,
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

/// One call the proxy received, as the reader sent it, when it arrived, and the number of the
/// request that held it.
#[derive(Clone, Debug)]
struct Call {
    method: String,
    params: Value,
    at: Instant,
    request: usize,
}

pub struct Proxy {
    pub url: Url,
    behavior: Arc<Mutex<Behavior>>,
    requests: Arc<Mutex<Option<RequestRewrite>>>,
    calls: Arc<Mutex<Vec<Call>>>,
    limited: Arc<Mutex<Limited>>,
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
    limited: Arc<Mutex<Limited>>,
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
            limited: Arc::new(Mutex::new(Limited {
                limit: Limit::None,
                taken: 0,
                refused: 0,
            })),
            client: reqwest::Client::new(),
            upstream,
        };
        let proxy = Self {
            url,
            behavior: Arc::clone(&shared.behavior),
            requests: Arc::clone(&shared.requests),
            calls: Arc::clone(&shared.calls),
            limited: Arc::clone(&shared.limited),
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

    /// Limits the requests the proxy takes from now on, with nothing taken yet.
    pub fn limit(&self, limit: Limit) {
        let mut limited = self.limited.lock().expect("limit");
        limited.limit = limit;
        limited.taken = 0;
    }

    /// Starts the next "second" of `Limit::PerTick`.
    pub fn tick(&self) {
        self.limited.lock().expect("limit").taken = 0;
    }

    /// How many calls the limit has refused so far.
    pub fn refused(&self) -> usize {
        self.limited.lock().expect("limit").refused
    }

    /// The number of calls of `method` in each request that held one, in order.
    pub fn batch_sizes(&self, method: &str) -> Vec<usize> {
        let calls = self.calls.lock().expect("calls");
        let mut sizes: Vec<(usize, usize)> = Vec::new();
        for call in calls.iter().filter(|call| call.method == method) {
            match sizes.last_mut() {
                Some((request, size)) if *request == call.request => *size += 1,
                _ => sizes.push((call.request, 1)),
            }
        }
        sizes.into_iter().map(|(_, size)| size).collect()
    }

    /// How many calls the proxy received so far, each call of a batch counted.
    pub fn call_count(&self) -> usize {
        self.calls.lock().expect("calls").len()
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
        let number = calls.last().map_or(0, |call| call.request + 1);
        for call in calls_of(&mut request) {
            let method = call["method"].as_str().unwrap_or_default().to_owned();
            calls.push(Call {
                method: method.clone(),
                params: call["params"].clone(),
                at,
                request: number,
            });
            if let Some(rewrite) = &rewrite_request {
                rewrite(&method, &mut call["params"]);
            }
        }
    }
    // The ids of the calls past the limit, which get an error of their own.
    let over: Vec<Value> = {
        let mut limited = shared.limited.lock().expect("limit");
        let calls = calls_of(&mut sent.clone())
            .into_iter()
            .map(|call| call["id"].clone())
            .collect::<Vec<_>>();
        match limited.limit {
            Limit::BatchesAbove(most) if sent.is_array() && calls.len() > most => {
                limited.refused += calls.len();
                return Ok(Response::builder()
                    .status(PAYLOAD_TOO_LARGE)
                    .body(Full::new(Bytes::from("Payload Too Large")))
                    .expect("response"));
            }
            Limit::PerTick(most) => {
                let left = most.saturating_sub(limited.taken);
                limited.taken += calls.len();
                let over: Vec<Value> = calls.into_iter().skip(left).collect();
                limited.refused += over.len();
                over
            }
            Limit::None | Limit::BatchesAbove(_) => Vec::new(),
        }
    };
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
    let answer = if over.is_empty() {
        answer
    } else {
        let mut answer: Value = serde_json::from_slice(&answer).expect("answer json");
        for answer in calls_of(&mut answer) {
            if over.contains(&answer["id"]) {
                answer.as_object_mut().expect("answer").remove("result");
                answer["error"] =
                    serde_json::json!({"code": OVER_LIMIT_CODE, "message": OVER_LIMIT_MESSAGE});
            }
        }
        Bytes::from(answer.to_string())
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
