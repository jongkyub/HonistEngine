//! What each role may do to each table and column, which functions each role may run, which
//! columns may be null, which columns hold each checked value type, the labels of each enum, the
//! attributes of each role, the privileges a run-time role holds on its database, its schemas,
//! the sequences, and the configuration parameters, and the search path each function pins.
//! Postgres enforces all of these from the catalog, so reading the catalog reads the behavior.

use std::collections::BTreeSet;

use honist_db::{HTTP_ROLE, WORKER_ROLE};

use crate::support::{OWNER_ROLE, TestDb};

const TABLES: [&str; 11] = [
    "apps",
    "block_fingerprints",
    "checkout_contracts",
    "link_pages",
    "messages",
    "order_history",
    "orders",
    "payment_records",
    "payout_pages",
    "tokens",
    "wallet_links",
];

/// Every column that may hold null. Every other column of `TABLES` is NOT NULL.
const NULLABLE: [(&str, &str); 21] = [
    ("checkout_contracts", "retired_at"),
    ("checkout_contracts", "verified_at"),
    ("link_pages", "used_at"),
    ("messages", "delivered_at"),
    ("messages", "order_id"),
    ("messages", "sequence"),
    ("order_history", "block_number"),
    ("order_history", "message_kind"),
    ("order_history", "payment_record_id"),
    ("orders", "payer"),
    ("orders", "payment_record_id"),
    ("orders", "receiving_user_id"),
    ("payment_records", "applied_at"),
    ("payment_records", "dropped_at"),
    ("payment_records", "transfer_log_index"),
    // A registration page holds the new app's columns, and a change page none.
    ("payout_pages", "api_key_hash"),
    ("payout_pages", "name"),
    ("payout_pages", "used_at"),
    ("payout_pages", "webhook_secret"),
    ("payout_pages", "webhook_secret_nonce"),
    ("payout_pages", "webhook_url"),
];

/// The columns of each domain that checks a value, so a column cannot lose its check by being
/// declared with the domain's base type.
const DOMAIN_COLUMNS: [(&str, &[&str]); 6] = [
    // Any 20 bytes: what a checkout contract's log carries, and the payer copied from it.
    (
        "evm_address",
        &[
            "orders.payer",
            "payment_records.payer",
            "payment_records.receiver",
            "payment_records.token",
        ],
    ),
    // Every address the Rust types refuse as zero, and the contract's address and signer.
    (
        "nonzero_address",
        &[
            "apps.payout_wallet",
            "checkout_contracts.address",
            "checkout_contracts.signer",
            "orders.receiver",
            "tokens.address",
            "wallet_links.address",
        ],
    ),
    (
        "bytes32",
        &[
            "apps.api_key_hash",
            "block_fingerprints.hash",
            "block_fingerprints.parent_hash",
            "checkout_contracts.code_hash",
            "link_pages.token_hash",
            "orders.request_hash",
            "orders.terms_digest",
            "payment_records.block_hash",
            "payment_records.terms_digest",
            "payment_records.tx_hash",
            "payout_pages.api_key_hash",
            "payout_pages.token_hash",
        ],
    ),
    ("token_amount", &["orders.amount", "payment_records.amount"]),
    (
        "uint64",
        &[
            "block_fingerprints.block_time",
            "orders.deadline",
            "payment_records.deadline",
        ],
    ),
    // Chain ids, block numbers, log indexes, sequences, and created blocks.
    (
        "nonnegative_bigint",
        &[
            "block_fingerprints.chain_id",
            "block_fingerprints.number",
            "checkout_contracts.chain_id",
            "checkout_contracts.deployed_block",
            "messages.sequence",
            "order_history.block_number",
            "order_history.sequence",
            "orders.created_block",
            "orders.sequence",
            "payment_records.block_number",
            "payment_records.chain_id",
            "payment_records.log_index",
            "payment_records.transfer_log_index",
            "tokens.chain_id",
        ],
    ),
];

/// Each enum's labels in order. `order_status` and the message kinds follow
/// `honist_order::OrderStatus` and `honist_order::OrderMessage`; the history events follow the
/// kinds of order history row in docs/data-model.md.
const ENUMS: [(&str, &[&str]); 4] = [
    ("order_kind", &["purchase", "send"]),
    (
        "order_status",
        &["waiting", "unsafe", "finalized", "expired"],
    ),
    (
        "order_history_event",
        &[
            "status_change",
            "record_dropped",
            "record_restored",
            "duplicate_payment",
            "payment_held",
            "order_id_used",
            "illegal",
        ],
    ),
    (
        "message_kind",
        &[
            "unsafe",
            "finalized",
            "reversed",
            "expired",
            "duplicate_payment",
            "payment_held",
            "wallet_linked",
        ],
    ),
];

