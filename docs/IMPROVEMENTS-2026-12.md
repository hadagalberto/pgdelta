# Improvements, December 2026

The review of commit `4e4cd67` scored pgdelta 3/10 and listed twelve items.
This table records what was done for each, the tests that check it, and what
is still open. "Live" tests run in the CI `integration-postgres` matrix
(PostgreSQL 13–18, plus 17 over TLS); every generated migration there is
applied and the `pg_dump` of the result is compared with the `pg_dump` of
the target.

| # | Item | Status | Tests |
| - | ---- | ------ | ----- |
| 1 | TLS connections panicked; follow libpq `sslmode` | Done | `hostile.rs::tls_sslmodes_fail_cleanly_without_panicking`; CI step "rustls uses ring only (no aws-lc-rs)"; CI entry "postgres 17 (TLS)" runs the whole live suite with `sslmode=require`, and `live_postgres.rs::tls_matrix_entry_is_encrypted` checks `pg_stat_ssl` |
| 2 | `uuid`, `int2/4/8`, `float4/8`, `tsvector`, `varbit` rejected | Done | `sql::datatype::tests::postgres_type_aliases_normalise`; case `85_type_aliases` (no changes; live parity) |
| 3 | `pg_dump --schema-only` output could not be loaded | Partial: dumps load and match live; no `--include-owners`, view bodies compare as text (see Known limits) | Fixture `tests/fixtures/pg_dump_17_schema.sql` (real CI `pg_dump` output); `pg_dump_input.rs::pg_dump_schema_output_loads_like_the_plain_schema` and five more; live `pg_dump_output_loads_and_matches_live` (dumps every case and compares with introspection); `object_validation.rs::no_milestone_wording_in_errors`; case `86_comment_non_public_schema` |
| 4 | `--online` held the strong lock during `VALIDATE`; no timeouts | Done | `online_phases.rs::online_validate_runs_in_its_own_transaction` (hand-written script) and four more; `safety::tests::validate_in_same_transaction_is_a_hazard`; live `online_plan_never_holds_access_exclusive_during_validate` (polls `pg_locks`) |
| 5 | Generated statements PostgreSQL rejects | Partial: all five rows fixed; a recreated function does not recreate the views that depend on it (row a, see Known limits) | Cases `87_function_return_type`, `88_text_to_int_using`, `89_grant_public`, `90_domain_check_change_with_column`, `91_enum_add_and_use`, each with a hand-written `expected.sql`; all converge live on 13–18 |
| 6 | Missing hazards for `NOT NULL` without default and volatile defaults | Done | `safety::tests::add_not_null_without_default_is_hazard`, `add_column_volatile_default_is_rewrite_hazard`, `add_column_stable_default_is_safe`; `online_phases.rs::online_add_not_null_column_is_phased` |
| 7 | Passwords echoed in errors | Done (after the follow-up below: the first pass missed libpq keyword/value strings, which were echoed whole) | `hostile.rs::connection_errors_never_print_the_password`; `source::tests::redact_handles_urlencoded_and_missing_passwords` |
| 8 | Indexes on materialized views rejected | Done | Case `92_matview_unique_index` (converges live); `object_validation.rs::indexes_on_materialized_views_are_modelled`, `matview_indexes_follow_drop_rename_and_set_schema`; `online_phases.rs::online_index_on_new_matview_is_not_concurrent` |
| 9 | Quadratic ingestion | Done | `tests/scaling.rs::ingestion_is_near_linear` (t(4000)/t(1000) < 6) and `diff_of_3000_tables_is_fast` (< 3 s), run by the CI `scaling` job in release mode. First CI run: ratio 4.86, in-process 3000-table diff 418 ms. The CLI diff of two 3000-table files took 17 s in the review and 0.6 s locally after the change |
| 10a | `--schema` / `--exclude-schema` | Done | `cli.rs::schema_filter_limits_the_plan`; `object_validation.rs::schema_filter_follows_object_schemas` |
| 10b | Rename constraints and indexes with their table | Partial: PostgreSQL 18 NOT NULL constraint names are not renamed (see Known limits) | Case `93_rename_table_renames_pkey` (hand-written `expected.sql`: two `RENAME CONSTRAINT`, one `ALTER INDEX ... RENAME`, an FK pointing at the renamed table); converges live on 13–17, and on 18 with the comparison described below |
| 10c | `apply` subcommand | Done | Live `apply_executes_phases_and_stops_on_error`; `cli.rs::apply_requires_a_live_from_database`; `execute::tests::first_line_skips_comments` |
| 11 | Hazard-line spacing, stale README status, stderr ordering, temp dirs | Done | `safety::tests::color_report_is_stable` (hand-written expected text); `cli.rs::output_file_is_written_even_if_stderr_closes`; the README no longer states a case count; `hostile.rs` uses `tempfile::TempDir` |
| 12 | Stale oracle comments, pinned `pg_dump`, Cargo metadata, releases | Done | CI installs `postgresql-client-18` and prints `pg_dump --version`; `[workspace.package]` has `rust-version`, `readme`, `keywords`, `categories`, checked by the CI `msrv` job; `release.yml` builds four archives and `SHA256SUMS` on a tag or by hand and never publishes (a `workflow_dispatch` dry run uploaded all of them) |

