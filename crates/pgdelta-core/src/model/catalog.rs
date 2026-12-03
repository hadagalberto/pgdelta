//! The normalised catalog, plus its schema and extension entries.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use serde_json::Value;

use super::constraint::ConstraintKind;
use super::index::Index;
use super::objects::{Grant, ObjectRef};
use super::partition::Partition;
use super::policy::Policy;
use super::routine::Routine;
use super::sequence::Sequence;
use super::table::Table;
use super::trigger::Trigger;
use super::types::PgType;
use super::view::View;

/// The schema that exists in every database and is never created or dropped.
pub const PUBLIC_SCHEMA: &str = "public";

/// Model spelling of the `PUBLIC` pseudo-role in grants (`GRANT ... TO
/// PUBLIC`). Both the SQL parser and live introspection (ACL entries for
/// grantee OID 0) produce exactly this string.
pub const PUBLIC_GRANTEE: &str = "PUBLIC";

/// A schema in the catalog.
///
/// `public` is ambient: it exists in every database and is never created
/// or dropped by generated plans. All other schemas are first-class
/// model entries that the planner creates/drops as needed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Schema {
    /// Schema name, folded per PostgreSQL rules.
    pub name: String,
}

/// An installed extension.
///
/// The model records the extension name and its optional `WITH SCHEMA`
/// target. `VERSION` and `CASCADE` clauses are accepted by the parser but
/// not modelled: version state is managed with `ALTER EXTENSION UPDATE`,
/// which is out of scope (see `docs/parser.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Extension {
    /// Extension name.
    pub name: String,
    /// Schema the extension is installed into (`WITH SCHEMA`), if specified.
    pub schema: Option<String>,
}

/// The normalised in-memory catalog model shared by all sources.
///
/// Lookups are keyed by `(schema, name)` pairs (routines, triggers and
/// policies add a third disambiguating key); iteration order follows the
/// `BTreeMap` ordering, which keeps every downstream output (plans, JSON
/// dumps, snapshots) deterministic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// All schemas referenced by the model (explicitly created, referenced
    /// by objects, or the ambient `public`).
    pub schemas: BTreeMap<String, Schema>,
    /// Installed extensions, by name.
    pub extensions: BTreeMap<String, Extension>,
    /// Tables, keyed by `(schema, table)`.
    pub tables: BTreeMap<(String, String), Table>,
    /// Standalone indexes, keyed by `(schema, index)`.
    pub indexes: BTreeMap<(String, String), Index>,
    /// User-defined types (enum, composite, domain, range).
    pub types: BTreeMap<(String, String), PgType>,
    /// Standalone sequences.
    pub sequences: BTreeMap<(String, String), Sequence>,
    /// Views and materialized views.
    pub views: BTreeMap<(String, String), View>,
    /// Functions/procedures, keyed by `(schema, name, input signature)`.
    pub routines: BTreeMap<(String, String, String), Routine>,
    /// Triggers, keyed by `(table schema, table, trigger name)`.
    pub triggers: BTreeMap<(String, String, String), Trigger>,
    /// RLS policies, keyed by `(table schema, table, policy name)`.
    pub policies: BTreeMap<(String, String, String), Policy>,
    /// Partitions, keyed by `(schema, partition name)`.
    pub partitions: BTreeMap<(String, String), Partition>,
    /// Comments, keyed by canonical object reference. Empty comments are
    /// never stored (PostgreSQL treats `''` and `NULL` as removal).
    pub comments: BTreeMap<ObjectRef, String>,
    /// Privilege grants, keyed by `(object, grantee)`.
    pub grants: BTreeMap<(ObjectRef, String), Grant>,
    /// Derived lookup of constraint names, used only while SQL is being
    /// applied (see [`ConstraintNameIndex`]).
    pub(crate) constraint_index: ConstraintNameIndex,
}

/// Constraint names per schema, so that the SQL ingester's name-collision
/// checks do not scan every table for every statement (that made ingestion
/// quadratic, improvement item 9).
///
/// It is derived state: equality and `Debug` ignore it, and it is trusted
/// only while `valid`. `apply_statements` builds it, keeps it current
/// across statements that cannot change another table's constraints, and
/// invalidates it around everything else and when it returns.
#[derive(Clone, Default)]
pub(crate) struct ConstraintNameIndex {
    valid: bool,
    /// `(schema, name)` to (constraints with that name, of which have a
    /// backing index: PRIMARY KEY, UNIQUE, EXCLUDE).
    names: HashMap<(String, String), (u32, u32)>,
}

impl PartialEq for ConstraintNameIndex {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ConstraintNameIndex {}

impl std::fmt::Debug for ConstraintNameIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConstraintNameIndex")
    }
}

