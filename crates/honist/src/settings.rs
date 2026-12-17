//! The deployment settings, read once from the environment into one typed value per command. A
//! missing or malformed setting is an error that names the variable and never its value, and no
//! `Debug` output here holds a secret, a URL, or a database URL.

use std::env;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use honist_api::link_page::DEFAULT_LINK_PAGE_LIFETIME;
use honist_api::payout_page::{MAX_PAGE_LIFETIME, MIN_PAGE_LIFETIME, PageLifetime};
use honist_api::{DEFAULT_PAY_CUTOFF, PageNode, ProjectId, PublicOrigin};
use honist_checkout::ChainId;
use honist_keys::{KeySource, Secret, WebhookKeySource};
use sqlx::postgres::PgConnectOptions;
use tracing::level_filters::LevelFilter;
use url::Url;

use crate::tokens::{KnownToken, known_token};

pub const LOG_LEVEL: &str = "LOG_LEVEL";
pub const CHAIN_ID: &str = "CHAIN_ID";
pub const RPC_URL_PRIMARY: &str = "RPC_URL_PRIMARY";
pub const RPC_URL_SECONDARY: &str = "RPC_URL_SECONDARY";
pub const PAGE_NODE_URL: &str = "PAGE_NODE_URL";
pub const DATABASE_URL_HTTP: &str = "DATABASE_URL_HTTP";
pub const DATABASE_URL_WORKER: &str = "DATABASE_URL_WORKER";
pub const DATABASE_URL_OWNER: &str = "DATABASE_URL_OWNER";
pub const LISTEN_ADDRESS: &str = "LISTEN_ADDRESS";
pub const PUBLIC_ORIGIN: &str = "PUBLIC_ORIGIN";
pub const ORDER_TTL: &str = "ORDER_TTL";
pub const LINK_PAGE_TTL: &str = "LINK_PAGE_TTL";
pub const PAY_CUTOFF_SECONDS: &str = "PAY_CUTOFF_SECONDS";
pub const READER_LOCK_ALERT_AFTER: &str = "READER_LOCK_ALERT_AFTER";
pub const SIGNING_KEY_KMS_KEY_ID: &str = "SIGNING_KEY_KMS_KEY_ID";
pub const SIGNING_KEY_FILE: &str = "SIGNING_KEY_FILE";
pub const SIGNING_KEY_PASSPHRASE: &str = "SIGNING_KEY_PASSPHRASE";
pub const SIGNING_KEY_PLAIN: &str = "SIGNING_KEY_PLAIN";
pub const WEBHOOK_KEY_KMS_KEY_ID: &str = "WEBHOOK_KEY_KMS_KEY_ID";
pub const WEBHOOK_KEY_KMS_CIPHERTEXT: &str = "WEBHOOK_KEY_KMS_CIPHERTEXT";
pub const WEBHOOK_KEY_FILE: &str = "WEBHOOK_KEY_FILE";
pub const WEBHOOK_KEY_PASSPHRASE: &str = "WEBHOOK_KEY_PASSPHRASE";
pub const WEBHOOK_KEY_PLAIN: &str = "WEBHOOK_KEY_PLAIN";
pub const WALLETCONNECT_FILE: &str = "WALLETCONNECT_FILE";
pub const WALLETCONNECT_PROJECT_ID: &str = "WALLETCONNECT_PROJECT_ID";

