//! The suite repairs the database server that a test process ended by a signal left changed: no
//! `Drop` runs in such a process, so a role change it made, a role it made, and its databases stay.
//! The first deployment of every test process runs `support::repair` while it holds the roles lock
//! alone. This test puts the server into each state such a process leaves, runs the repair, and
//! compares the three roles' rows in `pg_authid` and `pg_auth_members` with the rows of roles that
//! `roles.sql` makes now, which are the rows a fresh server holds.

use sqlx::{AssertSqlSafe, Connection, PgConnection};

use crate::support::{self, DATABASE_PREFIX, ENGINE_ROLES, ROLE_PREFIX, ROLES_SQL, RolesLock};

/// Test databases a state leaves: the databases of the tests that ran at once when the signal came.
/// More than one, so the test shows that the repair drops each of them and not only the first. No
/// more than two, since each `DROP DATABASE` waits for a checkpoint while every other test waits for
/// this test's lock.
const LEFT_OVER_DATABASES: usize = 2;

/// Each server state a test process ended by a signal can leave, as the statements that make it.
/// `group` starts the names of the roles a state makes, as a test's own roles start. Each statement
/// runs on its own, since `CREATE DATABASE` runs in no transaction.
fn states(group: &str, databases: &[String]) -> Vec<(&'static str, Vec<String>)> {
    let mut left_over = vec![
        format!("CREATE ROLE {group}_a_group NOLOGIN"),
        format!("CREATE ROLE {group}_b_group NOLOGIN"),
        format!("GRANT {group}_a_group TO honist_worker WITH INHERIT FALSE, SET TRUE"),
        format!("GRANT {group}_b_group TO honist_worker"),
    ];
    for database in databases {
        left_over.push(format!("CREATE DATABASE {database} OWNER honist_owner"));
        left_over.push(format!(
            "GRANT CREATE ON DATABASE {database} TO {group}_a_group"
        ));
    }
    vec![
        (
            "SIGKILL during roles_changed_for_the_whole_server: honist_worker does not bypass \
             row-level security",
            vec!["ALTER ROLE honist_worker NOBYPASSRLS".to_owned()],
        ),
        (
            "every change of roles_changed_for_the_whole_server at once",
            vec![
                "ALTER ROLE honist_http BYPASSRLS".to_owned(),
                "ALTER ROLE honist_worker SUPERUSER".to_owned(),
                format!("CREATE ROLE {group}_superuser NOLOGIN SUPERUSER"),
                format!("GRANT {group}_superuser TO honist_http WITH INHERIT FALSE, SET TRUE"),
                format!("GRANT {group}_superuser TO honist_worker WITH INHERIT FALSE, SET TRUE"),
                format!("CREATE ROLE {group}_bypass NOLOGIN BYPASSRLS"),
                format!("GRANT {group}_bypass TO honist_http WITH INHERIT FALSE, SET TRUE"),
            ],
        ),
        (
            "SIGTERM during refusals::database: two groups of which honist_worker is a member, \
             and the tests' databases",
            left_over,
        ),
        (
            "a predefined role of which honist_http is a member, and a group that is a member of \
             honist_http",
            vec![
                "GRANT pg_read_all_stats TO honist_http WITH INHERIT FALSE, SET TRUE".to_owned(),
                format!("CREATE ROLE {group}_member NOLOGIN"),
                format!("GRANT honist_http TO {group}_member"),
            ],
        ),
    ]
}

/// The rows of `pg_authid` of the roles named `prefix` and an engine role's name, in the order
/// of `ENGINE_ROLES`, without the name: every attribute, the password, the end of its validity,
/// and the settings that hold for every database.
async fn attributes(admin: &mut PgConnection, prefix: &str) -> Vec<String> {
    let mut rows = Vec::new();
    for role in ENGINE_ROLES {
        let row: String = sqlx::query_scalar(
            "SELECT format('super %s inherit %s createrole %s createdb %s login %s replication \
                 %s bypassrls %s connlimit %s password %s validuntil %s config %s', \
                 a.rolsuper, a.rolinherit, a.rolcreaterole, a.rolcreatedb, a.rolcanlogin, \
                 a.rolreplication, a.rolbypassrls, a.rolconnlimit, a.rolpassword IS NOT NULL, \
                 a.rolvaliduntil, r.rolconfig) \
             FROM pg_authid AS a JOIN pg_roles AS r ON r.oid = a.oid WHERE a.rolname = $1",
        )
        .bind(format!("{prefix}{role}"))
        .fetch_one(&mut *admin)
        .await
        .unwrap_or_else(|e| panic!("the row of {prefix}{role}: {e}"));
        rows.push(row);
    }
    rows
}

