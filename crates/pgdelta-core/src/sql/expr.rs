//! Expression capture and normalisation.
//!
//! Column defaults, `CHECK` expressions, generated-column expressions
//! and index predicates/expressions are captured as raw token ranges by
//! pgdelta's own parsers, then re-parsed with sqlparser itself through
//! the `SELECT <expr>` lift, and finally rendered back to a canonical,
//! deterministic string by this module.
//!
//! Normalisation guarantees:
//!
//! * unquoted identifiers and function names are folded to lower case
//!   (PostgreSQL docs §4.1.1), quoted identifiers keep their case; all
//!   identifiers render always-quoted, which is unconditionally valid and
//!   sidesteps keyword collisions (see `docs/parser.md` for the
//!   trade-off);
//! * equivalent spellings of the same expression parse to the same AST
//!   and therefore render to the same string (`NOW()` == `now()`,
//!   `x::int` == `CAST(x AS integer)`);
//! * binary operators re-parenthesise according to PostgreSQL's
//!   documented operator precedence (PostgreSQL docs §4.1.6, "Operator
//!   Precedence") so the rendered string re-parses to the identical tree.

use sqlparser::ast::{
    BinaryOperator, CaseWhen, DataType, DuplicateTreatment, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, ObjectNamePart, UnaryOperator,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::Token;

use crate::error::Result;
use crate::naming::quote_ident;

/// Parses exactly one raw expression.
pub(crate) fn parse_expr_text(text: &str) -> Result<Expr> {
    let invalid = |e: sqlparser::parser::ParserError| {
        crate::Error::Serialization(format!("internal expr lift failed for {text:?}: {e}"))
    };
    let mut parser = Parser::new(&PostgreSqlDialect {})
        .try_with_sql(text)
        .map_err(invalid)?;
    let expr = parser.parse_expr().map_err(invalid)?;
    let trailing = parser.peek_token();
    if trailing.token != Token::EOF {
        return parser
            .expected("end of expression", trailing)
            .map_err(invalid);
    }
    Ok(expr)
}

/// Captures raw expression text, lifts it and renders the normalised form.
///
/// SQL files and live introspection share this function, so an expression
/// compares equal whichever source it came from. Known deparser-only
/// casts are normalised in their expression context.
pub(crate) fn normalize_expr_text(text: &str) -> Result<String> {
    normalize_expression(text, None)
}

/// Defaults already have an assignment type. An unmodified cast of an
/// untyped string literal to that same type is implicit in the assignment
/// (PostgreSQL Type Conversion, Value Storage).
pub(crate) fn normalize_typed_default(text: &str, data_type: &str) -> Result<String> {
    normalize_expression(text, Some(data_type))
}

fn normalize_expression(text: &str, assignment_type: Option<&str>) -> Result<String> {
    let mut expr = parse_expr_text(text)?;
    // Parentheses around the whole expression never change its meaning;
    // `pg_get_expr`/`pg_dump` write `CHECK ((a > 0))` for `CHECK (a > 0)`.
    while let Expr::Nested(inner) = expr {
        expr = *inner;
    }
    // Typmods can distinguish explicit casts from assignment, such as a
    // varchar(n) cast truncating a value that assignment would reject.
    if let Expr::Cast {
        expr: inner,
        data_type,
        ..
    } = &expr
        && let Some(target) = assignment_type
        && !target.contains('(')
        && render_cast_type(data_type)? == target
        && string_literal(inner).is_some()
    {
        return render_inner(unnest(inner));
    }
    render_expr(&expr)
}

fn unnest(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

fn string_literal(expr: &Expr) -> Option<&str> {
    match unnest(expr) {
        Expr::Value(value) => match &value.value {
            sqlparser::ast::Value::SingleQuotedString(text) => Some(text),
            _ => None,
        },
        _ => None,
    }
}

/// PostgreSQL deparses a comparison against a numeric column with
/// a typed literal for zero. Keep the cast in other expression contexts,
/// including arithmetic where it determines the result type.
fn comparison_operand<'a>(op: &BinaryOperator, operand: &'a Expr, other: &Expr) -> &'a Expr {
    let operand = redundant_parens_removed(op, operand);
    if binary_precedence(op) == 3
        && matches!(
            unnest(other),
            Expr::Identifier(_) | Expr::CompoundIdentifier(_)
        )
        && let Expr::Cast {
            expr, data_type, ..
        } = unnest(operand)
        && render_cast_type(data_type).is_ok_and(|name| name == "numeric")
        && matches!(unnest(expr), Expr::Value(value) if matches!(&value.value, sqlparser::ast::Value::Number(number, _) if number == "0"))
    {
        return unnest(expr);
    }
    operand
}