/// The log level when `LOG_LEVEL` is not set.
pub const DEFAULT_LOG_LEVEL: LevelFilter = LevelFilter::INFO;
/// The order lifetime when `ORDER_TTL` is not set: 15 minutes (`docs/requirements.md`, item 4).
pub const DEFAULT_ORDER_TTL: Duration = Duration::from_secs(15 * 60);
/// How long the chain reader may go without the chain's lock before the engine alerts, when
/// `READER_LOCK_ALERT_AFTER` is not set. A deploy hands the lock from the old process to the new
/// one within seconds, so a minute without it means a session that holds it and reads nothing.
pub const DEFAULT_READER_LOCK_ALERT_AFTER: Duration = Duration::from_secs(60);
/// The path, under `PUBLIC_ORIGIN`, of the checkout page's base address. The page is served at
/// `{PUBLIC_ORIGIN}/checkout/{app_id}/{order_id}`, and an order's `checkout_url` names that page.
/// The engine serves the checkout page, the payout pages, and the link pages from its one
/// listener, and the checkout page's script calls the engine's routes at the page's own origin, so
/// the base address is the public origin with this path, never a setting of its own. A path of
/// the operator's choice could also name one of the API's own routes, which the router refuses.
pub const CHECKOUT_PAGE_PATH: &str = "/checkout";

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum SettingError {
    #[error("setting {0} is missing")]
    Missing(&'static str),
    #[error("setting {variable} is not {expected}")]
    Malformed {
        variable: &'static str,
        expected: &'static str,
    },
    #[error("setting {variable} is not a whole number of seconds from {from} to {to}")]
    OutOfRange {
        variable: &'static str,
        from: u64,
        to: u64,
    },
    #[error("setting {variable} must be shorter than {than}")]
    NotShorter {
        variable: &'static str,
        than: &'static str,
    },
    #[error("set exactly one of {0}")]
    NotOneOf(&'static str),
    #[error("setting {variable} is set, and only {only_with} uses it")]
    Unused {
        variable: &'static str,
        only_with: &'static str,
    },
    #[error("set both {0} and {1}, or neither")]
    BothOrNeither(&'static str, &'static str),
}

/// A setting whose text a log line or a `Debug` output must not show: a URL, a database URL, or
/// an address. `Debug` shows none of it.
#[derive(Clone)]
pub struct Hidden<T>(pub T);

impl<T> fmt::Debug for Hidden<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Hidden(..)")
    }
}

/// The chain the engine runs on and the two providers it reads it through.
#[derive(Debug)]
pub struct ChainSettings {
    pub chain: ChainId,
    /// The token the engine's code fixes for `chain`.
    pub token: KnownToken,
    pub primary: Hidden<Url>,
    pub secondary: Hidden<Url>,
}

/// Where the signing key lives, as `honist_keys::KeySource` takes it.
#[derive(Debug)]
pub enum SigningKey {
    AwsKms { key_id: String },
    KeyFile { path: PathBuf, passphrase: Secret },
    PlainKey(Secret),
}

impl SigningKey {
    pub async fn source(self) -> KeySource {
        match self {
            Self::AwsKms { key_id } => KeySource::aws_kms(key_id).await,
            Self::KeyFile { path, passphrase } => KeySource::KeyFile { path, passphrase },
            Self::PlainKey(key) => KeySource::PlainKey(key),
        }
    }
}

/// Where the key that opens the apps' webhook secrets lives, as
/// `honist_keys::WebhookKeySource` takes it.
#[derive(Debug)]
pub enum WebhookKey {
    AwsKms {
        key_id: String,
        encrypted_key: Vec<u8>,
    },
    KeyFile {
        path: PathBuf,
        passphrase: Secret,
    },
    PlainKey(Secret),
}

impl WebhookKey {
    pub async fn source(self) -> WebhookKeySource {
        match self {
            Self::AwsKms {
                key_id,
                encrypted_key,
            } => WebhookKeySource::aws_kms(key_id, encrypted_key).await,
            Self::KeyFile { path, passphrase } => WebhookKeySource::KeyFile { path, passphrase },
            Self::PlainKey(key) => WebhookKeySource::PlainKey(key),
        }
    }
}

/// The settings of `honist run`: one for every value the API's state takes, and the engine's own.
#[derive(Debug)]
pub struct RunSettings {
    pub chain: ChainSettings,
    /// The node the checkout page reads the chain through from the user's browser.
    pub page_node: Hidden<PageNode>,
    pub http_database: Hidden<PgConnectOptions>,
    pub worker_database: Hidden<PgConnectOptions>,
    pub listen: SocketAddr,
    /// Where the payout pages, the link pages, and, under `CHECKOUT_PAGE_PATH`, the checkout page
    /// are served.
    pub public_origin: Hidden<PublicOrigin>,
    pub signing_key: SigningKey,
    pub webhook_key: WebhookKey,
    pub order_ttl: Duration,
    pub link_page_lifetime: PageLifetime,
    pub pay_cutoff: Duration,
    pub reader_lock_alert_after: Duration,
    /// WalletConnect on the checkout page and the link page, when the operator set both of its
    /// settings.
    pub walletconnect: Option<WalletConnectSettings>,
}

