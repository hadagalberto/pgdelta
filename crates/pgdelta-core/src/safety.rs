//! Migration safety analysis and the `--online` plan rewriting.
//!
//! The rules implemented here come from the official PostgreSQL
//! documentation (fetched 2026-11-20):
//!
//! * <https://www.postgresql.org/docs/current/sql-altertable.html>:
//!   "An ACCESS EXCLUSIVE lock is acquired unless explicitly noted";
//!   "Changing the type of an existing column will normally cause the entire
//!   table and its indexes to be rewritten"; "Normally, [ADD `table_constraint`]
//!   will cause a scan of the table ... But if the NOT VALID option is used,
//!   this potentially-lengthy scan is skipped ... until it is validated by
//!   using VALIDATE CONSTRAINT"; "SET NOT NULL ... is checked ... by scanning
//!   the entire table ... however, if a valid CHECK constraint exists ...
//!   which proves no NULL can exist, then the table scan is skipped";
//!   "VALIDATE CONSTRAINT ... acquires a SHARE UPDATE EXCLUSIVE lock".
//! * <https://www.postgresql.org/docs/current/sql-createindex.html>:
//!   "Normally PostgreSQL locks the table to be indexed against writes ...
//!   CONCURRENTLY ... without taking any locks that prevent concurrent
//!   inserts, updates, or deletes"; "a regular CREATE INDEX command can be
//!   performed within a transaction block, but CREATE INDEX CONCURRENTLY
//!   cannot"; "Concurrent builds for indexes on partitioned tables are
//!   currently not supported".
//! * <https://www.postgresql.org/docs/current/ddl-constraints.html>:
//!   "A not-null constraint is functionally equivalent to creating a check
//!   constraint `CHECK (column_name IS NOT NULL)`" — the basis of the online
//!   `SET NOT NULL` rewrite below.
//!
//! Analysis works on statement SQL text so the very same rules power
//! `pgdelta lint` on handwritten migrations and `--fail-on-hazard` on
//! generated plans. Names are recovered from the canonical SQL pgdelta
//! renders (always-quoted identifiers); keyword matching ignores comments
//! and string literals.
//!
//! Report assembly uses `push_str(&format!(...))` for the same reason as
//! `plan.rs`: `write!` would force the library to discard `fmt::Result`s.
#![allow(clippy::format_push_string)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;

use serde::Serialize;
use serde_json::Value;

use crate::diff::{AlterChange, Change};
use crate::error::Result;
use crate::model::Catalog;
use crate::plan::{Plan, PlanSection, PlanStatement};

/// Broad class of a hazard, used for summaries and colouring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HazardCategory {
    /// Irreversible data loss or removal of an integrity guarantee
    /// (drop table/schema/column/constraint, type narrowing).
    Destructive,
    /// An operation that blocks writers or scans/rewrites a whole table.
    Locking,
}

impl HazardCategory {
    /// Stable lowercase label for humans and JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            HazardCategory::Destructive => "destructive",
            HazardCategory::Locking => "locking",
        }
    }
}

/// A single safety finding attached to a statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hazard {
    /// Destructive or locking.
    pub category: HazardCategory,
    /// Stable machine-readable code (`drop-table`, `not-null-scan`, ...).
    pub code: &'static str,
    /// Human explanation, including how to make the step online-safe.
    pub message: String,
}

fn destructive(code: &'static str, message: impl Into<String>) -> Hazard {
    Hazard {
        category: HazardCategory::Destructive,
        code,
        message: message.into(),
    }
}

fn locking(code: &'static str, message: impl Into<String>) -> Hazard {
    Hazard {
        category: HazardCategory::Locking,
        code,
        message: message.into(),
    }
}

/// Whether ANSI colour should be emitted when rendering summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorChoice {
    /// Colour only when stderr is a terminal and `NO_COLOR` is unset.
    #[default]
    Auto,
    /// Always emit ANSI colour (useful in tests and logs).
    Always,
    /// Never emit ANSI colour.
    Never,
}

impl ColorChoice {
    /// Resolves `Auto` against the current process environment.
    #[must_use]
    pub fn enabled(self) -> bool {
        match self {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => {
                std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none()
            }
        }
    }
}

/// One statement handed to the analyser.
#[derive(Debug, Clone, Copy)]
pub struct StatementInput<'a> {
    /// The SQL text of a single statement.
    pub sql: &'a str,
    /// `Some(true/false)` when placement is known (generated plans);
    /// `None` to infer it from `BEGIN`/`COMMIT` (handwritten scripts).
    pub transactional: Option<bool>,
    /// `true` for the first statement of a plan section: a new
    /// transaction block starts here (generated plans only).
    pub block_start: bool,
}

impl<'a> StatementInput<'a> {
    /// Builds an input with inferred transaction placement.
    #[must_use]
    pub fn sql(sql: &'a str) -> Self {
        StatementInput {
            sql,
            transactional: None,
            block_start: false,
        }
    }
}

/// Normalises SQL for keyword matching: comments are dropped, characters
/// lowercased and whitespace collapsed. Quoted identifier *contents* are
/// preserved so names can be recovered by the helpers below.
fn normalize(sql: &str) -> String {
    use sqlparser::{
        dialect::PostgreSqlDialect,
        tokenizer::{Token, Tokenizer},
    };
    use std::fmt::Write as _;

    let Ok(tokens) = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize() else {
        return String::new();
    };
    let mut out = String::with_capacity(sql.len());
    for token in tokens {
        match token {
            Token::Whitespace(_) => {
                if !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            Token::SingleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::HexStringLiteral(_) => {
                if !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push('_');
            }
            Token::Word(word) if word.quote_style.is_none() => {
                out.push_str(&word.value.to_ascii_lowercase());
            }
            Token::Word(word) if word.quote_style == Some('"') => {
                out.push_str(&crate::naming::quote_ident(&word.value));
            }
            other => {
                let _ = write!(out, "{other}");
            }
        }
    }
    out.trim().to_owned()
}

/// Extracts the token after `keyword` from a normalised statement. The
/// token is a quoted (`"schema"."name"`) or bare identifier; trailing
/// punctuation is consumed but not returned.
fn token_after(normalized: &str, keyword: &str) -> Option<String> {
    let at = normalized.find(keyword)? + keyword.len();
    let rest = normalized[at..].trim_start();
    if rest.is_empty() {
        return None;
    }
    let mut token = String::new();
    let mut in_quotes = false;
    for c in rest.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                token.push(c);
            }
            '(' | ',' | ';' | ' ' | ')' if !in_quotes => break,
            _ => token.push(c),
        }
    }
    Some(token)
}

/// Last dotted part of a canonical identifier, with quotes removed.
fn bare_name(token: &str) -> String {
    token
        .rsplit('.')
        .next()
        .unwrap_or(token)
        .trim_matches('"')
        .to_owned()
}

