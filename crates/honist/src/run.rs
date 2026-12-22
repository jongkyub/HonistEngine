//! `honist run`: the start checks, in the order of `checks`, then the chain reader, the HTTP API,
//! and message delivery in one process until `SIGTERM` or `SIGINT`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::process::ExitCode;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::body::Body as AxumBody;
use bytes::Bytes;
use honist_api::payout_page::PageLifetime;
use honist_api::wallet_proof::Providers as ProofProviders;
use honist_api::{ApiState, MAX_PUBLIC_REQUESTS, PageNode, PublicOrigin, WalletConnect, router};
use honist_chain::{ChainReader, Endpoints, ReaderError, StartError};
use honist_checkout::{ChainId, OrderSigner};
use honist_db::{HTTP_ROLE, HttpPool, PoolError, WORKER_ROLE, WorkerPool};
use honist_dispatch::{Dispatcher, WebhookSecretKey};
use honist_keys::{open_order_signer, open_webhook_secret_key};
use http_body::{Body, Frame, SizeHint};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use sqlx::PgPool;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinHandle;
use tokio::time::{Instant, Sleep};
use tower::ServiceExt;

use crate::checks::{self, Check, OnChain, PoolNotes, Refusal};
use crate::settings::{Hidden, RunSettings, checkout_page_base};

/// Connections of the HTTP role: one per request in flight that reads or writes the database.
const HTTP_POOL_SIZE: u32 = 32;
/// Connections of the worker role. The chain reader takes one for good, and message delivery
/// holds one per claim and per record of an attempt, which are short transactions.
const WORKER_POOL_SIZE: u32 = 16;
/// Connections of the worker role for the payout pages' requests, which run with the HTTP role's
/// time-outs. A request holds one at a time, and no more requests to the public routes run at
/// once than `MAX_PUBLIC_REQUESTS`, so a pool of that many never makes a payout page wait for a
/// connection.
const PAGE_WORKER_POOL_SIZE: u32 = MAX_PUBLIC_REQUESTS as u32;

// The public routes leave connections of each pool to the routes that need no public limit: the
// API key routes on the HTTP role's pool, and the chain reader and message delivery on the worker
// role's pool.
const _: () = assert!((MAX_PUBLIC_REQUESTS as u32) < HTTP_POOL_SIZE);

/// The longest a client may take to send a request head, counted from when the server waits for
/// it, on a new connection or between two requests of one connection. An app server writes its
/// head at once, so this bounds only a client that holds a connection open.
pub const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest a client may take to send a request body, counted from the end of its head. The
/// largest body the API takes is 16 KiB.
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How long requests in flight may run after `SIGTERM` or `SIGINT`: a body read, then a signing
/// call to KMS (`honist_keys::KMS_CALL_TIMEOUT`), and the database around them.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(20);
/// How long the engine waits before it tries again to take the chain's lock that another process
/// holds. During a deploy the new process takes over reading this long after the old one exits.
pub const LOCK_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// How long the engine waits before it starts the chain reader again after a stop that
/// `after_reader_stop` restarts.
pub const READER_RESTART_PAUSE: Duration = Duration::from_secs(5);
/// How long the engine waits after an accept error that is not about one connection, such as a
/// process out of file descriptors, before it accepts again.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_secs(1);

/// The alert of a checkout contract row in use that the chain shows retired at start.
pub const CONTRACT_RETIRED_ALERT: &str = "checkout_contract_retired";
/// The alert of a chain reader that stopped, or did not start, for an error, and starts again.
pub const READER_RESTARTED_ALERT: &str = "reader_restarted";
/// The alert of a chain reader that has not taken the chain's lock for `READER_LOCK_ALERT_AFTER`.
pub const READER_LOCK_ALERT: &str = "reader_lock_unavailable";

