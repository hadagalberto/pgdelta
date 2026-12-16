//! Live PostgreSQL integration tests (SPEC, Tests section).
//!
//! Runs only when `PGDELTA_TEST_DATABASE_URL` points at a PostgreSQL 13–18
//! server (the CI matrix sets it for each `postgres:13..18` service
//! container). Two properties are checked for every table-driven case:
//!
//! 1. **Convergence** — build `from` and `to` in two databases, apply the
//!    generated migration to the first, introspect both databases via
//!    `pg_catalog`, and assert the diff is empty;
//! 2. **Parity** — introspect a database built from `to.sql` and assert its
//!    model equals the model produced by parsing the same SQL file.
//!
//! A further test loads real `pg_dump --schema-only` output (owners and
//! privileges included) as a declarative source and compares it with the
//! live model, so the dump format itself is covered for every case.
//!
//! A third test checks shadow mode: the SQL-file model must equal the model
//! obtained by executing the same SQL in a shadow database and introspecting
//! it. Cases whose `min_pg_version.txt` exceeds the server version are
//! skipped with a printed reason — never weakened.
//!
//! Introspection is done in-process with `tokio-postgres`, but the
//! convergence authority is an **external `pg_dump` binary** (see
//! [`dump_schema`]): it must be on `PATH`, or `PGDELTA_TEST_PGDUMP` must name
//! the command. CI installs `postgresql-client-18` and points the variable at
//! it, so one client version dumps every server in the 13–18 matrix. The
//! databases are created once and emptied between cases.
//!
//! Connections go through [`pgdelta_core::connect`], so the suite also runs
//! over TLS when the URL carries `sslmode=require` (one CI matrix entry).
//!
//! The case loops collect every failing case and fail once at the end, so a
//! single broken case cannot hide the result of the cases after it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::print_stdout
)]

mod common;

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use proptest::strategy::{Strategy, ValueTree};
use proptest::test_runner::TestRunner;
use tokio::task::JoinHandle;
use tokio_postgres::Client;

use pgdelta_core::introspect::introspect;
use pgdelta_core::{SourceSpec, catalog_from_sql, load_catalog_with_shadow_async, plan};

#[path = "../../test_support/process.rs"]
mod process;

/// Replaces the database name in a `postgres://` URL while preserving the
/// authority and query string.
fn with_database(base: &str, database: &str) -> String {
    let (scheme, rest) = base.split_once("://").expect("URL has a scheme");
    let (authority, tail) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let query = tail.find('?').map_or("", |index| &tail[index..]);
    format!("{scheme}://{authority}/{database}{query}")
}

/// Connects with pgdelta's own connector, which honours `sslmode` in the
/// URL exactly like the CLI does.
async fn connect_test(url: &str) -> (Client, JoinHandle<()>) {
    pgdelta_core::connect(url)
        .await
        .unwrap_or_else(|error| panic!("connecting to the test server: {error}"))
}

/// Applies SQL statement by statement. Splitting is required because a
/// multi-statement simple-query message runs in one implicit transaction,
/// which `CREATE INDEX CONCURRENTLY` forbids (PostgreSQL docs, CREATE INDEX).
/// Explicit `BEGIN`/`COMMIT` statements are sent as statements of their own
/// on the same session, so transaction boundaries in a plan are honoured.
async fn try_apply_sql(client: &Client, sql: &str, context: &str) -> Result<(), String> {
    let statements = pgdelta_core::split_sql_statements(sql)
        .map_err(|error| format!("{context}: splitting SQL: {error}"))?;
    for statement in statements {
        if let Err(error) = client.batch_execute(&statement).await {
            let detail = error
                .as_db_error()
                .map_or_else(|| error.to_string(), |db| db.message().to_owned());
            // Leave the session usable for the next case.
            let _ = client.batch_execute("ROLLBACK").await;
            return Err(format!("{context}: executing {statement:?}: {detail}"));
        }
    }
    Ok(())
}

async fn apply_sql(client: &Client, sql: &str, context: &str) {
    if let Err(message) = try_apply_sql(client, sql, context).await {
        panic!("{message}");
    }
}

/// Fails once, listing every failed case.
fn report_failures(test: &str, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{test}: {} case(s) failed:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// Empties a database between cases: non-default extensions and all user
/// schemas go away, `public` is recreated empty.
async fn reset_database(client: &Client) {
    let extensions = client
        .query(
            "SELECT extname FROM pg_extension WHERE extname <> 'plpgsql'",
            &[],
        )
        .await
        .expect("listing extensions");
    for row in &extensions {
        let name: String = row.get(0);
        client
            .batch_execute(&format!("DROP EXTENSION IF EXISTS \"{name}\" CASCADE"))
            .await
            .unwrap_or_else(|error| panic!("dropping extension {name}: {error}"));
    }
    let schemas = client
        .query(
            "SELECT nspname FROM pg_namespace \
             WHERE nspname NOT IN ('pg_catalog', 'information_schema', 'public') \
               AND nspname NOT LIKE 'pg\\_%'",
            &[],
        )
        .await
        .expect("listing schemas");
    for row in &schemas {
        let name: String = row.get(0);
        client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{name}\" CASCADE"))
            .await
            .unwrap_or_else(|error| panic!("dropping schema {name}: {error}"));
    }
    client
        .batch_execute("DROP SCHEMA IF EXISTS public CASCADE; CREATE SCHEMA public")
        .await
        .expect("resetting the public schema");
}