/// `CHECK (` and `CHECK(` both occur: pgdelta renders the former, the SQL
/// tokeniser's canonical text the latter.
fn is_check(normalized: &str) -> bool {
    normalized.contains("check (") || normalized.contains("check(")
}

fn is_foreign_key(normalized: &str) -> bool {
    normalized.contains("foreign key")
}

fn sql_tokens(sql: &str) -> Option<Vec<sqlparser::tokenizer::Token>> {
    use sqlparser::{
        dialect::PostgreSqlDialect,
        tokenizer::{Token, Tokenizer},
    };
    Some(
        Tokenizer::new(&PostgreSqlDialect {}, sql)
            .tokenize()
            .ok()?
            .into_iter()
            .filter(|token| !matches!(token, Token::Whitespace(_)))
            .collect(),
    )
}

fn identifier(token: &str) -> Option<String> {
    crate::sql::tokens::Cursor::new(&sql_tokens(token)?).parse_ident()
}

fn table_identity(normalized: &str) -> Option<(String, String)> {
    let tokens = sql_tokens(&token_after(normalized, "alter table ")?)?;
    match crate::sql::tokens::Cursor::new(&tokens)
        .parse_object_name()?
        .as_slice()
    {
        [table] => Some((crate::model::PUBLIC_SCHEMA.to_owned(), table.clone())),
        [schema, table] => Some((schema.clone(), table.clone())),
        _ => None,
    }
}

/// A direct CHECK on this column proves non-nullness. Textual prefixes
/// such as `col IS NOT NULL OR true` don't prove anything.
fn not_null_check_column(sql: &str) -> Option<String> {
    use crate::sql::tokens::Cursor;
    use sqlparser::tokenizer::Token;
    let tokens = sql_tokens(sql)?;
    let mut cursor = Cursor::new(&tokens);
    if !cursor.eat_words2("ALTER", "TABLE") {
        return None;
    }
    cursor.parse_object_name()?;
    if !cursor.eat_words2("ADD", "CONSTRAINT") {
        return None;
    }
    cursor.parse_ident()?;
    if !cursor.eat_word("CHECK") || !cursor.eat_lparen() {
        return None;
    }
    let column = cursor.parse_ident()?;
    if !cursor.eat_words(&["IS", "NOT", "NULL"]) || !cursor.eat_rparen() {
        return None;
    }
    cursor.eat_words2("NOT", "VALID");
    if cursor.peek() == Some(&Token::SemiColon) {
        cursor.next();
    }
    cursor.is_empty().then_some(column)
}

type ConstraintKey = ((String, String), String);
type Checks = BTreeMap<ConstraintKey, (String, bool)>;

#[derive(Default)]
struct ScriptState {
    inside_transaction: bool,
    /// A qualified table and constraint name identify each proof.
    checks: Checks,
    before_transaction: Option<Checks>,
    /// `(table, constraint)` added `NOT VALID` in the current transaction
    /// block; cleared at every block boundary.
    not_valid_in_block: BTreeSet<ConstraintKey>,
}

/// Analyses a sequence of statements, returning hazards per statement.
///
/// Context matters: a `SET NOT NULL` is safe when an earlier statement in
/// the same script added and validated a `CHECK (col IS NOT NULL)`; a
/// `CREATE INDEX CONCURRENTLY` is invalid inside an explicit transaction.
/// Both are tracked across the sequence (PostgreSQL docs cited in the
/// module header).
#[must_use]
pub fn analyze_statements(inputs: &[StatementInput<'_>]) -> Vec<Vec<Hazard>> {
    let mut state = ScriptState::default();
    let mut results = Vec::with_capacity(inputs.len());
    for input in inputs {
        let normalized = normalize(input.sql);
        let transactional = input.transactional.unwrap_or(state.inside_transaction);
        if input.block_start {
            state.not_valid_in_block.clear();
        }
        let hazards = analyze_one(input.sql, &normalized, transactional, &mut state);
        if input.transactional.is_none() {
            track_transaction(&normalized, &mut state);
        }
        results.push(hazards);
    }
    results
}

fn track_transaction(normalized: &str, state: &mut ScriptState) {
    // https://www.postgresql.org/docs/18/sql-start-transaction.html
    if starts_with_word(normalized, "begin") || starts_with_word(normalized, "start transaction") {
        if !state.inside_transaction {
            state.before_transaction = Some(state.checks.clone());
            state.not_valid_in_block.clear();
        }
        state.inside_transaction = true;
        return;
    }
    if ["rollback to", "rollback work to", "rollback transaction to"]
        .iter()
        .any(|prefix| starts_with_word(normalized, prefix))
    {
        // Keep tracking the outer transaction. With no savepoint
        // snapshots, discard proofs that may have been rolled back.
        state.checks.clear();
        return;
    }
    let rollback =
        starts_with_word(normalized, "rollback") || starts_with_word(normalized, "abort");
    if rollback || starts_with_word(normalized, "commit") || starts_with_word(normalized, "end") {
        if rollback && let Some(previous) = state.before_transaction.take() {
            state.checks = previous;
        }
        state.inside_transaction = normalized
            .trim_end_matches(';')
            .trim_end()
            .ends_with(" and chain");
        state.before_transaction = state.inside_transaction.then(|| state.checks.clone());
        state.not_valid_in_block.clear();
    }
}

/// Built-in functions that are VOLATILE in `pg_proc` (PostgreSQL docs:
/// "Mathematical Functions" for `random`, "Current Date/Time" for
/// `clock_timestamp`/`timeofday`, "UUID Functions" and uuid-ossp for the
/// UUID generators, "Sequence Manipulation Functions" for `nextval`).
/// `now()` and `current_timestamp` are STABLE and do not rewrite.
const VOLATILE_BUILTINS: &[&str] = &[
    "random",
    "clock_timestamp",
    "timeofday",
    "gen_random_uuid",
    "uuid_generate_v1",
    "uuid_generate_v4",
    "uuidv7",
    "nextval",
];

/// Whether the normalised expression text calls `name(...)`, quoted or not.
fn calls_function(expr: &str, name: &str) -> bool {
    for pattern in [format!("\"{name}\"("), format!("{name}(")] {
        for (at, _) in expr.match_indices(&pattern) {
            let before = expr[..at].chars().next_back();
            if !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                return true;
            }
        }
    }
    false
}

/// ALTER TABLE, Notes: "Adding a column with a volatile DEFAULT ... will
/// require the entire table and its indexes to be rewritten"; only a
/// non-volatile default is evaluated once and stored in the catalog.
fn volatile_default_hazard(function: &str) -> Hazard {
    locking(
        "volatile-default-rewrite",
        format!(
            "ADD COLUMN with a volatile DEFAULT ({function}()) rewrites the whole table and its indexes under ACCESS EXCLUSIVE; only a non-volatile default avoids the rewrite (PostgreSQL ALTER TABLE, Notes). Add the column without the default, set the default, then backfill in batches."
        ),
    )
}

