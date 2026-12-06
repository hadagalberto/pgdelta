# pgdelta

A single-binary Rust CLI + library that diffs two PostgreSQL schemas and
generates a safe, dependency-ordered migration script. Sources can be `.sql`
files, directories of `.sql` files ("declarative schema"), or live databases
(a `postgres://` URL or a libpq `host=... dbname=...` keyword/value string)
introspected through `pg_catalog` (PostgreSQL 13–18).
A `--shadow` source applies SQL to a throwaway database and introspects it —
the most accurate mode, because PostgreSQL validates and normalises the DDL.

MIT licensed. [Leia em português](README.pt-BR.md).

## Install

pgdelta is not published to crates.io yet. Build it from source with a Rust
toolchain (1.88 or newer):

```sh
# Straight from git
cargo install --locked --git https://github.com/hadagalberto/pgdelta pgdelta

# Or from a clone
git clone https://github.com/hadagalberto/pgdelta && cd pgdelta
cargo install --locked --path crates/pgdelta
```

Once releases are published, prebuilt binaries for Linux, Windows and macOS
(with `SHA256SUMS`) will be attached to each GitHub release.

## Features

* **Sources**: `.sql` files, directories of `.sql` files, `pg_dump
  --schema-only` output (session `SET`/`set_config`/`setval` lines and
  `OWNER TO` are accepted and ignored), and live databases (`postgres://`
  URLs or libpq keyword/value strings) introspected through `pg_catalog` (PostgreSQL 13–18). `--shadow` lets
  PostgreSQL itself validate and normalise SQL sources.
* **Objects**: schemas, extensions, tables (columns, defaults, identity,
  generated columns, `STORAGE`, partitions), primary key / unique / check /
  foreign key / exclusion constraints, indexes on tables and materialized
  views, views and materialized views, sequences, enums, domains, composite
  types, functions and procedures, triggers, row-level security policies,
  comments and grants.
* **Ordering**: one dependency graph orders creates, alters and drops,
  including view chains, mutual foreign keys and cross-schema references.
