# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed in the independent audit

- Preserve SQL literals and meaningful casts, accept the minimum `bigint`
  sequence value, and clip generated names on UTF-8 character boundaries.
- Match authored defaults, generated expressions and checks to equivalent
  PostgreSQL catalog expressions when the known types make a cast redundant.
- Recreate dependent views in order when a function must be replaced. Keep
  child tables when detaching or moving partitions, and reject in-place
  partition-key changes that PostgreSQL cannot execute.
- Require a current validated check on the same table before suppressing a
  `SET NOT NULL` scan warning.
- Parse libpq TLS options without changing quoted values, redact encoded
  credential names, keep multiline source descriptions inside SQL
  comments, and give every shadow load its own temporary database.

The items of the December 2026 review, with their tests, are listed in
[docs/IMPROVEMENTS-2026-12.md](docs/IMPROVEMENTS-2026-12.md).

### Fixed (independent review follow-up)

- A libpq keyword/value connection string (`host=... password=...`) was
  treated as a file path, and the "neither a file nor a directory" error
  printed it whole, password included. Such strings (every keyword one of
  libpq's documented ones) are now live sources for `--from`, `--to`,
  `inspect` and `--shadow`. Redaction no longer depends on recognition: the
  values of `password`, `sslpassword`, `oauth_client_secret` and the SCRAM
  keys are hidden in any letter case, with or without spaces around `=`,
  quoted or not, and an unrecognised argument containing `@` is not echoed.
  `SourceSpec`'s `Debug` output is redacted too.
- Type spellings follow the PostgreSQL manual: bare `float` is
  `double precision` and `float(p)` outside 1–53 is rejected; `dec(p,s)` is
  `numeric(p,s)`; array dimensions and sizes (`int[][]`, `int[3]`) no
  longer produce an `ALTER COLUMN ... TYPE`; bare `bpchar` stays `bpchar`
  instead of becoming `character` (= `character(1)`); the one-byte `"char"`
  type keeps its quotes in generated DDL.
- An `--online` NOT NULL plan no longer reports its own helper
  `DROP CONSTRAINT` as a destructive hazard, so `--fail-on-hazard` passes
  for it. `PlanStatement` has a new `online_helper` field.

### Added

- `pgdelta apply` plans like `diff` and executes the plan on the `--from`
  database block by block. It refuses a plan with hazards unless
  `--allow-hazards` is given (exit 2), prints the time of each statement and
  stops at the first error, rolling back only the current block.
- `--online` now runs in committed phases: `ADD ... NOT VALID`, each
  `VALIDATE CONSTRAINT` in its own transaction, then `SET NOT NULL`, then
  `CREATE INDEX CONCURRENTLY` outside a transaction.
- `--lock-timeout` and `--statement-timeout` (`lock_timeout` defaults to 5s
  with `--online`); every block starts with `SET LOCAL`.
- `--schema` / `--exclude-schema` (repeatable) for `diff`, `apply` and
  `inspect`.
- `--from` / `--to` fall back to `PGDELTA_FROM` / `PGDELTA_TO`.
- `pg_dump --schema-only` output loads: psql meta-commands, `set_config`,
  `setval`, `SET` and `OWNER TO` are accepted and ignored, three-part column
  comment names are accepted, and pg_dump's deparsed spellings compare equal
  to authored SQL.
- Type aliases `int2/int4/int8`, `float4/float8`, `uuid`, `tsvector`,
  `tsquery` and `varbit`; extension types keep their typmods as written.
- Indexes on materialized views (dropped with the view, recreated after it,
  never `CONCURRENTLY` when the view is new).
- `--rename table.old=new` also renames the table's derived constraint and
  index names (`old_pkey` becomes `new_pkey`).
- Hazards `add-not-null-without-default`, `volatile-default-rewrite`,
  `type-cast-may-fail`, `drop-routine` and, in `lint`,
  `validate-in-same-transaction`.
- TLS follows libpq's `sslmode` (`prefer` by default, `require`,
  `verify-ca`, `verify-full`) and `sslrootcert`; a missing password comes
  from `PGPASSWORD` or the password file.