fn starts_with_word(normalized: &str, word: &str) -> bool {
    normalized == word
        || normalized
            .strip_prefix(word)
            .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with(';'))
}

fn analyze_one(sql: &str, n: &str, transactional: bool, state: &mut ScriptState) -> Vec<Hazard> {
    let mut out = Vec::new();

    // Destructive statements: removed data or removed integrity guarantees.
    if n.contains("drop table ") || n.contains("drop table;") {
        out.push(destructive(
            "drop-table",
            "DROP TABLE removes every row in the table; the data cannot be recovered from the migration.",
        ));
    }
    if n.contains("drop schema ") || n.contains("drop schema;") {
        out.push(destructive(
            "drop-schema",
            "DROP SCHEMA removes all objects it contains (RESTRICT only refuses when dependencies are visible to PostgreSQL).",
        ));
    }
    if n.contains("drop column ") {
        out.push(destructive(
            "drop-column",
            "DROP COLUMN discards the data in that column for every row.",
        ));
    }
    if n.starts_with("drop function ") || n.starts_with("drop procedure ") {
        out.push(destructive(
            "drop-routine",
            "DROP FUNCTION/PROCEDURE fails while views, triggers, column defaults or constraints still depend on the routine (RESTRICT is the default), and callers fail until it is created again (PostgreSQL DROP FUNCTION).",
        ));
    }
    if n.contains("drop constraint ") {
        let name = token_after(n, "drop constraint if exists ")
            .or_else(|| token_after(n, "drop constraint "));
        if let (Some(table), Some(constraint)) =
            (table_identity(n), name.as_deref().and_then(identifier))
        {
            state.checks.remove(&(table.clone(), constraint.clone()));
            state.not_valid_in_block.remove(&(table, constraint));
        }
        out.push(destructive(
            "drop-constraint",
            "DROP CONSTRAINT removes an integrity guarantee and may drop a backing index.",
        ));
    }

    // Locking statements.
    if let Some(at) = n.find(" add column ") {
        let column = &n[at..];
        let default = column
            .find(" default ")
            .map(|d| &column[d + " default ".len()..]);
        if column.contains(" not null") && default.is_none() && !column.contains(" generated ") {
            out.push(destructive(
                "add-not-null-without-default",
                "ADD COLUMN ... NOT NULL without a DEFAULT fails on a table that has rows, because every existing row would get NULL (PostgreSQL ALTER TABLE, ADD COLUMN). Add a DEFAULT, or add the column nullable, backfill it, then set NOT NULL (--online does that last step without a long lock).",
            ));
        }
        if let Some(function) = default.and_then(|expr| {
            VOLATILE_BUILTINS
                .iter()
                .find(|name| calls_function(expr, name))
        }) {
            out.push(volatile_default_hazard(function));
        }
    }

    if n.contains(" alter column ") && n.contains(" type ") {
        out.push(locking(
            "type-rewrite",
            "ALTER COLUMN ... TYPE normally rewrites the table and its indexes under ACCESS EXCLUSIVE (PostgreSQL ALTER TABLE, SET DATA TYPE).",
        ));
    }

    let adding_constraint = n.contains(" add constraint ");
    if adding_constraint && is_foreign_key(n) {
        let valid = !n.contains(" not valid");
        if valid {
            out.push(locking(
                "constraint-scan",
                "ADD FOREIGN KEY without NOT VALID scans the table under a lock that blocks updates until COMMIT (PostgreSQL ALTER TABLE, Notes).",
            ));
        }
    } else if adding_constraint && is_check(n) {
        let valid = !n.contains(" not valid");
        let constraint = token_after(n, "add constraint ")
            .as_deref()
            .and_then(identifier);
        if let (Some(table), Some(constraint), Some(column)) =
            (table_identity(n), constraint, not_null_check_column(sql))
        {
            state.checks.insert((table, constraint), (column, valid));
        }
        if valid {
            out.push(locking(
                "constraint-scan",
                "ADD CHECK without NOT VALID scans the whole table under ACCESS EXCLUSIVE until COMMIT (PostgreSQL ALTER TABLE, Notes).",
            ));
        }
    } else if adding_constraint && (n.contains("primary key") || n.contains("unique")) {
        out.push(locking(
            "constraint-scan",
            "ADD PRIMARY KEY/UNIQUE builds a backing index and scans the table under ACCESS EXCLUSIVE.",
        ));
    } else if adding_constraint && n.contains(" exclude ") {
        out.push(locking(
            "constraint-scan",
            "ADD EXCLUDE builds a backing index and scans the table under ACCESS EXCLUSIVE (PostgreSQL docs, CREATE TABLE, EXCLUDE).",
        ));
    }

    if adding_constraint && n.contains(" not valid") && transactional {
        let table = table_identity(n);
        let constraint = token_after(n, "add constraint ")
            .as_deref()
            .and_then(identifier);
        if let (Some(table), Some(constraint)) = (table, constraint) {
            state.not_valid_in_block.insert((table, constraint));
        }
    }

    if let Some(constraint) = token_after(n, " validate constraint ")
        .as_deref()
        .and_then(identifier)
        && let Some(table) = table_identity(n)
    {
        let key = (table, constraint);
        if transactional && state.not_valid_in_block.contains(&key) {
            out.push(locking(
                "validate-in-same-transaction",
                "VALIDATE CONSTRAINT runs in the transaction that added the constraint NOT VALID, so the validation scan runs while ADD CONSTRAINT's lock is still held (ACCESS EXCLUSIVE for CHECK, SHARE ROW EXCLUSIVE for FOREIGN KEY; locks last until the transaction ends, PostgreSQL ALTER TABLE Notes and Explicit Locking). COMMIT between the two.",
            ));
        }
        if let Some((_, valid)) = state.checks.get_mut(&key) {
            *valid = true;
        }
    }

    if n.contains(" set not null") {
        let table = table_identity(n);
        let column = token_after(n, " alter column ")
            .as_deref()
            .and_then(identifier);
        if let (Some(table), Some(column)) = (table, column)
            && !state.checks.iter().any(|((owner, _), (checked, valid))| {
                *valid && *owner == table && *checked == column
            })
        {
            out.push(locking(
                "not-null-scan",
                "SET NOT NULL scans the whole table under ACCESS EXCLUSIVE unless a valid CHECK (col IS NOT NULL) already exists (PostgreSQL ALTER TABLE). Use --online to add and validate one first.",
            ));
        }
    }

    if n.starts_with("create index ") || n.starts_with("create unique index ") {
        let concurrent = n.contains(" concurrently ");
        if !concurrent {
            out.push(locking(
                "non-concurrent-index",
                "A standard CREATE INDEX locks out writes on the table until the build finishes (PostgreSQL CREATE INDEX, Building Indexes Concurrently). Use --online.",
            ));
        } else if transactional {
            out.push(locking(
                "concurrent-index-in-transaction",
                "CREATE INDEX CONCURRENTLY cannot run inside a transaction block (PostgreSQL CREATE INDEX); move it to a non-transactional section.",
            ));
        }
    }

    out
}

