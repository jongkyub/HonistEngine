//! `honist app register` and `honist app payout-change`: each prints one JSON object on standard
//! output, once, and no secret and no page token reaches standard error or a log line, of the
//! command or of the engine that serves the page. The printed page works on the engine, the
//! printed API key opens a link page, and the printed webhook secret checks the message the
//! engine sends the app. Each command runs the start checks its page depends on, and only those.

use std::process::Stdio;
use std::time::Duration;

use alloy_primitives::Address;
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use honist_api::payout_page::DEFAULT_PAGE_LIFETIME;
use honist_db::Db;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::support::engine::{
    Engine, field, run_to_end, run_to_end_with_stdout, run_to_end_with_stdout_closed,
    run_to_end_with_stdout_shut,
};
use crate::support::hook::Hook;
use crate::support::{Deployment, PUBLIC_ORIGIN, SOON};

const REGISTERED: &str = "the payout wallet is proven";
/// A page lifetime the commands take, other than the default.
const PAGE_LIFETIME_SECONDS: u64 = 120;
/// One second over the longest page lifetime the commands take, 24 hours.
const PAST_THE_LONGEST_LIFETIME: &str = "86401";
/// How far a test moves a page's times back to expire it: twice the default page lifetime, so
/// the page expired a whole lifetime ago.
const EXPIRED_BY: Duration = Duration::from_secs(2 * DEFAULT_PAGE_LIFETIME.as_secs());

/// The one JSON object a command printed on standard output.
pub(crate) fn printed(command: &Engine) -> Value {
    let stdout = command.stdout();
    assert_eq!(stdout.len(), 1, "{stdout:?}");
    serde_json::from_str(&stdout[0]).expect("one JSON object")
}

pub(crate) fn text<'a>(object: &'a Value, name: &str) -> &'a str {
    object[name]
        .as_str()
        .unwrap_or_else(|| panic!("no {name} in {object}"))
}

/// The page token, the part of a page address after `#`.
pub(crate) fn token(page_address: &str) -> &str {
    page_address
        .split_once('#')
        .unwrap_or_else(|| panic!("no # in the page address"))
        .1
}

/// Fails when a line of standard error holds one of `secrets`.
fn assert_not_on_stderr(command: &Engine, secrets: &[&str]) {
    for line in command.stderr() {
        for secret in secrets {
            assert!(
                !line.contains(secret),
                "standard error holds a secret: {line}"
            );
        }
    }
}