/// Drops parentheses around a binary-operator operand when they are
/// redundant: around an atom (`(0)`, `(a)`, a function call), or around a
/// comparison / `AND` / `OR` whose operator binds tighter than the parent
/// (`(a > 0) AND (b > 0)`). Arithmetic and other operators share one band
/// in [`binary_precedence`], so their parentheses are always kept.
fn redundant_parens_removed<'a>(parent: &BinaryOperator, child: &'a Expr) -> &'a Expr {
    let mut current = child;
    while let Expr::Nested(inner) = current {
        let removable = match inner.as_ref() {
            Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Value(_)
            | Expr::Function(_)
            | Expr::Cast { .. }
            | Expr::Nested(_) => true,
            Expr::BinaryOp { op, .. } => {
                let band = binary_precedence(op);
                band <= 3 && band > binary_precedence(parent)
            }
            _ => false,
        };
        if !removable {
            break;
        }
        current = inner;
    }
    current
}

/// Operator precedence for re-parenthesisation, following the PostgreSQL
/// documentation table "Operator Precedence (highest to lowest)"
/// (PostgreSQL docs §4.1.6). All binary operators are left-associative.
fn binary_precedence(op: &BinaryOperator) -> u8 {
    use BinaryOperator::{And, Eq, Gt, GtEq, Lt, LtEq, NotEq, Or, Spaceship};
    match op {
        Or => 1,
        And => 2,
        Eq | NotEq | Lt | LtEq | Gt | GtEq | Spaceship => 3,
        // The "any other operator" band, which includes `||` and every
        // PostgreSQL operator that is not listed above by name.
        _ => 4,
    }
}

/// Whether `child` needs wrapping in parentheses when rendered as the
/// `right` (true) or `left` (false) operand of `parent`.
fn needs_parens(parent: &BinaryOperator, child: &Expr, is_right: bool) -> bool {
    match child {
        Expr::BinaryOp { op, .. } => {
            let p = binary_precedence(parent);
            let c = binary_precedence(op);
            // Same-precedence left-associative operators need parens only
            // on the right side; lower-precedence children need them on
            // both sides so the tree re-parses identically.
            c < p || (c == p && is_right)
        }
        _ => false,
    }
}

/// Renders an expression to its canonical pgdelta form.
pub(crate) fn render_expr(expr: &Expr) -> Result<String> {
    render_inner(expr)
}

