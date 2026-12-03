//! pgdelta: diff two PostgreSQL schemas and generate a safe, ordered
//! migration script.
//!
//! `diff` (SQL/JSON output) and `inspect` support SQL files, SQL directories
//! and live `postgres://` sources. `--shadow postgres://...` applies a SQL
//! source to a throwaway database and introspects it, which is the most
//! accurate source mode because PostgreSQL itself validates and normalises
//! the DDL. `--online` rewrites risky steps into safe sequences, `--rename`
//! supplies opt-in rename hints, and `lint` analyses a handwritten migration
//! with the same safety rules (see `docs/parser.md` and the SPEC).

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand, ValueEnum};
use pgdelta_core::{
    ColorChoice, HazardLine, PlanOptions, SourceSpec, StatementInput, analyze_statements,
    load_catalog_with_shadow, parse_rename_hint, plan_with_options, render_hazard_report,
    render_lint_json, source::display_source,
};

/// Exit code used when an operational error occurred.
const EXIT_ERROR: u8 = 1;
/// Exit code used when hazards exist and `--fail-on-hazard` was requested.
const EXIT_HAZARD: u8 = 2;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match &cli.command {
        Commands::Diff(diff) => run_diff(diff),
        Commands::Inspect(inspect) => run_inspect(inspect),
        Commands::Apply(apply) => run_apply(apply),
        Commands::Lint(lint) => run_lint(lint),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            report(&format!("pgdelta: {error:#}\n"));
            ExitCode::from(EXIT_ERROR)
        }
    }
}

/// Writes human-readable text to stderr. Errors are ignored: the summary
/// is informational, and a closed stderr (`2>&1 | head -2`) must not abort
/// the run or lose the migration script (item 11). `eprint!` would panic.
fn report(text: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = stderr
        .write_all(text.as_bytes())
        .and_then(|()| stderr.flush());
}

/// Writes to stdout. A reader that stops early (`| head`) closes the pipe;
/// that is not an error of the run, so `BrokenPipe` is treated as success.
fn write_stdout(bytes: &[u8], what: &str) -> Result<(), anyhow::Error> {
    let mut handle = std::io::stdout().lock();
    match handle.write_all(bytes).and_then(|()| handle.flush()) {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => {
            Err(error).with_context(|| format!("writing {what} to stdout"))
        }
        _ => Ok(()),
    }
}

/// Colour mode accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ColorArg {
    /// Colour when stderr is a terminal.
    Auto,
    /// Always emit ANSI colour.
    Always,
    /// Never emit ANSI colour.
    Never,
}

impl From<ColorArg> for ColorChoice {
    fn from(value: ColorArg) -> Self {
        match value {
            ColorArg::Auto => ColorChoice::Auto,
            ColorArg::Always => ColorChoice::Always,
            ColorArg::Never => ColorChoice::Never,
        }
    }
}

/// The pgdelta command line.
#[derive(Parser)]
#[command(
    name = "pgdelta",
    version,
    about = "Diff two PostgreSQL schemas and generate a safe, ordered migration script",
    long_about = "pgdelta diffs two PostgreSQL schemas — SQL files, directories of \
                  .sql files or live postgres:// databases — and generates a \
                  dependency-ordered migration script with clearly separated \
                  transactional and non-transactional sections."
)]
struct Cli {
    /// The subcommand to run.
    #[command(subcommand)]
    command: Commands,
}

/// Subcommands.
#[derive(Subcommand)]
enum Commands {
    /// Generate the migration script (or JSON plan) from one schema to
    /// another.
    Diff(DiffArgs),
    /// Dump the normalised catalog model of a single source as JSON.
    Inspect(InspectArgs),
    /// Analyse a handwritten migration for destructive and locking hazards.
    Lint(LintArgs),
    /// Plan the migration from the live `--from` database to `--to` and
    /// execute it there, block by block, stopping at the first error.
    Apply(ApplyArgs),
}

