//! No command writes a part of a database URL at the trace level, which writes the most: not the
//! name or the value of a parameter, whether sqlx knows the parameter or not, not the password,
//! and not the user name. Nor does a command write a line of the `.pgpass` file that sqlx reads
//! for a URL with no password.

use std::path::PathBuf;

use tokio::net::TcpListener;
use url::Url;

use crate::support::engine::run_to_end;
use crate::support::hook::Hook;
use crate::support::{Deployment, Markers};

/// The check a command refuses with when its database does not answer.
const DATABASE: &str = "database";

/// Each command that reads a database URL, by its arguments, once for each URL it reads, by the
/// URL's setting. `payout-change` changes the payout wallet of the app `app_id`.
fn commands(deployment: &Deployment, app_id: &str) -> Vec<(Vec<String>, &'static str)> {
    let contract = deployment.contract;
    let owned = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect();
    vec![
        (owned(&["run"]), "DATABASE_URL_HTTP"),
        (owned(&["run"]), "DATABASE_URL_WORKER"),
        (owned(&["migrate"]), "DATABASE_URL_OWNER"),
        (
            Deployment::add_args(&contract, contract.code_hash),
            "DATABASE_URL_WORKER",
        ),
        (
            owned(&[
                "app",
                "register",
                "--name",
                "shop",
                "--webhook-url",
                "https://hook.example/",
            ]),
            "DATABASE_URL_WORKER",
        ),
        (
            owned(&["app", "payout-change", "--app-id", app_id]),
            "DATABASE_URL_WORKER",
        ),
    ]
}

/// `url` with three more parameters: one that sqlx does not know, whose name and value are
/// markers, `application_name` with a marker as its value, and `options` that sets the
/// application name to a marker.
fn with_marked_parameters(markers: &mut Markers, url: &str) -> String {
    let mut url: Url = url.parse().expect("a database URL");
    let unknown = markers.new_marker();
    let unknown_value = markers.new_marker();
    let application_name = markers.new_marker();
    let option = markers.new_marker();
    url.query_pairs_mut()
        .append_pair(&unknown, &unknown_value)
        .append_pair("application_name", &application_name)
        .append_pair("options", &format!("-c application_name={option}"));
    url.to_string()
}

/// Each command, with each database URL it reads marked by `with_marked_parameters` and a marker
/// as its password: the command does its work, and no line of its output holds a marker.
#[tokio::test]
async fn no_parameter_of_a_database_url_is_written() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let app_id = app.id.as_uuid().to_string();
    for (args, variable) in commands(&deployment, &app_id) {
        eprintln!("honist {args:?} with marked parameters in {variable}");
        let url = deployment.setting(variable).to_owned();
        let marked = with_marked_parameters(&mut deployment.markers, &url);
        deployment.set(variable, &marked);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if args == ["run"] {
            let (engine, _) = deployment.start().await;
            deployment.stop(engine).await;
        } else {
            let (status, command) = run_to_end(&args, deployment.env()).await;
            deployment.markers.assert_absent(&command);
            assert!(status.success(), "{}", command.lines().join("\n"));
        }
        deployment.set(variable, &url);
    }
}

/// A `.pgpass` file of the test's own, removed when dropped.
struct PgpassFile(PathBuf);

impl Drop for PgpassFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Each command, with each database URL it reads at a host that takes the connection and never
/// answers. The URL's user name is a marker, and it has no password, so sqlx reads the file
/// `PGPASSFILE` names, whose one line is a marker and no `.pgpass` line. The command refuses with
/// the check `database`, and no line of its output holds a marker.
#[tokio::test]
async fn no_user_name_and_no_pgpass_line_is_written() {
    let mut deployment = Deployment::new().await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let app_id = app.id.as_uuid().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    // Accepts every connection and keeps it open without a byte.
    let silent = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let pgpass = PgpassFile(
        PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("honist-pgpass-{:016x}", rand::random::<u64>())),
    );
    let line = deployment.markers.new_marker();
    std::fs::write(&pgpass.0, format!("{line}\n")).expect("write the .pgpass file");
    deployment.set("PGPASSFILE", pgpass.0.to_str().expect("path"));
    for (args, variable) in commands(&deployment, &app_id) {
        eprintln!("honist {args:?} with a marked user name in {variable}");
        let url = deployment.setting(variable).to_owned();
        let user = deployment.markers.new_marker();
        deployment.set(
            variable,
            &format!("postgres://{user}@127.0.0.1:{port}/honist"),
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        deployment.fails(&args, DATABASE).await;
        deployment.set(variable, &url);
    }
    silent.abort();
}
