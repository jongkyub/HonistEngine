//! Commits that survive a crash: every connection the engine opens, of each role and each command,
//! runs with `synchronous_commit` on, though the database sets it off, so a commit the engine
//! reports has reached the disk. The commit of a payout wallet that a wallet proved on a payout
//! page is one of them. A session in which the setting is not in force refuses the start.

use alloy_signer_local::PrivateKeySigner;
use serde_json::json;
use sqlx::{Connection, PgConnection};

use crate::app::{PAYOUT_PAGE, payout_change, prove};
use honist_db::WORKER_ROLE;

use crate::support::engine::{Engine, field, run_to_end};
use crate::support::hook::Hook;
use crate::support::{Deployment, ENGINE_ROLES, OWNER_ROLE, SOON, admin_options};

/// The webhook URL of the apps of the operator command test, which sends no message.
const WEBHOOK_URL: &str = "https://hook.example/";

/// Records, at each login to the database, the role and its `synchronous_commit`; and, at the
/// commit of each change of an app's payout wallet, the `synchronous_commit` of that commit. The
/// login event trigger runs after a session's startup settings, and the deferred constraint
/// trigger runs inside the commit.
const RECORDERS: &str = "\
    CREATE TABLE public.logins (role text NOT NULL, synchronous_commit text NOT NULL); \
    CREATE FUNCTION public.record_login() RETURNS event_trigger LANGUAGE plpgsql \
        SECURITY DEFINER SET search_path = pg_catalog, public AS $$ \
    BEGIN \
        INSERT INTO public.logins VALUES (session_user, current_setting('synchronous_commit')); \
    END $$; \
    CREATE EVENT TRIGGER record_login ON login EXECUTE FUNCTION public.record_login(); \
    CREATE TABLE public.payout_commits (synchronous_commit text NOT NULL); \
    CREATE FUNCTION public.record_payout_commit() RETURNS trigger LANGUAGE plpgsql \
        SECURITY DEFINER SET search_path = pg_catalog, public AS $$ \
    BEGIN \
        INSERT INTO public.payout_commits VALUES (current_setting('synchronous_commit')); \
        RETURN NULL; \
    END $$; \
    CREATE CONSTRAINT TRIGGER record_payout_commit AFTER UPDATE OF payout_wallet ON apps \
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION public.record_payout_commit()";

#[tokio::test]
async fn every_connection_of_the_engine_commits_durably_though_the_database_says_off() {
    let mut deployment = Deployment::new().await;
    let name = deployment.db.name.clone();
    deployment
        .db
        .execute(&format!(
            "ALTER DATABASE {name} SET synchronous_commit = off; {RECORDERS}"
        ))
        .await;
    // A session that sets nothing of its own commits without waiting for the disk.
    let mut plain = PgConnection::connect_with(&admin_options().database(&name))
        .await
        .expect("connect");
    let setting: String = sqlx::query_scalar("SELECT current_setting('synchronous_commit')")
        .fetch_one(&mut plain)
        .await
        .expect("setting");
    plain.close().await.expect("close");
    assert_eq!(setting, "off");

    let (status, migrate) = run_to_end(&["migrate"], deployment.env()).await;
    assert!(status.success(), "{}", migrate.lines().join("\n"));
    let contract = deployment.contract;
    assert!(
        deployment.add_contract(&contract).await,
        "contract add failed"
    );
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let page = payout_change(&mut deployment, &app.id.as_uuid().to_string()).await;
    let (engine, address) = deployment.start().await;
    let wallet = PrivateKeySigner::random();
    let (status, proven) = prove(&address, PAYOUT_PAGE, &json!({"page": page}), &wallet).await;
    assert_eq!(status, 200, "{proven}");
    deployment.stop(engine).await;

    let logins: Vec<(String, String)> =
        sqlx::query_as("SELECT role, synchronous_commit FROM public.logins")
            .fetch_all(&deployment.db.superuser)
            .await
            .expect("logins");
    for role in ENGINE_ROLES {
        let settings: Vec<&str> = logins
            .iter()
            .filter(|(login, _)| login == role)
            .map(|(_, setting)| setting.as_str())
            .collect();
        assert!(!settings.is_empty(), "no session of {role}");
        assert!(
            settings.iter().all(|setting| *setting == "on"),
            "sessions of {role} with synchronous_commit {settings:?}"
        );
    }
    let commits: Vec<String> =
        sqlx::query_scalar("SELECT synchronous_commit FROM public.payout_commits")
            .fetch_all(&deployment.db.superuser)
            .await
            .expect("payout commits");
    assert_eq!(commits, ["on"]);
}