/// Arguments of `pgdelta diff`.
#[derive(clap::Args)]
struct DiffArgs {
    #[command(flatten)]
    plan: PlanArgs,
    /// Write the script to this file instead of stdout.
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
    /// Print the plan as JSON (sections, statements, summary) instead of
    /// SQL.
    #[arg(long)]
    json: bool,
    /// Exit with code 2 instead of 0 when the plan contains hazards.
    #[arg(long)]
    fail_on_hazard: bool,
}

/// Arguments of `pgdelta apply`.
#[derive(clap::Args)]
struct ApplyArgs {
    #[command(flatten)]
    plan: PlanArgs,
    /// Execute even when the plan has destructive or locking hazards.
    /// Without it, a plan with hazards is printed and nothing runs.
    #[arg(long)]
    allow_hazards: bool,
}

/// Planning arguments shared by `diff` and `apply`.
#[derive(clap::Args)]
struct PlanArgs {
    /// Source the migration starts from: a `.sql` file, a directory of
    /// `.sql` files, or a connection (`postgres://` URL or libpq
    /// `host=... dbname=...` string; `apply`: the database to migrate). Read from `PGDELTA_FROM` when omitted, which keeps a URL
    /// with a password out of `ps` output.
    #[arg(long, env = "PGDELTA_FROM", hide_env_values = true)]
    from: String,
    /// Source the migration converges to: same forms as `--from`. Read
    /// from `PGDELTA_TO` when omitted.
    #[arg(long, env = "PGDELTA_TO", hide_env_values = true)]
    to: String,
    /// Apply SQL sources to a fresh database on this server and introspect
    /// the result instead of parsing them in-process.
    #[arg(long, value_name = "URL")]
    shadow: Option<String>,
    /// Rewrite risky steps into online-safe phases: constraints are added
    /// NOT VALID and committed, each VALIDATE runs in its own transaction,
    /// SET NOT NULL follows a validated check, and CREATE INDEX runs
    /// CONCURRENTLY outside a transaction. Implies `--lock-timeout 5s`.
    #[arg(long)]
    online: bool,
    /// `lock_timeout` set at the start of every block (`SET LOCAL` in a
    /// transaction), e.g. `5s` or `500ms`. Default with `--online`: 5s.
    #[arg(long, value_name = "DURATION", value_parser = pgdelta_core::plan::parse_timeout)]
    lock_timeout: Option<String>,
    /// `statement_timeout` set at the start of every block, e.g. `15min`.
    #[arg(long, value_name = "DURATION", value_parser = pgdelta_core::plan::parse_timeout)]
    statement_timeout: Option<String>,
    /// Opt-in rename hint, e.g. `--rename table.old=new` or
    /// `--rename column.users.email=contact`. May be repeated.
    #[arg(long = "rename", value_name = "HINT")]
    renames: Vec<String>,
    /// Colour in the human summary on stderr.
    #[arg(long, value_enum, default_value = "auto")]
    color: ColorArg,
    #[command(flatten)]
    filter: SchemaFilter,
}

/// `--schema` / `--exclude-schema`, shared by `diff` and `inspect`.
#[derive(clap::Args)]
struct SchemaFilter {
    /// Only consider objects in this schema. May be repeated; without it
    /// every schema is considered.
    #[arg(long = "schema", value_name = "NAME")]
    schemas: Vec<String>,
    /// Leave out objects in this schema. May be repeated; wins over
    /// `--schema`.
    #[arg(long = "exclude-schema", value_name = "NAME")]
    exclude_schemas: Vec<String>,
}

impl SchemaFilter {
    fn apply(&self, catalog: &pgdelta_core::Catalog) -> pgdelta_core::Catalog {
        catalog.filter_schemas(&self.schemas, &self.exclude_schemas)
    }
}

/// Arguments of `pgdelta inspect`.
#[derive(clap::Args)]
struct InspectArgs {
    /// The source to inspect: a `.sql` file, a directory of `.sql`
    /// files, or a connection (`postgres://` URL or libpq
    /// `host=... dbname=...` string).
    source: String,
    /// Apply a SQL source to a fresh database on this server and introspect
    /// the result instead of parsing it in-process.
    #[arg(long, value_name = "URL")]
    shadow: Option<String>,
    #[command(flatten)]
    filter: SchemaFilter,
}