/// Everything the start checks passed, ready to serve.
struct Engine {
    chain: ChainId,
    endpoints: Endpoints,
    http: HttpPool,
    worker: WorkerPool,
    /// The worker role's connections of the payout pages' requests, with the HTTP role's
    /// time-outs. The chain reader and message delivery use `worker`, with bounds of their own.
    page_worker: WorkerPool,
    signer: OrderSigner,
    webhook_key: WebhookSecretKey,
    listen: SocketAddr,
    order_ttl: Duration,
    public_origin: PublicOrigin,
    proof_providers: ProofProviders,
    link_page_lifetime: PageLifetime,
    pay_cutoff: Duration,
    page_node: PageNode,
    reader_lock_alert_after: Duration,
    walletconnect: Option<WalletConnect>,
}

pub async fn run() -> ExitCode {
    let settings = match RunSettings::read() {
        Ok(settings) => settings,
        Err(error) => return refused(&Refusal::new(Check::Settings, error)),
    };
    tracing::info!(
        chain = settings.chain.chain.get(),
        listen = %settings.listen,
        order_ttl_seconds = settings.order_ttl.as_secs(),
        link_page_ttl_seconds = settings.link_page_lifetime.seconds(),
        pay_cutoff_seconds = settings.pay_cutoff.as_secs(),
        reader_lock_alert_after_seconds = settings.reader_lock_alert_after.as_secs(),
        walletconnect = settings.walletconnect.is_some(),
        "settings read"
    );
    let mut notes = PoolNotes::default();
    match start(settings, &mut notes).await {
        Ok(engine) => engine.serve().await,
        Err(refusal) => refused(&notes.explain(refusal)),
    }
}

fn refused(refusal: &Refusal) -> ExitCode {
    refusal.log("the engine refuses to start");
    ExitCode::FAILURE
}

pub fn pool_refusal(error: PoolError) -> Refusal {
    match error {
        PoolError::WrongRole { .. } => Refusal::new(Check::DatabaseRoles, error),
        PoolError::Database(error) => Refusal::new(Check::Database, checks::connect_error(&error)),
    }
}

async fn start(settings: RunSettings, notes: &mut PoolNotes) -> Result<Engine, Refusal> {
    let RunSettings {
        chain: chain_settings,
        page_node,
        http_database,
        worker_database,
        listen,
        public_origin: Hidden(public_origin),
        signing_key,
        webhook_key,
        order_ttl,
        link_page_lifetime,
        pay_cutoff,
        reader_lock_alert_after,
        walletconnect,
    } = settings;
    let walletconnect = walletconnect.map(checks::walletconnect_file).transpose()?;
    let chain = chain_settings.chain;
    let token = chain_settings.token;
    let (endpoints, proof_providers, providers) = checks::providers(&chain_settings).await?;
    checks::page_node(&chain_settings, &page_node).await?;
    let Hidden(page_node) = page_node;

    let http_database = checks::with_http_time_outs(&http_database);
    let page_database = checks::with_http_time_outs(&worker_database);
    let http = checks::connect(HTTP_ROLE, &http_database, HTTP_POOL_SIZE, notes).await?;
    let worker = checks::connect(WORKER_ROLE, &worker_database, WORKER_POOL_SIZE, notes).await?;
    let page_worker =
        checks::connect(WORKER_ROLE, &page_database, PAGE_WORKER_POOL_SIZE, notes).await?;
    checks::database_role(&http, HTTP_ROLE).await?;
    checks::database_role(&worker, WORKER_ROLE).await?;
    checks::same_database(&http, &worker).await?;
    checks::http_time_outs(&http, HTTP_ROLE).await?;
    checks::http_time_outs(&page_worker, WORKER_ROLE).await?;
    let http_pool = HttpPool::new(http).await.map_err(pool_refusal)?;
    let worker_pool = WorkerPool::new(worker.clone())
        .await
        .map_err(pool_refusal)?;
    let page_pool = WorkerPool::new(page_worker).await.map_err(pool_refusal)?;

    checks::schema(&worker).await?;
    checks::token(&worker, &providers, token).await?;

    let row = checks::newest_verified_row(&worker, chain)
        .await?
        .ok_or_else(|| {
            Refusal::new(
                Check::CheckoutContract,
                format!(
                    "no checkout contract row of chain {} has passed its checks; add one with \
                     `honist contract add`",
                    chain.get()
                ),
            )
        })?;
    let code_hash = checks::stored_code_hash(&row)?;
    if row.in_use {
        let on_chain =
            checks::contract_on_chain(&providers, &row.deployment, code_hash, token.address)
                .await?;
        match on_chain {
            OnChain::Matches => {}
            OnChain::Retired => retire_at_start(&worker, row.id, &row.deployment).await?,
        }
    } else {
        tracing::warn!(
            chain = chain.get(),
            "no checkout contract is in use, so order creation is refused until `honist \
             contract add` puts one into use and the engine starts again"
        );
    }

    // The signer of the row in use, or, with none in use, of the row retired last: the API
    // refuses every new order then, before it asks the signer.
    let signer = open_order_signer(signing_key.source().await, row.deployment)
        .await
        .map_err(|error| Refusal::new(Check::SigningKey, error))?;
    let webhook_key = open_webhook_secret_key(webhook_key.source().await, chain)
        .await
        .map_err(|error| Refusal::new(Check::WebhookKey, error))?;
    checks::webhook_secrets(&worker, &webhook_key).await?;
    checks::log_window(&providers).await?;
    Ok(Engine {
        chain,
        endpoints,
        http: http_pool,
        worker: worker_pool,
        page_worker: page_pool,
        signer,
        webhook_key,
        listen,
        order_ttl,
        public_origin,
        proof_providers,
        link_page_lifetime,
        pay_cutoff,
        page_node,
        reader_lock_alert_after,
        walletconnect,
    })
}

