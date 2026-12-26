//! Configuration: optional TOML file, overridden by `RUSTBUCKET_*` environment variables.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use ipnet::IpNet;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Address the HTTP server binds to (plain HTTP, TLS is terminated by the nginx next to it, or by your reverse proxy).
    pub listen: SocketAddr,
    /// Public URL of the server, e.g. `https://cloud.example.com`. Takes precedence over
    /// forwarded headers when set.
    pub base_url: Option<String>,
    /// Proxies whose `X-Forwarded-*` headers are trusted.
    pub trusted_proxies: Vec<IpNet>,
    pub database_url: String,
    pub data_dir: PathBuf,
    /// Emit logs as JSON lines.
    pub log_json: bool,
    /// Run pending migrations on `serve`.
    pub auto_migrate: bool,
    /// Largest accepted file in bytes (plain PUT, chunk upload total); 0 = unlimited.
    /// Temporary dev limit: 1 GiB until large-file runs are done on a bigger disk.
    pub max_file_size: u64,
    /// Days a deleted item stays in the trash bin (0 = keep until emptied by hand).
    pub trash_retention_days: u32,
    /// Days an old file version is kept (0 = no age limit).
    pub version_retention_days: u32,
    /// Most old versions kept per file (the oldest go first).
    pub versions_max: u32,
    /// Bearer token for `GET /metrics`; the endpoint does not exist (404) while this is unset.
    pub metrics_token: Option<String>,
    /// The live editor for .md/.txt files (WebSocket); `false` makes its routes answer 404.
    pub editor: bool,
    /// Largest text the live editor opens or keeps (bytes).
    pub editor_max_bytes: u64,
    /// Most write requests (PUT, MKCOL, DELETE, MOVE, COPY, PROPPATCH) served at the same time, all users together; 0 = no limit.
    /// Beyond it a request waits a few seconds, then gets 503 + `Retry-After`.
    pub write_limit: u32,
    /// Same, per user (named in the Basic auth header); the surplus gets 503 + `Retry-After` at once; 0 = no limit.
    pub write_limit_per_user: u32,
    /// A request body that sends no byte for this many seconds is aborted (and its temp file removed); 0 = no limit.
    pub upload_idle_secs: u64,
    /// Longest a PROPFIND / REPORT / SEARCH may take (and, times 5, a MOVE/COPY/DELETE/MKCOL), seconds; 0 = no limit.
    pub query_timeout_secs: u64,
    /// Minutes between two background scans that pick up files copied into the data folder by hand; 0 = off.
    pub scan_interval_mins: u64,
    /// Local time window `HH:MM-HH:MM` (server time zone, TZ) in which those scans run.
    pub scan_window: String,
    /// A file modified less than this many seconds ago is left for the next scan (a copy may still run).
    pub scan_settle_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([0, 0, 0, 0], 8080)),
            base_url: None,
            trusted_proxies: Vec::new(),
            database_url: "sqlite:///db/rustbucket.db".into(),
            data_dir: PathBuf::from("/data"),
            log_json: true,
            auto_migrate: true,
            max_file_size: 1 << 30,
            trash_retention_days: 30,
            version_retention_days: 90,
            versions_max: 50,
            metrics_token: None,
            editor: true,
            editor_max_bytes: 2 << 20,
            write_limit: 64,
            write_limit_per_user: 8,
            upload_idle_secs: 60,
            query_timeout_secs: 120,
            scan_interval_mins: 10,
            scan_window: "05:59-23:59".into(),
            scan_settle_secs: 60,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file {0}: {1}")]
    Read(PathBuf, std::io::Error),
    #[error("invalid config file: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid value for {0}: {1}")]
    Env(&'static str, String),
}

