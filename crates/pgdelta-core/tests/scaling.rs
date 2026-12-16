//! Ingestion and planning scale close to linearly (improvement item 9).
//!
//! The generator mirrors the one in the improvement plan: N tables of 12
//! columns, one index each, a foreign key to the previous table, and a view
//! on every fifth table. The default run checks behavior. CI also sets
//! `PGDELTA_TEST_TIMINGS=1` in an optimised build to check timings.
//!
//! Bounds: a linear ingester gives `t(4000) / t(1000)` close to 4 and a
//! quadratic one close to 16; the plan accepts anything under 6. The diff
//! of two 3000-table schemas must finish in under 3 s.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use pgdelta_core::{catalog_from_sql, plan};

fn check_timings() -> bool {
    let enabled = std::env::var("PGDELTA_TEST_TIMINGS").as_deref() == Ok("1");
    assert!(
        !enabled || !cfg!(debug_assertions),
        "PGDELTA_TEST_TIMINGS=1 requires --release"
    );
    enabled
}

fn schema_sql(tables: usize, last_column_type: &str) -> String {
    let mut sql = String::new();
    for i in 0..tables {
        write!(sql, "CREATE TABLE t{i} (id integer PRIMARY KEY").unwrap();
        for c in 1..10 {
            write!(sql, ", c{c} text").unwrap();
        }
        write!(sql, ", c10 {last_column_type}, prev_id integer").unwrap();
        if i > 0 {
            write!(sql, " REFERENCES t{}(id)", i - 1).unwrap();
        }
        writeln!(sql, ");").unwrap();
        writeln!(sql, "CREATE INDEX t{i}_c1 ON t{i} (c1);").unwrap();
        if i % 5 == 0 {
            writeln!(sql, "CREATE VIEW v{i} AS SELECT id, c1 FROM t{i};").unwrap();
        }
    }
    sql
}

/// The best of three runs, to keep a noisy CI runner from failing the
/// ratio on one slow sample.
fn best_of_three(mut run: impl FnMut()) -> Duration {
    (0..3)
        .map(|_| {
            let start = Instant::now();
            run();
            start.elapsed()
        })
        .min()
        .unwrap()
}

#[test]
fn ingestion_is_near_linear() {
    let small = schema_sql(1000, "text");
    let large = schema_sql(4000, "text");
    if !check_timings() {
        assert_eq!(
            catalog_from_sql(&small, "small.sql").unwrap().tables.len(),
            1000
        );
        assert_eq!(
            catalog_from_sql(&large, "large.sql").unwrap().tables.len(),
            4000
        );
        return;
    }
    let t_small = best_of_three(|| {
        let catalog = catalog_from_sql(&small, "small.sql").unwrap();
        assert_eq!(catalog.tables.len(), 1000);
    });
    let t_large = best_of_three(|| {
        let catalog = catalog_from_sql(&large, "large.sql").unwrap();
        assert_eq!(catalog.tables.len(), 4000);
    });
    let ratio = t_large.as_secs_f64() / t_small.as_secs_f64();
    eprintln!("ingestion: 1000 tables {t_small:?}, 4000 tables {t_large:?}, ratio {ratio:.2}");
    assert!(ratio < 6.0, "ingestion is superlinear: ratio {ratio:.2}");
}

#[test]
fn diff_of_3000_tables_is_fast() {
    // Every table changes one column type, so the plan has work for each
    // table, and every fifth table has a view to drop and recreate.
    let from_sql = schema_sql(3000, "text");
    let to_sql = schema_sql(3000, "varchar(20)");
    let start = Instant::now();
    let from = catalog_from_sql(&from_sql, "from.sql").unwrap();
    let to = catalog_from_sql(&to_sql, "to.sql").unwrap();
    let loaded = start.elapsed();
    let planned = plan(&from, &to, "from.sql", "to.sql").unwrap();
    let total = start.elapsed();
    eprintln!(
        "diff 3000 tables: load {loaded:?}, plan {:?}, total {total:?}",
        total.saturating_sub(loaded)
    );
    assert_eq!(planned.summary().alters, 3000);
    if check_timings() {
        assert!(total < Duration::from_secs(3), "diff took {total:?}");
    }
}
