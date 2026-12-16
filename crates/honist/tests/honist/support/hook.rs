//! An app's webhook endpoint: an HTTP server that keeps every request it receives and answers
//! 200.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::time::Instant;

pub struct Received {
    pub headers: HeaderMap,
    pub body: Bytes,
}

#[derive(Default)]
struct Shared {
    received: Mutex<Vec<Received>>,
    changed: Notify,
}

pub struct Hook {
    pub url: String,
    shared: Arc<Shared>,
}

impl Hook {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/hook", listener.local_addr().expect("address"));
        let shared = Arc::new(Shared::default());
        let server = Arc::clone(&shared);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = Arc::clone(&server);
                tokio::spawn(async move {
                    let service = service_fn(move |request| receive(request, Arc::clone(&shared)));
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self { url, shared }
    }

    /// Waits for the first request and returns its headers and body.
    pub async fn first(&self, limit: Duration) -> (HeaderMap, Bytes) {
        let deadline = Instant::now() + limit;
        loop {
            let changed = self.shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(first) = self.shared.received.lock().expect("received").first() {
                return (first.headers.clone(), first.body.clone());
            }
            tokio::time::timeout_at(deadline, changed)
                .await
                .unwrap_or_else(|_| panic!("no webhook request within {limit:?}"));
        }
    }

    /// Every request received so far, in the order they came: its headers and body.
    pub fn received(&self) -> Vec<(HeaderMap, Bytes)> {
        self.shared
            .received
            .lock()
            .expect("received")
            .iter()
            .map(|received| (received.headers.clone(), received.body.clone()))
            .collect()
    }

    /// Waits for the first request that `matches` takes and returns its headers and body, or
    /// `None` when none came within `limit`.
    pub async fn wait_for(
        &self,
        limit: Duration,
        matches: impl Fn(&HeaderMap, &Bytes) -> bool,
    ) -> Option<(HeaderMap, Bytes)> {
        let deadline = Instant::now() + limit;
        loop {
            let changed = self.shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(found) = self
                .received()
                .into_iter()
                .find(|(headers, body)| matches(headers, body))
            {
                return Some(found);
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return None;
            }
        }
    }
}

async fn receive(
    request: Request<Incoming>,
    shared: Arc<Shared>,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let headers = request.headers().clone();
    let body = request.into_body().collect().await?.to_bytes();
    shared
        .received
        .lock()
        .expect("received")
        .push(Received { headers, body });
    shared.changed.notify_waiters();
    Ok(Response::new(Full::new(Bytes::new())))
}