fn render_inner(expr: &Expr) -> Result<String> {
    match expr {
        Expr::Identifier(ident) => Ok(quote_ident(&folded(
            &ident.value,
            ident.quote_style.is_some(),
        ))),
        Expr::CompoundIdentifier(idents) => Ok(idents
            .iter()
            .map(|i| quote_ident(&folded(&i.value, i.quote_style.is_some())))
            .collect::<Vec<_>>()
            .join(".")),
        Expr::Value(v) => render_value(&v.value),
        Expr::UnaryOp { op, expr } => {
            let inner = render_inner(expr)?;
            match op {
                UnaryOperator::Not => Ok(format!("not ({inner})")),
                UnaryOperator::Minus => Ok(format!("-{inner}")),
                UnaryOperator::Plus => Ok(format!("+{inner}")),
                other => Err(crate::Error::Serialization(format!(
                    "unsupported unary operator {other:?} in expression"
                ))),
            }
        }
        Expr::BinaryOp { left, op, right } => {
            let (left, right) = (
                comparison_operand(op, left, right),
                comparison_operand(op, right, left),
            );
            let l = render_inner(left)?;
            let r = render_inner(right)?;
            let lp = if needs_parens(op, left, false) {
                format!("({l})")
            } else {
                l
            };
            let rp = if needs_parens(op, right, true) {
                format!("({r})")
            } else {
                r
            };
            let op_str = render_binary_op(op)?;
            Ok(format!("{lp} {op_str} {rp}"))
        }
        Expr::Nested(inner) => {
            let s = render_inner(inner)?;
            Ok(format!("({s})"))
        }
        Expr::Function(Function {
            name,
            uses_odbc_syntax,
            parameters,
            args,
            filter,
            null_treatment,
            over,
            within_group,
            ..
        }) => {
            if *uses_odbc_syntax
                || filter.is_some()
                || null_treatment.is_some()
                || over.is_some()
                || !within_group.is_empty()
            {
                return Err(crate::Error::Serialization(
                    "unsupported function modifier (FILTER/OVER/WITHIN GROUP) in expression"
                        .to_owned(),
                ));
            }
            let name_rendered = render_object_name(name)?;
            // SQL special values are parsed as zero-argument functions but
            // PostgreSQL dumps them as bare keywords (pg_dump output for a
            // policy `USING (owner = current_user)` is `CURRENT_USER`).
            // Rendering them as `"current_user"()` changes the schema dump.
            if let Some(keyword) = special_zero_arg_keyword(name) {
                return Ok(keyword.to_owned());
            }
            let args = match args {
                FunctionArguments::List(list) => {
                    if list.duplicate_treatment == Some(DuplicateTreatment::Distinct) {
                        return Err(crate::Error::Serialization(
                            "DISTINCT function arguments are not supported in modelled expressions"
                                .to_owned(),
                        ));
                    }
                    if !list.clauses.is_empty() {
                        return Err(crate::Error::Serialization(
                            "function-argument clauses (ORDER BY/LIMIT) are not supported in \
                             modelled expressions"
                                .to_owned(),
                        ));
                    }
                    list.args.clone()
                }
                FunctionArguments::None => Vec::new(),
                FunctionArguments::Subquery(_) => {
                    return Err(crate::Error::Serialization(
                        "subquery function arguments are not supported in modelled expressions"
                            .to_owned(),
                    ));
                }
            };
            let _ = parameters;
            let mut parts = Vec::new();
            for (index, arg) in args.iter().enumerate() {
                match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                        let reference = (index == 0
                            && matches!(
                                name_rendered.as_str(),
                                "\"nextval\"" | "\"currval\"" | "\"setval\""
                            ))
                        .then(|| sequence_reference(e))
                        .flatten();
                        parts.push(match reference {
                            Some(text) => {
                                render_string_literal(text.strip_prefix("public.").unwrap_or(text))
                            }
                            None => render_inner(e)?,
                        });
                    }
                    other => {
                        return Err(crate::Error::Serialization(format!(
                            "unsupported function argument shape {other:?}"
                        )));
                    }
                }
            }
            Ok(format!("{name_rendered}({})", parts.join(", ")))
        }
        Expr::Cast {
            expr, data_type, ..
        } => {
            let inner = render_inner(expr)?;
            let ty = render_cast_type(data_type)?;
            Ok(format!("CAST({inner} AS {ty})"))
        }
        Expr::IsDistinctFrom(left, right) => {
            let l = render_inner(left)?;
            let r = render_inner(right)?;
            Ok(format!("{l} is distinct from {r}"))
        }
        Expr::IsNotDistinctFrom(left, right) => {
            let l = render_inner(left)?;
            let r = render_inner(right)?;
            Ok(format!("{l} is not distinct from {r}"))
        }
        Expr::IsNull(inner) => {
            let s = render_inner(inner)?;
            Ok(format!("{s} is null"))
        }
        Expr::IsNotNull(inner) => {
            let s = render_inner(inner)?;
            Ok(format!("{s} is not null"))
        }
        Expr::IsTrue(inner) => {
            let s = render_inner(inner)?;
            Ok(format!("{s} is true"))
        }
        Expr::IsFalse(inner) => {
            let s = render_inner(inner)?;
            Ok(format!("{s} is false"))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
            ..
        } => {
            let e = render_inner(expr)?;
            let l = render_inner(low)?;
            let h = render_inner(high)?;
            let neg = if *negated { "not " } else { "" };
            Ok(format!("{e} {neg}between {l} and {h}"))
        }
        Expr::InList {
            expr,
            list,
            negated,
            ..
        } => {
            let e = render_inner(expr)?;
            let items = list.iter().map(render_inner).collect::<Result<Vec<_>>>()?;
            let neg = if *negated { "not " } else { "" };
            Ok(format!("{e} {neg}in ({})", items.join(", ")))
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            let mut out = String::from("case");
            if let Some(operand) = operand {
                out.push(' ');
                out.push_str(&render_inner(operand)?);
            }
            for CaseWhen { condition, result } in conditions {
                out.push_str(" when ");
                out.push_str(&render_inner(condition)?);
                out.push_str(" then ");
                out.push_str(&render_inner(result)?);
            }
            if let Some(els) = else_result {
                out.push_str(" else ");
                out.push_str(&render_inner(els)?);
            }
            out.push_str(" end");
            Ok(out)
        }
        other => Err(crate::Error::Serialization(format!(
            "unsupported expression form {other:?}"
        ))),
    }
}

fn folded(value: &str, was_quoted: bool) -> String {
    if was_quoted {
        value.to_owned()
    } else {
        value.to_ascii_lowercase()
    }
}

