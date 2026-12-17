//! The share of the engine that the public routes get. The public routes are the ones a browser
//! calls with no API key: the checkout page's order and receiver routes, and the message and proof
//! routes of the link pages and the payout pages. Each takes a place among at most
//! `MAX_PUBLIC_REQUESTS` places before it opens a database connection or calls a node provider,
//! and holds it until it replies. A route with a body reads and parses its bounded body first, so
//! a client that sends its body slowly holds no place. A request that finds every place taken gets
//! `Refusal::PublicRoutesBusy` at once. So however many public requests arrive, the API key routes
//! keep the rest of the HTTP role's connections. The pages and their static files read no database
//! and take no place.
//!
//! The limit counts requests from every client together. A limit per client address belongs at
//! the operator's reverse proxy: the engine sits behind it and cannot trust an address header.

use std::time::Duration;

use tokio::sync::{Semaphore, SemaphorePermit};

use crate::refusal::Refusal;

/// The most requests to the public routes that run at once: half of the 32 connections of the
/// HTTP role's pool (`HTTP_POOL_SIZE` of the engine's binary, which checks that this is fewer), so
/// the API key routes always have the other half. A public request holds at most one connection
/// at a time.
pub const MAX_PUBLIC_REQUESTS: usize = 16;

/// How long a public request refused for the limit waits before it is sent again, in the
/// `Retry-After` header of the refusal: one second, the time most public requests take to end.
pub const PUBLIC_RETRY_AFTER: Duration = Duration::from_secs(1);

/// The places of the public routes' requests.
pub(crate) struct PublicRequests(Semaphore);

impl PublicRequests {
    pub(crate) fn new() -> Self {
        Self(Semaphore::new(MAX_PUBLIC_REQUESTS))
    }

    /// A place for one public request, which it holds until the returned permit drops, or
    /// `PublicRoutesBusy` when every place is taken. It never waits.
    pub(crate) fn admit(&self) -> Result<SemaphorePermit<'_>, Refusal> {
        self.0.try_acquire().map_err(|_| Refusal::PublicRoutesBusy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_place_after_the_last_is_refused_until_a_place_frees() {
        let public = PublicRequests::new();
        let mut held: Vec<_> = (0..MAX_PUBLIC_REQUESTS - 1)
            .map(|_| public.admit().expect("a free place"))
            .collect();
        held.push(public.admit().expect("the last place"));
        assert!(matches!(public.admit(), Err(Refusal::PublicRoutesBusy)));
        held.pop();
        assert!(public.admit().is_ok());
    }
}
