//! Connecting to Postgres, with the same defaults and variables as psql.

use std::env;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use postgres::config::Host;
use postgres::error::SqlState;
use postgres::{Client, Config, NoTls};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{WebPkiServerVerifier, verify_server_cert_signed_by_trust_anchor};
use rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::cli::{ConnectionArgs, SslMode};

/// Everything needed to open a connection, so that a new one can replace one that broke.
pub struct Connector {
    config: Config,
    sslmode: SslMode,
    sslrootcert: Option<PathBuf>,
}

impl Connector {
    pub fn new(args: &ConnectionArgs) -> Result<Connector> {
        Self::with_env(args, |name| env::var(name).ok().filter(|v| !v.is_empty()))
    }

    fn with_env(args: &ConnectionArgs, var: impl Fn(&str) -> Option<String>) -> Result<Connector> {
        let mut sslmode = args.sslmode;
        let mut sslrootcert = args.sslrootcert.clone();
        let mut config = match &args.db {
            Some(db) if db.contains("://") || db.contains('=') => {
                let (text, options) = take_ssl_options(db);
                for (name, value) in options {
                    match name.as_str() {
                        "sslmode" if sslmode.is_none() => sslmode = Some(parse_sslmode(&value)?),
                        "sslrootcert" if sslrootcert.is_none() => sslrootcert = Some(value.into()),
                        _ => {}
                    }
                }
                // The parser's error can repeat the text, which may hold a password.
                text.parse().map_err(|_| anyhow!("--db is not a valid connection string"))?
            }
            Some(name) => {
                let mut config = Config::new();
                config.dbname(name);
                config
            }
            None => Config::new(),
        };

        // The same order as psql: arguments, connection string, environment, defaults.
        if let Some(port) = args.port {
            config = without_ports(&config);
            config.port(port);
        } else if config.get_ports().is_empty() {
            let port = match var("PGPORT") {
                Some(text) => text.parse().with_context(|| format!("PGPORT is not a port: {text}"))?,
                None => 5432,
            };
            config.port(port);
        }
        if let Some(host) = &args.host {
            config = without_hosts(&config);
            config.host(host);
        } else if config.get_hosts().is_empty() && config.get_hostaddrs().is_empty() {
            let port = config.get_ports()[0];
            config.host(&var("PGHOST").unwrap_or_else(|| default_host(port)));
        }
        if let Some(user) = &args.user {
            config.user(user);
        } else if config.get_user().is_none() {
            let user = var("PGUSER").or_else(|| var("USER")).or_else(|| var("USERNAME"));
            config.user(&user.context("say which user to connect as, with --user")?);
        }
        if config.get_dbname().is_none() {
            config.dbname(&var("PGDATABASE").context("say which database to use, with --db")?);
        }
        if config.get_password().is_none() {
            if let Some(password) = var("PGPASSWORD") {
                config.password(password);
            } else if let Some(password) = home(&var).and_then(|h| password_from_file(&h, &config)) {
                config.password(password);
            }
        }
        if config.get_application_name().is_none() {
            config.application_name("jumbo");
        }
        let sslmode = match (sslmode, var("PGSSLMODE")) {
            (Some(mode), _) => mode,
            (None, Some(text)) => parse_sslmode(&text)?,
            (None, None) => SslMode::Prefer,
        };
        Ok(Connector { config, sslmode, sslrootcert })
    }

    /// Opens a connection. Asks for a password if the server wants one and none is known.
    pub fn connect(&mut self) -> Result<Client> {
        match self.try_connect() {
            Err(e) if self.config.get_password().is_none() && wants_password(&e) => {
                if !std::io::stdin().is_terminal() {
                    bail!("the server wants a password. Set PGPASSWORD or add a line to ~/.pgpass");
                }
                let user = self.config.get_user().unwrap_or_default().to_string();
                let password = rpassword::prompt_password(format!("Password for {user}: "))?;
                self.config.password(password);
                self.try_connect()
            }
            result => result,
        }
        .map_err(|e| anyhow!("cannot connect to {}: {}", self.describe(), explain(&e)))
    }

