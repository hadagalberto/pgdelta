//! Connection strings, TLS and credentials, following libpq's semantics.
//!
//! `tokio-postgres` understands only `sslmode=disable|prefer|require` and
//! rejects unknown keys, while users copy libpq connection strings from
//! their cloud console. This module reads the libpq TLS options pgdelta
//! supports, strips them before `tokio-postgres` parses the string, and
//! builds a rustls configuration with the matching verification policy
//! (PostgreSQL docs, libpq "SSL Support", table "SSL Mode Descriptions"):
//!
//! | `sslmode`               | encrypted          | certificate check            |
//! |-------------------------|--------------------|------------------------------|
//! | `disable`               | no                 | -                            |
//! | `allow`, `prefer` (default) | if the server supports it | none              |
//! | `require`               | yes                | none (chain if `sslrootcert`) |
//! | `verify-ca`             | yes                | chain to a trusted root      |
//! | `verify-full`           | yes                | chain and host name          |
//!
//! `sslrootcert=<path>` loads PEM roots (cloud providers use private CAs);
//! without it the Mozilla roots bundled by `webpki-roots` are trusted. As in
//! libpq, `require` with an explicit `sslrootcert` behaves like
//! `verify-ca`. `allow` is treated like `prefer` (TLS is tried first).
//!
//! When the connection string has no password, `PGPASSWORD` and then the
//! password file (`PGPASSFILE`, `~/.pgpass`, or
//! `%APPDATA%\postgresql\pgpass.conf` on Windows) are consulted, as libpq
//! does (PostgreSQL docs, libpq "The Password File").

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio_postgres::config::{Host, SslMode};

use crate::error::{Error, Result};

/// The libpq `sslmode` values pgdelta understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMode {
    /// Plaintext only.
    Disable,
    /// TLS when the server offers it, plaintext otherwise (libpq default).
    Prefer,
    /// TLS without certificate verification.
    Require,
    /// TLS; the certificate must chain to a trusted root.
    VerifyCa,
    /// TLS; chain and host name are verified.
    VerifyFull,
}

/// A parsed connection: the `tokio-postgres` configuration plus the TLS
/// options it cannot represent.
#[derive(Debug, Clone)]
pub struct ConnectionSpec {
    /// Configuration with the libpq-only options removed.
    pub config: tokio_postgres::Config,
    /// Requested TLS policy.
    pub mode: TlsMode,
    /// `sslrootcert`, when given.
    pub root_cert: Option<PathBuf>,
}

/// Parses a `postgres://` URL or a `key=value` connection string.
///
/// # Errors
///
/// Returns [`Error::Invalid`]-style errors (as [`Error::Serialization`])
/// for an unknown `sslmode` or a string `tokio-postgres` cannot parse. The
/// message never contains the password.
pub fn parse_connection(url: &str) -> Result<ConnectionSpec> {
    let (cleaned, options) = strip_tls_options(url).ok_or_else(|| {
        Error::Serialization(format!(
            "invalid connection string {}",
            crate::source::redact(url)
        ))
    })?;
    let mut mode = TlsMode::Prefer;
    let mut root_cert = None;
    for (key, value) in options {
        match key.as_str() {
            "sslmode" => {
                mode = match value.as_str() {
                    "disable" => TlsMode::Disable,
                    "allow" | "prefer" => TlsMode::Prefer,
                    "require" => TlsMode::Require,
                    "verify-ca" => TlsMode::VerifyCa,
                    "verify-full" => TlsMode::VerifyFull,
                    other => {
                        return Err(Error::Serialization(format!(
                            "unknown sslmode {other:?} (expected disable, allow, prefer, \
                             require, verify-ca or verify-full)"
                        )));
                    }
                };
            }
            "sslrootcert" => root_cert = Some(PathBuf::from(value)),
            // `ssl=true` is the JDBC spelling; treat it as `require`.
            "ssl" if value.eq_ignore_ascii_case("true") => mode = TlsMode::Require,
            _ => {}
        }
    }
    if mode == TlsMode::Require && root_cert.is_some() {
        mode = TlsMode::VerifyCa;
    }
    let mut config: tokio_postgres::Config = cleaned.parse().map_err(|error| {
        Error::Serialization(format!(
            "invalid connection string {}: {error}",
            crate::source::redact(url)
        ))
    })?;
    config.ssl_mode(match mode {
        TlsMode::Disable => SslMode::Disable,
        TlsMode::Prefer => SslMode::Prefer,
        TlsMode::Require | TlsMode::VerifyCa | TlsMode::VerifyFull => SslMode::Require,
    });
    if config.get_password().is_none()
        && let Some(password) = lookup_password(&config)
    {
        config.password(password);
    }
    Ok(ConnectionSpec {
        config,
        mode,
        root_cert,
    })
}

