//! `honist app register` and `honist app payout-change`: the operator opens a payout page
//! (`docs/requirements.md`, item 1 and decision 12). Each command runs the start checks its page
//! depends on, stores the page, and prints one JSON object on standard output, once. The page
//! address carries the page's token, and a registration's API key and webhook secret are shown
//! nowhere else, so no log line and nothing on standard error holds any of them.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use honist_api::payout_page::{
    DEFAULT_PAGE_LIFETIME, MAX_PAGE_LIFETIME, MIN_PAGE_LIFETIME, PageLifetime, start_payout_change,
    start_registration,
};
use honist_db::AppId;
use honist_keys::open_webhook_secret_key;
use uuid::Uuid;

use crate::checks::{self, Check, PoolNotes, Refusal};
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
    let mut notes = PoolNotes::default();
    let done = checked_register(command, &mut notes).await;
    finish(done, &notes)
}

pub async fn payout_change(command: PayoutChange) -> ExitCode {
    let mut notes = PoolNotes::default();
    let done = checked_payout_change(command, &mut notes).await;
    finish(done, &notes)
}

/// Why an app command failed.
enum Failed {
    /// A check or the store refused before the page was stored: no page was opened.
    Refused(Refusal),
    /// The page was stored, and standard output took none of the printed object.
    Unprinted(Refusal),
}

impl From<Refusal> for Failed {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

fn finish(done: Result<(), Failed>, notes: &PoolNotes) -> ExitCode {
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failed::Refused(refusal)) => {
            notes.explain(refusal).log("no payout page was opened");
            ExitCode::FAILURE
        }
        Err(Failed::Unprinted(refusal)) => {
            refusal.log("the payout page was stored, and its address was lost");
            ExitCode::FAILURE
        }
    }
}

/// The reason of a registration whose printed object standard output did not take.
const REGISTER_UNPRINTED: &str = "the registration page was stored, and standard output took no \
                                  answer, so the page's address, the API key, and the webhook \
                                  secret are lost; the page expires unused; run the command again";
/// The reason of a payout change whose printed object standard output did not take.
const PAYOUT_CHANGE_UNPRINTED: &str = "the payout-change page was stored, and standard output \
                                       took no answer, so the page's address is lost; the app's \
                                       older payout-change pages are closed; run the command again";

/// The device that drops every write. Rust's runtime puts it in place of a closed standard output
/// before `main`, so a write there succeeds and its text is gone.
const NULL_DEVICE: &str = "/dev/null";
/// The reason of a registration refused because standard output is the null device.
const REGISTER_TO_NULL: &str = "standard output is the null device, so the page's address, the API \
                                key, and the webhook secret would be lost; no page was stored; run \
                                the command with standard output to a terminal, a file, or a pipe";
/// The reason of a payout change refused because standard output is the null device.
const PAYOUT_CHANGE_TO_NULL: &str = "standard output is the null device, so the page's address \
                                     would be lost; no page was stored; run the command with \
                                     standard output to a terminal, a file, or a pipe";

/// Refuses with `lost` when standard output is the null device, closed or redirected there, before
/// the command stores anything. A standard output whose kind cannot be read passes, and a write
/// that fails after the page is stored still ends in `Failed::Unprinted`.
fn output_kept(lost: &str) -> Result<(), Refusal> {
    let out = io::stdout()
        .as_fd()
        .try_clone_to_owned()
        .map(File::from)
        .and_then(|out| out.metadata());
    match (out, fs::metadata(NULL_DEVICE)) {
        (Ok(out), Ok(null)) if out.file_type().is_char_device() && out.rdev() == null.rdev() => {
            Err(Refusal::new(Check::Output, lost))
        }
        _ => Ok(()),
    }
}

async fn checked_register(command: Register, notes: &mut PoolNotes) -> Result<(), Failed> {
    output_kept(REGISTER_TO_NULL)?;
    let settings =
        RegisterSettings::read().map_err(|error| Refusal::new(Check::Settings, error))?;
    let (worker, pool) =
        checks::command_worker(&settings.worker_database, POOL_SIZE, notes).await?;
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
    print(
        &BTreeMap::from([
            (APP_ID_FIELD, app_id.as_str()),
            (PAGE_ADDRESS_FIELD, registration.page.expose()),
            (API_KEY_FIELD, registration.api_key.expose()),
            (WEBHOOK_SECRET_FIELD, webhook_secret.as_str()),
        ]),
        REGISTER_UNPRINTED,
    )
}

async fn checked_payout_change(command: PayoutChange, notes: &mut PoolNotes) -> Result<(), Failed> {
    output_kept(PAYOUT_CHANGE_TO_NULL)?;
    let settings =
        PayoutChangeSettings::read().map_err(|error| Refusal::new(Check::Settings, error))?;
    let (_, pool) = checks::command_worker(&settings.worker_database, POOL_SIZE, notes).await?;
    let Hidden(origin) = &settings.public_origin;
    let page = start_payout_change(&pool, origin, command.page_lifetime, command.app)
        .await
        .map_err(|error| Refusal::new(Check::PayoutPage, error))?;
    let app_id = command.app.as_uuid().to_string();
    print(
        &BTreeMap::from([
            (APP_ID_FIELD, app_id.as_str()),
            (PAGE_ADDRESS_FIELD, page.expose()),
        ]),
        PAYOUT_CHANGE_UNPRINTED,
    )
}

/// Writes `fields` as one JSON object and a line end on standard output, after the page is stored.
/// When standard output takes none of it, the failure names `unprinted`, which says what the
/// stored page left behind.
fn print(fields: &BTreeMap<&str, &str>, unprinted: &str) -> Result<(), Failed> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, fields)
        .map_err(io::Error::from)
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush())
        .map_err(|_| Failed::Unprinted(Refusal::new(Check::PayoutPage, unprinted)))
}