/// A statement paired with its hazards, for reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HazardLine {
    /// Where the statement came from (`statement 3`, `public.users`, ...).
    pub location: String,
    /// The statement SQL.
    pub sql: String,
    /// Hazards found on this statement, in detection order.
    pub hazards: Vec<Hazard>,
}

impl HazardLine {
    /// Builds a report line.
    #[must_use]
    pub fn new(location: impl Into<String>, sql: impl Into<String>, hazards: Vec<Hazard>) -> Self {
        HazardLine {
            location: location.into(),
            sql: sql.into(),
            hazards,
        }
    }
}

/// Collects the hazardous statements of a plan in order.
#[must_use]
pub fn plan_hazard_lines(plan: &Plan) -> Vec<HazardLine> {
    let mut out = Vec::new();
    let mut index = 0;
    for section in &plan.sections {
        for statement in &section.statements {
            index += 1;
            if !statement.hazards.is_empty() {
                out.push(HazardLine::new(
                    format!("statement {index}"),
                    statement.sql.clone(),
                    statement.hazards.clone(),
                ));
            }
        }
    }
    out
}

/// Total number of hazards across a plan.
#[must_use]
pub fn plan_hazard_count(plan: &Plan) -> usize {
    plan.statements().iter().map(|s| s.hazards.len()).sum()
}

/// Counts hazards by category.
#[must_use]
pub fn plan_hazard_counts(plan: &Plan) -> (usize, usize) {
    let mut destructive = 0;
    let mut locking = 0;
    for hazard in plan.statements().iter().flat_map(|s| s.hazards.iter()) {
        match hazard.category {
            HazardCategory::Destructive => destructive += 1,
            HazardCategory::Locking => locking += 1,
        }
    }
    (destructive, locking)
}

/// Fills a plan's per-statement hazard lists.
///
/// Called by the planner so `Plan`, `--json` and `--fail-on-hazard` all see
/// the same analysis. `from`/`to` are used only for the type-narrowing
/// check, which cannot be decided from SQL text alone.
pub(crate) fn analyze_plan(plan: &mut Plan, from: &Catalog, to: &Catalog) {
    let inputs: Vec<StatementInput<'_>> = plan
        .sections
        .iter()
        .flat_map(|section| {
            section
                .statements
                .iter()
                .enumerate()
                .map(move |(position, statement)| StatementInput {
                    sql: &statement.sql,
                    transactional: Some(section.transactional),
                    block_start: position == 0,
                })
        })
        .collect();
    let analysed = analyze_statements(&inputs);
    let mut cursor = 0;
    for section in &mut plan.sections {
        for statement in &mut section.statements {
            statement.hazards.clone_from(&analysed[cursor]);
            if statement.online_helper {
                // The online rewrite created this constraint itself and drops
                // it after SET NOT NULL: no guarantee of either schema is lost.
                statement
                    .hazards
                    .retain(|hazard| hazard.code != "drop-constraint");
            }
            cursor += 1;
        }
    }

    // A user-defined function is VOLATILE unless declared otherwise
    // (CREATE FUNCTION docs), so a default calling one rewrites the table
    // like the built-ins above. The volatility is only in the catalog.
    let volatile_routines: BTreeSet<&str> = to
        .routines
        .values()
        .filter(|routine| routine.volatility == crate::model::Volatility::Volatile)
        .map(|routine| routine.name.as_str())
        .collect();
    for statement in plan.statements_mut() {
        let n = normalize(&statement.sql);
        let Some(at) = n.find(" add column ") else {
            continue;
        };
        let Some(default_at) = n[at..].find(" default ") else {
            continue;
        };
        let expr = &n[at + default_at + " default ".len()..];
        if statement
            .hazards
            .iter()
            .any(|h| h.code == "volatile-default-rewrite")
        {
            continue;
        }
        if let Some(function) = volatile_routines
            .iter()
            .find(|name| calls_function(expr, &name.to_ascii_lowercase()))
        {
            statement.hazards.push(volatile_default_hazard(function));
        }
    }

    // Type narrowing needs the source type, which is not in the statement
    // SQL. Source data types are from the PostgreSQL type catalogue; the
    // ranking below uses their documented storage widths.
    for change in crate::diff::diff(from, to) {
        let Change::AlterTable {
            schema,
            name,
            actions,
        } = change
        else {
            continue;
        };
        for action in actions {
            let AlterChange::AlterColumnType {
                column,
                from_type,
                data_type,
                ..
            } = action
            else {
                continue;
            };
            if crate::plan::needs_using_cast(&from_type, &data_type) {
                let object = format!("{name}.{column}");
                for statement in plan.statements_mut() {
                    if statement.object == object
                        && normalize(&statement.sql).contains(" using ")
                        && !statement
                            .hazards
                            .iter()
                            .any(|h| h.code == "type-cast-may-fail")
                    {
                        statement.hazards.push(destructive(
                            "type-cast-may-fail",
                            format!(
                                "There is no assignment cast from {from_type} to {data_type}, so the column is converted with an explicit cast (USING); rows whose value cannot be cast make the statement fail (PostgreSQL ALTER TABLE, SET DATA TYPE)."
                            ),
                        ));
                    }
                }
            }
            let Some(old) = from.table(&schema, &name).and_then(|t| t.column(&column)) else {
                continue;
            };
            if !is_narrowing(&old.data_type, &data_type) {
                continue;
            }
            let object = format!("{name}.{column}");
            for statement in plan.statements_mut() {
                if statement.object == object
                    && normalize(&statement.sql).contains(" type ")
                    && !statement.hazards.iter().any(|h| h.code == "type-narrowing")
                {
                    statement.hazards.push(destructive(
                        "type-narrowing",
                        format!(
                            "Narrowing {} to {data_type} can reject values that fit in the old type (and normally rewrites the table).",
                            old.data_type
                        ),
                    ));
                }
            }
        }
    }

    // Rewriting a column through its text representation to replace an enum
    // is destructive: values that are not in the new label set are rejected
    // at apply time. The planner emits the `USING col::text::new` statement;
    // flag it even though the SQL text alone cannot identify the reason.
    for change in crate::diff::diff(from, to) {
        let Change::ReplaceEnumInPlace { columns, .. } = change else {
            continue;
        };
        for (_, table, column) in columns {
            let object = format!("{table}.{column}");
            for statement in plan.statements_mut() {
                if statement.object == object
                    && normalize(&statement.sql).contains(" using ")
                    && !statement
                        .hazards
                        .iter()
                        .any(|h| h.code == "enum-value-removal")
                {
                    statement.hazards.push(destructive(
                        "enum-value-removal",
                        "Removing or reordering enum values rewrites every dependent column via \
                         its text representation; values no longer in the enum are rejected.",
                    ));
                }
            }
        }
    }
}