/// Removes `sslmode`, `sslrootcert` and `ssl` from a connection string and
/// returns them with their (percent-decoded) values.
fn strip_tls_options(url: &str) -> Option<(String, Vec<(String, String)>)> {
    const KEYS: [&str; 3] = ["sslmode", "sslrootcert", "ssl"];
    let mut options = Vec::new();
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        let authority_start = url.find("://")? + 3;
        let host_start = url[authority_start..]
            .find('@')
            .map_or(authority_start, |i| authority_start + i + 1);
        let Some(query_start) = url[host_start..].find('?').map(|i| host_start + i) else {
            return Some((url.to_owned(), options));
        };
        let base = &url[..query_start];
        let query = &url[query_start + 1..];
        let mut kept = Vec::new();
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let key_lower = percent_decode(key).to_ascii_lowercase();
            if KEYS.contains(&key_lower.as_str()) {
                options.push((key_lower, percent_decode(value)));
            } else if !pair.is_empty() {
                kept.push(pair);
            }
        }
        let cleaned = if kept.is_empty() {
            base.to_owned()
        } else {
            format!("{base}?{}", kept.join("&"))
        };
        return Some((cleaned, options));
    }
    let mut kept = Vec::new();
    for (key, value, setting) in crate::source::keyword_value_settings(url)? {
        let key = key.to_ascii_lowercase();
        if KEYS.contains(&key.as_str()) {
            let raw = value
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
                .unwrap_or(value);
            let mut decoded = String::with_capacity(raw.len());
            let mut chars = raw.chars();
            while let Some(ch) = chars.next() {
                decoded.push(if ch == '\\' { chars.next()? } else { ch });
            }
            options.push((key, decoded));
        } else {
            kept.push(setting);
        }
    }
    Some((kept.join(" "), options))
}

pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `PGPASSWORD`, then the password file.
fn lookup_password(config: &tokio_postgres::Config) -> Option<String> {
    if let Ok(password) = std::env::var("PGPASSWORD")
        && !password.is_empty()
    {
        return Some(password);
    }
    let file = password_file()?;
    let text = read_password_file(&file)?;
    let host = match config.get_hosts().first() {
        Some(Host::Tcp(host)) => host.clone(),
        // libpq matches Unix-domain socket connections against `localhost`.
        _ => "localhost".to_owned(),
    };
    let port = config
        .get_ports()
        .first()
        .copied()
        .unwrap_or(5432)
        .to_string();
    let user = config.get_user()?.to_owned();
    let database = config.get_dbname().unwrap_or(&user).to_owned();
    pgpass_lookup(&text, &host, &port, &database, &user)
}

fn password_file() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PGPASSFILE") {
        return Some(PathBuf::from(path));
    }
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(|dir| Path::new(&dir).join("postgresql/pgpass.conf"))
    } else {
        std::env::var_os("HOME").map(|dir| Path::new(&dir).join(".pgpass"))
    }
}

fn read_password_file(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(path).ok()?;
        // libpq ignores a password file readable by group or others.
        if metadata.permissions().mode() & 0o077 != 0 {
            eprintln!(
                "pgdelta: WARNING: password file {} has group or world access; permissions \
                 should be u=rw (0600) or less",
                path.display()
            );
            return None;
        }
    }
    std::fs::read_to_string(path).ok()
}

/// Finds the first matching line of a password file. Each line is
/// `hostname:port:database:username:password`; `*` matches anything and
/// `\:` / `\\` escape a colon or backslash (libpq, "The Password File").
pub(crate) fn pgpass_lookup(
    text: &str,
    host: &str,
    port: &str,
    database: &str,
    user: &str,
) -> Option<String> {
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = Vec::with_capacity(5);
        let mut current = String::new();
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                ':' if fields.len() < 4 => fields.push(std::mem::take(&mut current)),
                _ => current.push(c),
            }
        }
        fields.push(current);
        if fields.len() != 5 {
            continue;
        }
        let matches = |pattern: &str, value: &str| pattern == "*" || pattern == value;
        if matches(&fields[0], host)
            && matches(&fields[1], port)
            && matches(&fields[2], database)
            && matches(&fields[3], user)
        {
            return Some(fields[4].clone());
        }
    }
    None
}

