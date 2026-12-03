-- pgdelta 0.5.0 migration
-- from: <88_text_to_int_using/from.sql>
-- to:   <88_text_to_int_using/to.sql>
--
-- Run the blocks in order. Each BEGIN ... COMMIT block is one transaction;
-- statements outside those blocks must run outside a transaction block.

BEGIN;

ALTER TABLE "public"."t" ALTER COLUMN "a" TYPE integer USING "a"::integer;

COMMIT;
