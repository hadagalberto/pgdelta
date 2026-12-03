-- pgdelta 0.5.0 migration
-- from: <93_rename_table_renames_pkey/from.sql>
-- to:   <93_rename_table_renames_pkey/to.sql>
--
-- Run the blocks in order. Each BEGIN ... COMMIT block is one transaction;
-- statements outside those blocks must run outside a transaction block.

BEGIN;

ALTER TABLE "public"."users" RENAME TO "people";

ALTER TABLE "public"."people" RENAME CONSTRAINT "users_email_key" TO "people_email_key";

ALTER TABLE "public"."people" RENAME CONSTRAINT "users_pkey" TO "people_pkey";

ALTER INDEX "public"."users_email_idx" RENAME TO "people_email_idx";

COMMIT;