/// `WALLETCONNECT_FILE` and `WALLETCONNECT_PROJECT_ID`: the path of WalletConnect's file, which the
/// start reads once and checks (`checks::walletconnect_file`), and the operator's project ID.
#[derive(Debug)]
pub struct WalletConnectSettings {
    pub file: PathBuf,
    pub project_id: ProjectId,
}

impl RunSettings {
    pub fn read() -> Result<Self, SettingError> {
        let order_ttl = seconds(ORDER_TTL, DEFAULT_ORDER_TTL)?;
        Ok(Self {
            chain: ChainSettings::read()?,
            page_node: page_node()?,
            http_database: database_url(DATABASE_URL_HTTP)?,
            worker_database: database_url(DATABASE_URL_WORKER)?,
            listen: parsed(LISTEN_ADDRESS, "a socket address such as 127.0.0.1:8080")?,
            public_origin: public_origin()?,
            signing_key: signing_key()?,
            webhook_key: webhook_key()?,
            order_ttl,
            link_page_lifetime: link_page_lifetime()?,
            pay_cutoff: pay_cutoff(order_ttl)?,
            reader_lock_alert_after: seconds(
                READER_LOCK_ALERT_AFTER,
                DEFAULT_READER_LOCK_ALERT_AFTER,
            )?,
            walletconnect: walletconnect()?,
        })
    }
}

/// The checkout page's base address under `origin`: `{origin}/checkout`.
pub fn checkout_page_base(origin: &PublicOrigin) -> String {
    origin.join(CHECKOUT_PAGE_PATH)
}

/// The settings of `honist contract add`.
#[derive(Debug)]
pub struct ContractSettings {
    pub chain: ChainSettings,
    pub worker_database: Hidden<PgConnectOptions>,
    pub signing_key: SigningKey,
}

impl ContractSettings {
    pub fn read() -> Result<Self, SettingError> {
        Ok(Self {
            chain: ChainSettings::read()?,
            worker_database: database_url(DATABASE_URL_WORKER)?,
            signing_key: signing_key()?,
        })
    }
}

/// The settings of `honist app register`: the worker role's database, where the page is stored;
/// the public origin, which the page's address names; and the webhook secret key with the chain it
/// opens for, which seals the new app's webhook secret.
#[derive(Debug)]
pub struct RegisterSettings {
    pub chain: ChainId,
    pub worker_database: Hidden<PgConnectOptions>,
    pub public_origin: Hidden<PublicOrigin>,
    pub webhook_key: WebhookKey,
}

impl RegisterSettings {
    pub fn read() -> Result<Self, SettingError> {
        Ok(Self {
            chain: chain_id()?.0,
            worker_database: database_url(DATABASE_URL_WORKER)?,
            public_origin: public_origin()?,
            webhook_key: webhook_key()?,
        })
    }
}

/// The settings of `honist app payout-change`: the worker role's database and the public origin.
#[derive(Debug)]
pub struct PayoutChangeSettings {
    pub worker_database: Hidden<PgConnectOptions>,
    pub public_origin: Hidden<PublicOrigin>,
}

impl PayoutChangeSettings {
    pub fn read() -> Result<Self, SettingError> {
        Ok(Self {
            worker_database: database_url(DATABASE_URL_WORKER)?,
            public_origin: public_origin()?,
        })
    }
}

/// The settings of `honist migrate`, the only command that takes the owner role's URL.
#[derive(Debug)]
pub struct MigrateSettings {
    pub owner_database: Hidden<PgConnectOptions>,
}

impl MigrateSettings {
    pub fn read() -> Result<Self, SettingError> {
        Ok(Self {
            owner_database: database_url(DATABASE_URL_OWNER)?,
        })
    }
}