/// Builds the rustls client configuration for `spec`. The `ring` provider
/// is passed explicitly, so no process-wide default provider is needed.
///
/// # Errors
///
/// Returns [`Error::Io`] when `sslrootcert` cannot be read and
/// [`Error::Serialization`] when it holds no usable certificate.
pub fn tls_config(spec: &ConnectionSpec) -> Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::Serialization(format!("configuring TLS: {error}")))?;
    let config = match spec.mode {
        TlsMode::Disable | TlsMode::Prefer | TlsMode::Require => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerification { provider }))
            .with_no_client_auth(),
        TlsMode::VerifyCa | TlsMode::VerifyFull => {
            let roots = Arc::new(root_store(spec.root_cert.as_deref())?);
            let webpki = WebPkiServerVerifier::builder_with_provider(roots, provider)
                .build()
                .map_err(|error| Error::Serialization(format!("configuring TLS: {error}")))?;
            if spec.mode == TlsMode::VerifyFull {
                builder.with_webpki_verifier(webpki).with_no_client_auth()
            } else {
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(ChainOnly { inner: webpki }))
                    .with_no_client_auth()
            }
        }
    };
    Ok(config)
}

fn root_store(path: Option<&Path>) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    let Some(path) = path else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        return Ok(roots);
    };
    let certificates = CertificateDer::pem_file_iter(path)
        .map_err(|error| Error::Io {
            context: format!("reading sslrootcert {}", path.display()),
            inner: std::io::Error::other(error.to_string()),
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| {
            Error::Serialization(format!(
                "sslrootcert {} is not a PEM certificate file: {error}",
                path.display()
            ))
        })?;
    let (added, _ignored) = roots.add_parsable_certificates(certificates);
    if added == 0 {
        return Err(Error::Serialization(format!(
            "sslrootcert {} contains no usable certificate",
            path.display()
        )));
    }
    Ok(roots)
}

/// `sslmode=prefer`/`require`: encrypt, but accept any certificate. The
/// handshake signatures are still checked, so the server must hold the key
/// of the certificate it presents.
#[derive(Debug)]
struct NoVerification {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// `sslmode=verify-ca`: the chain must lead to a trusted root, the host
/// name is not compared.
#[derive(Debug)]
struct ChainOnly {
    inner: Arc<WebPkiServerVerifier>,
}

impl ServerCertVerifier for ChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        match self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn libpq_tls_options_are_stripped_and_mapped() {
        let spec = parse_connection(
            "postgres://u:p@db.example:6432/app?sslmode=require&application_name=x",
        )
        .unwrap();
        assert_eq!(spec.mode, TlsMode::Require);
        assert_eq!(spec.config.get_ssl_mode(), SslMode::Require);
        assert_eq!(spec.config.get_application_name(), Some("x"));

        let spec = parse_connection(
            "postgres://u:p@db.example/app?sslmode=verify-full&sslrootcert=%2Ftmp%2Fca.pem",
        )
        .unwrap();
        assert_eq!(spec.mode, TlsMode::VerifyFull);
        assert_eq!(spec.root_cert.as_deref(), Some(Path::new("/tmp/ca.pem")));

        // libpq: require with an explicit root certificate verifies the
        // chain like verify-ca.
        let spec =
            parse_connection("postgres://u:p@db/app?sslmode=require&sslrootcert=ca.pem").unwrap();
        assert_eq!(spec.mode, TlsMode::VerifyCa);

        // libpq's default is prefer.
        let spec = parse_connection("postgres://u:p@db/app").unwrap();
        assert_eq!(spec.mode, TlsMode::Prefer);
        assert_eq!(spec.config.get_ssl_mode(), SslMode::Prefer);

        let spec = parse_connection("host=db user=u password=p sslmode=verify-ca").unwrap();
        assert_eq!(spec.mode, TlsMode::VerifyCa);

        let error = parse_connection("postgres://u:S3cret@db/app?sslmode=bogus").unwrap_err();
        assert!(!error.to_string().contains("S3cret"), "{error}");
    }

    /// Lines and escapes follow the libpq "The Password File" section.
    #[test]
    fn pgpass_matching_follows_libpq() {
        let text = "# comment\n\
                    other:5432:*:bob:wrong\n\
                    db.example:*:app:bob:s3cr\\:et\n\
                    *:*:*:*:fallback\n";
        assert_eq!(
            pgpass_lookup(text, "db.example", "6432", "app", "bob").as_deref(),
            Some("s3cr:et")
        );
        assert_eq!(
            pgpass_lookup(text, "elsewhere", "5432", "app", "alice").as_deref(),
            Some("fallback")
        );
        assert_eq!(pgpass_lookup("h:1:d:u:p", "h", "2", "d", "u"), None);
    }
}
