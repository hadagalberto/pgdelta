-- pgdelta 0.5.0 migration
-- from: <94_partition_detach/from.sql>
-- to:   <94_partition_detach/to.sql>
--
-- Run the blocks in order. Each BEGIN ... COMMIT block is one transaction;
-- statements outside those blocks must run outside a transaction block.

BEGIN;

ALTER TABLE "public"."parent" DETACH PARTITION "public"."child";

COMMIT;