impl ChainSettings {
    fn read() -> Result<Self, SettingError> {
        let (chain, token) = chain_id()?;
        Ok(Self {
            chain,
            token,
            primary: Hidden(parsed(RPC_URL_PRIMARY, "a URL")?),
            secondary: Hidden(parsed(RPC_URL_SECONDARY, "a URL")?),
        })
    }
}

/// `CHAIN_ID`, a chain whose token the engine's code fixes, and that token.
fn chain_id() -> Result<(ChainId, KnownToken), SettingError> {
    let chain = ChainId::new(parsed(CHAIN_ID, "a chain id")?);
    let token = known_token(chain).ok_or(SettingError::Malformed {
        variable: CHAIN_ID,
        expected: "a chain whose token the engine's code fixes",
    })?;
    Ok((chain, token))
}

/// `PUBLIC_ORIGIN`: a scheme, a host, and a port, `https://`, or `http://` to a loopback host.
fn public_origin() -> Result<Hidden<PublicOrigin>, SettingError> {
    PublicOrigin::parse(&required(PUBLIC_ORIGIN)?)
        .map(Hidden)
        .map_err(|_| SettingError::Malformed {
            variable: PUBLIC_ORIGIN,
            expected: "an origin such as https://pay.example.com: https://, or http:// to a \
                       loopback host, with no path, query, user name, password, or fragment",
        })
}

/// `PAGE_NODE_URL`, which every visitor's browser reads: `https://`, or `http://` to a loopback
/// host, with no user name, password, query, or fragment, any of which can carry a key.
fn page_node() -> Result<Hidden<PageNode>, SettingError> {
    let malformed = SettingError::Malformed {
        variable: PAGE_NODE_URL,
        expected: "an https:// URL, or http:// to a loopback host, with no user name, password, \
                   query, or fragment",
    };
    let text = required(PAGE_NODE_URL)?;
    let url = Url::parse(&text).map_err(|_| malformed.clone())?;
    if url.query().is_some() {
        return Err(malformed);
    }
    PageNode::parse(&text).map(Hidden).map_err(|_| malformed)
}

/// `WALLETCONNECT_FILE` and `WALLETCONNECT_PROJECT_ID`, both or neither: WalletConnect is off
/// unless the operator set both.
fn walletconnect() -> Result<Option<WalletConnectSettings>, SettingError> {
    match (
        optional(WALLETCONNECT_FILE)?,
        optional(WALLETCONNECT_PROJECT_ID)?,
    ) {
        (None, None) => Ok(None),
        (Some(file), Some(project_id)) => Ok(Some(WalletConnectSettings {
            file: PathBuf::from(file),
            project_id: ProjectId::parse(&project_id).ok_or(SettingError::Malformed {
                variable: WALLETCONNECT_PROJECT_ID,
                expected: "32 hex digits",
            })?,
        })),
        _ => Err(SettingError::BothOrNeither(
            WALLETCONNECT_FILE,
            WALLETCONNECT_PROJECT_ID,
        )),
    }
}

/// `LINK_PAGE_TTL`, in whole seconds within the bounds of `PageLifetime`.
fn link_page_lifetime() -> Result<PageLifetime, SettingError> {
    let lifetime = whole_seconds(LINK_PAGE_TTL)?.unwrap_or(DEFAULT_LINK_PAGE_LIFETIME);
    PageLifetime::new(lifetime).ok_or(SettingError::OutOfRange {
        variable: LINK_PAGE_TTL,
        from: MIN_PAGE_LIFETIME.as_secs(),
        to: MAX_PAGE_LIFETIME.as_secs(),
    })
}

/// `PAY_CUTOFF_SECONDS`, in whole seconds, zero included, and shorter than `order_ttl`: with a
/// cutoff as long as an order's lifetime the checkout page would offer no order for payment.
fn pay_cutoff(order_ttl: Duration) -> Result<Duration, SettingError> {
    let cutoff = whole_seconds(PAY_CUTOFF_SECONDS)?.unwrap_or(DEFAULT_PAY_CUTOFF);
    if cutoff >= order_ttl {
        return Err(SettingError::NotShorter {
            variable: PAY_CUTOFF_SECONDS,
            than: ORDER_TTL,
        });
    }
    Ok(cutoff)
}

