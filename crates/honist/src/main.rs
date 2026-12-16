//! The engine's binary: `honist run`, `honist migrate`, `honist contract add`, `honist app
//! register`, and `honist app payout-change`. Settings come from the environment (`settings`), and
//! every command logs JSON lines on standard error.

mod app;
mod chain;
mod checks;
mod contract;
mod log;
mod migrate;
mod run;
mod settings;
mod tokens;

use std::ffi::OsString;
use std::process::ExitCode;

use crate::app::{PayoutChange, Register};
use crate::checks::{Check, Refusal};
use crate::contract::NewContract;

const USAGE: &str = "usage: honist run | honist migrate | honist contract add --address A \
                     --signer S --deployed-block N --code-hash H | honist app register --name N \
                     --webhook-url U [--page-lifetime S] | honist app payout-change --app-id A \
                     [--page-lifetime S]";

#[tokio::main]
async fn main() -> ExitCode {
    let level = settings::log_level();
    log::init(*level.as_ref().unwrap_or(&settings::DEFAULT_LOG_LEVEL));
    if let Err(error) = level {
        Refusal::new(Check::Settings, error).log("the command stops");
        return ExitCode::FAILURE;
    }
    // `std::env::args` would panic with an argument that is not UTF-8 text and print it.
    let args: Vec<OsString> = std::env::args_os().collect();
    let Some(args) = args
        .iter()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<&str>>>()
    else {
        return usage("an argument is not UTF-8 text");
    };
    // The first argument is the program's own name.
    match args.as_slice() {
        [_, "run"] => run::run().await,
        [_, "migrate"] => migrate::migrate().await,
        [_, "contract", "add", flags @ ..] => match NewContract::parse(flags) {
            Ok(new) => contract::add(new).await,
            Err(error) => usage(&error.to_string()),
        },
        [_, "app", "register", flags @ ..] => match Register::parse(flags) {
            Ok(command) => app::register(command).await,
            Err(error) => usage(&error.to_string()),
        },
        [_, "app", "payout-change", flags @ ..] => match PayoutChange::parse(flags) {
            Ok(command) => app::payout_change(command).await,
            Err(error) => usage(&error.to_string()),
        },
        _ => usage("unknown command"),
    }
}

/// The flag of `flags` that `argument` names with its value joined by `=`, such as
/// `--webhook-url=https://...`: each flag takes its value as the next argument.
fn joined_flag(argument: &str, flags: &[&'static str]) -> Option<&'static str> {
    flags.iter().copied().find(|flag| {
        argument
            .strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('='))
    })
}

/// Logs why the command line is not one `honist` takes. `reason` holds only text of the binary's
/// own, such as a flag's name, and no argument's text, which can carry a secret such as a token in
/// a webhook URL.
fn usage(reason: &str) -> ExitCode {
    tracing::error!(
        reason,
        usage = USAGE,
        "the command line is not one honist takes"
    );
    ExitCode::FAILURE
}
