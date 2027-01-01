use serde::Deserialize;
use std::fmt::Display;
use std::path::Path;
use std::str::FromStr;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Failed to read config file: {0}")]
    Io(#[from] std::io::Error),
    /// Without the line itself, which can hold a password or a key.
    #[error("Failed to parse config file: line {line}: {message}")]
    Parse { line: usize, message: String },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub logging: LoggingConfig,
    #[serde(default)]
    pub circuit_breaker: CircuitBreakerConfig,
    /// A section from before 1.23.0, which did away with the result cache.
    #[serde(default)]
    cache: Option<toml::Table>,
    /// What to tell the operator about the configuration once logging runs.
    #[serde(skip)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Seconds a request may spend waiting for a connection, and again
    /// running in the database.
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    /// Optional API key for request authentication.
    /// When set, every request except `/health` and `/metrics`, the
    /// WebSocket upgrade at `/ws` included, must carry an
    /// `Authorization: Bearer <key>` header matching this value.
    /// `MENTATD_API_KEY` overrides it.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Origins of the web pages that may call this server, such as
    /// `https://app.example.com`, or `*` for any. Requests with another
    /// `Origin` header are refused.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    /// A PostgreSQL URL or `key=value` string. `sslmode` takes libpq's
    /// `disable`, `prefer`, `require`, `verify-ca` and `verify-full`.
    pub connection_string: String,
    #[serde(default = "default_pool_size")]
    pub pool_size: usize,
    #[serde(default = "default_max_lifetime")]
    pub max_lifetime_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default = "default_log_format")]
    pub format: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CircuitBreakerConfig {
    /// Error threshold before the circuit breaker opens. Default 50.
    #[serde(default = "default_cb_threshold")]
    pub error_threshold: u64,
    /// Time window in seconds for the error counter. Default 60.
    #[serde(default = "default_cb_window_secs")]
    pub window_secs: u64,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            error_threshold: default_cb_threshold(),
            window_secs: default_cb_window_secs(),
        }
    }
}

fn default_cb_threshold() -> u64 {
    50
}

fn default_cb_window_secs() -> u64 {
    60
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    8080
}

fn default_timeout() -> u64 {
    30
}

fn default_pool_size() -> usize {
    100
}