async fn post(address: &str, path: &str, body: &Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("http://{address}{path}"))
        .json(body)
        .send()
        .await
        .expect("request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// Proves `wallet` on the page of `message_path` and `proof_path`: fetches the message for the
/// wallet with `fields`, signs it, and posts the proof.
pub(crate) async fn prove(
    address: &str,
    paths: (&str, &str),
    fields: &Value,
    wallet: &PrivateKeySigner,
) -> (u16, Value) {
    let mut body = fields.clone();
    body["address"] = json!(wallet.address().to_checksum(None));
    let (status, reply) = post(address, paths.0, &body).await;
    assert_eq!(status, 200, "{reply}");
    let signature = wallet
        .sign_message_sync(text(&reply, "message").as_bytes())
        .expect("sign");
    body["signature"] = json!(format!(
        "0x{}",
        alloy_primitives::hex::encode(signature.as_bytes())
    ));
    post(address, paths.1, &body).await
}

pub(crate) const PAYOUT_PAGE: (&str, &str) = ("/v1/payout-page/message", "/v1/payout-page/proof");
const LINK_PAGE: (&str, &str) = ("/v1/link-page/message", "/v1/link-page/proof");

async fn payout_wallet(deployment: &Deployment, app: &str) -> Address {
    let wallet: Db<Address> =
        sqlx::query_scalar("SELECT payout_wallet FROM apps WHERE id = $1::uuid")
            .bind(app)
            .fetch_one(&deployment.db.superuser)
            .await
            .expect("payout wallet");
    wallet.0
}

/// The lifetime of the newest payout page, in seconds.
async fn newest_page_lifetime(deployment: &Deployment) -> i64 {
    sqlx::query_scalar(
        "SELECT extract(epoch FROM expires_at - created_at)::bigint FROM payout_pages \
         ORDER BY created_at DESC, expires_at DESC LIMIT 1",
    )
    .fetch_one(&deployment.db.superuser)
    .await
    .expect("page")
}

#[tokio::test]
async fn a_registration_prints_secrets_that_work_once_and_logs_none() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let args = [
        "app",
        "register",
        "--name",
        "shop",
        "--webhook-url",
        &hook.url,
        "--page-lifetime",
        &PAGE_LIFETIME_SECONDS.to_string(),
    ];
    let (status, register) = run_to_end(&args, deployment.env()).await;
    assert!(status.success(), "{}", register.lines().join("\n"));
    let registration = printed(&register);
    let app = text(&registration, "app_id").to_owned();
    let page = text(&registration, "page_address").to_owned();
    let api_key = text(&registration, "api_key").to_owned();
    let secret = text(&registration, "webhook_secret").to_owned();
    let page_token = token(&page).to_owned();
    assert_eq!(
        page,
        format!("{PUBLIC_ORIGIN}/v1/payout-page#{page_token}"),
        "the page address is the public origin's payout page"
    );
    assert_eq!(
        newest_page_lifetime(&deployment).await,
        i64::try_from(PAGE_LIFETIME_SECONDS).expect("seconds")
    );
    assert_not_on_stderr(&register, &[&api_key, &secret, &page_token]);
    for value in [&api_key, &secret, &page_token] {
        deployment.markers.add(value);
    }
    deployment.markers.assert_absent_from(&register.stderr());

    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let payout = PrivateKeySigner::random();
    let (status, proven) =
        prove(&address, PAYOUT_PAGE, &json!({"page": page_token}), &payout).await;
    assert_eq!(status, 200, "{proven}");
    assert_eq!(text(&proven, "app_id"), app, "{REGISTERED}");
    assert_eq!(payout_wallet(&deployment, &app).await, payout.address());

    // The printed API key is the app's: it opens a link page for a user.
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/users/user-1/link-page"))
        .bearer_auth(&api_key)
        .send()
        .await
        .expect("request");
    assert_eq!(response.status().as_u16(), 201);
    let opened: Value = response.json().await.expect("reply");
    let link_url = text(&opened, "url").to_owned();
    let link_token = token(&link_url).to_owned();
    deployment.markers.add(&link_token);

    // The printed webhook secret checks the message the engine sends the app.
    let user_wallet = PrivateKeySigner::random();
    let (status, linked) = prove(
        &address,
        LINK_PAGE,
        &json!({"app_id": app, "page": link_token}),
        &user_wallet,
    )
    .await;
    assert_eq!(status, 200, "{linked}");
    let (headers, body) = hook.first(SOON).await;
    standardwebhooks::Webhook::new(&secret)
        .expect("secret")
        .verify(&body, &headers)
        .expect("the printed webhook secret checks the engine's message");
    deployment.stop(engine).await;
}

