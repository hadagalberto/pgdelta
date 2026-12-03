//! pgdelta-core: PostgreSQL schema model, SQL sources, diff and migration planning.
//!
//! This crate implements the `pgdelta` SPEC:
//!
//! * a normalised in-memory catalog model ([`Catalog`]) shared by all sources;
//! * SQL-file and SQL-directory sources that are applied to the catalog model
//!   by parsing DDL statements and applying `ALTER`s in order;
//! * diff + plan for schemas, extensions, tables, columns (defaults,
//!   generated columns, identity, collation), constraints and indexes, with
//!   dependency-ordered output.
//!
//! The SQL parser decision (sqlparser-rs with a PostgreSQL-specific extension
//! layer, rather than `pg_query`) is documented in `docs/parser.md` at the
//! repository root.

pub mod apply;
pub mod apply_objects;
pub mod connection;
pub mod dep;
pub mod diff;
pub mod error;
pub mod execute;
pub mod introspect;
pub mod model;
pub mod naming;
pub mod plan;
pub mod rename;
pub mod safety;
pub mod source;
pub mod sql;

pub use error::{Error, Result};
pub use execute::{Executed, execute_plan, execute_plan_blocking};
pub use introspect::{catalog_from_url, catalog_from_url_blocking, connect, introspect};
pub use model::{
    ArgMode, Catalog, CheckOption, Column, CompositeAttribute, Constraint, ConstraintKind,
    Deferrable, DomainConstraint, DomainConstraintKind, Extension, FkAction, FkMatch, Generated,
    Grant, Identity, IdentityKind, Index, IndexElem, IndexElemKind, ObjectKind, ObjectRef,
    Partition, PartitionKey, PartitionStrategy, Partitioning, PgType, PgTypeKind, Policy,
    PolicyCommand, Routine, RoutineArg, RoutineKind, Schema, Security, Sequence, SequenceOptions,
    SequenceOwner, Table, Trigger, TriggerEvent, TriggerLevel, TriggerTiming, View, Volatility,
};
pub use plan::{
    Plan, PlanOptions, PlanSection, PlanStatement, PlanSummary, plan, plan_with_options,
};
pub use rename::{RenameHint, RenameKind, parse_rename_hint};
pub use safety::{
    ColorChoice, Hazard, HazardCategory, HazardLine, StatementInput, analyze_statements,
    plan_hazard_count, plan_hazard_lines, render_hazard_report, render_lint_json,
};
pub use source::{
    SourceSpec, apply_sql_to, catalog_from_sql, load_catalog, load_catalog_with_shadow,
    load_catalog_with_shadow_async, split_sql_statements,
};