/// Arguments of `pgdelta lint`.
#[derive(clap::Args)]
struct LintArgs {
    /// Handwritten migration script to analyse.
    file: PathBuf,
    /// Print the analysis as JSON instead of a human summary.
    #[arg(long)]
    json: bool,
    /// Exit with code 2 instead of 0 when the script contains hazards.
    #[arg(long)]
    fail_on_hazard: bool,
    /// Colour in the human summary on stderr.
    #[arg(long, value_enum, default_value = "auto")]
    color: ColorArg,
}

/// Loads both sources and plans the migration (shared by `diff` and
/// `apply`). Returns the plan and the parsed `--from` source.
fn build_plan(args: &PlanArgs) -> Result<(pgdelta_core::Plan, SourceSpec), anyhow::Error> {
    let from_spec = SourceSpec::parse(&args.from)
        .with_context(|| format!("parsing --from {}", display_source(&args.from)))?;
    let to_spec = SourceSpec::parse(&args.to)
        .with_context(|| format!("parsing --to {}", display_source(&args.to)))?;

    let renames = args
        .renames
        .iter()
        .map(|hint| parse_rename_hint(hint))
        .collect::<pgdelta_core::Result<Vec<_>>>()
        .context("parsing --rename hints")?;
    let options = PlanOptions {
        online: args.online,
        renames,
        lock_timeout: args.lock_timeout.clone(),
        statement_timeout: args.statement_timeout.clone(),
    };

    let from = load_catalog_with_shadow(&from_spec, args.shadow.as_deref())
        .with_context(|| format!("loading --from ({})", from_spec.describe()))?;
    let to = load_catalog_with_shadow(&to_spec, args.shadow.as_deref())
        .with_context(|| format!("loading --to ({})", to_spec.describe()))?;
    let (from, to) = (args.filter.apply(&from), args.filter.apply(&to));

    let planned = plan_with_options(
        &from,
        &to,
        &from_spec.describe(),
        &to_spec.describe(),
        &options,
    )
    .context("planning the migration")?;
    Ok((planned, from_spec))
}

/// Prints the statement counts and the hazard report to stderr.
fn report_plan(planned: &pgdelta_core::Plan, color: ColorArg) {
    let summary = planned.summary();
    report(&format!(
        "{} statement(s): {} create, {} alter, {} drop\n",
        summary.total, summary.creates, summary.alters, summary.drops
    ));
    report(&render_hazard_report(
        &pgdelta_core::plan_hazard_lines(planned),
        color.into(),
    ));
}

fn run_diff(args: &DiffArgs) -> Result<ExitCode, anyhow::Error> {
    let (planned, _) = build_plan(&args.plan)?;

    // The script is written before the human summary, so a closed stderr
    // can never cost the user the output file (item 11).
    if !planned.is_empty() {
        if args.json {
            let json =
                pgdelta_core::plan::render_json(&planned).context("rendering the JSON plan")?;
            write_output(args, serde_json::to_string_pretty(&json)?.as_bytes())?;
        } else {
            let sql = pgdelta_core::plan::render_sql(&planned);
            write_output(args, sql.as_bytes())?;
        }
    }

    report_plan(&planned, args.plan.color);
    let summary = planned.summary();
    if planned.is_empty() {
        report("no changes: the schemas already converge\n");
        return Ok(ExitCode::SUCCESS);
    }

    if args.fail_on_hazard && summary.hazards > 0 {
        return Ok(ExitCode::from(EXIT_HAZARD));
    }
    Ok(ExitCode::SUCCESS)
}

fn write_output(args: &DiffArgs, bytes: &[u8]) -> Result<(), anyhow::Error> {
    if let Some(path) = &args.output {
        std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))?;
    } else {
        write_stdout(bytes, "the migration script")?;
    }
    Ok(())
}

