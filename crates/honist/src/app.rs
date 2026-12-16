//! `honist app register` and `honist app payout-change`: the operator opens a payout page
//! (`docs/requirements.md`, decision 13). Each command runs the start checks its page depends on,
//! stores the page, and prints one JSON object on standard output, once. The page address carries
//! the page's token, and a registration's API key and webhook secret are shown nowhere else, so
//! no log line and nothing on standard error holds any of them.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use honist_api::payout_page::{
    DEFAULT_PAGE_LIFETIME, MAX_PAGE_LIFETIME, MIN_PAGE_LIFETIME, PageLifetime, start_payout_change,
    start_registration,
};
use honist_db::{AppId, WORKER_ROLE, WorkerPool};
use honist_keys::open_webhook_secret_key;
use sqlx::PgPool;
use uuid::Uuid;

use crate::checks::{self, Check, Refusal};
use crate::settings::{Hidden, PayoutChangeSettings, RegisterSettings};

/// The worker connections each command uses: one at a time.
const POOL_SIZE: u32 = 1;

pub const NAME: &str = "--name";
pub const WEBHOOK_URL: &str = "--webhook-url";
pub const APP_ID: &str = "--app-id";
pub const PAGE_LIFETIME: &str = "--page-lifetime";

/// The flags of `honist app register` and of `honist app payout-change`.
const REGISTER_FLAGS: [&str; 3] = [NAME, WEBHOOK_URL, PAGE_LIFETIME];
const PAYOUT_CHANGE_FLAGS: [&str; 2] = [APP_ID, PAGE_LIFETIME];

/// The fields of the printed object.
pub const APP_ID_FIELD: &str = "app_id";
pub const PAGE_ADDRESS_FIELD: &str = "page_address";
pub const API_KEY_FIELD: &str = "api_key";
pub const WEBHOOK_SECRET_FIELD: &str = "webhook_secret";

