//! Each start check refuses alone: every other setting, row, and answer is right, the engine exits
//! with failure, its last event names the check, and it never listens. Where one test tries
//! several cases, it writes each case on standard error before it tries it, so a failure names it.

use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{Address, B256};
use alloy_signer_local::PrivateKeySigner;
use honist_chain::REFETCH_WINDOW_BLOCKS;
use hyper::StatusCode;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::Instant;
use url::Url;

use crate::support::checkout::{self, Contract, EIGHTEEN_DECIMALS_CODE};
use crate::support::engine::{field, run_to_end};
use crate::support::hook::Hook;
use crate::support::proxy::{Behavior, Fault, Proxy, Read};
use crate::support::{CHAIN, Deployment, SOON};

/// Base's chain id, which a provider of the wrong network reports.
const BASE: &str = "0x2105";
/// Longer than the engine waits for one provider call (`honist_chain::PROVIDER_CALL_TIMEOUT`).
const BEYOND_CALL_TIMEOUT: Duration = Duration::from_secs(4);
/// The bytes of one ABI word.
const WORD_BYTES: usize = 32;
/// The hex digits of one byte.
const HEX_DIGITS_PER_BYTE: usize = 2;
/// The length of `0x`.
const PREFIX: usize = 2;
/// The length of `0x` and the hex digits of one byte.
const PREFIX_AND_ONE_BYTE: usize = PREFIX + HEX_DIGITS_PER_BYTE;

/// The most blocks `https://sepolia.base.org` lets one `eth_getLogs` request span (measured on
/// 2026-12-17).
const NARROW_LOG_RANGE: u64 = 200;

/// A JSON-RPC block number in hex.
fn block_of(value: &Value) -> u64 {
    u64::from_str_radix(value.as_str().expect("hex").trim_start_matches("0x"), 16).expect("hex")
}

/// How many blocks the range of an `eth_getLogs` request's params spans.
fn log_range(params: &Value) -> u64 {
    block_of(&params[0]["toBlock"]) + 1 - block_of(&params[0]["fromBlock"])
}

/// A deployment whose checkout contract row is in use: every check passes.
async fn ready() -> Deployment {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    deployment
}

/// Changes the last hex digit of a hex string.
fn flip_last(value: &mut Value) {
    let mut text = value.as_str().expect("hex").to_owned();
    let last = text.pop().expect("a digit");
    text.push(if last == '0' { '1' } else { '0' });
    *value = json!(text);
}

/// A 32-byte ABI word that holds `value`, in hex.
fn word_hex(value: u64) -> String {
    format!("0x{value:064x}")
}

/// A 32-byte ABI word that holds `value`.
fn word(value: u64) -> Value {
    json!(word_hex(value))
}

fn on_both(deployment: &Deployment, change: impl Fn(&Proxy)) {
    for (_, proxy) in deployment.proxies() {
        change(proxy);
    }
}

/// Each provider in turn answers `read` wrong while the other answers right, and the start
/// refuses with the read's check.
async fn either_provider_answers_wrong(read: Read, wrong: fn(&mut Value)) -> Deployment {
    let deployment = ready().await;
    for (name, proxy) in deployment.proxies() {
        eprintln!("the {name} provider answers {read:?} wrong");
        proxy.rewrite_read(read, wrong);
        deployment.refused(read.check()).await;
        proxy.set(Behavior::Pass);
    }
    deployment
}

mod providers {
    use super::*;

    /// Every way a provider fails a call: no answer, an HTTP error status, a JSON-RPC error
    /// answer, and an answer later than the engine waits.
    const FAULTS: [Fault; 4] = [
        Fault::Drop,
        Fault::Status(StatusCode::INTERNAL_SERVER_ERROR),
        Fault::ErrorAnswer,
        Fault::Delay(BEYOND_CALL_TIMEOUT),
    ];

    /// Each provider in turn fails `read` in each way of `FAULTS` while the other answers, and
    /// the start refuses with the read's check.
    async fn every_failure_of(read: Read) {
        let deployment = ready().await;
        for (name, proxy) in deployment.proxies() {
            for fault in FAULTS {
                eprintln!("the {name} provider gives {fault:?} to {read:?}");
                proxy.fail(read, fault);
                deployment.refused(read.check()).await;
            }
            proxy.set(Behavior::Pass);
        }
    }

    #[tokio::test]
    async fn every_failure_of_the_chain_id() {
        every_failure_of(Read::ChainId).await;
    }

    #[tokio::test]
    async fn every_failure_of_the_log_window() {
        every_failure_of(Read::LogWindow).await;
    }

    /// Each provider in turn refuses an `eth_getLogs` request over more than
    /// `NARROW_LOG_RANGE` blocks, as `https://sepolia.base.org` does, while the other answers: the
    /// start refuses with `log_window`, and the reason names that provider. Two providers that
    /// answer only a request over exactly `REFETCH_WINDOW_BLOCKS` blocks, the window of the chain
    /// reader's second fetch, let the engine start.
    #[tokio::test]
    async fn a_provider_that_refuses_the_log_window() {
        let deployment = ready().await;
        deployment.anvil.mine(REFETCH_WINDOW_BLOCKS).await;
        for (name, proxy) in deployment.proxies() {
            eprintln!("the {name} provider refuses a range above {NARROW_LOG_RANGE} blocks");
            proxy.set(Behavior::Faulty(Arc::new(|method, params| {
                (Read::LogWindow.is(method, params) && log_range(params) > NARROW_LOG_RANGE)
                    .then_some(Fault::ErrorAnswer)
            })));
            let engine = deployment.refused("log_window").await;
            let last = engine.events().pop().expect("event");
            assert!(field(&last, "reason").contains(name), "{last}");
            proxy.set(Behavior::Pass);
        }
        for (_, proxy) in deployment.proxies() {
            proxy.set(Behavior::Faulty(Arc::new(|method, params| {
                (Read::LogWindow.is(method, params) && log_range(params) != REFETCH_WINDOW_BLOCKS)
                    .then_some(Fault::ErrorAnswer)
            })));
        }
        let (engine, _) = deployment.start().await;
        deployment.stop(engine).await;
    }

    #[tokio::test]
    async fn every_failure_of_decimals() {
        every_failure_of(Read::Decimals).await;
    }

    #[tokio::test]
    async fn every_failure_of_retired() {
        every_failure_of(Read::Retired).await;
    }

    #[tokio::test]
    async fn every_failure_of_signer() {
        every_failure_of(Read::Signer).await;
    }

    #[tokio::test]
    async fn every_failure_of_hash_order_terms() {
        every_failure_of(Read::Digest).await;
    }

    #[tokio::test]
    async fn every_failure_of_the_code() {
        every_failure_of(Read::Code).await;
    }

    #[tokio::test]
    async fn every_failure_of_the_receiver_check_lifetime() {
        every_failure_of(Read::ReceiverCheckLifetime).await;
    }

    #[tokio::test]
    async fn every_failure_of_hash_receiver_check() {
        every_failure_of(Read::ReceiverCheckDigest).await;
    }

    #[tokio::test]
    async fn the_refusal_names_how_the_provider_failed() {
        let deployment = ready().await;
        let status = StatusCode::SERVICE_UNAVAILABLE;
        for (fault, named) in [
            (
                Fault::Status(status),
                format!("an answer with HTTP status {}", status.as_u16()),
            ),
            (Fault::ErrorAnswer, "a JSON-RPC error answer".to_owned()),
            (
                Fault::Delay(BEYOND_CALL_TIMEOUT),
                "no answer within".to_owned(),
            ),
        ] {
            deployment.primary.fail(Read::Decimals, fault);
            let engine = deployment.refused("token_decimals").await;
            let last = engine.events().pop().expect("event");
            assert!(field(&last, "reason").contains(&named), "{fault:?}: {last}");
        }
    }