## Independent review follow-up

A second, independent review confirmed three findings in the work above.

| Finding | Status | Tests |
| ------- | ------ | ----- |
| (MEDIUM-LOW) A libpq keyword/value connection string was taken for a file path and the not-found error printed it, password included (`pgdelta diff --from "host=127.0.0.1 port=1 user=u password=Zq9Secret dbname=d" --to x.sql`) | Done. Keyword/value strings are recognised with the libpq grammar (section 32.1.1.1) when every keyword is one of the 52 of section 32.1.2, so a file name with `=` stays a file; existing paths still win. `redact` hides `password`, `sslpassword`, `oauth_client_secret`, `scram_client_key` and `scram_server_key` values in URLs (userinfo and query) and keyword/value text, any case, spaces around `=`, quoted or escaped values, an unterminated quote hiding the rest; an unrecognised argument with `@` is not echoed at all; `SourceSpec` has a redacting `Debug`; `--shadow` accepts keyword/value strings (`dbname` is appended, the last setting wins). Not covered: a password typed under a misspelt keyword (`passwrd=`) is shown, because nothing marks it as a secret | `hostile.rs::keyword_value_connection_strings_are_connections_and_never_leak` (8 spellings × `diff --from`, `diff --to --json`, `inspect`; the first failed before the fix), `unrecognised_sources_never_echo_a_password` (failed before), `keyword_value_shadow_connection_never_leaks`; `source::tests::keyword_value_strings_are_recognised_by_the_libpq_grammar`, `keyword_value_sources_parse_as_connections`, `unrecognised_sources_are_errors_that_hide_passwords`, `redaction_covers_every_password_spelling`, `shadow_database_is_selected_in_both_connection_forms` |
| (LOW) Type spellings | Done. Oracle: PostgreSQL manual chapter 8 and `format_type`, quoted in the test file. Bare `float` = `double precision`, `float(1..24)` = `real`, `float(25..53)` = `double precision`, other precisions rejected (8.1.3); `dec`/`decimal` = `numeric` (8.1.2); array dimensions and sizes ignored (8.15.1); bare `bpchar` stays `bpchar`, `bpchar(n)` = `character(n)` (8.3); quoted `"char"` keeps its quotes (8.3, Special Character Types). Live parity for these spellings is checked only through the CI matrix, not locally | `tests/type_spelling.rs` (5 tests, all failed before the fix) |
| (LOW) An online NOT NULL plan flagged its own helper `DROP CONSTRAINT` as destructive, so `--fail-on-hazard` always failed | Done. The online rewrite marks the statements it adds (`PlanStatement::online_helper`); only their `drop-constraint` hazard is removed. Exemption is by provenance, not by name: a user constraint named like the helper is still flagged. `pgdelta lint` on a hand-written script still flags every `DROP CONSTRAINT` | `online_phases.rs::online_not_null_helper_drop_is_not_a_hazard` (SET NOT NULL and ADD COLUMN NOT NULL; failed before), `user_constraint_named_like_the_helper_is_still_a_hazard`; `cli.rs::online_not_null_plan_passes_fail_on_hazard` |

## Known limits

* **NOT NULL constraint names on PostgreSQL 18 (item 10b).** PostgreSQL 18
  stores each NOT NULL as a named constraint (`<table>_<column>_not_null`).
  `ALTER TABLE ... RENAME` keeps that name, exactly like a hand-written
  rename, and pgdelta does not model NOT NULL names at all. After a renamed
  table the `pg_dump` of the migrated database therefore still says
  `CONSTRAINT users_id_not_null NOT NULL` where a fresh target says
  `people_id_not_null`. Only for cases with `--rename` hints does the live
  oracle compare such NOT NULL constraints without their name; every other
  line must still match.
* **`OWNER TO` (item 3)** is accepted and ignored. The review also proposed
  an `--include-owners` flag that models owners; it is not implemented.
* **View bodies (item 3)** are compared as normalised text. A `pg_dump` of a
  view can spell the query differently from the authored SQL; use
  `--shadow` to let PostgreSQL deparse both sides.
* **Recreated functions (item 5a)** are dropped and created again. The
  [independent audit](AUDIT-CODEX-2026-12.md) added recreation of views
  with recognized calls and their dependent views. Other function
  dependencies can still block `DROP FUNCTION`.
