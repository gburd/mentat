use serde::Deserialize;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Failed to read config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("Failed to parse config file: {0}")]
    Parse(#[from] toml::de::Error),
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub logging: LoggingConfig,
    #[serde(default)]
    pub circuit_breaker: CircuitBreakerConfig,
}

#[derive(Debug, Clone, Deserialize)]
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
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default = "default_log_format")]
    pub format: String,
}

#[derive(Debug, Clone, Deserialize)]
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

/// `MENTATD_API_KEY`; an empty value counts as unset.
fn api_key_from_env() -> Option<String> {
    std::env::var("MENTATD_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
}

impl Config {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let contents = std::fs::read_to_string(path)?;
        let mut config: Self = toml::from_str(&contents)?;
        if let Some(key) = api_key_from_env() {
            config.server.api_key = Some(key);
        }
        Ok(config)
    }

    pub fn from_env() -> Self {
        Self {
            server: ServerConfig {
                host: std::env::var("MENTATD_HOST").unwrap_or_else(|_| default_host()),
                port: std::env::var("MENTATD_PORT")
                    .ok()
                    .and_then(|p| p.parse().ok())
                    .unwrap_or_else(default_port),
                timeout: std::env::var("MENTATD_TIMEOUT")
                    .ok()
                    .and_then(|t| t.parse().ok())
                    .unwrap_or_else(default_timeout),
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
                pool_size: std::env::var("DATABASE_POOL_SIZE")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(default_pool_size),
                max_lifetime_secs: std::env::var("DATABASE_MAX_LIFETIME")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(default_max_lifetime),
            },
            logging: LoggingConfig {
                level: std::env::var("RUST_LOG").unwrap_or_else(|_| default_log_level()),
                format: std::env::var("LOG_FORMAT").unwrap_or_else(|_| default_log_format()),
            },
            circuit_breaker: CircuitBreakerConfig {
                error_threshold: std::env::var("MENTATD_CB_THRESHOLD")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(default_cb_threshold),
                window_secs: std::env::var("MENTATD_CB_WINDOW_SECS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(default_cb_window_secs),
            },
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
