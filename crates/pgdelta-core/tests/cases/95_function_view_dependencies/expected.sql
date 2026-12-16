-- pgdelta 0.5.0 migration
-- from: <95_function_view_dependencies/from.sql>
-- to:   <95_function_view_dependencies/to.sql>
--
-- Run the blocks in order. Each BEGIN ... COMMIT block is one transaction;
-- statements outside those blocks must run outside a transaction block.

BEGIN;

DROP VIEW "public"."a";

DROP VIEW "public"."v";

DROP FUNCTION "public"."f"();

CREATE OR REPLACE FUNCTION "public"."f" () RETURNS bigint LANGUAGE "sql" AS $$ SELECT 1::bigint $$;

CREATE VIEW "public"."v" AS SELECT f() AS n;

CREATE VIEW "public"."a" AS SELECT v.n FROM v;

COMMENT ON VIEW "public"."v" IS 'synthetic';

COMMIT;
