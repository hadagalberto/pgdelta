//! Sources: how a `--from`/`--to` argument becomes a catalog.
//!
//! SQL-file and SQL-directory sources are applied to a throwaway in-memory
//! model exactly as the SPEC describes — parse DDL statements, apply `ALTER`s
//! in order. A directory source walks recursively, reads every `.sql` file in
//! deterministic (sorted by relative path) order, and concatenates them;
//! statement indices in error messages stay honest across the concatenation.
//!
//! A `postgres://` source is introspected live through `pg_catalog`. When
//! `--shadow postgres://...` is supplied for a SQL source, the SQL is instead
//! executed against a fresh throwaway database and the resulting catalog is
//! introspected — the SPEC's most accurate mode, because PostgreSQL itself
//! validates and normalises every statement (including expression deparsing,
//! generated names and constraint inference).

use std::path::{Path, PathBuf};

use crate::apply::apply_statements;
use crate::error::{Error, Result};
use crate::introspect;
use crate::model::Catalog;
use crate::sql;

/// A source specification from the command line.
///
/// `Debug` is implemented by hand so that a connection string is always
/// redacted, even when the value ends up in a `{:?}` diagnostic.
#[derive(Clone, PartialEq, Eq)]
pub enum SourceSpec {
    /// A live database connection: a `postgres://` URL or a libpq
    /// keyword/value string, introspected through `pg_catalog`.
    Postgres(String),
    /// A single `.sql` file.
    SqlFile(PathBuf),
    /// A directory of `.sql` files (the "declarative schema" source).
    SqlDir(PathBuf),
}

impl std::fmt::Debug for SourceSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceSpec::Postgres(url) => f.debug_tuple("Postgres").field(&redact(url)).finish(),
            SourceSpec::SqlFile(path) => f.debug_tuple("SqlFile").field(path).finish(),
            SourceSpec::SqlDir(path) => f.debug_tuple("SqlDir").field(path).finish(),
        }
    }
}

/// Every parameter key word of libpq (PostgreSQL manual, section 32.1.2
/// "Parameter Key Words", PostgreSQL 18). A keyword/value string is accepted
/// as a connection only when every keyword in it is one of these.
pub const LIBPQ_KEYWORDS: [&str; 52] = [
    "host",
    "hostaddr",
    "port",
    "dbname",
    "user",
    "password",
    "passfile",
    "require_auth",
    "channel_binding",
    "connect_timeout",
    "client_encoding",
    "options",
    "application_name",
    "fallback_application_name",
    "keepalives",
    "keepalives_idle",
    "keepalives_interval",
    "keepalives_count",
    "tcp_user_timeout",
    "replication",
    "gssencmode",
    "sslmode",
    "requiressl",
    "sslnegotiation",
    "sslcompression",
    "sslcert",
    "sslkey",
    "sslkeylogfile",
    "sslpassword",
    "sslcertmode",
    "sslrootcert",
    "sslcrl",
    "sslcrldir",
    "sslsni",
    "requirepeer",
    "ssl_min_protocol_version",
    "ssl_max_protocol_version",
    "min_protocol_version",
    "max_protocol_version",
    "krbsrvname",
    "gsslib",
    "gssdelegation",
    "scram_client_key",
    "scram_server_key",
    "service",
    "target_session_attrs",
    "load_balance_hosts",
    "oauth_issuer",
    "oauth_client_id",
    "oauth_client_secret",
    "oauth_scope",
    "oauth_ca_file",
];

/// The libpq parameters whose values are secrets. Redaction matches them
/// case-insensitively, so it fails closed on misspelt input.
const SECRET_KEYWORDS: [&str; 5] = [
    "password",
    "sslpassword",
    "oauth_client_secret",
    "scram_client_key",
    "scram_server_key",
];

