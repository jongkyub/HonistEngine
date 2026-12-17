//! Every reply that is not an order: a status, a stable machine-readable code, and a plain
//! message. No refusal carries a database error's text, a key, or a key's hash.

use std::borrow::Cow;
use std::fmt::Display;

use axum::Json;
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::payout_page::MAX_PROOF_ATTEMPTS;
use crate::public::PUBLIC_RETRY_AFTER;
use crate::request::MAX_ID_LEN;

#[derive(Debug)]
pub enum Refusal {
    /// No route has the request's path.
    NotFound,
    /// A route has the request's path, but not its method.
    MethodNotAllowed,
    /// A missing, malformed, unknown, or wrong API key. Every case gets the same reply.
    Unauthorized,
    MissingRequestId,
    InvalidRequestId,
    /// The body is longer than the route reads, this many bytes.
    BodyTooLarge(usize),
    /// The body is not the JSON the route reads. Holds an account of where.
    InvalidBody(String),
    InvalidAmount,
    InvalidUserId,
    InvalidCursor,
    /// No order of the calling app has this id, whether another app's order has it or none has.
    OrderNotFound,
    TokenNotAccepted,
    RequestIdReused,
    /// The receiver is a checkout contract or a token contract.
    ReceiverRefused,
    /// The app's payout wallet changed after the order's terms were read, so the database
    /// refused terms that pay the old one. The same request sent again pays the new one.
    PayoutWalletChanged,
    NoCheckoutContract,
    NoBlock,
    /// The newest stored block of the token's chain is older than `MAX_NEWEST_BLOCK_AGE`, so the
    /// engine is not reading that chain now and would not see a payment of the order.
    ChainReaderBehind,
    /// The signer is for a deployment other than the checkout contract in use.
    SignerNotForContract,
    /// The order's checkout contract names another signing address than the engine's key: the
    /// contract was replaced along with its key, so no receiver check the engine signs passes that
    /// contract, and the order cannot be paid.
    SigningKeyRotated,
    SignerFailed,
    /// No payout page has this token, or its page was used, expired, or took its
    /// `MAX_PROOF_ATTEMPTS` proofs (`page_gone`). Every case gets the same reply.
    PageUnavailable,
    /// The signature does not prove that the wallet signed the page's message.
    WalletNotProven,
    /// A node provider gave no answer, or the two gave different answers, so the wallet proof
    /// could not be checked.
    ProvidersUnavailable,
    /// The proven wallet is a checkout contract or a token contract.
    PayoutWalletRefused,
    /// A send's receiving user has no wallet link in the app.
    NoWalletLink,
    /// The receiving user's wallet link changed after the send's terms were read, so the
    /// database refused terms that pay the old wallet. The same request sent again pays the new
    /// one.
    WalletLinkChanged,
    /// A send's receiving user is its paying user.
    SendToSelf,
    /// No link page of the named app has this token, or its page was used, expired, or took its
    /// `MAX_PROOF_ATTEMPTS` proofs (`page_gone`). Every case gets the same reply.
    LinkPageUnavailable,
    /// The wallet proven on a link page is a checkout contract or a token contract.
    LinkedWalletRefused,
    /// Every place of the public routes is taken (`public::MAX_PUBLIC_REQUESTS`). The reply
    /// carries `Retry-After`.
    PublicRoutesBusy,
    /// A fault of the engine. The cause is in the log, not in the reply.
    Internal,
}

#[derive(Serialize)]
struct RefusalBody {
    code: &'static str,
    message: Cow<'static, str>,
}