/// True when `to` cannot represent every value of `from`. Only the builtin
/// families pgdelta renders canonically are ranked; unknown/custom types
/// are conservatively treated as *not* narrowing (no false alarms).
fn is_narrowing(from: &str, to: &str) -> bool {
    let width = |t: &str| -> Option<u32> {
        match t {
            "smallint" => Some(16),
            "integer" => Some(32),
            "bigint" => Some(64),
            "real" => Some(24),
            "double precision" => Some(53),
            "date" => Some(1),
            _ if t.starts_with("timestamp") => Some(2),
            _ => None,
        }
    };
    if let (Some(a), Some(b)) = (width(from), width(to)) {
        return b < a;
    }
    // character varying(n) -> character varying(m), m < n.
    if let (Some(a), Some(b)) = (varchar_len(from), varchar_len(to)) {
        return b < a;
    }
    // numeric(p[,s]) -> numeric(p'[,s']) with reduced precision or scale.
    if let (Some((ap, asc)), Some((bp, bs))) = (numeric_parts(from), numeric_parts(to)) {
        return bp < ap || bs < asc;
    }
    false
}

fn varchar_len(t: &str) -> Option<u32> {
    let inner = t
        .strip_prefix("character varying(")
        .and_then(|s| s.strip_suffix(')'))?;
    inner.parse().ok()
}

fn numeric_parts(t: &str) -> Option<(u32, u32)> {
    let inner = t.strip_prefix("numeric(")?.strip_suffix(')')?;
    let (p, s) = inner.split_once(',').unwrap_or((inner, "0"));
    Some((p.parse().ok()?, s.parse().ok()?))
}

/// Rewrites a plan into its online-safe form (the SPEC's `--online` mode):
///
/// * `ADD CONSTRAINT ... CHECK|FOREIGN KEY` becomes `NOT VALID` followed by
///   `VALIDATE CONSTRAINT` (PostgreSQL ALTER TABLE, Notes);
/// * `SET NOT NULL` is preceded by a `CHECK (col IS NOT NULL) NOT VALID`
///   and its `VALIDATE`, and followed by a `DROP CONSTRAINT` so the final
///   catalog converges to the target (ddl-constraints: not-null is
///   functionally equivalent to that check);
/// * `CREATE INDEX` becomes `CREATE INDEX CONCURRENTLY` and moves to the
///   non-transactional section. Partitioned tables are left alone because
///   concurrent builds there are unsupported (CREATE INDEX docs).
///
/// The result is a list of **phases**, because a lock is held until its
/// transaction ends (PostgreSQL docs, Explicit Locking): if `VALIDATE`
/// ran in the transaction of its `ADD ... NOT VALID`, the validation scan
/// would run under ADD's ACCESS EXCLUSIVE (CHECK) or SHARE ROW EXCLUSIVE
/// (FOREIGN KEY) lock, which is exactly what the rewrite is meant to avoid.
///
/// 1. any `ALTER TYPE ... ADD VALUE` block, unchanged;
/// 2. the main transaction, with every constraint added `NOT VALID`;
/// 3. each `VALIDATE CONSTRAINT` in its own transaction (it takes only
///    SHARE UPDATE EXCLUSIVE, ALTER TABLE docs);
/// 4. one transaction with the `SET NOT NULL`s (which now find a valid
///    `IS NOT NULL` check and skip the scan) and the helper drops;
/// 5. the non-transactional section (`CONCURRENTLY`).
pub(crate) fn rewrite_online(plan: &mut Plan, from: &Catalog, to: &Catalog) {
    let mut leading = Vec::new();
    let mut main = Vec::new();
    let mut validates = Vec::new();
    let mut finish = Vec::new();
    let mut non_transactional = Vec::new();
    let mut concurrent = Vec::new();
    let mut used_names: BTreeSet<String> = plan
        .statements()
        .iter()
        .filter_map(|s| token_after(&normalize(&s.sql), " add constraint ").map(|t| bare_name(&t)))
        .collect();
    let mut validated_columns: BTreeSet<(String, String)> = BTreeSet::new();
    // Materialized views (re)created by this plan. An index on one of them
    // is built on a fresh object that nothing reads yet, so it stays in the
    // transaction right after its view instead of moving to a later
    // CONCURRENTLY section that would leave the view unindexed (item 8).
    let created_matviews: BTreeSet<String> = plan
        .statements()
        .iter()
        .filter(|s| normalize(&s.sql).starts_with("create materialized view "))
        .map(|s| s.object.clone())
        .collect();

    for section in &plan.sections {
        if section.transactional
            && !section.statements.is_empty()
            && section
                .statements
                .iter()
                .all(crate::plan::is_enum_add_value)
        {
            leading.push(section.clone());
            continue;
        }
        for statement in &section.statements {
            if !statement.transactional || !section.transactional {
                non_transactional.push(statement.clone());
                continue;
            }
            let n = normalize(&statement.sql);
            let table = token_after(&n, "alter table ").map(|t| bare_name(&t));
            if let Some(constraint) = token_after(&n, " add constraint ").map(|c| bare_name(&c))
                && is_check(&n)
                && !n.contains(" not valid")
            {
                let mut add = statement.clone();
                add.sql = insert_not_valid(&statement.sql);
                add.hazards.clear();
                main.push(add);
                let column = not_null_check_column(&n);
                let qual = original_qual(&statement.sql, &n);
                validates.push(validate_statement(
                    &format!(
                        "ALTER TABLE {qual} VALIDATE CONSTRAINT {};",
                        quote_ident(&constraint)
                    ),
                    &format!("{}.{}", table.clone().unwrap_or_default(), constraint),
                ));
                if let (Some(table), Some(column)) = (table.clone(), column) {
                    validated_columns.insert((table, column));
                }
                continue;
            }
            if n.contains(" add constraint ") && is_foreign_key(&n) && !n.contains(" not valid") {
                let mut add = statement.clone();
                add.sql = insert_not_valid(&statement.sql);
                add.hazards.clear();
                main.push(add);
                let constraint =
                    token_after(&n, " add constraint ").map_or_else(String::new, |c| bare_name(&c));
                let qual = original_qual(&statement.sql, &n);
                validates.push(validate_statement(
                    &format!(
                        "ALTER TABLE {qual} VALIDATE CONSTRAINT {};",
                        quote_ident(&constraint)
                    ),
                    &format!("{}.{}", table.clone().unwrap_or_default(), constraint),
                ));
                continue;
            }
            // ADD COLUMN ... NOT NULL without a default fails on a table
            // with rows (item 6). Online: add it nullable, then make it NOT
            // NULL through a validated check once the caller backfilled it.
            if let Some(at) = n.find(" add column ")
                && n[at..].contains(" not null")
                && !n[at..].contains(" default ")
                && !n[at..].contains(" generated ")
                && let (Some(table), Some(column)) = (
                    table.clone(),
                    token_after(&n, " add column ").map(|c| bare_name(&c)),
                )
            {
                let qual = original_qual(&statement.sql, &n);
                let mut add = statement.clone();
                add.sql = without_first_not_null(&statement.sql);
                add.hazards.clear();
                main.push(add);
                let check = unique_check_name(from, to, &used_names, &table, &column);
                used_names.insert(check.clone());
                let object = format!("{table}.{check}");
                main.push(validate_statement(
                    &format!(
                        "ALTER TABLE {qual} ADD CONSTRAINT {} CHECK ({} IS NOT NULL) NOT VALID;",
                        quote_ident(&check),
                        quote_ident(&column)
                    ),
                    &object,
                ));
                validates.push(validate_statement(
                    &format!(
                        "-- Backfill {qual}.{} before this block: VALIDATE fails while any row is NULL.\nALTER TABLE {qual} VALIDATE CONSTRAINT {};",
                        quote_ident(&column),
                        quote_ident(&check)
                    ),
                    &object,
                ));
                finish.push(validate_statement(
                    &format!(
                        "ALTER TABLE {qual} ALTER COLUMN {} SET NOT NULL;",
                        quote_ident(&column)
                    ),
                    &format!("{table}.{column}"),
                ));
                finish.push(helper_drop_statement(&qual, &check, &object));
                continue;
            }
            if n.contains(" set not null") {
                let column = token_after(&n, " alter column ").map(|c| bare_name(&c));
                if let (Some(table), Some(column)) = (table.clone(), column.clone()) {
                    if validated_columns.contains(&(table.clone(), column.clone())) {
                        // The target adds its own `CHECK (col IS NOT NULL)`;
                        // SET NOT NULL must wait until that check is valid.
                        finish.push(statement.clone());
                    } else {
                        let qual = original_qual(&statement.sql, &n);
                        let check = unique_check_name(from, to, &used_names, &table, &column);
                        used_names.insert(check.clone());
                        let check_sql = format!(
                            "ALTER TABLE {qual} ADD CONSTRAINT {} CHECK ({} IS NOT NULL) NOT VALID;",
                            quote_ident(&check),
                            quote_ident(&column)
                        );
                        main.push(validate_statement(&check_sql, &format!("{table}.{check}")));
                        validates.push(validate_statement(
                            &format!(
                                "ALTER TABLE {qual} VALIDATE CONSTRAINT {};",
                                quote_ident(&check)
                            ),
                            &format!("{table}.{check}"),
                        ));
                        finish.push(statement.clone());
                        finish.push(helper_drop_statement(
                            &qual,
                            &check,
                            &format!("{table}.{check}"),
                        ));
                    }
                    continue;
                }
            }
            if (n.starts_with("create index ") || n.starts_with("create unique index "))
                && !n.contains(" concurrently ")
                && !partitioned_index(from, to, &statement.object)
                && !index_on_created_matview(to, &created_matviews, &statement.object)
            {
                let mut index = statement.clone();
                index.sql = insert_concurrently(&statement.sql);
                index.transactional = false;
                index.hazards.clear();
                concurrent.push(index);
                continue;
            }
            main.push(statement.clone());
        }
    }
    non_transactional.extend(concurrent);

    let mut sections = leading;
    let mut push = |transactional: bool, statements: Vec<PlanStatement>| {
        if !statements.is_empty() {
            sections.push(PlanSection {
                transactional,
                statements,
            });
        }
    };
    push(true, main);
    for validate in validates {
        push(true, vec![validate]);
    }
    push(true, finish);
    push(false, non_transactional);
    plan.sections = sections;
}