/// Whether `text` is a libpq keyword/value connection string.
///
/// The grammar is the manual's (section 32.1.1.1): `keyword = value`
/// settings separated by whitespace, spaces around `=` optional, a value
/// either unquoted (ends at whitespace; `\` escapes the next character) or
/// single-quoted (`\'` and `\\` escapes). The whole string must parse, it
/// must hold at least one setting, and every keyword must be a documented
/// libpq keyword ([`LIBPQ_KEYWORDS`]), so a file name that merely contains
/// `=` is not mistaken for a connection.
#[must_use]
pub fn is_keyword_value_connection(text: &str) -> bool {
    keyword_value_settings(text).is_some_and(|settings| {
        !settings.is_empty()
            && settings
                .iter()
                .all(|(key, _, _)| LIBPQ_KEYWORDS.contains(key))
    })
}

/// Yields each key, its raw value, and the original setting. The driver
/// receives untouched settings, so spaces and escapes inside values survive.
pub(crate) fn keyword_value_settings(text: &str) -> Option<Vec<(&str, &str, &str)>> {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut settings = Vec::new();
    loop {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index == bytes.len() {
            return Some(settings);
        }
        let keyword_start = index;
        while index < bytes.len() && !bytes[index].is_ascii_whitespace() && bytes[index] != b'=' {
            index += 1;
        }
        if index == keyword_start {
            return None;
        }
        let keyword = &text[keyword_start..index];
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            return None;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let end = value_end(bytes, index, false)?;
        if end == index {
            return None;
        }
        settings.push((keyword, &text[index..end], &text[keyword_start..end]));
        index = end;
    }
}

/// The end of the value starting at `start`: a single-quoted value ends
/// after its closing quote (`None` when it never closes); an unquoted value
/// ends at whitespace. URI query values end only at `&`, matching the
/// tokio-postgres URI parser.
fn value_end(bytes: &[u8], start: usize, url_query: bool) -> Option<usize> {
    let mut index = start;
    if url_query {
        return Some(
            start
                + bytes[start..]
                    .iter()
                    .position(|&b| b == b'&')
                    .unwrap_or(bytes.len() - start),
        );
    }
    if bytes.get(index) == Some(&b'\'') {
        index += 1;
        while index < bytes.len() {
            match bytes[index] {
                b'\\' => index += 2,
                b'\'' => return Some(index + 1),
                _ => index += 1,
            }
        }
        return None;
    }
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            byte if byte.is_ascii_whitespace() => break,
            _ => index += 1,
        }
    }
    Some(index.min(bytes.len()))
}

/// Replaces every password in a connection string with `***`.
///
/// Errors, JSON documents and plan headers routinely include the source
/// description; echoing a credential there would leak it into terminals and
/// CI logs. Everything except the password is preserved, including a
/// percent-encoded password, a missing password and URLs without userinfo.
///
/// The userinfo is located exactly like `tokio-postgres` locates it (the
/// text before the *first* `@` after `://`, split at the first `:`), so a
/// password containing a raw `/`, `?` or `#` is still redacted: redaction
/// fails closed rather than open. The values of `password` and the other
/// secret parameters (`sslpassword`, `oauth_client_secret`,
/// `scram_client_key`, `scram_server_key`) are redacted too, as URL query
/// parameters or as libpq `keyword = value` settings, with or without
/// spaces around `=`, quoted or not, and whatever their letter case. This
/// does not depend on the text being a valid connection string.
///
/// ```
/// use pgdelta_core::source::redact;
/// assert_eq!(
///     redact("postgres://bob:S3cretPW@db.example/app"),
///     "postgres://bob:***@db.example/app"
/// );
/// assert_eq!(
///     redact("postgres://bob@db.example/app"),
///     "postgres://bob@db.example/app"
/// );
/// assert_eq!(
///     redact("host=db password = 'S3 cret' dbname=app"),
///     "host=db password = *** dbname=app"
/// );
/// ```
#[must_use]
pub fn redact(url: &str) -> String {
    let is_url = url.starts_with("postgres://") || url.starts_with("postgresql://");
    let userinfo_redacted = match url.split_once("://").filter(|_| is_url) {
        Some((scheme, rest)) => match rest.split_once('@') {
            Some((userinfo, host)) => match userinfo.split_once(':') {
                Some((user, _password)) => format!("{scheme}://{user}:***@{host}"),
                None => url.to_owned(),
            },
            None => url.to_owned(),
        },
        None => url.to_owned(),
    };
    redact_secret_parameters(&userinfo_redacted, is_url)
}

