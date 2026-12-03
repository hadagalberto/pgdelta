//! Executes a plan against a live database (`pgdelta apply`, improvement
//! item 10c).
//!
//! The plan runs block by block, in order, exactly as `render_sql` prints
//! it: a transactional section is one `BEGIN ... COMMIT` (its timeouts set
//! with `SET LOCAL`), and each statement of a non-transactional section
//! runs on its own after a session-level `SET` of the timeouts (`CREATE
//! INDEX CONCURRENTLY` "cannot be executed inside a transaction block",
//! CREATE INDEX docs).
//!
//! Execution stops at the first error. The failing block is rolled back;
//! blocks committed before it stay applied, which is the point of a phased
//! plan: re-running `pgdelta apply` plans only what is still missing.

use std::time::{Duration, Instant};

use tokio_postgres::Client;

use crate::error::{Error, Result};
use crate::plan::Plan;

/// One statement that ran successfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executed {
    /// The statement SQL.
    pub sql: String,
    /// Wall-clock time the server took, including the round trip.
    pub elapsed: Duration,
}

/// Runs every statement of `plan` on `client`, calling `progress` after
/// each one. Returns the executed statements.
///
/// # Errors
///
/// Returns [`Error::Database`] for the first statement that fails, naming
/// the statement; the transaction block it belongs to is rolled back.
pub async fn execute_plan(
    client: &Client,
    plan: &Plan,
    mut progress: impl FnMut(&Executed),
) -> Result<Vec<Executed>> {
    let mut done = Vec::new();
    for (number, section) in plan.sections.iter().enumerate() {
        let block = number + 1;
        if section.transactional {
            run(client, "BEGIN", block).await?;
            let mut executed_here = Vec::new();
            let mut outcome = Ok(());
            for setting in plan.timeouts.statements(true) {
                outcome = outcome.and(run(client, &setting, block).await);
            }
            for statement in &section.statements {
                if outcome.is_err() {
                    break;
                }
                let started = Instant::now();
                outcome = run(client, &statement.sql, block).await;
                if outcome.is_ok() {
                    executed_here.push(Executed {
                        sql: statement.sql.clone(),
                        elapsed: started.elapsed(),
                    });
                }
            }
            if let Err(error) = outcome {
                // The block is aborted already; ROLLBACK only ends it.
                let _ = client.batch_execute("ROLLBACK").await;
                return Err(error);
            }
            run(client, "COMMIT", block).await?;
            // Reported once committed: a rolled-back statement is not applied.
            for executed in executed_here {
                progress(&executed);
                done.push(executed);
            }
        } else {
            for setting in plan.timeouts.statements(false) {
                run(client, &setting, block).await?;
            }
            for statement in &section.statements {
                let started = Instant::now();
                run(client, &statement.sql, block).await?;
                let executed = Executed {
                    sql: statement.sql.clone(),
                    elapsed: started.elapsed(),
                };
                progress(&executed);
                done.push(executed);
            }
        }
    }
    Ok(done)
}

async fn run(client: &Client, sql: &str, block: usize) -> Result<()> {
    client
        .batch_execute(sql)
        .await
        .map_err(|inner| Error::Database {
            context: format!("applying block {block}: {}", first_line(sql)),
            inner,
        })
}

/// The first non-comment line of a statement, for error messages.
fn first_line(sql: &str) -> &str {
    sql.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("--"))
        .unwrap_or(sql)
}

/// Connects to `url`, runs [`execute_plan`] and closes the connection.
/// Must not be called from inside a Tokio runtime.
///
/// # Errors
///
/// See [`crate::connect`] and [`execute_plan`].
pub fn execute_plan_blocking(
    url: &str,
    plan: &Plan,
    progress: impl FnMut(&Executed),
) -> Result<Vec<Executed>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|inner| Error::Internal {
            message: format!("building the apply runtime: {inner}"),
        })?;
    runtime.block_on(async {
        let (client, driver) = crate::introspect::connect(url).await?;
        let result = execute_plan(&client, plan, progress).await;
        drop(client);
        driver.abort();
        result
    })
}

#[cfg(test)]
mod tests {
    use super::first_line;

    #[test]
    fn first_line_skips_comments() {
        assert_eq!(
            first_line("-- Backfill t.a first.\nALTER TABLE t VALIDATE CONSTRAINT c;"),
            "ALTER TABLE t VALIDATE CONSTRAINT c;"
        );
        assert_eq!(first_line("DROP TABLE t;"), "DROP TABLE t;");
    }
}