/// Why the command line is not one the command takes. No variant holds an argument's text, which
/// can carry a secret such as a token in a webhook URL.
#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error("{0} is missing")]
    Missing(&'static str),
    #[error("{flag} is not {expected}")]
    Malformed {
        flag: &'static str,
        expected: &'static str,
    },
    #[error("{PAGE_LIFETIME} is not a whole number of seconds from {from} to {to}")]
    Lifetime { from: u64, to: u64 },
    #[error("{0} takes its value as the next argument, not after =")]
    Joined(&'static str),
    #[error("argument {0} after the command's name is not a flag of the command")]
    Unknown(usize),
}

/// `honist app register --name N --webhook-url U [--page-lifetime S]`.
#[derive(Debug)]
pub struct Register {
    pub name: String,
    pub webhook_url: String,
    /// Within the bounds of `PageLifetime`.
    pub page_lifetime: Duration,
}

/// `honist app payout-change --app-id A [--page-lifetime S]`.
#[derive(Debug)]
pub struct PayoutChange {
    pub app: AppId,
    /// Within the bounds of `PageLifetime`.
    pub page_lifetime: Duration,
}

impl Register {
    pub fn parse(args: &[&str]) -> Result<Self, UsageError> {
        let mut name = None;
        let mut webhook_url = None;
        let mut page_lifetime = None;
        let mut args = args.iter().copied().enumerate();
        while let Some((index, flag)) = args.next() {
            let value = args.next().map(|(_, value)| value);
            match flag {
                NAME => name = Some(value.ok_or(UsageError::Missing(NAME))?.to_owned()),
                WEBHOOK_URL => {
                    webhook_url = Some(value.ok_or(UsageError::Missing(WEBHOOK_URL))?.to_owned());
                }
                PAGE_LIFETIME => page_lifetime = Some(lifetime(value)?),
                other => return Err(not_a_flag(index, other, &REGISTER_FLAGS)),
            }
        }
        Ok(Self {
            name: name.ok_or(UsageError::Missing(NAME))?,
            webhook_url: webhook_url.ok_or(UsageError::Missing(WEBHOOK_URL))?,
            page_lifetime: page_lifetime.unwrap_or(DEFAULT_PAGE_LIFETIME),
        })
    }
}

impl PayoutChange {
    pub fn parse(args: &[&str]) -> Result<Self, UsageError> {
        let mut app = None;
        let mut page_lifetime = None;
        let mut args = args.iter().copied().enumerate();
        while let Some((index, flag)) = args.next() {
            let value = args.next().map(|(_, value)| value);
            match flag {
                APP_ID => {
                    let id: Uuid = value_of(APP_ID, value, "an app id")?;
                    app = Some(AppId::from_uuid(id));
                }
                PAGE_LIFETIME => page_lifetime = Some(lifetime(value)?),
                other => return Err(not_a_flag(index, other, &PAYOUT_CHANGE_FLAGS)),
            }
        }
        Ok(Self {
            app: app.ok_or(UsageError::Missing(APP_ID))?,
            page_lifetime: page_lifetime.unwrap_or(DEFAULT_PAGE_LIFETIME),
        })
    }
}

/// The error of `argument`, the command's argument at `index` from 0, which is none of `flags`:
/// the flag it names with a value joined by `=`, or else its position from 1.
fn not_a_flag(index: usize, argument: &str, flags: &[&'static str]) -> UsageError {
    crate::joined_flag(argument, flags).map_or(UsageError::Unknown(index + 1), UsageError::Joined)
}

fn value_of<T: FromStr>(
    flag: &'static str,
    value: Option<&str>,
    expected: &'static str,
) -> Result<T, UsageError> {
    value
        .ok_or(UsageError::Missing(flag))?
        .parse()
        .map_err(|_| UsageError::Malformed { flag, expected })
}

/// `--page-lifetime`, in whole seconds within the bounds of `PageLifetime`.
fn lifetime(value: Option<&str>) -> Result<Duration, UsageError> {
    let seconds: u64 = value_of(PAGE_LIFETIME, value, "a whole number of seconds")?;
    let lifetime = Duration::from_secs(seconds);
    PageLifetime::new(lifetime)
        .map(|_| lifetime)
        .ok_or(UsageError::Lifetime {
            from: MIN_PAGE_LIFETIME.as_secs(),
            to: MAX_PAGE_LIFETIME.as_secs(),
        })
}

pub async fn register(command: Register) -> ExitCode {
    finish(checked_register(command).await)
}

pub async fn payout_change(command: PayoutChange) -> ExitCode {
    finish(checked_payout_change(command).await)
}

fn finish(done: Result<(), Refusal>) -> ExitCode {
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(refusal) => {
            refusal.log("no payout page was opened");
            ExitCode::FAILURE
        }
    }
}

async fn checked_register(command: Register) -> Result<(), Refusal> {
    let settings =
        RegisterSettings::read().map_err(|error| Refusal::new(Check::Settings, error))?;
    let (worker, pool) = worker(&settings.worker_database).await?;
    checks::schema(&worker).await?;
    let secret_key = open_webhook_secret_key(settings.webhook_key.source().await, settings.chain)
        .await
        .map_err(|error| Refusal::new(Check::WebhookKey, error))?;
    // Before the page is stored, so the new app's secret is sealed under the key of the secrets
    // already stored.
    checks::webhook_secrets(&worker, &secret_key).await?;
    let Hidden(origin) = &settings.public_origin;
    let registration = start_registration(
        &pool,
        origin,
        command.page_lifetime,
        &secret_key,
        &command.name,
        &command.webhook_url,
    )
    .await
    .map_err(|error| Refusal::new(Check::PayoutPage, error))?;
    let app_id = registration.app_id.as_uuid().to_string();
    let webhook_secret = registration.webhook_secret.reveal();
    print(&BTreeMap::from([
        (APP_ID_FIELD, app_id.as_str()),
        (PAGE_ADDRESS_FIELD, registration.page.expose()),
        (API_KEY_FIELD, registration.api_key.expose()),
        (WEBHOOK_SECRET_FIELD, webhook_secret.as_str()),
    ]))
}

async fn checked_payout_change(command: PayoutChange) -> Result<(), Refusal> {
    let settings =
        PayoutChangeSettings::read().map_err(|error| Refusal::new(Check::Settings, error))?;
    let (worker, pool) = worker(&settings.worker_database).await?;
    checks::schema(&worker).await?;
    let Hidden(origin) = &settings.public_origin;
    let page = start_payout_change(&pool, origin, command.page_lifetime, command.app)
        .await
        .map_err(|error| Refusal::new(Check::PayoutPage, error))?;
    let app_id = command.app.as_uuid().to_string();
    print(&BTreeMap::from([
        (APP_ID_FIELD, app_id.as_str()),
        (PAGE_ADDRESS_FIELD, page.expose()),
    ]))
}

/// The worker role's connection, checked as `honist run` checks it.
async fn worker(
    database: &Hidden<sqlx::postgres::PgConnectOptions>,
) -> Result<(PgPool, WorkerPool), Refusal> {
    let worker = checks::connect(WORKER_ROLE, database, POOL_SIZE).await?;
    checks::database_role(&worker, WORKER_ROLE).await?;
    let pool = WorkerPool::new(worker.clone())
        .await
        .map_err(crate::run::pool_refusal)?;
    Ok((worker, pool))
}

/// Writes `fields` as one JSON object and a line end on standard output.
fn print(fields: &BTreeMap<&str, &str>) -> Result<(), Refusal> {
    let refused = |reason: &str| Refusal::new(Check::PayoutPage, reason.to_owned());
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, fields)
        .map_err(|_| refused("the page was stored, and standard output took no answer"))?;
    out.write_all(b"\n")
        .and_then(|()| out.flush())
        .map_err(|_| refused("the page was stored, and standard output took no answer"))
}
