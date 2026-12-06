# SQL parser decision and normalisation rules

## Decision: `sqlparser-rs`, not `pg_query`

The SPEC asks for `pg_query` (libpg_query bindings) to be tried first and, if
it cannot be built on Windows MSVC, a fallback to `sqlparser-rs` with the
PostgreSQL dialect, documented. That is what this repository does.

### The `pg_query` attempt (evidence)

The probe lived in `tmp-probe/` (a throwaway crate, deliberately **not** part
of the workspace and not committed). It declared `pg_query = "6.1.0"` and
called `pg_query::parse("CREATE TABLE t (id bigint PRIMARY KEY);")`.

On this development host (`x86_64-pc-windows-msvc`, Rust 1.100.0) the build
fails in `pg_query`'s build script before any pgdelta code is compiled:

```
thread 'main' panicked at .../bindgen-0.66.1/lib.rs:604:31:
Unable to find libclang: "couldn't find any valid shared libraries matching:
['clang.dll', 'libclang.dll'], set the `LIBCLANG_PATH` environment variable
to a path where one of these files can be found (invalid: [])"
  cargo:rustc-link-lib=static=pg_query
```

`pg_query` generates Rust bindings over libpg_query's C headers with
`bindgen`, which requires a `libclang` shared library. The MSVC toolchain
installed here does not provide one. Requiring developers and CI to install
LLVM just to parse SQL would break the "single static binary, builds
everywhere" goal, so the fallback was taken.

### Fallback: `sqlparser-rs` (PostgreSQL dialect)

`pgdelta-core` depends on `sqlparser = "0.59"`. The crate's PostgreSQL
dialect tokenises and parses DDL; pgdelta adds a thin, explicit layer on top:

* `sql/tokens.rs` — statement splitting that is comment-, string- and
  dollar-quote-aware (PostgreSQL docs §4.1.5, "Comments": `--` and nestable
  `/* ... */`; §4.1.2.4, "Dollar-Quoted String Constants"), with UTF-8 BOM
  stripping;
* `sql/datatype.rs`, `sql/expr.rs` — canonical type and expression rendering;
* `sql/create_table.rs`, `sql/alter_table.rs`, `sql/index.rs`, `sql/misc.rs`
  — statement parsers that map the production to the normalised model;
* `apply.rs` — enforces PostgreSQL's semantic rules (no stubs: unknown or
  unsupported forms are rejected with a source-quoted error, never silently
  dropped).

Every normalisation rule below was checked against the official PostgreSQL
18 documentation; nothing was guessed.

## Official sources consulted

All fetched from `postgresql.org` during milestone 1 (PostgreSQL 18 stable
docs, the oldest supported server is 13; the rules cited here are stable
across 13–18 unless marked otherwise):

* §4.1.1 "Identifiers and Key Words" —
  <https://www.postgresql.org/docs/18/sql-syntax-lexical.html#SQL-SYNTAX-IDENTIFIERS>
* `CREATE TABLE` —
  <https://www.postgresql.org/docs/18/sql-createtable.html>
* `CREATE SEQUENCE` —
  <https://www.postgresql.org/docs/18/sql-createsequence.html>
* `CREATE INDEX` (including "Building Indexes Concurrently") —
  <https://www.postgresql.org/docs/18/sql-createindex.html>
* `ALTER TABLE` —
  <https://www.postgresql.org/docs/18/sql-altertable.html>

PostgreSQL C sources for the auto-generated-name algorithms are cited inline
in `crates/pgdelta-core/src/naming.rs` with `REL_18_STABLE` GitHub URLs.

## Normalisation rules implemented

### Identifiers