/// Makes a login event trigger set `synchronous_commit` off in every session of `role`, after the
/// engine's startup settings, as a pooler that drops them leaves a session.
async fn commit_without_disk(deployment: &Deployment, role: &str) {
    deployment
        .db
        .execute(&format!(
            "CREATE FUNCTION public.commit_without_disk() RETURNS event_trigger \
                 LANGUAGE plpgsql AS $$ \
             BEGIN \
                 IF session_user = '{role}' THEN \
                     PERFORM set_config('synchronous_commit', 'off', false); \
                 END IF; \
             END $$; \
             CREATE EVENT TRIGGER commit_without_disk ON login \
                 EXECUTE FUNCTION public.commit_without_disk()"
        ))
        .await;
}

/// Drops the trigger of [`commit_without_disk`].
async fn commit_with_disk(deployment: &Deployment) {
    deployment
        .db
        .execute(
            "DROP EVENT TRIGGER commit_without_disk; \
             DROP FUNCTION public.commit_without_disk()",
        )
        .await;
}

/// Asserts that the last event of `engine`, a refused command, names `role` and the setting.
fn assert_names(engine: &Engine, role: &str) {
    let last = engine.events().pop().expect("event");
    let reason = field(&last, "reason");
    assert!(reason.contains(role), "{last}");
    assert!(reason.contains("synchronous_commit"), "{last}");
}

/// A session of the HTTP role, and then of the worker role, commits without waiting for the disk:
/// the start refuses with the check `durable_commit` and names the role.
#[tokio::test]
async fn a_session_that_commits_without_waiting_for_the_disk_refuses_the_start() {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    for role in ["honist_http", "honist_worker"] {
        commit_without_disk(&deployment, role).await;
        let engine = deployment.refused("durable_commit").await;
        assert_names(&engine, role);
        commit_with_disk(&deployment).await;
    }
}

/// A session of the role an operator command logs in as commits without waiting for the disk:
/// `honist contract add`, `honist app register`, and `honist app payout-change` refuse with the
/// check `durable_commit` for the worker role, and `honist migrate` for the owner role. Each names
/// the role.
#[tokio::test]
async fn a_session_that_commits_without_waiting_for_the_disk_refuses_each_operator_command() {
    let mut deployment = Deployment::new().await;
    let app = deployment.add_app(WEBHOOK_URL).await;
    let app_id = app.id.as_uuid().to_string();
    let add = Deployment::add_args(&deployment.contract);
    let add: Vec<&str> = add.iter().map(String::as_str).collect();
    let register = [
        "app",
        "register",
        "--name",
        "shop",
        "--webhook-url",
        WEBHOOK_URL,
    ];
    let change = ["app", "payout-change", "--app-id", app_id.as_str()];
    let commands: [(&[&str], &str, &str); 4] = [
        (&add, WORKER_ROLE, WORKER_ROLE),
        (&register, WORKER_ROLE, WORKER_ROLE),
        (&change, WORKER_ROLE, WORKER_ROLE),
        (&["migrate"], OWNER_ROLE, "owner"),
    ];
    for (args, role, named) in commands {
        commit_without_disk(&deployment, role).await;
        let engine = deployment.fails(args, "durable_commit").await;
        assert_names(&engine, named);
        commit_with_disk(&deployment).await;
    }
}

/// The message of the error event of a new connection that does not commit durably.
const NOT_DURABLE_MESSAGE: &str = "a new database connection does not commit durably; the engine \
                                   closes it and hands it to no request or step";

/// Makes a login event trigger set `synchronous_commit` off in every session of the worker role
/// after the first `kept` of them, as the claims check of merge3 did with 2: the start's first
/// connections read `on`, and later ones read `off`.
async fn later_worker_sessions_without_disk(deployment: &Deployment, kept: u32) {
    deployment
        .db
        .execute(&format!(
            "CREATE TABLE public.worker_logins (n bigint GENERATED ALWAYS AS IDENTITY); \
             CREATE FUNCTION public.later_without_disk() RETURNS event_trigger \
                 LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public AS $$ \
             BEGIN \
                 IF session_user = '{WORKER_ROLE}' THEN \
                     INSERT INTO public.worker_logins DEFAULT VALUES; \
                     IF (SELECT count(*) FROM public.worker_logins) > {kept} THEN \
                         PERFORM set_config('synchronous_commit', 'off', false); \
                     END IF; \
                 END IF; \
             END $$; \
             CREATE EVENT TRIGGER later_without_disk ON login \
                 EXECUTE FUNCTION public.later_without_disk()"
        ))
        .await;
}

/// Only the worker role's sessions after its first two commit without waiting for the disk: the
/// start refuses with `durable_commit` and names the role.
#[tokio::test]
async fn a_later_session_that_commits_without_waiting_for_the_disk_refuses_the_start() {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    later_worker_sessions_without_disk(&deployment, 2).await;
    let engine = deployment.refused("durable_commit").await;
    assert_names(&engine, WORKER_ROLE);
}

