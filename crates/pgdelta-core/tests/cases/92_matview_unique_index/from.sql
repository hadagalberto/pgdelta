CREATE TABLE t (a integer, b integer);
CREATE MATERIALIZED VIEW mv_keep AS SELECT a, b FROM t;
CREATE UNIQUE INDEX mv_keep_a ON mv_keep (a);
CREATE INDEX mv_keep_b ON mv_keep (b);
CREATE MATERIALIZED VIEW mv_gone AS SELECT a FROM t;
CREATE UNIQUE INDEX mv_gone_a ON mv_gone (a);
CREATE MATERIALIZED VIEW mv_redefined AS SELECT a FROM t;
CREATE UNIQUE INDEX mv_redefined_a ON mv_redefined (a);