#[tokio::test]
async fn a_payout_change_prints_a_working_page_and_logs_none() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let app_id = app.id.as_uuid().to_string();
    let lifetime = PAGE_LIFETIME_SECONDS.to_string();
    let args = [
        "app",
        "payout-change",
        "--app-id",
        &app_id,
        "--page-lifetime",
        &lifetime,
    ];
    let (status, change) = run_to_end(&args, deployment.env()).await;
    assert!(status.success(), "{}", change.lines().join("\n"));
    let printed = printed(&change);
    assert_eq!(text(&printed, "app_id"), app_id);
    let page = text(&printed, "page_address").to_owned();
    let page_token = token(&page).to_owned();
    assert_eq!(page, format!("{PUBLIC_ORIGIN}/v1/payout-page#{page_token}"));
    assert_not_on_stderr(&change, &[&page_token]);
    deployment.markers.add(&page_token);
    deployment.markers.assert_absent_from(&change.stderr());
    assert_eq!(
        newest_page_lifetime(&deployment).await,
        i64::try_from(PAGE_LIFETIME_SECONDS).expect("seconds")
    );

    let (engine, address) = deployment.start().await;
    let next = PrivateKeySigner::random();
    let (status, proven) = prove(&address, PAYOUT_PAGE, &json!({"page": page_token}), &next).await;
    assert_eq!(status, 200, "{proven}");
    assert_eq!(payout_wallet(&deployment, &app_id).await, next.address());
    deployment.stop(engine).await;
}

/// Runs `payout-change` for `app_id` and returns the printed page's token, which it adds to the
/// markers.
pub(crate) async fn payout_change(deployment: &mut Deployment, app_id: &str) -> String {
    let (status, change) = run_to_end(
        &["app", "payout-change", "--app-id", app_id],
        deployment.env(),
    )
    .await;
    assert!(status.success(), "{}", change.lines().join("\n"));
    let page_token = token(text(&printed(&change), "page_address")).to_owned();
    deployment.markers.add(&page_token);
    deployment.markers.assert_absent_from(&change.stderr());
    page_token
}

/// `payout-change` twice for one app: the first page's holder signed its message while the page
/// was open, and after the second command its proof gets the reply of a used page and changes no
/// wallet. The second page works.
#[tokio::test]
async fn a_second_payout_change_closes_the_first_page() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let app_id = app.id.as_uuid().to_string();
    let first_page = payout_change(&mut deployment, &app_id).await;
    let (engine, address) = deployment.start().await;
    let first = PrivateKeySigner::random();
    let mut body = json!({"page": first_page, "address": first.address().to_checksum(None)});
    let (status, reply) = post(&address, PAYOUT_PAGE.0, &body).await;
    assert_eq!(status, 200, "{reply}");
    let signature = first
        .sign_message_sync(text(&reply, "message").as_bytes())
        .expect("sign");
    body["signature"] = json!(format!(
        "0x{}",
        alloy_primitives::hex::encode(signature.as_bytes())
    ));

    let second_page = payout_change(&mut deployment, &app_id).await;
    let (status, refusal) = post(&address, PAYOUT_PAGE.1, &body).await;
    assert_eq!(status, 404, "{refusal}");
    assert_eq!(refusal["code"], "page_unavailable", "{refusal}");
    assert_eq!(payout_wallet(&deployment, &app_id).await, app.payout);
    let second = PrivateKeySigner::random();
    let (status, proven) = prove(
        &address,
        PAYOUT_PAGE,
        &json!({"page": second_page}),
        &second,
    )
    .await;
    assert_eq!(status, 200, "{proven}");
    assert_eq!(payout_wallet(&deployment, &app_id).await, second.address());
    deployment.stop(engine).await;
}

