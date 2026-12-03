-- pgdelta 0.5.0 migration
-- from: <86_comment_non_public_schema/from.sql>
-- to:   <86_comment_non_public_schema/to.sql>
--
-- Run the blocks in order. Each BEGIN ... COMMIT block is one transaction;
-- statements outside those blocks must run outside a transaction block.

BEGIN;

COMMENT ON COLUMN "app"."t"."email" IS 'login';

COMMIT;