/// Marks the row in use retired, because both providers read its retire switch as flipped, and
/// alerts. The engine then starts with no row in use on the chain.
async fn retire_at_start(
    worker: &PgPool,
    id: i64,
    deployment: &honist_checkout::CheckoutDeployment,
) -> Result<(), Refusal> {
    sqlx::query(
        "UPDATE checkout_contracts SET retired_at = now() WHERE id = $1 AND retired_at IS NULL",
    )
    .bind(id)
    .execute(worker)
    .await
    .map_err(|error| Refusal::new(Check::CheckoutContract, checks::statement_error(&error)))?;
    tracing::error!(
        alert = CONTRACT_RETIRED_ALERT,
        chain = deployment.chain_id.get(),
        contract = %deployment.contract,
        "checkout contract retired on chain; the row is marked retired, and order creation is \
         refused until a new row is in use"
    );
    Ok(())
}

impl Engine {
    async fn serve(self) -> ExitCode {
        let Self {
            chain,
            endpoints,
            http,
            worker,
            page_worker,
            signer,
            webhook_key,
            listen,
            order_ttl,
            public_origin,
            proof_providers,
            link_page_lifetime,
            pay_cutoff,
            page_node,
            reader_lock_alert_after,
            walletconnect,
        } = self;
        let (mut terminate, mut interrupt) = match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(terminate), Ok(interrupt)) => (terminate, interrupt),
            (Err(error), _) | (_, Err(error)) => {
                return refused(&Refusal::new(Check::Listen, error));
            }
        };
        let dispatcher = match Dispatcher::new(worker.clone(), webhook_key) {
            Ok(dispatcher) => dispatcher,
            Err(error) => return refused(&Refusal::new(Check::Listen, error)),
        };
        let listener = match TcpListener::bind(listen).await {
            Ok(listener) => listener,
            Err(error) => return refused(&Refusal::new(Check::Listen, error)),
        };
        if let Ok(address) = listener.local_addr() {
            tracing::info!(address = %address, "listening");
        }
        let app = router(ApiState {
            pool: http,
            signer,
            order_lifetime: order_ttl,
            checkout_page_base: checkout_page_base(&public_origin),
            worker: page_worker,
            public_origin,
            providers: proof_providers,
            link_page_lifetime,
            pay_cutoff,
            page_node,
            walletconnect,
        });

        let graceful = GracefulShutdown::new();
        let mut reader = tokio::spawn(read_chain(
            worker,
            chain,
            endpoints,
            reader_lock_alert_after,
        ));
        let signal = async {
            tokio::select! {
                _ = terminate.recv() => "SIGTERM",
                _ = interrupt.recv() => "SIGINT",
            }
        };
        // The listener goes with the server's future when this returns, so no new connection is
        // accepted.
        let stop = first_stop(
            signal,
            accept(listener, app, &graceful),
            dispatcher.run(),
            &mut reader,
        )
        .await;
        reader.abort();
        match &stop {
            Stop::Signal(name) => {
                tracing::info!(signal = name, "stopping: no new connection is accepted");
                if tokio::time::timeout(SHUTDOWN_GRACE, graceful.shutdown())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        grace_seconds = SHUTDOWN_GRACE.as_secs(),
                        "requests still in flight after the grace period are cut"
                    );
                }
                tracing::info!("stopped");
            }
            Stop::Failed(reason) => tracing::error!(reason, "the engine stops"),
        }
        stop.exit_code()
    }
}