/// Roles referenced by `GRANT`/`CREATE POLICY ... TO` must exist before the
/// source is applied. Declarative sources assume this; a throwaway database
/// starts with no custom roles.
async fn ensure_roles(client: &Client, sql: &str) {
    let statements = pgdelta_core::split_sql_statements(sql).expect("splitting SQL for roles");
    let mut roles: Vec<String> = Vec::new();
    for statement in statements {
        let upper = statement.to_ascii_uppercase();
        let trimmed = upper.trim_start();
        if !trimmed.starts_with("GRANT ") && !trimmed.starts_with("REVOKE ") {
            continue;
        }
        let words: Vec<&str> = statement
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .collect();
        for index in 0..words.len().saturating_sub(1) {
            if words[index].eq_ignore_ascii_case("TO") || words[index].eq_ignore_ascii_case("FROM")
            {
                let candidate = words[index + 1];
                if !candidate.is_empty()
                    && !candidate.eq_ignore_ascii_case("public")
                    && !roles.iter().any(|role| role == candidate)
                {
                    roles.push(candidate.to_owned());
                }
            }
        }
    }
    for role in roles {
        let lowered = role.to_ascii_lowercase();
        let existing = client
            .query_opt("SELECT 1 FROM pg_roles WHERE rolname = $1", &[&lowered])
            .await
            .expect("checking for a role");
        if existing.is_none() {
            client
                .execute(&format!("CREATE ROLE \"{lowered}\""), &[])
                .await
                .unwrap_or_else(|error| panic!("creating role {role}: {error}"));
        }
    }
}

fn run_suffix(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after the epoch")
        .as_nanos();
    format!("{tag}_{}_{nanos}", std::process::id())
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        !value.is_empty() && !matches!(value.to_ascii_lowercase().as_str(), "0" | "false" | "no")
    })
}

/// True when running in CI without an explicit opt-out. A missing database
/// URL there means the live suite silently did nothing, which must fail the
/// build (review finding 8). CI jobs that deliberately run without a
/// database (the fmt/clippy/unit matrix) set `PGDELTA_SKIP_LIVE_TESTS=1`;
/// the `integration-postgres` jobs set the URL and never skip.
fn in_ci() -> bool {
    env_flag("CI") && !env_flag("PGDELTA_SKIP_LIVE_TESTS")
}

fn test_url() -> Option<String> {
    match std::env::var("PGDELTA_TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Some(url),
        _ => {
            let message = concat!(
                "SKIP: PGDELTA_TEST_DATABASE_URL is unset; live PostgreSQL tests need a ",
                "database URL (set it to postgres://user:pass@localhost:5432/postgres)"
            );
            // Visible even without `--nocapture` (cargo captures stdout, but
            // the line is printed on the test's output channel on failure)
            // and explicit on both streams for interactive runs.
            println!("{message}");
            eprintln!("{message}");
            assert!(
                !in_ci(),
                "PGDELTA_TEST_DATABASE_URL is unset in CI: live PostgreSQL tests must \
                 not silently pass without a database"
            );
            None
        }
    }
}

/// Reads the server major version; versions outside 13–18 are rejected so a
/// misconfigured CI job cannot silently test an unsupported server.
async fn supported_major(client: &Client) -> i32 {
    let version: String = client
        .query_one("SHOW server_version_num", &[])
        .await
        .expect("reading server_version_num")
        .get(0);
    let major: i32 = version.parse::<i32>().expect("numeric server_version_num") / 10_000;
    assert!(
        (13..=18).contains(&major),
        "PostgreSQL {major} is outside the supported 13–18 range"
    );
    println!("PostgreSQL {major}: running live introspection suite");
    major
}

async fn create_database(admin: &Client, name: &str) {
    admin
        .execute(&format!("CREATE DATABASE \"{name}\""), &[])
        .await
        .unwrap_or_else(|error| panic!("creating database {name}: {error}"));
}

async fn drop_database(admin: &Client, name: &str) {
    admin
        .execute(
            &format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"),
            &[],
        )
        .await
        .unwrap_or_else(|error| panic!("dropping database {name}: {error}"));
}

/// Canonical form of a view query for parity comparisons. `pg_get_viewdef`
/// adds redundant parentheses and explicit casts to literals that the SQL
/// source did not spell out; both are representation, not schema.
fn canonical_query(text: &str, relations: &[String]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == ':' && chars.get(index + 1) == Some(&':') {
            index += 2;
            while index < chars.len()
                && (chars[index].is_alphanumeric()
                    || chars[index] == '_'
                    || chars[index] == '.'
                    || chars[index] == '"')
            {
                index += 1;
            }
            continue;
        }
        // Replace parentheses with a space so `WHERE(expr)` and
        // `WHERE expr` canonicalise identically.
        out.push(if chars[index] == '(' || chars[index] == ')' {
            ' '
        } else {
            chars[index]
        });
        index += 1;
    }
    let mut out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    // Older servers qualify every column reference with its relation name;
    // newer ones omit it when unambiguous. The model stores the query as
    // written in the SQL source, which is unqualified.
    for relation in relations {
        out = out.replace(&format!("{relation}."), "");
    }
    out
}

