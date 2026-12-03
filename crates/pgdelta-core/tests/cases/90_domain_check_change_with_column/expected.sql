-- pgdelta 0.5.0 migration
-- from: <90_domain_check_change_with_column/from.sql>
-- to:   <90_domain_check_change_with_column/to.sql>
--
-- Run the blocks in order. Each BEGIN ... COMMIT block is one transaction;
-- statements outside those blocks must run outside a transaction block.

BEGIN;

ALTER DOMAIN "public"."d" DROP CONSTRAINT "d_check";

ALTER DOMAIN "public"."d" ADD CONSTRAINT "d_check" CHECK ("value" > 1) NOT VALID;

ALTER DOMAIN "public"."d" VALIDATE CONSTRAINT "d_check";

COMMIT;