/// Each command runs without the settings only `honist run` takes: no provider, no HTTP role's
/// database, no signing key, and no checkout page node. `payout-change` also runs without the
/// webhook key and the chain.
#[tokio::test]
async fn the_commands_need_only_their_own_settings() {
    let mut deployment = Deployment::new().await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    for variable in [
        "RPC_URL_PRIMARY",
        "RPC_URL_SECONDARY",
        "PAGE_NODE_URL",
        "DATABASE_URL_HTTP",
        "DATABASE_URL_OWNER",
        "SIGNING_KEY_PLAIN",
        "LISTEN_ADDRESS",
    ] {
        deployment.remove(variable);
    }
    let (status, register) = run_to_end(
        &[
            "app",
            "register",
            "--name",
            "shop",
            "--webhook-url",
            &hook.url,
        ],
        deployment.env(),
    )
    .await;
    assert!(status.success(), "{}", register.lines().join("\n"));
    let registration = printed(&register);
    for name in ["api_key", "webhook_secret"] {
        deployment.markers.add(text(&registration, name));
    }
    deployment
        .markers
        .add(token(text(&registration, "page_address")));
    deployment.markers.assert_absent_from(&register.stderr());
    assert_eq!(
        newest_page_lifetime(&deployment).await,
        i64::try_from(DEFAULT_PAGE_LIFETIME.as_secs()).expect("seconds"),
        "the default page lifetime"
    );

    deployment.remove("WEBHOOK_KEY_PLAIN");
    deployment.remove("CHAIN_ID");
    let app_id = app.id.as_uuid().to_string();
    let (status, change) = run_to_end(
        &["app", "payout-change", "--app-id", &app_id],
        deployment.env(),
    )
    .await;
    assert!(status.success(), "{}", change.lines().join("\n"));
    deployment
        .markers
        .add(token(text(&printed(&change), "page_address")));
    deployment.markers.assert_absent_from(&change.stderr());
    assert_eq!(
        newest_page_lifetime(&deployment).await,
        i64::try_from(DEFAULT_PAGE_LIFETIME.as_secs()).expect("seconds"),
        "the default page lifetime"
    );
}

/// Runs the command of `args` and checks that it fails, names `check`, and prints nothing.
async fn refused(deployment: &Deployment, args: &[&str], check: &str) {
    let engine = deployment.fails(args, check).await;
    assert_eq!(engine.stdout(), Vec::<String>::new());
}

const REGISTER: [&str; 6] = [
    "app",
    "register",
    "--name",
    "shop",
    "--webhook-url",
    "https://hook.example/",
];

#[tokio::test]
async fn each_check_of_the_commands_refuses() {
    let mut deployment = Deployment::new().await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let app_id = app.id.as_uuid().to_string();
    let change = ["app", "payout-change", "--app-id", app_id.as_str()];

    eprintln!("no public origin");
    let origin = deployment.setting("PUBLIC_ORIGIN").to_owned();
    deployment.remove("PUBLIC_ORIGIN");
    refused(&deployment, &REGISTER, "settings").await;
    refused(&deployment, &change, "settings").await;
    deployment.set("PUBLIC_ORIGIN", &origin);

    eprintln!("the HTTP role's database URL in place of the worker role's");
    let worker = deployment.setting("DATABASE_URL_WORKER").to_owned();
    let http = deployment.setting("DATABASE_URL_HTTP").to_owned();
    deployment.set("DATABASE_URL_WORKER", &http);
    refused(&deployment, &REGISTER, "database_roles").await;
    refused(&deployment, &change, "database_roles").await;
    deployment.set("DATABASE_URL_WORKER", &worker);

    eprintln!("a worker role that can create a function");
    deployment.db.execute("CREATE SCHEMA scratch").await;
    deployment
        .db
        .execute("GRANT CREATE ON SCHEMA scratch TO honist_worker")
        .await;
    refused(&deployment, &REGISTER, "database_roles").await;
    refused(&deployment, &change, "database_roles").await;
    deployment.db.execute("DROP SCHEMA scratch").await;

    eprintln!("a worker role at another isolation level");
    let name = deployment.db.name.clone();
    deployment
        .db
        .execute(&format!(
            "ALTER ROLE honist_worker IN DATABASE {name} \
             SET default_transaction_isolation = 'repeatable read'"
        ))
        .await;
    refused(&deployment, &REGISTER, "database_isolation").await;
    refused(&deployment, &change, "database_isolation").await;
    deployment
        .db
        .execute(&format!(
            "ALTER ROLE honist_worker IN DATABASE {name} RESET default_transaction_isolation"
        ))
        .await;

    eprintln!("a webhook key of the wrong length");
    let key = deployment.setting("WEBHOOK_KEY_PLAIN").to_owned();
    deployment.set("WEBHOOK_KEY_PLAIN", &key[..key.len() - 2]);
    refused(&deployment, &REGISTER, "webhook_key").await;
    deployment.set("WEBHOOK_KEY_PLAIN", &key);

    eprintln!("a schema behind the binary");
    deployment.db.execute("DELETE FROM _sqlx_migrations").await;
    refused(&deployment, &REGISTER, "schema").await;
    refused(&deployment, &change, "schema").await;
}

