# Safety rules and citations

`pgdelta` classifies each planned (or linted) statement as **destructive**
or **locking**, and `--online` rewrites the locking cases that can be made
safe without changing the final catalog. The rules below were taken from the
official PostgreSQL documentation, fetched 2026-11-20 (PostgreSQL 19 docs,
the current version; the same statements apply on the supported 13–18 range
unless noted).

## Sources

| Rule | Official source |
| ---- | --------------- |
| Lock levels: `ALTER TABLE` takes `ACCESS EXCLUSIVE` unless noted; `ADD FOREIGN KEY` takes `SHARE ROW EXCLUSIVE`; `VALIDATE CONSTRAINT` takes `SHARE UPDATE EXCLUSIVE` | <https://www.postgresql.org/docs/current/sql-altertable.html> |
| `ALTER COLUMN ... TYPE` normally rewrites the table and its indexes; rewriting forms are not MVCC-safe and can need double disk space | <https://www.postgresql.org/docs/current/sql-altertable.html> (Notes) |
| `ADD CONSTRAINT` scans the table unless `NOT VALID`; `NOT VALID` skips the scan and `VALIDATE CONSTRAINT` checks existing rows without blocking updates | <https://www.postgresql.org/docs/current/sql-altertable.html> (Notes) |
| `SET NOT NULL` scans the table unless a valid `CHECK` proves no NULL exists | <https://www.postgresql.org/docs/current/sql-altertable.html> (`SET/DROP NOT NULL`) |
| A not-null constraint is functionally equivalent to `CHECK (column IS NOT NULL)` | <https://www.postgresql.org/docs/current/ddl-constraints.html> (Not-Null Constraints) |
| A standard `CREATE INDEX` locks out writes; `CONCURRENTLY` does not, but cannot run in a transaction block; concurrent builds on partitioned tables are unsupported | <https://www.postgresql.org/docs/current/sql-createindex.html> (Building Indexes Concurrently) |
| `ADD COLUMN ... NOT NULL` without a default fails when the table has rows; since PostgreSQL 11 only a non-volatile default avoids a table rewrite | <https://www.postgresql.org/docs/current/sql-altertable.html> (`ADD COLUMN`, Notes) |
| Locks taken by a statement are held until the transaction ends | <https://www.postgresql.org/docs/current/explicit-locking.html> |
| `lock_timeout` / `statement_timeout`; `SET LOCAL` lasts until the end of the transaction | <https://www.postgresql.org/docs/current/runtime-config-client.html>, <https://www.postgresql.org/docs/current/sql-set.html> |
| A new enum value cannot be used until the transaction that added it has committed | <https://www.postgresql.org/docs/current/sql-altertype.html> (Notes) |
| `ALTER TABLE ... RENAME TO` / `RENAME [COLUMN] ... TO` do not affect stored data; `ALTER INDEX ... RENAME TO`, `ALTER TYPE ... RENAME TO`, `ALTER VIEW ... RENAME TO`, `ALTER SEQUENCE ... RENAME TO` follow their respective command pages | <https://www.postgresql.org/docs/current/sql-altertable.html>, <https://www.postgresql.org/docs/current/sql-alterindex.html>, <https://www.postgresql.org/docs/current/sql-altertype.html>, <https://www.postgresql.org/docs/current/sql-alterview.html> |

## Hazard codes