impl Config {
    pub fn from_toml(s: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(s)?)
    }

    /// Load the optional file, then apply overrides from `lookup` (normally the process env).
    pub fn load(
        file: Option<&Path>,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let mut cfg = match file {
            Some(p) => Self::from_toml(
                &std::fs::read_to_string(p).map_err(|e| ConfigError::Read(p.into(), e))?,
            )?,
            None => Self::default(),
        };
        cfg.apply_env(lookup)?;
        Ok(cfg)
    }

    pub fn apply_env(
        &mut self,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<(), ConfigError> {
        fn parse<T: std::str::FromStr>(key: &'static str, v: &str) -> Result<T, ConfigError>
        where
            T::Err: std::fmt::Display,
        {
            v.trim()
                .parse()
                .map_err(|e: T::Err| ConfigError::Env(key, e.to_string()))
        }
        if let Some(v) = lookup("RUSTBUCKET_LISTEN") {
            self.listen = parse("RUSTBUCKET_LISTEN", &v)?;
        }
        if let Some(v) = lookup("RUSTBUCKET_BASE_URL") {
            self.base_url =
                Some(v.trim().trim_end_matches('/').to_string()).filter(|s| !s.is_empty());
        }
        if let Some(v) = lookup("RUSTBUCKET_TRUSTED_PROXIES") {
            self.trusted_proxies = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| parse("RUSTBUCKET_TRUSTED_PROXIES", s))
                .collect::<Result<_, _>>()?;
        }
        if let Some(v) = lookup("RUSTBUCKET_DATABASE_URL") {
            self.database_url = v;
        }
        if let Some(v) = lookup("RUSTBUCKET_DATA_DIR") {
            self.data_dir = v.into();
        }
        if let Some(v) = lookup("RUSTBUCKET_LOG_JSON") {
            self.log_json = parse("RUSTBUCKET_LOG_JSON", &v)?;
        }
        if let Some(v) = lookup("RUSTBUCKET_AUTO_MIGRATE") {
            self.auto_migrate = parse("RUSTBUCKET_AUTO_MIGRATE", &v)?;
        }
        if let Some(v) = lookup("RUSTBUCKET_TRASH_RETENTION_DAYS") {
            self.trash_retention_days = parse("RUSTBUCKET_TRASH_RETENTION_DAYS", &v)?;
        }
        if let Some(v) = lookup("RUSTBUCKET_VERSION_RETENTION_DAYS") {
            self.version_retention_days = parse("RUSTBUCKET_VERSION_RETENTION_DAYS", &v)?;
        }
        if let Some(v) = lookup("RUSTBUCKET_METRICS_TOKEN") {
            self.metrics_token = Some(v.trim().to_string()).filter(|t| !t.is_empty());
        }
        if let Some(v) = lookup("RUSTBUCKET_VERSIONS_MAX") {
            self.versions_max = parse("RUSTBUCKET_VERSIONS_MAX", &v)?;
        }
        if let Some(v) = lookup("RUSTBUCKET_EDITOR") {
            self.editor = parse("RUSTBUCKET_EDITOR", &v)?;
        }
        if let Some(v) = lookup("RUSTBUCKET_EDITOR_MAX_BYTES") {
            self.editor_max_bytes = parse("RUSTBUCKET_EDITOR_MAX_BYTES", &v)?;
        }
        if let Some(v) = lookup("RUSTBUCKET_MAX_FILE_SIZE") {
            self.max_file_size = parse("RUSTBUCKET_MAX_FILE_SIZE", &v)?;
        }
        for (key, field) in [
            ("RUSTBUCKET_WRITE_LIMIT", &mut self.write_limit),
            (
                "RUSTBUCKET_WRITE_LIMIT_PER_USER",
                &mut self.write_limit_per_user,
            ),
        ] {
            if let Some(v) = lookup(key) {
                *field = parse(key, &v)?;
            }
        }
        for (key, field) in [
            (
                "RUSTBUCKET_SCAN_INTERVAL_MINS",
                &mut self.scan_interval_mins,
            ),
            ("RUSTBUCKET_SCAN_SETTLE_SECS", &mut self.scan_settle_secs),
            ("RUSTBUCKET_UPLOAD_IDLE_SECS", &mut self.upload_idle_secs),
            (
                "RUSTBUCKET_QUERY_TIMEOUT_SECS",
                &mut self.query_timeout_secs,
            ),
        ] {
            if let Some(v) = lookup(key) {
                *field = parse(key, &v)?;
            }
        }
        if let Some(v) = lookup("RUSTBUCKET_SCAN_WINDOW") {
            parse_window(&v).ok_or_else(|| {
                ConfigError::Env("RUSTBUCKET_SCAN_WINDOW", "expected HH:MM-HH:MM".into())
            })?;
            self.scan_window = v.trim().into();
        }
        Ok(())
    }

    /// `true` if a file of `size` bytes may be stored.
    pub fn allows_size(&self, size: u64) -> bool {
        self.max_file_size == 0 || size <= self.max_file_size
    }

    pub fn is_trusted_proxy(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.trusted_proxies.iter().any(|n| n.contains(&ip))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn defaults() {
        let c = Config::load(None, env(&[])).unwrap();
        assert_eq!(c.listen.port(), 8080);
        assert!(c.base_url.is_none() && c.trusted_proxies.is_empty());
    }

    #[test]
    fn toml_then_env_override() {
        let mut c = Config::from_toml(
            "base_url = \"https://a.example.com\"\ntrusted_proxies = [\"10.0.0.0/8\"]\nlisten = \"127.0.0.1:9000\"",
        )
        .unwrap();
        assert_eq!(c.listen.port(), 9000);
        c.apply_env(env(&[
            ("RUSTBUCKET_BASE_URL", "https://b.example.com/"),
            ("RUSTBUCKET_TRUSTED_PROXIES", "172.16.0.0/12, ::1/128"),
        ]))
        .unwrap();
        assert_eq!(c.base_url.as_deref(), Some("https://b.example.com"));
        assert_eq!(c.trusted_proxies.len(), 2);
    }

    #[test]
    fn rejects_unknown_keys_and_bad_values() {
        assert!(Config::from_toml("bogus = 1").is_err());
        let mut c = Config::default();
        assert!(
            c.apply_env(env(&[("RUSTBUCKET_TRUSTED_PROXIES", "nope")]))
                .is_err()
        );
        assert!(c.apply_env(env(&[("RUSTBUCKET_LISTEN", "x")])).is_err());
    }

    #[test]
    fn trusted_proxy_matching_incl_mapped_v6() {
        let c = Config {
            trusted_proxies: vec!["172.18.0.0/16".parse().unwrap()],
            ..Config::default()
        };
        assert!(c.is_trusted_proxy("172.18.0.5".parse().unwrap()));
        assert!(c.is_trusted_proxy("::ffff:172.18.0.5".parse().unwrap()));
        assert!(!c.is_trusted_proxy("10.0.0.1".parse().unwrap()));
    }
}

/// `"08:00-22:00"` -> minutes since midnight (start, end). A window that wraps midnight is allowed.
pub fn parse_window(s: &str) -> Option<(u32, u32)> {
    let hm = |t: &str| {
        let (h, m) = t.trim().split_once(':')?;
        let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    };
    let (a, b) = s.split_once('-')?;
    Some((hm(a)?, hm(b)?))
}

/// Is `minute` (of the local day) inside the window? Start inclusive, end exclusive.
pub fn in_window((start, end): (u32, u32), minute: u32) -> bool {
    if start <= end {
        (start..end).contains(&minute)
    } else {
        minute >= start || minute < end
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;

    #[test]
    fn window() {
        let w = parse_window("08:00-22:00").unwrap();
        assert!(!in_window(w, 7 * 60 + 59));
        assert!(in_window(w, 8 * 60));
        assert!(in_window(w, 21 * 60 + 59));
        assert!(!in_window(w, 22 * 60));
        let night = parse_window("22:00-06:00").unwrap();
        assert!(
            in_window(night, 23 * 60) && in_window(night, 5 * 60) && !in_window(night, 12 * 60)
        );
        assert!(parse_window("8-22").is_none() && parse_window("25:00-26:00").is_none());
    }
}
