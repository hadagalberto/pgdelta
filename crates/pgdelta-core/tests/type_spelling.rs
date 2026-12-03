//! Type-spelling regression tests for the 2026-12 independent review.
//!
//! Every expected value is taken from the PostgreSQL documentation, chapter 8
//! "Data Types", and from what `format_type` (System Information Functions)
//! reports for a column; the relevant rule is quoted next to each test. None
//! of the expected values is produced by pgdelta.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pgdelta_core::{catalog_from_sql, plan};

fn statements(from_sql: &str, to_sql: &str) -> Vec<String> {
    let from = catalog_from_sql(from_sql, "from.sql").expect("parsing from.sql");
    let to = catalog_from_sql(to_sql, "to.sql").expect("parsing to.sql");
    plan(&from, &to, "<from>", "<to>")
        .expect("planning")
        .statements()
        .into_iter()
        .map(|s| s.sql.clone())
        .collect()
}

fn same_type(a: &str, b: &str) {
    let from = format!("CREATE TABLE t (c {a});");
    let to = format!("CREATE TABLE t (c {b});");
    let sql = statements(&from, &to);
    assert!(sql.is_empty(), "{a} and {b} are the same type; got {sql:?}");
}

fn different_type(a: &str, b: &str, expected_type: &str) {
    let from = format!("CREATE TABLE t (c {a});");
    let to = format!("CREATE TABLE t (c {b});");
    let sql = statements(&from, &to);
    assert!(
        sql.iter()
            .any(|s| s.contains("ALTER COLUMN \"c\" TYPE") && s.contains(expected_type)),
        "{a} -> {b} must change the type to {expected_type}; got {sql:?}"
    );
}

fn created_column(type_text: &str) -> String {
    let sql = statements("", &format!("CREATE TABLE t (c {type_text});"));
    sql.into_iter()
        .find(|s| s.starts_with("CREATE TABLE"))
        .unwrap_or_else(|| panic!("no CREATE TABLE for {type_text}"))
}

/// Section 8.1.3: "float with no precision specified is taken to mean
/// double precision", and "PostgreSQL accepts float(1) to float(24) as
/// selecting the real type, while float(25) to float(53) select double
/// precision. Values of p outside the allowed range draw an error."
#[test]
fn float_follows_the_sql_standard_precision_rule() {
    same_type("float", "double precision");
    same_type("float", "float8");
    same_type("float(1)", "real");
    same_type("float(24)", "real");
    same_type("float(25)", "double precision");
    same_type("float(53)", "double precision");
    different_type("float(24)", "float(25)", "double precision");
    for out_of_range in ["float(0)", "float(54)"] {
        let error = catalog_from_sql(&format!("CREATE TABLE t (c {out_of_range});"), "t.sql");
        assert!(
            error.is_err(),
            "{out_of_range} must be rejected like PostgreSQL rejects it"
        );
    }
}

/// Section 8.1.2: "The types decimal and numeric are equivalent." The
/// PostgreSQL grammar also accepts the abbreviation `dec` (gram.y,
/// `Numeric: ... | DEC opt_type_modifiers`); `format_type` reports all of
/// them as `numeric(p,s)`.
#[test]
fn dec_and_decimal_are_numeric() {
    same_type("dec(10,2)", "numeric(10,2)");
    same_type("decimal(10,2)", "numeric(10,2)");
    same_type("dec", "numeric");
    same_type("dec(7)", "numeric(7)");
    different_type("dec(10,2)", "numeric(12,2)", "numeric(12,2)");
}

/// Section 8.15.1: "The current implementation does not enforce the
/// declared number of dimensions either. Arrays of a particular element
/// type are all considered to be of the same type, regardless of size or
/// number of dimensions. So, declaring the array size or number of
/// dimensions in CREATE TABLE is simply documentation; it does not affect
/// run-time behavior." `format_type` reports `integer[]` for all of them.
#[test]
fn array_dimensions_and_sizes_do_not_change_the_type() {
    same_type("int[][]", "int[]");
    same_type("integer[3][3]", "integer[]");
    same_type("int[4]", "int[]");
    same_type("text[][][]", "text[]");
    different_type("int[][]", "bigint[]", "bigint[]");
}

/// Section 8.3: `character` without a length is `character(1)`, while
/// `bpchar` without a length "accepts strings of any length" (table 8.4,
/// PostgreSQL 16+). `format_type` therefore prints `bpchar` for a bare
/// bpchar column and `character(n)` for bpchar(n).
#[test]
fn bare_bpchar_is_not_character_one() {
    different_type("bpchar", "character", "character(1)");
    different_type("character", "bpchar", "bpchar");
    same_type("bpchar(5)", "character(5)");
    same_type("bpchar(5)", "char(5)");
    same_type("pg_catalog.bpchar", "bpchar");
    same_type("bpchar[]", "bpchar[]");
    assert!(
        created_column("bpchar").contains("\"c\" bpchar"),
        "{}",
        created_column("bpchar")
    );
}

/// Section 8.3, "Special Character Types": "The type "char" (note the
/// quotes) is different from char(1) in that it only uses one byte of
/// storage". `format_type` prints it as `"char"`, quotes included, so the
/// generated DDL must keep them; an unquoted `char` is character(1).
#[test]
fn quoted_char_stays_a_distinct_quoted_type() {
    different_type("\"char\"", "char", "character(1)");
    different_type("char", "\"char\"", "\"char\"");
    same_type("\"char\"", "pg_catalog.\"char\"");
    let created = created_column("\"char\"");
    assert!(created.contains("\"c\" \"char\""), "{created}");
    let array = created_column("\"char\"[]");
    assert!(array.contains("\"c\" \"char\"[]"), "{array}");
}