enum Columns {
    /// A table-wide grant.
    All,
    /// Column grants on these columns only.
    Only(&'static [&'static str]),
    /// Column grants on every column but these.
    AllExcept(&'static [&'static str]),
}

/// Every privilege `honist_http` and `honist_worker` hold, from the rules of
/// docs/data-model.md and ADR 0002. They hold no other.
const GRANTS: &[(&str, &str, &str, Columns)] = &[
    // The HTTP path reads an app without its webhook secret and the secret's nonce.
    (
        HTTP_ROLE,
        "apps",
        "SELECT",
        Columns::AllExcept(&["webhook_secret", "webhook_secret_nonce"]),
    ),
    (HTTP_ROLE, "tokens", "SELECT", Columns::All),
    (HTTP_ROLE, "checkout_contracts", "SELECT", Columns::All),
    // Order creation reads the newest block's number and time, and nothing else of a block.
    (
        HTTP_ROLE,
        "block_fingerprints",
        "SELECT",
        Columns::Only(&["chain_id", "number", "block_time"]),
    ),
    (HTTP_ROLE, "wallet_links", "SELECT", Columns::All),
    (HTTP_ROLE, "wallet_links", "INSERT", Columns::All),
    (
        HTTP_ROLE,
        "wallet_links",
        "UPDATE",
        Columns::Only(&["address", "proven_at"]),
    ),
    (HTTP_ROLE, "link_pages", "SELECT", Columns::All),
    // A link page is created unused, with no proof taken.
    (
        HTTP_ROLE,
        "link_pages",
        "INSERT",
        Columns::AllExcept(&["used_at", "proof_attempts"]),
    ),
    (
        HTTP_ROLE,
        "link_pages",
        "UPDATE",
        Columns::Only(&["used_at", "proof_attempts"]),
    ),
    (HTTP_ROLE, "orders", "SELECT", Columns::All),
    // A new order has no status, sequence, payment record, payer, or creation time of its own:
    // it starts waiting at sequence 0 with neither, at the transaction's time.
    (
        HTTP_ROLE,
        "orders",
        "INSERT",
        Columns::AllExcept(&[
            "status",
            "sequence",
            "payment_record_id",
            "payer",
            "created_at",
        ]),
    ),
    (HTTP_ROLE, "order_history", "SELECT", Columns::All),
    // Only a wallet_linked message, which names no order and no sequence, and is not delivered.
    (
        HTTP_ROLE,
        "messages",
        "INSERT",
        Columns::AllExcept(&[
            "order_id",
            "sequence",
            "attempts",
            "next_attempt_at",
            "delivered_at",
        ]),
    ),
    // An identity column takes the next value of its sequence, and the worker never writes one of
    // its own.
    (WORKER_ROLE, "apps", "SELECT", Columns::All),
    (WORKER_ROLE, "apps", "INSERT", Columns::All),
    (WORKER_ROLE, "apps", "UPDATE", Columns::All),
    (WORKER_ROLE, "tokens", "SELECT", Columns::All),
    (WORKER_ROLE, "tokens", "INSERT", Columns::AllExcept(&["id"])),
    (WORKER_ROLE, "checkout_contracts", "SELECT", Columns::All),
    (
        WORKER_ROLE,
        "checkout_contracts",
        "INSERT",
        Columns::AllExcept(&["id"]),
    ),
    (
        WORKER_ROLE,
        "checkout_contracts",
        "UPDATE",
        Columns::Only(&["verified_at", "retired_at"]),
    ),
    (WORKER_ROLE, "payment_records", "SELECT", Columns::All),
    (
        WORKER_ROLE,
        "payment_records",
        "INSERT",
        Columns::AllExcept(&["id"]),
    ),
    (
        WORKER_ROLE,
        "payment_records",
        "UPDATE",
        Columns::Only(&["dropped_at", "applied_at"]),
    ),
    (WORKER_ROLE, "block_fingerprints", "SELECT", Columns::All),
    (WORKER_ROLE, "block_fingerprints", "INSERT", Columns::All),
    (WORKER_ROLE, "block_fingerprints", "DELETE", Columns::All),
    (WORKER_ROLE, "orders", "SELECT", Columns::All),
    (
        WORKER_ROLE,
        "orders",
        "UPDATE",
        Columns::Only(&["status", "sequence", "payment_record_id", "payer"]),
    ),
    (WORKER_ROLE, "order_history", "SELECT", Columns::All),
    (WORKER_ROLE, "order_history", "INSERT", Columns::All),
    // A payout page belongs to the worker alone: it is inserted unused with no proof taken, and
    // used once.
    (WORKER_ROLE, "payout_pages", "SELECT", Columns::All),
    (
        WORKER_ROLE,
        "payout_pages",
        "INSERT",
        Columns::AllExcept(&["used_at", "proof_attempts"]),
    ),
    (
        WORKER_ROLE,
        "payout_pages",
        "UPDATE",
        Columns::Only(&["used_at", "proof_attempts"]),
    ),
    (WORKER_ROLE, "messages", "SELECT", Columns::All),
    (WORKER_ROLE, "messages", "INSERT", Columns::All),
    (
        WORKER_ROLE,
        "messages",
        "UPDATE",
        Columns::Only(&["attempts", "next_attempt_at", "delivered_at"]),
    ),
];

