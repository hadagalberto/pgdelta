//! `pg_dump --schema-only` output as a declarative source.
//!
//! A dump carries statements that describe the *session* or *ownership*
//! rather than the schema: psql meta-commands (`\restrict`, written by
//! `pg_dump` 17.6+ / 18), `SET ...`, `SELECT pg_catalog.set_config(...)`,
//! `SELECT pg_catalog.setval(...)` and `ALTER ... OWNER TO`. It also spells
//! expressions the way PostgreSQL deparses them (`CHECK ((amount <>
//! (0)::numeric))`, `public.`-qualified names). pgdelta must load such a
//! file and produce the same catalog as the DDL that built the database.
//!
//! The fixture is a real dump taken from CI (see its header); the oracle is
//! the hand-written `to.sql` of the case it was dumped from: planning
//! between the two must produce no statements, in both directions. The live
//! test `pg_dump_output_loads_and_matches_live` does the same for every case
//! on every server version.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pgdelta_core::{catalog_from_sql, plan};

const FIXTURE: &str = include_str!("fixtures/pg_dump_17_schema.sql");
const FIXTURE_SOURCE: &str = include_str!("cases/45_mixed_kitchen_sink/to.sql");

#[test]
fn pg_dump_schema_output_loads_like_the_plain_schema() {
    let dump =
        catalog_from_sql(FIXTURE, "pg_dump_17_schema.sql").expect("a pg_dump file must load");
    let plain = catalog_from_sql(FIXTURE_SOURCE, "to.sql").expect("the case source");
    for (from, to, from_name, to_name) in [
        (&dump, &plain, "dump", "to.sql"),
        (&plain, &dump, "to.sql", "dump"),
    ] {
        let statements: Vec<String> = plan(from, to, from_name, to_name)
            .expect("planning")
            .statements()
            .into_iter()
            .map(|s| s.sql.clone())
            .collect();
        assert!(
            statements.is_empty(),
            "{from_name} -> {to_name} should be empty, got {statements:?}"
        );
    }
}

/// The deparsed spellings in the fixture, checked one by one against the
/// form an author writes (PostgreSQL docs: a cast of an untyped literal to
/// the column's type, redundant parentheses, `WITH SCHEMA public` and the
/// default identity sequence name do not change the object).
#[test]
fn deparsed_spellings_match_authored_ones() {
    for (dumped, authored) in [
        (
            "CREATE TABLE t (a numeric); ALTER TABLE t ADD CONSTRAINT c CHECK ((a <> (0)::numeric));",
            "CREATE TABLE t (a numeric); ALTER TABLE t ADD CONSTRAINT c CHECK (a <> 0);",
        ),
        (
            "CREATE TABLE t (a text DEFAULT 'x'::text);",
            "CREATE TABLE t (a text DEFAULT 'x');",
        ),
        (
            "CREATE TABLE t (a int, b int); ALTER TABLE t ADD CONSTRAINT c CHECK (((a > 0) AND (b > 0)));",
            "CREATE TABLE t (a int, b int); ALTER TABLE t ADD CONSTRAINT c CHECK (a > 0 AND b > 0);",
        ),
        (
            "CREATE TABLE t (a text COLLATE pg_catalog.\"C\");",
            "CREATE TABLE t (a text COLLATE \"C\");",
        ),
        (
            "CREATE TYPE public.m AS ENUM ('a'); CREATE TABLE t (x public.m DEFAULT 'a'::public.m);",
            "CREATE TYPE m AS ENUM ('a'); CREATE TABLE t (x m DEFAULT 'a');",
        ),
        (
            "CREATE TABLE t (a text); CREATE INDEX i ON public.t USING btree (a) WITH (fillfactor='70') WHERE (a IS NOT NULL);",
            "CREATE TABLE t (a text); CREATE INDEX i ON t (a) WITH (fillfactor = 70) WHERE a IS NOT NULL;",
        ),
        (
            "CREATE TABLE t (id bigint NOT NULL); ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME public.t_id_seq START WITH 1 INCREMENT BY 1 NO MINVALUE NO MAXVALUE CACHE 1);",
            "CREATE TABLE t (id bigint GENERATED ALWAYS AS IDENTITY);",
        ),
        // pg_dump --schema-only writes every materialized view WITH NO
        // DATA; whether it is populated is state, not definition.
        (
            "CREATE TABLE t (a int); CREATE MATERIALIZED VIEW mv AS SELECT a FROM t WITH NO DATA;",
            "CREATE TABLE t (a int); CREATE MATERIALIZED VIEW mv AS SELECT a FROM t;",
        ),
        (
            "CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public; COMMENT ON EXTENSION pg_trgm IS 'trigrams';",
            "CREATE EXTENSION pg_trgm;",
        ),
    ] {
        let from =
            catalog_from_sql(dumped, "dumped.sql").unwrap_or_else(|e| panic!("{dumped}: {e}"));
        let to = catalog_from_sql(authored, "authored.sql")
            .unwrap_or_else(|e| panic!("{authored}: {e}"));
        let plan = plan(&from, &to, "dumped", "authored").expect("planning");
        let statements = plan.statements();
        assert!(
            statements.is_empty(),
            "{dumped}\n  vs {authored}\n  -> {statements:?}"
        );
    }
}