* Unquoted identifiers fold to lower case; quoted identifiers keep their
  case exactly (§4.1.1: "Quoting an identifier also makes it case-sensitive,
  whereas unquoted names are always folded to lower case").
* Identifiers are truncated to 63 bytes on a UTF-8 character boundary
  (§4.1.1: "The system uses no more than NAMEDATALEN-1 bytes of an
  identifier ... By default, NAMEDATALEN is 64").
* Unqualified relation names resolve to `public`, matching a fresh
  database's default `search_path`.
* Output always quotes identifiers, as `pg_dump` does: always valid, and
  immune to keyword collisions.

### Columns

* `COLLATE` requires a collatable type; omitted collation is `None` in the
  model, meaning "the type's default collation" (`CREATE TABLE`, `COLLATE`).
* `DEFAULT` expressions must be variable-free (`CREATE TABLE`, `DEFAULT`:
  "any variable-free expression ... cross-references to other columns in the
  current table are not allowed").
* Stored generated columns are modelled. The generation expression may refer
  to other base columns, never to itself or to another generated column
  (`CREATE TABLE`, `GENERATED ALWAYS AS`). PostgreSQL 18 added `VIRTUAL`
  generated columns and made it the default; because generated SQL targets
  13–18, sources must spell `STORED` explicitly (13–17 require it anyway).
* Identity columns are restricted to integer types, are implicitly `NOT
  NULL`, and cannot carry a `DEFAULT` (`CREATE TABLE`, `GENERATED ... AS
  IDENTITY`). Sequence options are normalised with the `CREATE SEQUENCE`
  defaults: ascending `MINVALUE` 1, `MAXVALUE` = type maximum, `START` =
  minvalue, `CACHE` 1, `NO CYCLE`.

### Constraints and indexes

* `PRIMARY KEY` implies `NOT NULL`; at most one primary key per table
  (`CREATE TABLE`, `PRIMARY KEY`).
* A `REFERENCES` clause without a column list resolves to the referenced
  table's primary key; an explicit list must match a non-deferrable unique
  or primary-key constraint, or a non-partial unique index (`CREATE TABLE`,
  `REFERENCES`).
* `NULLS NOT DISTINCT` on `UNIQUE` constraints and unique indexes is
  PostgreSQL 15+; cases using it carry a `min_pg_version.txt` gate so the
  live-database suite skips them on 13/14 instead of weakening an assertion.
* `NOT VALID` is accepted only for `CHECK` and foreign-key constraints
  (`ALTER TABLE`, `ADD ... NOT VALID`).
* Indexes model method, key elements (column/expression, collation, opclass
  and parameters, sort/nulls order), `INCLUDE`, `WITH`, `TABLESPACE` and
  partial predicates (`CREATE INDEX`). An index backing a `PRIMARY KEY` or
  `UNIQUE` constraint is *not* a separate model entry — it shares the
  constraint's name and lifetime.
* `CREATE INDEX CONCURRENTLY` cannot run inside a transaction block
  (`CREATE INDEX`, "Building Indexes Concurrently"), so those statements are
  emitted in a separate, clearly marked non-transactional section.
* An index may be on a table, a partitioned table or a materialized view
  (`CREATE INDEX`; `REFRESH MATERIALIZED VIEW CONCURRENTLY` needs a unique
  one). A materialized view's columns come from its query, which is not
  modelled, so index columns are checked only when the view lists its
  column names. The indexes are dropped with their view and created again
  when the view is recreated.
* `--rename table.old=new` also renames the table's constraints and
  indexes whose names differ from the target's only by the table-name
  prefix and whose definitions match (`old_pkey` becomes `new_pkey` with
  `RENAME CONSTRAINT`), instead of dropping and re-adding them.
* NOT NULL constraint names are not modelled. PostgreSQL 18 stores NOT NULL
  as a named constraint (`<table>_<column>_not_null`), and a table or
  column rename keeps the old name, exactly as a hand-written `RENAME`
  does; pgdelta neither reports nor renames it.

### Ordering and apply semantics

* Drops: constraints → columns → tables → extensions → schemas; a dropped
  table's indexes and constraints die with it.
* Creates: schemas → extensions → tables (non-FK constraints inline) →
  column/constraint alterations → foreign keys (after every referenced
  object exists) → indexes.
* `DROP COLUMN` automatically drops indexes and table constraints involving
  the column (`ALTER TABLE`, `DROP COLUMN`); outside dependents (e.g. FKs
  from other tables) are rejected rather than silently cascaded.
* `SET DATA TYPE ... COLLATE` replaces the collation outright; if omitted,
  the collation is the new type's default (`ALTER TABLE`, `SET DATA TYPE`).
  A type change with a default uses the `pg_dump` pattern: `DROP DEFAULT`,
  `SET DATA TYPE`, `SET DEFAULT` (`ALTER TABLE`, Notes).
* `NOT VALID` → valid is planned as `VALIDATE CONSTRAINT` rather than a
  drop/recreate (`ALTER TABLE`, `VALIDATE CONSTRAINT`).

## Unsupported

Every "unsupported statement" error points here. These forms are rejected
with a source-located error instead of being silently ignored, because
ignoring them would make the generated migration wrong:

* **Tables:** temporary and `UNLOGGED` tables, typed tables (`OF type`),
  table inheritance (`INHERITS`, `NO INHERIT` on `NOT NULL`/`CHECK`).
* **Columns:** `VIRTUAL` generated columns (PostgreSQL 18; use `STORED`);
  the identity options `AS`, `OWNED BY`, `LOGGED` and `UNLOGGED`; `SET NO MINVALUE` / `SET NO MAXVALUE` on an identity column
  (use an explicit value).
* **Constraints:** PostgreSQL 18 `ENFORCED`/`NOT ENFORCED`, table-level
  `NOT NULL` constraints, `WITHOUT OVERLAPS` keys and `PERIOD` foreign keys;
  `INCLUDE`/`WITH`/`USING INDEX TABLESPACE` on primary-key, unique and
  exclusion constraints.
* **Indexes:** `CREATE INDEX ON ONLY` and `ALTER INDEX` forms other than
  `RENAME TO`.
* **`ALTER TABLE` actions** that change state outside the model (for
  example `SET STATISTICS`, `CLUSTER ON`, `INHERIT`, `SET TABLESPACE`).
* **Schemas:** `CREATE SCHEMA ... AUTHORIZATION` and schema elements.
* **Renames that need expression rewriting:** renaming a column that a
  generated column, `CHECK` constraint, index expression or index predicate
  references.
* Publication membership, base and shell types, role-membership grants,
  `GRANT ... ALL ... IN SCHEMA`, column-level grants, transition relations
  in triggers and extension ownership (see "Still out of scope" below).
* Any other statement kind that is not schema DDL (for example DML).

Accepted and ignored, because they do not describe the schema:

* session statements (`SET`, `RESET`, `SHOW`, `BEGIN`, `COMMIT`, `LOCK`);
* what `pg_dump --schema-only` adds around the DDL: psql meta-commands
  such as `\restrict` / `\unrestrict` (pg_dump 17.6+ and 18),
  `SELECT pg_catalog.set_config(...)`, `SELECT pg_catalog.setval(...)`
  `ALTER ... OWNER TO` (ownership is not modelled; the object must
  still exist), `COMMENT ON EXTENSION` (the text belongs to the
  extension) and the identity option `SEQUENCE NAME` (the backing
  sequence's name is not modelled);
* extension `VERSION` and `CASCADE` clauses (version state is managed with
  `ALTER EXTENSION UPDATE`).

Renames are never guessed: a rename diffs as a drop plus a create unless an
explicit `--rename` hint is given.

### Deparsed spellings

SQL files and live introspection share one expression normaliser, so the
spelling PostgreSQL's deparser (and therefore `pg_dump`) uses compares
equal to the spelling an author writes:

* defaults use the assignment type. For example, `'x'::character varying`
  and `'x'` are equivalent defaults for a `varchar(500)` column. An explicit
  `varchar(n)` cast is retained because it can truncate a value before
  assignment. In generated expressions and checks, the known type of the
  other operand can make a cast redundant. For example, an integer literal
  in arithmetic with a `numeric` column is already coerced to `numeric`.
  This uses PostgreSQL's built-in operator rules. [Value storage](https://www.postgresql.org/docs/18/typeconv-query.html),
  [operator resolution](https://www.postgresql.org/docs/18/typeconv-oper.html).
* parentheses around a whole expression, around an atom, and around a
  comparison or `AND` operand of a looser operator are dropped
  (`CHECK ((a > 0))` is `CHECK (a > 0)`); arithmetic parentheses are kept;
* `public.` and `pg_catalog.` qualifiers are dropped from type names,
  collation names, range support functions and `nextval('public.s')`;
* `WITH SCHEMA public` on an extension, quoted storage-parameter values
  (`fillfactor='70'`) and an explicit default multirange name are the
  same as leaving them out.

View bodies are the exception: they are compared as text, so a view in a
SQL file (or a `pg_dump` file, which qualifies every relation) differs
from the same view read from a live database. Use `--shadow` to compare
view bodies deparsed by the same server.

## Milestone 2: extended object coverage

Milestone 2 adds the object kinds above to the same normalised catalog, so
all three sources (SQL file, SQL directory, live database) continue to
compare equal. The following official PostgreSQL 18 pages were fetched with
web tools and are cited from the relevant modules:

* `CREATE TYPE` — <https://www.postgresql.org/docs/18/sql-createtype.html>
* `ALTER TYPE` — <https://www.postgresql.org/docs/18/sql-altertype.html>
* `CREATE DOMAIN` — <https://www.postgresql.org/docs/18/sql-createdomain.html>
* `CREATE SEQUENCE` — <https://www.postgresql.org/docs/18/sql-createsequence.html>
* `CREATE VIEW` — <https://www.postgresql.org/docs/18/sql-createview.html>
* `CREATE MATERIALIZED VIEW` — <https://www.postgresql.org/docs/18/sql-creatematerializedview.html>
* `CREATE FUNCTION` (overloads, pseudo-types) — <https://www.postgresql.org/docs/18/sql-createfunction.html>
* `CREATE TRIGGER` — <https://www.postgresql.org/docs/18/sql-createtrigger.html>
* `CREATE POLICY` — <https://www.postgresql.org/docs/18/sql-createpolicy.html>
* `COMMENT` — <https://www.postgresql.org/docs/18/sql-comment.html>
* `GRANT`/`REVOKE` — <https://www.postgresql.org/docs/18/sql-grant.html>
* partitioning — <https://www.postgresql.org/docs/18/sql-createtable.html>,
  <https://www.postgresql.org/docs/18/ddl-partitioning.html>

### Normalisation rules implemented

* **Types.** Enum labels keep their sort order; `ADD VALUE` appends or
  inserts `BEFORE`/`AFTER` a neighbour, `RENAME VALUE` keeps the position.
  Only appends and in-place renames are planned as `ALTER TYPE`; removals or
  reordering drop and recreate the type. Composite attributes are ordered;
  domain `CHECK`/`NOT NULL` constraints carry generated names; range types
  keep all `SUBTYPE`-family options. All named type properties are part of
  the model identity.
* **Sequences.** Options are fully normalised with the documented defaults,
  including negative increments (descending `MINVALUE` = type minimum,
  `MAXVALUE` = -1, `START` = maxvalue). `OWNED BY` is a first-class field.
* **Views.** The defining query and output columns are stored verbatim. A
  view that reads a table whose column type changes is dropped **before**
  the `ALTER COLUMN ... TYPE` and recreated **after** it, because a view's
  stored target list caches the column type.
* **Routines.** Identity is `(schema, name, input signature)`; OUT
  parameters are ignored exactly as in PostgreSQL's overload resolution.
  `CREATE OR REPLACE` updates a body without dropping dependants; a changed
  signature drops and recreates.
* **Triggers/policies.** Constraint triggers must be `AFTER ... FOR EACH
  ROW` and `INSTEAD OF` triggers must be `FOR EACH ROW`; `INSERT` policies
  cannot carry `USING` and `SELECT`/`DELETE` policies cannot carry `WITH
  CHECK` (CREATE POLICY docs). These rules are validated at apply time.
* **Comments/grants.** `''` and `NULL` both remove a comment. Privileges are
  accumulated per `(object, grantee)`; `REVOKE` removes only the named
  privileges, and an empty grant disappears from the model.
* **Partitioning.** A parent stores `PARTITION BY`; children store their
  bound and parent link. `ATTACH PARTITION` validates that an existing
  table's columns match the parent's; `CREATE TABLE ... PARTITION OF`
  materialises the child.

### Still out of scope (explicitly rejected)

Publication membership (optional in the SPEC), base/shell types, role
membership grants, `GRANT ... ALL ... IN SCHEMA`, column-level grants,
transition relations in triggers, extension ownership, and
generated-expression rewriting on rename. Unsupported forms are rejected
with a source-located error rather than silently dropped. Exclusion
constraints and column `STORAGE` settings were added in milestone 5 (below).

## Live introspection and shadow sources (milestone 3)

A `postgres://` source is introspected through `pg_catalog` with
`tokio-postgres` (`src/introspect.rs`). No `information_schema` views and no
`pg_dump` subprocess are used; the queries are valid on PostgreSQL 13–18 and
gate version-specific columns (`indnullsnotdistinct`, the unique-constraint
nulls flag read via its backing index) behind a `SHOW server_version_num`
check.

Parity with a SQL file is achieved by feeding the catalog's deparsed values
through the *same* normalisers used by the SQL parser:

* `format_type(...)` → `sql::datatype::normalize_type_text`;
* `pg_get_expr(...)` → `sql::expr::normalize_expr_text` (with one balanced
  pair of parentheses removed from CHECK expressions, which `pg_get_expr`
  always adds);
* `pg_get_viewdef(...)` → the same token join used for view bodies;
* index expressions and predicates → `normalize_expr_text`.

Catalog columns and deparsing helpers are cited in the module documentation
at the top of `src/introspect.rs` (PostgreSQL 18 catalog and functions-info
reference pages). TLS uses `tokio-postgres-rustls` (rustls with the `ring`
provider) and follows libpq's `sslmode`: no `sslmode` means `prefer` (try
TLS, fall back to plaintext), `disable` never encrypts, `require` encrypts
without verifying the certificate, and `verify-ca` / `verify-full` verify it
against `sslrootcert=<file.pem>` or, without one, the bundled Mozilla root
store (`verify-full` also checks the host name). See `src/connection.rs`.

`--shadow postgres://...` applies a SQL source statement by statement to a
fresh database derived from PostgreSQL's `template0`. The database name
starts with `pgdelta_shadow_`, and pgdelta drops it after introspection or
an error. The supplied role must be allowed to create databases and execute
the input SQL. Because PostgreSQL performs its own expression
deparsing, name resolution and constraint inference, this is the most
accurate SQL source mode. The integration tests assert that the shadow model
equals the in-process SQL model for every snapshot case.

PostgreSQL 13–18 support `ATTACH PARTITION` and `DETACH PARTITION`. pgdelta
preserves the child table when the target keeps it. Changing the parent
table's partition key or converting an ordinary table to a partitioned
one requires an explicit table rebuild and data migration.

The live tests (in `tests/live_postgres.rs`) require
`PGDELTA_TEST_DATABASE_URL`; when it is unset they print a skip reason and
return. CI sets it for a `postgres:13` … `postgres:18` service-container
matrix.

## Milestone 5: audit, hardening and remaining required coverage

Re-reading the SPEC found two required object properties that the milestone-2
"out of scope" list had wrongly excluded. Both are now implemented in the
same normalised catalog and therefore work for every source (SQL file,
directory, live and shadow).

### Column `STORAGE`

`CREATE TABLE` synopsis (fetched 2026-11-20 from
<https://www.postgresql.org/docs/18/sql-createtable.html>):

> `STORAGE { PLAIN | EXTERNAL | EXTENDED | MAIN | DEFAULT }` … Writing
> `DEFAULT` sets the storage mode to the default mode for the column's data
> type. `EXTENDED` is the default for most data types that support non-PLAIN
> storage.

Both `CREATE TABLE ... STORAGE <mode>` and `ALTER TABLE ... SET STORAGE
<mode>` are parsed, modelled, diffed and rendered. The model stores
`Option<ColumnStorage>`: `None` means `STORAGE DEFAULT`. Live introspection
joins `pg_type` and compares `pg_attribute.attstorage` with
`pg_type.typstorage`, normalising the type default to `None` as well, so a
SQL file and a live database describing the same schema compare equal.
`COMPRESSION` remains out of scope (it is not required by the SPEC).

### Exclusion constraints

The same page defines the synopsis:

> `EXCLUDE [ USING index_method ] ( exclude_element WITH operator [, ...] )
> index_parameters [ WHERE ( predicate ) ]`

Exclusion constraints are modelled as a canonical clause body: unquoted
words are folded to lower case, quoted identifiers keep their quotes, and
spacing follows the same token-join rules as the rest of the parser. Live
introspection deparses them with `pg_get_constraintdef` and passes the text
through the same canonicaliser, so both sources normalise identically.
`DEFERRABLE` uses the existing `Constraint.deferrable` field; `NOT VALID`
is rejected because PostgreSQL only allows it on `CHECK` and foreign keys.

### Hostile-input hardening

`sql::tokens::check_nesting` rejects token streams nested deeper than 128
levels before the recursive expression/type parsers run. A 2,000-level
parenthesised expression previously overflowed the thread stack; it now
produces a source-located parse error (regression test in
`crates/pgdelta/tests/hostile.rs`). BOM stripping, CRLF, missing trailing
semicolons, NUL bytes, unterminated strings/comments, Windows paths, empty
and 5,000-column sources are all exercised at the CLI boundary.