/// Redacts the value of every secret parameter, whether it is a URL query
/// parameter (ends at `&`) or a libpq setting (ends at whitespace,
/// or at the closing quote of a quoted value).
fn redact_secret_parameters(text: &str, url: bool) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut index = 0;
    while index < bytes.len() {
        let boundary = index == 0
            || matches!(bytes[index - 1], b'?' | b'&')
            || bytes[index - 1].is_ascii_whitespace();
        let encoded_key_end = if url && index > 0 && matches!(bytes[index - 1], b'?' | b'&') {
            let key_len = bytes[index..]
                .iter()
                .take_while(|&&byte| !matches!(byte, b'=' | b'&'))
                .count();
            let candidate = &text[index..index + key_len];
            if candidate.contains('%')
                && SECRET_KEYWORDS.iter().any(|key| {
                    crate::connection::percent_decode(candidate).eq_ignore_ascii_case(key)
                })
            {
                Some(index + key_len)
            } else {
                None
            }
        } else {
            None
        };
        let keyword_end = if boundary && encoded_key_end.is_none() {
            SECRET_KEYWORDS
                .iter()
                .find(|keyword| {
                    text.get(index..index + keyword.len())
                        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(keyword))
                })
                .map(|keyword| index + keyword.len())
        } else {
            encoded_key_end
        };
        let Some(mut cursor) = keyword_end else {
            index += 1;
            continue;
        };
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b'=') {
            index += 1;
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        // An unterminated quote hides the rest of the text (fail closed).
        let end = value_end(bytes, cursor, url).unwrap_or(bytes.len());
        out.push_str(&text[copied..cursor]);
        out.push_str("***");
        copied = end;
        index = end.max(index + 1);
    }
    out.push_str(&text[copied.min(text.len())..]);
    out
}

/// How a `--from`/`--to`/`inspect` argument is shown in diagnostics: quoted
/// and [`redact`]ed, except that a value which is not a recognised
/// `postgres://` URL but contains `@` is not shown at all, because a
/// mistyped URL (`postgres:/user:secret@host`) can carry a password where
/// [`redact`] cannot find it.
#[must_use]
pub fn display_source(spec: &str) -> String {
    let trimmed = spec.trim();
    let url = trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://");
    if trimmed.contains('@') && !url {
        "(value not shown: it may contain a password)".to_owned()
    } else {
        format!("{:?}", redact(trimmed))
    }
}

impl SourceSpec {
    /// Parses a `--from`/`--to` argument.
    ///
    /// `postgres://`/`postgresql://` URLs select the live source; an
    /// existing directory selects the directory source and an existing file
    /// the file source; a libpq keyword/value string
    /// ([`is_keyword_value_connection`]) selects the live source too.
    ///
    /// # Errors
    ///
    /// Returns an error when the argument is none of these. The message
    /// shows the argument with every password redacted, and leaves it out
    /// entirely when it contains `@` (a mistyped URL could carry a password
    /// in its userinfo).
    pub fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        if trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://") {
            return Ok(SourceSpec::Postgres(trimmed.to_owned()));
        }
        let path = Path::new(trimmed);
        if path.is_dir() {
            return Ok(SourceSpec::SqlDir(path.to_owned()));
        }
        if path.is_file() {
            return Ok(SourceSpec::SqlFile(path.to_owned()));
        }
        if is_keyword_value_connection(trimmed) {
            return Ok(SourceSpec::Postgres(trimmed.to_owned()));
        }
        let shown = display_source(trimmed);
        Err(Error::Io {
            context: format!(
                "source {shown} is neither an existing file nor a directory, nor a \
                 connection string (postgres:// URL or libpq keyword=value)"
            ),
            inner: std::io::Error::new(std::io::ErrorKind::NotFound, "no such file or directory"),
        })
    }

    /// Human-readable description for plan headers and diagnostics.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            SourceSpec::Postgres(url) => redact(url),
            SourceSpec::SqlFile(p) => p.display().to_string(),
            SourceSpec::SqlDir(p) => format!("{}/ (directory)", p.display()),
        }
    }
}

