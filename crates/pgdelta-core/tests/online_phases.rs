//! `--online` plans run in phases (improvement item 4).
//!
//! PostgreSQL holds a lock until the end of its transaction (docs,
//! "Explicit Locking"). `ADD CONSTRAINT ... NOT VALID` takes ACCESS
//! EXCLUSIVE for a CHECK and SHARE ROW EXCLUSIVE for a FOREIGN KEY, while
//! `VALIDATE CONSTRAINT` needs only SHARE UPDATE EXCLUSIVE (ALTER TABLE,
//! Notes). So an online plan must COMMIT between the two, or the
//! validation scan runs under the strong lock. Expected scripts are written
//! by hand from those rules.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pgdelta_core::plan::render_sql;
use pgdelta_core::{PlanOptions, catalog_from_sql, plan_with_options};

fn online_plan(from: &str, to: &str, options: &PlanOptions) -> pgdelta_core::Plan {
    let from = catalog_from_sql(from, "from.sql").expect("from");
    let to = catalog_from_sql(to, "to.sql").expect("to");
    plan_with_options(&from, &to, "<from>", "<to>", options).expect("planning")
}

/// The script without its comment header.
fn body(script: &str) -> String {
    script
        .lines()
        .skip_while(|line| line.starts_with("--") || line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn online_validate_runs_in_its_own_transaction() {
    let plan = online_plan(
        "CREATE TABLE t (a int);",
        "CREATE TABLE t (a int, CONSTRAINT a_positive CHECK (a > 0));",
        &PlanOptions {
            online: true,
            ..PlanOptions::default()
        },
    );
    let expected = "\
BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE \"public\".\"t\" ADD CONSTRAINT \"a_positive\" CHECK (\"a\" > 0) NOT VALID;

COMMIT;

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE \"public\".\"t\" VALIDATE CONSTRAINT \"a_positive\";

COMMIT;";
    assert_eq!(body(&render_sql(&plan)), expected);
    let (destructive, locking) = (plan.summary().destructive, plan.summary().locking);
    assert_eq!(
        (destructive, locking),
        (0, 0),
        "an online plan has no lock hazards"
    );
}

/// Every phase property at once, on a plan with a CHECK, a foreign key, a
/// SET NOT NULL and an index: each VALIDATE is alone in a later
/// transaction than its ADD, SET NOT NULL comes after the validation of its
/// helper check, every transactional block starts with `SET LOCAL
/// lock_timeout`, and the index is built CONCURRENTLY outside a
/// transaction.
#[test]
fn online_phases_hold_for_a_mixed_plan() {
    let plan = online_plan(
        "CREATE TABLE users (id bigint PRIMARY KEY);
         CREATE TABLE posts (id bigint PRIMARY KEY, user_id bigint, title text);",
        "CREATE TABLE users (id bigint PRIMARY KEY);
         CREATE TABLE posts (id bigint PRIMARY KEY,
             user_id bigint NOT NULL REFERENCES users (id),
             title text CHECK (title <> ''));
         CREATE INDEX posts_user_id_idx ON posts (user_id);",
        &PlanOptions {
            online: true,
            lock_timeout: Some("2s".to_owned()),
            statement_timeout: Some("10min".to_owned()),
            ..PlanOptions::default()
        },
    );
    let script = render_sql(&plan);
    let blocks: Vec<&str> = script.split("BEGIN;").skip(1).collect();
    for block in &blocks {
        assert!(
            block.trim_start().starts_with(
                "SET LOCAL lock_timeout = '2s';\nSET LOCAL statement_timeout = '10min';"
            ),
            "block without timeouts: {block}"
        );
    }
    let position = |needle: &str| {
        script
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} not in\n{script}"))
    };
    let block_of = |needle: &str| script[..position(needle)].matches("BEGIN;").count();
    for constraint in ["posts_title_check", "posts_user_id_fkey"] {
        let add = block_of(&format!("ADD CONSTRAINT \"{constraint}\""));
        let validate = block_of(&format!("VALIDATE CONSTRAINT \"{constraint}\""));
        assert!(
            validate > add,
            "{constraint}: VALIDATE shares a block with ADD\n{script}"
        );
    }
    for block in &blocks {
        assert!(block.matches("VALIDATE CONSTRAINT").count() <= 1, "{block}");
    }
    let set_not_null = block_of("SET NOT NULL");
    let helper_validates: Vec<usize> = script
        .match_indices("VALIDATE CONSTRAINT")
        .map(|(at, _)| script[..at].matches("BEGIN;").count())
        .collect();
    assert!(
        helper_validates.iter().all(|block| *block < set_not_null),
        "SET NOT NULL must follow every VALIDATE\n{script}"
    );
    let concurrent = position("CREATE INDEX CONCURRENTLY");
    assert!(
        script[..concurrent].contains("SET lock_timeout = '2s';"),
        "the non-transactional section sets the session timeout\n{script}"
    );
    assert!(script.rfind("COMMIT;").unwrap() < concurrent);
}

#[test]
fn timeouts_are_opt_in_without_online() {
    let plain = online_plan(
        "CREATE TABLE t (a int);",
        "CREATE TABLE t (a int, b int);",
        &PlanOptions::default(),
    );
    assert!(!render_sql(&plain).contains("lock_timeout"));
    let explicit = online_plan(
        "CREATE TABLE t (a int);",
        "CREATE TABLE t (a int, b int);",
        &PlanOptions {
            lock_timeout: Some("750ms".to_owned()),
            ..PlanOptions::default()
        },
    );
    assert!(render_sql(&explicit).contains("BEGIN;\n\nSET LOCAL lock_timeout = '750ms';\n\n"));
}

/// The value is rendered inside a quoted literal, so only the documented
/// integer-with-unit form is accepted (PostgreSQL docs, "Parameter Names
/// and Values").
#[test]
fn timeout_values_are_validated() {
    for ok in ["5s", "500ms", "0", "15min", "1h", "250us", "2d"] {
        assert!(pgdelta_core::plan::parse_timeout(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "5 s",
        "1.5s",
        "5sec",
        "5s'; DROP TABLE t; --",
        "-1s",
        "s",
    ] {
        assert!(pgdelta_core::plan::parse_timeout(bad).is_err(), "{bad}");
    }
}

/// Item 6: `ADD COLUMN ... NOT NULL` without a default fails on a table
/// with rows (ALTER TABLE, ADD COLUMN). Online, the column is added
/// nullable, a NOT VALID `IS NOT NULL` check is validated in its own
/// transaction after a backfill note, and SET NOT NULL follows. Quoted
/// mixed-case names keep their case.
#[test]
fn online_add_not_null_column_is_phased() {
    let plan = online_plan(
        "CREATE TABLE \"Users\" (a int);",
        "CREATE TABLE \"Users\" (a int, d int NOT NULL);",
        &PlanOptions {
            online: true,
            ..PlanOptions::default()
        },
    );
    let script = render_sql(&plan);
    let add = script
        .find("ALTER TABLE \"public\".\"Users\" ADD COLUMN \"d\" integer;")
        .unwrap_or_else(|| panic!("nullable ADD COLUMN missing\n{script}"));
    let backfill = script
        .find("-- Backfill \"public\".\"Users\".\"d\" before this block")
        .unwrap_or_else(|| panic!("backfill note missing\n{script}"));
    let set_not_null = script
        .find("ALTER TABLE \"public\".\"Users\" ALTER COLUMN \"d\" SET NOT NULL;")
        .unwrap_or_else(|| panic!("SET NOT NULL missing\n{script}"));
    assert!(add < backfill && backfill < set_not_null, "{script}");
    assert!(
        script[add..backfill].contains("COMMIT;")
            && script[backfill..set_not_null].contains("COMMIT;"),
        "each step must be its own transaction\n{script}"
    );
    assert!(
        plan.statements().iter().all(|s| s
            .hazards
            .iter()
            .all(|h| h.code != "add-not-null-without-default")),
        "the online plan no longer adds a NOT NULL column directly"
    );
}

// Item 8: an index on a materialized view created by the same plan is
// built on an object nothing reads yet; it stays in the transaction after
// its view. An index on a view that already exists still goes CONCURRENTLY
// (CREATE INDEX docs allow CONCURRENTLY on a materialized view).
#[test]
fn online_index_on_new_matview_is_not_concurrent() {
    let plan = online_plan(
        "CREATE TABLE t (a int);\
         CREATE MATERIALIZED VIEW old_mv AS SELECT a FROM t;",
        "CREATE TABLE t (a int);\
         CREATE MATERIALIZED VIEW old_mv AS SELECT a FROM t;\
         CREATE INDEX old_mv_a ON old_mv (a);\
         CREATE MATERIALIZED VIEW new_mv AS SELECT a FROM t;\
         CREATE UNIQUE INDEX new_mv_a ON new_mv (a);",
        &PlanOptions {
            online: true,
            ..PlanOptions::default()
        },
    );
    let expected = "BEGIN;

SET LOCAL lock_timeout = '5s';

CREATE MATERIALIZED VIEW \"public\".\"new_mv\" AS SELECT a FROM t;

CREATE UNIQUE INDEX \"new_mv_a\" ON \"public\".\"new_mv\" (\"a\");

COMMIT;

-- Non-transactional section (cannot run inside a transaction block):

SET lock_timeout = '5s';

CREATE INDEX CONCURRENTLY \"old_mv_a\" ON \"public\".\"old_mv\" (\"a\");";
    assert_eq!(body(&render_sql(&plan)), expected);
}

/// 2026-12 review follow-up: the online NOT NULL rewrite adds its own
/// `CHECK (col IS NOT NULL) NOT VALID` helper and drops it once SET NOT
/// NULL has used it (PostgreSQL ALTER TABLE, SET NOT NULL: "a valid CHECK
/// constraint ... proves no NULL can exist, then the table scan is
/// skipped"). Dropping that helper removes no guarantee the user had: the
/// column is NOT NULL by then. So it must not be reported as a destructive
/// `drop-constraint`, or `--fail-on-hazard` fails every such plan.
#[test]
fn online_not_null_helper_drop_is_not_a_hazard() {
    let options = PlanOptions {
        online: true,
        ..PlanOptions::default()
    };
    for (from, to) in [
        // SET NOT NULL on an existing column.
        (
            "CREATE TABLE t (a int);",
            "CREATE TABLE t (a int NOT NULL);",
        ),
        // ADD COLUMN ... NOT NULL without a default.
        (
            "CREATE TABLE t (a int);",
            "CREATE TABLE t (a int, b int NOT NULL);",
        ),
    ] {
        let plan = online_plan(from, to, &options);
        let script = render_sql(&plan);
        let helper = plan
            .statements()
            .into_iter()
            .find(|s| s.sql.contains("DROP CONSTRAINT \"t_"))
            .unwrap_or_else(|| panic!("the helper DROP CONSTRAINT is missing\n{script}"));
        assert!(helper.hazards.is_empty(), "{:?}\n{script}", helper.hazards);
        assert!(
            plan.statements()
                .iter()
                .all(|s| s.hazards.iter().all(|h| h.code != "drop-constraint")),
            "{script}"
        );
    }
}

/// The exemption is by provenance, not by name: a user constraint whose
/// name looks exactly like a helper (`t_a_not_null_check`), dropped by the
/// same plan, is still a destructive drop. The helper then gets another
/// name (`..._1`) because the name is taken.
#[test]
fn user_constraint_named_like_the_helper_is_still_a_hazard() {
    let plan = online_plan(
        "CREATE TABLE t (a int, CONSTRAINT t_a_not_null_check CHECK (a > 0));",
        "CREATE TABLE t (a int NOT NULL);",
        &PlanOptions {
            online: true,
            ..PlanOptions::default()
        },
    );
    let script = render_sql(&plan);
    let statements = plan.statements();
    let user_drop = statements
        .iter()
        .find(|s| s.sql.ends_with("DROP CONSTRAINT \"t_a_not_null_check\";"))
        .unwrap_or_else(|| panic!("the user's DROP CONSTRAINT is missing\n{script}"));
    assert!(
        user_drop
            .hazards
            .iter()
            .any(|h| h.code == "drop-constraint"),
        "{script}"
    );
    let helper_drop = statements
        .iter()
        .find(|s| s.sql.ends_with("DROP CONSTRAINT \"t_a_not_null_check_1\";"))
        .unwrap_or_else(|| panic!("the helper DROP CONSTRAINT is missing\n{script}"));
    assert!(helper_drop.hazards.is_empty(), "{script}");
}