impl ConstraintNameIndex {
    fn add(&mut self, table: &Table) {
        for constraint in &table.constraints {
            let entry = self
                .names
                .entry((table.schema.clone(), constraint.name.clone()))
                .or_default();
            entry.0 += 1;
            if has_backing_index(&constraint.kind) {
                entry.1 += 1;
            }
        }
    }

    fn lookup(&self, schema: &str, name: &str) -> Option<(u32, u32)> {
        if !self.valid {
            return None;
        }
        Some(
            self.names
                .get(&(schema.to_owned(), name.to_owned()))
                .copied()
                .unwrap_or_default(),
        )
    }
}

/// PRIMARY KEY, UNIQUE and EXCLUDE constraints own an index relation with
/// the constraint's name (PostgreSQL docs, CREATE TABLE).
fn has_backing_index(kind: &ConstraintKind) -> bool {
    matches!(
        kind,
        ConstraintKind::PrimaryKey { .. }
            | ConstraintKind::Unique { .. }
            | ConstraintKind::Exclusion { .. }
    )
}

impl Catalog {
    /// Creates an empty catalog.
    #[must_use]
    pub fn new() -> Self {
        Catalog::default()
    }

    /// Keeps only the objects of the selected schemas (`--schema`,
    /// `--exclude-schema`). An empty `include` selects every schema;
    /// `exclude` wins over `include`. Both sides of a diff must be filtered
    /// the same way, so objects outside the selection are neither created
    /// nor dropped.
    ///
    /// Extensions belong to the schema they were installed into (`public`
    /// when `WITH SCHEMA` is absent, the default `search_path`). Comments
    /// and grants follow the schema of their object.
    #[must_use]
    pub fn filter_schemas(&self, include: &[String], exclude: &[String]) -> Catalog {
        let keep = |schema: &str| {
            (include.is_empty() || include.iter().any(|s| s == schema))
                && !exclude.iter().any(|s| s == schema)
        };
        let object_schema = |object: &ObjectRef| -> String {
            if object.kind == super::objects::ObjectKind::Schema {
                object.name.clone()
            } else {
                object.name.split('.').next().unwrap_or_default().to_owned()
            }
        };
        let mut out = self.clone();
        out.drop_constraint_index();
        out.schemas.retain(|name, _| keep(name));
        out.extensions
            .retain(|_, e| keep(e.schema.as_deref().unwrap_or(PUBLIC_SCHEMA)));
        out.tables.retain(|(s, _), _| keep(s));
        out.indexes.retain(|(s, _), _| keep(s));
        out.types.retain(|(s, _), _| keep(s));
        out.sequences.retain(|(s, _), _| keep(s));
        out.views.retain(|(s, _), _| keep(s));
        out.routines.retain(|(s, _, _), _| keep(s));
        out.triggers.retain(|(s, _, _), _| keep(s));
        out.policies.retain(|(s, _, _), _| keep(s));
        out.partitions.retain(|(s, _), _| keep(s));
        out.comments
            .retain(|object, _| keep(&object_schema(object)));
        out.grants
            .retain(|(object, _), _| keep(&object_schema(object)));
        out
    }

    /// Registers a schema entry if it is not present yet. Used when a
    /// statement references a schema that was never explicitly created.
    pub fn ensure_schema(&mut self, schema: &str) {
        self.schemas.entry(schema.to_owned()).or_insert(Schema {
            name: schema.to_owned(),
        });
    }

    /// Returns the table `(schema, name)`, if present.
    #[must_use]
    pub fn table(&self, schema: &str, name: &str) -> Option<&Table> {
        self.tables.get(&(schema.to_owned(), name.to_owned()))
    }

    /// Returns a mutable reference to the table `(schema, name)`, if present.
    pub fn table_mut(&mut self, schema: &str, name: &str) -> Option<&mut Table> {
        self.tables.get_mut(&(schema.to_owned(), name.to_owned()))
    }

    /// Returns the index `(schema, name)`, if present.
    #[must_use]
    pub fn index(&self, schema: &str, name: &str) -> Option<&Index> {
        self.indexes.get(&(schema.to_owned(), name.to_owned()))
    }

