//! Hostile-input regression tests (milestone 5).
//!
//! These drive the real CLI binary with malformed text, BOM/CRLF input,
//! Windows-style paths, empty and oversized files, and deeply nested
//! expressions. The contract is: never panic, never silently accept bad
//! DDL, and report a source-located error with exit code 1 (or a clap usage
//! error with exit code 2).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[path = "../../test_support/process.rs"]
mod process;

/// A per-test scratch directory, removed when the test ends (also when it
/// panics), so runs never leave fixtures behind in the temp directory.
struct Work(tempfile::TempDir);

impl Work {
    fn new() -> Self {
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
        std::fs::create_dir_all(&scratch).expect("creating target");
        Work(tempfile::tempdir_in(scratch).expect("creating the hostile-input workspace"))
    }

    fn path(&self) -> PathBuf {
        self.0.path().to_owned()
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.path().join(name);
        std::fs::write(&path, bytes).expect("writing a fixture");
        path
    }

    fn text(&self, name: &str, content: &str) -> PathBuf {
        self.write(name, content.as_bytes())
    }
}

fn path_str(path: &Path) -> &str {
    path.to_str()
        .expect("fixture paths are UTF-8 on the test host")
}

fn run(args: &[&str]) -> Output {
    run_with_environment(args, &[])
}