fn relation_names(catalog: &pgdelta_core::Catalog) -> Vec<String> {
    catalog
        .tables
        .keys()
        .chain(catalog.views.keys())
        .map(|(_, name)| name.clone())
        .collect()
}

/// Reduces representation-only differences between an introspected model and
/// a SQL-file model. Every adjustment here reflects information the catalog
/// cannot preserve (build instructions, delimiters, default spellings).
fn normalize_for_comparison(catalog: &mut pgdelta_core::Catalog) {
    let relations = relation_names(catalog);
    // CONCURRENTLY is a build-time instruction, not catalog state.
    for index in catalog.indexes.values_mut() {
        index.concurrent = false;
    }
    // `pg_proc.prosrc` stores bodies without dollar-quote delimiters.
    for routine in catalog.routines.values_mut() {
        let body = &routine.body;
        if body.len() >= 4 && body.starts_with("$$") && body.ends_with("$$") {
            routine.body = body[2..body.len() - 2].to_owned();
        }
    }
    // Role names are case-insensitive in PostgreSQL.
    for policy in catalog.policies.values_mut() {
        policy.roles = policy
            .roles
            .iter()
            .map(|role| role.to_ascii_uppercase())
            .collect();
    }
    for view in catalog.views.values_mut() {
        view.query = canonical_query(&view.query, &relations);
    }
    for partition in catalog.partitions.values_mut() {
        partition.bound = canonical_query(&partition.bound, &relations);
    }
}

/// Independent convergence oracle: `pg_dump --schema-only` of a database.
///
/// Privileges are dumped (no `--no-privileges`): both databases belong to
/// the same server and owner, so their ACLs only differ when a migration's
/// `GRANT`/`REVOKE` statements are wrong (for example a quoted `"PUBLIC"`
/// that names a role instead of the pseudo-role).
///
/// pgdelta's own introspection cannot be the oracle — anything it misses
/// converges by definition (review finding 9). The command is configurable:
///
/// * default: `pg_dump --schema-only --no-owner {url}`
/// * Docker Desktop: `PGDELTA_TEST_PGDUMP='docker exec <container> pg_dump
///   --schema-only --no-owner -U <user> -d {db}'`
///
/// `{url}` and `{db}` are substituted from the test database URL.
fn dump_schema(url: &str, context: &str) -> String {
    normalize_dump(&run_pg_dump(url, context, false))
}