impl Refusal {
    fn parts(self) -> (StatusCode, &'static str, Cow<'static, str>) {
        match self {
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                "not_found",
                "no route has this path".into(),
            ),
            Self::MethodNotAllowed => (
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "this path does not take this method".into(),
            ),
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "the API key is missing or not valid".into(),
            ),
            Self::MissingRequestId => (
                StatusCode::BAD_REQUEST,
                "missing_request_id",
                "the Idempotency-Key header must carry the request id".into(),
            ),
            Self::InvalidRequestId => (
                StatusCode::BAD_REQUEST,
                "invalid_request_id",
                format!(
                    "the request id must be one Idempotency-Key header of 1 to {MAX_ID_LEN} bytes \
                     with no control characters"
                )
                .into(),
            ),
            Self::BodyTooLarge(limit) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                format!("the body must be at most {limit} bytes").into(),
            ),
            Self::InvalidBody(detail) => (StatusCode::BAD_REQUEST, "invalid_body", detail.into()),
            Self::InvalidAmount => (
                StatusCode::BAD_REQUEST,
                "invalid_amount",
                "the amount must be a string of decimal digits from 1 to 2^256 - 1 in the token's \
                 base units, with no sign, point, exponent, space, or leading zero"
                    .into(),
            ),
            Self::InvalidUserId => (
                StatusCode::BAD_REQUEST,
                "invalid_user_id",
                format!("the user id must be 1 to {MAX_ID_LEN} bytes with no control characters")
                    .into(),
            ),
            Self::InvalidCursor => (
                StatusCode::BAD_REQUEST,
                "invalid_cursor",
                "before must be an order id".into(),
            ),
            Self::OrderNotFound => (
                StatusCode::NOT_FOUND,
                "order_not_found",
                "the app has no order with this id".into(),
            ),
            Self::TokenNotAccepted => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "token_not_accepted",
                "the engine does not accept this token on this chain".into(),
            ),
            Self::RequestIdReused => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "request_id_reused",
                "this request id already created an order for another request".into(),
            ),
            Self::ReceiverRefused => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "receiver_refused",
                "the order's receiver is a checkout contract or a token contract".into(),
            ),
            Self::PayoutWalletChanged => (
                StatusCode::SERVICE_UNAVAILABLE,
                "payout_wallet_changed",
                "the app's payout wallet changed while the order was created; send the request \
                 again with the same request id"
                    .into(),
            ),
            Self::NoCheckoutContract => (
                StatusCode::SERVICE_UNAVAILABLE,
                "no_checkout_contract",
                "no checkout contract is in use on the token's chain".into(),
            ),
            Self::NoBlock => (
                StatusCode::SERVICE_UNAVAILABLE,
                "no_block",
                "the engine has stored no block of the token's chain yet".into(),
            ),
            Self::ChainReaderBehind => (
                StatusCode::SERVICE_UNAVAILABLE,
                "chain_reader_behind",
                "the engine has stored no recent block of the token's chain, so it is not reading \
                 that chain now"
                    .into(),
            ),
            Self::SignerNotForContract => (
                StatusCode::SERVICE_UNAVAILABLE,
                "signer_not_for_contract",
                "the engine's signing key is not the key of the checkout contract in use".into(),
            ),
            Self::SigningKeyRotated => (
                StatusCode::CONFLICT,
                "signing_key_rotated",
                "the engine no longer holds the signing key of this order's checkout contract, so \
                 the order cannot be paid"
                    .into(),
            ),
            Self::SignerFailed => (
                StatusCode::SERVICE_UNAVAILABLE,
                "signer_failed",
                "the engine's signing key gave no signature".into(),
            ),
            Self::PageUnavailable => (
                StatusCode::NOT_FOUND,
                "page_unavailable",
                page_gone("the operator").into(),
            ),
            Self::WalletNotProven => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "wallet_not_proven",
                "the signature does not prove that this wallet signed the page's message".into(),
            ),
            Self::ProvidersUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "providers_unavailable",
                "the engine could not read the chain through both node providers in agreement; \
                 sign again later"
                    .into(),
            ),
            Self::PayoutWalletRefused => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "payout_wallet_refused",
                "a checkout contract or a token contract cannot be a payout wallet".into(),
            ),
            Self::NoWalletLink => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "no_wallet_link",
                "the receiving user has linked no wallet in this app".into(),
            ),
            Self::WalletLinkChanged => (
                StatusCode::SERVICE_UNAVAILABLE,
                "wallet_link_changed",
                "the receiving user's linked wallet changed while the order was created; send the \
                 request again with the same request id"
                    .into(),
            ),
            Self::SendToSelf => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "send_to_self",
                "a user cannot send to themselves".into(),
            ),
            Self::LinkPageUnavailable => (
                StatusCode::NOT_FOUND,
                "page_unavailable",
                page_gone("the app").into(),
            ),
            Self::LinkedWalletRefused => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "wallet_refused",
                "a checkout contract or a token contract cannot be linked to a user".into(),
            ),
            Self::PublicRoutesBusy => (
                StatusCode::SERVICE_UNAVAILABLE,
                "engine_busy",
                "the engine is busy; send the request again in a moment".into(),
            ),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "the engine failed; send the request again with the same request id".into(),
            ),
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let busy = matches!(self, Self::PublicRoutesBusy);
        let (status, code, message) = self.parts();
        let mut response = (status, Json(RefusalBody { code, message })).into_response();
        if busy {
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(PUBLIC_RETRY_AFTER.as_secs()));
        }
        response
    }
}

/// Logs a fault the caller cannot act on and gives the reply that hides it.
pub fn internal(what: &str, error: &dyn Display) -> Refusal {
    tracing::error!(%error, "{what}");
    Refusal::Internal
}

impl From<sqlx::Error> for Refusal {
    fn from(error: sqlx::Error) -> Self {
        internal("database error", &error)
    }
}

/// The message of the one refusal a payout page and a link page give for every page a proof
/// cannot use: none with the token, one used, one expired, or one that took its proofs. `ask`
/// names who opens a new page.
fn page_gone(ask: &str) -> String {
    format!(
        "this page does not exist, was used, expired, or took its {MAX_PROOF_ATTEMPTS} proofs; \
         ask {ask} for a new one"
    )
}