/// Every row of `pg_auth_members` that names a role of `roles`, as member or as the role granted.
async fn memberships(admin: &mut PgConnection, roles: &[String]) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT format('%s in %s admin %s inherit %s set %s', member.rolname, role.rolname, \
             m.admin_option, m.inherit_option, m.set_option) \
         FROM pg_auth_members AS m \
         JOIN pg_roles AS role ON role.oid = m.roleid \
         JOIN pg_roles AS member ON member.oid = m.member \
         WHERE role.rolname = ANY($1) OR member.rolname = ANY($1) ORDER BY 1",
    )
    .bind(roles)
    .fetch_all(admin)
    .await
    .expect("pg_auth_members")
}

/// The names of the databases and roles of the server that start with `prefix`.
async fn left(admin: &mut PgConnection, prefix: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT datname::text FROM pg_database WHERE starts_with(datname::text, $1) \
         UNION ALL SELECT rolname::text FROM pg_roles WHERE starts_with(rolname::text, $1) \
         ORDER BY 1",
    )
    .bind(prefix)
    .fetch_all(admin)
    .await
    .expect("databases and roles")
}

/// The three roles have the rows the same roles of a fresh server have, no membership names
/// them, and no database or role of a deployment is left.
async fn assert_fresh(admin: &mut PgConnection, state: &str) {
    // Roles that `roles.sql` makes under other names now hold the rows it gives a role it makes,
    // whatever the server held before.
    let fresh = format!("{ROLE_PREFIX}{:016x}_fresh_", rand::random::<u64>());
    let fresh_sql = ENGINE_ROLES.iter().fold(ROLES_SQL.to_owned(), |sql, role| {
        sql.replace(role, &format!("{fresh}{role}"))
    });
    sqlx::raw_sql(AssertSqlSafe(fresh_sql))
        .execute(&mut *admin)
        .await
        .expect("roles.sql under other names");
    let engine: Vec<String> = ENGINE_ROLES.iter().map(|role| (*role).to_owned()).collect();
    let renamed: Vec<String> = ENGINE_ROLES
        .iter()
        .map(|role| format!("{fresh}{role}"))
        .collect();
    let repaired = (
        attributes(admin, "").await,
        memberships(admin, &engine).await,
    );
    let expected = (
        attributes(admin, &fresh).await,
        memberships(admin, &renamed).await,
    );
    let mut left_over = left(admin, DATABASE_PREFIX).await;
    for role in &renamed {
        sqlx::raw_sql(AssertSqlSafe(format!("DROP ROLE {role}")))
            .execute(&mut *admin)
            .await
            .expect("drop the fresh role");
    }
    assert_eq!(repaired, expected, "{state}");
    // Only the roles made under other names here start like a deployment's role.
    let mut made_here = renamed;
    made_here.sort();
    left_over.sort();
    assert_eq!(left_over, made_here, "{state}: left over");
}

#[tokio::test]
async fn the_repair_puts_the_roles_back_as_a_fresh_server_holds_them() {
    // No deployment lives while this holds the lock, so the states below change no other test.
    let _alone = RolesLock::alone().await;
    let mut admin = PgConnection::connect_with(&support::admin_options())
        .await
        .expect("connect as the superuser");
    let group = format!("{ROLE_PREFIX}{:016x}", rand::random::<u64>());
    let databases: Vec<String> = (0..LEFT_OVER_DATABASES)
        .map(|_| format!("{DATABASE_PREFIX}mk{:016x}", rand::random::<u64>()))
        .collect();
    for (state, statements) in states(&group, &databases) {
        eprintln!("{state}");
        for statement in statements {
            sqlx::raw_sql(AssertSqlSafe(statement))
                .execute(&mut admin)
                .await
                .unwrap_or_else(|e| panic!("{state}: {e}"));
        }
        support::repair(&mut admin).await;
        assert_fresh(&mut admin, state).await;
    }
    admin.close().await.expect("close");
}