/// The table name after `ALTER TABLE `, with its original case. Planner
/// statements are single-spaced and have nothing before the name, so the
/// lower-cased normalised name has the same length as the original.
fn original_qual(sql: &str, normalized: &str) -> String {
    let lowered = token_after(normalized, "alter table ").unwrap_or_default();
    sql.get("ALTER TABLE ".len().."ALTER TABLE ".len() + lowered.len())
        .filter(|original| original.to_ascii_lowercase() == lowered)
        .map_or(lowered, str::to_owned)
}

/// Drops the first ` NOT NULL` after `ADD COLUMN` from a planner statement.
fn without_first_not_null(sql: &str) -> String {
    let start = sql.find(" ADD COLUMN ").unwrap_or(0);
    match sql[start..].find(" NOT NULL") {
        Some(at) => {
            let at = start + at;
            format!("{}{}", &sql[..at], &sql[at + " NOT NULL".len()..])
        }
        None => sql.to_owned(),
    }
}

fn validate_statement(sql: &str, object: &str) -> PlanStatement {
    PlanStatement {
        sql: sql.to_owned(),
        action: "alter",
        object: object.to_owned(),
        transactional: true,
        hazards: Vec::new(),
        online_helper: false,
    }
}

/// The rewrite's own `DROP CONSTRAINT` for its temporary NOT NULL check.
fn helper_drop_statement(qual: &str, check: &str, object: &str) -> PlanStatement {
    let mut statement = validate_statement(
        &format!("ALTER TABLE {qual} DROP CONSTRAINT {};", quote_ident(check)),
        object,
    );
    statement.online_helper = true;
    statement
}

fn insert_not_valid(sql: &str) -> String {
    let trimmed = sql.trim_end();
    let Some(body) = trimmed.strip_suffix(';') else {
        return format!("{sql} NOT VALID;");
    };
    format!("{body} NOT VALID;")
}

fn insert_concurrently(sql: &str) -> String {
    sql.replacen("INDEX ", "INDEX CONCURRENTLY ", 1)
}

fn quote_ident(name: &str) -> String {
    crate::naming::quote_ident(name)
}

fn unique_check_name(
    from: &Catalog,
    to: &Catalog,
    used: &BTreeSet<String>,
    table: &str,
    column: &str,
) -> String {
    let base = format!("{table}_{column}_not_null_check");
    let mut candidate = base.clone();
    let mut n = 1;
    while used.contains(&candidate)
        || catalog_has_constraint(from, &candidate)
        || catalog_has_constraint(to, &candidate)
    {
        candidate = format!("{base}_{n}");
        n += 1;
    }
    candidate
}

fn catalog_has_constraint(catalog: &Catalog, name: &str) -> bool {
    catalog
        .tables
        .values()
        .any(|t| t.constraints.iter().any(|c| c.name == name))
        || catalog.types.values().any(|t| match &t.kind {
            crate::model::PgTypeKind::Domain { constraints, .. } => {
                constraints.iter().any(|c| c.name == name)
            }
            _ => false,
        })
}