| Code | Category | Trigger |
| ---- | -------- | ------- |
| `drop-table`, `drop-schema`, `drop-column`, `drop-constraint` | destructive | The statement removes data or an integrity guarantee. |
| `drop-routine` | destructive | `DROP FUNCTION`/`DROP PROCEDURE`: dependents block it and callers fail until it is created again. |
| `type-narrowing` | destructive | The target type cannot represent all source values (builtin ranks only; custom types are not guessed). |
| `type-cast-may-fail` | destructive | `ALTER COLUMN ... TYPE ... USING` where no assignment cast exists (e.g. `text` to `integer`): rows that cannot be cast make the statement fail. |
| `enum-value-removal` | destructive | An enum loses or reorders values, so dependent columns are converted through text and removed values are rejected. |
| `add-not-null-without-default` | destructive | `ADD COLUMN ... NOT NULL` with no `DEFAULT` (and not generated): fails on a table with rows. |
| `type-rewrite` | locking | `ALTER COLUMN ... TYPE` (normally rewrites the table). |
| `volatile-default-rewrite` | locking | `ADD COLUMN` with a volatile default (`random()`, `clock_timestamp()`, `gen_random_uuid()`, ...) rewrites the table; `now()` is stable and safe. |
| `constraint-scan` | locking | `ADD CHECK`/`FOREIGN KEY`/`PRIMARY KEY`/`UNIQUE`/`EXCLUDE` without `NOT VALID`. |
| `not-null-scan` | locking | `SET NOT NULL` without a previously validated `CHECK (col IS NOT NULL)` in the same script. |
| `non-concurrent-index` | locking | Standard `CREATE INDEX` (locks writers during the build). |
| `concurrent-index-in-transaction` | locking | `CREATE INDEX CONCURRENTLY` inside an explicit transaction block (invalid SQL on PostgreSQL). |
| `validate-in-same-transaction` | locking | `VALIDATE CONSTRAINT c` in the same transaction block as the `ADD CONSTRAINT c ... NOT VALID` (lint): the scan runs while the strong lock is still held. |

The human summary prints one line per hazard, then the statement:

```text
  [!] statement 1 [destructive] drop-table: DROP TABLE removes every row in the table; ...
      DROP TABLE "public"."users";
  [~] statement 4 [locking] not-null-scan: SET NOT NULL scans the whole table ...
```

`--json` carries the same data in each statement's `hazards` array.

## Online rewrites

Locks are held until the transaction ends, so a rewrite only helps when the
weak-lock step runs in a later transaction than the strong-lock step.
`--online` therefore builds the plan as **phases**, each its own
`BEGIN ... COMMIT` block, run in order:

1. Everything else, plus `ADD CONSTRAINT ... CHECK/FOREIGN KEY ... NOT
   VALID` (no scan) and, for `SET NOT NULL`, a helper `ADD CONSTRAINT
   <unique name> CHECK (col IS NOT NULL) NOT VALID`.
2. One transaction per `ALTER TABLE ... VALIDATE CONSTRAINT`, which takes
   only `SHARE UPDATE EXCLUSIVE` and does not block reads or writes.
3. `SET NOT NULL` (which skips its scan because a valid check proves it)
   and `DROP CONSTRAINT <helper>`, so the migrated catalog converges exactly
   to the target (the helper is build scaffolding, not schema state).
4. The non-transactional section: `CREATE INDEX` becomes `CREATE INDEX
   CONCURRENTLY`. Exempt, and kept in their transaction: indexes on
   partitioned tables (concurrent builds are unsupported there, so the
   standard build is still reported as a hazard) and indexes on a
   materialized view created by the same plan, where the index can be built
   before the new view becomes visible to other sessions.

Every transactional block starts with `SET LOCAL lock_timeout = '5s'` (or
the `--lock-timeout` value), and the non-transactional section with a
session-level `SET lock_timeout`, so a migration waiting behind a long
query fails fast instead of queueing every other session behind its lock
request. `--statement-timeout` adds `statement_timeout` the same way. Both
flags also work without `--online`.

Independently of `--online`, `ALTER TYPE ... ADD VALUE` always runs in its
own first transaction, because a new enum value is unusable until the
transaction that added it commits.

`--online` never rewrites destructive steps. Even with rewriting, the final
human summary reports the hazards that remain so a reviewer can decide.

## Linting handwritten migrations

`pgdelta lint migration.sql` splits the script into statements with the same
tokenizer used for SQL sources and applies the exact same analyser. It is
keyword-based and deliberately conservative: it does not execute or fully
parse DDL, so it can inspect migrations pgdelta cannot model. String literals
and comments are ignored. For `SET NOT NULL`, lint recognises a direct
`CHECK (column IS NOT NULL)` on the same table. The check has to be valid
and still present when the column changes. Type narrowing cannot be inferred from a single
statement's text and is therefore only reported on generated plans, where
the source and target models are both available.

Machine-readable output: `pgdelta lint --json migration.sql` emits
`summary.statements`, `summary.hazards`, per-category counts, and a
`hazards` array on each statement.
