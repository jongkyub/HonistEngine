//! One HTTP attempt: a POST of the stored body with the Standard Webhooks headers. Only a 2xx
//! reply accepts the message. A redirect is a failure and is not followed, and the reply's body
//! is never read.

use std::error::Error;
use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};

/// The longest one attempt takes, from the start of the connection to the reply's status and
/// headers (`docs/requirements.md`, appendix line "Webhooks").
pub(crate) const ATTEMPT_TIME_BOUND: Duration = Duration::from_secs(15);

const WEBHOOK_ID: &str = "webhook-id";
const WEBHOOK_TIMESTAMP: &str = "webhook-timestamp";
const WEBHOOK_SIGNATURE: &str = "webhook-signature";
const JSON: &str = "application/json";

/// The client every attempt posts with. It connects to the webhook URL's own host and never
/// through a proxy, whatever `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, or their lowercase forms
/// hold: a proxy that answered 2xx would mark delivered a message the app server never saw.
pub(crate) fn client() -> Result<Client, reqwest::Error> {
    Client::builder()
        .timeout(ATTEMPT_TIME_BOUND)
        .redirect(Policy::none())
        .no_proxy()
        .build()
}

/// How an attempt ended.
pub(crate) enum Reply {
    Accepted,
    /// The app server replied with this status, which is not 2xx.
    Refused(StatusCode),
    /// No reply within `ATTEMPT_TIME_BOUND`, or no connection, and why.
    Failed(String),
}

pub(crate) async fn post(
    client: &Client,
    url: &str,
    id: &str,
    timestamp: u64,
    signature: &str,
    body: String,
) -> Reply {
    let sent = client
        .post(url)
        .header(WEBHOOK_ID, id)
        .header(WEBHOOK_TIMESTAMP, timestamp)
        .header(WEBHOOK_SIGNATURE, signature)
        .header(CONTENT_TYPE, JSON)
        .body(body)
        .send()
        .await;
    match sent {
        Ok(reply) if reply.status().is_success() => Reply::Accepted,
        Ok(reply) => Reply::Refused(reply.status()),
        Err(error) => Reply::Failed(describe(error)),
    }
}

/// `error` and each error under it, joined with ": ", without the request's URL, because a
/// developer may put a token of their own in the webhook URL.
fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}