* **Safety**: every statement is classified as destructive or locking (see
  [Hazard analysis](#hazard-analysis)); `--fail-on-hazard` turns hazards
  into exit code 2 for CI.
* **Online plans**: `--online` splits the migration into committed phases
  (`ADD ... NOT VALID`, then each `VALIDATE` in its own transaction, then
  `SET NOT NULL`), builds indexes `CONCURRENTLY` outside a transaction, and
  sets `lock_timeout` in every block.
* **Renames**: opt-in `--rename` hints for tables, columns and other objects;
  never guessed. A table rename also renames its derived constraint and
  index names (`users_pkey` → `people_pkey`).
* **Apply**: `pgdelta apply` runs the plan against the `--from` database
  block by block, stops at the first error and prints per-statement timing.
* **Schema filters**: `--schema` / `--exclude-schema` on `diff`, `apply` and
  `inspect`.
* **Security**: TLS follows libpq's `sslmode` (`prefer` by default,
  `require`, `verify-ca`, `verify-full`, `sslrootcert`). pgdelta redacts
  recognized credential fields when it reports a connection string.
  `PGDELTA_FROM` / `PGDELTA_TO` keep URLs out of process arguments.

The table-driven cases in `crates/pgdelta-core/tests/cases` are checked
against a live PostgreSQL 13–18 matrix: each generated migration is applied
and the `pg_dump` of the result must equal the `pg_dump` of the target.

See [SPEC.md](SPEC.md) for the design, [docs/parser.md](docs/parser.md) for
the parser decision and what is not modelled, and
[docs/safety.md](docs/safety.md) for the hazard rules and their official
PostgreSQL citations.

## Usage

The SQL-file examples below use `examples/basic/` and the synthetic
`pg_dump` fixture. Both READMEs' commands are tested. Running the live
examples against PostgreSQL requires a reachable server. `pgdelta` below is the
installed binary; from a clone, `cargo run -p pgdelta --` works the same.

```sh
# Generate a migration script (writes migration.sql)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --output migration.sql

# JSON plan (sections, statements, hazards, summary)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql --json

# Online-safe plan in committed phases, with lock_timeout = 5s per block
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql --online

# Explicit timeouts (also allowed without --online)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --lock-timeout 2s --statement-timeout 15min

# Opt-in rename hints (never guessed silently); may be repeated
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --rename table.users=people --rename column.people.email=contact

# Only some schemas (repeatable; --exclude-schema wins)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --schema public --exclude-schema audit

# Fail CI when the plan contains hazards (exit code 2)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --fail-on-hazard

# Analyse a handwritten migration with the same rules
pgdelta lint migration.sql --json

# Dump the normalised model of a source (pg_dump --schema-only output works)
pgdelta inspect examples/basic/old.sql
pgdelta inspect crates/pgdelta-core/tests/fixtures/pg_dump_17_schema.sql

# Diff a live database against a declarative schema; the URL comes from the
# environment so the password stays out of the process list
PGDELTA_FROM=postgres://user:pass@host/db \
  pgdelta diff --to examples/basic/new.sql

# libpq keyword/value connection strings work too (spaces around "=" are
# optional; quote values that contain spaces)
PGDELTA_FROM="host=db.example port=5432 user=app dbname=app password='s3 cret'" \
  pgdelta diff --to examples/basic/new.sql

# Encrypted connection that verifies the server against a private CA
pgdelta diff --to examples/basic/new.sql \
  --from 'postgres://user@host/db?sslmode=verify-full&sslrootcert=ca.pem'

# Migrate the live database itself, in online phases
PGDELTA_FROM=postgres://user:pass@host/db \
  pgdelta apply --to examples/basic/new.sql --online --allow-hazards

# Let PostgreSQL validate and normalise SQL sources in a shadow database
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --shadow postgres://user:pass@host/postgres
```

### The script

Every `BEGIN; ... COMMIT;` block is one transaction; run the blocks in
order. Without `--online` there is usually one block; an added enum value
gets its own first transaction, because it cannot be used before that
transaction commits. With `--online` (or a timeout flag) each block starts
with `SET LOCAL lock_timeout` /
`statement_timeout`, and `--online` adds the phases. Statements that cannot
run in a transaction (`CREATE INDEX CONCURRENTLY`) follow in a clearly
marked non-transactional section that starts with a session-level `SET`.
For `examples/basic` the `--online` plan begins:

```sql
BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE "public"."users";
...
ALTER TABLE "public"."posts" ADD CONSTRAINT "posts_user_id_not_null_check" CHECK ("user_id" IS NOT NULL) NOT VALID;
...
COMMIT;

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE "public"."posts" VALIDATE CONSTRAINT "posts_user_id_not_null_check";

COMMIT;
```

The script is written first; the human summary and hazard markers then go
to **stderr**, and SQL and JSON go to **stdout**, so either can be piped
safely. `--color auto|always|never` controls ANSI colour (`auto` honours
`NO_COLOR`).

### `apply`

`pgdelta apply` plans exactly like `diff`, with `--from` as the database to
migrate (it must be a `postgres://` URL or a libpq keyword/value string), then executes the blocks in order.
It first prints the statement counts and the hazard report; a plan with
hazards is refused (exit 2) unless `--allow-hazards` is given, so review it
with `pgdelta diff` first. Each statement prints its time
(`  ok     12.3 ms  ALTER TABLE ...`). At the first error the current block
is rolled back and pgdelta exits 1; blocks committed before it stay applied,
so running `apply` again plans only what is still missing.

Each `--shadow` load creates and drops its own temporary database. The
connection role needs `CREATE DATABASE`. Use SQL sources you trust with
that role's permissions.

### Exit codes

| Code | Meaning |
| ---- | ------- |
| 0 | Success (including "no changes"). |
| 1 | Operational error (bad source, invalid SQL, invalid rename hint, failed `apply` statement). |
| 2 | Hazards found and `--fail-on-hazard` was requested, or `apply` refused a plan with hazards. |

### Hazard analysis

Every statement is classified as **destructive** (`DROP TABLE/SCHEMA/COLUMN`,
`DROP CONSTRAINT`, `DROP FUNCTION`, narrowing a column type, a type change
whose cast may fail, removing enum values, `ADD COLUMN ... NOT NULL` without
a default) or **locking** (`ALTER COLUMN TYPE` rewrites, `ADD COLUMN` with a
volatile default, `SET NOT NULL` without a validated `CHECK`, `ADD
CHECK/FOREIGN KEY` without `NOT VALID`, `VALIDATE` in the transaction that
added the constraint, standard `CREATE INDEX`, `CREATE INDEX CONCURRENTLY`
inside a transaction). `--online` removes the locking hazards that can be
made safe without changing the final schema; destructive steps are still
reported because they discard data. A hazard line reads:

```text
  [!] statement 1 [destructive] drop-table: DROP TABLE removes every row in the table; ...
      DROP TABLE "public"."users";
```

The codes and their PostgreSQL sources are listed in
[docs/safety.md](docs/safety.md).

## Development

```sh
cargo build --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo test --workspace
```

The live integration tests need `PGDELTA_TEST_DATABASE_URL` pointing at a
PostgreSQL 13–18 server, and a `pg_dump` client at least as new as the
server (CI uses `pg_dump` 18): the convergence oracle runs `pg_dump
--schema-only`. Set `PGDELTA_TEST_PGDUMP` to change the command, e.g.
`/usr/lib/postgresql/18/bin/pg_dump --schema-only --no-owner {url}`. With no URL set they print a skip reason and return;
the CI matrix runs them against `postgres:13` … `postgres:18` service
containers. Locally, Docker works:

```sh
docker run -d --name pgdelta-pg -e POSTGRES_PASSWORD=postgres \
  -p 55432:5432 postgres:17
PGDELTA_TEST_DATABASE_URL=postgres://postgres:postgres@localhost:55432/postgres \
  cargo test --workspace -- --test-threads=1
```

The scaling tests check large schemas in the default test run. Set
`PGDELTA_TEST_TIMINGS=1` and run
`cargo test --release -p pgdelta-core --test scaling` to check elapsed times.

Line endings are LF (`.gitattributes`). The repository is not published to
crates.io.

## Layout

* `crates/pgdelta-core` — model, SQL parsing/applying, diff, planner,
  safety analysis, rename hints and reporting;
* `crates/pgdelta` — `clap` command line (`diff`, `inspect`, `lint`,
  `apply`);
* `crates/pgdelta-core/tests/cases` — table-driven `(from.sql, to.sql)`
  fixtures with insta snapshots or hand-written `expected.sql`, and the
  `pg_dump` convergence oracle;
* `docs/` — parser decision, safety rules, SPEC checklist and citations;
* `examples/basic/` — runnable source fixtures used by the README examples;
* `.github/workflows/ci.yml` — build, lint, tests on Linux/macOS/Windows, an
  MSRV check, release-mode scaling checks and a PostgreSQL 13–18 matrix
  (plus PostgreSQL 17 over TLS);
* `.github/workflows/release.yml` — builds release archives on a tag or by
  hand; it never publishes anything.
