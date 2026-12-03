-- pgdelta 0.5.0 migration
-- from: <89_grant_public/from.sql>
-- to:   <89_grant_public/to.sql>
--
-- Run the blocks in order. Each BEGIN ... COMMIT block is one transaction;
-- statements outside those blocks must run outside a transaction block.

BEGIN;

REVOKE INSERT ON TABLE "public"."t" FROM PUBLIC;

GRANT SELECT ON TABLE "public"."t" TO PUBLIC;

COMMIT;