/// Why the engine stops.
#[derive(Debug)]
enum Stop {
    /// `SIGTERM` or `SIGINT`: the engine lets requests in flight end.
    Signal(&'static str),
    Failed(String),
}

impl Stop {
    /// The process's exit status: success after a signal, failure after anything else.
    fn exit_code(&self) -> ExitCode {
        match self {
            Self::Signal(_) => ExitCode::SUCCESS,
            Self::Failed(_) => ExitCode::FAILURE,
        }
    }
}

/// Waits for the first of what ends the engine: a signal, which `signal` names; message delivery
/// ending; or the chain reader's task failing. The API server never ends on its own. A reader
/// that returns stays stopped, and the API and delivery go on: only a failure of its task, such
/// as a panic, ends the engine. When a failure and a signal are ready at once, the failure wins,
/// so the log names it and the exit status shows it: the branches are polled in their order.
async fn first_stop(
    signal: impl Future<Output = &'static str>,
    server: impl Future<Output = Infallible>,
    delivery: impl Future<Output: std::fmt::Debug>,
    reader: &mut JoinHandle<()>,
) -> Stop {
    tokio::pin!(signal, server, delivery);
    tokio::select! {
        biased;
        ended = &mut delivery => Stop::Failed(format!("message delivery ended: {ended:?}")),
        Err(error) = reader => Stop::Failed(format!("the chain reader task failed: {error}")),
        never = &mut server => match never {},
        name = &mut signal => Stop::Signal(name),
    }
}

/// Accepts connections until the future is dropped. Each connection gets `HEAD_READ_TIMEOUT` for
/// every request head and `BODY_READ_TIMEOUT` for every request body, and `graceful` lets the
/// shutdown wait for it.
async fn accept(listener: TcpListener, app: Router, graceful: &GracefulShutdown) -> Infallible {
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) if is_connection_error(&error) => continue,
            Err(error) => {
                tracing::error!(error = %error, "accepting a connection failed");
                tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                continue;
            }
        };
        let app = app.clone();
        let service = service_fn(move |request: hyper::Request<Incoming>| {
            let request = request.map(|body| AxumBody::new(BoundedBody::new(body)));
            app.clone().oneshot(request)
        });
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HEAD_READ_TIMEOUT)
            .serve_connection(TokioIo::new(stream), service);
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(error = %error, "a connection ended with an error");
            }
        });
    }
}

/// An accept error about one connection, which the next accept does not repeat.
fn is_connection_error(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    [
        ErrorKind::ConnectionRefused,
        ErrorKind::ConnectionAborted,
        ErrorKind::ConnectionReset,
    ]
    .contains(&error.kind())
}

