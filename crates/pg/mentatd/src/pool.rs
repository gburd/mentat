use crate::config::DatabaseConfig;
use deadpool_postgres::{Hook, HookError, Manager, Pool, Runtime};
use native_tls::{Certificate, TlsConnector};
use postgres_native_tls::MakeTlsConnector;
use std::time::Duration;
use thiserror::Error;
use tokio_postgres::config::Host;

#[derive(Debug, Error)]
pub enum PoolError {
    #[error("Invalid database configuration: {0}")]
    Config(String),
}

pub type DbPool = Pool;

/// Create the connection pool. `statement_timeout` bounds every statement its
/// connections run, and the wait for a free connection; 0 means no limit.
pub fn create_pool(
    database: &DatabaseConfig,
    statement_timeout: Duration,
) -> Result<DbPool, PoolError> {
    let (connection, tls) = split_tls_options(&database.connection_string);
    let config: tokio_postgres::Config = connection.parse().map_err(invalid)?;

    let manager = Manager::new(config, tls_connector(&tls)?);
    let max_lifetime = Duration::from_secs(database.max_lifetime_secs);
    let set_timeout = format!("SET statement_timeout = {}", statement_timeout.as_millis());
    Pool::builder(manager)
        .max_size(database.pool_size)
        .wait_timeout((!statement_timeout.is_zero()).then_some(statement_timeout))
        .runtime(Runtime::Tokio1)
        .post_create(Hook::async_fn(move |client, _| {
            let set_timeout = set_timeout.clone();
            Box::pin(async move {
                client
                    .batch_execute(&set_timeout)
                    .await
                    .map_err(HookError::Backend)
            })
        }))
        // An error here makes the pool drop the connection and open another.
        .pre_recycle(Hook::sync_fn(move |_, metrics| {
            if metrics.age() > max_lifetime {
                return Err(HookError::message(
                    "the connection reached max_lifetime_secs",
                ));
            }
            Ok(())
        }))
        .build()
        .map_err(invalid)
}

/// The error with its causes, which name the option that is wrong.
fn invalid(error: impl Into<anyhow::Error>) -> PoolError {
    PoolError::Config(format!("{:#}", error.into()))
}

/// The connection string's target for the log, without the password, which can
/// be in several places of the string.
pub fn describe(connection: &str) -> String {
    let (connection, _) = split_tls_options(connection);
    // An unescaped @ in a URL's password puts the rest of it into the host, and into
    // the database's name if there is a / as well.
    let has_at = |h: &Host| matches!(h, Host::Tcp(name) if name.contains('@'));
    let misread = |c: &tokio_postgres::Config| {
        c.get_hosts().iter().any(has_at) || c.get_dbname().is_some_and(|d| d.contains('@'))
    };
    match connection.parse::<tokio_postgres::Config>() {
        Ok(c) if !misread(&c) => format!(
            "{} at {:?} port {:?} as {}",
            c.get_dbname().unwrap_or("(default)"),
            c.get_hosts(),
            c.get_ports(),
            c.get_user().unwrap_or("(default)")
        ),
        _ => "(unreadable connection string)".to_string(),
    }
}

/// libpq's certificate options, which tokio-postgres doesn't parse.
#[derive(Debug, Default, PartialEq)]
struct TlsOptions {
    verify_certificate: bool,
    verify_hostname: bool,
    root_certificate: Option<String>,
}

/// Take `sslrootcert` and the verifying `sslmode`s out of a connection string
/// (either form); a verifying mode leaves `sslmode=require` in its place.
fn split_tls_options(connection: &str) -> (String, TlsOptions) {
    let mut tls = TlsOptions::default();
    let (head, params, separator) = if connection.starts_with("postgres") {
        match connection.split_once('?') {
            Some((head, params)) => (format!("{head}?"), params, "&"),
            None => return (connection.to_string(), tls),
        }
    } else {
        (String::new(), connection, " ")
    };
    let kept: Vec<&str> = params
        .split(separator)
        .filter_map(|param| match param.split_once('=') {
            Some(("sslrootcert", path)) => {
                tls.root_certificate = Some(path.trim_matches('\'').to_string());
                None
            }
            Some(("sslmode", mode @ ("verify-ca" | "verify-full"))) => {
                tls.verify_certificate = true;
                tls.verify_hostname = mode == "verify-full";
                Some("sslmode=require")
            }
            _ => Some(param),
        })
        .collect();
    (head + &kept.join(separator), tls)
}