- CI: an MSRV job (Rust 1.88), release-mode scaling checks, a PostgreSQL 17
  entry over TLS, a check that rustls does not use aws-lc-rs, and a pinned
  `pg_dump` 18 client for the convergence oracle.
- `release.yml` builds Linux, Windows and macOS archives plus `SHA256SUMS`
  on a tag or by hand. It does not publish anything.

### Changed

- Hazard lines read `[destructive] drop-table: ...` (a space after the
  category tag).
- The script is written before the human summary, and a closed stderr no
  longer stops it from being written.
- Column comments are rendered as `COMMENT ON COLUMN "schema"."table"."column"`.
- Error messages for unsupported statements name what is not modelled and
  point to `docs/parser.md#unsupported` instead of "milestone" wording.
- SQL ingestion and planning are near-linear: a CLI diff of two
  3000-table files went from 17 s (review measurement) to 0.6 s locally;
  the in-process CI check takes about 0.4 s.

### Fixed

- Every TLS connection panicked ("Could not automatically determine the
  process-level CryptoProvider").
- Connection URLs with passwords were echoed in errors and script headers.
- A function return-type change used `CREATE OR REPLACE`, which PostgreSQL
  refuses; it now drops and creates the function.
- `ALTER COLUMN ... TYPE` without an assignment cast now has `USING`.
- `GRANT ... TO PUBLIC` was rendered as the quoted role `"PUBLIC"`.
- A domain `CHECK` change dropped the domain while columns used it; it is
  now altered in place.
- `ALTER TYPE ... ADD VALUE` runs in its own transaction, so later
  statements can use the new value.
- Materialized views were recreated only because of `WITH [NO] DATA`.
- The hostile-input tests left `pgdelta-hostile-*` directories in the
  temporary folder.

## [0.5.0] — milestone 5

### Added

- Column `STORAGE` modes (`PLAIN`/`EXTERNAL`/`EXTENDED`/`MAIN`/`DEFAULT`) in
  `CREATE TABLE`, `ALTER TABLE ... SET STORAGE`, the model, the diff and the
  planner. Introspection normalises the type default via `pg_type.typstorage`
  so SQL and live sources converge.
- Exclusion constraints (`EXCLUDE [USING method] (...)`) parsed, modelled,
  diffed, rendered and introspected through `pg_get_constraintdef`; they are
  reported as a locking `constraint-scan` hazard.
- `docs/SPEC-CHECKLIST.md`: every SPEC requirement with its verification
  status and the command or test that checks it.
- Hostile-input CLI regression suite (malformed SQL, BOM/CRLF, NUL bytes,
  Windows paths, empty/oversized sources, invalid flags and rename hints,
  unreachable databases) and runnable `examples/basic/` fixtures for both
  READMEs.

### Changed

- CI now runs `cargo fmt --all -- --check`, `cargo clippy --workspace
  --all-targets -- -D warnings`, `cargo build --workspace` and `cargo test
  --workspace` on Ubuntu, Windows and macOS, in addition to the PostgreSQL
  13–18 integration matrix.

### Fixed

- Deeply nested SQL (2,000 parentheses) no longer overflows the stack: token
  nesting above 128 levels is rejected with a source-located parse error.
- README examples used the nonexistent `--out` flag; they now use the real
  `--output` flag and verified fixture paths.

## [0.4.0] — milestone 4

### Added

- Safety analysis for every planned and linted statement: destructive hazards
  (`DROP TABLE/SCHEMA/COLUMN/CONSTRAINT`, type narrowing) and locking hazards
  (`ALTER COLUMN ... TYPE` rewrites, `SET NOT NULL` without a validated check,
  `ADD CONSTRAINT` without `NOT VALID`, standard index builds, concurrent
  index builds inside a transaction). Rules and official PostgreSQL citations
  live in `docs/safety.md` and in `src/safety.rs`.
- `--online`: rewrites `CHECK`/`FOREIGN KEY` additions to `NOT VALID` +
  `VALIDATE CONSTRAINT`, wraps `SET NOT NULL` in a validated-check sequence
  (with the helper constraint dropped afterwards so the schema converges), and
  moves `CREATE INDEX CONCURRENTLY` to the non-transactional section
  (partitioned-table indexes are exempt — concurrent builds are unsupported).
- `pgdelta lint migration.sql` for handwritten migrations, with human and
  `--json` output using the same analyser as generated plans.
- Opt-in `--rename table.old=new` / `--rename column.table.old=new` hints
  (also `index`, `view`, `type`, `sequence`): emitted as `ALTER ... RENAME`
  before the rest of the plan, never guessed silently, and validated against
  both catalogs.
- Colored human hazard summary on stderr with `--color auto|always|never`
  (`auto` honours `NO_COLOR`); JSON plans now carry per-statement hazards and
  per-category summary counts.
- `--fail-on-hazard` returns exit code 2 for `diff` and `lint`.
- Property test for online-plan convergence, plus milestone-4 integration and
  CLI tests covering known-valid/known-invalid vectors, JSON, colour, rename
  hints and exit codes.

### Fixed

- `ALTER TABLE ... RENAME TO` in the in-memory applier now propagates the new
  name to foreign keys, indexes, triggers, policies, owned sequences,
  partitions, view queries and comments/grants, matching PostgreSQL's OID
  references.
- Hazard keyword matching handles both `CHECK (` and the tokeniser's
  canonical `CHECK(` form, and ignores SQL comments and string literals.

## [0.3.0] — milestone 3

### Added

- Live source support: `postgres://` sources are introspected from
  `pg_catalog` with `tokio-postgres` (rustls for TLS connections), covering
  every modelled object kind on PostgreSQL 13–18.
- `--shadow postgres://...` for `diff` and `inspect`: SQL sources are applied
  to a dedicated shadow database (created on first use, emptied on every
  load) and introspected, which is the SPEC's most accurate source mode.
- Live convergence tests for all 75 snapshot cases: apply `from`, run the
  generated migration, introspect, and verify the diff against the introspected
  `to` is empty. Parity tests assert the SQL-file model equals the live model;
  shadow-mode tests assert the shadow model matches the SQL-file model. No
  `pg_dump` binary is required. Tests skip with a printed reason when
  `PGDELTA_TEST_DATABASE_URL` is unset.

### Fixed

- `ALTER COLUMN ... TYPE` now re-applies a column default *after* the type
  change (the lexicographic statement key previously put `SET DEFAULT` first,
  leaving a stale cast on the live column).
- Identity drops are ordered before `DROP NOT NULL`, as PostgreSQL requires.
- `CREATE INDEX ... USING <method> (<columns>)` now includes the required space
  before the column list.

## [0.2.0] — milestone 2

### Added

- Model, parser, diff and planner coverage for enum (including `ADD VALUE`),
  composite, domain and range types, standalone sequences, plain and
  materialized views, overloaded functions/procedures, triggers, RLS
  policies, partitioned tables, comments and grants.
- Full catalog dependency graph: views depending on a changed column are
  dropped before `ALTER COLUMN ... TYPE` and recreated afterwards.
- Known-valid and known-invalid vector tests for every new object kind; 30
  new snapshot/convergence cases (75 total).
- Parser normalisation rules and official PostgreSQL documentation citations
  in `docs/parser.md`.

### Fixed

- Dropping a table with a self-referencing foreign key no longer reports a
  dependency error (PostgreSQL drops the constraint with the table).

## [0.1.0] — milestone 1

### Added

- Cargo workspace with `pgdelta-core` (library) and `pgdelta` (`clap` CLI).
- Normalised catalog model: schemas, extensions, tables, columns (defaults,
  generated, identity, collation), constraints and indexes.
- SQL file and SQL directory sources, applied in statement order to the model.
- Diff and dependency-ordered migration plans, with transactional and
  non-transactional sections.
- `pgdelta diff` (SQL/JSON output) and `pgdelta inspect` subcommands.
- Parser decision (`sqlparser-rs` fallback, with the reasons recorded in
  `docs/parser.md`).
- Table-driven insta snapshot fixtures, property tests and a live-database
  convergence suite wired into the PostgreSQL 13–18 CI matrix.
- MIT license, bilingual READMEs, contributing guide, `.gitattributes` (LF).