fn run_apply(args: &ApplyArgs) -> Result<ExitCode, anyhow::Error> {
    // Refuse before connecting anywhere: `apply` migrates the `--from`
    // database, so it must be a live one.
    let Ok(SourceSpec::Postgres(url)) = SourceSpec::parse(&args.plan.from) else {
        anyhow::bail!(
            "apply migrates the --from database: --from must be a postgres:// URL or a libpq \
             keyword=value connection string, got {}",
            display_source(&args.plan.from)
        );
    };
    let (planned, _) = build_plan(&args.plan)?;
    report_plan(&planned, args.plan.color);
    if planned.is_empty() {
        report("no changes: the schemas already converge\n");
        return Ok(ExitCode::SUCCESS);
    }
    let hazards = planned.summary().hazards;
    if hazards > 0 && !args.allow_hazards {
        report(&format!(
            "refusing to apply a plan with {hazards} hazard(s); review them (pgdelta diff) and \
             pass --allow-hazards to run it anyway\n"
        ));
        return Ok(ExitCode::from(EXIT_HAZARD));
    }
    let started = std::time::Instant::now();
    let executed = pgdelta_core::execute_plan_blocking(&url, &planned, |done| {
        let first = done
            .sql
            .lines()
            .find(|line| !line.trim_start().starts_with("--"))
            .unwrap_or_default();
        report(&format!(
            "  ok {:>8.1} ms  {first}\n",
            done.elapsed.as_secs_f64() * 1000.0
        ));
    })
    .context("applying the plan (blocks committed before the failure stay applied)")?;
    report(&format!(
        "applied {} statement(s) in {:.1} s\n",
        executed.len(),
        started.elapsed().as_secs_f64()
    ));
    Ok(ExitCode::SUCCESS)
}

fn run_inspect(args: &InspectArgs) -> Result<ExitCode, anyhow::Error> {
    let spec = SourceSpec::parse(&args.source)
        .with_context(|| format!("parsing source {}", display_source(&args.source)))?;
    let catalog = load_catalog_with_shadow(&spec, args.shadow.as_deref())
        .with_context(|| format!("loading source ({})", spec.describe()))?;
    let json = args.filter.apply(&catalog).to_json();
    write_stdout(
        format!("{}\n", serde_json::to_string_pretty(&json)?).as_bytes(),
        "the catalog",
    )?;
    Ok(ExitCode::SUCCESS)
}

fn run_lint(args: &LintArgs) -> Result<ExitCode, anyhow::Error> {
    let text = std::fs::read_to_string(&args.file)
        .with_context(|| format!("reading {}", args.file.display()))?;
    let statements = pgdelta_core::split_sql_statements(&text)
        .with_context(|| format!("tokenizing {}", args.file.display()))?;
    let inputs: Vec<StatementInput<'_>> =
        statements.iter().map(|s| StatementInput::sql(s)).collect();
    let hazards = analyze_statements(&inputs);

    if args.json {
        let json = render_lint_json(&args.file.display().to_string(), &statements, &hazards)
            .context("rendering the lint JSON")?;
        write_stdout(
            format!("{}\n", serde_json::to_string_pretty(&json)?).as_bytes(),
            "the lint report",
        )?;
    } else {
        let lines: Vec<HazardLine> = statements
            .iter()
            .zip(&hazards)
            .enumerate()
            .filter(|(_, (_, statement_hazards))| !statement_hazards.is_empty())
            .map(|(index, (sql, statement_hazards))| {
                HazardLine::new(
                    format!("statement {}", index + 1),
                    sql.clone(),
                    statement_hazards.clone(),
                )
            })
            .collect();
        report(&render_hazard_report(&lines, args.color.into()));
        report(&format!(
            "{} statement(s) analysed in {}\n",
            statements.len(),
            args.file.display()
        ));
    }

    let total: usize = hazards.iter().map(Vec::len).sum();
    if args.fail_on_hazard && total > 0 {
        return Ok(ExitCode::from(EXIT_HAZARD));
    }
    Ok(ExitCode::SUCCESS)
}
