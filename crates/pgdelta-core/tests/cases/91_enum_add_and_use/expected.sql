-- pgdelta 0.5.0 migration
-- from: <91_enum_add_and_use/from.sql>
-- to:   <91_enum_add_and_use/to.sql>
--
-- Run the blocks in order. Each BEGIN ... COMMIT block is one transaction;
-- statements outside those blocks must run outside a transaction block.

BEGIN;

ALTER TYPE "public"."m" ADD VALUE 'c';

COMMIT;

BEGIN;

ALTER TABLE "public"."t" ALTER COLUMN "x" SET DEFAULT 'c';

COMMIT;
