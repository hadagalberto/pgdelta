-- pgdelta 0.5.0 migration
-- from: <87_function_return_type/from.sql>
-- to:   <87_function_return_type/to.sql>
--
-- Run the blocks in order. Each BEGIN ... COMMIT block is one transaction;
-- statements outside those blocks must run outside a transaction block.

BEGIN;

DROP FUNCTION "public"."f"(integer);

CREATE OR REPLACE FUNCTION "public"."f" ("a" integer) RETURNS bigint LANGUAGE "sql" IMMUTABLE AS $$ SELECT a::bigint $$;

COMMIT;