/// Every function of the schema: whether it runs as its owner, and the roles that may call it.
/// Order creation locks its checkout contract row and its app row through the two that run as
/// their owner, because the HTTP role may not lock them. The worker computes a history row's
/// message kind. A trigger function fires with no EXECUTE.
const FUNCTIONS: [(&str, bool, &[&str]); 16] = [
    ("block_fingerprints_check_delete()", false, &[]),
    ("block_fingerprints_check_new()", false, &[]),
    (
        "checkout_contract_for_new_order(bigint)",
        true,
        &[HTTP_ROLE],
    ),
    ("checkout_contracts_check_change()", false, &[]),
    ("link_pages_check_update()", false, &[]),
    ("order_history_check_message()", false, &[]),
    ("order_history_check_new()", false, &[]),
    ("order_history_refuse_change()", false, &[]),
    (
        "order_message_kind(order_history_event,order_status,order_status)",
        false,
        &[WORKER_ROLE],
    ),
    ("orders_check_history()", false, &[]),
    ("orders_check_new()", false, &[]),
    ("orders_check_reversal()", false, &[]),
    ("orders_check_update()", false, &[]),
    ("payment_records_check_unsafe_order()", false, &[]),
    ("payout_pages_check_update()", false, &[]),
    ("payout_wallet_for_new_order(uuid)", true, &[HTTP_ROLE]),
];

const TABLE_PRIVILEGES: [&str; 7] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "TRUNCATE",
    "REFERENCES",
    "TRIGGER",
];
const COLUMN_PRIVILEGES: [&str; 4] = ["SELECT", "INSERT", "UPDATE", "REFERENCES"];

fn granted(role: &str, table: &str, privilege: &str, column: Option<&str>) -> bool {
    GRANTS.iter().any(|(r, t, p, columns)| {
        *r == role
            && *t == table
            && *p == privilege
            && match (columns, column) {
                (Columns::All, _) => true,
                (Columns::Only(listed), Some(column)) => listed.contains(&column),
                (Columns::AllExcept(listed), Some(column)) => !listed.contains(&column),
                (Columns::Only(_) | Columns::AllExcept(_), None) => false,
            }
    })
}

#[tokio::test]
async fn the_schema_holds_exactly_the_data_model_tables() {
    let db = TestDb::new().await;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables \
         WHERE table_schema = 'public' AND table_name <> '_sqlx_migrations' ORDER BY 1",
    )
    .fetch_all(&db.owner)
    .await
    .unwrap();
    assert_eq!(tables, TABLES);
}

#[tokio::test]
async fn only_the_listed_columns_may_be_null() {
    let db = TestDb::new().await;
    let nullable: Vec<(String, String)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = ANY($1) AND is_nullable = 'YES' \
         ORDER BY 1, 2",
    )
    .bind(TABLES)
    .fetch_all(&db.owner)
    .await
    .unwrap();
    let expected: Vec<(String, String)> = NULLABLE
        .iter()
        .map(|(t, c)| ((*t).to_owned(), (*c).to_owned()))
        .collect();
    assert_eq!(nullable, expected);
}

#[tokio::test]
async fn each_checked_value_type_holds_exactly_the_listed_columns() {
    let db = TestDb::new().await;
    for (domain, expected) in DOMAIN_COLUMNS {
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT table_name || '.' || column_name FROM information_schema.columns \
             WHERE table_schema = 'public' AND domain_name = $1 ORDER BY 1",
        )
        .bind(domain)
        .fetch_all(&db.owner)
        .await
        .unwrap();
        assert_eq!(columns, expected, "{domain}");
    }
}