fn run_with_environment(args: &[&str], environment: &[(&str, &str)]) -> Output {
    // For database errors, a loopback fake accepts the connection and
    // closes it before authentication. No test connects to a real server.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done, stopped) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            stopped.recv_timeout(std::time::Duration::from_millis(5))
        {
            if listener.accept().is_ok() {
                return;
            }
        }
    });
    let redirect = |arg: &str| {
        arg.replace("127.0.0.1:1/", &format!("127.0.0.1:{port}/"))
            .replace("port=1 ", &format!("port={port} "))
            .replace("@host/", &format!("@127.0.0.1:{port}/"))
            .replace(
                "host=db.example port=5432",
                &format!("host=127.0.0.1 port={port}"),
            )
    };
    let args = args.iter().map(|arg| redirect(arg));
    let result = process::output(
        Command::new(env!("CARGO_BIN_EXE_pgdelta"))
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .args(args)
            // --from/--to fall back to these; keep the tests independent of
            // the caller's environment.
            .env_remove("PGDELTA_FROM")
            .env_remove("PGDELTA_TO")
            .env_remove("PGPASSWORD")
            .env(
                "PGPASSFILE",
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/absent-pgpass"),
            )
            .envs(
                environment
                    .iter()
                    .map(|(key, value)| (key, redirect(value))),
            ),
    );
    drop(done);
    server.join().unwrap();
    result.expect("running the pgdelta binary")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn bom_crlf_and_missing_semicolon_are_accepted() {
    let work = Work::new();
    // A real UTF-8 BOM (EF BB BF) plus CRLF line endings and no trailing
    // semicolon: all legal at a schema-file boundary.
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(b"CREATE TABLE public.t (id integer)\r\n");
    let source = work.write("bom_crlf.sql", &bytes);
    let output = run(&["inspect", path_str(&source)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["tables"].as_array().unwrap().len(), 1);
    assert_eq!(json["tables"][0]["name"], "t");
}

#[test]
fn empty_sources_diff_to_no_changes() {
    let work = Work::new();
    let empty = work.text("empty.sql", "");
    let output = run(&[
        "diff",
        "--from",
        path_str(&empty),
        "--to",
        path_str(&empty),
        "--color",
        "never",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout.len(), 0);
    assert!(stderr(&output).contains("no changes"));
}

#[test]
fn unterminated_string_and_comment_are_reported_not_panics() {
    let work = Work::new();
    let string = work.text(
        "unterminated_string.sql",
        "CREATE TABLE t (a text DEFAULT 'oops);",
    );
    let output = run(&["inspect", path_str(&string)]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("parse error"),
        "{}",
        stderr(&output)
    );

    let comment = work.text(
        "unterminated_comment.sql",
        "CREATE TABLE t (a text); /* never closed",
    );
    let output = run(&["inspect", path_str(&comment)]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("parse error"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn nul_byte_input_is_rejected_cleanly() {
    let work = Work::new();
    let mut bytes = b"CREATE TABLE ".to_vec();
    bytes.push(0);
    bytes.extend_from_slice(b"t (a integer);");
    let source = work.write("nul.sql", &bytes);
    let output = run(&["inspect", path_str(&source)]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("pgdelta:"));
    assert!(!stderr(&output).contains("panic"), "{}", stderr(&output));
}

#[test]
fn deeply_nested_expression_is_rejected_without_stack_overflow() {
    let work = Work::new();
    let depth = 2_000;
    let sql = format!(
        "CREATE TABLE t (a integer CHECK {} a > 0 {});",
        "(".repeat(depth),
        ")".repeat(depth)
    );
    let source = work.text("deep.sql", &sql);
    let output = run(&["inspect", path_str(&source)]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("nesting depth"),
        "{}",
        stderr(&output)
    );
    // The same guard protects `lint`, which uses the shared tokenizer.
    let output = run(&["lint", path_str(&source)]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("nesting depth"));
}

#[test]
fn wide_schema_with_thousands_of_columns_is_handled() {
    let work = Work::new();
    let columns = (1..=5_000)
        .map(|i| format!("c{i} integer"))
        .collect::<Vec<_>>()
        .join(", ");
    let source = work.text(
        "wide.sql",
        &format!("CREATE TABLE public.wide ({columns});"),
    );
    let output = run(&["inspect", path_str(&source)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["tables"][0]["columns"].as_array().unwrap().len(),
        5_000
    );
}

#[test]
fn missing_sources_and_bad_output_paths_report_errors() {
    let work = Work::new();
    let missing = work.path().join("does-not-exist.sql");
    let output = run(&["inspect", path_str(&missing)]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("neither an existing file nor a directory"));

    let source = work.text("simple.sql", "CREATE TABLE t (a integer);");
    let empty = work.text("target-empty.sql", "");
    let dir = work.path();
    let output = run(&[
        "diff",
        "--from",
        path_str(&source),
        "--to",
        path_str(&empty),
        "--output",
        path_str(&dir),
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).contains("writing"));

    let output = run(&[
        "diff",
        "--from",
        path_str(&source),
        "--to",
        path_str(&empty),
        "--output",
        path_str(&dir.join("absent").join("out.sql")),
    ]);
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn malformed_rename_hints_are_rejected() {
    let work = Work::new();
    let empty = work.text("rename-empty.sql", "");
    for hint in ["garbage", "table.", "column.t.a", "table.a="] {
        let output = run(&[
            "diff",
            "--from",
            path_str(&empty),
            "--to",
            path_str(&empty),
            "--rename",
            hint,
            "--color",
            "never",
        ]);
        assert_eq!(output.status.code(), Some(1), "hint {hint:?} was accepted");
        assert!(
            stderr(&output).contains("--rename hints"),
            "hint {hint:?}: {}",
            stderr(&output)
        );
    }
    // A well-formed hint naming a missing object is a planning error, not
    // an ignored hint.
    let output = run(&[
        "diff",
        "--from",
        path_str(&empty),
        "--to",
        path_str(&empty),
        "--rename",
        "view.a=b",
        "--color",
        "never",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("does not exist"));
}

#[test]
fn directory_sources_sort_and_accept_uppercase_sql_extension() {
    let work = Work::new();
    let dir = work.path().join("declarative");
    let nested = dir.join("nested");
    std::fs::create_dir_all(&nested).expect("creating a nested source directory");
    // Creation order is deliberately the reverse of the required apply
    // order; directory sources sort by relative path.
    std::fs::write(
        nested.join("b.SQL"),
        "ALTER TABLE public.t ADD COLUMN b text;",
    )
    .expect("writing an uppercase-extension file");
    std::fs::write(dir.join("a.sql"), "CREATE TABLE public.t (a integer);")
        .expect("writing a source file");
    std::fs::write(dir.join("notes.txt"), "CREATE TABLE ignored (x integer);")
        .expect("writing a non-SQL file");

    let output = run(&["inspect", path_str(&dir)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let columns = json["tables"][0]["columns"].as_array().unwrap();
    assert_eq!(columns.len(), 2);
    assert_eq!(columns[0]["name"], "a");
    assert_eq!(columns[1]["name"], "b");
}

#[test]
fn empty_directory_is_a_valid_empty_source() {
    let work = Work::new();
    let dir = work.path().join("empty-dir");
    std::fs::create_dir_all(&dir).expect("creating an empty directory");
    let output = run(&["inspect", path_str(&dir)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["tables"].as_array().unwrap().len(), 0);
}

#[test]
fn lint_is_keyword_based_and_ignores_comments_and_literals() {
    let work = Work::new();
    let source = work.text(
        "lint-hostile.sql",
        "-- DROP TABLE imaginary;\n\
         /* ALTER TABLE t ALTER COLUMN a SET NOT NULL; */\n\
         INSERT INTO t VALUES ('DROP TABLE nope');\n\
         DROP TABLE real;",
    );
    let output = run(&["lint", "--json", path_str(&source)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["summary"]["statements"], 2);
    assert_eq!(json["summary"]["destructive"], 1);
    assert_eq!(
        json["statements"][0]["hazards"].as_array().unwrap().len(),
        0
    );
    assert_eq!(json["statements"][1]["hazards"][0]["code"], "drop-table");
}

#[test]
fn invalid_flag_values_are_clap_usage_errors() {
    let work = Work::new();
    let source = work.text("flag.sql", "DROP TABLE t;");
    let output = run(&["lint", "--color", "rainbow", path_str(&source)]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("invalid value"));

    let output = run(&["diff", "--from", path_str(&source)]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("--to"));
}

#[test]
fn unreachable_database_is_an_operational_error_not_a_panic() {
    let output = run(&["inspect", "postgres://postgres:postgres@127.0.0.1:1/nope"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("database error"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn fail_on_hazard_exit_code_two_is_stable_with_json_output() {
    let work = Work::new();
    let from = work.text("hazard-from.sql", "CREATE TABLE public.old (id integer);");
    let to = work.text("hazard-to.sql", "-- nothing");
    let output = run(&[
        "diff",
        "--from",
        path_str(&from),
        "--to",
        path_str(&to),
        "--json",
        "--fail-on-hazard",
        "--color",
        "never",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["summary"]["hazards"], 1);
}

/// Improvement plan item 1: building the rustls configuration used to
/// panic (`Could not automatically determine the process-level
/// CryptoProvider`) for every TLS mode. The loopback fake closes the
/// connection, so each mode must end as an ordinary operational error.
#[test]
fn tls_sslmodes_fail_cleanly_without_panicking() {
    let work = Work::new();
    let empty = work.text("tls-empty.sql", "");
    for mode in ["require", "verify-ca", "verify-full", "prefer", "disable"] {
        let url = format!("postgres://u@127.0.0.1:1/d?sslmode={mode}");
        let output = run(&["diff", "--from", &url, "--to", path_str(&empty)]);
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "sslmode={mode}: {err}");
        assert!(!err.contains("panicked"), "sslmode={mode}: {err}");
        assert!(err.contains("connecting"), "sslmode={mode}: {err}");
    }
}

/// Improvement plan item 7: connection errors must not echo the password.
#[test]
fn connection_errors_never_print_the_password() {
    let work = Work::new();
    let empty = work.text("redact-empty.sql", "");
    let url = "postgres://bob:S3cretPW@127.0.0.1:1/db";
    for args in [
        vec!["diff", "--from", url, "--to", path_str(&empty)],
        vec!["inspect", url],
        vec!["diff", "--from", path_str(&empty), "--to", url, "--json"],
    ] {
        let output = run(&args);
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{err}");
        assert!(!err.contains("S3cretPW"), "password leaked: {err}");
        assert!(err.contains("bob:***@"), "{err}");
    }
}

/// 2026-12 review follow-up: a libpq keyword/value connection string was not
/// recognised, was treated as a file path, and the "neither a file nor a
/// directory" error echoed it whole, password included. The forms below come
/// from the libpq manual (section 32.1.1.1: spaces around `=` are optional,
/// a value with spaces is single-quoted, `\'` escapes a quote) and section
/// 32.1.1.2 (URI userinfo, percent-encoding, `password` query parameter).
/// The loopback fake closes the connection, so a recognised connection ends in a
/// "connecting" error; the secret marker `Zq9` must never appear.
#[test]
fn keyword_value_connection_strings_are_connections_and_never_leak() {
    let work = Work::new();
    let empty = work.text("kv-empty.sql", "");
    let connections = [
        "host=127.0.0.1 port=1 user=u password=Zq9Secret dbname=d",
        "host=127.0.0.1 port=1 user=u password = Zq9Secret dbname=d",
        "host=127.0.0.1 port=1 user=u password='Zq9 Secret' dbname=d",
        r"host=127.0.0.1 port=1 user=u password='Zq9\'Secret' dbname=d",
        "  dbname=d password=Zq9Secret host=127.0.0.1 port=1 user=u  ",
        "postgres://u:Zq9Secret@127.0.0.1:1/d",
        "postgresql://u:Zq9%53ecret@127.0.0.1:1/d",
        "postgres://u@127.0.0.1:1/d?password=Zq9Secret",
    ];
    for connection in connections {
        for args in [
            vec!["diff", "--from", connection, "--to", path_str(&empty)],
            vec![
                "diff",
                "--from",
                path_str(&empty),
                "--to",
                connection,
                "--json",
            ],
            vec!["inspect", connection],
        ] {
            let output = run(&args);
            let err = stderr(&output);
            assert_eq!(output.status.code(), Some(1), "{args:?}: {err}");
            assert!(!err.contains("Zq9"), "password leaked for {args:?}: {err}");
            assert!(
                !String::from_utf8_lossy(&output.stdout).contains("Zq9"),
                "password leaked on stdout for {args:?}"
            );
            assert!(
                err.contains("connecting"),
                "{args:?} was not treated as a connection: {err}"
            );
        }
    }
}

/// Redaction must not depend on recognition: a mistyped keyword (`hots`)
/// makes the string neither a connection nor an existing path, and the
/// error must still hide every password-like value.
#[test]
fn unrecognised_sources_never_echo_a_password() {
    let work = Work::new();
    let empty = work.text("kv-typo-empty.sql", "");
    for spec in [
        "hots=127.0.0.1 port=1 user=u password=Zq9Secret dbname=d",
        "hots=127.0.0.1 PASSWORD = 'Zq9 Secret'",
        "hots=127.0.0.1 sslpassword=Zq9Secret",
        "postgres:/u:Zq9Secret@127.0.0.1/d",
    ] {
        let output = run(&["diff", "--from", spec, "--to", path_str(&empty)]);
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{spec}: {err}");
        assert!(!err.contains("Zq9"), "password leaked for {spec:?}: {err}");
        assert!(err.contains("neither"), "{spec}: {err}");
    }
}

/// The shadow connection may be a keyword/value string as well; a failure
/// to reach it must not print its password.
#[test]
fn keyword_value_shadow_connection_never_leaks() {
    let work = Work::new();
    let empty = work.text("kv-shadow-empty.sql", "");
    let output = run(&[
        "diff",
        "--from",
        path_str(&empty),
        "--to",
        path_str(&empty),
        "--shadow",
        "host=127.0.0.1 port=1 user=u password=Zq9Secret dbname=d",
    ]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(!err.contains("Zq9"), "password leaked: {err}");
}

#[test]
fn readme_cli_examples_execute_from_both_languages() {
    for readme in [
        include_str!("../../../README.md"),
        include_str!("../../../README.pt-BR.md"),
    ] {
        let work = Work::new();
        let migration = work.path().join("migration.sql");
        let ca = work.text("ca.pem", "not a certificate");
        let usage = readme
            .split("```sh\n")
            .find(|block| {
                block
                    .split("```")
                    .next()
                    .unwrap()
                    .contains("pgdelta diff --from")
            })
            .unwrap()
            .split("```")
            .next()
            .unwrap();
        let commands = usage.replace("\\\n", " ");
        let commands: Vec<_> = commands
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        assert_eq!(commands.len(), 15);
        for line in commands {
            let words = shell_words(line);
            let binary = words.iter().position(|word| word == "pgdelta").unwrap();
            let environment: Vec<_> = words[..binary]
                .iter()
                .map(|word| word.split_once('=').unwrap())
                .collect();
            let args: Vec<_> = words[binary + 1..]
                .iter()
                .map(|word| {
                    if word == "migration.sql" {
                        path_str(&migration).to_owned()
                    } else {
                        word.replace(
                            "sslrootcert=ca.pem",
                            &format!("sslrootcert={}", path_str(&ca)),
                        )
                    }
                })
                .collect();
            let args: Vec<_> = args.iter().map(String::as_str).collect();
            let output = run_with_environment(&args, &environment);
            let errors = stderr(&output);
            let stdout = String::from_utf8(output.stdout).unwrap();
            let live = !environment.is_empty() || line.contains("postgres://");
            let expected = if live {
                1
            } else if args.contains(&"--fail-on-hazard") {
                2
            } else {
                0
            };
            assert_eq!(output.status.code(), Some(expected), "{line}\n{errors}");
            if live {
                // The fake rejects before authentication. For verify-full
                // the invalid PEM must be rejected before connecting.
                assert!(
                    errors.contains(if line.contains("verify-full") {
                        "sslrootcert"
                    } else {
                        "connecting"
                    }),
                    "{errors}"
                );
            } else if args.contains(&"--output") {
                // The old fixture has users; the new fixture has people.
                let written = std::fs::read_to_string(&migration).unwrap();
                assert!(written.contains("DROP TABLE \"public\".\"users\";"));
                assert!(written.contains("CREATE TABLE \"public\".\"people\""));
                assert_eq!(stdout, "");
            } else if args.contains(&"--json") {
                let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
                assert!(json["summary"]["hazards"].as_u64().unwrap() > 0, "{line}");
            } else if args[0] == "inspect" {
                let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
                let expected = if args[1].ends_with("old.sql") {
                    "users"
                } else {
                    "transactions"
                };
                assert!(
                    json["tables"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|table| table["name"] == expected),
                    "{line}"
                );
            } else if args.contains(&"--online") {
                let sample = readme
                    .split_once("```sql\n")
                    .unwrap()
                    .1
                    .split("```")
                    .next()
                    .unwrap();
                let mut rest = stdout.as_str();
                for fragment in sample.split("...").map(str::trim) {
                    rest = rest
                        .split_once(fragment)
                        .unwrap_or_else(|| panic!("{fragment:?}: {stdout}"))
                        .1;
                }
            } else if args.contains(&"--rename") {
                assert!(stdout.contains("RENAME TO \"people\";"));
                assert!(stdout.contains("RENAME COLUMN \"email\" TO \"contact\";"));
            } else if args.contains(&"--lock-timeout") {
                assert!(stdout.contains("SET LOCAL lock_timeout = '2s';"));
                assert!(stdout.contains("SET LOCAL statement_timeout = '15min';"));
            } else {
                assert!(stdout.contains("DROP TABLE \"public\".\"users\";"));
                assert!(errors.contains("drop-table"));
            }
        }
    }
}

// Decode the quoting used in the documented commands without invoking a
// shell. In particular, a quoted libpq password contains a literal space.
fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for ch in command.chars() {
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() && (ch == '\'' || ch == '"') {
            quote = Some(ch);
        } else if quote.is_none() && ch.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(ch);
        }
    }
    assert!(quote.is_none(), "unclosed quote in {command}");
    if !word.is_empty() {
        words.push(word);
    }
    words
}

#[test]
fn help_hides_environment_connection_values() {
    let output = run_with_environment(
        &["diff", "--help"],
        &[
            ("PGDELTA_FROM", "postgres://u:synthetic-password@host/db"),
            (
                "PGDELTA_TO",
                "host=db user=u password=another-synthetic-password",
            ),
        ],
    );
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("PGDELTA_FROM") && help.contains("PGDELTA_TO"));
    assert!(!help.contains("synthetic-password"), "{help}");
}
