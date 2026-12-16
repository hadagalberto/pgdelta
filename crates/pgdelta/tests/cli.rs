//! End-to-end CLI tests: output modes, coloured summaries, rename hints,
//! `--online` rewriting and the `--fail-on-hazard` exit code.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[path = "../../test_support/process.rs"]
mod process;

fn scratch() -> PathBuf {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn temp_sql(name: &str, content: &str) -> PathBuf {
    let path = scratch().join(format!("pgdelta-cli-{}-{name}.sql", std::process::id()));
    std::fs::write(&path, content).unwrap();
    path
}

fn run(args: &[&str]) -> Output {
    process::output(
        Command::new(env!("CARGO_BIN_EXE_pgdelta"))
            .env_remove("PGDELTA_FROM")
            .env_remove("PGDELTA_TO")
            .args(args),
    )
    .expect("running the pgdelta binary")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("UTF-8 CLI output")
}

fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[test]
fn lint_fail_on_hazard_returns_exit_code_two() {
    let file = temp_sql(
        "lint-hazard",
        "DROP TABLE public.old; ALTER TABLE public.t ALTER COLUMN id SET NOT NULL;",
    );
    let path = file.to_string_lossy();
    let failing = run(&["lint", "--color", "never", "--fail-on-hazard", &path]);
    assert_eq!(failing.status.code(), Some(2));
    let stderr = text(&failing.stderr);
    assert!(stderr.contains("drop-table"), "{stderr}");
    assert!(stderr.contains("not-null-scan"), "{stderr}");
    assert!(stderr.contains("Hazards: 2"), "{stderr}");

    let passing = run(&["lint", "--color", "never", &path]);
    assert_eq!(passing.status.code(), Some(0));
    remove(&file);
}

#[test]
fn lint_json_is_machine_readable_without_human_noise() {
    let file = temp_sql(
        "lint-json",
        "ALTER TABLE public.t ADD CONSTRAINT c CHECK (id > 0);",
    );
    let path = file.to_string_lossy();
    let output = run(&["lint", "--json", &path]);
    assert_eq!(output.status.code(), Some(0));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["summary"]["hazards"], 1);
    assert_eq!(json["summary"]["destructive"], 0);
    assert_eq!(
        json["statements"][0]["hazards"][0]["code"],
        "constraint-scan"
    );
    assert!(text(&output.stdout).contains("\"source\""));
    remove(&file);
}

