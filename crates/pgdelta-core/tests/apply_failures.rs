//! Plans that PostgreSQL would reject (or that would change the wrong
//! object) unless they are shaped exactly right — improvement plan item 5.
//!
//! The rendered SQL of each case is compared with its hand-written
//! `expected.sql` by `table_driven.rs`, and its live convergence is checked
//! by the `pg_dump` oracle in `live_postgres.rs`. This file checks the
//! hazards: a plan that drops a function, casts a column with `USING` or
//! drops a domain constraint must say so.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use pgdelta_core::catalog_from_sql;

fn hazard_codes(case_name: &str) -> Vec<(String, Vec<&'static str>)> {
    let case = common::load_cases()
        .into_iter()
        .find(|case| case.name == case_name)
        .unwrap_or_else(|| panic!("case {case_name} exists"));
    let from = catalog_from_sql(&case.from_sql, "from.sql").unwrap();
    let to = catalog_from_sql(&case.to_sql, "to.sql").unwrap();
    let planned = case.plan(&from, &to);
    planned
        .statements()
        .iter()
        .map(|statement| {
            (
                statement.sql.clone(),
                statement.hazards.iter().map(|hazard| hazard.code).collect(),
            )
        })
        .collect()
}

fn codes_of<'a>(statements: &'a [(String, Vec<&'static str>)], prefix: &str) -> &'a [&'static str] {
    &statements
        .iter()
        .find(|(sql, _)| sql.starts_with(prefix))
        .unwrap_or_else(|| panic!("a statement starting with {prefix:?}"))
        .1
}

/// CREATE FUNCTION docs: the return type cannot be changed by CREATE OR
/// REPLACE, so the function is dropped first. A DROP FUNCTION fails while
/// dependents exist, which the user must be told about.
#[test]
fn function_return_type_change_is_a_hazard() {
    let statements = hazard_codes("87_function_return_type");
    assert_eq!(codes_of(&statements, "DROP FUNCTION"), ["drop-routine"]);
}

/// ALTER TABLE, SET DATA TYPE: without an assignment cast the conversion
/// needs USING, and values that do not parse as integers make it fail.
#[test]
fn text_to_integer_cast_is_a_hazard() {
    let statements = hazard_codes("88_text_to_int_using");
    let codes = codes_of(
        &statements,
        "ALTER TABLE \"public\".\"t\" ALTER COLUMN \"a\" TYPE",
    );
    assert!(codes.contains(&"type-cast-may-fail"), "{codes:?}");
}

/// Dropping the old domain CHECK removes an integrity guarantee until the
/// new one is validated.
#[test]
fn domain_check_change_is_a_hazard() {
    let statements = hazard_codes("90_domain_check_change_with_column");
    assert_eq!(
        codes_of(&statements, "ALTER DOMAIN \"public\".\"d\" DROP CONSTRAINT"),
        ["drop-constraint"]
    );
}