    /// `RPC_URL_SECONDARY` names the primary's scheme, host, and port: `honist run` and `honist
    /// contract add` refuse with the check `providers`, whatever the path, query, fragment, or
    /// user name, and store nothing. A secondary that differs from the primary only in the port
    /// is another provider, and the engine starts.
    #[tokio::test]
    async fn provider_addresses_of_one_origin() {
        let mut deployment = ready().await;
        let primary: Url = deployment.setting("RPC_URL_PRIMARY").parse().expect("url");
        let with = |change: &dyn Fn(&mut Url)| {
            let mut url = primary.clone();
            change(&mut url);
            url.to_string()
        };
        let path = format!("/{}", deployment.markers.new_marker());
        let query = format!("apikey={}", deployment.markers.new_marker());
        let user = deployment.markers.new_marker();
        let spellings = [
            ("identical", primary.to_string()),
            (
                "a / before the query",
                with(&|url| url.set_path(&format!("{}/", primary.path()))),
            ),
            ("an empty fragment", format!("{primary}#")),
            ("a & at the end of the query", format!("{primary}&")),
            ("another path", with(&|url| url.set_path(&path))),
            ("another query", with(&|url| url.set_query(Some(&query)))),
            (
                "another user name",
                with(&|url| url.set_username(&user).expect("user name")),
            ),
        ];
        let add = Deployment::add_args(&deployment.contract);
        let add: Vec<&str> = add.iter().map(String::as_str).collect();
        let rows = deployment.rows().await;
        for (name, secondary) in spellings {
            eprintln!("a secondary of the primary's origin: {name}");
            deployment.set("RPC_URL_SECONDARY", &secondary);
            deployment.refused("providers").await;
            deployment.fails(&add, "providers").await;
            assert_eq!(deployment.rows().await, rows, "{name}");
        }

        eprintln!("a secondary that differs from the primary only in the port");
        let port = deployment.secondary.port;
        let secondary = with(&|url| url.set_port(Some(port)).expect("port"));
        deployment.set("RPC_URL_SECONDARY", &secondary);
        let (engine, _) = deployment.start().await;
        deployment.stop(engine).await;
    }

    #[tokio::test]
    async fn both_providers_on_another_chain() {
        let deployment = ready().await;
        on_both(&deployment, |proxy| {
            proxy.rewrite("eth_chainId", |_, result| *result = json!(BASE));
        });
        deployment.refused("chain_id").await;
    }

    #[tokio::test]
    async fn one_provider_on_another_chain() {
        either_provider_answers_wrong(Read::ChainId, |result| *result = json!(BASE)).await;
    }

    #[tokio::test]
    async fn a_provider_that_fails_a_later_check() {
        let deployment = ready().await;
        deployment.secondary.rewrite("eth_getCode", |_, result| {
            *result = Value::Null;
        });
        deployment.refused("contract_code_hash").await;
    }
}

/// A wrong answer of an `eth_call` read, made from the read's right answer in hex.
type WrongAnswer = fn(&str) -> String;

