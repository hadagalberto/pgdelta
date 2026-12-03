//! `pg_dump --schema-only` output as a declarative source.
//!
//! A dump carries statements that describe the *session* or *ownership*
//! rather than the schema: psql meta-commands (`\restrict`, written by
//! `pg_dump` 17.6+ / 18), `SET ...`, `SELECT pg_catalog.set_config(...)`,
//! `SELECT pg_catalog.setval(...)` and `ALTER ... OWNER TO`. pgdelta must
//! load such a file and produce the same catalog as the plain DDL it
//! describes. The oracle is the hand-written plain schema below: planning
//! between the two must produce no statements.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pgdelta_core::{catalog_from_sql, plan};

/// Shaped like `pg_dump 17 --schema-only` output (synthetic objects). The
/// statement forms follow what `pg_dump` writes: owner changes after every
/// object, `ALTER TABLE ONLY ... ADD CONSTRAINT`, `setval` for sequences and
/// a schema-qualified `COMMENT ON COLUMN`.
const DUMP: &str = r"--
-- PostgreSQL database dump
--

\restrict Zx9synthetic0key

-- Dumped from database version 17.6
-- Dumped by pg_dump version 17.6

SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET transaction_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

CREATE SCHEMA app;

ALTER SCHEMA app OWNER TO postgres;

CREATE TYPE app.mood AS ENUM (
    'sad',
    'ok'
);

ALTER TYPE app.mood OWNER TO postgres;

CREATE FUNCTION app.add(a integer, b integer) RETURNS integer
    LANGUAGE sql IMMUTABLE
    AS $$ SELECT a + b $$;

ALTER FUNCTION app.add(a integer, b integer) OWNER TO postgres;

SET default_tablespace = '';

SET default_table_access_method = heap;

CREATE TABLE app.users (
    id integer NOT NULL,
    email text NOT NULL,
    mood app.mood DEFAULT 'ok'::app.mood
);

ALTER TABLE app.users OWNER TO postgres;

COMMENT ON COLUMN app.users.email IS 'login';

CREATE SEQUENCE app.users_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE app.users_id_seq OWNER TO postgres;

ALTER SEQUENCE app.users_id_seq OWNED BY app.users.id;

CREATE VIEW app.emails AS
 SELECT email
   FROM app.users;

ALTER VIEW app.emails OWNER TO postgres;

ALTER TABLE ONLY app.users ALTER COLUMN id SET DEFAULT nextval('app.users_id_seq'::regclass);

SELECT pg_catalog.setval('app.users_id_seq', 1, false);

ALTER TABLE ONLY app.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);

CREATE UNIQUE INDEX users_email_key ON app.users USING btree (email);

GRANT SELECT ON TABLE app.users TO PUBLIC;

--
-- PostgreSQL database dump complete
--

\unrestrict Zx9synthetic0key
";

/// The same schema written by hand, without session, ownership or data
/// statements.
const PLAIN: &str = r"
CREATE SCHEMA app;
CREATE TYPE app.mood AS ENUM ('sad', 'ok');
CREATE FUNCTION app.add(a integer, b integer) RETURNS integer
    LANGUAGE sql IMMUTABLE
    AS $$ SELECT a + b $$;
CREATE TABLE app.users (
    id integer NOT NULL,
    email text NOT NULL,
    mood app.mood DEFAULT 'ok'::app.mood
);
COMMENT ON COLUMN app.users.email IS 'login';
CREATE SEQUENCE app.users_id_seq AS integer START WITH 1 INCREMENT BY 1 NO MINVALUE NO MAXVALUE CACHE 1;
ALTER SEQUENCE app.users_id_seq OWNED BY app.users.id;
CREATE VIEW app.emails AS SELECT email FROM app.users;
ALTER TABLE app.users ALTER COLUMN id SET DEFAULT nextval('app.users_id_seq'::regclass);
ALTER TABLE app.users ADD CONSTRAINT users_pkey PRIMARY KEY (id);
CREATE UNIQUE INDEX users_email_key ON app.users USING btree (email);
GRANT SELECT ON TABLE app.users TO PUBLIC;
";

#[test]
fn pg_dump_schema_output_loads_like_the_plain_schema() {
    let dump = catalog_from_sql(DUMP, "dump.sql").expect("a pg_dump file must load");
    let plain = catalog_from_sql(PLAIN, "plain.sql").expect("plain schema");
    for (from, to, from_name, to_name) in [
        (&dump, &plain, "dump", "plain"),
        (&plain, &dump, "plain", "dump"),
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