    /// Returns every relation name (table, index, view, sequence or
    /// partition) currently in `schema`. PostgreSQL keeps all of these in
    /// the `pg_class` namespace, so they collide with each other.
    #[must_use]
    pub fn relation_names(&self, schema: &str) -> Vec<String> {
        let mut names: Vec<String> = self
            .tables
            .keys()
            .chain(self.indexes.keys())
            .chain(self.views.keys())
            .chain(self.sequences.keys())
            .chain(self.partitions.keys())
            .filter(|(s, _)| s == schema)
            .map(|(_, n)| n.clone())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Whether `name` is a relation in `schema` (the same set as
    /// [`Self::relation_names`]), by map lookups: ingestion calls this for
    /// every statement, and building the name list each time made it
    /// quadratic (improvement item 9).
    #[must_use]
    pub fn has_relation(&self, schema: &str, name: &str) -> bool {
        let key = (schema.to_owned(), name.to_owned());
        self.tables.contains_key(&key)
            || self.indexes.contains_key(&key)
            || self.views.contains_key(&key)
            || self.sequences.contains_key(&key)
            || self.partitions.contains_key(&key)
    }

    /// The tables of `schema`, in name order.
    pub fn tables_in<'a>(&'a self, schema: &'a str) -> impl Iterator<Item = &'a Table> + 'a {
        self.tables
            .range((schema.to_owned(), String::new())..)
            .take_while(move |((s, _), _)| s == schema)
            .map(|(_, table)| table)
    }

    /// Whether a table of `schema` has a constraint named `name` (see
    /// [`Self::constraint_names`]), without collecting the names.
    #[must_use]
    pub fn has_constraint(&self, schema: &str, name: &str) -> bool {
        if let Some((total, _)) = self.constraint_index.lookup(schema, name) {
            return total > 0;
        }
        self.tables_in(schema)
            .any(|table| table.constraints.iter().any(|c| c.name == name))
    }

    /// Whether a PRIMARY KEY, UNIQUE or EXCLUDE constraint of `schema` is
    /// named `name`: its backing index is a relation with that name.
    #[must_use]
    pub fn has_index_backed_constraint(&self, schema: &str, name: &str) -> bool {
        if let Some((_, backed)) = self.constraint_index.lookup(schema, name) {
            return backed > 0;
        }
        self.tables_in(schema).any(|table| {
            table
                .constraints
                .iter()
                .any(|c| c.name == name && has_backing_index(&c.kind))
        })
    }

    /// Builds the constraint-name index from the current tables.
    pub(crate) fn index_constraint_names(&mut self) {
        let mut index = ConstraintNameIndex {
            valid: true,
            names: HashMap::new(),
        };
        for table in self.tables.values() {
            index.add(table);
        }
        self.constraint_index = index;
    }

    /// Adds the constraints of a table that was just created to a valid
    /// index (a no-op on an invalid one).
    pub(crate) fn index_new_table(&mut self, schema: &str, name: &str) {
        if !self.constraint_index.valid {
            return;
        }
        let key = (schema.to_owned(), name.to_owned());
        match self.tables.get(&key) {
            Some(table) => self.constraint_index.add(table),
            None => self.drop_constraint_index(),
        }
    }

    /// Marks the constraint-name index stale and frees it.
    pub(crate) fn drop_constraint_index(&mut self) {
        self.constraint_index = ConstraintNameIndex::default();
    }

    /// Whether the constraint-name index is current.
    pub(crate) fn constraint_index_is_valid(&self) -> bool {
        self.constraint_index.valid
    }

    /// Returns every constraint name currently in `schema` (PostgreSQL
    /// auto-generated constraint names are unique per schema namespace, and
    /// `ChooseConstraintName` checks them schema-wide — see `naming.rs`).
    #[must_use]
    pub fn constraint_names(&self, schema: &str) -> Vec<String> {
        self.tables
            .iter()
            .filter(|((s, _), _)| s == schema)
            .flat_map(|(_, t)| t.constraints.iter().map(|c| c.name.clone()))
            .collect()
    }

    /// Serialises the catalog to a deterministic JSON document (used by
    /// `pgdelta inspect`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "schemas": self.schemas.values().map(|s| &s.name).collect::<Vec<_>>(),
            "extensions": self.extensions.values().collect::<Vec<_>>(),
            "tables": self.tables.values().collect::<Vec<_>>(),
            "indexes": self.indexes.values().collect::<Vec<_>>(),
            "types": self.types.values().collect::<Vec<_>>(),
            "sequences": self.sequences.values().collect::<Vec<_>>(),
            "views": self.views.values().collect::<Vec<_>>(),
            "routines": self.routines.values().collect::<Vec<_>>(),
            "triggers": self.triggers.values().collect::<Vec<_>>(),
            "policies": self.policies.values().collect::<Vec<_>>(),
            "partitions": self.partitions.values().collect::<Vec<_>>(),
            "comments": self.comments.iter().collect::<Vec<_>>(),
            "grants": self.grants.values().collect::<Vec<_>>(),
        })
    }
}
