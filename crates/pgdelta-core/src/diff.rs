//! Catalog diff: compares two catalogs and produces the changes the
//! planner renders.
//!
//! Renames are **not** detected: per the SPEC, rename detection is an
//! opt-in hint (`--rename table.a=b`) never guessed
//! silently. A renamed object therefore diffs as a drop plus a create —
//! the honest, explicit output.
//!
//! Column comparisons are by name: PostgreSQL cannot reorder columns
//! without a destructive rewrite, so pgdelta never plans a reorder.

use crate::model::{
    Catalog, Column, Constraint, ConstraintKind, Deferrable, Extension, Index, PUBLIC_SCHEMA,
    PgTypeKind, Table,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// One modelled difference between two catalogs.
#[derive(Debug, Clone)]
pub(crate) enum Change {
    /// A schema exists only in the target.
    CreateSchema {
        /// Schema name.
        name: String,
    },
    /// A schema exists only in the source.
    DropSchema {
        /// Schema name.
        name: String,
    },
    /// An extension exists only in the target.
    CreateExtension {
        /// The extension.
        extension: Extension,
    },
    /// An extension exists only in the source.
    DropExtension {
        /// Extension name.
        name: String,
    },
    /// A table exists only in the target.
    CreateTable {
        /// The table.
        table: Table,
    },
    /// A table exists only in the source.
    DropTable {
        /// Schema name.
        schema: String,
        /// Table name.
        name: String,
    },
    /// A table exists in both but differs.
    AlterTable {
        /// Schema name.
        schema: String,
        /// Table name.
        name: String,
        /// Granular changes, in plan order.
        actions: Vec<AlterChange>,
    },
    /// An index exists only in the target.
    CreateIndex {
        /// The index.
        index: Index,
    },
    /// An index exists only in the source.
    DropIndex {
        /// Schema name.
        schema: String,
        /// Index name.
        name: String,
    },
    // ---- Types, sequences, views, routines, triggers, policies --------
    /// A user-defined type exists only in the target.
    CreateType {
        /// The new type.
        pg_type: crate::model::PgType,
    },
    /// A user-defined type exists only in the source.
    DropType {
        /// Schema name.
        schema: String,
        /// Type name.
        name: String,
    },
    /// An enum gained values (at the end or at arbitrary positions) or had
    /// values renamed in place — all reachable with `ALTER TYPE`.
    AlterEnum {
        /// Schema name.
        schema: String,
        /// Type name.
        name: String,
        /// Values appended in target order.
        append: Vec<String>,
        /// `(old, new)` renames at unchanged positions.
        renames: Vec<(String, String)>,
        /// Values inserted before/after an existing label (PostgreSQL
        /// `ALTER TYPE ... ADD VALUE ... BEFORE/AFTER`).
        inserts: Vec<EnumInsert>,
    },
    /// A domain changed only in its default and/or CHECK constraints:
    /// reachable with `ALTER DOMAIN`, which (unlike `DROP TYPE`) works
    /// while columns use the domain.
    AlterDomain {
        /// Schema name.
        schema: String,
        /// Domain name.
        name: String,
        /// New default when it was added or changed.
        set_default: Option<String>,
        /// True when the default was removed.
        drop_default: bool,
        /// CHECK constraints to drop (removed or changed), by name.
        drop_checks: Vec<String>,
        /// CHECK constraints to add (new or changed).
        add_checks: Vec<crate::model::DomainConstraint>,
    },
    /// An enum lost a value (or was reordered) while columns still use it.
    /// PostgreSQL cannot drop the old type until those columns are rewritten.
    ReplaceEnumInPlace {
        /// Desired replacement type.
        pg_type: crate::model::PgType,
        /// Temporary name for the old type during the rewrite.
        old_name: String,
        /// `(table_schema, table, column)` dependent columns to rewrite.
        columns: Vec<(String, String, String)>,
    },
    /// A type changed in a way that requires drop + recreate.
    ReplaceType {
        /// The replacement type.
        pg_type: crate::model::PgType,
    },
    /// A standalone sequence was created or differs and must be altered.
    UpsertSequence {
        /// The desired sequence state.
        sequence: crate::model::Sequence,
        /// Whether the sequence is new.
        create: bool,
    },
    /// A standalone sequence exists only in the source.
    DropSequence {
        /// Schema name.
        schema: String,
        /// Sequence name.
        name: String,
    },
    /// A view/materialized view exists only in the target.
    CreateView {
        /// The new view.
        view: crate::model::View,
    },
    /// A view/materialized view must be dropped (and possibly recreated).
    DropView {
        /// Schema name.
        schema: String,
        /// View name.
        name: String,
        /// Whether it is materialized.
        materialized: bool,
    },
    /// A routine was created, replaced or changed signature.
    UpsertRoutine {
        /// The desired routine.
        routine: crate::model::Routine,
        /// Whether a `CREATE` (rather than `CREATE OR REPLACE`) is required.
        create: bool,
    },
    /// A routine exists only in the source.
    DropRoutine {
        /// Schema name.
        schema: String,
        /// Routine name.
        name: String,
        /// Input signature.
        signature: String,
        /// Function or procedure.
        kind: crate::model::RoutineKind,
    },
    /// A trigger was created or changed.
    CreateTrigger {
        /// The new trigger.
        trigger: crate::model::Trigger,
    },
    /// A trigger exists only in the source or must be recreated.
    DropTrigger {
        /// Schema name.
        schema: String,
        /// Relation name.
        table: String,
        /// Trigger name.
        name: String,
    },
    /// A policy was created or changed.
    CreatePolicy {
        /// The new policy.
        policy: crate::model::Policy,
    },
    /// A policy exists only in the source or must be recreated.
    DropPolicy {
        /// Schema name.
        schema: String,
        /// Table name.
        table: String,
        /// Policy name.
        name: String,
    },
    /// Table RLS flags changed.
    SetTableRls {
        /// Schema name.
        schema: String,
        /// Table name.
        table: String,
        /// Desired `ENABLE`/`DISABLE` state.
        enabled: bool,
        /// Desired `FORCE` state.
        forced: bool,
    },
    /// A comment must be set.
    SetComment {
        /// Object reference.
        object: crate::model::ObjectRef,
        /// Comment text.
        text: String,
    },
    /// A comment must be removed.
    DropComment {
        /// Object reference.
        object: crate::model::ObjectRef,
    },
    /// A privilege grant must be applied.
    SetGrant {
        /// Desired grant.
        grant: crate::model::Grant,
    },
    /// A privilege grant must be revoked.
    DropGrant {
        /// Object reference.
        object: crate::model::ObjectRef,
        /// Grantee.
        grantee: String,
        /// Privileges to revoke.
        privileges: std::collections::BTreeSet<String>,
    },
    /// A partition was created or changed.
    CreatePartition {
        /// The partition.
        partition: crate::model::Partition,
    },
    /// A partition table exists only in the source.
    DropPartition {
        /// Schema name.
        schema: String,
        /// Partition name.
        name: String,
    },
    /// The partition table survives, but changes parent or becomes standalone.
    DetachPartition {
        /// The original partition and its parent.
        partition: crate::model::Partition,
    },
    /// A table became (or stopped being) partitioned.
    SetPartitioning {
        /// Schema name.
        schema: String,
        /// Table name.
        table: String,
    },
}

/// One `ALTER TYPE ... ADD VALUE ... BEFORE/AFTER` insertion. Exactly one
/// neighbour is set; when neither is set the value is appended.
#[derive(Debug, Clone)]
pub(crate) struct EnumInsert {
    /// New label.
    pub value: String,
    /// Insert before this (already existing) label.
    pub before: Option<String>,
    /// Insert after this (already existing) label.
    pub after: Option<String>,
}

/// One granular table alteration.
#[derive(Debug, Clone)]
pub(crate) enum AlterChange {
    /// `DROP CONSTRAINT`.
    DropConstraint {
        /// Constraint name.
        name: String,
    },
    /// `DROP COLUMN`.
    DropColumn {
        /// Column name.
        name: String,
    },
    /// `ALTER COLUMN ... TYPE` (with the source-side default, so the
    /// planner can drop it first and re-apply it after, the `pg_dump`
    /// pattern).
    AlterColumnType {
        /// Column name.
        column: String,
        /// Old canonical type (decides whether a `USING` cast is needed).
        from_type: String,
        /// New canonical type.
        data_type: String,
        /// New collation (replaces the old outright; `None` = type
        /// default).
        collation: Option<String>,
        /// Default on the source side, if any (re-applied afterwards).
        from_default: Option<String>,
        /// Default on the target side, if any.
        to_default: Option<String>,
    },
    /// `ALTER COLUMN ... SET DEFAULT` / `DROP DEFAULT` (type unchanged).
    SetDefault {
        /// Column name.
        column: String,
        /// Normalised expression.
        expr: String,
    },
    /// See [`AlterChange::SetDefault`].
    DropDefault {
        /// Column name.
        column: String,
    },
    /// `ALTER COLUMN ... SET NOT NULL`.
    SetNotNull {
        /// Column name.
        column: String,
    },
    /// `ALTER COLUMN ... DROP NOT NULL`.
    DropNotNull {
        /// Column name.
        column: String,
    },
    /// `ALTER COLUMN ... SET STORAGE` (`None` is `SET STORAGE DEFAULT`).
    SetStorage {
        /// Column name.
        column: String,
        /// Desired storage mode, or the type's default.
        storage: Option<crate::model::ColumnStorage>,
    },
    /// `ALTER COLUMN ... ADD GENERATED ... AS IDENTITY`.
    AddIdentity {
        /// Column name.
        column: String,
        /// Identity specification.
        identity: crate::model::Identity,
    },
    /// `ALTER COLUMN ... DROP IDENTITY`.
    DropIdentity {
        /// Column name.
        column: String,
    },
    /// `ALTER COLUMN ... SET GENERATED {ALWAYS|BY DEFAULT}`.
    SetGeneratedKind {
        /// Column name.
        column: String,
        /// New identity kind.
        kind: crate::model::IdentityKind,
    },
    /// `ALTER COLUMN ... SET <option>` for each changed sequence option.
    SetSequenceOption {
        /// Column name.
        column: String,
        /// The changed option.
        option: crate::sql::alter_table::SeqOption,
    },
    /// `ADD COLUMN` (including the re-added side of a generated-column
    /// expression change, which PostgreSQL below 17 cannot alter in
    /// place).
    AddColumn {
        /// The column.
        column: Column,
    },
    /// `ADD CONSTRAINT`.
    AddConstraint {
        /// The constraint.
        constraint: Constraint,
    },
    /// `VALIDATE CONSTRAINT` (target is valid, source is `NOT VALID`).
    ValidateConstraint {
        /// Constraint name.
        name: String,
    },
    /// `ALTER CONSTRAINT ... DEFERRABLE ...` (foreign keys only).
    AlterConstraintDeferrable {
        /// Constraint name.
        name: String,
        /// New deferrability.
        deferrable: Option<Deferrable>,
    },
}

/// Diffs two catalogs.
pub(crate) fn diff(from: &Catalog, to: &Catalog) -> Vec<Change> {
    let mut changes = Vec::new();

    // Schemas (the ambient public schema is never created or dropped).
    for schema in to.schemas.keys() {
        if schema != PUBLIC_SCHEMA && !from.schemas.contains_key(schema) {
            changes.push(Change::CreateSchema {
                name: schema.clone(),
            });
        }
    }
    for schema in from.schemas.keys() {
        if schema != PUBLIC_SCHEMA && !to.schemas.contains_key(schema) {
            changes.push(Change::DropSchema {
                name: schema.clone(),
            });
        }
    }

    // Extensions: keyed by name; a WITH SCHEMA difference recreates the
    // extension.
    for (name, extension) in &to.extensions {
        match from.extensions.get(name) {
            None => changes.push(Change::CreateExtension {
                extension: extension.clone(),
            }),
            Some(old) if old != extension => {
                changes.push(Change::DropExtension { name: name.clone() });
                changes.push(Change::CreateExtension {
                    extension: extension.clone(),
                });
            }
            Some(_) => {}
        }
    }
    for name in from.extensions.keys() {
        if !to.extensions.contains_key(name) {
            changes.push(Change::DropExtension { name: name.clone() });
        }
    }

    // Tables (and, folded in, their columns and constraints).
    let dropped_tables: Vec<(String, String)> = from
        .tables
        .keys()
        .filter(|k| !to.tables.contains_key(k))
        .cloned()
        .collect();
    for (schema, name) in &dropped_tables {
        // A partition's table entry dies with its Partition change.
        if from
            .tables
            .get(&(schema.clone(), name.clone()))
            .is_some_and(|t| t.partition_of.is_some())
        {
            continue;
        }
        changes.push(Change::DropTable {
            schema: schema.clone(),
            name: name.clone(),
        });
    }
    for table in to.tables.values() {
        // Partitions are created by their Partition change, not as plain
        // tables (PostgreSQL's `CREATE TABLE ... PARTITION OF`).
        if table.partition_of.is_some() {
            continue;
        }
        match from.table(&table.schema, &table.name) {
            None => changes.push(Change::CreateTable {
                table: table.clone(),
            }),
            Some(old) => {
                let actions = diff_table(old, table);
                if !actions.is_empty() {
                    changes.push(Change::AlterTable {
                        schema: table.schema.clone(),
                        name: table.name.clone(),
                        actions,
                    });
                }
            }
        }
    }

    // Indexes: an index of a dropped table dies with the table (a
    // separate DROP INDEX would be redundant and even invalid after the
    // table is gone). An index that keeps its name but changes its
    // definition (columns/expressions, predicate, method, uniqueness,
    // INCLUDE, opclass, collation, NULLS [NOT] DISTINCT, ...) is a
    // different object in PostgreSQL's catalog: it must be dropped and
    // recreated (PostgreSQL docs, CREATE INDEX / DROP INDEX).
    //
    // An index on a materialized view also dies with it (item 8): when the
    // view is dropped or recreated, its indexes get no DROP INDEX, and the
    // ones the target keeps are created again after the new view.
    let recreated_views = views_to_recreate(from, to);
    let relation_gone = |schema: &str, relation: &str| {
        let key = (schema.to_owned(), relation.to_owned());
        dropped_tables.contains(&key)
            || (from.views.contains_key(&key)
                && (recreated_views.contains(&key) || !to.views.contains_key(&key)))
    };
    for index in to.indexes.values() {
        let key = (index.schema.clone(), index.name.clone());
        if dropped_tables.contains(&(index.table_schema.clone(), index.table.clone())) {
            continue;
        }
        if !relation_gone(&index.table_schema, &index.table)
            && from
                .indexes
                .get(&key)
                .is_some_and(|old| index_definition_eq(old, index))
        {
            continue;
        }
        changes.push(Change::CreateIndex {
            index: index.clone(),
        });
    }
    for (schema, name) in from.indexes.keys() {
        let old = &from.indexes[&(schema.clone(), name.clone())];
        let table_dropped = relation_gone(&old.table_schema, &old.table);
        let unchanged = to
            .indexes
            .get(&(schema.clone(), name.clone()))
            .is_some_and(|new| index_definition_eq(old, new));
        if table_dropped || unchanged {
            continue;
        }
        changes.push(Change::DropIndex {
            schema: schema.clone(),
            name: name.clone(),
        });
    }

    diff_objects(from, to, &recreated_views, &mut changes);

    changes
}

/// Compares two indexes by their *definition*. `concurrent` is a build
/// instruction, not catalog state (PostgreSQL has no flag recording how an
/// index was built), so it is deliberately excluded.
fn index_definition_eq(a: &Index, b: &Index) -> bool {
    let mut a = a.clone();
    let mut b = b.clone();
    a.concurrent = false;
    b.concurrent = false;
    a == b
}

/// Views dropped and recreated by the plan (their definition changes, they
/// read a table whose column type changes, or they read such a view).
fn views_to_recreate(from: &Catalog, to: &Catalog) -> BTreeSet<(String, String)> {
    // Tables whose column type/collation changed. A view reading such a
    // table caches the column's type in its stored target list, so it must
    // be dropped and recreated around the ALTER COLUMN ... TYPE statement.
    let mut changed_tables: BTreeSet<(String, String)> = BTreeSet::new();
    for ((schema, name), target) in &to.tables {
        let Some(source) = from.tables.get(&(schema.clone(), name.clone())) else {
            continue;
        };
        for column in &target.columns {
            if let Some(old) = source.column(&column.name)
                && (old.data_type != column.data_type || old.collation != column.collation)
            {
                changed_tables.insert((schema.clone(), name.clone()));
                break;
            }
        }
    }
    // Views that must be dropped around a schema change: views whose own
    // definition changes, views reading a changed table, and — transitively
    // — every view reading one of those views. PostgreSQL records a real
    // dependency for view-on-view reads (including materialized views), so
    // a dependent view blocks DROP VIEW of its source.
    let dropped_routines: BTreeSet<_> = from
        .routines
        .iter()
        .filter(|(key, source)| {
            to.routines
                .get(key)
                .is_none_or(|target| routine_needs_recreate(source, target))
        })
        .map(|((schema, name, _), _)| (schema.clone(), name.clone()))
        .collect();

    let mut readers: BTreeMap<_, Vec<_>> = BTreeMap::new();
    let mut recreate_views = BTreeSet::new();
    let mut pending = VecDeque::new();
    for (key, view) in &from.views {
        let relations = view.referenced_relations();
        if to
            .views
            .get(key)
            .is_none_or(|target| !same_view_definition(view, target))
            || relations
                .iter()
                .any(|relation| changed_tables.contains(relation))
            || (!dropped_routines.is_empty()
                && !view.referenced_routines().is_disjoint(&dropped_routines))
        {
            recreate_views.insert(key.clone());
            pending.push_back(key);
        }
        for relation in relations {
            readers.entry(relation).or_default().push(key);
        }
    }
    while let Some(key) = pending.pop_front() {
        for &reader in readers.get(key).into_iter().flatten() {
            if recreate_views.insert(reader.clone()) {
                pending.push_back(reader);
            }
        }
    }
    recreate_views
}

/// Diffs the object collections other than schemas, extensions, tables and indexes.
fn diff_objects(
    from: &Catalog,
    to: &Catalog,
    recreate_views: &BTreeSet<(String, String)>,
    changes: &mut Vec<Change>,
) {
    // ---- Types -----------------------------------------------------------
    for (key, target) in &to.types {
        match from.types.get(key) {
            None => changes.push(Change::CreateType {
                pg_type: target.clone(),
            }),
            Some(source) => diff_type(from, key, source, target, changes),
        }
    }
    for key in from.types.keys() {
        if !to.types.contains_key(key) {
            changes.push(Change::DropType {
                schema: key.0.clone(),
                name: key.1.clone(),
            });
        }
    }

    // ---- Sequences -------------------------------------------------------
    for (key, target) in &to.sequences {
        match from.sequences.get(key) {
            None => changes.push(Change::UpsertSequence {
                sequence: target.clone(),
                create: true,
            }),
            Some(source) if source != target => changes.push(Change::UpsertSequence {
                sequence: target.clone(),
                create: false,
            }),
            Some(_) => {}
        }
    }
    for key in from.sequences.keys() {
        if !to.sequences.contains_key(key) {
            changes.push(Change::DropSequence {
                schema: key.0.clone(),
                name: key.1.clone(),
            });
        }
    }

    // ---- Views -----------------------------------------------------------
    diff_views(from, to, recreate_views, changes);

    // ---- Routines --------------------------------------------------------
    // Routines that must be dropped and recreated lose their comments and
    // privileges with the old object; those are re-emitted below.
    let mut recreated_routines: BTreeSet<String> = BTreeSet::new();
    for (key, target) in &to.routines {
        match from.routines.get(key) {
            None => changes.push(Change::UpsertRoutine {
                routine: target.clone(),
                create: true,
            }),
            Some(source) if source != target && routine_needs_recreate(source, target) => {
                changes.push(Change::DropRoutine {
                    schema: key.0.clone(),
                    name: key.1.clone(),
                    signature: key.2.clone(),
                    kind: source.kind,
                });
                changes.push(Change::UpsertRoutine {
                    routine: target.clone(),
                    create: true,
                });
                recreated_routines.insert(crate::model::routine_ref_name(
                    &key.0,
                    &key.1,
                    std::slice::from_ref(&key.2),
                ));
            }
            Some(source) if source != target => changes.push(Change::UpsertRoutine {
                routine: target.clone(),
                create: false,
            }),
            Some(_) => {}
        }
    }
    let recreated = |object: &crate::model::ObjectRef| {
        use crate::model::ObjectKind::{Function, MaterializedView, Procedure, Table, View};
        match object.kind {
            Function | Procedure => recreated_routines.contains(&object.name),
            Table | View | MaterializedView => {
                object.name.split_once('.').is_some_and(|(schema, name)| {
                    recreate_views.contains(&(schema.to_owned(), name.to_owned()))
                })
            }
            _ => false,
        }
    };
    for (key, source) in &from.routines {
        if !to.routines.contains_key(key) {
            changes.push(Change::DropRoutine {
                schema: key.0.clone(),
                name: key.1.clone(),
                signature: key.2.clone(),
                kind: source.kind,
            });
        }
    }

    // ---- Triggers --------------------------------------------------------
    for (key, target) in &to.triggers {
        match from.triggers.get(key) {
            None => changes.push(Change::CreateTrigger {
                trigger: target.clone(),
            }),
            Some(source) if source != target => {
                changes.push(Change::DropTrigger {
                    schema: key.0.clone(),
                    table: key.1.clone(),
                    name: key.2.clone(),
                });
                changes.push(Change::CreateTrigger {
                    trigger: target.clone(),
                });
            }
            Some(_) => {}
        }
    }
    for key in from.triggers.keys() {
        if !to.triggers.contains_key(key) {
            changes.push(Change::DropTrigger {
                schema: key.0.clone(),
                table: key.1.clone(),
                name: key.2.clone(),
            });
        }
    }

    // ---- Policies + RLS --------------------------------------------------
    for (key, target) in &to.policies {
        match from.policies.get(key) {
            None => changes.push(Change::CreatePolicy {
                policy: target.clone(),
            }),
            Some(source) if source != target => {
                changes.push(Change::DropPolicy {
                    schema: key.0.clone(),
                    table: key.1.clone(),
                    name: key.2.clone(),
                });
                changes.push(Change::CreatePolicy {
                    policy: target.clone(),
                });
            }
            Some(_) => {}
        }
    }
    for key in from.policies.keys() {
        if !to.policies.contains_key(key) {
            changes.push(Change::DropPolicy {
                schema: key.0.clone(),
                table: key.1.clone(),
                name: key.2.clone(),
            });
        }
    }
    for ((schema, name), target) in &to.tables {
        if let Some(source) = from.tables.get(&(schema.clone(), name.clone()))
            && (source.rls_enabled != target.rls_enabled || source.rls_forced != target.rls_forced)
        {
            changes.push(Change::SetTableRls {
                schema: schema.clone(),
                table: name.clone(),
                enabled: target.rls_enabled,
                forced: target.rls_forced,
            });
        }
    }

    // ---- Comments --------------------------------------------------------
    for (object, text) in &to.comments {
        match from.comments.get(object) {
            Some(old) if old == text && !recreated(object) => {}
            _ => changes.push(Change::SetComment {
                object: object.clone(),
                text: text.clone(),
            }),
        }
    }
    for object in from.comments.keys() {
        if !recreated(object) && !to.comments.contains_key(object) {
            changes.push(Change::DropComment {
                object: object.clone(),
            });
        }
    }

    // ---- Grants ----------------------------------------------------------
    for (key, target) in &to.grants {
        match from.grants.get(key).filter(|_| !recreated(&key.0)) {
            None => changes.push(Change::SetGrant {
                grant: target.clone(),
            }),
            Some(source) if source != target => {
                let removed: std::collections::BTreeSet<String> = source
                    .privileges
                    .difference(&target.privileges)
                    .cloned()
                    .collect();
                if !removed.is_empty() {
                    changes.push(Change::DropGrant {
                        object: key.0.clone(),
                        grantee: key.1.clone(),
                        privileges: removed,
                    });
                }
                changes.push(Change::SetGrant {
                    grant: target.clone(),
                });
            }
            Some(_) => {}
        }
    }
    for (key, source) in &from.grants {
        if !recreated(&key.0) && !to.grants.contains_key(key) {
            changes.push(Change::DropGrant {
                object: key.0.clone(),
                grantee: key.1.clone(),
                privileges: source.privileges.clone(),
            });
        }
    }

    // ---- Partitioning ----------------------------------------------------
    for ((schema, name), target) in &to.tables {
        if let Some(source) = from.tables.get(&(schema.clone(), name.clone()))
            && source.partition != target.partition
        {
            changes.push(Change::SetPartitioning {
                schema: schema.clone(),
                table: name.clone(),
            });
        }
    }
    for (key, target) in &to.partitions {
        match from.partitions.get(key) {
            None => changes.push(Change::CreatePartition {
                partition: target.clone(),
            }),
            Some(source) if source != target => {
                changes.push(Change::DetachPartition {
                    partition: source.clone(),
                });
                changes.push(Change::CreatePartition {
                    partition: target.clone(),
                });
            }
            Some(_) => {}
        }
    }
    for (key, source) in &from.partitions {
        if !to.partitions.contains_key(key) {
            if to.tables.contains_key(key) {
                changes.push(Change::DetachPartition {
                    partition: source.clone(),
                });
            } else {
                changes.push(Change::DropPartition {
                    schema: key.0.clone(),
                    name: key.1.clone(),
                });
            }
        }
    }
}

fn diff_type(
    catalog: &Catalog,
    key: &(String, String),
    source: &crate::model::PgType,
    target: &crate::model::PgType,
    changes: &mut Vec<Change>,
) {
    if source.kind == target.kind {
        return;
    }
    if let Some(change) = alter_domain(key, &source.kind, &target.kind) {
        changes.push(change);
        return;
    }
    if let (PgTypeKind::Enum { values: from }, PgTypeKind::Enum { values: to }) =
        (&source.kind, &target.kind)
    {
        // A pure append keeps the existing stable ALTER statement shape.
        let prefix = from.len() <= to.len() && from.iter().zip(to).all(|(a, b)| a == b);
        if prefix {
            changes.push(Change::AlterEnum {
                schema: key.0.clone(),
                name: key.1.clone(),
                append: to[from.len()..].to_vec(),
                renames: Vec::new(),
                inserts: Vec::new(),
            });
            return;
        }
        let same_len = from.len() == to.len() && from.iter().zip(to).all(|(a, b)| a != b) && {
            let mut unique = std::collections::BTreeSet::new();
            to.iter().all(|v| unique.insert(v))
        };
        if same_len {
            changes.push(Change::AlterEnum {
                schema: key.0.clone(),
                name: key.1.clone(),
                append: Vec::new(),
                renames: from
                    .iter()
                    .zip(to)
                    .map(|(a, b)| (a.clone(), b.clone()))
                    .collect(),
                inserts: Vec::new(),
            });
            return;
        }
        // `from` being a subsequence of `to` means the target is reachable
        // purely by insertions. Anchor each new label to an *original*
        // neighbour so every BEFORE/AFTER target exists when it executes.
        let mut cursor = 0usize;
        for value in to {
            if from.get(cursor).is_some_and(|v| v == value) {
                cursor += 1;
            }
        }
        if cursor == from.len() {
            cursor = 0;
            let mut inserts = Vec::new();
            for (position, value) in to.iter().enumerate() {
                if from.get(cursor).is_some_and(|v| v == value) {
                    cursor += 1;
                    continue;
                }
                let before = from.get(cursor).cloned();
                let after = if before.is_none() && cursor > 0 {
                    from.get(cursor - 1).cloned()
                } else {
                    None
                };
                debug_assert!(
                    before.is_some() || after.is_some() || from.is_empty() || position == 0
                );
                inserts.push(EnumInsert {
                    value: value.clone(),
                    before,
                    after,
                });
            }
            changes.push(Change::AlterEnum {
                schema: key.0.clone(),
                name: key.1.clone(),
                append: Vec::new(),
                renames: Vec::new(),
                inserts,
            });
            return;
        }
        // Removals/reordering cannot be done with ALTER TYPE. When columns
        // use the type, DROP TYPE is refused by PostgreSQL until those
        // columns are rewritten through the type's text representation.
        let columns = dependent_columns(&key.0, &key.1, catalog);
        if !columns.is_empty() {
            changes.push(Change::ReplaceEnumInPlace {
                pg_type: target.clone(),
                old_name: format!("{}_old", key.1),
                columns,
            });
            return;
        }
    }
    changes.push(Change::ReplaceType {
        pg_type: target.clone(),
    });
}

/// True when `CREATE OR REPLACE` cannot turn `source` into `target` and the
/// routine has to be dropped and created again.
///
/// PostgreSQL docs, CREATE FUNCTION: "CREATE OR REPLACE FUNCTION will not
/// let you change the return type of an existing function ... (When using
/// OUT parameters, that means you cannot change the types of any OUT
/// parameters except by dropping the function.)"; the server also refuses
/// to rename an input parameter or remove a parameter default, and to turn
/// a function into a procedure or back ("cannot change routine kind").
fn routine_needs_recreate(source: &crate::model::Routine, target: &crate::model::Routine) -> bool {
    if source.kind != target.kind
        || source.return_type != target.return_type
        || source.returns_setof != target.returns_setof
        || source.return_table != target.return_table
    {
        return true;
    }
    let outputs = |routine: &crate::model::Routine| -> Vec<String> {
        routine
            .args
            .iter()
            .filter(|arg| {
                matches!(
                    arg.mode,
                    crate::model::ArgMode::Out | crate::model::ArgMode::InOut
                )
            })
            .map(|arg| arg.data_type.clone())
            .collect()
    };
    if outputs(source) != outputs(target) {
        return true;
    }
    let inputs = |routine: &crate::model::Routine| -> Vec<(Option<String>, bool)> {
        routine
            .args
            .iter()
            .filter(|arg| arg.mode.is_input())
            .map(|arg| (arg.name.clone(), arg.default.is_some()))
            .collect()
    };
    inputs(source).iter().zip(inputs(target)).any(
        |((old_name, old_default), (new_name, new_default))| {
            (old_name.is_some() && *old_name != new_name) || (*old_default && !new_default)
        },
    )
}

/// Plans an in-place `ALTER DOMAIN` when only the default and CHECK
/// constraints differ. Base type, collation and NOT NULL changes keep the
/// drop-and-recreate path: a base type cannot be changed by ALTER DOMAIN at
/// all (PostgreSQL docs, ALTER DOMAIN), and NOT NULL naming differs across
/// supported servers.
fn alter_domain(
    key: &(String, String),
    source: &PgTypeKind,
    target: &PgTypeKind,
) -> Option<Change> {
    use crate::model::DomainConstraintKind;
    let (
        PgTypeKind::Domain {
            base_type: from_base,
            collation: from_collation,
            default: from_default,
            constraints: from_constraints,
        },
        PgTypeKind::Domain {
            base_type: to_base,
            collation: to_collation,
            default: to_default,
            constraints: to_constraints,
        },
    ) = (source, target)
    else {
        return None;
    };
    let not_null = |constraints: &[crate::model::DomainConstraint]| -> Vec<String> {
        constraints
            .iter()
            .filter(|c| matches!(c.kind, DomainConstraintKind::NotNull))
            .map(|c| c.name.clone())
            .collect()
    };
    if from_base != to_base
        || from_collation != to_collation
        || not_null(from_constraints) != not_null(to_constraints)
    {
        return None;
    }
    let checks = |constraints: &[crate::model::DomainConstraint]| {
        constraints
            .iter()
            .filter(|c| matches!(c.kind, DomainConstraintKind::Check { .. }))
            .cloned()
            .collect::<Vec<_>>()
    };
    let (from_checks, to_checks) = (checks(from_constraints), checks(to_constraints));
    let drop_checks = from_checks
        .iter()
        .filter(|old| !to_checks.contains(old))
        .map(|old| old.name.clone())
        .collect();
    let add_checks = to_checks
        .iter()
        .filter(|new| !from_checks.contains(new))
        .cloned()
        .collect();
    Some(Change::AlterDomain {
        schema: key.0.clone(),
        name: key.1.clone(),
        set_default: to_default.clone().filter(|_| from_default != to_default),
        drop_default: from_default.is_some() && to_default.is_none(),
        drop_checks,
        add_checks,
    })
}

/// Finds columns of every table in `from` whose type is the enum named by
/// `(schema, name)`. Returns `(table_schema, table, column)` triples.
fn dependent_columns(schema: &str, name: &str, from: &Catalog) -> Vec<(String, String, String)> {
    let qualified = format!("{schema}.{name}");
    let mut out = Vec::new();
    for ((table_schema, table_name), table) in &from.tables {
        for column in &table.columns {
            let data_type = column.data_type.as_str();
            if data_type == name
                || data_type == qualified
                || (schema == PUBLIC_SCHEMA && data_type == format!("public.{name}"))
            {
                out.push((
                    table_schema.clone(),
                    table_name.clone(),
                    column.name.clone(),
                ));
            }
        }
    }
    out.sort();
    out
}

fn diff_views(
    from: &Catalog,
    to: &Catalog,
    recreate: &BTreeSet<(String, String)>,
    changes: &mut Vec<Change>,
) {
    for (key, target) in &to.views {
        match from.views.get(key) {
            None => changes.push(Change::CreateView {
                view: target.clone(),
            }),
            Some(source) if !same_view_definition(source, target) || recreate.contains(key) => {
                changes.push(Change::DropView {
                    schema: key.0.clone(),
                    name: key.1.clone(),
                    materialized: source.materialized,
                });
                changes.push(Change::CreateView {
                    view: target.clone(),
                });
            }
            Some(_) => {}
        }
    }
    for (key, source) in &from.views {
        if !to.views.contains_key(key) {
            changes.push(Change::DropView {
                schema: key.0.clone(),
                name: key.1.clone(),
                materialized: source.materialized,
            });
        }
    }
}

/// Diffs two versions of the same table, producing granular changes.
fn diff_table(from: &Table, to: &Table) -> Vec<AlterChange> {
    let mut drops: Vec<AlterChange> = Vec::new();
    let mut alters: Vec<AlterChange> = Vec::new();
    let mut adds: Vec<AlterChange> = Vec::new();
    let mut validates: Vec<AlterChange> = Vec::new();
    let mut deferrables: Vec<AlterChange> = Vec::new();

    // Columns by name.
    let to_names: Vec<String> = to.columns.iter().map(|c| c.name.clone()).collect();

    for column in &from.columns {
        if !to_names.contains(&column.name) {
            drops.push(AlterChange::DropColumn {
                name: column.name.clone(),
            });
        }
    }
    for column in &to.columns {
        let Some(old) = from.columns.iter().find(|c| c.name == column.name) else {
            // A generated-expression change replaces the column (Postgres
            // below 17 has no in-place expression replacement; dropping
            // and re-adding is the portable sequence). The drop is
            // recorded on the old side, the add here.
            adds.push(AlterChange::AddColumn {
                column: column.clone(),
            });
            continue;
        };
        diff_column(old, column, &mut drops, &mut alters, &mut adds);
    }

    // Constraints by name.
    for constraint in &from.constraints {
        if !to.constraints.iter().any(|c| c.name == constraint.name) {
            drops.push(AlterChange::DropConstraint {
                name: constraint.name.clone(),
            });
        }
    }
    for constraint in &to.constraints {
        let Some(old) = from.constraints.iter().find(|c| c.name == constraint.name) else {
            adds.push(AlterChange::AddConstraint {
                constraint: constraint.clone(),
            });
            continue;
        };
        diff_constraint(
            old,
            constraint,
            &mut drops,
            &mut adds,
            &mut validates,
            &mut deferrables,
        );
    }

    // Fixed sub-order per table: constraint drops, column drops, column
    // alterations (name-sorted), column adds (name-sorted), constraint
    // adds (name-sorted), validations, deferrability changes.
    let mut out: Vec<AlterChange> = Vec::new();
    out.append(&mut drops_by_name(drops));
    alters.sort_by_key(alter_key);
    out.extend(alters);
    adds.sort_by_key(alter_key);
    out.extend(adds);
    out.extend(validates);
    out.extend(deferrables);
    out
}

/// Stable sort keys for the fixed sub-order inside a table's alterations.
fn alter_key(change: &AlterChange) -> (u8, String) {
    match change {
        AlterChange::DropConstraint { name } => (0, name.clone()),
        AlterChange::DropColumn { name } => (1, name.clone()),
        AlterChange::AddConstraint { constraint } => (5, constraint.name.clone()),
        AlterChange::AddColumn { column } => (4, column.name.clone()),
        AlterChange::AlterColumnType { column, .. } => (2, column.clone()),
        AlterChange::SetDefault { column, .. } | AlterChange::DropDefault { column } => {
            (2, column.clone())
        }
        AlterChange::SetNotNull { column }
        | AlterChange::DropNotNull { column }
        | AlterChange::SetStorage { column, .. } => (2, column.clone()),
        AlterChange::AddIdentity { column, .. }
        | AlterChange::DropIdentity { column }
        | AlterChange::SetGeneratedKind { column, .. }
        | AlterChange::SetSequenceOption { column, .. } => (2, column.clone()),
        AlterChange::ValidateConstraint { name } => (6, name.clone()),
        AlterChange::AlterConstraintDeferrable { name, .. } => (7, name.clone()),
    }
}

fn drops_by_name(drops: Vec<AlterChange>) -> Vec<AlterChange> {
    let mut sorted = drops;
    sorted.sort_by_key(alter_key);
    sorted
}

/// Diffs one column (both sides exist).
fn diff_column(
    from: &Column,
    to: &Column,
    drops: &mut Vec<AlterChange>,
    alters: &mut Vec<AlterChange>,
    adds: &mut Vec<AlterChange>,
) {
    // Generated-expression change: replace the column (portable across
    // PostgreSQL 13-18; see the planner notes in docs/parser.md).
    let generated_changed = match (&from.generated, &to.generated) {
        (Some(a), Some(b)) => a.expr != b.expr,
        (None, None) => false,
        _ => true,
    };
    if generated_changed {
        drops.push(AlterChange::DropColumn {
            name: from.name.clone(),
        });
        adds.push(AlterChange::AddColumn { column: to.clone() });
        return;
    }

    if from.data_type != to.data_type || from.collation != to.collation {
        alters.push(AlterChange::AlterColumnType {
            column: to.name.clone(),
            from_type: from.data_type.clone(),
            data_type: to.data_type.clone(),
            collation: to.collation.clone(),
            from_default: from.default.clone(),
            to_default: to.default.clone(),
        });
    } else if from.default != to.default {
        match &to.default {
            Some(expr) => alters.push(AlterChange::SetDefault {
                column: to.name.clone(),
                expr: expr.clone(),
            }),
            None => alters.push(AlterChange::DropDefault {
                column: to.name.clone(),
            }),
        }
    }
    // PostgreSQL requires the column to be NOT NULL before identity can be
    // added, but forbids DROP NOT NULL while the column is still an identity
    // column. Order the two changes accordingly so both directions execute
    // on PostgreSQL 13–18.
    let dropping_identity = from.identity.is_some() && to.identity.is_none();
    let not_null_change = (from.not_null != to.not_null).then(|| {
        if to.not_null {
            AlterChange::SetNotNull {
                column: to.name.clone(),
            }
        } else {
            AlterChange::DropNotNull {
                column: to.name.clone(),
            }
        }
    });
    if dropping_identity {
        diff_identity(from, to, alters);
        if let Some(change) = not_null_change {
            alters.push(change);
        }
    } else {
        if let Some(change) = not_null_change {
            alters.push(change);
        }
        diff_identity(from, to, alters);
    }
    if from.storage != to.storage {
        alters.push(AlterChange::SetStorage {
            column: to.name.clone(),
            storage: to.storage,
        });
    }
}

/// Diffs the identity specification of a column (both sides exist).
fn diff_identity(from: &Column, to: &Column, alters: &mut Vec<AlterChange>) {
    match (&from.identity, &to.identity) {
        (None, None) => {}
        (Some(_), None) => alters.push(AlterChange::DropIdentity {
            column: to.name.clone(),
        }),
        (None, Some(identity)) => alters.push(AlterChange::AddIdentity {
            column: to.name.clone(),
            identity: identity.clone(),
        }),
        (Some(old), Some(new)) => {
            use crate::sql::alter_table::SeqOption;
            if old.kind != new.kind {
                alters.push(AlterChange::SetGeneratedKind {
                    column: to.name.clone(),
                    kind: new.kind,
                });
            }
            let o = &old.options;
            let n = &new.options;
            if o.increment != n.increment {
                alters.push(AlterChange::SetSequenceOption {
                    column: to.name.clone(),
                    option: SeqOption::Increment(n.increment),
                });
            }
            if o.minvalue != n.minvalue {
                alters.push(AlterChange::SetSequenceOption {
                    column: to.name.clone(),
                    option: SeqOption::MinValue(n.minvalue),
                });
            }
            if o.maxvalue != n.maxvalue {
                alters.push(AlterChange::SetSequenceOption {
                    column: to.name.clone(),
                    option: SeqOption::MaxValue(n.maxvalue),
                });
            }
            if o.start != n.start {
                alters.push(AlterChange::SetSequenceOption {
                    column: to.name.clone(),
                    option: SeqOption::Start(n.start),
                });
            }
            if o.cache != n.cache {
                alters.push(AlterChange::SetSequenceOption {
                    column: to.name.clone(),
                    option: SeqOption::Cache(n.cache),
                });
            }
            if o.cycle != n.cycle {
                alters.push(AlterChange::SetSequenceOption {
                    column: to.name.clone(),
                    option: SeqOption::Cycle(n.cycle),
                });
            }
        }
    }
}

/// Diffs one constraint (both sides exist).
fn diff_constraint(
    from: &Constraint,
    to: &Constraint,
    drops: &mut Vec<AlterChange>,
    adds: &mut Vec<AlterChange>,
    validates: &mut Vec<AlterChange>,
    deferrables: &mut Vec<AlterChange>,
) {
    // NOT VALID -> VALID is a pure validation pass.
    if from.not_valid && !to.not_valid && from.kind == to.kind && from.deferrable == to.deferrable {
        validates.push(AlterChange::ValidateConstraint {
            name: to.name.clone(),
        });
        return;
    }
    // A deferrability change on a foreign key uses ALTER CONSTRAINT
    // (PostgreSQL docs, ALTER TABLE, ALTER CONSTRAINT).
    if from.kind == to.kind
        && !from.not_valid
        && !to.not_valid
        && from.deferrable != to.deferrable
        && matches!(to.kind, ConstraintKind::ForeignKey { .. })
    {
        deferrables.push(AlterChange::AlterConstraintDeferrable {
            name: to.name.clone(),
            deferrable: to.deferrable.clone(),
        });
        return;
    }
    if from.kind == to.kind && from.deferrable == to.deferrable && from.not_valid == to.not_valid {
        return;
    }
    // Everything else: drop and re-add (the re-add may carry NOT VALID,
    // which cannot be reached any other way).
    drops.push(AlterChange::DropConstraint {
        name: to.name.clone(),
    });
    adds.push(AlterChange::AddConstraint {
        constraint: to.clone(),
    });
}

/// Whether two views have the same definition. `WITH [NO] DATA` is left
/// out: it only says whether `CREATE MATERIALIZED VIEW` fills the view,
/// which is state rather than definition (`REFRESH MATERIALIZED VIEW`
/// changes it), and `pg_dump --schema-only` writes `WITH NO DATA` for every
/// materialized view (its data is a separate `REFRESH` entry), so counting
/// it would recreate every populated materialized view.
fn same_view_definition(a: &crate::model::View, b: &crate::model::View) -> bool {
    if a.with_data == b.with_data {
        return a == b;
    }
    let mut a = a.clone();
    a.with_data = b.with_data;
    a == *b
}