/// The count of payout pages in the database.
async fn pages(deployment: &Deployment) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM payout_pages")
        .fetch_one(&deployment.db.superuser)
        .await
        .expect("count")
}

/// Runs `honist app register` to its end, checks that it succeeded, adds what it printed to the
/// markers, and returns the new app's id.
async fn register(deployment: &mut Deployment) -> String {
    let (status, register) = run_to_end(&REGISTER, deployment.env()).await;
    assert!(status.success(), "{}", register.lines().join("\n"));
    let registration = printed(&register);
    for name in ["api_key", "webhook_secret"] {
        deployment.markers.add(text(&registration, name));
    }
    deployment
        .markers
        .add(token(text(&registration, "page_address")));
    deployment.markers.assert_absent_from(&register.stderr());
    text(&registration, "app_id").to_owned()
}

/// `honist app register` with another webhook key than the one an app's secret is sealed under
/// refuses with `webhook_key`, names the app, stores no page, and prints nothing.
#[tokio::test]
async fn a_registration_under_another_key_than_an_app_s_is_refused() {
    let mut deployment = Deployment::new().await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let other = deployment.other_webhook_key();
    deployment.set("WEBHOOK_KEY_PLAIN", &alloy_primitives::hex::encode(other));
    let engine = deployment.fails(&REGISTER, "webhook_key").await;
    assert_eq!(engine.stdout(), Vec::<String>::new());
    let reason = field(&engine.events().pop().expect("event"), "reason").to_owned();
    assert!(
        reason.contains(&format!("the app {} holds", app.id.as_uuid())),
        "{reason}"
    );
    assert_eq!(pages(&deployment).await, 0);
}

/// A registration page holds the new app's sealed secret until a wallet proves itself on it.
/// `honist run` starts with a used page and an expired page sealed under another key, and refuses
/// with `webhook_key` for an open one, naming its app. `honist app register` stores each page
/// under the other key: no app is stored, and each earlier page is used, expired, or sealed under
/// that key.
#[tokio::test]
async fn registration_pages_sealed_under_another_key() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let right = deployment.setting("WEBHOOK_KEY_PLAIN").to_owned();
    let other = alloy_primitives::hex::encode(deployment.other_webhook_key());
    deployment.set("WEBHOOK_KEY_PLAIN", &other);
    let used = register(&mut deployment).await;
    let expired = register(&mut deployment).await;
    sqlx::query("UPDATE payout_pages SET used_at = now() WHERE app_id = $1::uuid")
        .bind(&used)
        .execute(&deployment.db.superuser)
        .await
        .expect("use the page");
    sqlx::query(
        "UPDATE payout_pages SET created_at = created_at - $2 * interval '1 second', \
             expires_at = expires_at - $2 * interval '1 second' WHERE app_id = $1::uuid",
    )
    .bind(&expired)
    .bind(i64::try_from(EXPIRED_BY.as_secs()).expect("seconds"))
    .execute(&deployment.db.superuser)
    .await
    .expect("expire the page");

    eprintln!("a used page and an expired page sealed under another key");
    deployment.set("WEBHOOK_KEY_PLAIN", &right);
    let (engine, _) = deployment.start().await;
    deployment.stop(engine).await;

    eprintln!("an open page sealed under another key");
    deployment.set("WEBHOOK_KEY_PLAIN", &other);
    let open = register(&mut deployment).await;
    deployment.set("WEBHOOK_KEY_PLAIN", &right);
    let engine = deployment.refused("webhook_key").await;
    let reason = field(&engine.events().pop().expect("event"), "reason").to_owned();
    assert!(
        reason.contains(&format!("the registration page of app {open} holds")),
        "{reason}"
    );
}

