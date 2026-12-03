//! Data-type capture and canonicalisation.
//! Column types are captured as raw token ranges by pgdelta's own parsers,
//! re-parsed with sqlparser through a `CREATE TABLE __pgdelta_lift__
//! (__c__ <type>)` lift, and canonicalised to a single string per type.
//!
//! The canonical strings mirror what PostgreSQL's `pg_catalog.format_type`
//! reports for the built-in types (`bigint`, `character varying(255)`,
//! `timestamp with time zone`, ...). That is the shape a live-database
//! source reports for the same column, so a SQL-file source and a live
//! source produce equal models (the parity requirement in the SPEC). Alias
//! folding (`int8` → `bigint`, `timestamptz` → `timestamp with time zone`,
//! ...) makes semantically-equal spellings compare equal.
//!
//! Types that sqlparser does not model as builtins arrive as
//! `Custom(ObjectName, ...)`; those are folded (unquoted parts to lower
//! case, quoted parts preserved), qualified as written, and keep their
//! array suffixes. `serial`-family pseudo-types are rejected: they imply a
//! sequence object, which pgdelta models separately — identity
//! columns are the portable replacement.

use sqlparser::ast::{
    ArrayElemTypeDef, DataType, ExactNumberInfo, ObjectName, ObjectNamePart, TimezoneInfo,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

use crate::error::{Error, Result};

/// Re-parses raw type text through sqlparser's `CREATE TABLE` lift.
pub(crate) fn parse_type_text(text: &str) -> Result<DataType> {
    let sql = format!("CREATE TABLE __pgdelta_lift__ (__c__ {text})");
    let statements = Parser::parse_sql(&PostgreSqlDialect {}, &sql).map_err(|e| {
        Error::Serialization(format!("internal type lift failed for {text:?}: {e}"))
    })?;
    match statements.into_iter().next() {
        Some(sqlparser::ast::Statement::CreateTable(create)) => create
            .columns
            .into_iter()
            .next()
            .map(|c| c.data_type)
            .ok_or_else(|| {
                Error::Serialization(format!(
                    "internal type lift produced no column for {text:?}"
                ))
            }),
        _ => Err(Error::Serialization(format!(
            "internal type lift produced no CREATE TABLE for {text:?}"
        ))),
    }
}

/// Captures raw type text, lifts it and renders the canonical string.
pub(crate) fn normalize_type_text(text: &str) -> Result<String> {
    let data_type = parse_type_text(text)?;
    canonical_type(&data_type)
}

/// Renders a `sqlparser` data type for use inside `CAST(x AS <type>)`.
pub(crate) fn render_type_for_expr(data_type: &DataType) -> Result<String> {
    canonical_type(data_type)
}

/// Canonical string for a parsed type.
pub(crate) fn canonical_type(data_type: &DataType) -> Result<String> {
    let out = match data_type {
        // Integers and aliases: PostgreSQL docs Chapter 8, Table 8.1
        // ("Data Types"). sqlparser models the `int2`/`int4`/`int8` and
        // `float4`/`float8` aliases as distinct variants; format_type
        // reports the canonical spelling on the right.
        DataType::SmallInt(_) | DataType::Int2(_) => "smallint".to_owned(),
        DataType::Int(_) | DataType::Integer(_) | DataType::Int4(_) => "integer".to_owned(),
        DataType::BigInt(_) | DataType::Int8(_) => "bigint".to_owned(),
        DataType::Boolean | DataType::Bool => "boolean".to_owned(),
        DataType::Real | DataType::Float4 => "real".to_owned(),
        // PostgreSQL docs 8.1.3: "PostgreSQL accepts float(1) to float(24)
        // as selecting the real type, while float(25) to float(53) select
        // double precision. Values of p outside the allowed range draw an
        // error. float with no precision specified is taken to mean double
        // precision."
        DataType::Float(info) => match info {
            ExactNumberInfo::None => "double precision".to_owned(),
            ExactNumberInfo::Precision(1..=24) => "real".to_owned(),
            ExactNumberInfo::Precision(25..=53) => "double precision".to_owned(),
            ExactNumberInfo::Precision(n) => {
                return Err(Error::Serialization(format!(
                    "float({n}) is out of range: PostgreSQL accepts float(1) to float(53)"
                )));
            }
            ExactNumberInfo::PrecisionAndScale(..) => {
                return Err(Error::Serialization(
                    "float takes a single precision, not a scale".to_owned(),
                ));
            }
        },
        DataType::Double(_) | DataType::DoublePrecision | DataType::Float8 => {
            "double precision".to_owned()
        }
        // PostgreSQL docs 8.1.2: "The types decimal and numeric are
        // equivalent"; the grammar also accepts the abbreviation `dec`.
        DataType::Numeric(info) | DataType::Decimal(info) | DataType::Dec(info) => {
            numeric_string(info)
        }
        DataType::Text => "text".to_owned(),
        // `String` (SQL-standard CHARACTER?) is PG-unrecognized; reject.
        DataType::String(_) => {
            return Err(Error::Serialization(
                "the STRING type is not a PostgreSQL type".to_owned(),
            ));
        }
        DataType::Varchar(len) | DataType::CharacterVarying(len) => match length(len.as_ref()) {
            Some(n) => format!("character varying({n})"),
            None => "character varying".to_owned(),
        },
        DataType::Char(len) | DataType::Character(len) => match length(len.as_ref()) {
            Some(n) => format!("character({n})"),
            None => "character(1)".to_owned(),
        },
        DataType::Date => "date".to_owned(),
        DataType::Time(prec, tz) => tz_string("time", prec.as_ref().copied(), *tz),
        DataType::Timestamp(prec, tz) => tz_string("timestamp", prec.as_ref().copied(), *tz),
        DataType::Bytea => "bytea".to_owned(),
        // PostgreSQL Chapter 8 (JSON Types): `json` stores an exact text
        // copy; `jsonb` stores a decomposed binary representation. Both are
        // first-class built-in column types with these catalog spellings.
        DataType::JSON => "json".to_owned(),
        DataType::JSONB => "jsonb".to_owned(),
        // Table 8.1: `uuid` is a 128-bit identifier; `tsvector`/`tsquery`
        // are the full-text search types. format_type spells them exactly
        // like this.
        DataType::Uuid => "uuid".to_owned(),
        DataType::TsVector => "tsvector".to_owned(),
        DataType::TsQuery => "tsquery".to_owned(),
        DataType::Bit(len) => match len {
            Some(n) => format!("bit({n})"),
            None => "bit(1)".to_owned(),
        },
        DataType::BitVarying(len) | DataType::VarBit(len) => match len {
            Some(n) => format!("bit varying({n})"),
            None => "bit varying".to_owned(),
        },
        // `interval [fields] [(p)]`: format_type renders the field mask
        // (`interval day to second`) and subsecond precision exactly like
        // the declaration (PostgreSQL docs, date/time types, table 8.10).
        DataType::Interval { fields, precision } => interval_string(*fields, *precision),
        // Pseudo-types used by routine signatures (CREATE FUNCTION docs,
        // `rettype`/`argtype`): a trigger function must return `trigger`.
        DataType::Trigger => "trigger".to_owned(),
        DataType::Regclass => "regclass".to_owned(),
        DataType::GeometricType(kind) => kind.to_string(),
        DataType::Array(elem) => array_string(elem)?,
        DataType::Custom(name, modifiers) => custom_canonical(name, modifiers)?,
        // Every remaining variant is a type of another SQL dialect that
        // sqlparser can represent (MySQL `TINYINT`, ClickHouse `UInt64`,
        // BigQuery `STRUCT`, ...). PostgreSQL would reject them, so accepting
        // them here would only defer the failure to apply time.
        other => {
            return Err(Error::Serialization(format!(
                "{other} is not a PostgreSQL data type"
            )));
        }
    };
    Ok(out)
}

fn interval_string(
    fields: Option<sqlparser::ast::IntervalFields>,
    precision: Option<u64>,
) -> String {
    let mut out = String::from("interval");
    if let Some(fields) = fields {
        out.push(' ');
        out.push_str(&fields.to_string().to_ascii_lowercase());
    }
    if let Some(precision) = precision {
        out = format!("{out}({precision})");
    }
    out
}

fn numeric_string(info: &ExactNumberInfo) -> String {
    match info {
        ExactNumberInfo::Precision(p) => format!("numeric({p})"),
        ExactNumberInfo::PrecisionAndScale(p, s) => format!("numeric({p},{s})"),
        ExactNumberInfo::None => "numeric".to_owned(),
    }
}

fn length(len: Option<&sqlparser::ast::CharacterLength>) -> Option<String> {
    match len {
        Some(sqlparser::ast::CharacterLength::IntegerLength { length, .. }) => {
            Some(length.to_string())
        }
        // `VARCHAR(MAX)` is T-SQL syntax, not a PostgreSQL type.
        Some(sqlparser::ast::CharacterLength::Max) => None,
        None => None,
    }
}

fn array_string(elem: &ArrayElemTypeDef) -> Result<String> {
    let inner = match elem {
        ArrayElemTypeDef::SquareBracket(dt, _) | ArrayElemTypeDef::Parenthesis(dt) => {
            canonical_type(dt)?
        }
        ArrayElemTypeDef::AngleBracket(dt) => canonical_type(dt)?,
        ArrayElemTypeDef::None => {
            return Err(Error::Serialization(
                "ARRAY without an element type is not a PostgreSQL column type".to_owned(),
            ));
        }
    };
    // PostgreSQL docs 8.15.1: the declared size and number of dimensions
    // are "simply documentation"; every array of an element type is the
    // same type, and `format_type` reports it with a single `[]`.
    if inner.ends_with("[]") {
        return Ok(inner);
    }
    Ok(format!("{inner}[]"))
}

fn tz_string(base: &str, precision: Option<u64>, tz: TimezoneInfo) -> String {
    let p = precision.map_or_else(Default::default, |p| format!("({p})"));
    let tz = match tz {
        TimezoneInfo::WithTimeZone | TimezoneInfo::Tz => " with time zone",
        TimezoneInfo::WithoutTimeZone | TimezoneInfo::None => " without time zone",
    };
    format!("{base}{p}{tz}")
}

/// Canonical form for names sqlparser passes through as `Custom`: apply
/// the PostgreSQL alias map for well-known catalog names, fold unquoted
/// parts, and keep qualification as written.
fn custom_canonical(name: &ObjectName, modifiers: &[String]) -> Result<String> {
    let mut rendered: Vec<String> = Vec::with_capacity(name.0.len());
    for part in &name.0 {
        match part {
            ObjectNamePart::Identifier(i) => {
                if i.quote_style.is_some() {
                    rendered.push(i.value.clone());
                } else {
                    rendered.push(i.value.to_ascii_lowercase());
                }
            }
            ObjectNamePart::Function(function) => {
                return Err(Error::Serialization(format!(
                    "unsupported type name part {function:?}"
                )));
            }
        }
    }
    // `public` and `pg_catalog` are on every search path and `format_type`
    // omits them, so `public.mood` (as pg_dump writes it) is `mood`.
    if rendered.len() == 2 && matches!(rendered[0].as_str(), "public" | "pg_catalog") {
        rendered.remove(0);
    }
    // PostgreSQL docs 8.3, "Special Character Types": the quoted type
    // `"char"` is a one-byte type distinct from `char` (= character(1)).
    // `format_type` prints it with its quotes, and the quotes must survive
    // into generated DDL.
    let quoted_char = rendered.len() == 1
        && rendered[0] == "char"
        && name.0.last().is_some_and(
            |part| matches!(part, ObjectNamePart::Identifier(i) if i.quote_style.is_some()),
        );
    if quoted_char && modifiers.is_empty() {
        return Ok("\"char\"".to_owned());
    }
    let joined = rendered.join(".");
    // `bpchar(n)` is `character(n)`, but a bare `bpchar` is blank-padded
    // character data of unlimited length (docs 8.3, table 8.4), not
    // `character(1)`; `format_type` prints it as `bpchar`.
    if joined == "bpchar" && !modifiers.is_empty() {
        return Ok(format!("character({})", modifiers.join(",").trim()));
    }
    let base = if rendered.len() == 1 {
        alias(&joined).unwrap_or(joined)
    } else {
        joined
    };
    if modifiers.is_empty() {
        return Ok(base);
    }
    // Modifiers are kept as written (only trimmed): extension types such as
    // PostGIS report mixed-case modifiers (`geometry(Point,4326)`) through
    // `format_type`, so case-folding them would break parity.
    let rendered_modifiers: Vec<String> = modifiers
        .iter()
        .map(|modifier| modifier.trim().to_owned())
        .collect();
    Ok(format!("{base}({})", rendered_modifiers.join(",")))
}

/// PostgreSQL type aliases that canonicalise to the catalog name
/// (`pg_type` spelling), as documented in Chapter 8. Returns `None` for
/// names that need no rewriting; the `serial` family is rejected by
/// [`is_serial_family`] before the model is built.
fn alias(name: &str) -> Option<String> {
    match name {
        "bool" => Some("boolean".to_owned()),
        "int2" => Some("smallint".to_owned()),
        "int4" | "int" => Some("integer".to_owned()),
        "int8" => Some("bigint".to_owned()),
        "float4" => Some("real".to_owned()),
        "float8" => Some("double precision".to_owned()),
        "decimal" | "dec" => Some("numeric".to_owned()),
        "varbit" => Some("bit varying".to_owned()),
        "timestamptz" => Some("timestamp with time zone".to_owned()),
        "timetz" => Some("time with time zone".to_owned()),
        _ => None,
    }
}

/// True when the canonical string is a `serial`-family pseudo-type; these
/// imply a sequence object, which the model does not cover.
pub(crate) fn is_serial_family(canonical: &str) -> bool {
    serial_base_type(canonical).is_some()
}

/// The concrete integer type a `serial`-family pseudo-type expands to
/// (PostgreSQL, "Serial Types": `serial` → `integer`, `bigserial` →
/// `bigint`, `smallserial` → `smallint`).
pub(crate) fn serial_base_type(canonical: &str) -> Option<&'static str> {
    match canonical {
        "serial" | "serial4" => Some("integer"),
        "bigserial" | "serial8" => Some("bigint"),
        "smallserial" | "serial2" => Some("smallint"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::normalize_type_text;

    /// Every expected spelling is the canonical name from the PostgreSQL
    /// documentation, Table 8.1 "Data Types" (chapter 8), *not* a value
    /// produced by this library. `format_type` reports exactly these names
    /// (PostgreSQL docs, `format_type`), which is the shape live
    /// introspection reads back.
    #[test]
    fn postgres_type_aliases_normalise() {
        let cases: &[(&str, &str)] = &[
            ("int2", "smallint"),
            ("int4", "integer"),
            ("int", "integer"),
            ("integer", "integer"),
            ("int8", "bigint"),
            ("smallint", "smallint"),
            ("bigint", "bigint"),
            ("float4", "real"),
            ("real", "real"),
            ("float8", "double precision"),
            ("double precision", "double precision"),
            ("bool", "boolean"),
            ("boolean", "boolean"),
            ("uuid", "uuid"),
            ("tsvector", "tsvector"),
            ("tsquery", "tsquery"),
            ("varbit(5)", "bit varying(5)"),
            ("varbit", "bit varying"),
            ("bit varying", "bit varying"),
            ("bit varying(5)", "bit varying(5)"),
            ("int[]", "integer[]"),
            ("int4[]", "integer[]"),
            ("uuid[]", "uuid[]"),
            ("timestamptz(3)", "timestamp(3) with time zone"),
            ("timestamp(3) with time zone", "timestamp(3) with time zone"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                normalize_type_text(input).unwrap(),
                *expected,
                "type {input:?} must canonicalise to {expected:?}"
            );
        }
    }

    /// Types of other SQL dialects are rejected instead of being passed
    /// through: PostgreSQL has no `tinyint` or `mediumint` (Table 8.1 lists
    /// every built-in name), so accepting them would only move the failure
    /// to apply time.
    #[test]
    fn non_postgres_types_are_rejected() {
        for input in ["tinyint", "mediumint", "datetime"] {
            assert!(
                normalize_type_text(input).is_err(),
                "{input} is not a PostgreSQL type and must be rejected"
            );
        }
        // Types sqlparser parses as `Custom` stay accepted: `money`,
        // `inet` and extension types are real PostgreSQL types.
        assert_eq!(normalize_type_text("money").unwrap(), "money");
        assert_eq!(normalize_type_text("inet").unwrap(), "inet");
    }
}