/// Loads a catalog from a source.
///
/// # Errors
///
/// Returns an error for I/O failures, invalid SQL, or a failed live
/// introspection (see [`introspect`]).
pub fn load_catalog(spec: &SourceSpec) -> Result<Catalog> {
    match spec {
        SourceSpec::Postgres(url) => introspect::catalog_from_url_blocking(url),
        SourceSpec::SqlFile(path) => {
            let text = read_file(path)?;
            let name = path.display().to_string();
            catalog_from_sql(&text, &name)
        }
        SourceSpec::SqlDir(dir) => {
            catalog_from_sql(&sql_dir_text(dir)?, &dir.display().to_string())
        }
    }
}

/// Async counterpart of [`load_catalog_with_shadow`], for callers that
/// already run inside a Tokio runtime (notably the integration tests).
///
/// # Errors
///
/// See [`load_catalog_with_shadow`].
pub async fn load_catalog_with_shadow_async(
    spec: &SourceSpec,
    shadow_url: Option<&str>,
) -> Result<Catalog> {
    match (spec, shadow_url) {
        (SourceSpec::Postgres(url), _) => introspect::catalog_from_url(url).await,
        (_, None) => load_catalog(spec),
        (SourceSpec::SqlFile(_) | SourceSpec::SqlDir(_), Some(url)) => {
            shadow_catalog(spec, url).await
        }
    }
}

/// Loads a catalog from a source, using a shadow PostgreSQL database for SQL
/// sources when `shadow_url` is `Some`. Live sources are introspected
/// directly; the shadow URL is ignored for them.
///
/// The shadow URL must point to a database whose role can `CREATE DATABASE`.
/// Every load creates and drops its own temporary shadow database.
///
/// # Errors
///
/// See [`load_catalog`] and [`shadow_catalog`].
pub fn load_catalog_with_shadow(spec: &SourceSpec, shadow_url: Option<&str>) -> Result<Catalog> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|inner| Error::Internal {
            message: format!("building the source runtime: {inner}"),
        })?;
    runtime.block_on(load_catalog_with_shadow_async(spec, shadow_url))
}

fn sql_dir_text(dir: &Path) -> Result<String> {
    let files = collect_sql_files(dir)?;
    let mut full = String::new();
    for file in &files {
        let text = read_file(file)?;
        if !full.is_empty() {
            full.push_str("\n\n");
        }
        full.push_str(&text);
    }
    Ok(full)
}

/// Prefix of the temporary databases used for shadow-mode loads.
pub const SHADOW_DATABASE: &str = "pgdelta_shadow";

fn next_shadow_database() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let timestamp = now.as_nanos() as u64;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("{SHADOW_DATABASE}_{pid:x}_{timestamp:x}_{id:x}")
}

fn shadow_connection(
    mut spec: crate::connection::ConnectionSpec,
    database: &str,
) -> crate::connection::ConnectionSpec {
    // Override the parsed setting, including dbname in a URI query. A
    // path rewrite would leave the query setting free to pick another DB.
    spec.config.dbname(database);
    spec
}

/// Executes SQL in a database created for this load alone. Never reuse a
/// database just because its name matches the shadow prefix.
async fn shadow_catalog(spec: &SourceSpec, shadow_url: &str) -> Result<Catalog> {
    let sql_text = match spec {
        SourceSpec::SqlFile(path) => read_file(path)?,
        SourceSpec::SqlDir(dir) => sql_dir_text(dir)?,
        SourceSpec::Postgres(url) => return introspect::catalog_from_url(url).await,
    };
    let statements = split_sql_statements(&sql_text)?;
    let connection = crate::connection::parse_connection(shadow_url)?;
    let (admin, admin_driver) =
        introspect::connect_spec(&connection, format!("connecting to {}", redact(shadow_url)))
            .await?;
    let database = next_shadow_database();
    let name = crate::naming::quote_ident(&database);
    // PostgreSQL CREATE DATABASE: template0 is the clean template;
    // implicit reuse of an existing database would be destructive.
    // https://www.postgresql.org/docs/13/sql-createdatabase.html
    let created = admin
        .batch_execute(&format!("CREATE DATABASE {name} TEMPLATE template0"))
        .await;
    let result = match created {
        Ok(()) => shadow_introspect(spec, connection, &database, statements).await,
        Err(inner) => {
            admin_driver.abort();
            return Err(Error::Database {
                context: format!("creating shadow database {database}"),
                inner,
            });
        }
    };
    // https://www.postgresql.org/docs/13/sql-dropdatabase.html
    let cleanup = admin
        .batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .await
        .map_err(|inner| Error::Database {
            context: format!("dropping shadow database {database}"),
            inner,
        });
    admin_driver.abort();
    match (result, cleanup) {
        (Ok(catalog), Ok(())) => Ok(catalog),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => Err(Error::internal(format!("{error}; {cleanup}"))),
    }
}

