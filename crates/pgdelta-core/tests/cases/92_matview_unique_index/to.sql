CREATE TABLE t (a integer, b integer);
CREATE MATERIALIZED VIEW mv_keep AS SELECT a, b FROM t;
CREATE UNIQUE INDEX mv_keep_a ON mv_keep (a);
CREATE INDEX mv_keep_b ON mv_keep ((b + 1));
CREATE MATERIALIZED VIEW mv_redefined AS SELECT a, b FROM t;
CREATE UNIQUE INDEX mv_redefined_a ON mv_redefined (a);
CREATE MATERIALIZED VIEW mv_new AS SELECT b FROM t;
CREATE UNIQUE INDEX mv_new_b ON mv_new (b);