/// Whether the index `object` (a qualified index name) is on a
/// materialized view that the plan creates.
fn index_on_created_matview(to: &Catalog, created: &BTreeSet<String>, object: &str) -> bool {
    to.indexes.values().any(|index| {
        crate::naming::qualified(&index.schema, &index.name) == object
            && created.contains(&crate::naming::qualified(&index.table_schema, &index.table))
    })
}

fn partitioned_index(from: &Catalog, to: &Catalog, object: &str) -> bool {
    let name = bare_name(object);
    [from, to].iter().any(|catalog| {
        catalog.indexes.values().any(|index| {
            if index.name != name {
                return false;
            }
            // Concurrent index builds are unsupported on a partitioned
            // parent (CREATE INDEX docs); a leaf partition is a plain table
            // and can safely be built concurrently.
            catalog
                .tables
                .get(&(index.table_schema.clone(), index.table.clone()))
                .is_some_and(|t| t.partition.is_some() || t.partition_of.is_some())
        })
    })
}

/// Renders a compact, coloured summary of hazard lines.
///
/// Colour follows [`ColorChoice`] (`Auto` honours `NO_COLOR`); the text is
/// stable and testable with `Always`/`Never`.
#[must_use]
pub fn render_hazard_report(lines: &[HazardLine], color: ColorChoice) -> String {
    let total: usize = lines.iter().map(|l| l.hazards.len()).sum();
    let destructive: usize = lines
        .iter()
        .flat_map(|l| l.hazards.iter())
        .filter(|h| h.category == HazardCategory::Destructive)
        .count();
    let locking = total - destructive;
    let enabled = color.enabled();
    let paint = |text: &str, code: &str| -> String {
        if enabled {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    };

    let mut out = String::new();
    if total == 0 {
        out.push_str(&paint(
            "Hazards: none (all statements are online-safe).",
            "1;32",
        ));
        out.push('\n');
        return out;
    }
    out.push_str(&paint(
        &format!("Hazards: {total} ({destructive} destructive, {locking} locking)"),
        "1",
    ));
    out.push('\n');
    for line in lines {
        for hazard in &line.hazards {
            let (marker, ansi) = match hazard.category {
                HazardCategory::Destructive => ("!", "31"),
                HazardCategory::Locking => ("~", "33"),
            };
            out.push_str(&format!(
                "  {} {} [{}] {}: {}\n",
                paint(&format!("[{marker}]"), ansi),
                line.location,
                hazard.category.as_str(),
                hazard.code,
                paint(&hazard.message, "2"),
            ));
            out.push_str(&format!("      {}\n", line.sql));
        }
    }
    out
}

/// Renders the hazard analysis of a handwritten migration as JSON.
///
/// # Errors
///
/// Returns [`crate::Error::Serialization`] only if a value cannot be
/// serialised (all fields are plain strings and numbers).
pub fn render_lint_json(
    source: &str,
    statements: &[String],
    hazards: &[Vec<Hazard>],
) -> Result<Value> {
    let mut total = 0;
    let mut destructive = 0;
    let mut items = Vec::with_capacity(statements.len());
    for (index, (sql, statement_hazards)) in statements.iter().zip(hazards).enumerate() {
        total += statement_hazards.len();
        destructive += statement_hazards
            .iter()
            .filter(|h| h.category == HazardCategory::Destructive)
            .count();
        items.push(serde_json::json!({
            "index": index + 1,
            "sql": sql,
            "hazards": statement_hazards,
        }));
    }
    Ok(serde_json::json!({
        "source": source,
        "summary": {
            "statements": statements.len(),
            "hazards": total,
            "destructive": destructive,
            "locking": total - destructive,
        },
        "statements": items,
    }))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::assert_is_empty
    )]

    use super::*;

    fn h(sql: &str) -> Vec<Hazard> {
        analyze_statements(&[StatementInput::sql(sql)]).remove(0)
    }

    #[test]
    fn destructive_vectors_are_detected() {
        let vectors = [
            "DROP TABLE public.old;",
            "DROP SCHEMA legacy CASCADE;",
            "ALTER TABLE public.users DROP COLUMN email;",
            "ALTER TABLE public.users DROP CONSTRAINT users_pkey;",
        ];
        for sql in vectors {
            assert_eq!(h(sql).len(), 1, "{sql} should be one hazard");
            assert_eq!(h(sql)[0].category, HazardCategory::Destructive, "{sql}");
        }
    }

    #[test]
    fn safe_vectors_have_no_hazards() {
        let vectors = [
            "CREATE TABLE public.t (id integer NOT NULL);",
            "ALTER TABLE public.t ADD COLUMN note text;",
            "ALTER TABLE public.t ADD CONSTRAINT c CHECK (id >= 0) NOT VALID;",
            "ALTER TABLE public.t VALIDATE CONSTRAINT c;",
            "ALTER TABLE public.t ADD CONSTRAINT fk FOREIGN KEY (id) REFERENCES p (id) NOT VALID;",
            "CREATE INDEX CONCURRENTLY idx ON public.t (id);",
            "COMMENT ON TABLE public.t IS 'DROP TABLE is only a comment';",
        ];
        for sql in vectors {
            assert!(h(sql).is_empty(), "{sql} should be safe: {:?}", h(sql));
        }
    }

    #[test]
    fn locking_vectors_are_detected() {
        let vectors = [
            "ALTER TABLE public.t ALTER COLUMN id TYPE bigint;",
            "ALTER TABLE public.t ALTER COLUMN id SET NOT NULL;",
            "ALTER TABLE public.t ADD CONSTRAINT c CHECK (id >= 0);",
            "ALTER TABLE public.t ADD CONSTRAINT fk FOREIGN KEY (id) REFERENCES p (id);",
            "CREATE INDEX idx ON public.t (id);",
            "CREATE UNIQUE INDEX idx ON public.t (id);",
            "ALTER TABLE public.t ADD CONSTRAINT t_excl EXCLUDE USING gist (d WITH &&);",
        ];
        for sql in vectors {
            assert!(
                h(sql).iter().any(|x| x.category == HazardCategory::Locking),
                "{sql}"
            );
        }
    }

    #[test]
    fn validated_check_suppresses_not_null_hazard() {
        let statements = [
            "ALTER TABLE public.t ADD CONSTRAINT nn CHECK (email IS NOT NULL) NOT VALID;",
            "ALTER TABLE public.t VALIDATE CONSTRAINT nn;",
            "ALTER TABLE public.t ALTER COLUMN email SET NOT NULL;",
        ];
        let inputs: Vec<_> = statements.iter().map(|s| StatementInput::sql(s)).collect();
        let found = analyze_statements(&inputs);
        assert!(found[0].is_empty());
        assert!(found[1].is_empty());
        assert!(
            found[2].is_empty(),
            "SET NOT NULL must be safe after VALIDATE"
        );
    }

    /// ALTER TABLE Notes: ADD CONSTRAINT takes ACCESS EXCLUSIVE (CHECK) or
    /// SHARE ROW EXCLUSIVE (FOREIGN KEY), and Explicit Locking: a lock is
    /// held until the transaction ends. VALIDATE in the same block therefore
    /// scans under the strong lock; after a COMMIT it does not.
    #[test]
    fn validate_in_same_transaction_is_a_hazard() {
        let same_block = [
            "BEGIN;",
            "ALTER TABLE t ADD CONSTRAINT c CHECK (a>0) NOT VALID;",
            "ALTER TABLE t VALIDATE CONSTRAINT c;",
            "COMMIT;",
        ];
        let inputs: Vec<_> = same_block.iter().map(|s| StatementInput::sql(s)).collect();
        let found = analyze_statements(&inputs);
        assert!(
            found[2]
                .iter()
                .any(|h| h.code == "validate-in-same-transaction"
                    && h.category == HazardCategory::Locking),
            "{found:?}"
        );

        let separate_blocks = [
            "BEGIN;",
            "ALTER TABLE t ADD CONSTRAINT fk FOREIGN KEY (a) REFERENCES u (id) NOT VALID;",
            "COMMIT;",
            "BEGIN;",
            "ALTER TABLE t VALIDATE CONSTRAINT fk;",
            "COMMIT;",
        ];
        let inputs: Vec<_> = separate_blocks
            .iter()
            .map(|s| StatementInput::sql(s))
            .collect();
        let found = analyze_statements(&inputs);
        assert!(found.iter().all(Vec::is_empty), "{found:?}");

        // Autocommit (no BEGIN): every statement is its own transaction.
        let autocommit = [
            "ALTER TABLE t ADD CONSTRAINT c CHECK (a>0) NOT VALID;",
            "ALTER TABLE t VALIDATE CONSTRAINT c;",
        ];
        let inputs: Vec<_> = autocommit.iter().map(|s| StatementInput::sql(s)).collect();
        assert!(analyze_statements(&inputs).iter().all(Vec::is_empty));
    }

    // ALTER TABLE docs, ADD COLUMN and Notes: a NOT NULL column without a
    // default cannot be added to a table with rows; a volatile default
    // rewrites the table, a stable one (now()) is stored in the catalog.
    #[test]
    fn add_not_null_without_default_is_hazard() {
        let hazards = h("ALTER TABLE \"public\".\"t\" ADD COLUMN \"d\" integer NOT NULL;");
        assert!(
            hazards
                .iter()
                .any(|h| h.code == "add-not-null-without-default"
                    && h.category == HazardCategory::Destructive),
            "{hazards:?}"
        );
        for safe in [
            "ALTER TABLE t ADD COLUMN d integer NOT NULL DEFAULT 0;",
            "ALTER TABLE t ADD COLUMN d integer;",
            "ALTER TABLE t ADD COLUMN d bigint NOT NULL GENERATED ALWAYS AS IDENTITY;",
        ] {
            assert!(
                !h(safe)
                    .iter()
                    .any(|h| h.code == "add-not-null-without-default"),
                "{safe}"
            );
        }
    }

    #[test]
    fn add_column_volatile_default_is_rewrite_hazard() {
        for sql in [
            "ALTER TABLE \"public\".\"t\" ADD COLUMN \"b\" double precision DEFAULT \"random\"();",
            "ALTER TABLE t ADD COLUMN c timestamptz DEFAULT clock_timestamp();",
            "ALTER TABLE t ADD COLUMN u uuid DEFAULT gen_random_uuid();",
            "ALTER TABLE t ADD COLUMN s integer DEFAULT nextval('t_s_seq');",
        ] {
            assert!(
                h(sql).iter().any(|h| h.code == "volatile-default-rewrite"
                    && h.category == HazardCategory::Locking),
                "{sql}"
            );
        }
    }

    #[test]
    fn add_column_stable_default_is_safe() {
        for sql in [
            "ALTER TABLE \"public\".\"t\" ADD COLUMN \"e\" timestamp with time zone DEFAULT \"now\"();",
            "ALTER TABLE t ADD COLUMN e timestamptz DEFAULT now();",
            "ALTER TABLE t ADD COLUMN f integer DEFAULT 0;",
            // A column named like a function is not a call.
            "ALTER TABLE t ADD COLUMN g integer DEFAULT my_random(1);",
        ] {
            assert!(h(sql).is_empty(), "{sql}: {:?}", h(sql));
        }
    }

    #[test]
    fn concurrent_index_inside_transaction_is_a_hazard() {
        let statements = [
            "BEGIN;",
            "CREATE INDEX CONCURRENTLY idx ON public.t (id);",
            "COMMIT;",
        ];
        let inputs: Vec<_> = statements.iter().map(|s| StatementInput::sql(s)).collect();
        let found = analyze_statements(&inputs);
        assert_eq!(found[1][0].code, "concurrent-index-in-transaction");
    }

    #[test]
    fn narrowing_vectors() {
        assert!(is_narrowing("bigint", "integer"));
        assert!(is_narrowing("integer", "smallint"));
        assert!(is_narrowing("double precision", "real"));
        assert!(is_narrowing(
            "character varying(50)",
            "character varying(10)"
        ));
        assert!(is_narrowing("numeric(8,2)", "numeric(6,2)"));
        assert!(is_narrowing("numeric(8,2)", "numeric(8,1)"));
        assert!(!is_narrowing("integer", "bigint"));
        assert!(!is_narrowing("text", "text"));
        assert!(!is_narrowing(
            "character varying(10)",
            "character varying(50)"
        ));
        assert!(!is_narrowing("numeric(6,2)", "numeric(8,2)"));
        assert!(!is_narrowing("public.custom", "public.other"));
    }

    #[test]
    fn normalization_ignores_comments_and_literals() {
        assert_eq!(
            normalize("-- drop table fake\nSELECT 'drop schema x';"),
            "select _;"
        );
        assert_eq!(
            normalize("/* DROP COLUMN x */ CREATE TABLE t (a int)"),
            "create table t (a int)"
        );
    }

    #[test]
    fn color_report_is_stable() {
        let lines = vec![HazardLine::new(
            "statement 1".to_owned(),
            "DROP TABLE old;".to_owned(),
            h("DROP TABLE old;"),
        )];
        let plain = render_hazard_report(&lines, ColorChoice::Never);
        // Item 11: a space after the category tag and a colon after the
        // code. Hand-written from the format, not copied from the output.
        let expected = "Hazards: 1 (1 destructive, 0 locking)\n  \
            [!] statement 1 [destructive] drop-table: DROP TABLE removes every row in the \
            table; the data cannot be recovered from the migration.\n      DROP TABLE old;\n";
        assert_eq!(plain, expected);
        assert!(!plain.contains('\u{1b}'));
        let colored = render_hazard_report(&lines, ColorChoice::Always);
        assert!(colored.contains("\u{1b}[31m"));
    }
}
