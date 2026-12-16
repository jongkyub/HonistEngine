//! The one `tracing` subscriber: JSON lines on standard error. An alert is an event at error level
//! with an `alert` field, as the crates raise them.

use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::{Layer, fmt};

/// Targets whose debug and trace events and spans hold request URLs, which carry a provider's API
/// key, and request and answer bodies. They log at info level at most, whatever `LOG_LEVEL` says.
const URL_TARGETS: [&str; 2] = ["alloy_transport_http", "hyper_util"];

/// The most verbose level the targets in `URL_TARGETS` log at.
const URL_TARGETS_MAX_LEVEL: LevelFilter = LevelFilter::INFO;

/// The target of sqlx's events that print a part of a database URL, which carries a role's
/// password. Its URL parse (`sqlx_postgres::options::parse`) warns with the name and the value of
/// each parameter it does not know, and its `.pgpass` reader (`sqlx_postgres::options::pgpass`),
/// which runs for a URL with no password, warns with a line of the file, which holds a password.
/// A target matches every target that starts with it, so this one covers both, and it logs
/// nothing, whatever `LOG_LEVEL` says. So a URL parameter that sqlx does not know is ignored
/// without an event.
const DATABASE_URL_TARGET: &str = "sqlx_postgres::options";

/// Installs the subscriber for the whole process. It is installed directly, never through
/// `SubscriberInitExt::init`, which would also send the `log` crate's records here when another
/// crate of the build turns on `tracing-subscriber`'s `tracing-log` feature.
pub fn init(level: LevelFilter) {
    // `LevelFilter` orders more verbose levels above less verbose ones, so `min` caps.
    let capped = level.min(URL_TARGETS_MAX_LEVEL);
    let filter = URL_TARGETS
        .into_iter()
        .fold(Targets::new().with_default(level), |filter, target| {
            filter.with_target(target, capped)
        })
        .with_target(DATABASE_URL_TARGET, LevelFilter::OFF);
    let layer = fmt::layer()
        .json()
        .with_writer(std::io::stderr)
        .with_filter(filter);
    // Only `main` installs a subscriber, once, so this never fails.
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer));
}