/// TLS as libpq does it: `sslmode=require` encrypts without checking who the
/// server is, unless a root certificate is given; `verify-ca` and
/// `verify-full` check.
fn tls_connector(options: &TlsOptions) -> Result<MakeTlsConnector, PoolError> {
    let mut builder = TlsConnector::builder();
    if let Some(path) = &options.root_certificate {
        let pem = std::fs::read(path)
            .map_err(|e| PoolError::Config(format!("can't read sslrootcert {path}: {e}")))?;
        let certificates = Certificate::stack_from_pem(&pem)
            .map_err(|e| PoolError::Config(format!("sslrootcert {path}: {e}")))?;
        for certificate in certificates {
            builder.add_root_certificate(certificate);
        }
        builder.disable_built_in_roots(true);
    }
    let verify = options.verify_certificate || options.root_certificate.is_some();
    builder.danger_accept_invalid_certs(!verify);
    builder.danger_accept_invalid_hostnames(!options.verify_hostname);
    let connector = builder
        .build()
        .map_err(|e| PoolError::Config(format!("can't set up TLS: {e}")))?;
    Ok(MakeTlsConnector::new(connector))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(connection_string: &str) -> Result<DbPool, PoolError> {
        let database = DatabaseConfig {
            connection_string: connection_string.to_string(),
            pool_size: 5,
            max_lifetime_secs: 60,
        };
        create_pool(&database, Duration::from_secs(1))
    }

    #[test]
    fn connection_strings() {
        assert!(pool("postgresql://user:pass@localhost:5432/mentat").is_ok());
        assert!(pool("host=/var/run/postgresql dbname=mentat").is_ok());
        assert!(pool("not-a-valid-connection-string").is_err());
        let error = pool("host=localhost sslmode=nonsense").err().unwrap();
        assert!(error.to_string().contains("sslmode"), "{error}");
        assert!(pool("host=localhost sslrootcert=/nonexistent.pem").is_err());
    }

    #[test]
    fn the_log_shows_no_password() {
        for connection in [
            "postgresql://app:s3cret@db:5433/mentat",
            "postgresql://app:s3cret@db:5433/mentat?sslmode=verify-full",
            "postgresql://app@db:5433/mentat?password=s3cret",
            "host=db port=5433 user=app password=s3cret dbname=mentat",
            "host=db port=5433 user=app password='s3cret@x' dbname=mentat",
        ] {
            let shown = describe(connection);
            let expected = r#"mentat at [Tcp("db")] port [5433] as app"#;
            assert_eq!(shown, expected, "{connection}");
        }
        for bad in [
            "postgresql://app:s3cret@db:port",
            "postgresql://app:s@3cret@db/mentat",
            "postgresql://app:s@db/3cret@db/mentat",
        ] {
            assert!(!describe(bad).contains("3cret"), "{bad}");
        }
    }

    #[test]
    fn verifying_sslmodes_are_split_off() {
        let (url, tls) = split_tls_options("postgresql://h/db?sslmode=verify-full&sslrootcert=/ca");
        assert_eq!(url, "postgresql://h/db?sslmode=require");
        assert!(tls.verify_certificate && tls.verify_hostname);
        assert_eq!(tls.root_certificate.as_deref(), Some("/ca"));

        let (keywords, tls) = split_tls_options("host=h sslmode=verify-ca user=u");
        assert_eq!(keywords, "host=h sslmode=require user=u");
        assert!(tls.verify_certificate && !tls.verify_hostname);

        let plain = "postgresql://h/db?sslmode=require";
        assert_eq!(
            split_tls_options(plain),
            (plain.to_string(), TlsOptions::default())
        );
    }

    /// The server isn't there, but the pool must ask for what the string says.
    #[tokio::test]
    async fn require_never_falls_back_to_clear_text() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // A server without TLS: answers the SSL request with `N`.
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut ssl_request = [0; 8];
                socket.read_exact(&mut ssl_request).await.ok();
                socket.write_all(b"N").await.ok();
            }
        });
        let url = format!("postgresql://u@127.0.0.1:{port}/db?sslmode=require");
        let Err(error) = pool(&url).unwrap().get().await else {
            panic!("connected without TLS");
        };
        assert!(
            format!("{error:?}").contains("does not support TLS"),
            "{error:?}"
        );
    }
}