/// A request body that fails once `BODY_READ_TIMEOUT` has passed since the request's head was
/// read, so a client that sends a body slowly or not at all cannot hold a request open.
struct BoundedBody {
    inner: Incoming,
    deadline: Pin<Box<Sleep>>,
}

#[derive(Debug, thiserror::Error)]
enum BodyError {
    #[error("the request body did not arrive within {BODY_READ_TIMEOUT:?}")]
    TimedOut,
    #[error(transparent)]
    Hyper(#[from] hyper::Error),
}

impl BoundedBody {
    fn new(inner: Incoming) -> Self {
        Self {
            inner,
            deadline: Box::pin(tokio::time::sleep(BODY_READ_TIMEOUT)),
        }
    }
}

impl Body for BoundedBody {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BodyError>>> {
        if let Poll::Ready(frame) = Pin::new(&mut self.inner).poll_frame(cx) {
            return Poll::Ready(frame.map(|frame| frame.map_err(BodyError::from)));
        }
        match self.deadline.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Some(Err(BodyError::TimedOut))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Since when the reader has gone without the chain's lock, and when it alerts next.
struct LockWait {
    since: Instant,
    next_alert: Instant,
}

/// What the engine does with a chain reader that stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterReaderStop {
    /// The reader stays stopped until the engine is started again, and its alert stays raised:
    /// the operator says what the chain is before the engine reads it again. The API and message
    /// delivery go on.
    StayStopped,
    /// The reader starts again on a new connection after `READER_RESTART_PAUSE`, with the
    /// `reader_restarted` alert.
    Restart,
}

/// The choice for each way the reader stops. The match names every variant, so a new one does not
/// compile until someone decides it.
fn after_reader_stop(error: &ReaderError) -> AfterReaderStop {
    match error {
        ReaderError::FinalizedBlockReplaced { .. }
        | ReaderError::FinalizedPaymentReplaced { .. }
        | ReaderError::PaymentBlockReplaced { .. } => AfterReaderStop::StayStopped,
        ReaderError::DatabaseStepTimedOut { .. }
        | ReaderError::Closed { .. }
        | ReaderError::LockNotHeld { .. }
        | ReaderError::Database(_) => AfterReaderStop::Restart,
    }
}

/// Runs the chain reader for as long as the process runs: it takes the chain's lock when it is
/// free, and after a stop starts it again or leaves it stopped as `after_reader_stop` decides.
async fn read_chain(pool: WorkerPool, chain: ChainId, endpoints: Endpoints, alert_after: Duration) {
    let mut lock_wait: Option<LockWait> = None;
    loop {
        let reader = match ChainReader::start(&pool, chain, endpoints.clone()).await {
            Ok(reader) => reader,
            Err(StartError::AlreadyRunning { .. }) => {
                let now = Instant::now();
                let wait = lock_wait.get_or_insert(LockWait {
                    since: now,
                    next_alert: now + alert_after,
                });
                if now >= wait.next_alert {
                    tracing::error!(
                        alert = READER_LOCK_ALERT,
                        chain = chain.get(),
                        waited_seconds = now.duration_since(wait.since).as_secs(),
                        "another database session holds the chain's lock, so this process reads \
                         no block; if no other engine process runs, end that session"
                    );
                    wait.next_alert += alert_after;
                }
                tokio::time::sleep(LOCK_RETRY_INTERVAL).await;
                continue;
            }
            Err(
                error @ (StartError::ChainIdTooLarge { .. }
                | StartError::WrongChain { .. }
                | StartError::Provider { .. }
                | StartError::DatabaseStepTimedOut { .. }
                | StartError::Database(_)),
            ) => {
                restart_alert(chain, "the chain reader did not start", &error);
                tokio::time::sleep(READER_RESTART_PAUSE).await;
                continue;
            }
        };
        lock_wait = None;
        tracing::info!(
            chain = chain.get(),
            "the chain reader holds the chain's lock"
        );
        let error = reader.run().await;
        match after_reader_stop(&error) {
            AfterReaderStop::StayStopped => {
                tracing::error!(
                    chain = chain.get(),
                    error = %error,
                    "the chain reader stays stopped until the engine is started again"
                );
                return;
            }
            AfterReaderStop::Restart => {
                restart_alert(chain, "the chain reader stopped", &error);
                tokio::time::sleep(READER_RESTART_PAUSE).await;
            }
        }
    }
}

fn restart_alert(chain: ChainId, what: &str, error: &dyn std::fmt::Display) {
    tracing::error!(
        alert = READER_RESTARTED_ALERT,
        chain = chain.get(),
        error = %error,
        pause_seconds = READER_RESTART_PAUSE.as_secs(),
        "{what}; it starts again on a new connection after the pause"
    );
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use super::*;

    /// How long a test's signal waits: far longer than the test's delivery or reader task takes to
    /// end, so a stop for either comes first.
    const SIGNAL_AFTER: Duration = Duration::from_secs(5);

    /// How long a test waits for `first_stop` to return: twice `SIGNAL_AFTER`, so only a
    /// `first_stop` that never returns, as an engine that runs on after the stop, runs out of it.
    const STOP_LIMIT: Duration = SIGNAL_AFTER.saturating_mul(2);

    /// The stop `first_stop` chooses, which fails the test when it chooses none within
    /// `STOP_LIMIT`.
    async fn within_stop_limit(choice: impl Future<Output = Stop>) -> Stop {
        tokio::time::timeout(STOP_LIMIT, choice)
            .await
            .unwrap_or_else(|_| {
                panic!("the engine chose no stop within {STOP_LIMIT:?} and runs on")
            })
    }

    /// The stop `first_stop` chooses while the API server runs, a `SIGTERM` comes after
    /// `SIGNAL_AFTER`, and `delivery` and `reader` do what the test gives them.
    async fn stop_of(
        delivery: impl Future<Output: std::fmt::Debug>,
        mut reader: JoinHandle<()>,
    ) -> Stop {
        let signal = async {
            tokio::time::sleep(SIGNAL_AFTER).await;
            "SIGTERM"
        };
        within_stop_limit(first_stop(
            signal,
            pending::<Infallible>(),
            delivery,
            &mut reader,
        ))
        .await
    }

    fn reader_that_runs() -> JoinHandle<()> {
        tokio::spawn(pending())
    }

    /// A chain reader task that has failed already.
    async fn reader_that_failed() -> JoinHandle<()> {
        let reader = tokio::spawn(async { panic!("the chain reader task fails") });
        while !reader.is_finished() {
            tokio::task::yield_now().await;
        }
        reader
    }

    /// How many times a test runs `first_stop` with a failure and a signal ready at once. A
    /// `tokio::select!` that leaves the order to chance starts at one of its four branches, picked
    /// at random, and goes on in order from there. Ended delivery wins only from a start at
    /// delivery (1 in 4), and a failed reader task only from a start at delivery or at the reader
    /// (2 in 4), so a round passes with a chance of 1/8, and every round with (1/8)^64, about
    /// 1.6e-58.
    const SIMULTANEOUS_ROUNDS: usize = 64;

    #[tokio::test]
    async fn a_failure_that_comes_with_a_signal_stops_the_engine_with_failure() {
        for _ in 0..SIMULTANEOUS_ROUNDS {
            let mut reader = reader_that_runs();
            let stop = within_stop_limit(first_stop(
                ready("SIGTERM"),
                pending::<Infallible>(),
                ready(()),
                &mut reader,
            ))
            .await;
            reader.abort();
            assert!(matches!(stop, Stop::Failed(_)), "delivery ended: {stop:?}");
            assert_eq!(stop.exit_code(), ExitCode::FAILURE, "{stop:?}");

            let mut reader = reader_that_failed().await;
            let stop = within_stop_limit(first_stop(
                ready("SIGTERM"),
                pending::<Infallible>(),
                pending::<()>(),
                &mut reader,
            ))
            .await;
            assert!(
                matches!(stop, Stop::Failed(_)),
                "the reader task failed: {stop:?}"
            );
            assert_eq!(stop.exit_code(), ExitCode::FAILURE, "{stop:?}");
        }
    }

    #[tokio::test]
    async fn message_delivery_that_ends_stops_the_engine_with_failure() {
        let stop = stop_of(ready(()), reader_that_runs()).await;
        assert!(matches!(stop, Stop::Failed(_)), "{stop:?}");
        assert_eq!(stop.exit_code(), ExitCode::FAILURE, "{stop:?}");
    }

    #[tokio::test]
    async fn a_chain_reader_task_that_fails_stops_the_engine_with_failure() {
        let reader = tokio::spawn(async { panic!("the chain reader task fails") });
        let stop = stop_of(pending::<()>(), reader).await;
        assert!(matches!(stop, Stop::Failed(_)), "{stop:?}");
        assert_eq!(stop.exit_code(), ExitCode::FAILURE, "{stop:?}");
    }

    #[tokio::test]
    async fn a_chain_reader_that_returns_does_not_stop_the_engine() {
        let stop = stop_of(pending::<()>(), tokio::spawn(ready(()))).await;
        assert!(matches!(stop, Stop::Signal("SIGTERM")), "{stop:?}");
        assert_eq!(stop.exit_code(), ExitCode::SUCCESS, "{stop:?}");
    }

    /// The chain of these tests' reader errors.
    const CHAIN: u64 = 84532;

    #[test]
    fn a_replaced_finalized_block_leaves_the_reader_stopped() {
        let error = ReaderError::FinalizedBlockReplaced {
            chain: CHAIN,
            finalized: 1,
            tip: 2,
        };
        assert_eq!(after_reader_stop(&error), AfterReaderStop::StayStopped);
    }

    #[test]
    fn a_replaced_finalized_payment_leaves_the_reader_stopped() {
        let error = ReaderError::FinalizedPaymentReplaced {
            chain: CHAIN,
            orders: Vec::new(),
        };
        assert_eq!(after_reader_stop(&error), AfterReaderStop::StayStopped);
    }

    #[test]
    fn a_replaced_payment_block_leaves_the_reader_stopped() {
        let error = ReaderError::PaymentBlockReplaced {
            chain: CHAIN,
            number: 1,
            finalized: 2,
        };
        assert_eq!(after_reader_stop(&error), AfterReaderStop::StayStopped);
    }

    #[test]
    fn a_database_step_that_ran_out_of_time_restarts_the_reader() {
        let error = ReaderError::DatabaseStepTimedOut {
            chain: CHAIN,
            waited: "write",
        };
        assert_eq!(after_reader_stop(&error), AfterReaderStop::Restart);
    }

    #[test]
    fn a_closed_connection_restarts_the_reader() {
        let error = ReaderError::Closed { chain: CHAIN };
        assert_eq!(after_reader_stop(&error), AfterReaderStop::Restart);
    }

    #[test]
    fn a_write_on_a_session_without_the_chains_lock_restarts_the_reader() {
        let error = ReaderError::LockNotHeld { chain: CHAIN };
        assert_eq!(after_reader_stop(&error), AfterReaderStop::Restart);
    }

    #[test]
    fn a_database_error_restarts_the_reader() {
        let error = ReaderError::Database(sqlx::Error::PoolClosed);
        assert_eq!(after_reader_stop(&error), AfterReaderStop::Restart);
    }

    #[tokio::test]
    async fn a_signal_stops_the_engine_with_success() {
        for name in ["SIGTERM", "SIGINT"] {
            let mut reader = reader_that_runs();
            let stop = first_stop(
                ready(name),
                pending::<Infallible>(),
                pending::<()>(),
                &mut reader,
            )
            .await;
            assert!(
                matches!(stop, Stop::Signal(signal) if signal == name),
                "{stop:?}"
            );
            assert_eq!(stop.exit_code(), ExitCode::SUCCESS, "{stop:?}");
        }
    }
}