/// Runs the configured `pg_dump` command and returns its raw output. With
/// `with_owners`, `--no-owner` is removed so the output carries the
/// `ALTER ... OWNER TO` statements a real dump has.
fn run_pg_dump(url: &str, context: &str, with_owners: bool) -> String {
    let mut template = std::env::var("PGDELTA_TEST_PGDUMP")
        .unwrap_or_else(|_| "pg_dump --schema-only --no-owner {url}".to_owned());
    if with_owners {
        template = template.replace(" --no-owner", "");
    }
    let database = url
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default();
    let command = template.replace("{url}", url).replace("{db}", database);
    let parts: Vec<&str> = command.split_whitespace().collect();
    assert!(!parts.is_empty(), "empty PGDELTA_TEST_PGDUMP command");
    let output = process::output(Command::new(parts[0]).args(&parts[1..]))
        .unwrap_or_else(|error| panic!("{context}: running pg_dump: {error}"));
    assert!(
        output.status.success(),
        "{context}: pg_dump failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Removes representation-only lines from a `pg_dump` stream. PostgreSQL 18
/// adds `\restrict`/`\unrestrict` lines containing a random token.
fn normalize_dump(text: &str) -> String {
    text.lines()
        .filter(|line| {
            !line.starts_with("\\restrict ")
                && !line.starts_with("\\unrestrict")
                && !line.starts_with("-- Dumped by ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Converges one case: build `from` and `to`, apply the planned migration
/// (planned with the case's own options), and compare both `pg_dump`
/// outputs. Returns a description of the first failure.
async fn converge_case(
    case: &common::Case,
    from_client: &Client,
    to_client: &Client,
    from_url: &str,
    to_url: &str,
) -> Result<(), String> {
    reset_database(from_client).await;
    reset_database(to_client).await;
    ensure_roles(from_client, &case.from_sql).await;
    ensure_roles(from_client, &case.to_sql).await;
    try_apply_sql(
        from_client,
        &case.from_sql,
        &format!("{}: from.sql", case.name),
    )
    .await?;

    let from_model = catalog_from_sql(&case.from_sql, "from.sql")
        .map_err(|error| format!("{}: parsing from.sql: {error}", case.name))?;
    let to_model = catalog_from_sql(&case.to_sql, "to.sql")
        .map_err(|error| format!("{}: parsing to.sql: {error}", case.name))?;
    let planned = case.plan(&from_model, &to_model);
    try_apply_sql(
        from_client,
        &pgdelta_core::plan::render_sql(&planned),
        &format!("{}: migration", case.name),
    )
    .await?;

    try_apply_sql(to_client, &case.to_sql, &format!("{}: to.sql", case.name)).await?;

    let converged = introspect(from_client).await.map_err(|error| {
        format!(
            "{}: introspecting the migrated database: {error}",
            case.name
        )
    })?;
    let target = introspect(to_client)
        .await
        .map_err(|error| format!("{}: introspecting the target: {error}", case.name))?;
    let verification = plan(&converged, &target, "<after>", "<target>")
        .map_err(|error| format!("{}: verifying: {error}", case.name))?;
    if !verification.is_empty() {
        return Err(format!(
            "{}: models differ:\n{}",
            case.name,
            pgdelta_core::plan::render_sql(&verification)
        ));
    }
    // Independent oracle: the two schemas must produce byte-identical
    // `pg_dump --schema-only` output (privileges included). pgdelta
    // introspection is only a diagnostic aid, never the convergence
    // authority.
    let after_dump = without_renamed_not_null_names(&dump_schema(from_url, &case.name), case);
    let target_dump = without_renamed_not_null_names(&dump_schema(to_url, &case.name), case);
    if after_dump != target_dump {
        return Err(format!(
            "{}: pg_dump --schema-only convergence failed (migrated vs target):\n{}",
            case.name,
            first_difference(&after_dump, &target_dump)
        ));
    }
    Ok(())
}

/// PostgreSQL 18 stores NOT NULL as a named constraint
/// (`<table>_<column>_not_null`), and `ALTER TABLE ... RENAME` keeps that
/// name, exactly as a hand-written rename would. pgdelta does not model
/// NOT NULL constraint names (documented in docs/parser.md), so for cases
/// with `--rename` hints only, a NOT NULL constraint whose name derives
/// from a hinted old name is compared without its name (item 10b). Any
/// other named NOT NULL still has to match byte for byte.
fn without_renamed_not_null_names(dump: &str, case: &common::Case) -> String {
    if case.options.renames.is_empty() {
        return dump.to_owned();
    }
    let derived = |name: &str| {
        name.ends_with("_not_null")
            && case.options.renames.iter().any(|hint| {
                name.starts_with(&format!("{}_", hint.old))
                    || name.contains(&format!("_{}_not_null", hint.old))
            })
    };
    dump.lines()
        .map(|line| {
            let Some(at) = line.find(" CONSTRAINT ") else {
                return line.to_owned();
            };
            let rest = &line[at + " CONSTRAINT ".len()..];
            match rest.split_once(" NOT NULL") {
                Some((name, tail)) if derived(name.trim_matches('"')) => {
                    format!("{} NOT NULL{tail}", &line[..at])
                }
                _ => line.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first differing line of two dumps, with a little context.
fn first_difference(left: &str, right: &str) -> String {
    let left: Vec<&str> = left.lines().collect();
    let right: Vec<&str> = right.lines().collect();
    let index = left
        .iter()
        .zip(&right)
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| left.len().min(right.len()));
    let from = index.saturating_sub(3);
    let show =
        |lines: &[&str]| lines[from.min(lines.len())..(index + 4).min(lines.len())].join("\n");
    format!(
        "--- migrated (line {}):\n{}\n--- target:\n{}",
        index + 1,
        show(&left),
        show(&right)
    )
}

/// The TLS matrix entry must really run over TLS: `sslmode=require` with
/// pgdelta's own connector, checked through `pg_stat_ssl` (PostgreSQL docs,
/// `pg_stat_ssl`).
#[tokio::test]
async fn tls_matrix_entry_is_encrypted() {
    let Some(base) = test_url() else {
        return;
    };
    let (client, driver) = connect_test(&base).await;
    let encrypted: bool = client
        .query_one(
            "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
            &[],
        )
        .await
        .expect("reading pg_stat_ssl")
        .get(0);
    if env_flag("PGDELTA_TEST_EXPECT_TLS") {
        assert!(encrypted, "the TLS job connected without TLS");
        println!("connected over TLS");
    }
    drop(client);
    driver.abort();
}

#[tokio::test]
async fn generated_migration_converges_on_live_postgres() {
    let Some(base) = test_url() else {
        return;
    };
    let (admin, admin_driver) = connect_test(&base).await;
    let major = supported_major(&admin).await;

    let from_db = run_suffix("pgdelta_from");
    let to_db = run_suffix("pgdelta_to");
    create_database(&admin, &from_db).await;
    create_database(&admin, &to_db).await;
    let from_url = with_database(&base, &from_db);
    let to_url = with_database(&base, &to_db);
    let (from_client, from_driver) = connect_test(&from_url).await;
    let (to_client, to_driver) = connect_test(&to_url).await;

    let mut failures = Vec::new();
    let sequence_cases = common::sequence_boundary_cases()
        .into_iter()
        .map(|(case, _)| case);
    for case in common::load_cases().into_iter().chain(sequence_cases) {
        if case.min_pg_version > major {
            eprintln!(
                "SKIP: {} needs PostgreSQL {}+ (server is {major})",
                case.name, case.min_pg_version
            );
            continue;
        }
        println!("converging {}", case.name);
        if let Err(message) =
            converge_case(&case, &from_client, &to_client, &from_url, &to_url).await
        {
            println!("FAILED {}", case.name);
            failures.push(message);
        }
    }
    drop(from_client);
    from_driver.abort();
    drop(to_client);
    to_driver.abort();
    drop_database(&admin, &from_db).await;
    drop_database(&admin, &to_db).await;
    admin_driver.abort();
    report_failures("pg_dump convergence", &failures);
}

/// Property test whose convergence oracle is `pg_dump --schema-only`.
///
/// The extended generator produces same-named indexes with different
/// definitions, routine body changes, enum removals and view-on-matview
/// chains — the shapes that the circular introspection oracle let through.
#[tokio::test]
async fn rich_generated_migration_converges_with_pgdump_oracle() {
    let Some(base) = test_url() else {
        return;
    };
    let (admin, admin_driver) = connect_test(&base).await;
    supported_major(&admin).await;
    let from_db = run_suffix("pgdelta_rich_from");
    let to_db = run_suffix("pgdelta_rich_to");
    create_database(&admin, &from_db).await;
    create_database(&admin, &to_db).await;
    let from_url = with_database(&base, &from_db);
    let to_url = with_database(&base, &to_db);
    let (from_client, from_driver) = connect_test(&from_url).await;
    let (to_client, to_driver) = connect_test(&to_url).await;

    let strategy = common::any_rich_catalog();
    let mut runner = TestRunner::deterministic();
    for iteration in 0..16 {
        let a = strategy
            .new_tree(&mut runner)
            .expect("generating catalog a")
            .current();
        let b = strategy
            .new_tree(&mut runner)
            .expect("generating catalog b")
            .current();
        println!("rich property iteration {iteration}");
        reset_database(&from_client).await;
        reset_database(&to_client).await;
        let empty = pgdelta_core::Catalog::new();
        let create_a = pgdelta_core::plan::render_sql(
            &plan(&empty, &a, "<empty>", "<a>").expect("planning a"),
        );
        let create_b = pgdelta_core::plan::render_sql(
            &plan(&empty, &b, "<empty>", "<b>").expect("planning b"),
        );
        apply_sql(&from_client, &create_a, "rich a").await;
        apply_sql(&to_client, &create_b, "rich b").await;
        let migration = pgdelta_core::plan::render_sql(
            &plan(&a, &b, "<a>", "<b>").expect("planning migration"),
        );
        apply_sql(&from_client, &migration, "rich migration").await;

        let after_dump = dump_schema(&from_url, "rich property");
        let target_dump = dump_schema(&to_url, "rich property");
        assert_eq!(
            after_dump, target_dump,
            "rich property iteration {iteration}: pg_dump convergence failed"
        );
    }

    drop(from_client);
    from_driver.abort();
    drop(to_client);
    to_driver.abort();
    drop_database(&admin, &from_db).await;
    drop_database(&admin, &to_db).await;
    admin_driver.abort();
}

#[tokio::test]
async fn sql_file_model_matches_live_model() {
    let Some(base) = test_url() else {
        return;
    };
    let (admin, admin_driver) = connect_test(&base).await;
    let major = supported_major(&admin).await;
    let database = run_suffix("pgdelta_parity");
    create_database(&admin, &database).await;
    let url = with_database(&base, &database);
    let (client, driver) = connect_test(&url).await;

    let mut failures = Vec::new();
    for case in common::load_cases() {
        if case.min_pg_version > major {
            eprintln!(
                "SKIP: {} needs PostgreSQL {}+ (server is {major})",
                case.name, case.min_pg_version
            );
            continue;
        }
        println!("parity {}", case.name);
        reset_database(&client).await;
        ensure_roles(&client, &case.to_sql).await;
        apply_sql(&client, &case.to_sql, &case.name).await;
        let live = introspect(&client)
            .await
            .unwrap_or_else(|error| panic!("introspecting {}: {error}", case.name));
        let parsed = catalog_from_sql(&case.to_sql, "to.sql").expect("parsing to.sql");
        // Physical column/constraint order is not part of the schema
        // contract (PostgreSQL cannot reorder columns without a rewrite),
        // so compare with the shared, order-insensitive equivalence check.
        let mut live = live;
        let mut parsed = parsed;
        normalize_for_comparison(&mut live);
        normalize_for_comparison(&mut parsed);
        let context = format!("{}: parity", case.name);
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            common::assert_equivalent(&live, &parsed, &context);
        })) {
            failures.push(panic_message(&panic, &context));
        }
    }
    drop(client);
    driver.abort();
    drop_database(&admin, &database).await;
    admin_driver.abort();
    report_failures("SQL-file/live parity", &failures);
}

/// `pg_dump --schema-only` output is a supported declarative source: for
/// every case, build `to.sql`, dump it with owners and privileges, load the
/// dump with pgdelta and compare the result with the live introspection.
///
/// When `PGDELTA_TEST_DUMP_DIR` is set, each raw dump is written there (CI
/// uploads the PostgreSQL 17 ones as an artifact; one of them is committed
/// as `tests/fixtures/pg_dump_17_schema.sql` for the offline test).
#[tokio::test]
async fn pg_dump_output_loads_and_matches_live() {
    let Some(base) = test_url() else {
        return;
    };
    let (admin, admin_driver) = connect_test(&base).await;
    let major = supported_major(&admin).await;
    let database = run_suffix("pgdelta_dumpin");
    create_database(&admin, &database).await;
    let url = with_database(&base, &database);
    let (client, driver) = connect_test(&url).await;
    let dump_dir = std::env::var("PGDELTA_TEST_DUMP_DIR").ok();

    let mut failures = Vec::new();
    for case in common::load_cases() {
        if case.min_pg_version > major {
            continue;
        }
        println!("pg_dump input {}", case.name);
        reset_database(&client).await;
        ensure_roles(&client, &case.to_sql).await;
        apply_sql(&client, &case.to_sql, &case.name).await;
        let mut live = introspect(&client)
            .await
            .unwrap_or_else(|error| panic!("introspecting {}: {error}", case.name));
        let dump = run_pg_dump(&url, &case.name, true);
        if let Some(dir) = &dump_dir {
            std::fs::create_dir_all(dir).expect("creating the dump directory");
            std::fs::write(
                std::path::Path::new(dir).join(format!("{}.sql", case.name)),
                &dump,
            )
            .expect("writing a dump");
        }
        let context = format!("{}: pg_dump input", case.name);
        let mut parsed = match catalog_from_sql(&dump, "pg_dump") {
            Ok(parsed) => parsed,
            Err(error) => {
                failures.push(format!("{context}: the dump does not load: {error}"));
                continue;
            }
        };
        // Every difference, not just the first diverging collection: the
        // plan between the two models lists them all.
        let differences: Vec<String> = plan(&live, &parsed, "live", "pg_dump").map_or_else(
            |error| vec![format!("planning failed: {error}")],
            |plan| {
                plan.statements()
                    .into_iter()
                    .map(|s| s.sql.clone())
                    .collect()
            },
        );
        normalize_for_comparison(&mut live);
        normalize_for_comparison(&mut parsed);
        // Known limitation (docs/IMPROVEMENTS-2026-12.md, item 3): view
        // bodies are compared as text, and pg_dump runs with an empty
        // search_path, so it qualifies every relation (`public.t`). Both
        // sides are canonicalised like the parity test does, plus the
        // qualifier; use `--shadow` to compare view bodies deparsed by the
        // same server.
        for view in live.views.values_mut().chain(parsed.views.values_mut()) {
            view.query = view.query.replace("public.", "");
        }
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            common::assert_equivalent(&live, &parsed, &context);
        })) {
            failures.push(format!(
                "{}\n    live -> pg_dump plan: {differences:?}",
                panic_message(&panic, &context)
            ));
        }
    }
    drop(client);
    driver.abort();
    drop_database(&admin, &database).await;
    admin_driver.abort();
    report_failures("pg_dump input", &failures);
}

fn panic_message(panic: &Box<dyn std::any::Any + Send>, context: &str) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| format!("{context}: assertion failed"))
}

#[tokio::test]
async fn shadow_mode_matches_sql_file_model() {
    let Some(base) = test_url() else {
        return;
    };
    let (admin, admin_driver) = connect_test(&base).await;
    let major = supported_major(&admin).await;

    for case in common::load_cases() {
        if case.min_pg_version > major {
            continue;
        }
        println!("shadow {}", case.name);
        // Roles are cluster-wide, so creating them once here is enough for
        // each temporary database that `load_catalog_with_shadow_async` creates.
        ensure_roles(&admin, &case.to_sql).await;
        let dir = common::cases_root().join(&case.name);
        let spec = SourceSpec::SqlFile(dir.join("to.sql"));
        let shadow = load_catalog_with_shadow_async(&spec, Some(&base))
            .await
            .unwrap_or_else(|error| panic!("shadow mode for {}: {error}", case.name));
        let parsed = catalog_from_sql(&case.to_sql, "to.sql").expect("parsing to.sql");
        let mut shadow = shadow;
        let mut parsed = parsed;
        normalize_for_comparison(&mut shadow);
        normalize_for_comparison(&mut parsed);
        common::assert_equivalent(&shadow, &parsed, &format!("{}: shadow mode", case.name));
    }
    admin_driver.abort();
}

/// Runs a plan the way its script says: each transactional section as one
/// `BEGIN ... COMMIT` batch, each non-transactional statement on its own
/// (a multi-statement query string is an implicit transaction block, where
/// `CREATE INDEX CONCURRENTLY` is refused).
fn section_batches(plan: &pgdelta_core::Plan) -> Vec<String> {
    let mut batches = Vec::new();
    for section in &plan.sections {
        let set = if section.transactional {
            "SET LOCAL"
        } else {
            "SET"
        };
        let mut settings = String::new();
        if let Some(value) = &plan.timeouts.lock_timeout {
            settings += &[set, " lock_timeout = '", value, "';\n"].concat();
        }
        if let Some(value) = &plan.timeouts.statement_timeout {
            settings += &[set, " statement_timeout = '", value, "';\n"].concat();
        }
        if section.transactional {
            let body: Vec<&str> = section.statements.iter().map(|s| s.sql.as_str()).collect();
            batches.push(format!("BEGIN;\n{settings}{}\nCOMMIT;", body.join("\n")));
        } else {
            for statement in &section.statements {
                if !settings.is_empty() {
                    batches.push(settings.clone());
                }
                batches.push(statement.sql.clone());
            }
        }
    }
    batches
}

/// Improvement item 4: with `--online`, `VALIDATE CONSTRAINT` runs in its
/// own transaction, so while it scans the table the session holds only
/// SHARE UPDATE EXCLUSIVE on it (ALTER TABLE docs) — never the ACCESS
/// EXCLUSIVE that `ADD CONSTRAINT ... CHECK` took (locks last until the end
/// of their transaction, Explicit Locking). Session B watches `pg_locks`
/// while session A validates a deliberately slow CHECK. The whole phased
/// plan must also run and converge.
#[tokio::test]
async fn online_plan_never_holds_access_exclusive_during_validate() {
    let Some(base) = test_url() else {
        return;
    };
    let (admin, admin_driver) = connect_test(&base).await;
    let database = run_suffix("pgdelta_online");
    create_database(&admin, &database).await;
    let url = with_database(&base, &database);
    let (session_a, driver_a) = connect_test(&url).await;
    let (session_b, driver_b) = connect_test(&url).await;
    let session_a = std::sync::Arc::new(session_a);

    // 1500 rows x 2 ms per row: the validation scan takes about 3 s.
    let from_sql = "CREATE FUNCTION slow_positive(v integer) RETURNS boolean \
                    LANGUAGE plpgsql IMMUTABLE AS $$ BEGIN PERFORM pg_sleep(0.002); RETURN v > 0; END $$;\n\
                    CREATE TABLE t (id integer NOT NULL, a integer);\n";
    let to_sql = "CREATE FUNCTION slow_positive(v integer) RETURNS boolean \
                  LANGUAGE plpgsql IMMUTABLE AS $$ BEGIN PERFORM pg_sleep(0.002); RETURN v > 0; END $$;\n\
                  CREATE TABLE t (id integer NOT NULL, a integer NOT NULL, \
                  CONSTRAINT t_a_slow CHECK (slow_positive(a)));\n\
                  CREATE INDEX t_a_idx ON t (a);\n";
    apply_sql(&session_a, from_sql, "online: from").await;
    apply_sql(
        &session_a,
        "INSERT INTO t SELECT g, g FROM generate_series(1, 1500) AS g;",
        "online: rows",
    )
    .await;
    let from_model = catalog_from_sql(from_sql, "from.sql").expect("from.sql");
    let to_model = catalog_from_sql(to_sql, "to.sql").expect("to.sql");
    let planned = pgdelta_core::plan_with_options(
        &from_model,
        &to_model,
        "<from>",
        "<to>",
        &pgdelta_core::PlanOptions {
            online: true,
            ..pgdelta_core::PlanOptions::default()
        },
    )
    .expect("online plan");
    let pid: i32 = session_a
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .expect("backend pid")
        .get(0);

    let mut observed = std::collections::BTreeSet::new();
    let mut validated_slow = false;
    for batch in section_batches(&planned) {
        if !batch.contains("VALIDATE CONSTRAINT \"t_a_slow\"") {
            session_a
                .batch_execute(&batch)
                .await
                .unwrap_or_else(|error| panic!("online batch failed: {error}\n{batch}"));
            continue;
        }
        validated_slow = true;
        let runner = std::sync::Arc::clone(&session_a);
        let task = tokio::spawn(async move { runner.batch_execute(&batch).await });
        while !task.is_finished() {
            let rows = session_b
                .query(
                    "SELECT mode FROM pg_locks \
                     WHERE pid = $1 AND granted AND relation = 'public.t'::regclass",
                    &[&pid],
                )
                .await
                .expect("reading pg_locks");
            for row in rows {
                observed.insert(row.get::<_, String>(0));
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        task.await
            .expect("validate task")
            .expect("VALIDATE CONSTRAINT failed");
    }
    assert!(validated_slow, "the plan has no VALIDATE for t_a_slow");
    println!("locks held on t during VALIDATE: {observed:?}");
    assert!(
        observed.contains("ShareUpdateExclusiveLock"),
        "the poll never saw the validation running: {observed:?}"
    );
    assert!(
        !observed.contains("AccessExclusiveLock") && !observed.contains("ShareRowExclusiveLock"),
        "VALIDATE ran under ADD CONSTRAINT's lock: {observed:?}"
    );

    let mut live = introspect(&session_a).await.expect("introspecting");
    let mut expected = to_model;
    normalize_for_comparison(&mut live);
    normalize_for_comparison(&mut expected);
    common::assert_equivalent(&live, &expected, "online plan applied live");

    drop(session_b);
    driver_b.abort();
    drop(session_a);
    driver_a.abort();
    drop_database(&admin, &database).await;
    admin_driver.abort();
}

/// Improvement item 10c: `pgdelta apply` runs the phased plan block by
/// block and stops at the first error. Expected behaviour, from the
/// PostgreSQL docs: `VALIDATE CONSTRAINT` fails while a row violates the
/// check (ALTER TABLE, Notes), the block holding it is rolled back, and
/// blocks committed before it stay applied (a COMMIT is durable).
#[tokio::test]
async fn apply_executes_phases_and_stops_on_error() {
    let Some(base) = test_url() else {
        return;
    };
    let (admin, admin_driver) = connect_test(&base).await;
    let database = run_suffix("pgdelta_apply");
    create_database(&admin, &database).await;
    let url = with_database(&base, &database);
    let (client, driver) = connect_test(&url).await;
    let online = pgdelta_core::PlanOptions {
        online: true,
        ..pgdelta_core::PlanOptions::default()
    };

    // 1. A clean run converges and reports every statement once.
    let from_sql = "CREATE TABLE t (id integer NOT NULL, a integer);\n";
    let to_sql = "CREATE TABLE t (id integer NOT NULL, a integer, \
                  CONSTRAINT t_id_positive CHECK (id > 0));\n\
                  CREATE INDEX t_a_idx ON t (a);\n";
    apply_sql(&client, from_sql, "apply: from").await;
    apply_sql(
        &client,
        "INSERT INTO t VALUES (1, 1), (2, 2);",
        "apply: rows",
    )
    .await;
    let from_model = catalog_from_sql(from_sql, "from.sql").expect("from.sql");
    let to_model = catalog_from_sql(to_sql, "to.sql").expect("to.sql");
    let planned =
        pgdelta_core::plan_with_options(&from_model, &to_model, "<from>", "<to>", &online)
            .expect("online plan");
    assert!(planned.sections.len() >= 3, "a phased plan: {planned:?}");
    let mut seen = Vec::new();
    let executed = pgdelta_core::execute_plan(&client, &planned, |done| {
        seen.push(done.sql.clone());
    })
    .await
    .expect("the clean plan applies");
    let all: Vec<String> = planned.statements().iter().map(|s| s.sql.clone()).collect();
    assert_eq!(seen, all);
    assert_eq!(executed.len(), all.len());
    let mut live = introspect(&client).await.expect("introspecting");
    let mut expected = to_model.clone();
    normalize_for_comparison(&mut live);
    normalize_for_comparison(&mut expected);
    common::assert_equivalent(&live, &expected, "apply: converged");

    // 2. A violating row: ADD ... NOT VALID commits, VALIDATE fails, and
    // the later CONCURRENTLY section never runs.
    let next_sql = "CREATE TABLE t (id integer NOT NULL, a integer, \
                    CONSTRAINT t_id_positive CHECK (id > 0), \
                    CONSTRAINT t_a_small CHECK (a < 100));\n\
                    CREATE INDEX t_a_idx ON t (a);\n\
                    CREATE INDEX t_id_idx ON t (id);\n";
    apply_sql(&client, "INSERT INTO t VALUES (3, 500);", "apply: bad row").await;
    let next_model = catalog_from_sql(next_sql, "next.sql").expect("next.sql");
    let planned =
        pgdelta_core::plan_with_options(&to_model, &next_model, "<to>", "<next>", &online)
            .expect("second plan");
    let mut seen = Vec::new();
    let error = pgdelta_core::execute_plan(&client, &planned, |done| {
        seen.push(done.sql.clone());
    })
    .await
    .expect_err("VALIDATE must fail on the violating row");
    let message = error.to_string();
    assert!(message.contains("VALIDATE CONSTRAINT"), "{message}");
    assert!(
        seen.iter()
            .any(|sql| sql.contains("ADD CONSTRAINT \"t_a_small\"") && sql.contains("NOT VALID")),
        "the first block ran: {seen:?}"
    );
    assert!(!seen.iter().any(|sql| sql.contains("t_id_idx")), "{seen:?}");
    let state: Vec<(String, bool)> = client
        .query(
            "SELECT conname::text, convalidated FROM pg_constraint \
             WHERE conrelid = 't'::regclass AND contype = 'c' ORDER BY 1",
            &[],
        )
        .await
        .expect("reading constraints")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        state,
        [
            ("t_a_small".to_owned(), false),
            ("t_id_positive".to_owned(), true)
        ]
    );
    let index: Option<String> = client
        .query_one("SELECT to_regclass('public.t_id_idx')::text", &[])
        .await
        .expect("looking up the index")
        .get(0);
    assert_eq!(index, None, "execution must stop at the failure");

    drop(client);
    driver.abort();
    drop_database(&admin, &database).await;
    admin_driver.abort();
}