/// `LOG_LEVEL`: `error`, `warn`, `info`, `debug`, or `trace`.
pub fn log_level() -> Result<LevelFilter, SettingError> {
    let Some(text) = optional(LOG_LEVEL)? else {
        return Ok(DEFAULT_LOG_LEVEL);
    };
    [
        ("error", LevelFilter::ERROR),
        ("warn", LevelFilter::WARN),
        ("info", LevelFilter::INFO),
        ("debug", LevelFilter::DEBUG),
        ("trace", LevelFilter::TRACE),
    ]
    .into_iter()
    .find_map(|(name, level)| (name == text).then_some(level))
    .ok_or(SettingError::Malformed {
        variable: LOG_LEVEL,
        expected: "one of error, warn, info, debug, trace",
    })
}

/// The variable's text, or `None` when it is unset or empty.
fn optional(variable: &'static str) -> Result<Option<String>, SettingError> {
    match env::var_os(variable) {
        None => Ok(None),
        Some(value) if value.is_empty() => Ok(None),
        Some(value) => value
            .into_string()
            .map(Some)
            .map_err(|_| SettingError::Malformed {
                variable,
                expected: "UTF-8 text",
            }),
    }
}

fn required(variable: &'static str) -> Result<String, SettingError> {
    optional(variable)?.ok_or(SettingError::Missing(variable))
}

/// The parse error is dropped, because its text can quote the value.
fn parsed<T: FromStr>(variable: &'static str, expected: &'static str) -> Result<T, SettingError> {
    required(variable)?
        .parse()
        .map_err(|_| SettingError::Malformed { variable, expected })
}

fn database_url(variable: &'static str) -> Result<Hidden<PgConnectOptions>, SettingError> {
    parsed(variable, "a postgres:// URL").map(Hidden)
}

/// A whole number of seconds, zero included, or `None` when the variable is not set.
fn whole_seconds(variable: &'static str) -> Result<Option<Duration>, SettingError> {
    optional(variable)?
        .map(|text| {
            text.parse::<u64>()
                .map(Duration::from_secs)
                .map_err(|_| SettingError::Malformed {
                    variable,
                    expected: "a whole number of seconds",
                })
        })
        .transpose()
}

/// A whole number of seconds above zero, or `default` when the variable is not set.
fn seconds(variable: &'static str, default: Duration) -> Result<Duration, SettingError> {
    match whole_seconds(variable)? {
        None => Ok(default),
        Some(Duration::ZERO) => Err(SettingError::Malformed {
            variable,
            expected: "a whole number of seconds above zero",
        }),
        Some(seconds) => Ok(seconds),
    }
}

fn secret(variable: &'static str) -> Result<Option<Secret>, SettingError> {
    Ok(optional(variable)?.map(Secret::new))
}

/// A key file's passphrase: required with the file and refused without it.
fn passphrase(
    file: Option<&PathBuf>,
    file_variable: &'static str,
    variable: &'static str,
) -> Result<Option<Secret>, SettingError> {
    match (file, secret(variable)?) {
        (Some(_), None) => Err(SettingError::Missing(variable)),
        (None, Some(_)) => Err(SettingError::Unused {
            variable,
            only_with: file_variable,
        }),
        (Some(_), Some(passphrase)) => Ok(Some(passphrase)),
        (None, None) => Ok(None),
    }
}

const SIGNING_KEY_SOURCES: &str = "SIGNING_KEY_KMS_KEY_ID, SIGNING_KEY_FILE, SIGNING_KEY_PLAIN";

fn signing_key() -> Result<SigningKey, SettingError> {
    let kms = optional(SIGNING_KEY_KMS_KEY_ID)?;
    let file = optional(SIGNING_KEY_FILE)?.map(PathBuf::from);
    let passphrase = passphrase(file.as_ref(), SIGNING_KEY_FILE, SIGNING_KEY_PASSPHRASE)?;
    let plain = secret(SIGNING_KEY_PLAIN)?;
    match (kms, file.zip(passphrase), plain) {
        (Some(key_id), None, None) => Ok(SigningKey::AwsKms { key_id }),
        (None, Some((path, passphrase)), None) => Ok(SigningKey::KeyFile { path, passphrase }),
        (None, None, Some(key)) => Ok(SigningKey::PlainKey(key)),
        _ => Err(SettingError::NotOneOf(SIGNING_KEY_SOURCES)),
    }
}