#[test]
fn diff_fail_on_hazard_returns_exit_code_two_with_json_on_stdout() {
    let from = temp_sql("diff-from", "CREATE TABLE public.old (id integer);");
    let to = temp_sql("diff-to", "-- nothing to keep");
    let output = run(&[
        "diff",
        "--from",
        &from.to_string_lossy(),
        "--to",
        &to.to_string_lossy(),
        "--json",
        "--color",
        "never",
        "--fail-on-hazard",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["summary"]["hazards"], 1);
    assert_eq!(
        json["sections"][0]["statements"][0]["hazards"][0]["code"],
        "drop-table"
    );
    assert!(text(&output.stderr).contains("Hazards: 1"));
    remove(&from);
    remove(&to);
}

#[test]
fn diff_online_and_rename_hints_rewrite_the_script() {
    let from = temp_sql(
        "online-from",
        "CREATE TABLE public.users (id integer PRIMARY KEY, email text); \
         CREATE TABLE public.posts (id integer, user_id integer, email text);",
    );
    let to = temp_sql(
        "online-to",
        "CREATE TABLE public.people (id integer PRIMARY KEY, contact text); \
         CREATE TABLE public.posts (id integer, user_id integer NOT NULL, email text); \
         ALTER TABLE public.posts ADD CONSTRAINT posts_user_id_fkey \
           FOREIGN KEY (user_id) REFERENCES public.people(id); \
         CREATE INDEX posts_email_idx ON public.posts (email);",
    );
    let output = run(&[
        "diff",
        "--from",
        &from.to_string_lossy(),
        "--to",
        &to.to_string_lossy(),
        "--online",
        "--rename",
        "table.users=people",
        "--rename",
        "column.people.email=contact",
        "--color",
        "never",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    let sql = text(&output.stdout);
    assert!(sql.contains("RENAME TO \"people\""), "{sql}");
    assert!(
        sql.contains("RENAME COLUMN \"email\" TO \"contact\""),
        "{sql}"
    );
    assert!(sql.contains("FOREIGN KEY"), "{sql}");
    assert!(sql.contains("NOT VALID"), "{sql}");
    assert!(sql.contains("VALIDATE CONSTRAINT"), "{sql}");
    assert!(sql.contains("CREATE INDEX CONCURRENTLY"), "{sql}");
    assert!(sql.contains("Non-transactional section"), "{sql}");
    remove(&from);
    remove(&to);
}

#[test]
fn no_changes_returns_success_with_empty_output() {
    let file = temp_sql("no-changes", "CREATE TABLE public.t (id integer);");
    let path = file.to_string_lossy();
    let output = run(&["diff", "--from", &path, "--to", &path, "--color", "never"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout.len(), 0);
    assert!(text(&output.stderr).contains("no changes"));
    remove(&file);
}

#[test]
fn always_color_emits_ansi_in_the_human_summary() {
    let file = temp_sql("color", "DROP TABLE public.old;");
    let path = file.to_string_lossy();
    let output = run(&["lint", "--color", "always", &path]);
    assert_eq!(output.status.code(), Some(0));
    assert!(
        text(&output.stderr).contains("\u{1b}[31m"),
        "{}",
        text(&output.stderr)
    );
    remove(&file);
}

// Item 11: with `pgdelta diff ... -o out.sql 2>&1 | head -2` the reader
// closes stderr early. The script must still be written (it is written
// before the summary), and the closed stderr must not crash the process.
#[test]
fn output_file_is_written_even_if_stderr_closes() {
    let dir = tempfile::tempdir_in(scratch()).unwrap();
    let from = dir.path().join("from.sql");
    let to = dir.path().join("to.sql");
    let out = dir.path().join("out.sql");
    std::fs::write(&from, "CREATE TABLE old (id int);").unwrap();
    std::fs::write(&to, "CREATE TABLE fresh (id int);").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_pgdelta"))
        .args(["diff", "--color", "never", "--from"])
        .arg(&from)
        .arg("--to")
        .arg(&to)
        .arg("-o")
        .arg(&out)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawning pgdelta");
    drop(child.stderr.take());
    let status = process::wait(&mut child).expect("waiting for pgdelta");

    let script = std::fs::read_to_string(&out).expect("out.sql must exist");
    assert!(
        script.contains("CREATE TABLE \"public\".\"fresh\""),
        "{script}"
    );
    assert!(script.contains("DROP TABLE \"public\".\"old\""), "{script}");
    assert_eq!(status.code(), Some(0), "a closed stderr is not an error");
}

// Item 10a: `--schema` / `--exclude-schema` limit both sides of the diff.
// Two schemas change; only the selected one may appear in the plan.
#[test]
fn schema_filter_limits_the_plan() {
    let dir = tempfile::tempdir_in(scratch()).unwrap();
    let from = dir.path().join("from.sql");
    let to = dir.path().join("to.sql");
    std::fs::write(
        &from,
        "CREATE SCHEMA app; CREATE SCHEMA other;\
         CREATE TABLE app.users (id int);\
         CREATE TABLE other.logs (id int);",
    )
    .unwrap();
    std::fs::write(
        &to,
        "CREATE SCHEMA app; CREATE SCHEMA other;\
         CREATE TABLE app.users (id int, email text);\
         CREATE TABLE other.logs (id int, level text);\
         CREATE TABLE other.audit (id int);",
    )
    .unwrap();
    let (from, to) = (from.to_string_lossy(), to.to_string_lossy());

    let only_app = run(&[
        "diff", "--color", "never", "--from", &from, "--to", &to, "--schema", "app",
    ]);
    assert_eq!(only_app.status.code(), Some(0));
    let script = text(&only_app.stdout);
    assert!(
        script.contains("ALTER TABLE \"app\".\"users\" ADD COLUMN \"email\" text;"),
        "{script}"
    );
    assert!(!script.contains("\"other\""), "{script}");

    let without_app = run(&[
        "diff",
        "--color",
        "never",
        "--from",
        &from,
        "--to",
        &to,
        "--exclude-schema",
        "app",
    ]);
    assert_eq!(without_app.status.code(), Some(0));
    let script = text(&without_app.stdout);
    assert!(!script.contains("\"app\""), "{script}");
    assert!(
        script.contains("CREATE TABLE \"other\".\"audit\""),
        "{script}"
    );
    assert!(
        script.contains("ALTER TABLE \"other\".\"logs\" ADD COLUMN \"level\" text;"),
        "{script}"
    );

    let inspected = run(&["inspect", &to, "--schema", "other"]);
    let json: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(json["schemas"], serde_json::json!(["other"]));
}

// Item 10c: `apply` migrates the `--from` database, so a SQL file there is
// refused before anything is planned or connected.
#[test]
fn apply_requires_a_live_from_database() {
    let dir = tempfile::tempdir_in(scratch()).unwrap();
    let file = dir.path().join("schema.sql");
    std::fs::write(&file, "CREATE TABLE t (id int);").unwrap();
    let path = file.to_string_lossy();
    let output = run(&["apply", "--from", &path, "--to", &path]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("--from must be a postgres:// URL"),
        "{stderr}"
    );
}

// 2026-12 review follow-up: an online SET NOT NULL plan drops the helper
// check it created itself. That drop is not a hazard, so `--fail-on-hazard`
// must pass (exit 0) for a plan whose only risky step was made online-safe.
#[test]
fn online_not_null_plan_passes_fail_on_hazard() {
    let from = temp_sql("nn-from", "CREATE TABLE t (a int);");
    let to = temp_sql("nn-to", "CREATE TABLE t (a int NOT NULL);");
    let output = run(&[
        "diff",
        "--from",
        &from.to_string_lossy(),
        "--to",
        &to.to_string_lossy(),
        "--online",
        "--json",
        "--color",
        "never",
        "--fail-on-hazard",
    ]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["summary"]["hazards"], 0, "{json}");
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert!(json.to_string().contains("DROP CONSTRAINT"), "{json}");
    remove(&from);
    remove(&to);
}