async fn shadow_introspect(
    spec: &SourceSpec,
    connection: crate::connection::ConnectionSpec,
    database: &str,
    statements: Vec<String>,
) -> Result<Catalog> {
    let connection = shadow_connection(connection, database);
    let (client, driver) = introspect::connect_spec(
        &connection,
        format!("connecting to shadow database {database}"),
    )
    .await?;
    let description = spec.describe();
    let result = async {
        for statement in statements {
            client
                .batch_execute(&statement)
                .await
                .map_err(|inner| Error::Database {
                    context: format!("applying {description} to the shadow database"),
                    inner,
                })?;
        }
        introspect::introspect(&client).await
    }
    .await;
    drop(client);
    driver.abort();
    result
}

/// Applies SQL text to a fresh catalog.
///
/// # Errors
///
/// Returns an error when the SQL is invalid, unsupported or inconsistent
/// (mirroring PostgreSQL's own rejections — see `docs/parser.md`).
pub fn catalog_from_sql(sql_text: &str, source_name: &str) -> Result<Catalog> {
    let mut catalog = Catalog::new();
    apply_sql_to(&mut catalog, sql_text, source_name)?;
    Ok(catalog)
}

/// Applies SQL text to an existing catalog (the convergence oracle:
/// applying a generated migration script to the source model must
/// reproduce the target model).
///
/// # Errors
///
/// Returns an error when the SQL is invalid, unsupported or inconsistent
/// (mirroring PostgreSQL's own rejections — see `docs/parser.md`).
pub fn apply_sql_to(catalog: &mut Catalog, sql_text: &str, source_name: &str) -> Result<()> {
    let statements = sql::parse_source(source_name, sql_text)?;
    apply_statements(catalog, source_name, &statements, 1)?;
    sql::expr::normalize_catalog_expressions(catalog);
    Ok(())
}

/// Splits SQL text into individual statement texts, stripping a leading
/// UTF-8 BOM.
///
/// The live-database integration tests (and, later, `pgdelta lint`) use
/// this to execute a source statement by statement: a multi-statement
/// simple-query message runs inside one implicit transaction on the
/// server (PostgreSQL docs, `CREATE INDEX`: `CREATE INDEX CONCURRENTLY`
/// "cannot run inside a transaction block"), so sources that mix session
/// statements and concurrent index builds must be split first.
///
/// # Errors
///
/// Returns an error when the text cannot be tokenized.
pub fn split_sql_statements(sql_text: &str) -> Result<Vec<String>> {
    let sql_text = sql_text.strip_prefix('\u{feff}').unwrap_or(sql_text);
    let statements = sql::tokens::split_statements(sql_text).map_err(|e| Error::Parse {
        origin: "<sql>".to_owned(),
        index: 0,
        message: format!("tokenization failed: {e}"),
        statement: String::new(),
    })?;
    if let Err(depth) = sql::tokens::check_nesting(&statements) {
        return Err(Error::Parse {
            origin: "<sql>".to_owned(),
            index: 0,
            message: format!(
                "SQL nesting depth {depth} exceeds the supported limit of {}",
                sql::tokens::MAX_NESTING_DEPTH
            ),
            statement: String::new(),
        });
    }
    Ok(statements
        .into_iter()
        .map(|statement| sql_text[statement.range].to_owned())
        .collect())
}