#[tokio::test]
async fn each_enum_holds_exactly_the_listed_labels() {
    let db = TestDb::new().await;
    for (name, labels) in ENUMS {
        let stored: Vec<String> = sqlx::query_scalar(
            "SELECT enumlabel::text FROM pg_enum WHERE enumtypid = $1::regtype ORDER BY enumsortorder",
        )
        .bind(name)
        .fetch_all(&db.owner)
        .await
        .unwrap();
        assert_eq!(stored, labels, "{name}");
    }
}

/// roles.sql gives each role only the attributes its path needs: all three log in, only the
/// worker bypasses row-level security, and none is a superuser or may create roles or
/// databases or replicate.
#[tokio::test]
async fn each_role_holds_exactly_its_attributes() {
    let db = TestDb::new().await;
    let expected = [(HTTP_ROLE, false), (OWNER_ROLE, false), (WORKER_ROLE, true)];
    for (role, bypasses_rls) in expected {
        let attributes: (bool, bool, bool, bool, bool, bool) = sqlx::query_as(
            "SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb, rolreplication, rolbypassrls \
             FROM pg_roles WHERE rolname = $1",
        )
        .bind(role)
        .fetch_one(&db.owner)
        .await
        .unwrap();
        assert_eq!(
            attributes,
            (true, false, false, false, false, bypasses_rls),
            "{role}"
        );
    }
}