/// Arithmetic parentheses are significant and must survive normalisation:
/// `(a + b) * 2` and `a + b * 2` are different expressions.
#[test]
fn significant_parentheses_are_kept() {
    let grouped = catalog_from_sql(
        "CREATE TABLE t (a int, b int, c int GENERATED ALWAYS AS ((a + b) * 2) STORED);",
        "grouped.sql",
    )
    .expect("grouped");
    let flat = catalog_from_sql(
        "CREATE TABLE t (a int, b int, c int GENERATED ALWAYS AS (a + b * 2) STORED);",
        "flat.sql",
    )
    .expect("flat");
    let plan = plan(&grouped, &flat, "grouped", "flat").expect("planning");
    assert!(
        !plan.statements().is_empty(),
        "the two expressions must differ"
    );
}

/// `t.c` and `public.t.c` name the same column (COMMENT synopsis:
/// `COLUMN relation_name.column_name`, where the relation may be
/// schema-qualified), so the two spellings must not produce a diff.
#[test]
fn qualified_and_bare_column_comments_are_the_same_object() {
    let bare = catalog_from_sql(
        "CREATE TABLE t (c int); COMMENT ON COLUMN t.c IS 'x';",
        "bare.sql",
    )
    .expect("bare");
    let qualified = catalog_from_sql(
        "CREATE TABLE t (c int); COMMENT ON COLUMN public.t.c IS 'x';",
        "qualified.sql",
    )
    .expect("qualified");
    let plan = plan(&bare, &qualified, "bare", "qualified").expect("planning");
    let statements = plan.statements();
    assert!(statements.is_empty(), "got {statements:?}");
}

/// PostgreSQL rejects `ALTER TABLE missing OWNER TO r` ("relation does not
/// exist"); ignoring ownership must not hide that error.
#[test]
fn owner_to_on_a_missing_object_is_an_error() {
    let error = catalog_from_sql("ALTER TABLE public.nope OWNER TO postgres;", "x.sql")
        .expect_err("OWNER TO on a missing table must fail");
    assert!(error.to_string().contains("does not exist"), "{error}");
}

/// Only the two `pg_dump` session functions are skipped; any other `SELECT`
/// is still not a schema statement.
#[test]
fn other_selects_are_still_rejected() {
    assert!(catalog_from_sql("SELECT 1;", "x.sql").is_err());
    assert!(catalog_from_sql("SELECT pg_catalog.set_config('a', 'b', false);", "x.sql").is_ok());
}