fn read_file(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|inner| Error::Io {
        context: format!("reading {}", path.display()),
        inner,
    })
}

/// Every `.sql` file under `dir`, sorted by relative path (the
/// deterministic order in which a directory source applies them).
fn collect_sql_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(current) = stack.pop() {
        let entries = std::fs::read_dir(&current).map_err(|inner| Error::Io {
            context: format!("reading directory {}", current.display()),
            inner,
        })?;
        for entry in entries {
            let entry = entry.map_err(|inner| Error::Io {
                context: format!("reading directory {}", current.display()),
                inner,
            })?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("sql"))
            {
                let rel = path.strip_prefix(dir).map_or_else(
                    |_| path.to_string_lossy().into_owned(),
                    |p| p.to_string_lossy().replace('\\', "/"),
                );
                files.push((rel, path));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files.into_iter().map(|(_, p)| p).collect())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::{
        SourceSpec, display_source, is_keyword_value_connection, next_shadow_database, redact,
        shadow_connection,
    };

    /// Expected values are written by hand from the URI grammar libpq and
    /// tokio-postgres accept: `postgres://user:password@host/db?k=v`.
    #[test]
    fn redact_handles_urlencoded_and_missing_passwords() {
        let cases = [
            (
                "postgres://bob:S3cretPW@127.0.0.1:1/db",
                "postgres://bob:***@127.0.0.1:1/db",
            ),
            // Percent-encoded password.
            (
                "postgresql://bob:p%40ss%2Fw@db/app?sslmode=require",
                "postgresql://bob:***@db/app?sslmode=require",
            ),
            // A raw '/', '?' or '#' in the password must not end the
            // userinfo early (tokio-postgres splits at the first '@').
            ("postgres://bob:a/b?c#d@db/app", "postgres://bob:***@db/app"),
            // No password, no userinfo: unchanged.
            ("postgres://bob@db/app", "postgres://bob@db/app"),
            ("postgres://db/app", "postgres://db/app"),
            // Password as a query parameter or a key=value pair.
            (
                "postgres://bob@db/app?password=S3cret&sslmode=require",
                "postgres://bob@db/app?password=***&sslmode=require",
            ),
            (
                "host=db user=bob password=S3cret dbname=app",
                "host=db user=bob password=*** dbname=app",
            ),
            (
                "host=db password='S3 cret' dbname=app",
                "host=db password=*** dbname=app",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(redact(input), expected, "redacting {input:?}");
        }
    }

    /// 2026-12 review follow-up. Expected values are written by hand from
    /// the libpq manual, section 32.1.1.1: settings are `keyword = value`
    /// separated by whitespace, spaces around `=` are optional, a value with
    /// spaces is single-quoted and `\'` / `\` escape inside it; the keywords
    /// are the ones listed in section 32.1.2.
    #[test]
    fn keyword_value_strings_are_recognised_by_the_libpq_grammar() {
        for text in [
            "host=localhost port=5432 dbname=mydb connect_timeout=10",
            "dbname=app",
            "host = db  user=bob   password = 'a b'",
            r"host=db password='it\'s' application_name='x\y'",
            "service=prod sslmode=verify-full",
            "user=bob password=''",
        ] {
            assert!(
                is_keyword_value_connection(text),
                "{text:?} should be a connection"
            );
        }
        for text in [
            "",
            "   ",
            "schema.sql",
            "migrations/v=2.sql",
            "a=b",
            "hots=db dbname=app",
            "Host=db",
            "host",
            "host=db dbname",
            "host=db password='unterminated",
            "postgres://db/app",
        ] {
            assert!(
                !is_keyword_value_connection(text),
                "{text:?} should not be a connection"
            );
        }
    }

    #[test]
    fn keyword_value_sources_parse_as_connections() {
        let spec =
            SourceSpec::parse("  host=127.0.0.1 port=1 dbname=d password=Zq9Secret ").unwrap();
        assert_eq!(
            spec,
            SourceSpec::Postgres("host=127.0.0.1 port=1 dbname=d password=Zq9Secret".to_owned())
        );
        assert_eq!(
            spec.describe(),
            "host=127.0.0.1 port=1 dbname=d password=***"
        );
        // Debug is hand-written so `{:?}` never shows the password.
        let debug = format!("{spec:?}");
        assert!(!debug.contains("Zq9"), "{debug}");
        assert!(debug.contains("password=***"), "{debug}");
        let url = SourceSpec::parse("postgres://u:Zq9Secret@h/d").unwrap();
        assert!(!format!("{url:?}").contains("Zq9"));
    }

    #[test]
    fn unrecognised_sources_are_errors_that_hide_passwords() {
        let error = SourceSpec::parse("hots=h password = 'Zq9 Secret'")
            .unwrap_err()
            .to_string();
        assert!(!error.contains("Zq9"), "{error}");
        assert!(error.contains("password = ***"), "{error}");
        // A mistyped URL with userinfo is not shown at all.
        let error = SourceSpec::parse("postgres:/u:Zq9Secret@h/d")
            .unwrap_err()
            .to_string();
        assert!(!error.contains("Zq9"), "{error}");
        assert_eq!(
            display_source("postgres:/u:Zq9Secret@h/d"),
            "(value not shown: it may contain a password)"
        );
        assert_eq!(display_source("missing.sql"), "\"missing.sql\"");
    }

    #[test]
    fn redaction_covers_every_password_spelling() {
        let cases = [
            ("password = S3cret dbname=app", "password = *** dbname=app"),
            ("host=db PASSWORD=S3cret", "host=db PASSWORD=***"),
            ("host=db sslpassword=S3cret", "host=db sslpassword=***"),
            (
                "host=db oauth_client_secret='a b' x=1",
                "host=db oauth_client_secret=*** x=1",
            ),
            (
                r"host=db password='a\'b c' dbname=app",
                "host=db password=*** dbname=app",
            ),
            (
                r"host=db password=a\ b dbname=app",
                "host=db password=*** dbname=app",
            ),
            // Unterminated quote: everything after it is hidden.
            (
                "host=db password='S3cret dbname=app",
                "host=db password=***",
            ),
            // tokio-postgres parses '#' as part of the parameter value.
            (
                "postgres://db/app?password=S3cret#frag",
                "postgres://db/app?password=***",
            ),
            (
                "postgres://db/app?sslpassword=S3&password=S4",
                "postgres://db/app?sslpassword=***&password=***",
            ),
            // Not a parameter name at a boundary: unchanged.
            ("host=db mypassword=visible", "host=db mypassword=visible"),
            ("host=db password", "host=db password"),
        ];
        for (input, expected) in cases {
            assert_eq!(redact(input), expected, "redacting {input:?}");
        }
    }

    #[test]
    fn shadow_database_is_selected_in_both_connection_forms() {
        use crate::connection::{TlsMode, parse_connection};

        // libpq-connect documents dbname in both connection formats.
        // A query dbname overrides the URI path; selecting the shadow
        // database must override the effective setting, not the path.
        for source in [
            "postgres://u:synthetic@h:5432/postgres?dbname=other&sslmode=require",
            "host=h user=u password=synthetic dbname=postgres dbname=other sslmode=require",
        ] {
            let initial = parse_connection(source).unwrap();
            assert_eq!(initial.config.get_dbname(), Some("other"));
            let shadow = shadow_connection(initial, "pgdelta_shadow_test");
            assert_eq!(shadow.config.get_dbname(), Some("pgdelta_shadow_test"));
            assert_eq!(shadow.mode, TlsMode::Require);
        }
    }

    #[test]
    fn each_shadow_load_has_a_distinct_database_name() {
        // PostgreSQL identifiers fit in 63 bytes by default. Two
        // consecutive loads cannot share a database name.
        let first = next_shadow_database();
        let second = next_shadow_database();
        assert!(first.starts_with("pgdelta_shadow_"));
        assert!(first.len() <= crate::naming::MAX_IDENTIFIER_BYTES);
        assert_ne!(first, second);
    }
}