    fn try_connect(&self) -> Result<Client> {
        let mut config = self.config.clone();
        let socket = config.get_hosts().iter().any(|h| !matches!(h, Host::Tcp(_)));
        if self.sslmode == SslMode::Disable || socket {
            config.ssl_mode(postgres::config::SslMode::Disable);
            return Ok(config.connect(NoTls)?);
        }
        config.ssl_mode(match self.sslmode {
            SslMode::Prefer => postgres::config::SslMode::Prefer,
            _ => postgres::config::SslMode::Require,
        });
        Ok(config.connect(MakeRustlsConnect::new(self.tls()?))?)
    }

    fn tls(&self) -> Result<ClientConfig> {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let check = match (self.sslmode, &self.sslrootcert) {
            (SslMode::VerifyFull, _) => Check::Full,
            // As in psql, a root certificate is there to be used.
            (SslMode::VerifyCa, _) | (SslMode::Require, Some(_)) => Check::Authority,
            _ => Check::Nothing,
        };
        let builder =
            ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions()?;
        if check == Check::Nothing {
            let verifier = Arc::new(Verifier { roots: None, provider });
            return Ok(builder.dangerous().with_custom_certificate_verifier(verifier).with_no_client_auth());
        }
        let roots = Arc::new(self.roots()?);
        if check == Check::Authority {
            let verifier = Arc::new(Verifier { roots: Some(roots), provider });
            return Ok(builder.dangerous().with_custom_certificate_verifier(verifier).with_no_client_auth());
        }
        let verifier = WebPkiServerVerifier::builder_with_provider(roots, provider).build()?;
        Ok(builder.with_webpki_verifier(verifier).with_no_client_auth())
    }

    fn roots(&self) -> Result<RootCertStore> {
        let mut roots = RootCertStore::empty();
        if let Some(file) = &self.sslrootcert {
            let context = || format!("cannot read the certificate {}", file.display());
            for certificate in CertificateDer::pem_file_iter(file).with_context(context)? {
                roots.add(certificate.with_context(context)?).with_context(context)?;
            }
        } else {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        }
        if roots.is_empty() {
            bail!("no root certificates found to check the server against. Name one with --sslrootcert");
        }
        Ok(roots)
    }

    /// The server and database, without the password.
    pub fn describe(&self) -> String {
        let host = match self.config.get_hosts().first() {
            Some(Host::Tcp(name)) => name.clone(),
            #[cfg(unix)]
            Some(Host::Unix(path)) => path.display().to_string(),
            None => "the server".into(),
        };
        format!("{} on {host}", self.config.get_dbname().unwrap_or_default())
    }
}

#[derive(PartialEq)]
enum Check {
    Nothing,
    Authority,
    Full,
}