#[tokio::test]
async fn each_role_holds_exactly_the_listed_privileges() {
    let db = TestDb::new().await;
    let mut wrong = BTreeSet::new();
    for role in [HTTP_ROLE, WORKER_ROLE] {
        let tables: Vec<(String, String, bool)> = sqlx::query_as(
            "SELECT t, p, has_table_privilege($1, t, p) \
             FROM unnest($2::text[]) t CROSS JOIN unnest($3::text[]) p",
        )
        .bind(role)
        .bind(TABLES)
        .bind(TABLE_PRIVILEGES)
        .fetch_all(&db.owner)
        .await
        .unwrap();
        for (table, privilege, held) in tables {
            if held != granted(role, &table, &privilege, None) {
                wrong.insert(format!("{role} {privilege} ON {table}: held {held}"));
            }
        }
        let columns: Vec<(String, String, String, bool)> = sqlx::query_as(
            "SELECT c.table_name::text, c.column_name::text, p, \
                 has_column_privilege($1, c.table_name::text, c.column_name::text, p) \
             FROM information_schema.columns c CROSS JOIN unnest($3::text[]) p \
             WHERE c.table_schema = 'public' AND c.table_name = ANY($2)",
        )
        .bind(role)
        .bind(TABLES)
        .bind(COLUMN_PRIVILEGES)
        .fetch_all(&db.owner)
        .await
        .unwrap();
        for (table, column, privilege, held) in columns {
            if held != granted(role, &table, &privilege, Some(&column)) {
                wrong.insert(format!(
                    "{role} {privilege} ({column}) ON {table}: held {held}"
                ));
            }
        }
    }
    let functions: Vec<(String, bool)> = sqlx::query_as(
        "SELECT oid::regprocedure::text, prosecdef FROM pg_proc \
         WHERE pronamespace = 'public'::regnamespace",
    )
    .fetch_all(&db.owner)
    .await
    .unwrap();
    let functions: BTreeSet<(String, bool)> = functions.into_iter().collect();
    let listed: BTreeSet<(String, bool)> = FUNCTIONS
        .iter()
        .map(|(f, definer, _)| ((*f).to_owned(), *definer))
        .collect();
    assert_eq!(functions, listed);
    for (function, _, callers) in FUNCTIONS {
        for role in [HTTP_ROLE, WORKER_ROLE] {
            let held: bool = sqlx::query_scalar("SELECT has_function_privilege($1, $2, 'EXECUTE')")
                .bind(role)
                .bind(function)
                .fetch_one(&db.owner)
                .await
                .unwrap();
            if held != callers.contains(&role) {
                wrong.insert(format!("{role} EXECUTE ON {function}: held {held}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The privileges of a sequence.
const SEQUENCE_PRIVILEGES: [&str; 3] = ["USAGE", "SELECT", "UPDATE"];

/// A run-time role makes nothing and moves nothing it is not given: no temporary object and no
/// schema in its database, no object in any schema, no sequence value of its own, and no
/// configuration parameter it may set or change beyond what every role may.
#[tokio::test]
async fn a_run_time_role_holds_no_privilege_beyond_its_tables_and_functions() {
    let db = TestDb::new().await;
    let mut wrong = BTreeSet::new();
    let sequences: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_class WHERE relkind = 'S'")
        .fetch_one(&db.owner)
        .await
        .unwrap();
    assert!(sequences > 0, "no sequence to check");
    for role in [HTTP_ROLE, WORKER_ROLE] {
        let database: (bool, bool) = sqlx::query_as(
            "SELECT has_database_privilege($1, current_database(), 'TEMPORARY'), \
                 has_database_privilege($1, current_database(), 'CREATE')",
        )
        .bind(role)
        .fetch_one(&db.owner)
        .await
        .unwrap();
        if database != (false, false) {
            wrong.insert(format!(
                "{role} TEMPORARY, CREATE ON DATABASE: held {database:?}"
            ));
        }
        let schemas: Vec<String> = sqlx::query_scalar(
            "SELECT nspname::text FROM pg_namespace WHERE has_schema_privilege($1, oid, 'CREATE')",
        )
        .bind(role)
        .fetch_all(&db.owner)
        .await
        .unwrap();
        for schema in schemas {
            wrong.insert(format!("{role} CREATE ON SCHEMA {schema}"));
        }
        let sequences: Vec<(String, String)> = sqlx::query_as(
            "SELECT c.oid::regclass::text, p FROM pg_class c CROSS JOIN unnest($2::text[]) p \
             WHERE c.relkind = 'S' AND has_sequence_privilege($1, c.oid, p)",
        )
        .bind(role)
        .bind(SEQUENCE_PRIVILEGES)
        .fetch_all(&db.owner)
        .await
        .unwrap();
        for (sequence, privilege) in sequences {
            wrong.insert(format!("{role} {privilege} ON SEQUENCE {sequence}"));
        }
        // A grant to PUBLIC, to the role, or to a role it is a member of.
        let parameters: Vec<(String, String)> = sqlx::query_as(
            "SELECT p.parname::text, a.privilege_type FROM pg_parameter_acl p, aclexplode(p.paracl) a \
             WHERE CASE WHEN a.grantee = 0 THEN true ELSE pg_has_role($1, a.grantee, 'USAGE') END",
        )
        .bind(role)
        .fetch_all(&db.owner)
        .await
        .unwrap();
        for (parameter, privilege) in parameters {
            wrong.insert(format!("{role} {privilege} ON PARAMETER {parameter}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A table, sequence, or function that a later migration creates starts with its owner's
/// privileges alone: no default privilege (`ALTER DEFAULT PRIVILEGES`) grants or revokes anything
/// on it, for any role, schema, or kind of object, so each grant is written beside its object.
#[tokio::test]
async fn the_migrated_database_holds_no_default_privilege() {
    let db = TestDb::new().await;
    let entries: Vec<String> = sqlx::query_scalar(
        "SELECT format('%s in schema %s, object type %s: %s', \
             defaclrole::regrole, defaclnamespace::regnamespace, defaclobjtype, defaclacl) \
         FROM pg_default_acl ORDER BY 1",
    )
    .fetch_all(&db.owner)
    .await
    .unwrap();
    assert!(entries.is_empty(), "{entries:#?}");
}

/// The schemas a function's search_path may name.
const SEARCH_PATH_SCHEMAS: [&str; 3] = ["pg_catalog", "public", "pg_temp"];

/// Every function pins its search_path to the listed schemas with pg_temp last, so no name in its
/// body resolves to a temporary object or to a schema named after the role that runs it.
#[tokio::test]
async fn every_function_pins_its_search_path_with_pg_temp_last() {
    let db = TestDb::new().await;
    let paths: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT p.oid::regprocedure::text, \
             (SELECT substr(c, length('search_path=') + 1) FROM unnest(p.proconfig) c \
              WHERE c LIKE 'search_path=%') \
         FROM pg_proc p WHERE p.pronamespace = 'public'::regnamespace",
    )
    .fetch_all(&db.owner)
    .await
    .unwrap();
    assert_eq!(paths.len(), FUNCTIONS.len());
    let mut wrong = BTreeSet::new();
    for (function, path) in paths {
        let schemas: Vec<String> = path
            .iter()
            .flat_map(|path| path.split(','))
            .map(|schema| schema.trim().to_owned())
            .collect();
        let pinned = schemas.last().is_some_and(|last| last == "pg_temp")
            && schemas
                .iter()
                .all(|schema| SEARCH_PATH_SCHEMAS.contains(&schema.as_str()));
        if !pinned {
            wrong.insert(format!("{function}: search_path {path:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