#[tokio::test]
async fn the_page_is_refused_for_a_webhook_url_or_an_app_the_engine_does_not_take() {
    let deployment = Deployment::new().await;
    let mut register = REGISTER.to_vec();
    register[5] = "http://hook.example/";
    refused(&deployment, &register, "payout_page").await;
    let other = uuid::Uuid::now_v7().to_string();
    refused(
        &deployment,
        &["app", "payout-change", "--app-id", &other],
        "payout_page",
    )
    .await;
    let pages: i64 = sqlx::query_scalar("SELECT count(*) FROM payout_pages")
        .fetch_one(&deployment.db.superuser)
        .await
        .expect("count");
    assert_eq!(pages, 0);
}

/// Each command line fails as a command line honist does not take, prints nothing, and stores no
/// page.
#[tokio::test]
async fn command_lines_the_commands_do_not_take() {
    let deployment = Deployment::new().await;
    let app = uuid::Uuid::now_v7().to_string();
    for args in [
        vec!["app"],
        vec!["app", "remove"],
        vec!["app", "register", "--name", "shop"],
        vec!["app", "register", "--webhook-url", "https://hook.example/"],
        [&REGISTER[..], &["--page-lifetime", "0"]].concat(),
        [
            &REGISTER[..],
            &["--page-lifetime", PAST_THE_LONGEST_LIFETIME],
        ]
        .concat(),
        [&REGISTER[..], &["--page-lifetime", "soon"]].concat(),
        [&REGISTER[..], &["--app-id", &app]].concat(),
        vec!["app", "payout-change"],
        vec!["app", "payout-change", "--app-id", "zz"],
        vec![
            "app",
            "payout-change",
            "--app-id",
            &app,
            "--page-lifetime",
            "0",
        ],
    ] {
        let (status, command) = run_to_end(&args, deployment.env()).await;
        deployment.markers.assert_absent(&command);
        assert!(!status.success(), "honist {args:?} succeeded");
        assert_eq!(command.stdout(), Vec::<String>::new(), "honist {args:?}");
        let last = command.events().pop().unwrap_or_default();
        assert_eq!(
            field(&last, "message"),
            "the command line is not one honist takes",
            "honist {args:?}"
        );
    }
    let pages: i64 = sqlx::query_scalar("SELECT count(*) FROM payout_pages")
        .fetch_one(&deployment.db.superuser)
        .await
        .expect("count");
    assert_eq!(pages, 0);
}

/// The last event of a command that stored its page and could not print it: its check, its
/// reason, and its message.
fn unprinted(command: &Engine) -> (String, String, String) {
    let events = command.events();
    let event = events.last().expect("an event");
    (
        field(event, "check").to_owned(),
        field(event, "reason").to_owned(),
        field(event, "message").to_owned(),
    )
}

/// The payout pages of `app` that a proof can still use.
async fn open_pages(deployment: &Deployment, app: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM payout_pages \
         WHERE app_id = $1::uuid AND used_at IS NULL AND expires_at > now()",
    )
    .bind(app)
    .fetch_one(&deployment.db.superuser)
    .await
    .expect("count")
}

