-- pgdelta 0.5.0 migration
-- from: <92_matview_unique_index/from.sql>
-- to:   <92_matview_unique_index/to.sql>
--
-- Run the blocks in order. Each BEGIN ... COMMIT block is one transaction;
-- statements outside those blocks must run outside a transaction block.

BEGIN;

DROP MATERIALIZED VIEW "public"."mv_gone";

DROP MATERIALIZED VIEW "public"."mv_redefined";

DROP INDEX "public"."mv_keep_b";

CREATE MATERIALIZED VIEW "public"."mv_new" AS SELECT b FROM t;

CREATE MATERIALIZED VIEW "public"."mv_redefined" AS SELECT a, b FROM t;

CREATE INDEX "mv_keep_b" ON "public"."mv_keep" (("b" + 1));

CREATE UNIQUE INDEX "mv_new_b" ON "public"."mv_new" ("b");

CREATE UNIQUE INDEX "mv_redefined_a" ON "public"."mv_redefined" ("a");

COMMIT;