/// Once the engine serves, every session of the worker role it opens commits without waiting for
/// the disk, and the worker role's sessions are ended. The engine hands none of the new sessions
/// out: it logs an error that names the role for each, and the chain reader, which cannot start
/// again without one, raises `reader_restarted`.
#[tokio::test]
async fn a_session_opened_while_the_engine_serves_that_commits_without_waiting_is_never_used() {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let (engine, _) = deployment.start().await;
    deployment.wait_stored_head().await;
    later_worker_sessions_without_disk(&deployment, 0).await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE usename = $1 AND datname = current_database()",
    )
    .bind(WORKER_ROLE)
    .execute(&deployment.db.superuser)
    .await
    .expect("terminate");

    let refused = engine
        .wait_for(SOON, |event| field(event, "message") == NOT_DURABLE_MESSAGE)
        .await;
    assert_eq!(refused["level"], "ERROR", "{refused}");
    assert_eq!(field(&refused, "role"), WORKER_ROLE, "{refused}");
    assert!(
        field(&refused, "reason").contains("synchronous_commit"),
        "{refused}"
    );
    let restarted = engine.wait_alert(SOON, "reader_restarted").await;
    assert_eq!(restarted["level"], "ERROR");
    deployment.stop(engine).await;
}

/// Makes a login event trigger set `synchronous_commit` off in the first `n` sessions of the
/// worker role only: later sessions read `on`.
async fn first_worker_sessions_without_disk(deployment: &Deployment, n: u32) {
    deployment
        .db
        .execute(&format!(
            "CREATE TABLE public.first_worker_logins (n bigint GENERATED ALWAYS AS IDENTITY); \
             CREATE FUNCTION public.first_without_disk() RETURNS event_trigger \
                 LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public AS $$ \
             BEGIN \
                 IF session_user = '{WORKER_ROLE}' THEN \
                     INSERT INTO public.first_worker_logins DEFAULT VALUES; \
                     IF (SELECT count(*) FROM public.first_worker_logins) <= {n} THEN \
                         PERFORM set_config('synchronous_commit', 'off', false); \
                     END IF; \
                 END IF; \
             END $$; \
             CREATE EVENT TRIGGER first_without_disk ON login \
                 EXECUTE FUNCTION public.first_without_disk()"
        ))
        .await;
}

/// The worker role's first session commits without waiting for the disk, and the engine closes
/// it and opens one that reads `on`. No checkout contract row is in use, so the start refuses
/// later for that: the last event names `checkout_contract`, not `durable_commit`.
#[tokio::test]
async fn a_closed_session_that_commits_without_waiting_leaves_a_later_refusal_its_own_check() {
    let deployment = Deployment::new().await;
    first_worker_sessions_without_disk(&deployment, 1).await;
    let engine = deployment.refused("checkout_contract").await;
    assert!(
        engine
            .events()
            .iter()
            .any(|event| field(event, "message") == NOT_DURABLE_MESSAGE),
        "no session read off"
    );
}

/// The message of the error event of a new connection whose read-back statement failed.
const UNREAD_MESSAGE: &str = "reading synchronous_commit of a new database connection failed; the \
                              engine closes it and hands it to no request or step";

/// The text of the error that the read-back statement of every worker session raises.
const UNREAD_ERROR: &str = "current_setting is out of order";

/// Every session of the worker role finds, first on its `search_path`, a `current_setting` that
/// raises `UNREAD_ERROR`, so the engine's read-back statement fails, as it does while the server
/// restarts. The start refuses with `database` as a connection that never came, and logs each
/// failed statement as a database error of the role, never as a setting that reads another value.
#[tokio::test]
async fn a_failed_read_back_statement_is_a_database_error() {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    deployment
        .db
        .execute(&format!(
            "CREATE SCHEMA unread; \
             CREATE FUNCTION unread.current_setting(text) RETURNS text LANGUAGE plpgsql AS $$ \
             BEGIN RAISE EXCEPTION '{UNREAD_ERROR}'; END $$; \
             GRANT USAGE ON SCHEMA unread TO {WORKER_ROLE}; \
             CREATE FUNCTION public.unread_setting() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
             BEGIN \
                 IF session_user = '{WORKER_ROLE}' THEN \
                     PERFORM set_config('search_path', 'unread, pg_catalog', false); \
                 END IF; \
             END $$; \
             CREATE EVENT TRIGGER unread_setting ON login \
                 EXECUTE FUNCTION public.unread_setting()"
        ))
        .await;
    let engine = deployment.refused("database").await;
    let events = engine.events();
    let unread = events
        .iter()
        .find(|event| field(event, "message") == UNREAD_MESSAGE)
        .expect("an error event of the failed read-back statement");
    assert_eq!(unread["level"], "ERROR", "{unread}");
    assert_eq!(field(unread, "role"), WORKER_ROLE, "{unread}");
    assert!(field(unread, "reason").contains(UNREAD_ERROR), "{unread}");
    assert!(
        !events
            .iter()
            .any(|event| field(event, "message") == NOT_DURABLE_MESSAGE),
        "a failed statement was logged as a setting that reads another value"
    );
    let last = events.last().expect("event");
    assert!(field(last, "reason").contains(WORKER_ROLE), "{last}");
}