/// A command whose standard output takes no answer fails and says what is true: the page is
/// stored, its address is lost, a payout change has closed the app's older page, and the command
/// is to be run again. Run again with a working standard output, each command prints a page.
#[tokio::test]
async fn a_command_whose_output_is_closed_says_the_page_is_stored_and_its_address_lost() {
    let mut deployment = Deployment::new().await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let app_id = app.id.as_uuid().to_string();

    let (status, command) = run_to_end_with_stdout_closed(&REGISTER, deployment.env()).await;
    assert!(!status.success());
    assert_eq!(
        unprinted(&command),
        (
            "payout_page".to_owned(),
            "the registration page was stored, and standard output took no answer, so the \
             page's address, the API key, and the webhook secret are lost; the page expires \
             unused; run the command again"
                .to_owned(),
            "the payout page was stored, and its address was lost".to_owned(),
        )
    );
    assert_eq!(pages(&deployment).await, 1);
    register(&mut deployment).await;
    assert_eq!(pages(&deployment).await, 2);

    payout_change(&mut deployment, &app_id).await;
    assert_eq!(open_pages(&deployment, &app_id).await, 1);
    let change = ["app", "payout-change", "--app-id", app_id.as_str()];
    let (status, command) = run_to_end_with_stdout_closed(&change, deployment.env()).await;
    assert!(!status.success());
    assert_eq!(
        unprinted(&command),
        (
            "payout_page".to_owned(),
            "the payout-change page was stored, and standard output took no answer, so the \
             page's address is lost; the app's older payout-change pages are closed; run the \
             command again"
                .to_owned(),
            "the payout page was stored, and its address was lost".to_owned(),
        )
    );
    assert_eq!(pages(&deployment).await, 4);
    assert_eq!(open_pages(&deployment, &app_id).await, 1);
    payout_change(&mut deployment, &app_id).await;
    assert_eq!(open_pages(&deployment, &app_id).await, 1);
}

/// The reasons of the commands that refuse a standard output that is the null device.
const REGISTER_TO_NULL: &str = "standard output is the null device, so the page's address, the API \
                                key, and the webhook secret would be lost; no page was stored; run \
                                the command with standard output to a terminal, a file, or a pipe";
const PAYOUT_CHANGE_TO_NULL: &str = "standard output is the null device, so the page's address \
                                     would be lost; no page was stored; run the command with \
                                     standard output to a terminal, a file, or a pipe";

/// A command whose standard output is the null device, closed (`>&-`) or redirected there, refuses
/// before it stores a page and says why, so no API key, webhook secret, or page address is lost
/// without a word. A file as standard output takes the printed object as a pipe does.
#[tokio::test]
async fn a_command_whose_output_is_the_null_device_stores_no_page_and_says_why() {
    let mut deployment = Deployment::new().await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let app_id = app.id.as_uuid().to_string();
    let change = ["app", "payout-change", "--app-id", app_id.as_str()];
    let before = pages(&deployment).await;
    for (args, reason) in [
        (&REGISTER[..], REGISTER_TO_NULL),
        (&change[..], PAYOUT_CHANGE_TO_NULL),
    ] {
        for shut in [true, false] {
            let (status, command) = if shut {
                run_to_end_with_stdout_shut(args, deployment.env()).await
            } else {
                run_to_end_with_stdout(args, deployment.env(), Stdio::null()).await
            };
            assert!(!status.success(), "honist {args:?}, shut {shut}");
            assert_eq!(
                unprinted(&command),
                (
                    "output".to_owned(),
                    reason.to_owned(),
                    "no payout page was opened".to_owned(),
                ),
                "honist {args:?}, shut {shut}"
            );
            assert_eq!(
                pages(&deployment).await,
                before,
                "honist {args:?} stored a page, shut {shut}"
            );
        }
    }

    let path = std::env::temp_dir().join(format!("honist-app-{}.json", Uuid::now_v7()));
    let file = std::fs::File::create(&path).expect("the output file");
    let (status, command) = run_to_end_with_stdout(&REGISTER, deployment.env(), file.into()).await;
    let written = std::fs::read_to_string(&path).expect("read the output file");
    std::fs::remove_file(&path).expect("remove the output file");
    assert!(status.success(), "{}", command.lines().join("\n"));
    let printed: Value = serde_json::from_str(&written).expect("one JSON object");
    for name in ["api_key", "webhook_secret"] {
        deployment.markers.add(text(&printed, name));
    }
    assert_eq!(pages(&deployment).await, before + 1);
}