/// Checks less than rustls does by default, because the modes of Postgres ask for less:
/// `prefer` and `require` only encrypt, and `verify-ca` accepts any server name.
#[derive(Debug)]
struct Verifier {
    roots: Option<Arc<RootCertStore>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(roots) = &self.roots {
            verify_server_cert_signed_by_trust_anchor(
                &ParsedCertificate::try_from(end_entity)?,
                roots,
                intermediates,
                now,
                self.provider.signature_verification_algorithms.all,
            )?;
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, certificate, signature, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signature, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

fn wants_password(error: &anyhow::Error) -> bool {
    let Some(error) = error.downcast_ref::<postgres::Error>() else { return false };
    error.code() == Some(&SqlState::INVALID_PASSWORD)
        || error.to_string().contains("password missing")
        || std::error::Error::source(error).is_some_and(|s| s.to_string().contains("password missing"))
}

/// The whole error in one line: the context, then the message of the server or the causes.
pub fn explain(error: &anyhow::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    for cause in error.chain() {
        if let Some(db) = cause.downcast_ref::<postgres::Error>().and_then(|e| e.as_db_error()) {
            parts.push(db.message().to_string());
            parts.extend(db.detail().map(str::to_string));
            break;
        }
        let cause = cause.to_string();
        // Wrapped errors often repeat the text of their cause.
        if !parts.iter().any(|p| p.contains(&cause)) {
            parts.push(cause);
        }
    }
    parts.join(": ")
}

/// The local socket if there is one, as psql does, and otherwise localhost.
fn default_host(port: u16) -> String {
    let folder = "/var/run/postgresql";
    if cfg!(unix) && Path::new(&format!("{folder}/.s.PGSQL.{port}")).exists() {
        folder.into()
    } else {
        "localhost".into()
    }
}

fn parse_sslmode(text: &str) -> Result<SslMode> {
    Ok(match text {
        "disable" => SslMode::Disable,
        "allow" | "prefer" => SslMode::Prefer,
        "require" => SslMode::Require,
        "verify-ca" => SslMode::VerifyCa,
        "verify-full" => SslMode::VerifyFull,
        _ => bail!("unknown sslmode \"{text}\""),
    })
}

/// Takes the SSL options out of a connection string, because the parser does not know all of them.
fn take_ssl_options(text: &str) -> (String, Vec<(String, String)>) {
    let mut taken = Vec::new();
    let mut keep = |part: &&str| match part.split_once('=') {
        Some((name @ ("sslmode" | "sslrootcert"), value)) => {
            taken.push((name.to_string(), decode(value.trim_matches('\''))));
            false
        }
        _ => true,
    };
    let rest = if text.contains("://") {
        match text.split_once('?') {
            Some((base, query)) => {
                let query: Vec<&str> = query.split('&').filter(|p| keep(p)).collect();
                if query.is_empty() { base.into() } else { format!("{base}?{}", query.join("&")) }
            }
            None => text.into(),
        }
    } else if text.contains("sslmode=") || text.contains("sslrootcert=") {
        text.split(' ').filter(|p| keep(p)).collect::<Vec<_>>().join(" ")
    } else {
        text.into()
    };
    (rest, taken)
}

/// Decodes %-escapes, as in /etc%2Fssl.
fn decode(text: &str) -> String {
    let mut out = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((first, tail)) = rest.split_first() {
        let code = (*first == b'%' && tail.len() >= 2)
            .then(|| std::str::from_utf8(&tail[..2]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()))
            .flatten();
        match code {
            Some(byte) => {
                out.push(byte);
                rest = &tail[2..];
            }
            None => {
                out.push(*first);
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A copy of the configuration without its hosts. The library can only add hosts.
fn without_hosts(config: &Config) -> Config {
    let mut new = without_servers(config);
    for port in config.get_ports() {
        new.port(*port);
    }
    new
}

/// A copy of the configuration without its ports.
fn without_ports(config: &Config) -> Config {
    let mut new = without_servers(config);
    for host in config.get_hosts() {
        match host {
            Host::Tcp(name) => new.host(name),
            #[cfg(unix)]
            Host::Unix(path) => new.host_path(path),
        };
    }
    for address in config.get_hostaddrs() {
        new.hostaddr(*address);
    }
    new
}

fn without_servers(config: &Config) -> Config {
    let mut new = Config::new();
    if let Some(user) = config.get_user() {
        new.user(user);
    }
    if let Some(password) = config.get_password() {
        new.password(password);
    }
    if let Some(dbname) = config.get_dbname() {
        new.dbname(dbname);
    }
    if let Some(options) = config.get_options() {
        new.options(options);
    }
    if let Some(name) = config.get_application_name() {
        new.application_name(name);
    }
    if let Some(timeout) = config.get_connect_timeout() {
        new.connect_timeout(*timeout);
    }
    new
}

fn home(var: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    var(if cfg!(windows) { "APPDATA" } else { "HOME" }).map(PathBuf::from)
}

/// Finds the password in psql's password file.
fn password_from_file(home: &Path, config: &Config) -> Option<String> {
    let file = if cfg!(windows) { home.join("postgresql/pgpass.conf") } else { home.join(".pgpass") };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&file).ok()?.permissions().mode() & 0o077 != 0 {
            eprintln!("note: {} is ignored because others can read it. Run: chmod 600 {0}", file.display());
            return None;
        }
    }
    let host = match config.get_hosts().first()? {
        Host::Tcp(name) => name.clone(),
        #[cfg(unix)]
        Host::Unix(_) => "localhost".into(),
    };
    let wanted = [
        host,
        config.get_ports().first()?.to_string(),
        config.get_dbname()?.to_string(),
        config.get_user()?.to_string(),
    ];
    find_password(&std::fs::read_to_string(file).ok()?, &wanted)
}

fn find_password(text: &str, wanted: &[String; 4]) -> Option<String> {
    text.lines().filter(|l| !l.starts_with('#')).find_map(|line| {
        let mut fields = vec![String::new()];
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => fields.last_mut()?.extend(chars.next()),
                ':' if fields.len() < 5 => fields.push(String::new()),
                c => fields.last_mut()?.push(c),
            }
        }
        let matches = fields.len() == 5 && fields.iter().zip(wanted).all(|(f, w)| f == "*" || f == w);
        if matches { fields.pop() } else { None }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connector(args: &ConnectionArgs, env: &[(&str, &str)]) -> Result<Connector> {
        Connector::with_env(args, |name| env.iter().find(|(n, _)| *n == name).map(|(_, v)| v.to_string()))
    }

    fn db(text: &str) -> ConnectionArgs {
        ConnectionArgs { db: Some(text.into()), ..ConnectionArgs::default() }
    }

    #[test]
    fn connection_strings_keep_their_parts() {
        let c = connector(
            &db("postgres://me:pw@example.org:6000/gis?sslmode=verify-full&connect_timeout=3"),
            &[("PGHOST", "other"), ("PGUSER", "other")],
        )
        .unwrap();
        assert_eq!(c.config.get_hosts(), &[Host::Tcp("example.org".into())]);
        assert_eq!(c.config.get_ports(), &[6000]);
        assert_eq!(c.config.get_user(), Some("me"));
        assert_eq!(c.config.get_dbname(), Some("gis"));
        assert!(c.config.get_connect_timeout().is_some());
        assert!(c.sslmode == SslMode::VerifyFull);
        assert_eq!(c.describe(), "gis on example.org");
    }

    #[test]
    fn arguments_win_over_the_connection_string() {
        let args = ConnectionArgs {
            host: Some("new".into()),
            port: Some(7000),
            user: Some("you".into()),
            ..db("host=old port=6000 user=me password=pw dbname=gis sslmode=require")
        };
        let c = connector(&args, &[]).unwrap();
        assert_eq!(c.config.get_hosts(), &[Host::Tcp("new".into())]);
        assert_eq!(c.config.get_ports(), &[7000]);
        assert_eq!(c.config.get_user(), Some("you"));
        assert_eq!(c.config.get_password(), Some(&b"pw"[..]));
        assert!(c.sslmode == SslMode::Require);
    }

    #[test]
    fn environment_fills_the_gaps() {
        let env = [("PGHOST", "h"), ("PGPORT", "6543"), ("PGUSER", "u"), ("PGPASSWORD", "p")];
        let c = connector(&db("gis"), &env).unwrap();
        assert_eq!(c.config.get_hosts(), &[Host::Tcp("h".into())]);
        assert_eq!(c.config.get_ports(), &[6543]);
        assert_eq!(c.config.get_password(), Some(&b"p"[..]));
        assert!(c.sslmode == SslMode::Prefer);
        assert!(connector(&ConnectionArgs::default(), &env).is_err());
    }

    #[test]
    fn a_bad_connection_string_does_not_leak_the_password() {
        let error = connector(&db("postgres://me:secret@host:notaport/db"), &[]).err().unwrap();
        assert!(!format!("{error:?}").contains("secret"));
    }

    #[test]
    fn password_file_lines() {
        let wanted = ["h", "5432", "gis", "me"].map(String::from);
        let file = "# comment\nother:*:*:*:no\nh:5432:*:me:a\\:b\\\\c\n*:*:*:*:last\n";
        assert_eq!(find_password(file, &wanted), Some("a:b\\c".into()));
        assert_eq!(find_password("h:5432:gis\n", &wanted), None);
    }

    #[test]
    fn ssl_options_are_taken_out() {
        let (rest, taken) = take_ssl_options("postgres://h/db?sslrootcert=%2Fa%2Fb.pem&options=x");
        assert_eq!(rest, "postgres://h/db?options=x");
        assert_eq!(taken, [("sslrootcert".to_string(), "/a/b.pem".to_string())]);
    }
}