fn default_max_lifetime() -> u64 {
    1800
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_log_format() -> String {
    "compact".to_string()
}

/// The number in an environment variable. One that can't be read counts as
/// unset, with a warning: Kubernetes sets `MENTATD_PORT=tcp://...` by itself for
/// a service that is called mentatd.
fn number<T: FromStr + Display>(name: &str, default: T, warnings: &mut Vec<String>) -> T {
    let Ok(text) = std::env::var(name) else {
        return default;
    };
    text.parse().unwrap_or_else(|_| {
        warnings.push(format!(
            "{name}={text:?} isn't a number here; using {default}"
        ));
        default
    })
}

/// `MENTATD_API_KEY`; an empty value counts as unset.
fn api_key_from_env() -> Option<String> {
    std::env::var("MENTATD_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
}

/// "invalid type: string \"s3cret\", expected u16" quotes the value. Keep what was
/// expected.
fn without_value(message: &str) -> String {
    match message.split_once(", expected ") {
        Some((found, expected)) if found.starts_with("invalid ") => format!("expected {expected}"),
        _ => message.to_string(),
    }
}

impl Config {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let contents = std::fs::read_to_string(path)?;
        let mut config: Self = toml::from_str(&contents).map_err(|e| {
            let start = e.span().map_or(0, |span| span.start);
            ConfigError::Parse {
                line: contents[..start].matches('\n').count() + 1,
                message: without_value(e.message()),
            }
        })?;
        if let Some(key) = api_key_from_env() {
            config.server.api_key = Some(key);
        }
        if config.cache.is_some() {
            let warning = "the [cache] section has no effect: mentatd has no result cache";
            config.warnings.push(warning.to_string());
        }
        Ok(config)
    }

    pub fn from_env() -> Self {
        let mut warnings = Vec::new();
        if std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("MENTATD_CACHE_")) {
            let warning = "MENTATD_CACHE_* has no effect: mentatd has no result cache";
            warnings.push(warning.to_string());
        }
        Self {
            server: ServerConfig {
                host: std::env::var("MENTATD_HOST").unwrap_or_else(|_| default_host()),
                port: number("MENTATD_PORT", default_port(), &mut warnings),
                timeout: number("MENTATD_TIMEOUT", default_timeout(), &mut warnings),
                api_key: api_key_from_env(),
                allowed_origins: std::env::var("MENTATD_ALLOWED_ORIGINS")
                    .map(|v| {
                        v.split(',')
                            .map(|o| o.trim().to_string())
                            .filter(|o| !o.is_empty())
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            database: DatabaseConfig {
                connection_string: std::env::var("DATABASE_URL")
                    .unwrap_or_else(|_| "postgresql://localhost/mentat".to_string()),
                pool_size: number("DATABASE_POOL_SIZE", default_pool_size(), &mut warnings),
                max_lifetime_secs: number(
                    "DATABASE_MAX_LIFETIME",
                    default_max_lifetime(),
                    &mut warnings,
                ),
            },
            logging: LoggingConfig {
                level: std::env::var("RUST_LOG").unwrap_or_else(|_| default_log_level()),
                format: std::env::var("LOG_FORMAT").unwrap_or_else(|_| default_log_format()),
            },
            circuit_breaker: CircuitBreakerConfig {
                error_threshold: number(
                    "MENTATD_CB_THRESHOLD",
                    default_cb_threshold(),
                    &mut warnings,
                ),
                window_secs: number(
                    "MENTATD_CB_WINDOW_SECS",
                    default_cb_window_secs(),
                    &mut warnings,
                ),
            },
            cache: None,
            warnings,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = Config::from_env();
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.port, 8080);
        assert_eq!(config.database.pool_size, 100);
    }

    #[test]
    fn test_default_server_timeout() {
        let config = Config::from_env();
        assert_eq!(config.server.timeout, 30);
    }

    #[test]
    fn test_default_database_max_lifetime() {
        let config = Config::from_env();
        assert_eq!(config.database.max_lifetime_secs, 1800);
    }

    #[test]
    fn test_default_logging() {
        let config = Config::from_env();
        assert_eq!(config.logging.level, "info");
        assert_eq!(config.logging.format, "compact");
    }

    #[test]
    fn test_default_database_url() {
        let config = Config::from_env();
        // Unless DATABASE_URL is set, should use default
        if std::env::var("DATABASE_URL").is_err() {
            assert_eq!(
                config.database.connection_string,
                "postgresql://localhost/mentat"
            );
        }
    }

    #[test]
    fn test_config_from_toml_string() {
        let toml_str = r#"
            [server]
            host = "0.0.0.0"
            port = 9090
            timeout = 60

            [database]
            connection_string = "postgresql://user:pass@host/db"
            pool_size = 20
            max_lifetime_secs = 3600

            [logging]
            level = "debug"
            format = "json"

        "#;

        let config: Config = toml::from_str(toml_str).expect("should parse");
        assert_eq!(config.server.host, "0.0.0.0");
        assert_eq!(config.server.port, 9090);
        assert_eq!(config.server.timeout, 60);
        assert_eq!(
            config.database.connection_string,
            "postgresql://user:pass@host/db"
        );
        assert_eq!(config.database.pool_size, 20);
        assert_eq!(config.database.max_lifetime_secs, 3600);
        assert_eq!(config.logging.level, "debug");
        assert_eq!(config.logging.format, "json");
    }

    #[test]
    fn test_config_from_toml_minimal() {
        // Only required fields; everything else uses defaults
        let toml_str = r#"
            [server]

            [database]
            connection_string = "postgresql://localhost/test"

            [logging]
        "#;

        let config: Config = toml::from_str(toml_str).expect("should parse");
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.port, 8080);
        assert_eq!(config.database.pool_size, 100);
    }

    #[test]
    fn unknown_settings_are_refused_and_old_ones_named() {
        let base = "[database]\nconnection_string = \"host=h\"\n[logging]\n";
        // A misspelt key must not start a server without one.
        for bad in [
            "[server]\napikey = \"k\"",
            "[server]\n[databse]\npool_size = 5",
        ] {
            let parsed = toml::from_str::<Config>(&format!("{base}{bad}"));
            assert!(parsed.unwrap_err().to_string().contains("unknown field"));
        }
        let path = std::env::temp_dir().join(format!("mentatd-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, format!("{base}[server]\napikey = \"s3cret\"")).unwrap();
        let error = Config::from_file(&path).unwrap_err().to_string();
        assert!(error.contains("line 5: unknown field `apikey`"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
        for secret in ["api_key = 918273645", "port = \"918273645\""] {
            std::fs::write(&path, format!("{base}[server]\n{secret}")).unwrap();
            let error = Config::from_file(&path).unwrap_err().to_string();
            assert!(error.contains("line 5: expected "), "{error}");
            assert!(!error.contains("918273645"), "{error}");
        }
        std::fs::write(&path, format!("{base}[server]\n[cache]\nenabled = true")).unwrap();
        let config = Config::from_file(&path);
        std::fs::remove_file(&path).unwrap();
        assert!(config.unwrap().warnings[0].contains("[cache]"));
    }

    #[test]
    fn an_unreadable_number_gives_a_warning() {
        let mut warnings = Vec::new();
        // PATH is the one variable that is surely set, and no number.
        assert_eq!(number("PATH", 30, &mut warnings), 30);
        assert!(warnings[0].starts_with("PATH="), "{warnings:?}");
        assert_eq!(number("MENTATD_NO_SUCH", 7, &mut warnings), 7);
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn test_config_from_file_nonexistent() {
        let result = Config::from_file("/nonexistent/path/config.toml");
        assert!(result.is_err());
    }

    #[test]
    fn test_config_from_invalid_toml() {
        let bad_toml = "this is not valid toml {{{{";
        let result: Result<Config, _> = toml::from_str(bad_toml);
        assert!(result.is_err());
    }
}