/// Answers that are not one word that the type of an `eth_call` read takes, each with its name.
fn not_one_word() -> [(&'static str, WrongAnswer); 10] {
    [
        ("an empty answer", |_| "0x".to_owned()),
        ("31 bytes", |hex| {
            hex[..hex.len() - HEX_DIGITS_PER_BYTE].to_owned()
        }),
        ("one extra byte", |hex| format!("{hex}00")),
        ("one extra byte that is not zero", |hex| format!("{hex}ff")),
        ("one extra word", |hex| {
            format!("{hex}{}", "00".repeat(WORD_BYTES))
        }),
        ("the right word twice", |hex| {
            format!("{hex}{}", &hex[PREFIX..])
        }),
        ("a zero word, then the right word", |hex| {
            format!("0x{}{}", "00".repeat(WORD_BYTES), &hex[PREFIX..])
        }),
        ("two extra words", |hex| {
            format!("{hex}{}", "00".repeat(2 * WORD_BYTES))
        }),
        ("a high byte that is not zero", |hex| {
            format!("0x01{}", &hex[PREFIX_AND_ONE_BYTE..])
        }),
        ("text that is not hex", |_| "0xzz".to_owned()),
    ]
}

mod answers {
    use super::*;

    /// anvil's own chain id, which a provider that answers with a JSON number reports.
    const ANVIL_CHAIN: u64 = 31337;

    /// The providers that answer wrong in each case: both, so no disagreement between them
    /// refuses the start, and each one alone while the other answers right.
    const WHO_ANSWERS_WRONG: [&[&str]; 3] =
        [&["primary", "secondary"], &["primary"], &["secondary"]];

    /// The providers `who` names answer `read` with `answer` of the right answer, the other one
    /// answers right, and the start refuses with the read's check.
    async fn answer(
        deployment: &Deployment,
        read: Read,
        who: &[&str],
        shape: &str,
        answer: impl Fn(&str) -> String + Clone + Send + Sync + 'static,
    ) {
        eprintln!("{who:?} answer {read:?} with {shape}");
        for (name, proxy) in deployment.proxies() {
            if who.contains(&name) {
                let answer = answer.clone();
                proxy.rewrite_read(read, move |result| {
                    *result = json!(answer(result.as_str().expect("hex")));
                });
            }
        }
        deployment.refused(read.check()).await;
        on_both(deployment, |proxy| proxy.set(Behavior::Pass));
    }

    /// Every answer of `not_one_word`, and `out_of_range`, a word outside the read's type, from
    /// both providers and from each one alone, refuses the start.
    async fn answers_that_are_not_one_word(read: Read, out_of_range: Option<String>) {
        let deployment = ready().await;
        for who in WHO_ANSWERS_WRONG {
            for (shape, wrong) in not_one_word() {
                answer(&deployment, read, who, shape, wrong).await;
            }
            if let Some(value) = &out_of_range {
                let value = value.clone();
                answer(
                    &deployment,
                    read,
                    who,
                    "a value out of its type's range",
                    move |_: &str| value.clone(),
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn decimals_answers_that_are_not_one_word() {
        let above_uint8 = u64::from(u8::MAX) + 1;
        answers_that_are_not_one_word(Read::Decimals, Some(word_hex(above_uint8))).await;
    }

    #[tokio::test]
    async fn retired_answers_that_are_not_one_word() {
        let neither_true_nor_false = 2;
        answers_that_are_not_one_word(Read::Retired, Some(word_hex(neither_true_nor_false))).await;
    }

    #[tokio::test]
    async fn signer_answers_that_are_not_one_word() {
        let above_an_address = format!("0x{}", "ff".repeat(WORD_BYTES));
        answers_that_are_not_one_word(Read::Signer, Some(above_an_address)).await;
    }

    #[tokio::test]
    async fn hash_order_terms_answers_that_are_not_one_word() {
        answers_that_are_not_one_word(Read::Digest, None).await;
    }

    #[tokio::test]
    async fn receiver_check_lifetime_answers_that_are_not_one_word() {
        let above_uint64 = format!("0x{:0>64}", format!("1{}", "0".repeat(16)));
        answers_that_are_not_one_word(Read::ReceiverCheckLifetime, Some(above_uint64)).await;
    }

    #[tokio::test]
    async fn hash_receiver_check_answers_that_are_not_one_word() {
        answers_that_are_not_one_word(Read::ReceiverCheckDigest, None).await;
    }

    #[tokio::test]
    async fn chain_id_answers_that_do_not_decode() {
        let deployment = ready().await;
        for (shape, answer) in [
            ("an empty quantity", json!("0x")),
            ("text that is not hex", json!("zz")),
            ("a JSON number", json!(ANVIL_CHAIN)),
            (
                "a quantity longer than 64 bits",
                json!(format!("0x{:020x}", ANVIL_CHAIN)),
            ),
        ] {
            eprintln!("both providers answer the chain id with {shape}");
            on_both(&deployment, |proxy| {
                let answer = answer.clone();
                proxy.rewrite_read(Read::ChainId, move |result| *result = answer.clone());
            });
            deployment.refused("chain_id").await;
            on_both(&deployment, |proxy| proxy.set(Behavior::Pass));
        }
    }
}

mod database {
    use crate::support::RoleChange;

    use super::*;

    /// The superuser of the test server, as `just db-up` makes it.
    const SUPERUSER: &str = "postgres";
    /// The two roles the engine runs as.
    const RUN_TIME_ROLES: [&str; 2] = ["honist_http", "honist_worker"];
    /// A role Postgres defines on every server, which holds no right in a database of its own.
    const PREDEFINED_ROLE: &str = "pg_read_all_stats";
    /// `honist run`'s `DATABASE_CONNECT_TIMEOUT`, and the rest of a start, with room for a
    /// machine that runs other tests.
    const DATABASE_START_LIMIT: Duration = Duration::from_secs(15);

    /// Makes this test's own role `group`, runs `grants`, and drops the role and its rights in
    /// this database when the returned value is dropped.
    async fn own_group(deployment: &Deployment, group: &str, grants: &str) -> RoleChange {
        deployment
            .db
            .change_roles(
                &format!("CREATE ROLE {group} NOLOGIN; {grants}"),
                &format!("DROP OWNED BY {group}; DROP ROLE {group}"),
            )
            .await
    }

    #[tokio::test]
    async fn an_http_role_that_can_create_a_table() {
        let deployment = ready().await;
        deployment
            .db
            .execute("GRANT CREATE ON SCHEMA public TO honist_http")
            .await;
        deployment.refused("database_roles").await;
    }

    #[tokio::test]
    async fn an_http_role_that_can_create_a_schema() {
        let deployment = ready().await;
        let name = deployment.db.name.clone();
        deployment
            .db
            .execute(&format!("GRANT CREATE ON DATABASE {name} TO honist_http"))
            .await;
        deployment.refused("database_roles").await;
    }

    #[tokio::test]
    async fn a_worker_role_that_can_create_a_temporary_table() {
        let deployment = ready().await;
        let name = deployment.db.name.clone();
        deployment
            .db
            .execute(&format!(
                "GRANT TEMPORARY ON DATABASE {name} TO honist_worker"
            ))
            .await;
        deployment.refused("database_roles").await;
    }

    #[tokio::test]
    async fn a_worker_role_that_can_create_a_function() {
        let deployment = ready().await;
        deployment.db.execute("CREATE SCHEMA scratch").await;
        deployment
            .db
            .execute("GRANT CREATE ON SCHEMA scratch TO honist_worker")
            .await;
        deployment.refused("database_roles").await;
    }

    #[tokio::test]
    async fn every_role_can_create_a_table() {
        let deployment = ready().await;
        deployment
            .db
            .execute("GRANT CREATE ON SCHEMA public TO PUBLIC")
            .await;
        deployment.refused("database_roles").await;
    }

    #[tokio::test]
    async fn a_schema_the_worker_role_owns() {
        let deployment = ready().await;
        deployment
            .db
            .execute("CREATE SCHEMA owned AUTHORIZATION honist_worker")
            .await;
        deployment.refused("database_roles").await;
    }

    #[tokio::test]
    async fn a_schema_the_http_role_owns() {
        let deployment = ready().await;
        deployment
            .db
            .execute("CREATE SCHEMA owned AUTHORIZATION honist_http")
            .await;
        deployment.refused("database_roles").await;
    }

    #[tokio::test]
    async fn a_worker_role_that_inherits_a_group_that_can_create_a_table() {
        let deployment = ready().await;
        let group = deployment.db.own_role("group");
        let _group = own_group(
            &deployment,
            &group,
            &format!("GRANT CREATE ON SCHEMA public TO {group}; GRANT {group} TO honist_worker"),
        )
        .await;
        deployment.refused("database_roles").await;
    }

    /// `has_schema_privilege` of the HTTP role itself counts only the rights it inherits, and one
    /// `SET ROLE` gives it the group's.
    #[tokio::test]
    async fn an_http_role_that_may_only_set_role_to_a_group_that_can_create_a_table() {
        let deployment = ready().await;
        let group = deployment.db.own_role("group");
        let _group = own_group(
            &deployment,
            &group,
            &format!(
                "GRANT CREATE ON SCHEMA public TO {group}; \
                 GRANT {group} TO honist_http WITH INHERIT FALSE, SET TRUE"
            ),
        )
        .await;
        deployment.refused("database_roles").await;
    }

    #[tokio::test]
    async fn a_worker_role_that_may_only_set_role_to_a_group_that_can_create_a_table() {
        let deployment = ready().await;
        let group = deployment.db.own_role("group");
        let _group = own_group(
            &deployment,
            &group,
            &format!(
                "GRANT CREATE ON SCHEMA public TO {group}; \
                 GRANT {group} TO honist_worker WITH INHERIT FALSE, SET TRUE"
            ),
        )
        .await;
        deployment.refused("database_roles").await;
    }

    /// The HTTP role may `SET ROLE` to `outer`, which may `SET ROLE` to `inner`, which can create
    /// a table; neither membership passes rights on.
    #[tokio::test]
    async fn an_http_role_two_groups_away_from_a_group_that_can_create_a_table() {
        let deployment = ready().await;
        let inner = deployment.db.own_role("inner");
        let outer = deployment.db.own_role("outer");
        let _inner = own_group(
            &deployment,
            &inner,
            &format!("GRANT CREATE ON SCHEMA public TO {inner}"),
        )
        .await;
        let _outer = own_group(
            &deployment,
            &outer,
            &format!(
                "GRANT {inner} TO {outer} WITH INHERIT FALSE, SET TRUE; \
                 GRANT {outer} TO honist_http WITH INHERIT FALSE, SET TRUE"
            ),
        )
        .await;
        deployment.refused("database_roles").await;
    }

    /// A membership with `ADMIN OPTION` only passes no right on and allows no `SET ROLE`, but the
    /// run-time role may grant the group to itself.
    #[tokio::test]
    async fn run_time_roles_with_admin_option_only_on_a_group_that_can_create_a_table() {
        let deployment = ready().await;
        for run_time in RUN_TIME_ROLES {
            eprintln!("{run_time} holds ADMIN OPTION only on a group that can create a table");
            let group = deployment.db.own_role("group");
            let _group = own_group(
                &deployment,
                &group,
                &format!(
                    "GRANT CREATE ON SCHEMA public TO {group}; \
                     GRANT {group} TO {run_time} WITH ADMIN OPTION, INHERIT FALSE, SET FALSE"
                ),
            )
            .await;
            deployment.refused("database_roles").await;
        }
    }

    /// The run-time role is a member of `top`, a member of `middle`, a member of `bottom`, and
    /// only `bottom` can create a table, for each way of holding the three memberships.
    #[tokio::test]
    async fn run_time_roles_three_groups_away_from_a_group_that_can_create_a_table() {
        let deployment = ready().await;
        let set_only = "WITH INHERIT FALSE, SET TRUE";
        let admin_only = "WITH ADMIN OPTION, INHERIT FALSE, SET FALSE";
        for (case, to_run_time, to_top, to_middle) in [
            ("every membership inherits", "", "", ""),
            (
                "SET ROLE only at the top and at the bottom",
                set_only,
                "",
                set_only,
            ),
            ("ADMIN OPTION only in the middle", "", admin_only, ""),
        ] {
            for run_time in RUN_TIME_ROLES {
                eprintln!("{run_time}, three groups deep: {case}");
                let bottom = deployment.db.own_role("bottom");
                let middle = deployment.db.own_role("middle");
                let top = deployment.db.own_role("top");
                let _bottom = own_group(
                    &deployment,
                    &bottom,
                    &format!("GRANT CREATE ON SCHEMA public TO {bottom}"),
                )
                .await;
                let _middle = own_group(
                    &deployment,
                    &middle,
                    &format!("GRANT {bottom} TO {middle} {to_middle}"),
                )
                .await;
                let _top = own_group(
                    &deployment,
                    &top,
                    &format!(
                        "GRANT {middle} TO {top} {to_top}; GRANT {top} TO {run_time} {to_run_time}"
                    ),
                )
                .await;
                deployment.refused("database_roles").await;
            }
        }
    }

    /// Rights that reach the run-time roles through `PUBLIC`, and a right in a schema other than
    /// `public`.
    #[tokio::test]
    async fn rights_granted_to_public_or_in_another_schema() {
        let deployment = ready().await;
        let name = deployment.db.name.clone();
        for (case, apply, revert) in [
            (
                "CREATE on the database to PUBLIC",
                format!("GRANT CREATE ON DATABASE {name} TO PUBLIC"),
                format!("REVOKE CREATE ON DATABASE {name} FROM PUBLIC"),
            ),
            (
                "TEMPORARY on the database to PUBLIC",
                format!("GRANT TEMPORARY ON DATABASE {name} TO PUBLIC"),
                format!("REVOKE TEMPORARY ON DATABASE {name} FROM PUBLIC"),
            ),
            (
                "CREATE on another schema to PUBLIC",
                "CREATE SCHEMA other; GRANT CREATE ON SCHEMA other TO PUBLIC".to_owned(),
                "DROP SCHEMA other".to_owned(),
            ),
            (
                "CREATE on another schema to the HTTP role",
                "CREATE SCHEMA other; GRANT CREATE ON SCHEMA other TO honist_http".to_owned(),
                "DROP SCHEMA other".to_owned(),
            ),
        ] {
            eprintln!("{case}");
            let _change = deployment.db.change_roles(&apply, &revert).await;
            deployment.refused("database_roles").await;
        }
    }

    #[tokio::test]
    async fn a_schema_a_group_of_a_run_time_role_owns() {
        let deployment = ready().await;
        for run_time in RUN_TIME_ROLES {
            eprintln!("{run_time} inherits a group that owns a schema");
            let group = deployment.db.own_role("group");
            let _group = own_group(
                &deployment,
                &group,
                &format!("CREATE SCHEMA owned AUTHORIZATION {group}; GRANT {group} TO {run_time}"),
            )
            .await;
            deployment.refused("database_roles").await;
        }
    }

    /// The owner of a database may create schemas in it whatever its grants say.
    #[tokio::test]
    async fn an_http_role_that_owns_the_database() {
        let deployment = ready().await;
        let name = deployment.db.name.clone();
        deployment
            .db
            .execute(&format!("ALTER DATABASE {name} OWNER TO honist_http"))
            .await;
        deployment.refused("database_roles").await;
    }

    /// A predefined role is held to the rules as any other role: here the HTTP role may
    /// `SET ROLE` to `pg_read_all_stats`, which can create a table in this database.
    #[tokio::test]
    async fn an_http_role_that_may_only_set_role_to_a_predefined_role_that_can_create_a_table() {
        let deployment = ready().await;
        let _change = deployment
            .db
            .change_roles(
                &format!(
                    "GRANT CREATE ON SCHEMA public TO {PREDEFINED_ROLE}; \
                     GRANT {PREDEFINED_ROLE} TO honist_http WITH INHERIT FALSE, SET TRUE"
                ),
                &format!(
                    "REVOKE {PREDEFINED_ROLE} FROM honist_http; \
                     REVOKE CREATE ON SCHEMA public FROM {PREDEFINED_ROLE}"
                ),
            )
            .await;
        deployment.refused("database_roles").await;
    }

    /// Changes that hold for every database on the server: to `honist_http` and `honist_worker`
    /// themselves, and memberships in a superuser role, in a role that bypasses row-level
    /// security, and in a role that can create roles or databases or start replication. The test runs alone (`Deployment::alone`), and each change is undone before the
    /// next case and before any other test starts.
    #[tokio::test]
    async fn roles_changed_for_the_whole_server() {
        let deployment = Deployment::alone().await;
        deployment.add_row_in_use(&deployment.contract).await;
        let group = deployment.db.own_role("group");
        let drop_group = format!("DROP ROLE IF EXISTS {group}");
        let set_role_only = "WITH INHERIT FALSE, SET TRUE";
        for (case, apply, revert) in [
            (
                "an http role that bypasses row-level security",
                "ALTER ROLE honist_http BYPASSRLS".to_owned(),
                "ALTER ROLE honist_http NOBYPASSRLS".to_owned(),
            ),
            (
                "a worker role that does not bypass row-level security",
                "ALTER ROLE honist_worker NOBYPASSRLS".to_owned(),
                "ALTER ROLE honist_worker BYPASSRLS".to_owned(),
            ),
            (
                "a worker role that is a superuser",
                "ALTER ROLE honist_worker SUPERUSER".to_owned(),
                "ALTER ROLE honist_worker NOSUPERUSER".to_owned(),
            ),
            (
                "an http role that may only SET ROLE to a superuser",
                format!(
                    "CREATE ROLE {group} NOLOGIN SUPERUSER; \
                     GRANT {group} TO honist_http {set_role_only}"
                ),
                drop_group.clone(),
            ),
            (
                "a worker role that may only SET ROLE to a superuser",
                format!(
                    "CREATE ROLE {group} NOLOGIN SUPERUSER; \
                     GRANT {group} TO honist_worker {set_role_only}"
                ),
                drop_group.clone(),
            ),
            (
                "an http role that may only SET ROLE to a role that bypasses row-level security",
                format!(
                    "CREATE ROLE {group} NOLOGIN BYPASSRLS; \
                     GRANT {group} TO honist_http {set_role_only}"
                ),
                drop_group.clone(),
            ),
            (
                "an http role that can create roles",
                "ALTER ROLE honist_http CREATEROLE".to_owned(),
                "ALTER ROLE honist_http NOCREATEROLE".to_owned(),
            ),
            (
                "a worker role that can create databases",
                "ALTER ROLE honist_worker CREATEDB".to_owned(),
                "ALTER ROLE honist_worker NOCREATEDB".to_owned(),
            ),
            (
                "a worker role that can start replication",
                "ALTER ROLE honist_worker REPLICATION".to_owned(),
                "ALTER ROLE honist_worker NOREPLICATION".to_owned(),
            ),
            (
                "a worker role in a group that can create roles",
                format!("CREATE ROLE {group} NOLOGIN CREATEROLE; GRANT {group} TO honist_worker"),
                drop_group.clone(),
            ),
            (
                "an http role that may only SET ROLE to a role that can create databases",
                format!(
                    "CREATE ROLE {group} NOLOGIN CREATEDB; \
                     GRANT {group} TO honist_http {set_role_only}"
                ),
                drop_group.clone(),
            ),
            (
                "an http role in a group that can start replication",
                format!("CREATE ROLE {group} NOLOGIN REPLICATION; GRANT {group} TO honist_http"),
                drop_group.clone(),
            ),
        ] {
            eprintln!("{case}");
            let _change = deployment.db.change_roles(&apply, &revert).await;
            deployment.refused("database_roles").await;
        }
    }

    #[tokio::test]
    async fn a_worker_role_at_another_isolation_level() {
        let deployment = ready().await;
        let name = deployment.db.name.clone();
        deployment
            .db
            .execute(&format!(
                "ALTER ROLE honist_worker IN DATABASE {name} \
                 SET default_transaction_isolation = 'repeatable read'"
            ))
            .await;
        deployment.refused("database_isolation").await;
    }

    #[tokio::test]
    async fn an_http_role_at_another_isolation_level() {
        let deployment = ready().await;
        let name = deployment.db.name.clone();
        deployment
            .db
            .execute(&format!(
                "ALTER ROLE honist_http IN DATABASE {name} \
                 SET default_transaction_isolation = 'serializable'"
            ))
            .await;
        deployment.refused("database_isolation").await;
    }

    #[tokio::test]
    async fn a_database_at_another_isolation_level() {
        let deployment = ready().await;
        let name = deployment.db.name.clone();
        deployment
            .db
            .execute(&format!(
                "ALTER DATABASE {name} SET default_transaction_isolation = 'serializable'"
            ))
            .await;
        deployment.refused("database_isolation").await;
    }

    /// The check asks for `read committed` by name: a session that reports `read uncommitted`,
    /// which Postgres runs as READ COMMITTED, is refused too.
    #[tokio::test]
    async fn a_database_at_read_uncommitted() {
        let deployment = ready().await;
        let name = deployment.db.name.clone();
        deployment
            .db
            .execute(&format!(
                "ALTER DATABASE {name} SET default_transaction_isolation = 'read uncommitted'"
            ))
            .await;
        deployment.refused("database_isolation").await;
    }

    #[tokio::test]
    async fn an_http_url_that_sets_another_isolation_level() {
        let mut deployment = ready().await;
        let http = format!(
            "{}&options=-c%20default_transaction_isolation%3Dserializable",
            deployment.setting("DATABASE_URL_HTTP")
        );
        deployment.set("DATABASE_URL_HTTP", &http);
        deployment.refused("database_isolation").await;
    }

    #[tokio::test]
    async fn urls_that_log_in_as_another_role() {
        let mut deployment = ready().await;
        for (variable, role) in [
            ("DATABASE_URL_HTTP", "honist_worker"),
            ("DATABASE_URL_WORKER", "honist_http"),
            ("DATABASE_URL_HTTP", "honist_owner"),
            ("DATABASE_URL_WORKER", "honist_owner"),
            ("DATABASE_URL_HTTP", SUPERUSER),
            ("DATABASE_URL_WORKER", SUPERUSER),
        ] {
            eprintln!("{variable} logs in as {role}");
            let right = deployment.setting(variable).to_owned();
            let password = deployment.markers.new_marker();
            let url = deployment.db.url(role, &password);
            deployment.set(variable, &url);
            deployment.refused("database_roles").await;
            deployment.set(variable, &right);
        }
    }

    /// `DATABASE_URL_HTTP` and `DATABASE_URL_WORKER` each reach another database of the same
    /// server, migrated and with every role right: the start refuses before it reads the schema.
    #[tokio::test]
    async fn the_two_roles_in_two_databases_of_one_server() {
        let mut deployment = ready().await;
        let other = deployment.other_database().await;
        for variable in ["DATABASE_URL_HTTP", "DATABASE_URL_WORKER"] {
            eprintln!("{variable} reaches the other database");
            let right = deployment.setting(variable).to_owned();
            let role = if variable == "DATABASE_URL_HTTP" {
                honist_db::HTTP_ROLE
            } else {
                honist_db::WORKER_ROLE
            };
            let password = deployment.markers.new_marker();
            deployment.set(variable, &other.url(role, &password));
            deployment.refused("same_database").await;
            deployment.set(variable, &right);
        }
    }

    #[tokio::test]
    async fn a_database_that_does_not_exist() {
        let mut deployment = ready().await;
        // The missing database's name is a marker, so a refusal that quotes the server's
        // message, which names the database, fails the marker check.
        let marker = deployment.markers.new_marker();
        let missing = deployment
            .setting("DATABASE_URL_HTTP")
            .replace(&deployment.db.name, &marker);
        deployment.set("DATABASE_URL_HTTP", &missing);
        deployment.refused("database").await;
    }

    #[tokio::test]
    async fn a_database_that_never_answers_ends_the_start_within_its_bound() {
        let mut deployment = ready().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        // Accepts every connection and keeps it open without a byte.
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let password = deployment.markers.new_marker();
        deployment.set(
            "DATABASE_URL_HTTP",
            &format!("postgres://honist_http:{password}@127.0.0.1:{port}/honist"),
        );
        let started = Instant::now();
        deployment.refused("database").await;
        let took = started.elapsed();
        silent.abort();
        assert!(took < DATABASE_START_LIMIT, "the start took {took:?}");
    }
}

mod schema {
    use super::*;

    #[tokio::test]
    async fn a_schema_behind_the_binary() {
        let deployment = ready().await;
        deployment.db.execute("DELETE FROM _sqlx_migrations").await;
        deployment.refused("schema").await;
    }

    #[tokio::test]
    async fn a_migration_of_the_same_version_with_other_contents() {
        let deployment = ready().await;
        deployment
            .db
            .execute("UPDATE _sqlx_migrations SET checksum = '\\x00'")
            .await;
        deployment.refused("schema").await;
    }

    #[tokio::test]
    async fn a_migration_that_failed() {
        let deployment = ready().await;
        deployment
            .db
            .execute("UPDATE _sqlx_migrations SET success = false")
            .await;
        deployment.refused("schema").await;
    }

    #[tokio::test]
    async fn a_migration_the_binary_does_not_know() {
        let deployment = ready().await;
        deployment
            .db
            .execute(
                "INSERT INTO _sqlx_migrations (version, description, success, checksum, \
                 execution_time) VALUES (99990101000000, 'later', true, '\\x00', 0)",
            )
            .await;
        deployment.refused("schema").await;
    }
}

mod token {
    use super::*;

    #[tokio::test]
    async fn a_token_row_with_another_address() {
        let deployment = ready().await;
        deployment
            .db
            .execute("UPDATE tokens SET address = '\\x1111111111111111111111111111111111111111'")
            .await;
        deployment.refused("token").await;
    }

    #[tokio::test]
    async fn a_token_row_with_other_decimals() {
        let deployment = ready().await;
        deployment
            .db
            .execute("UPDATE tokens SET decimals = 18")
            .await;
        deployment.refused("token").await;
    }

    #[tokio::test]
    async fn a_second_token_row() {
        let deployment = ready().await;
        deployment
            .db
            .execute(&format!(
                "INSERT INTO tokens (chain_id, address, decimals) \
                 VALUES ({}, '\\x2222222222222222222222222222222222222222', 6)",
                CHAIN.get()
            ))
            .await;
        deployment.refused("token").await;
    }

    #[tokio::test]
    async fn no_token_row() {
        let deployment = ready().await;
        deployment.db.execute("DELETE FROM tokens").await;
        deployment.refused("token").await;
    }

    #[tokio::test]
    async fn a_token_contract_with_other_decimals() {
        let deployment = ready().await;
        deployment
            .anvil
            .set_code(crate::support::USDC, &EIGHTEEN_DECIMALS_CODE)
            .await;
        deployment.refused("token_decimals").await;
    }

    #[tokio::test]
    async fn one_provider_reads_other_decimals() {
        either_provider_answers_wrong(Read::Decimals, |result| *result = word(18)).await;
    }
}

mod contract {
    use super::*;

    #[tokio::test]
    async fn no_checkout_contract_row() {
        let deployment = Deployment::new().await;
        deployment.refused("checkout_contract").await;
    }

    #[tokio::test]
    async fn only_a_row_that_never_passed_its_checks() {
        let deployment = Deployment::new().await;
        deployment.add_row(&deployment.contract).await;
        deployment.refused("checkout_contract").await;
    }

    #[tokio::test]
    async fn a_contract_with_another_signer() {
        let deployment = Deployment::new().await;
        let other = PrivateKeySigner::random().address();
        let deployed = checkout::deploy_checkout(&deployment.anvil, other).await;
        // The row names the engine's key as the signer, and the contract checks another.
        deployment
            .add_row_in_use(&checkout::with_expected_code_hash(Contract {
                signer: deployment.key.address(),
                ..deployed
            }))
            .await;
        deployment.refused("contract_signer").await;
    }

    #[tokio::test]
    async fn one_provider_reads_another_signer() {
        either_provider_answers_wrong(Read::Signer, |result| *result = word(1)).await;
    }

    #[tokio::test]
    async fn a_contract_that_digests_the_probe_order_otherwise() {
        let deployment = ready().await;
        on_both(&deployment, |proxy| {
            proxy.rewrite_read(Read::Digest, flip_last)
        });
        deployment.refused("contract_terms_digest").await;
    }

    #[tokio::test]
    async fn one_provider_reads_another_digest() {
        either_provider_answers_wrong(Read::Digest, flip_last).await;
    }

    /// `honist_checkout::RECEIVER_CHECK_LIFETIME_SECONDS`, which the contract must hold.
    const RECEIVER_CHECK_LIFETIME_SECONDS: u64 = 120;

    #[tokio::test]
    async fn a_contract_that_takes_a_receiver_check_for_another_lifetime() {
        let deployment = ready().await;
        for lifetime in [
            RECEIVER_CHECK_LIFETIME_SECONDS - 1,
            RECEIVER_CHECK_LIFETIME_SECONDS + 1,
        ] {
            eprintln!("both providers read a receiver check lifetime of {lifetime} s");
            on_both(&deployment, |proxy| {
                proxy.rewrite_read(Read::ReceiverCheckLifetime, move |result| {
                    *result = word(lifetime);
                });
            });
            deployment.refused("contract_receiver_check_lifetime").await;
        }
    }

    #[tokio::test]
    async fn one_provider_reads_another_receiver_check_lifetime() {
        either_provider_answers_wrong(Read::ReceiverCheckLifetime, |result| {
            *result = word(RECEIVER_CHECK_LIFETIME_SECONDS + 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_contract_that_digests_the_probe_receiver_check_otherwise() {
        let deployment = ready().await;
        on_both(&deployment, |proxy| {
            proxy.rewrite_read(Read::ReceiverCheckDigest, flip_last)
        });
        deployment.refused("contract_receiver_check_digest").await;
    }

    #[tokio::test]
    async fn one_provider_reads_another_receiver_check_digest() {
        either_provider_answers_wrong(Read::ReceiverCheckDigest, flip_last).await;
    }

    /// A row in use whose stored code hash is one byte off this release's code hash is refused
    /// before the engine reads the contract.
    #[tokio::test]
    async fn a_stored_code_hash_one_byte_off() {
        let deployment = Deployment::new().await;
        let mut code_hash = deployment.contract.code_hash;
        code_hash.0[B256::len_bytes() - 1] ^= 1;
        deployment
            .add_row_in_use(&Contract {
                code_hash,
                ..deployment.contract
            })
            .await;
        let engine = deployment.refused("checkout_contract").await;
        let last = engine.events().pop().expect("event");
        assert!(field(&last, "reason").contains("code hash"), "{last}");
    }

    /// A contract that answers every probe as this release's does, with other code, in a row whose
    /// stored code hash an owner set by hand to that code's own hash: the start refuses it, because
    /// the engine compares the stored hash with this release's code hash, and never takes the
    /// stored one as what the code must be.
    #[tokio::test]
    async fn a_row_whose_stored_hash_is_the_deployed_codes_own_is_refused() {
        let deployment = Deployment::new().await;
        let impostor = checkout::deploy_impostor(&deployment.anvil, deployment.key.address()).await;
        deployment.add_row_in_use(&impostor).await;
        let engine = deployment.refused("checkout_contract").await;
        let last = engine.events().pop().expect("event");
        assert!(
            field(&last, "reason").contains(&impostor.code_hash.to_string()),
            "{last}"
        );
    }

    #[tokio::test]
    async fn one_provider_reads_other_code() {
        either_provider_answers_wrong(Read::Code, flip_last).await;
    }

    #[tokio::test]
    async fn one_provider_reads_the_contract_retired() {
        let deployment =
            either_provider_answers_wrong(Read::Retired, |result| *result = word(1)).await;
        assert_eq!(
            deployment.rows().await,
            [(deployment.contract.address, true, false)],
            "a retire one provider reads is not marked"
        );
    }

    #[tokio::test]
    async fn an_address_without_code() {
        let deployment = Deployment::new().await;
        deployment
            .add_row_in_use(&checkout::with_expected_code_hash(Contract {
                address: Address::repeat_byte(0x77),
                ..deployment.contract
            }))
            .await;
        deployment.refused("contract_retired").await;
    }
}

mod keys {
    use std::path::{Path, PathBuf};

    use super::*;

    /// A folder of the test's own for key files, removed when dropped.
    struct KeyFolder(PathBuf);

    impl KeyFolder {
        fn new() -> Self {
            let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("honist-keys-{:016x}", rand::random::<u64>()));
            std::fs::create_dir_all(&folder).expect("key folder");
            Self(folder)
        }

        /// Writes `key_hex` as an Ethereum key file that `passphrase` opens, with Foundry's
        /// `cast`, and returns its path.
        fn key_file(&self, key_hex: &str, passphrase: &str) -> String {
            let name = "key";
            let output = std::process::Command::new("cast")
                .args(["wallet", "import", "--keystore-dir"])
                .arg(&self.0)
                .args([
                    "--private-key",
                    key_hex,
                    "--unsafe-password",
                    passphrase,
                    name,
                ])
                .output()
                .expect("run cast (Foundry 1.10.1 on PATH)");
            assert!(
                output.status.success(),
                "cast wallet import: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            self.0.join(name).to_str().expect("path").to_owned()
        }
    }

    impl Drop for KeyFolder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn a_signing_key_that_is_not_the_contract_signer() {
        let mut deployment = ready().await;
        let other = PrivateKeySigner::random();
        let hex = alloy_primitives::hex::encode(other.to_bytes());
        deployment.markers.add(&hex);
        deployment.set("SIGNING_KEY_PLAIN", &hex);
        deployment.refused("signing_key").await;
    }

    #[tokio::test]
    async fn a_signing_key_file_opens_and_a_wrong_passphrase_refuses() {
        let mut deployment = ready().await;
        let folder = KeyFolder::new();
        let passphrase = deployment.markers.new_marker();
        let key_hex = alloy_primitives::hex::encode(deployment.key.to_bytes());
        let path = folder.key_file(&key_hex, &passphrase);
        deployment.remove("SIGNING_KEY_PLAIN");
        deployment.set("SIGNING_KEY_FILE", &path);
        deployment.set("SIGNING_KEY_PASSPHRASE", &passphrase);
        let (engine, _) = deployment.start().await;
        deployment.stop(engine).await;

        let wrong = deployment.markers.new_marker();
        deployment.set("SIGNING_KEY_PASSPHRASE", &wrong);
        deployment.refused("signing_key").await;
    }

    #[tokio::test]
    async fn a_webhook_key_of_the_wrong_length() {
        let mut deployment = ready().await;
        let short = deployment.markers.new_marker().replace("mk", "ab");
        deployment.set("WEBHOOK_KEY_PLAIN", &short);
        deployment.refused("webhook_key").await;
    }

    #[tokio::test]
    async fn a_webhook_key_file_opens_and_a_wrong_passphrase_refuses() {
        let mut deployment = ready().await;
        let hook = Hook::start().await;
        let app = deployment.add_app(&hook.url).await;
        let folder = KeyFolder::new();
        let key_hex = deployment.setting("WEBHOOK_KEY_PLAIN").to_owned();
        let passphrase = deployment.markers.new_marker();
        let path = folder.key_file(&key_hex, &passphrase);
        deployment.remove("WEBHOOK_KEY_PLAIN");
        deployment.set("WEBHOOK_KEY_FILE", &path);
        deployment.set("WEBHOOK_KEY_PASSPHRASE", &passphrase);
        let (engine, _) = deployment.start().await;
        // The file's key opens the app's webhook secret, which the delivered message verifies
        // with.
        deployment.add_message(&app).await;
        let (headers, body) = hook.first(SOON).await;
        standardwebhooks::Webhook::new(&app.webhook_secret)
            .expect("secret")
            .verify(&body, &headers)
            .expect("the delivered message verifies with the app's webhook secret");
        deployment.stop(engine).await;

        let wrong = deployment.markers.new_marker();
        deployment.set("WEBHOOK_KEY_PASSPHRASE", &wrong);
        deployment.refused("webhook_key").await;
    }

    /// `honist run` refuses with `webhook_key`, and the reason names the app whose row holds the
    /// secret that does not open.
    async fn refused_for_the_app(deployment: &Deployment, app: &str) {
        let engine = deployment.refused("webhook_key").await;
        let reason = field(&engine.events().pop().expect("event"), "reason").to_owned();
        assert!(
            reason.contains(&format!("the app {app} holds")),
            "the reason names another app or holder: {reason}"
        );
    }

    /// The webhook key must open every app's webhook secret: `honist run` starts with no app and
    /// with an app whose secret the key opens, and refuses with `webhook_key`, naming the app,
    /// with another key and one app, and with the right key when the second of two apps is sealed
    /// under another key.
    #[tokio::test]
    async fn a_webhook_key_that_does_not_open_an_app_s_secret() {
        let mut deployment = ready().await;
        eprintln!("no app and no page");
        let (engine, _) = deployment.start().await;
        deployment.stop(engine).await;

        eprintln!("one app sealed under the key");
        let hook = Hook::start().await;
        let first = deployment.add_app(&hook.url).await;
        let (engine, _) = deployment.start().await;
        deployment.stop(engine).await;

        eprintln!("another key, with one app");
        let right = deployment.setting("WEBHOOK_KEY_PLAIN").to_owned();
        let other = deployment.other_webhook_key();
        deployment.set("WEBHOOK_KEY_PLAIN", &alloy_primitives::hex::encode(other));
        refused_for_the_app(&deployment, &first.id.as_uuid().to_string()).await;
        deployment.set("WEBHOOK_KEY_PLAIN", &right);

        eprintln!("the second of two apps sealed under another key");
        let second = deployment.add_app_under(&hook.url, other).await;
        refused_for_the_app(&deployment, &second.id.as_uuid().to_string()).await;
    }

    #[tokio::test]
    async fn a_kms_that_does_not_answer_refuses_the_webhook_key() {
        let mut deployment = ready().await;
        deployment.remove("WEBHOOK_KEY_PLAIN");
        let secret = deployment.markers.new_marker();
        // A data key the KMS key would decrypt: base64 of 32 bytes. Nothing answers at the
        // endpoint, a closed port of this machine.
        deployment.set("WEBHOOK_KEY_KMS_KEY_ID", "alias/honist-webhook");
        deployment.set(
            "WEBHOOK_KEY_KMS_CIPHERTEXT",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        );
        deployment.set("AWS_ENDPOINT_URL", "http://127.0.0.1:9");
        deployment.set("AWS_REGION", "us-east-1");
        deployment.set("AWS_ACCESS_KEY_ID", "AKIAHONISTTESTKEY000");
        deployment.set("AWS_SECRET_ACCESS_KEY", &secret);
        deployment.set("AWS_EC2_METADATA_DISABLED", "true");
        deployment.refused("webhook_key").await;
    }
}

mod page_node {
    use super::*;

    /// `PAGE_NODE_URL` names one provider's endpoint: the same URL, and the same URL with a `/` at
    /// the end of its path. The provider URLs here carry no query, which a page node may not hold.
    #[tokio::test]
    async fn a_page_node_that_is_a_provider() {
        let mut deployment = ready().await;
        let path = deployment.markers.new_marker();
        let primary = format!("http://127.0.0.1:{}/{path}", deployment.primary.port);
        let path = deployment.markers.new_marker();
        let secondary = format!("http://127.0.0.1:{}/{path}", deployment.secondary.port);
        deployment.set("RPC_URL_PRIMARY", &primary);
        deployment.set("RPC_URL_SECONDARY", &secondary);
        for (provider, node) in [
            ("primary", primary.clone()),
            ("secondary", format!("{secondary}/")),
        ] {
            eprintln!("the page node is the {provider} provider");
            deployment.set("PAGE_NODE_URL", &node);
            let engine = deployment.refused("page_node").await;
            let last = engine.events().pop().expect("event");
            assert!(field(&last, "reason").contains(provider), "{last}");
        }
    }

    #[tokio::test]
    async fn a_page_node_of_another_chain() {
        let deployment = ready().await;
        deployment
            .page_node
            .rewrite("eth_chainId", |_, result| *result = json!(BASE));
        deployment.refused("page_node").await;
    }

    /// A page node that gives no answer, an error status, a JSON-RPC error, an answer later than
    /// the engine waits, or an answer that is not a chain id refuses the start.
    #[tokio::test]
    async fn a_page_node_that_does_not_answer() {
        let deployment = ready().await;
        for fault in [
            Fault::Drop,
            Fault::Status(StatusCode::INTERNAL_SERVER_ERROR),
            Fault::ErrorAnswer,
            Fault::Delay(BEYOND_CALL_TIMEOUT),
        ] {
            eprintln!("the page node gives {fault:?}");
            deployment.page_node.fail(Read::ChainId, fault);
            deployment.refused("page_node").await;
        }
        deployment
            .page_node
            .rewrite("eth_chainId", |_, result| *result = json!("zz"));
        deployment.refused("page_node").await;
    }
}

mod settings {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    /// The message of the event a command line that honist does not take ends with.
    const NOT_A_COMMAND_LINE: &str = "the command line is not one honist takes";

    #[tokio::test]
    async fn a_missing_setting_is_named() {
        let mut deployment = Deployment::new().await;
        deployment.remove("DATABASE_URL_WORKER");
        let engine = deployment.refused("settings").await;
        let last = engine.events().pop().expect("event");
        assert_eq!(
            field(&last, "reason"),
            "setting DATABASE_URL_WORKER is missing"
        );
    }

    #[tokio::test]
    async fn a_malformed_setting_is_named_and_its_value_is_not_shown() {
        let mut deployment = Deployment::new().await;
        let value = format!("postgres//{}", deployment.markers.new_marker());
        deployment.set("DATABASE_URL_HTTP", &value);
        let engine = deployment.refused("settings").await;
        let last = engine.events().pop().expect("event");
        assert!(
            field(&last, "reason").contains("DATABASE_URL_HTTP"),
            "{last}"
        );
    }

    /// Each value `values` makes from a marker refuses the start with the settings check for
    /// `variable`, and the refusal names the variable: a refusal that quotes a value fails the
    /// marker check. The unset variable refuses as missing.
    async fn each_value_refused(variable: &str, values: fn(&str) -> Vec<String>) {
        let mut deployment = Deployment::new().await;
        deployment.add_row_in_use(&deployment.contract).await;
        let marker = deployment.markers.new_marker();
        for value in &values(&marker) {
            eprintln!("{variable} is a value the engine does not take");
            deployment.set(variable, value);
            let engine = deployment.refused("settings").await;
            let last = engine.events().pop().expect("event");
            assert!(field(&last, "reason").contains(variable), "{last}");
        }
        deployment.remove(variable);
        let engine = deployment.refused("settings").await;
        let last = engine.events().pop().expect("event");
        assert_eq!(
            field(&last, "reason"),
            format!("setting {variable} is missing")
        );
    }

    #[tokio::test]
    async fn a_public_origin_that_is_not_an_origin() {
        each_value_refused("PUBLIC_ORIGIN", |m| {
            vec![
                format!("https://pay.example/{m}"),
                format!("https://pay.example?{m}"),
                format!("https://{m}:{m}@pay.example"),
                format!("https://pay.example#{m}"),
                format!("http://{m}.example"),
                format!("pay.example/{m}"),
            ]
        })
        .await;
    }

    #[tokio::test]
    async fn a_page_node_url_that_a_browser_must_not_read() {
        each_value_refused("PAGE_NODE_URL", |m| {
            vec![
                format!("https://node.example/v2?key={m}"),
                format!("https://{m}:{m}@node.example/"),
                format!("https://{m}@node.example/"),
                format!("https://node.example/#{m}"),
                format!("http://{m}.example/"),
                format!("node.example/{m}"),
            ]
        })
        .await;
    }

    /// `LINK_PAGE_TTL` outside the page lifetime's bounds of 1 second to 24 hours, or not a whole
    /// number of seconds. Unset, it takes its default, which the good start shows.
    #[tokio::test]
    async fn a_link_page_lifetime_out_of_its_bounds() {
        let mut deployment = Deployment::new().await;
        deployment.add_row_in_use(&deployment.contract).await;
        for value in ["0", "86401", "-1", "1.5", "soon"] {
            eprintln!("LINK_PAGE_TTL={value}");
            deployment.set("LINK_PAGE_TTL", value);
            let engine = deployment.refused("settings").await;
            let last = engine.events().pop().expect("event");
            assert!(field(&last, "reason").contains("LINK_PAGE_TTL"), "{last}");
        }
        for value in ["1", "86400"] {
            eprintln!("LINK_PAGE_TTL={value}");
            deployment.set("LINK_PAGE_TTL", value);
            let (engine, _) = deployment.start().await;
            deployment.stop(engine).await;
        }
    }

    /// `PAY_CUTOFF_SECONDS` as long as the order lifetime or longer, or not a whole number of
    /// seconds. Zero, the default, passes.
    #[tokio::test]
    async fn a_pay_cutoff_as_long_as_the_order_lifetime() {
        let mut deployment = Deployment::new().await;
        deployment.add_row_in_use(&deployment.contract).await;
        deployment.set("ORDER_TTL", "60");
        for value in ["60", "61", "-1", "soon"] {
            eprintln!("PAY_CUTOFF_SECONDS={value}");
            deployment.set("PAY_CUTOFF_SECONDS", value);
            let engine = deployment.refused("settings").await;
            let last = engine.events().pop().expect("event");
            assert!(
                field(&last, "reason").contains("PAY_CUTOFF_SECONDS"),
                "{last}"
            );
        }
        for value in ["0", "59"] {
            eprintln!("PAY_CUTOFF_SECONDS={value}");
            deployment.set("PAY_CUTOFF_SECONDS", value);
            let (engine, _) = deployment.start().await;
            deployment.stop(engine).await;
        }
    }

    #[tokio::test]
    async fn two_signing_key_sources() {
        let mut deployment = Deployment::new().await;
        let file = deployment.markers.new_marker();
        let passphrase = deployment.markers.new_marker();
        deployment.set("SIGNING_KEY_FILE", &file);
        deployment.set("SIGNING_KEY_PASSPHRASE", &passphrase);
        deployment.refused("settings").await;
    }

    #[tokio::test]
    async fn a_chain_whose_token_the_code_does_not_fix() {
        let mut deployment = Deployment::new().await;
        deployment.set("CHAIN_ID", "8453");
        deployment.refused("settings").await;
    }

    #[tokio::test]
    async fn a_log_level_that_is_not_known() {
        let mut deployment = Deployment::new().await;
        deployment.set("LOG_LEVEL", "loud");
        let (status, engine) = run_to_end(&["migrate"], deployment.env()).await;
        deployment.markers.assert_absent(&engine);
        assert!(!status.success(), "{}", engine.lines().join("\n"));
    }

    /// Every test runs the binary at the trace level, so its marker checks see the most verbose
    /// output there is.
    #[tokio::test]
    async fn the_trace_level_writes_trace_events() {
        let deployment = Deployment::new().await;
        let engine = deployment.refused("checkout_contract").await;
        assert!(
            engine
                .events()
                .iter()
                .any(|event| event["level"] == "TRACE"),
            "LOG_LEVEL=trace wrote no TRACE event"
        );
    }

    /// Each command line exits with failure, names no command, and writes no checkout contract
    /// row: `contract` with another word than `add` before the flags of `contract add` included,
    /// and `contract add` with a code hash, which the command computes and never takes.
    #[tokio::test]
    async fn command_lines_honist_does_not_take() {
        let deployment = Deployment::new().await;
        let contract = deployment.contract;
        let mut remove = Deployment::add_args(&contract);
        remove[1] = "remove".to_owned();
        let mut lines: Vec<Vec<String>> = [
            &[][..],
            &["bogus"],
            &["run", "extra"],
            &["migrate", "extra"],
            &["contract", "add"],
            &["contract", "add", "--address", "zz"],
            &["contract", "remove"],
        ]
        .iter()
        .map(|args| args.iter().map(|arg| (*arg).to_owned()).collect())
        .collect();
        lines.push(remove);
        let mut with_code_hash = Deployment::add_args(&contract);
        with_code_hash.extend(["--code-hash".to_owned(), contract.code_hash.to_string()]);
        lines.push(with_code_hash);
        for args in lines {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let (status, engine) = run_to_end(&args, deployment.env()).await;
            deployment.markers.assert_absent(&engine);
            let last = engine.events().pop().unwrap_or_default();
            assert!(!status.success(), "honist {args:?} succeeded");
            assert_eq!(
                field(&last, "message"),
                NOT_A_COMMAND_LINE,
                "honist {args:?}"
            );
            assert_eq!(deployment.rows().await, [], "honist {args:?}");
        }
    }

    /// Each command of `honist` with its flags.
    const COMMANDS: [(&[&str], &[&str]); 5] = [
        (&["run"], &[]),
        (&["migrate"], &[]),
        (
            &["contract", "add"],
            &["--address", "--signer", "--deployed-block"],
        ),
        (
            &["app", "register"],
            &["--name", "--webhook-url", "--page-lifetime"],
        ),
        (&["app", "payout-change"], &["--app-id", "--page-lifetime"]),
    ];

    /// A value of the wrong form for `flag` that holds `marker`. `--name` takes any text, so it
    /// has none. A webhook URL that is not `https://` passes the command line and fails the page.
    fn wrong_form(flag: &str, marker: &str) -> Option<String> {
        match flag {
            "--address" | "--signer" => Some(format!("0x{marker}")),
            "--deployed-block" | "--page-lifetime" => Some(format!("1{marker}")),
            "--app-id" => Some(marker.to_owned()),
            "--webhook-url" => Some(format!("ftp://{marker}.example/")),
            _ => None,
        }
    }

    /// An argument that is not UTF-8 text: a byte no UTF-8 text holds, then `marker`.
    fn not_utf8(marker: &str) -> OsString {
        OsString::from_vec([&[NOT_UTF8_BYTE][..], marker.as_bytes()].concat())
    }

    /// A byte that never occurs in UTF-8 text.
    const NOT_UTF8_BYTE: u8 = 0xff;

    /// For each command and each of its flags, a marked value in each wrong form: joined to the
    /// flag by `=`, after an unknown flag, bare, before a flag that has no value, of the wrong
    /// form, and not UTF-8 text. The command fails, prints nothing on standard output, and no line
    /// of its output holds the marker at `LOG_LEVEL=trace`. The event of a value joined to a flag
    /// names the flag.
    #[tokio::test]
    async fn no_argument_of_a_command_line_honist_does_not_take_is_printed() {
        let mut deployment = Deployment::new().await;
        for (command, flags) in COMMANDS {
            let line = |rest: &[OsString]| {
                command
                    .iter()
                    .map(OsString::from)
                    .chain(rest.iter().cloned())
                    .collect::<Vec<OsString>>()
            };
            let mut lines = Vec::new();
            let marker = deployment.markers.new_marker();
            lines.push((line(&[marker.into()]), None));
            let marker = deployment.markers.new_marker();
            lines.push((line(&["--unknown".into(), marker.into()]), None));
            let marker = deployment.markers.new_marker();
            lines.push((line(&[not_utf8(&marker)]), None));
            for (index, flag) in flags.iter().enumerate() {
                let marker = deployment.markers.new_marker();
                lines.push((line(&[format!("{flag}={marker}").into()]), Some(*flag)));
                let marker = deployment.markers.new_marker();
                let next = flags[(index + 1) % flags.len()];
                lines.push((line(&[(*flag).into(), marker.into(), next.into()]), None));
                let marker = deployment.markers.new_marker();
                if let Some(value) = wrong_form(flag, &marker) {
                    lines.push((line(&[(*flag).into(), value.into()]), None));
                }
            }
            for (args, joined) in lines {
                let (status, engine) = run_to_end(&args, deployment.env()).await;
                deployment.markers.assert_absent(&engine);
                assert!(!status.success(), "honist {args:?} succeeded");
                assert_eq!(engine.stdout(), Vec::<String>::new(), "honist {args:?}");
                if let Some(flag) = joined {
                    let last = engine.events().pop().unwrap_or_default();
                    assert_eq!(field(&last, "message"), NOT_A_COMMAND_LINE, "{last}");
                    assert!(field(&last, "reason").contains(flag), "{last}");
                }
            }
        }
        assert_eq!(deployment.rows().await, []);
        let pages: i64 = sqlx::query_scalar("SELECT count(*) FROM payout_pages")
            .fetch_one(&deployment.db.superuser)
            .await
            .expect("count");
        assert_eq!(pages, 0);
    }
}
