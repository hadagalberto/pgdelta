# Independent audit, December 2026

The audit used [SPEC.md](../SPEC.md) as the requirements baseline and checked
the current implementation, cases, CLI documentation and CI. The earlier
[checklist](SPEC-CHECKLIST.md), [review](REVIEW-FIXES.md) and
[follow-up](IMPROVEMENTS-2026-12.md) record prior findings.

## Findings

| ID | Severity | Location | Description | Fix | Regression test |
| --- | --- | --- | --- | --- | --- |
| A01 | High | `connection.rs` | TLS parsing split libpq settings on whitespace and altered quoted values. A spaced `sslmode` could fail to parse or pass through the filter used to select the TLS policy. | Parse settings with the same keyword/value grammar as source recognition. Preserve untouched settings verbatim and decode TLS values after identifying them. | `tls_options_follow_libpq_keyword_value_grammar` |
| A02 | High | `source.rs` | Diagnostics left percent-encoded credential keys unredacted and could expose part of a URI password after `#`. | Decode credential keys for comparison and mask the whole parameter value as parsed by the driver. Test that CLI help also hides connection values supplied through the environment. | `url_diagnostics_redact_encoded_secret_parameter_names`, `redaction_covers_every_password_spelling`, `help_hides_environment_connection_values` |
| A03 | High | `source.rs`, `introspect.rs` | A shadow load reused a fixed database and reset its objects. A URI query `dbname` could survive the path rewrite and select a different database. | Create a distinct database from `template0` for each load. Set its name on the parsed configuration and clean it up on success and operational failure. | `shadow_database_is_selected_in_both_connection_forms`, `each_shadow_load_has_a_distinct_database_name`, existing CI shadow parity suite |
| A04 | High | `sql/expr.rs` | SQL expression normalization could erase value-changing casts and modify literal text containing `CAST(...)`. The expression parser also accepted a valid prefix followed by a query clause. | Parse one complete expression and normalize specific deparser casts in their AST context. Preserve meaningful casts and string contents. | `expression_normalization_preserves_meaningful_casts_and_literal_text`, `expression_parser_rejects_a_query_clause_in_a_check` |
| A05 | High | `sql/tokens.rs`, `source.rs` | Reconstructing SQL from decoded tokens for execution lost escaped quotes, line breaks, and comments between tokens. | Use tokenizer spans to retain original statement slices for lint and shadow execution. Escape decoded quotes when reconstructing tokens for the SQL model. | `sql_splitting_preserves_lexical_boundaries` |
| A06 | High | `diff.rs`, `plan.rs`, `model/view.rs` | A routine return-type change could leave dependent views blocking the drop. The create graph also missed views ordered before their prerequisite, and recreation could lose unchanged comments and grants. | Propagate recreation through readers, build create edges before sorting, and re-emit retained metadata. Use an ordered ready set for wide graphs. | `function_return_type_change_recreates_dependent_views`, case `95_function_view_dependencies`, existing large-schema tests |
| A07 | High | `diff.rs`, `plan.rs` | Detaching or moving an existing partition could drop its child table and lose data. | Detach from the old parent when the target retains the child, then reattach if needed. | `detaching_or_moving_a_partition_preserves_the_table`, case `94_partition_detach` |
| A08 | High | `safety.rs` | Lint suppressed the `SET NOT NULL` scan warning for checks that allowed NULL, belonged to another schema, had been dropped, or were rolled back. It also missed some explicit transaction forms and could read dollar-quoted data as DDL. | Track qualified checks and transaction forms, including chained transactions and rollback to a savepoint. Use PostgreSQL tokens to mask literals and handle nested comments. | `lint_requires_a_current_check_that_proves_non_nullness`, `lint_tracks_explicit_transaction_forms`, `lint_ignores_nested_comments_and_dollar_quoted_data` |
| A09 | Medium | `apply.rs`, `sql/objects.rs`, `plan.rs` | The parser and planner accepted invented in-place partitioning syntax. Creation also accepted missing partition-key columns. | Validate key columns on creation. Reject in-place changes before generating a script. | `unsupported_in_place_partitioning_conversions_fail_before_emitting_sql` |
| A10 | Medium | `naming.rs` | A multi-column generated index name could panic when byte truncation split a multibyte character. | Clip at a UTF-8 character boundary before generating the name. | `generated_index_name_clips_at_a_utf8_boundary` |
| A11 | Medium | `sql/tokens.rs`, `sql/mod.rs` | The minimum signed `bigint` was rejected because the unsigned magnitude was parsed into `i64) before applying the sign. Sequence options could also accept values outside PostgreSQL's bounds. | Check the signed result, type bounds, start and cache. | `sequence_options_accept_the_signed_bigint_boundary`, `sequence_options_reject_invalid_ranges_and_cache`, `sequence_boundary_matrix_matches_postgresql_create_sequence` |
| A12 | Medium | `error.rs` | Lexer failures could include the entire invalid SQL input in a diagnostic. | Keep bounded, UTF-8-safe excerpts and the source name. | `large_invalid_sql_has_a_bounded_utf8_diagnostic` |
| A13 | Medium | CI and integration-test harness | CI omitted branch pushes outside main and manual dispatch. Test subprocesses lacked time and output bounds, the CLI assumed an unused TCP port, and the offline property suite used an implicit seed. | Run CI on all branch pushes and pull requests and allow manual dispatch. Bound captured subprocesses, use an in-process loopback fake, fix the property seed, and keep timings opt-in while running large-schema correctness checks by default. | Full workspace suite and the existing CI quality and scaling jobs |
| A14 | Low | Both READMEs and `docs/` | Usage examples lacked a test tied to the Markdown, and several statements overstated TLS, shadow, or online behavior. | Execute the two CLI usage blocks from the READMEs with checked-in fixtures and a loopback fake. Compare the documented online excerpt with the emitted phases. Update the current implementation guides. | `readme_cli_examples_execute_from_both_languages` |
| A15 | High | `plan.rs` | Line breaks in a source description could terminate a SQL header comment. | Escape carriage returns and line feeds in generated script headers. | `multiline_plan_descriptions_stay_inside_sql_comments` |
| A16 | Medium | `sql/expr.rs`, `introspect.rs`, `source.rs`, `apply_objects.rs` | The A04 change left casts that PostgreSQL adds to `varchar(n)` defaults, numeric generation expressions, and text comparisons in table and domain checks. Equivalent live, shadow, and authored sources could produce spurious migrations. | Use the assignment type for defaults and the referenced column or domain base type for built-in operators. Preserve length-constrained casts and casts that change operator selection. | `postgres_deparsed_casts_match_authored_schema`, `context_does_not_erase_casts_that_change_the_result`, live and shadow parity cases 10, 20, 35 and 52 |

The SQL regressions cite the PostgreSQL command references, lexical rules,
or upstream naming algorithm in their test comments. The two new
table-driven cases use hand-written expected migrations. Existing snapshots
are unchanged.

## SPEC cross-check

| Requirement | Review result |
| --- | --- |
| Single Rust CLI and library, stable Rust, PostgreSQL parser decision | Workspace structure retained. The parser uses sqlparser's PostgreSQL dialect with an extension grammar. `docs/parser.md` records the supported forms and limitations. |
| PostgreSQL 13–18 over tokio-postgres and rustls with catalog queries | `introspect.rs` uses `pg_catalog` and version gates. TLS grammar and shadow selection were corrected in A01–A03. Live behavior requires the matrix. |
| Shared model for live, files and SQL directories, with optional shadow execution | Existing directory-order, model-parity and shadow tests remain. A03–A05 address isolation, lexical fidelity and normalization. |
| Schemas and extensions | Cases 01–05 exercise create, drop and schema moves. Extension versions and owner changes remain outside the model. |
| Enum, composite, domain and range types | Cases 46–55 and 90–91 exercise representation and migrations. A04 fixes expression rewrites that affect defaults and checks. |
| Sequences and identity | Cases 14–17 and 56–58 cover options and ownership. A11 covers the signed boundary. |
| Tables, columns, generated/default expressions, collation and storage | Cases 06–20 and 76 cover the main DDL paths. A04 and A10 cover semantic casts and UTF-8 names. |
| Primary, unique, check, foreign-key and exclusion constraints, index features and concurrent builds | Cases 21–32 and 77–78 cover index and constraint forms. A08 fixes a false safe classification for a subsequent NOT NULL change. |
| Partitions | Cases 72–73 and 94 exercise create, attach and detach. A07 and A09 address data retention and unsupported parent changes. |
| Views, materialized views, functions and procedures, including overloads | Cases 59–67 and 82, 87, 92 and 95 exercise creation, replacement and ordering. A06 fixes dependent views for recognized routine calls. |
| Triggers, policies, RLS, grants and comments | Cases 68–71, 74–75 and 89 exercise the modeled forms. A06 restores view metadata after recreation. |
| Publication membership | Optional in the SPEC. Publication DDL continues to produce an unsupported-statement error. |
| Dependency order, type-change view recreation, opt-in renames | The existing cases include dependency chains, cross-schema references and mutual foreign keys. A06 fixes missing create edges and routine-driven view recreation. Rename behavior continues to require explicit hints. |
| Destructive and locking analysis, online phases, separate transactions | Existing safety and online tests exercise NOT VALID, validation, NOT NULL and concurrent indexes. A08 fixes how lint recognizes an existing proof. |
| SQL, JSON, colored summary, exit code 2 on hazards, diff, inspect and lint CLI | CLI tests cover all three outputs and exit behavior. A14 exercises both README usage blocks, including `apply` dispatch and shadow connection setup. |
| Table-driven cases, convergence, property tests, and parser/live parity | 95 file pairs plus 108 sequence cases with expected DDL derived from the PostgreSQL manual. Fixed-seed properties add generated coverage. Convergence and file/live parity run in the PostgreSQL 13–18 matrix and the TLS entry. |
| Cross-platform CI, formatting, warnings, repository metadata | Quality jobs still run on Ubuntu, Windows and macOS, with a separate MSRV check. A13 adds the required triggers. Release workflow and package versions are unchanged. |

## Suspected but unconfirmed

- Flat, unusually large expressions may hit parser or renderer resource
  limits outside the existing bracket-depth check. The wide-schema,
  deeply nested expression and bounded-diagnostic tests cover their own
  inputs. A general per-source memory limit would need separate validation.
- SQL directory trees with many linked directories may fan out on some
  filesystems. The audit verified regular-directory ordering and did not
  establish a cross-platform reproduction for linked trees.

## Remaining limitations

- PostgreSQL routine resolution depends on argument types and search path.
  Routine references in view text are matched by name, with all overloads
  considered. The planner does not have a complete dependency model for
  arbitrary query forms or for routine references in defaults, constraints,
  and other routine bodies.
- The in-memory parser and keyword-based lint are narrower than PostgreSQL.
  View bodies compare as normalized text, the proof tracker recognizes a
  direct column check, and lint can miss equivalences involving arbitrary
  expressions or complex transaction control. See [parser limits](parser.md)
  and [hazard rules](safety.md).
- PostgreSQL 18 NOT NULL constraint names and owner changes retain the
  previously documented limitations.
- The README tests run both application usage blocks and check the shown
  SQL. Live examples are checked through connection dispatch with a
  loopback fake, including the bad-CA path for `verify-full`. Successful
  live execution, cross-platform results, install commands, and external
  service setup were outside the local offline check.
- An interrupted process can leave its temporary shadow database behind.
  The fresh database name keeps it separate from subsequent loads.

## Verification

Local Windows validation used cached dependencies and included formatting,
workspace build, all-target type check and Clippy with warnings denied.
The workspace suite ran with the PostgreSQL server settings unset.
The two opt-in release timing checks also passed. Successful database
connections, `pg_dump` convergence and PostgreSQL version gates require the
configured CI matrix.

In the CI follow-up, an in-process PostgreSQL 17.5 engine confirmed the
`pg_get_expr` spellings for all four A16 cases. The CLI produced an empty
migration for each comparison against the authored SQL. The offline
regression tests cover those spellings and check that casts affecting
division and length remain in the model.

The audit commit `24a0602` failed all seven PostgreSQL jobs. The live parity
logs reported differences in cases 10, 20, 35 and 52, and the shadow parity
test failed on case 10. [Failed push run](https://github.com/hadagalberto/pgdelta/actions/runs/47673473198).

Commit `0e76fa2` fixed A16. All 12 jobs passed in both the push and
pull-request runs, including PostgreSQL 13–18, PostgreSQL 17 over TLS,
the three OS quality jobs, the MSRV check and release-mode scaling.
[Push run](https://github.com/hadagalberto/pgdelta/actions/runs/47674840132),
[pull-request run](https://github.com/hadagalberto/pgdelta/actions/runs/47674846393).

## References

- [PostgreSQL connection strings](https://www.postgresql.org/docs/18/libpq-connect.html),
  [lexical structure](https://www.postgresql.org/docs/18/sql-syntax-lexical.html),
  [casts](https://www.postgresql.org/docs/18/sql-expressions.html#SQL-SYNTAX-TYPE-CASTS),
  and [integer ranges](https://www.postgresql.org/docs/18/datatype-numeric.html#DATATYPE-INT).
- [CREATE DATABASE](https://www.postgresql.org/docs/13/sql-createdatabase.html),
  [DROP DATABASE](https://www.postgresql.org/docs/13/sql-dropdatabase.html),
  [CREATE FUNCTION](https://www.postgresql.org/docs/18/sql-createfunction.html),
  [dependency tracking](https://www.postgresql.org/docs/18/ddl-depend.html),
  and [ALTER TABLE](https://www.postgresql.org/docs/18/sql-altertable.html).
- [Checkout action releases](https://github.com/actions/checkout/releases) and
  [artifact action releases](https://github.com/actions/upload-artifact/releases).