const WEBHOOK_KEY_SOURCES: &str = "WEBHOOK_KEY_KMS_KEY_ID, WEBHOOK_KEY_FILE, WEBHOOK_KEY_PLAIN";

fn webhook_key() -> Result<WebhookKey, SettingError> {
    let kms = optional(WEBHOOK_KEY_KMS_KEY_ID)?;
    let ciphertext = match (kms.is_some(), optional(WEBHOOK_KEY_KMS_CIPHERTEXT)?) {
        (true, None) => return Err(SettingError::Missing(WEBHOOK_KEY_KMS_CIPHERTEXT)),
        (false, Some(_)) => {
            return Err(SettingError::Unused {
                variable: WEBHOOK_KEY_KMS_CIPHERTEXT,
                only_with: WEBHOOK_KEY_KMS_KEY_ID,
            });
        }
        (_, text) => text
            .map(|text| {
                STANDARD.decode(text).map_err(|_| SettingError::Malformed {
                    variable: WEBHOOK_KEY_KMS_CIPHERTEXT,
                    expected: "base64, as GenerateDataKey returns CiphertextBlob",
                })
            })
            .transpose()?,
    };
    let file = optional(WEBHOOK_KEY_FILE)?.map(PathBuf::from);
    let passphrase = passphrase(file.as_ref(), WEBHOOK_KEY_FILE, WEBHOOK_KEY_PASSPHRASE)?;
    let plain = secret(WEBHOOK_KEY_PLAIN)?;
    match (kms.zip(ciphertext), file.zip(passphrase), plain) {
        (Some((key_id, encrypted_key)), None, None) => Ok(WebhookKey::AwsKms {
            key_id,
            encrypted_key,
        }),
        (None, Some((path, passphrase)), None) => Ok(WebhookKey::KeyFile { path, passphrase }),
        (None, None, Some(key)) => Ok(WebhookKey::PlainKey(key)),
        _ => Err(SettingError::NotOneOf(WEBHOOK_KEY_SOURCES)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKER: &str = "mkdebugmarker";

    fn url(text: &str) -> Hidden<Url> {
        Hidden(text.replace("{m}", MARKER).parse().expect("url"))
    }

    fn database() -> Hidden<PgConnectOptions> {
        Hidden(
            format!("postgres://role:{MARKER}@{MARKER}.localhost/{MARKER}")
                .parse()
                .expect("database url"),
        )
    }

    #[test]
    fn debug_shows_no_url_and_no_secret() {
        let settings = RunSettings {
            chain: ChainSettings {
                chain: ChainId::new(84532),
                token: crate::tokens::KNOWN_TOKENS[0],
                primary: url("https://{m}.example/{m}?key={m}"),
                secondary: url("https://other.example/v2/{m}"),
            },
            page_node: Hidden(
                PageNode::parse(&format!("https://{MARKER}.example/{MARKER}")).expect("node"),
            ),
            http_database: database(),
            worker_database: database(),
            listen: "127.0.0.1:0".parse().expect("address"),
            public_origin: Hidden(
                PublicOrigin::parse(&format!("https://{MARKER}.example")).expect("origin"),
            ),
            signing_key: SigningKey::KeyFile {
                path: PathBuf::from("key.json"),
                passphrase: Secret::new(MARKER.to_owned()),
            },
            webhook_key: WebhookKey::PlainKey(Secret::new(MARKER.to_owned())),
            order_ttl: DEFAULT_ORDER_TTL,
            link_page_lifetime: PageLifetime::new(DEFAULT_LINK_PAGE_LIFETIME).expect("lifetime"),
            pay_cutoff: DEFAULT_PAY_CUTOFF,
            reader_lock_alert_after: DEFAULT_READER_LOCK_ALERT_AFTER,
            walletconnect: None,
        };
        let debug = format!("{settings:?}");
        assert!(!debug.contains(MARKER), "{debug}");
    }
}
