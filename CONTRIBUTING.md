# Contributing to pgdelta

Thanks for helping. The design is in [SPEC.md](SPEC.md); open an issue
before a change that goes beyond it.

## Ground rules

* No stubs: no `todo!()`, `unimplemented!()`, ignored or placeholder tests,
  and no features that silently do nothing. Unsupported SQL must fail with a
  source-located error. The one exception is `tests/scaling.rs`: its timing
  checks are `#[ignore]` because they only mean something in release mode,
  and the CI `scaling` job runs them with `--release -- --ignored`.
* Tests assert real behaviour with known-valid and known-invalid vectors.
  Never weaken or delete a test to make a change pass — fix the root cause.
* Production rules must be backed by the official PostgreSQL documentation
  (or source) and cited in a code comment or `docs/parser.md`. Never invent a
  grammar position or a semantic rule.
* Line endings are LF in the repository (`.gitattributes`).

## Before opening a change

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The live-database suite additionally needs a PostgreSQL connection:

```sh
PGDELTA_TEST_DATABASE_URL=postgres://user:pass@localhost:5432/postgres \
  cargo test -p pgdelta-core --test live_postgres
```

It creates and drops its own temporary databases and skips itself when the
variable is absent. Version-gated cases are skipped on older servers via
their `min_pg_version.txt` files.

## Safety rules

Hazard rules must stay backed by the official PostgreSQL documentation. The
citations and the rationale for the `--online` rewrites are collected in
[docs/safety.md](docs/safety.md) and repeated at the top of
`crates/pgdelta-core/src/safety.rs` and `src/rename.rs`. When adding a rule,
add a known-valid and a known-invalid vector to the unit tests in `safety.rs`
and, when the rewrite is involved, a convergence assertion in
`tests/milestone4.rs`. Never silence a hazard to make a test pass — either
the rule is wrong (fix it with a citation) or the plan should be rewritten.

Rename detection is opt-in: do not add silent heuristics. A `--rename` hint
must be validated against both catalogs and emitted as a real `ALTER ...
RENAME` statement.

The CLI tests (`crates/pgdelta/tests/cli.rs`) assert exit codes and the
stdout/stderr split: machine output (SQL/JSON) stays on stdout, human summaries
and hazards on stderr.

## Adding a table-driven case

Create `crates/pgdelta-core/tests/cases/<NN>_<name>/from.sql` and `to.sql`,
plus an `expected.sql` written by hand from the PostgreSQL documentation:
`table_driven.rs` compares the rendered script with it verbatim. Never copy
the expected text from pgdelta's own output. (Older cases still use insta
snapshots under `tests/snapshots/`; review any change to them line by line.)
The convergence oracle runs automatically for every case, offline and in the
PostgreSQL 13–18 CI matrix.

## Releases

`.github/workflows/release.yml` builds `pgdelta` for
`x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, `x86_64-apple-darwin`
and `aarch64-apple-darwin`, plus a `SHA256SUMS` file, as workflow artifacts.
It runs on a `v*` tag push or by hand (`workflow_dispatch`, a dry run). It
never publishes: no GitHub release and no crates.io upload. A maintainer
creates the release by hand from the artifacts of a tag run.