/// Zero-argument SQL special values that PostgreSQL renders as bare
/// keywords rather than function calls (PostgreSQL §9.4, "System Info
/// Functions"; `CURRENT_USER`, `SESSION_USER`, `USER` and the date/time
/// keywords).
fn special_zero_arg_keyword(name: &sqlparser::ast::ObjectName) -> Option<&'static str> {
    let [ObjectNamePart::Identifier(ident)] = name.0.as_slice() else {
        return None;
    };
    if ident.quote_style.is_some() {
        return None;
    }
    match ident.value.to_ascii_lowercase().as_str() {
        "current_user" => Some("CURRENT_USER"),
        "session_user" => Some("SESSION_USER"),
        "current_date" => Some("CURRENT_DATE"),
        "current_time" => Some("CURRENT_TIME"),
        "current_timestamp" => Some("CURRENT_TIMESTAMP"),
        "localtime" => Some("LOCALTIME"),
        "localtimestamp" => Some("LOCALTIMESTAMP"),
        "user" => Some("USER"),
        _ => None,
    }
}

/// Both SQL-source and deparsed sequence defaults use regclass.
fn sequence_reference(expr: &Expr) -> Option<&str> {
    if let Expr::Cast {
        expr, data_type, ..
    } = unnest(expr)
        && render_cast_type(data_type).is_ok_and(|name| {
            matches!(
                name.trim_matches('"'),
                "regclass" | "pg_catalog.regclass" | "pg_catalog\".\"regclass"
            )
        })
    {
        return string_literal(expr);
    }
    string_literal(expr)
}

fn render_object_name(name: &sqlparser::ast::ObjectName) -> Result<String> {
    let parts: Vec<&sqlparser::ast::Ident> = name
        .0
        .iter()
        .filter_map(|p| match p {
            ObjectNamePart::Identifier(i) => Some(i),
            ObjectNamePart::Function(_) => None,
        })
        .collect();
    if parts.len() != name.0.len() {
        return Err(crate::Error::Serialization(
            "unsupported function name shape in expression".to_owned(),
        ));
    }
    Ok(parts
        .iter()
        .map(|i| quote_ident(&folded(&i.value, i.quote_style.is_some())))
        .collect::<Vec<_>>()
        .join("."))
}

fn render_binary_op(op: &BinaryOperator) -> Result<&'static str> {
    use BinaryOperator::{
        And, Divide, Eq, Gt, GtEq, Lt, LtEq, Minus, Modulo, Multiply, NotEq, Or, PGRegexIMatch,
        PGRegexMatch, PGRegexNotIMatch, PGRegexNotMatch, Plus, StringConcat,
    };
    Ok(match op {
        Plus => "+",
        Minus => "-",
        Multiply => "*",
        Divide => "/",
        Modulo => "%",
        Gt => ">",
        Lt => "<",
        GtEq => ">=",
        LtEq => "<=",
        Eq => "=",
        NotEq => "<>",
        And => "and",
        Or => "or",
        StringConcat => "||",
        // PostgreSQL regular-expression operators (CREATE DOMAIN CHECK
        // expressions commonly use `VALUE ~ 'pattern'`).
        PGRegexMatch => "~",
        PGRegexNotMatch => "!~",
        PGRegexIMatch => "~*",
        PGRegexNotIMatch => "!~*",
        other => {
            return Err(crate::Error::Serialization(format!(
                "unsupported binary operator {other:?} in expression"
            )));
        }
    })
}

fn render_value(value: &sqlparser::ast::Value) -> Result<String> {
    use sqlparser::ast::Value::{
        Boolean, DollarQuotedString, EscapedStringLiteral, Null, Number,
        SingleQuotedByteStringLiteral, SingleQuotedString, UnicodeStringLiteral,
    };
    match value {
        Number(n, _) => Ok(n.clone()),
        SingleQuotedString(s) | EscapedStringLiteral(s) => Ok(render_string_literal(s)),
        UnicodeStringLiteral(s) => Ok(render_string_literal(s)),
        DollarQuotedString(dq) => {
            let raw = &dq.value;
            if raw.contains('$') || raw.is_empty() {
                Ok(render_string_literal(raw))
            } else {
                Ok(format!("$pgd${raw}$pgd$"))
            }
        }
        SingleQuotedByteStringLiteral(s) => Ok(render_string_literal(s)),
        Boolean(b) => Ok(if *b { "true" } else { "false" }.to_owned()),
        Null => Ok("null".to_owned()),
        other => Err(crate::Error::Serialization(format!(
            "unsupported literal {other:?} in expression"
        ))),
    }
}

/// Renders a string literal with single quotes, doubling embedded quotes
/// (PostgreSQL docs §4.1.2.1).
pub(crate) fn render_string_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Formats a type for use inside `CAST(x AS <type>)`.
pub(crate) fn render_cast_type(data_type: &DataType) -> Result<String> {
    crate::sql::datatype::render_type_for_expr(data_type)
}
