//! Server configuration.
//!
//! `server.toml` carries paths and policy; it never holds plaintext
//! passwords or token contents. Every setting can be overridden from the
//! CLI, and the resolved configuration is the single source of truth for
//! startup, `init`, and `owner create`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ipnet::IpNet;

use serde::Deserialize;
use thiserror::Error;

use crate::capacity::CapacityConfig;
use crate::database::{
    PostgresConnectConfig, PostgresHost, PostgresPassword, PostgresSecretError, PostgresSslMode,
    ServerDatabaseConfig, StorageConfig,
};

/// Default listen address when neither the config file nor CLI flags set one.
pub const DEFAULT_LISTEN: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8080);

/// Default loopback address for the disabled-by-default metrics listener.
pub const DEFAULT_METRICS_LISTEN: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 9090);

/// SQLite file name relative to the state directory.
pub const DEFAULT_DB_FILE: &str = "platpulse.db";

/// Pepper file name relative to the state directory when the config file
/// does not point at a dedicated secrets path (production deployments put
/// it under `/etc/platpulse/secrets/`).
pub const DEFAULT_PEPPER_FILE: &str = "server-pepper";

/// Default installed WebUI root for release packages.
pub const DEFAULT_WEB_ROOT: &str = "/usr/share/platpulse/web";

/// Settings read from `server.toml`. All fields are optional: the CLI and
/// built-in defaults fill the gaps, so a minimal local config only needs
/// the paths `init` must create.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServerConfigFile {
    /// Directory that holds Server state (the SQLite file by default).
    pub state_dir: Option<PathBuf>,
    /// SQLite database file; defaults to `<state_dir>/platpulse.db`.
    pub db_path: Option<PathBuf>,
    /// Standalone pepper secret file; defaults to `<state_dir>/server-pepper`.
    pub pepper_file: Option<PathBuf>,
    /// Built WebUI root (`index.html` plus `assets/`); defaults to the
    /// release installation directory when not specified.
    pub web_root: Option<PathBuf>,
    /// Dedicated backup directory for offline backup artifacts. Must never
    /// point at the Server state directory; when absent the backup surface
    /// reports NotConfigured and `platpulse-server backup` refuses.
    pub backup_dir: Option<PathBuf>,
    /// Optional mount point the backup directory must live on. When set,
    /// offline backup creation fails closed unless the directory is under this
    /// mount, on that mount's distinct filesystem, and off the live database
    /// filesystem (ADR 0008). Restore is deliberately not gated by it.
    pub backup_required_mount: Option<PathBuf>,
    /// Address the HTTP listener binds to; defaults to `127.0.0.1:8080`.
    pub listen: Option<SocketAddr>,
    /// Origin the Server validates login requests against, e.g.
    /// `https://platpulse.example.com`. Defaults to `http://<listen>`.
    pub public_base_url: Option<String>,
    /// Explicit development mode: uses a separate non-`__Host-` cookie
    /// without `Secure` (design §10.3). Production cookies always use
    /// `__Host-platpulse_session` with `Secure`.
    pub development: Option<bool>,
    /// Explicitly trusted reverse-proxy source CIDRs. Empty means no proxy
    /// headers are trusted and non-loopback plaintext remains refused.
    pub trusted_proxy_cidrs: Option<Vec<String>>,
    /// Scheme asserted by a configured trusted proxy (`http` or `https`).
    pub trusted_proxy_scheme: Option<String>,
    /// Explicit native Rustls HTTPS configuration. When present, both files
    /// are required and the Server starts only after the private key passes
    /// the strict sensitive-file checks.
    pub tls: Option<TlsSectionFile>,
    /// Optional GeoLite2 Country database configuration. The Server never
    /// downloads the file or stores MaxMind credentials.
    pub geo: Option<GeoSectionFile>,
    /// Optional Server-side Validator Provider configuration.
    pub validator_provider: Option<ValidatorProviderSectionFile>,
    /// Notification channel configuration. The TOML carries
    /// only the token file reference and the destination, never token
    /// contents.
    pub notifications: Option<NotificationsSectionFile>,
    /// Optional dedicated internal Prometheus metrics listener.
    pub metrics: Option<MetricsSectionFile>,
    /// Optional capacity visibility and low-space protection policy
    /// (design §11.5, issue #212).
    pub capacity: Option<CapacitySectionFile>,
    /// Optional Storage Backend selection (ADR 0013, issue #255). Absent means
    /// the SQLite backend, which is the only backend a deployment that never
    /// declares this section has ever used.
    pub storage: Option<StorageSectionFile>,
}

/// The optional `[storage]` section (ADR 0013, issue #255).
///
/// A backend is selected explicitly, by name, inside this section. Neither a
/// connection string, a libpq environment variable, nor the presence of
/// `db_path` selects PostgreSQL: an operator always states the intent.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StorageSectionFile {
    /// Backend selector: `sqlite` (default) or `postgres`.
    pub backend: Option<String>,
    /// Connection settings for the PostgreSQL backend. Present only together
    /// with `backend = "postgres"`.
    pub postgres: Option<PostgresSectionFile>,
}

/// `[storage.postgres]`: every setting the PostgreSQL connection needs.
///
/// There is deliberately no `url`/`dsn` key and no password key. The password
/// lives in a private file the Server user owns, named by `password_file`,
/// so it never enters `server.toml`, the process environment, or a log line.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PostgresSectionFile {
    /// Host name or IP address of the server reached over TCP, or the absolute
    /// path of the directory holding its Unix-domain socket.
    pub host: Option<String>,
    /// TCP port (default 5432; ignored for a Unix-domain socket).
    pub port: Option<u16>,
    /// Database name.
    pub database: Option<String>,
    /// Role the Server connects as; it must own the schema (ADR 0013).
    pub user: Option<String>,
    /// Private file holding the password on a single line.
    pub password_file: Option<PathBuf>,
    /// TLS policy: `disable` (Unix-domain socket only), `verify-ca`, or
    /// `verify-full` (default for TCP).
    pub sslmode: Option<String>,
    /// PEM root certificate the server certificate is verified against.
    pub ssl_root_cert_file: Option<PathBuf>,
    /// Connection timeout in seconds (default 10).
    pub connect_timeout_secs: Option<u64>,
    /// Ownership heartbeat interval in seconds (default 5).
    pub ownership_heartbeat_secs: Option<u64>,
}

/// The optional `[capacity]` section (design §11.5, issue #212).
///
/// Enabling protection requires both thresholds to be declared. The Server
/// deliberately invents no default here: a free-space floor is a claim about a
/// deployment this process has never measured, and a fabricated GiB number
/// would be exactly the kind of unverified promise the issue refuses.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CapacitySectionFile {
    /// Whether optional history may be paused when free space runs short.
    /// Presence of the section alone does not enable it; the default is off.
    pub enabled: Option<bool>,
    /// Free-space floor in bytes: below this, optional history pauses.
    pub pause_below_bytes: Option<u64>,
    /// Free-space level in bytes: at or above this, optional history resumes.
    pub resume_above_bytes: Option<u64>,
    /// Sampling cadence in seconds.
    pub sample_interval_seconds: Option<u64>,
}

/// The optional `[metrics]` section. Presence enables metrics unless
/// explicitly disabled; its default address is loopback-only.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MetricsSectionFile {
    pub enabled: Option<bool>,
    pub listen: Option<SocketAddr>,
}

/// The optional `[geo]` section. Only an operator-provided database path is
/// accepted; credentials and downloader settings are intentionally absent.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GeoSectionFile {
    pub mmdb_path: Option<PathBuf>,
}

/// `[tls]` enables direct native Rustls HTTPS. Certificate automation and
/// in-process reload are intentionally outside the Server configuration.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TlsSectionFile {
    /// PEM certificate chain presented by the Server.
    pub cert_chain_file: Option<PathBuf>,
    /// PEM private key. This path is validated as a private regular file.
    pub private_key_file: Option<PathBuf>,
}

/// `[validator_provider]` configures the Server-side PlatScan adapter.
/// Provider credentials are intentionally not part of this section. Each
/// registered Network key is bound to its own PlatScan deployment base URL:
/// the detail request carries no Network selector, so a shared allowlist
/// cannot prove that one deployment serves several Networks (#154).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ValidatorProviderSectionFile {
    /// Explicit Network key → PlatScan deployment base URL bindings (1..=64).
    pub networks: Option<BTreeMap<String, String>>,
    pub refresh_seconds: Option<u64>,
    pub timeout_seconds: Option<u64>,
    /// IANA timezone used for Validator daily and calendar-month buckets.
    pub timezone: Option<String>,
}

/// `[notifications.telegram]`: the approved Telegram delivery path. The
/// provider token lives in a dedicated secret file referenced by
/// `token_file`; this file never holds the token itself.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TelegramChannelFile {
    pub enabled: Option<bool>,
    pub token_file: Option<PathBuf>,
    pub chat_id: Option<String>,
    /// Maximum automatic attempts (including the first) before a Delivery
    /// reaches DeadLetter; defaults to 5.
    pub max_attempts: Option<u32>,
    /// Exponential backoff base in seconds; defaults to 60.
    pub retry_base_seconds: Option<u32>,
}

/// The `[notifications]` section of `server.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NotificationsSectionFile {
    pub telegram: Option<TelegramChannelFile>,
    /// Minimum seconds between accepted Owner test requests; defaults to 30.
    pub test_cooldown_seconds: Option<u32>,
    /// Seconds a Server request result stays queryable; defaults to 86400.
    pub dedup_retention_seconds: Option<u32>,
}

/// Per-setting overrides from the `serve` CLI flags.
#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub db_path: Option<PathBuf>,
    pub pepper_file: Option<PathBuf>,
    pub web_root: Option<PathBuf>,
    pub backup_dir: Option<PathBuf>,
    pub geo_mmdb: Option<PathBuf>,
    pub listen: Option<SocketAddr>,
    pub base_url: Option<String>,
    pub development: bool,
    pub tls_cert_chain_file: Option<PathBuf>,
    pub tls_private_key_file: Option<PathBuf>,
}

/// Fully resolved Server settings.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Config file the settings were loaded from, when one was used.
    pub config_path: Option<PathBuf>,
    pub state_dir: PathBuf,
    pub db_path: PathBuf,
    pub pepper_file: PathBuf,
    pub web_root: Option<PathBuf>,
    pub backup_dir: Option<PathBuf>,
    pub listen: SocketAddr,
    /// Exact origin used for strict login validation and cookie policy.
    pub public_base_url: String,
    pub development: bool,
    /// Native Rustls HTTPS files, when configured.
    pub tls: Option<NativeTlsConfig>,
    pub trusted_proxy_cidrs: Vec<IpNet>,
    pub trusted_proxy_scheme: Option<String>,
    /// Resolved optional GeoLite2 Country database path.
    pub geo: Option<PathBuf>,
    /// Resolved optional Validator Provider settings.
    pub validator_provider: Option<ValidatorProviderConfig>,
    /// Resolved notification channels.
    pub notifications: NotificationChannels,
    /// Dedicated internal metrics listener policy.
    pub metrics: MetricsConfig,
    /// Optional mount the backup directory must live on (ADR 0008).
    pub backup_required_mount: Option<PathBuf>,
    /// Resolved capacity visibility and low-space protection policy
    /// (design §11.5, issue #212).
    pub capacity: CapacityConfig,
    /// Resolved Storage Backend selection (ADR 0013, issue #255).
    pub storage: StorageSettings,
}

/// The Storage Backend a resolved deployment stores its data in (ADR 0013).
#[derive(Debug, Clone, Default)]
pub enum StorageSettings {
    /// The default: one Server SQLite file at `db_path`.
    #[default]
    Sqlite,
    /// A PostgreSQL database reached with explicit connection settings.
    Postgres(PostgresSettings),
}

/// Resolved PostgreSQL connection settings.
///
/// The password is deliberately absent: `[storage.postgres]` names a private
/// password file and [`ServerConfig::storage_config`] reads it only when the
/// backend is actually opened, so it never enters this struct, a log line, or
/// a DTO.
#[derive(Debug, Clone)]
pub struct PostgresSettings {
    pub host: PostgresHost,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password_file: PathBuf,
    pub ssl_mode: PostgresSslMode,
    pub ssl_root_cert: Option<PathBuf>,
    pub connect_timeout: Duration,
    pub ownership_heartbeat: Duration,
}

/// Default PostgreSQL TCP port.
pub const DEFAULT_POSTGRES_PORT: u16 = 5432;
/// Bounds applied to both PostgreSQL timer settings. The upper bound keeps a
/// mistyped value (for example `3600`) from delaying a connection attempt for
/// an hour before the Server reports it.
pub const MIN_POSTGRES_TIMER_SECONDS: u64 = 1;
pub const MAX_POSTGRES_TIMER_SECONDS: u64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricsConfig {
    pub enabled: bool,
    pub listen: SocketAddr,
}

#[derive(Debug, Clone)]
pub struct NativeTlsConfig {
    pub cert_chain_file: PathBuf,
    pub private_key_file: PathBuf,
}
#[derive(Debug, Clone)]
pub struct ValidatorProviderConfig {
    /// Explicit Network key → PlatScan deployment base URL bindings.
    pub networks: BTreeMap<String, String>,
    pub refresh_seconds: u64,
    pub timeout_seconds: u64,
    pub timezone: String,
}

impl ValidatorProviderConfig {
    /// A last-good observation is stale once it is older than two refresh
    /// intervals (default 120s at the 60s default refresh), so a valid slower
    /// refresh setting does not immediately look stale (#154).
    pub fn stale_after_seconds(&self) -> i64 {
        (self.refresh_seconds as i64).saturating_mul(2).max(1)
    }
}

/// Resolved Telegram channel policy. Present only when the channel is
/// configured in `server.toml`.
#[derive(Debug, Clone)]
pub struct TelegramChannel {
    pub enabled: bool,
    /// Path to the secret file holding the Bot API token. The WebUI, logs,
    /// Audit rows, and DTOs only ever see a redacted reference to this path.
    pub token_file: PathBuf,
    /// Destination chat identifier; DTOs only ever see a redacted summary.
    pub chat_id: String,
    pub max_attempts: u32,
    pub retry_base_seconds: u32,
}

/// Default seconds between Owner test requests. A test performs a real
/// external Telegram send, so a cooldown prevents a double-click or a
/// repeated HTTP request from producing a second message while still letting
/// an Owner retry after reading the previous result. The upper bound matches
/// `retry_base_seconds` so operators reason in one unit.
pub const DEFAULT_TEST_COOLDOWN_SECONDS: u32 = 30;
pub const MIN_TEST_COOLDOWN_SECONDS: u32 = 1;
pub const MAX_TEST_COOLDOWN_SECONDS: u32 = 3600;

/// Default seconds a Server request/result association stays queryable. A
/// lost response or a Server restart must still reconcile to the original
/// command, so the window is long (24h) but bounded (7d) to keep the small
/// ledger prunable.
pub const DEFAULT_DEDUP_RETENTION_SECONDS: u32 = 86_400;
pub const MIN_DEDUP_RETENTION_SECONDS: u32 = 60;
pub const MAX_DEDUP_RETENTION_SECONDS: u32 = 604_800;

/// Resolved notification channels and request policy. A channel is present
/// only when it is configured in `server.toml`; unconfigured channels create
/// no Deliveries. Provider tokens never enter the WebUI, logs, or Audit.
#[derive(Debug, Clone)]
pub struct NotificationChannels {
    pub telegram: Option<TelegramChannel>,
    /// Minimum seconds between accepted Owner test requests.
    pub test_cooldown_seconds: u32,
    /// Seconds a Server request/result association stays queryable.
    pub dedup_retention_seconds: u32,
}

impl Default for NotificationChannels {
    fn default() -> Self {
        Self {
            telegram: None,
            test_cooldown_seconds: DEFAULT_TEST_COOLDOWN_SECONDS,
            dedup_retention_seconds: DEFAULT_DEDUP_RETENTION_SECONDS,
        }
    }
}

impl NotificationChannels {
    /// The configured Telegram channel, if any.
    pub fn telegram(&self) -> Option<&TelegramChannel> {
        self.telegram.as_ref()
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("state_dir is required in {path} for `init`")]
    MissingStateDir { path: PathBuf },
    #[error("invalid public_base_url in {path}: {reason}")]
    InvalidBaseUrl { path: PathBuf, reason: String },
    #[error("invalid trusted proxy CIDR: {0}")]
    InvalidTrustedProxyCidr(String),
    #[error("invalid trusted proxy scheme: {0}")]
    InvalidTrustedProxyScheme(String),
    #[error("invalid native TLS configuration in {path}: {reason}")]
    InvalidTlsConfiguration { path: PathBuf, reason: String },
    #[error("invalid Validator analytics IANA timezone in {path}: {timezone}")]
    InvalidValidatorTimezone { path: PathBuf, timezone: String },
    #[error("invalid Validator Provider configuration in {path}: {reason}")]
    InvalidValidatorProvider { path: PathBuf, reason: String },
    #[error("notifications.telegram.token_file is required in {path}")]
    MissingTelegramTokenFile { path: PathBuf },
    #[error("notifications.telegram.chat_id is required in {path}")]
    MissingTelegramChatId { path: PathBuf },
    #[error("invalid notification policy in {path}: {reason}")]
    InvalidNotificationPolicy { path: PathBuf, reason: String },
    #[error("backup_dir must not point at the Server state directory in {path} (ADR 0008)")]
    InvalidBackupDir { path: PathBuf },
    #[error(
        "`[backup_schedule]` was retired by ADR 0008: the Server no longer creates backup artifacts. Delete the `[backup_schedule]` section and run `platpulse-server backup` in an offline backup window (docs/adr/0008-offline-server-backup.md), in {path}"
    )]
    RetiredBackupSchedule { path: PathBuf },
    #[error(
        "backup_required_mount requires both an absolute mount point and a configured backup_dir in {path}"
    )]
    InvalidBackupRequiredMount { path: PathBuf },
    #[error("invalid capacity protection policy in {path}: {reason}")]
    InvalidCapacity { path: PathBuf, reason: String },
    #[error("invalid [storage] configuration in {path}: {reason}")]
    InvalidStorage { path: PathBuf, reason: String },
    #[error(
        "db_path must not be set in {path} when the PostgreSQL Storage Backend is selected: the SQLite file path selects nothing on PostgreSQL (ADR 0013). Remove db_path or select `backend = \"sqlite\"`"
    )]
    StorageDbPathConflict { path: PathBuf },
    #[error(
        "`[capacity]` is refused in {path} when the PostgreSQL Storage Backend is selected: the database disk belongs to the database operator, so the Server neither measures nor protects it (ADR 0013). Delete the `[capacity]` section, or select `backend = \"sqlite\"`"
    )]
    CapacityWithPostgres { path: PathBuf },
}

impl ServerConfigFile {
    /// Parse a `server.toml` file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        // A retired section is named explicitly instead of surfacing as a
        // generic unknown-field error (ADR 0008).
        let value: toml::Value = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source,
        })?;
        if value.get("backup_schedule").is_some() {
            return Err(ConfigError::RetiredBackupSchedule {
                path: path.to_owned(),
            });
        }
        toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source,
        })
    }
}

/// Normalize a configured origin: `http(s)://host[:port]` with no path,
/// query, fragment, or credentials, and no trailing slash.
pub fn normalize_origin(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err("must be an absolute http:// or https:// origin".to_owned());
    };
    if !matches!(scheme, "http" | "https") {
        return Err("scheme must be http or https".to_owned());
    }
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
    {
        return Err(
            "origin must be scheme://host[:port] with no path, query, fragment, or credentials"
                .to_owned(),
        );
    }
    Ok(format!("{scheme}://{rest}"))
}

impl ServerConfig {
    /// Resolve CLI overrides on top of an optional config file.
    pub fn resolve(config_path: Option<&Path>, cli: &CliOverrides) -> Result<Self, ConfigError> {
        let file = match config_path {
            Some(path) => Some(ServerConfigFile::load(path)?),
            None => None,
        };
        Self::resolve_from(config_path, file.as_ref(), cli, None)
    }

    /// Resolve settings for `init`: the config file must name an explicit
    /// `state_dir`, because `init` creates that directory and a silent `.`
    /// fallback would scatter state into the working directory.
    pub fn resolve_init(config_path: &Path) -> Result<Self, ConfigError> {
        let file = ServerConfigFile::load(config_path)?;
        let state_dir = file
            .state_dir
            .clone()
            .ok_or_else(|| ConfigError::MissingStateDir {
                path: config_path.to_owned(),
            })?;
        Self::resolve_from(
            Some(config_path),
            Some(&file),
            &CliOverrides::default(),
            Some(state_dir),
        )
    }

    fn resolve_from(
        config_path: Option<&Path>,
        file: Option<&ServerConfigFile>,
        cli: &CliOverrides,
        pinned_state_dir: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        let state_dir = pinned_state_dir
            .or_else(|| file.and_then(|file| file.state_dir.clone()))
            .unwrap_or_else(|| PathBuf::from("."));
        let db_path = cli
            .db_path
            .clone()
            .or_else(|| file.and_then(|file| file.db_path.clone()))
            .unwrap_or_else(|| state_dir.join(DEFAULT_DB_FILE));
        let pepper_file = cli
            .pepper_file
            .clone()
            .or_else(|| file.and_then(|file| file.pepper_file.clone()))
            .unwrap_or_else(|| state_dir.join(DEFAULT_PEPPER_FILE));
        let web_root = Some(
            cli.web_root
                .clone()
                .or_else(|| file.and_then(|file| file.web_root.clone()))
                .unwrap_or_else(|| PathBuf::from(DEFAULT_WEB_ROOT)),
        );
        let backup_dir = cli
            .backup_dir
            .clone()
            .or_else(|| file.and_then(|file| file.backup_dir.clone()));
        if let Some(dir) = &backup_dir {
            if dir == &state_dir {
                return Err(ConfigError::InvalidBackupDir {
                    path: config_path
                        .map(Path::to_owned)
                        .unwrap_or_else(|| PathBuf::from("<cli>")),
                });
            }
        }
        let listen = cli
            .listen
            .or_else(|| file.and_then(|file| file.listen))
            .unwrap_or(DEFAULT_LISTEN);

        let raw_base_url = cli
            .base_url
            .clone()
            .or_else(|| file.and_then(|file| file.public_base_url.clone()))
            .unwrap_or_else(|| format!("http://{listen}"));
        let public_base_url =
            normalize_origin(&raw_base_url).map_err(|reason| ConfigError::InvalidBaseUrl {
                path: config_path
                    .map(Path::to_owned)
                    .unwrap_or_else(|| PathBuf::from("<cli>")),
                reason,
            })?;

        let development =
            cli.development || file.and_then(|file| file.development).unwrap_or(false);
        let tls = resolve_tls(file, cli, config_path, development, &public_base_url)?;
        let trusted_proxy_cidrs = file
            .and_then(|value| value.trusted_proxy_cidrs.clone())
            .unwrap_or_default()
            .into_iter()
            .map(|value| {
                value
                    .parse()
                    .map_err(|_| ConfigError::InvalidTrustedProxyCidr(value))
            })
            .collect::<Result<Vec<IpNet>, _>>()?;
        let trusted_proxy_scheme = file
            .and_then(|value| value.trusted_proxy_scheme.clone())
            .map(|value| value.to_ascii_lowercase());
        if let Some(scheme) = &trusted_proxy_scheme {
            if !matches!(scheme.as_str(), "http" | "https") {
                return Err(ConfigError::InvalidTrustedProxyScheme(scheme.clone()));
            }
        }

        let config_path = config_path.map(Path::to_owned);
        let geo = cli.geo_mmdb.clone().or_else(|| resolve_geo_path(file));
        let validator_provider = resolve_validator_provider(file, config_path.as_deref())?;
        let notifications = resolve_notification_channels(file, &config_path)?;
        let metrics_section = file.and_then(|value| value.metrics.as_ref());
        let metrics = MetricsConfig {
            enabled: metrics_section
                .and_then(|section| section.enabled)
                .unwrap_or(metrics_section.is_some()),
            listen: metrics_section
                .and_then(|section| section.listen)
                .unwrap_or(DEFAULT_METRICS_LISTEN),
        };
        let backup_required_mount =
            resolve_backup_required_mount(file, &backup_dir, config_path.as_deref())?;
        let capacity = resolve_capacity(file, config_path.as_deref())?;
        // A declared `db_path` (file or `serve --db-path`) is refused together
        // with the PostgreSQL backend: two storage locations in one config is
        // an operator mistake, not a preference to weigh.
        let db_path_declared =
            cli.db_path.is_some() || file.and_then(|value| value.db_path.as_ref()).is_some();
        let storage = resolve_storage(file, db_path_declared, config_path.as_deref())?;
        // Low-space protection measures the filesystem holding the Server's own
        // database file (ADR 0012). On PostgreSQL that disk belongs to the
        // database operator, so the policy has nothing it may pause on and is
        // refused rather than accepted as an inert section (ADR 0013).
        if matches!(storage, StorageSettings::Postgres(_))
            && file.and_then(|value| value.capacity.as_ref()).is_some()
        {
            return Err(ConfigError::CapacityWithPostgres {
                path: config_path
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("<cli>")),
            });
        }

        Ok(Self {
            config_path,
            state_dir,
            db_path,
            pepper_file,
            web_root,
            backup_dir,
            listen,
            public_base_url,
            development,
            tls,
            trusted_proxy_cidrs,
            trusted_proxy_scheme,
            geo,
            validator_provider,
            notifications,
            metrics,
            backup_required_mount,
            capacity,
            storage,
        })
    }

    /// Whether this deployment stores its data in PostgreSQL (ADR 0013).
    pub fn uses_postgres(&self) -> bool {
        matches!(self.storage, StorageSettings::Postgres(_))
    }

    /// The Storage Backend configuration, with the PostgreSQL password read
    /// from its private file.
    ///
    /// This is the only place the password is read, and it is read at the
    /// moment the backend is opened, so an unreadable or over-permissive
    /// password file fails the command instead of surfacing later as an
    /// authentication error.
    pub fn storage_config(&self) -> Result<StorageConfig, PostgresSecretError> {
        match &self.storage {
            StorageSettings::Sqlite => Ok(StorageConfig::Sqlite(
                ServerDatabaseConfig::for_deployment(&self.db_path, self.development),
            )),
            StorageSettings::Postgres(settings) => {
                let password = PostgresPassword::from_file(&settings.password_file)?;
                let mut config = PostgresConnectConfig::new(
                    settings.host.clone(),
                    settings.port,
                    settings.database.clone(),
                    settings.user.clone(),
                    password,
                )
                .with_ssl_mode(settings.ssl_mode)
                .with_connect_timeout(settings.connect_timeout)
                .with_ownership_heartbeat(settings.ownership_heartbeat);
                if let Some(cert) = &settings.ssl_root_cert {
                    config = config.with_ssl_root_cert(cert.clone());
                }
                Ok(StorageConfig::Postgres(config))
            }
        }
    }
}

/// Resolve the optional `[storage]` section.
///
/// Absent means SQLite: a deployment that never mentions the section keeps the
/// backend it has always used, and nothing else (no DSN, no libpq environment
/// variable, no `db_path`) can silently redirect it to PostgreSQL.
fn resolve_storage(
    file: Option<&ServerConfigFile>,
    db_path_declared: bool,
    config_path: Option<&Path>,
) -> Result<StorageSettings, ConfigError> {
    let origin = config_path
        .map(Path::to_owned)
        .unwrap_or_else(|| PathBuf::from("<cli>"));
    let Some(section) = file.and_then(|value| value.storage.as_ref()) else {
        return Ok(StorageSettings::Sqlite);
    };
    let backend = section.backend.as_deref().unwrap_or("sqlite");
    match backend.trim().to_ascii_lowercase().as_str() {
        "" => Err(ConfigError::InvalidStorage {
            path: origin,
            reason: "`backend` must name a backend; supported values are `sqlite` and `postgres`"
                .to_owned(),
        }),
        "sqlite" => {
            if section.postgres.is_some() {
                return Err(ConfigError::InvalidStorage {
                    path: origin,
                    reason: "`[storage.postgres]` requires `backend = \"postgres\"`; remove the section or select the PostgreSQL backend"
                        .to_owned(),
                });
            }
            Ok(StorageSettings::Sqlite)
        }
        "postgres" => {
            if db_path_declared {
                return Err(ConfigError::StorageDbPathConflict { path: origin });
            }
            let postgres =
                section
                    .postgres
                    .as_ref()
                    .ok_or_else(|| ConfigError::InvalidStorage {
                        path: origin.clone(),
                        reason: "`backend = \"postgres\"` requires a `[storage.postgres]` section"
                            .to_owned(),
                    })?;
            Ok(StorageSettings::Postgres(resolve_postgres(
                postgres, &origin,
            )?))
        }
        other => Err(ConfigError::InvalidStorage {
            path: origin,
            reason: format!(
                "unknown storage backend '{other}'; supported values are `sqlite` and `postgres`"
            ),
        }),
    }
}

/// Resolve and validate `[storage.postgres]`.
fn resolve_postgres(
    section: &PostgresSectionFile,
    origin: &Path,
) -> Result<PostgresSettings, ConfigError> {
    let invalid = |reason: String| ConfigError::InvalidStorage {
        path: origin.to_owned(),
        reason,
    };
    // `host` names a TCP endpoint, or an absolute directory path holding the
    // server's Unix-domain socket (the same distinction libpq makes), so one
    // key selects either transport.
    let host = match section.host.as_deref() {
        None => {
            return Err(invalid(
                "`[storage.postgres]` requires `host`: a host name, an IP address, or the absolute path of a Unix-domain socket directory"
                    .to_owned(),
            ))
        }
        Some(host) => {
            let host = host.trim();
            if host.is_empty() {
                return Err(invalid("`host` must not be empty".to_owned()));
            }
            if host.starts_with('/') {
                PostgresHost::Socket(PathBuf::from(host))
            } else {
                PostgresHost::Tcp(host.to_owned())
            }
        }
    };
    let database = required_value(section.database.as_deref(), "database", &invalid)?;
    let user = required_value(section.user.as_deref(), "user", &invalid)?;
    let password_file = section.password_file.clone().ok_or_else(|| {
        invalid(
            "`password_file` is required: the password is never read from `server.toml`, the environment, or the command line"
                .to_owned(),
        )
    })?;
    if !password_file.is_absolute() {
        return Err(invalid(format!(
            "`password_file` must be an absolute path, got {}",
            password_file.display()
        )));
    }
    let socket = matches!(host, PostgresHost::Socket(_));
    // ADR 0013: `sslmode` defaults to `verify-full` and allows only `verify-ca`
    // otherwise; `disable` is accepted only when the operator writes it for a
    // Unix-domain socket, so a socket deployment never falls back to plaintext
    // because a key was left out.
    let ssl_mode = match section.sslmode.as_deref() {
        None => PostgresSslMode::VerifyFull,
        Some(name) => PostgresSslMode::from_name(name).ok_or_else(|| {
            invalid(format!(
                "unknown sslmode '{name}'; supported values are `disable`, `verify-ca`, and `verify-full`"
            ))
        })?,
    };
    if ssl_mode == PostgresSslMode::Disable && !socket {
        return Err(invalid(
            "`sslmode = \"disable\"` is refused over TCP: a remote PostgreSQL connection is always encrypted (ADR 0013). Set `host` to a Unix-domain socket directory for a local unencrypted connection"
                .to_owned(),
        ));
    }
    if section.ssl_root_cert_file.is_some() && ssl_mode == PostgresSslMode::Disable {
        return Err(invalid(
            "`ssl_root_cert_file` requires TLS; it cannot accompany `sslmode = \"disable\"`"
                .to_owned(),
        ));
    }
    let port = section.port.unwrap_or(DEFAULT_POSTGRES_PORT);
    if port == 0 {
        return Err(invalid("`port` must be between 1 and 65535".to_owned()));
    }
    let connect_timeout = resolve_postgres_timer(
        section.connect_timeout_secs,
        "connect_timeout_secs",
        crate::database::POSTGRES_DEFAULT_CONNECT_TIMEOUT,
        &invalid,
    )?;
    let ownership_heartbeat = resolve_postgres_timer(
        section.ownership_heartbeat_secs,
        "ownership_heartbeat_secs",
        crate::database::POSTGRES_DEFAULT_OWNERSHIP_HEARTBEAT,
        &invalid,
    )?;
    if ownership_heartbeat >= connect_timeout {
        return Err(invalid(format!(
            "`ownership_heartbeat_secs` ({}) must be shorter than `connect_timeout_secs` ({}): a heartbeat that outlives the connection attempt never reports a lost ownership",
            ownership_heartbeat.as_secs(),
            connect_timeout.as_secs()
        )));
    }
    Ok(PostgresSettings {
        host,
        port,
        database,
        user,
        password_file,
        ssl_mode,
        ssl_root_cert: section.ssl_root_cert_file.clone(),
        connect_timeout,
        ownership_heartbeat,
    })
}

/// A required non-empty string setting, trimmed.
fn required_value(
    value: Option<&str>,
    name: &str,
    invalid: &impl Fn(String) -> ConfigError,
) -> Result<String, ConfigError> {
    match value.map(str::trim) {
        Some(value) if !value.is_empty() => Ok(value.to_owned()),
        _ => Err(invalid(format!(
            "`{name}` is required and must not be empty"
        ))),
    }
}

/// Resolve a bounded PostgreSQL timer setting, in seconds.
fn resolve_postgres_timer(
    seconds: Option<u64>,
    name: &str,
    default: Duration,
    invalid: &impl Fn(String) -> ConfigError,
) -> Result<Duration, ConfigError> {
    match seconds {
        None => Ok(default),
        Some(value)
            if (MIN_POSTGRES_TIMER_SECONDS..=MAX_POSTGRES_TIMER_SECONDS).contains(&value) =>
        {
            Ok(Duration::from_secs(value))
        }
        Some(value) => Err(invalid(format!(
            "`{name}` must be between {MIN_POSTGRES_TIMER_SECONDS} and {MAX_POSTGRES_TIMER_SECONDS} seconds, got {value}"
        ))),
    }
}

/// Resolve the optional `[capacity]` policy.
///
/// A missing section means "report capacity, never pause history". A present
/// section is validated by `CapacityConfig`, which refuses an enabled policy
/// without measured thresholds.
fn resolve_capacity(
    file: Option<&ServerConfigFile>,
    config_path: Option<&Path>,
) -> Result<CapacityConfig, ConfigError> {
    let origin = config_path.map(Path::to_owned);
    let Some(section) = file.and_then(|value| value.capacity.as_ref()) else {
        return Ok(CapacityConfig::disabled());
    };
    CapacityConfig::from_declared(
        section.enabled.unwrap_or(false),
        section.pause_below_bytes,
        section.resume_above_bytes,
        section.sample_interval_seconds,
        origin.clone(),
    )
    .map_err(|reason| ConfigError::InvalidCapacity {
        path: origin.unwrap_or_else(|| PathBuf::from("<cli>")),
        reason,
    })
}

/// Resolve the optional offline backup layout guard (ADR 0008). The mount is
/// optional; when present it must be absolute and is enforced by offline
/// backup creation, which must also see a configured `backup_dir`.
fn resolve_backup_required_mount(
    file: Option<&ServerConfigFile>,
    backup_dir: &Option<PathBuf>,
    config_path: Option<&Path>,
) -> Result<Option<PathBuf>, ConfigError> {
    let Some(mount) = file.and_then(|value| value.backup_required_mount.clone()) else {
        return Ok(None);
    };
    if !mount.is_absolute() {
        return Err(ConfigError::InvalidBackupRequiredMount {
            path: config_path
                .map(Path::to_owned)
                .unwrap_or_else(|| PathBuf::from("<cli>")),
        });
    }
    if backup_dir.is_none() {
        return Err(ConfigError::InvalidBackupRequiredMount {
            path: config_path
                .map(Path::to_owned)
                .unwrap_or_else(|| PathBuf::from("<cli>")),
        });
    }
    Ok(Some(mount))
}

fn resolve_tls(
    file: Option<&ServerConfigFile>,
    cli: &CliOverrides,
    config_path: Option<&Path>,
    development: bool,
    public_base_url: &str,
) -> Result<Option<NativeTlsConfig>, ConfigError> {
    let section = file.and_then(|value| value.tls.as_ref());
    let cert_chain_file = cli
        .tls_cert_chain_file
        .clone()
        .or_else(|| section.and_then(|value| value.cert_chain_file.clone()));
    let private_key_file = cli
        .tls_private_key_file
        .clone()
        .or_else(|| section.and_then(|value| value.private_key_file.clone()));
    if cert_chain_file.is_none() && private_key_file.is_none() {
        if section.is_some() {
            return Err(ConfigError::InvalidTlsConfiguration {
                path: config_path
                    .map(Path::to_owned)
                    .unwrap_or_else(|| PathBuf::from("<cli>")),
                reason: "cert_chain_file and private_key_file must be configured together"
                    .to_owned(),
            });
        }
        return Ok(None);
    }
    let path = config_path
        .map(Path::to_owned)
        .unwrap_or_else(|| PathBuf::from("<cli>"));
    if development {
        return Err(ConfigError::InvalidTlsConfiguration {
            path,
            reason: "native TLS cannot be combined with development mode".to_owned(),
        });
    }
    if !public_base_url.starts_with("https://") {
        return Err(ConfigError::InvalidTlsConfiguration {
            path,
            reason: "native TLS requires an https public_base_url".to_owned(),
        });
    }
    let (Some(cert_chain_file), Some(private_key_file)) = (cert_chain_file, private_key_file)
    else {
        return Err(ConfigError::InvalidTlsConfiguration {
            path,
            reason: "cert_chain_file and private_key_file must be configured together".to_owned(),
        });
    };
    Ok(Some(NativeTlsConfig {
        cert_chain_file,
        private_key_file,
    }))
}
fn resolve_validator_provider(
    file: Option<&ServerConfigFile>,
    config_path: Option<&Path>,
) -> Result<Option<ValidatorProviderConfig>, ConfigError> {
    let Some(section) = file.and_then(|value| value.validator_provider.as_ref()) else {
        return Ok(None);
    };
    let path = config_path
        .map(Path::to_owned)
        .unwrap_or_else(|| PathBuf::from("<config>"));
    let invalid = |reason: String| ConfigError::InvalidValidatorProvider {
        path: path.clone(),
        reason,
    };
    let raw_networks = section.networks.as_ref().ok_or_else(|| {
        invalid("networks must bind at least one Network to a PlatScan deployment".to_owned())
    })?;
    let mut networks = BTreeMap::new();
    for (network_key, raw_url) in raw_networks {
        let base_url = crate::validator::normalize_provider_base_url(raw_url)
            .map_err(|reason| invalid(format!("Network {network_key}: {reason}")))?;
        networks.insert(network_key.clone(), base_url);
    }
    crate::validator::validate_provider_deployments(&networks).map_err(invalid)?;
    let timezone = section.timezone.clone().unwrap_or_else(|| "UTC".to_owned());
    if crate::validator::parse_timezone(&timezone).is_err() {
        return Err(ConfigError::InvalidValidatorTimezone { path, timezone });
    }
    Ok(Some(ValidatorProviderConfig {
        networks,
        refresh_seconds: section.refresh_seconds.unwrap_or(60).clamp(1, 86_400),
        timeout_seconds: section.timeout_seconds.unwrap_or(10).clamp(1, 300),
        timezone,
    }))
}

fn resolve_geo_path(file: Option<&ServerConfigFile>) -> Option<PathBuf> {
    file.and_then(|value| value.geo.as_ref())
        .and_then(|section| section.mmdb_path.clone())
}

fn resolve_notification_channels(
    file: Option<&ServerConfigFile>,
    config_path: &Option<PathBuf>,
) -> Result<NotificationChannels, ConfigError> {
    let path = config_path
        .clone()
        .unwrap_or_else(|| PathBuf::from("<cli>"));
    let section = file.and_then(|value| value.notifications.as_ref());
    // Request policy is independent of whether a channel is configured: the
    // Server still owns dedup/cooldown semantics for the Admin API.
    let test_cooldown_seconds = section
        .and_then(|value| value.test_cooldown_seconds)
        .unwrap_or(DEFAULT_TEST_COOLDOWN_SECONDS);
    if !(MIN_TEST_COOLDOWN_SECONDS..=MAX_TEST_COOLDOWN_SECONDS).contains(&test_cooldown_seconds) {
        return Err(ConfigError::InvalidNotificationPolicy {
            path: path.clone(),
            reason: format!(
                "notifications.test_cooldown_seconds must be between {MIN_TEST_COOLDOWN_SECONDS} and {MAX_TEST_COOLDOWN_SECONDS}"
            ),
        });
    }
    let dedup_retention_seconds = section
        .and_then(|value| value.dedup_retention_seconds)
        .unwrap_or(DEFAULT_DEDUP_RETENTION_SECONDS);
    if !(MIN_DEDUP_RETENTION_SECONDS..=MAX_DEDUP_RETENTION_SECONDS)
        .contains(&dedup_retention_seconds)
    {
        return Err(ConfigError::InvalidNotificationPolicy {
            path: path.clone(),
            reason: format!(
                "notifications.dedup_retention_seconds must be between {MIN_DEDUP_RETENTION_SECONDS} and {MAX_DEDUP_RETENTION_SECONDS}"
            ),
        });
    }
    if dedup_retention_seconds < test_cooldown_seconds {
        return Err(ConfigError::InvalidNotificationPolicy {
            path: path.clone(),
            reason: "notifications.dedup_retention_seconds must be at least \
                     notifications.test_cooldown_seconds"
                .to_owned(),
        });
    }
    let telegram = section
        .and_then(|value| value.telegram.as_ref())
        .map(|telegram| resolve_telegram_channel(telegram, &path))
        .transpose()?;
    Ok(NotificationChannels {
        telegram,
        test_cooldown_seconds,
        dedup_retention_seconds,
    })
}

fn resolve_telegram_channel(
    telegram: &TelegramChannelFile,
    path: &Path,
) -> Result<TelegramChannel, ConfigError> {
    let path = path.to_path_buf();
    let token_file = telegram
        .token_file
        .clone()
        .ok_or_else(|| ConfigError::MissingTelegramTokenFile { path: path.clone() })?;
    let chat_id = telegram
        .chat_id
        .clone()
        .ok_or_else(|| ConfigError::MissingTelegramChatId { path: path.clone() })?;
    if chat_id.trim().is_empty() {
        return Err(ConfigError::InvalidNotificationPolicy {
            path,
            reason: "notifications.telegram.chat_id must not be empty".to_owned(),
        });
    }
    let max_attempts = telegram.max_attempts.unwrap_or(5);
    if !(1..=20).contains(&max_attempts) {
        return Err(ConfigError::InvalidNotificationPolicy {
            path: path.clone(),
            reason: "notifications.telegram.max_attempts must be between 1 and 20".to_owned(),
        });
    }
    let retry_base_seconds = telegram.retry_base_seconds.unwrap_or(60);
    if !(1..=3600).contains(&retry_base_seconds) {
        return Err(ConfigError::InvalidNotificationPolicy {
            path: path.clone(),
            reason: "notifications.telegram.retry_base_seconds must be between 1 and 3600"
                .to_owned(),
        });
    }
    Ok(TelegramChannel {
        enabled: telegram.enabled.unwrap_or(true),
        token_file,
        chat_id,
        max_attempts,
        retry_base_seconds,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    fn write_config(dir: &Path, text: &str) -> PathBuf {
        let path = dir.join("server.toml");
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn geo_path_is_optional_and_cli_override_wins() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[geo]\nmmdb_path = \"/etc/platpulse/GeoLite2-Country.mmdb\"\n",
        );
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        assert_eq!(
            config.geo,
            Some(PathBuf::from("/etc/platpulse/GeoLite2-Country.mmdb"))
        );
        let config = ServerConfig::resolve(
            Some(&path),
            &CliOverrides {
                geo_mmdb: Some(PathBuf::from("/tmp/test.mmdb")),
                ..CliOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(config.geo, Some(PathBuf::from("/tmp/test.mmdb")));
    }
    #[test]
    fn metrics_are_disabled_without_a_metrics_section() {
        let dir = tempdir().unwrap();
        let path = write_config(dir.path(), "state_dir = \"/srv/platpulse\"\n");
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        assert!(!config.metrics.enabled);
        assert_eq!(config.metrics.listen, DEFAULT_METRICS_LISTEN);
    }

    #[test]
    fn metrics_section_defaults_to_loopback_and_can_be_enabled() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[metrics]\nenabled = true\n",
        );
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        assert!(config.metrics.enabled);
        assert!(config.metrics.listen.ip().is_loopback());
    }

    #[test]
    fn metrics_non_loopback_requires_transport_policy() {
        let addr = "0.0.0.0:9090".parse().unwrap();
        assert!(crate::validate_listen_address_with_transport(addr, false, &[], None).is_err());
        assert!(crate::validate_listen_address_with_transport(addr, true, &[], None).is_ok());
    }

    #[test]
    fn full_config_resolves_with_cli_override() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            r#"
state_dir = "/var/lib/platpulse"
db_path = "/var/lib/platpulse/platpulse.db"
pepper_file = "/etc/platpulse/secrets/server-pepper"
web_root = "/usr/share/platpulse/web"
listen = "127.0.0.1:8443"
public_base_url = "https://platpulse.example.com"
development = false
"#,
        );
        let config = ServerConfig::resolve(
            Some(&path),
            &CliOverrides {
                db_path: Some("/tmp/override.db".into()),
                ..CliOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(config.state_dir, Path::new("/var/lib/platpulse"));
        assert_eq!(config.db_path, Path::new("/tmp/override.db"));
        assert_eq!(
            config.pepper_file,
            Path::new("/etc/platpulse/secrets/server-pepper")
        );
        assert_eq!(
            config.web_root.as_deref(),
            Some(Path::new("/usr/share/platpulse/web"))
        );
        assert_eq!(config.listen, "127.0.0.1:8443".parse().unwrap());
        assert_eq!(config.public_base_url, "https://platpulse.example.com");
        assert!(!config.development);
    }

    #[test]
    fn minimal_config_uses_state_dir_defaults() {
        let dir = tempdir().unwrap();
        let path = write_config(dir.path(), "state_dir = \"/srv/platpulse\"\n");
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        assert_eq!(config.db_path, Path::new("/srv/platpulse/platpulse.db"));
        assert_eq!(
            config.pepper_file,
            Path::new("/srv/platpulse/server-pepper")
        );
        assert_eq!(config.listen, DEFAULT_LISTEN);
        assert_eq!(config.public_base_url, "http://127.0.0.1:8080");
        assert_eq!(config.web_root, Some(PathBuf::from(DEFAULT_WEB_ROOT)));
        assert!(!config.development);
    }

    #[test]
    fn web_root_cli_override_beats_config_and_default() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\nweb_root = \"/config/web\"\n",
        );
        let config = ServerConfig::resolve(
            Some(&path),
            &CliOverrides {
                web_root: Some(PathBuf::from("/cli/web")),
                ..CliOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(config.web_root, Some(PathBuf::from("/cli/web")));
    }

    #[test]
    fn trusted_proxy_requires_explicit_cidr_and_scheme() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\nlisten = \"0.0.0.0:8080\"\ntrusted_proxy_cidrs = [\"10.0.0.0/8\"]\ntrusted_proxy_scheme = \"https\"\n",
        );
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        assert_eq!(config.trusted_proxy_cidrs.len(), 1);
        assert_eq!(config.trusted_proxy_scheme.as_deref(), Some("https"));
        assert!(
            crate::validate_listen_address_with_proxy(
                config.listen,
                &config.trusted_proxy_cidrs,
                config.trusted_proxy_scheme.as_deref()
            )
            .is_ok()
        );
    }
    #[test]
    fn cli_base_url_and_dev_flag_override_config() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\npublic_base_url = \"https://prod.example.com\"\n",
        );
        let config = ServerConfig::resolve(
            Some(&path),
            &CliOverrides {
                base_url: Some("http://127.0.0.1:4173/".into()),
                development: true,
                ..CliOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(config.public_base_url, "http://127.0.0.1:4173");
        assert!(config.development);
    }

    #[test]
    fn without_config_legacy_flags_resolve_with_working_directory_defaults() {
        let config = ServerConfig::resolve(
            None,
            &CliOverrides {
                db_path: Some("custom.db".into()),
                ..CliOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(config.db_path, Path::new("custom.db"));
        assert_eq!(config.pepper_file, Path::new("./server-pepper"));
        assert_eq!(config.state_dir, Path::new("."));
    }

    #[test]
    fn init_requires_state_dir() {
        let dir = tempdir().unwrap();
        let path = write_config(dir.path(), "db_path = \"/tmp/x.db\"\n");
        let error = ServerConfig::resolve_init(&path).unwrap_err();
        assert!(matches!(error, ConfigError::MissingStateDir { .. }));
    }

    #[test]
    fn init_anchors_defaults_to_state_dir() {
        let dir = tempdir().unwrap();
        let path = write_config(dir.path(), "state_dir = \"/srv/platpulse\"\n");
        let config = ServerConfig::resolve_init(&path).unwrap();
        assert_eq!(config.state_dir, Path::new("/srv/platpulse"));
        assert_eq!(config.db_path, Path::new("/srv/platpulse/platpulse.db"));
        assert_eq!(
            config.pepper_file,
            Path::new("/srv/platpulse/server-pepper")
        );
    }

    #[test]
    fn origin_normalization_rejects_paths_and_queries() {
        for (raw, expected) in [
            (
                "https://platpulse.example.com",
                "https://platpulse.example.com",
            ),
            (
                "https://platpulse.example.com/",
                "https://platpulse.example.com",
            ),
            (" http://127.0.0.1:8080 ", "http://127.0.0.1:8080"),
        ] {
            assert_eq!(normalize_origin(raw).unwrap(), expected);
        }
        for raw in [
            "https://platpulse.example.com/path",
            "http://example.com?q=1",
            "ftp://example.com",
            "example.com",
            "http://user@example.com",
            "http://",
        ] {
            assert!(
                normalize_origin(raw).is_err(),
                "{raw} must be rejected as an origin"
            );
        }
    }

    #[test]
    fn notification_telegram_section_resolves_with_defaults_and_validates() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[notifications.telegram]\ntoken_file = \"/etc/platpulse/secrets/telegram-token\"\nchat_id = \"123456789\"\n",
        );
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        let telegram = config
            .notifications
            .telegram()
            .expect("telegram configured");
        assert!(telegram.enabled);
        assert_eq!(
            telegram.token_file,
            Path::new("/etc/platpulse/secrets/telegram-token")
        );
        assert_eq!(telegram.chat_id, "123456789");
        assert_eq!(telegram.max_attempts, 5);
        assert_eq!(telegram.retry_base_seconds, 60);
        assert_eq!(config.notifications.test_cooldown_seconds, 30);
        assert_eq!(config.notifications.dedup_retention_seconds, 86_400);

        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[notifications.telegram]\nchat_id = \"1\"\nmax_attempts = 2\nretry_base_seconds = 10\n",
        );
        let error = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap_err();
        assert!(matches!(
            error,
            ConfigError::MissingTelegramTokenFile { .. }
        ));

        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[notifications.telegram]\ntoken_file = \"/tmp/t\"\nchat_id = \"1\"\nmax_attempts = 0\n",
        );
        let error = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap_err();
        assert!(matches!(
            error,
            ConfigError::InvalidNotificationPolicy { .. }
        ));
    }

    #[test]
    fn notification_request_policy_is_configurable_and_bounded() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[notifications]\ntest_cooldown_seconds = 5\ndedup_retention_seconds = 120\n",
        );
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        assert_eq!(config.notifications.test_cooldown_seconds, 5);
        assert_eq!(config.notifications.dedup_retention_seconds, 120);
        assert!(config.notifications.telegram().is_none());

        for reason in [
            "test_cooldown_seconds = 0\n",
            "test_cooldown_seconds = 3601\n",
            "dedup_retention_seconds = 59\n",
            "dedup_retention_seconds = 604801\n",
            "test_cooldown_seconds = 120\ndedup_retention_seconds = 60\n",
        ] {
            let path = write_config(
                dir.path(),
                &format!("state_dir = \"/srv/platpulse\"\n[notifications]\n{reason}"),
            );
            let error = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap_err();
            assert!(
                matches!(error, ConfigError::InvalidNotificationPolicy { .. }),
                "{reason} must be rejected"
            );
        }
    }

    #[test]
    fn native_tls_config_requires_both_files_and_is_separate_from_development() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\npublic_base_url = \"https://platpulse.example.com\"\n[tls]\ncert_chain_file = \"/etc/platpulse/tls/fullchain.pem\"\nprivate_key_file = \"/etc/platpulse/tls/privkey.pem\"\n",
        );
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        let tls = config.tls.unwrap();
        assert_eq!(
            tls.cert_chain_file,
            Path::new("/etc/platpulse/tls/fullchain.pem")
        );
        assert_eq!(
            tls.private_key_file,
            Path::new("/etc/platpulse/tls/privkey.pem")
        );

        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\npublic_base_url = \"https://platpulse.example.com\"\n[tls]\ncert_chain_file = \"/etc/platpulse/tls/fullchain.pem\"\n",
        );
        assert!(matches!(
            ServerConfig::resolve(Some(&path), &CliOverrides::default()),
            Err(ConfigError::InvalidTlsConfiguration { .. })
        ));

        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\ndevelopment = true\n[tls]\ncert_chain_file = \"chain.pem\"\nprivate_key_file = \"key.pem\"\n",
        );
        assert!(matches!(
            ServerConfig::resolve(Some(&path), &CliOverrides::default()),
            Err(ConfigError::InvalidTlsConfiguration { .. })
        ));
    }

    #[test]
    fn native_tls_cli_overrides_config_files() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\npublic_base_url = \"https://platpulse.example.com\"\n[tls]\ncert_chain_file = \"config-chain.pem\"\nprivate_key_file = \"config-key.pem\"\n",
        );
        let config = ServerConfig::resolve(
            Some(&path),
            &CliOverrides {
                tls_cert_chain_file: Some(PathBuf::from("cli-chain.pem")),
                tls_private_key_file: Some(PathBuf::from("cli-key.pem")),
                ..CliOverrides::default()
            },
        )
        .unwrap();
        let tls = config.tls.unwrap();
        assert_eq!(tls.cert_chain_file, Path::new("cli-chain.pem"));
        assert_eq!(tls.private_key_file, Path::new("cli-key.pem"));
    }

    #[test]
    fn validator_provider_resolves_explicit_network_deployments_and_defaults() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[validator_provider]\nnetworks = { \"platon-mainnet\" = \"https://scan.example.com/\", \"platon-devnet\" = \"https://devnet.scan.example.com\" }\nrefresh_seconds = 120\ntimeout_seconds = 30\ntimezone = \"Asia/Tokyo\"\n",
        );
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        let provider = config.validator_provider.expect("configured");
        assert_eq!(
            provider.networks.get("platon-mainnet").map(String::as_str),
            Some("https://scan.example.com")
        );
        assert_eq!(
            provider.networks.get("platon-devnet").map(String::as_str),
            Some("https://devnet.scan.example.com")
        );
        assert_eq!(provider.refresh_seconds, 120);
        assert_eq!(provider.stale_after_seconds(), 240);
        assert_eq!(provider.timeout_seconds, 30);
        assert_eq!(provider.timezone, "Asia/Tokyo");

        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[validator_provider]\nnetworks = { \"platon-mainnet\" = \"https://scan.example.com\" }\n",
        );
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        let provider = config.validator_provider.unwrap();
        assert_eq!(provider.refresh_seconds, 60);
        assert_eq!(provider.stale_after_seconds(), 120);
        assert_eq!(provider.timeout_seconds, 10);
        assert_eq!(provider.timezone, "UTC");

        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[validator_provider]\nnetworks = { \"platon-mainnet\" = \"https://scan.example.com\" }\nrefresh_seconds = 0\ntimeout_seconds = 9999\n",
        );
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        let provider = config.validator_provider.unwrap();
        assert_eq!(provider.refresh_seconds, 1);
        assert_eq!(provider.timeout_seconds, 300);
    }

    #[test]
    fn validator_provider_rejects_missing_bindings_and_unsafe_urls() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[validator_provider]\nrefresh_seconds = 60\n",
        );
        assert!(matches!(
            ServerConfig::resolve(Some(&path), &CliOverrides::default()),
            Err(ConfigError::InvalidValidatorProvider { .. })
        ));
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\n[validator_provider]\nnetworks = {}\n",
        );
        assert!(matches!(
            ServerConfig::resolve(Some(&path), &CliOverrides::default()),
            Err(ConfigError::InvalidValidatorProvider { .. })
        ));
        for raw in [
            "https://user:pass@scan.example.com",
            "https://scan.example.com?query=1",
            "https://scan.example.com#fragment",
            "ftp://scan.example.com",
            "not-a-url",
        ] {
            let path = write_config(
                dir.path(),
                &format!(
                    "state_dir = \"/srv/platpulse\"\n[validator_provider]\nnetworks = {{ \"platon-mainnet\" = \"{raw}\" }}\n"
                ),
            );
            assert!(
                matches!(
                    ServerConfig::resolve(Some(&path), &CliOverrides::default()),
                    Err(ConfigError::InvalidValidatorProvider { .. })
                ),
                "{raw}"
            );
        }
    }

    #[test]
    fn backup_schedule_is_retired_with_a_dedicated_error() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\nbackup_dir = \"/data/backups\"\n[backup_schedule]\nrequired_mount = \"/data\"\n",
        );
        assert!(matches!(
            ServerConfig::resolve(Some(&path), &CliOverrides::default()),
            Err(ConfigError::RetiredBackupSchedule { .. })
        ));
    }

    #[test]
    fn backup_required_mount_resolves_and_must_be_absolute() {
        let dir = tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\nbackup_dir = \"/data/backups\"\nbackup_required_mount = \"/data\"\n",
        );
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap();
        assert_eq!(
            config.backup_required_mount.as_deref(),
            Some(Path::new("/data"))
        );

        let path = write_config(
            dir.path(),
            "state_dir = \"/srv/platpulse\"\nbackup_dir = \"/data/backups\"\nbackup_required_mount = \"relative/data\"\n",
        );
        assert!(matches!(
            ServerConfig::resolve(Some(&path), &CliOverrides::default()),
            Err(ConfigError::InvalidBackupRequiredMount { .. })
        ));
    }

    #[test]
    fn unknown_config_fields_are_rejected() {
        let dir = tempdir().unwrap();
        let path = write_config(dir.path(), "state_dir = \"/srv/x\"\nunknown_key = 1\n");
        let error = ServerConfig::resolve(Some(&path), &CliOverrides::default()).unwrap_err();
        assert!(matches!(error, ConfigError::Parse { .. }));
    }

    fn storage_config(dir: &Path, body: &str) -> Result<ServerConfig, ConfigError> {
        let path = write_config(dir, &format!("state_dir = \"/srv/platpulse\"\n{body}"));
        ServerConfig::resolve(Some(&path), &CliOverrides::default())
    }

    fn invalid_storage_reason(error: ConfigError) -> String {
        match error {
            ConfigError::InvalidStorage { reason, .. } => reason,
            other => panic!("expected an invalid [storage] configuration, got {other:?}"),
        }
    }

    /// A minimal valid PostgreSQL section over a Unix-domain socket.
    const SOCKET_SECTION: &str = "\
[storage]
backend = \"postgres\"
[storage.postgres]
host = \"/run/postgresql\"
database = \"platpulse\"
user = \"platpulse\"
password_file = \"/etc/platpulse/postgres-password\"
";

    const TCP_SECTION: &str = "\
[storage]
backend = \"postgres\"
[storage.postgres]
host = \"db.internal\"
database = \"platpulse\"
user = \"platpulse\"
password_file = \"/etc/platpulse/postgres-password\"
";

    #[test]
    fn storage_absent_selects_sqlite() {
        let dir = tempdir().unwrap();
        let config = storage_config(dir.path(), "").unwrap();
        assert!(!config.uses_postgres());
        assert!(matches!(config.storage, StorageSettings::Sqlite));
        let storage = config.storage_config().unwrap();
        assert!(matches!(storage, StorageConfig::Sqlite(_)));
    }

    #[test]
    fn storage_sqlite_backend_refuses_a_postgres_section() {
        let dir = tempdir().unwrap();
        let error = storage_config(
            dir.path(),
            "[storage]\nbackend = \"sqlite\"\n[storage.postgres]\nhost = \"/run/postgresql\"\n",
        )
        .unwrap_err();
        assert!(invalid_storage_reason(error).contains("[storage.postgres]"));
    }

    #[test]
    fn storage_postgres_requires_its_section() {
        let dir = tempdir().unwrap();
        let error = storage_config(dir.path(), "[storage]\nbackend = \"postgres\"\n").unwrap_err();
        assert!(invalid_storage_reason(error).contains("[storage.postgres]"));
    }

    #[test]
    fn storage_postgres_rejects_db_path() {
        let dir = tempdir().unwrap();
        let error = storage_config(
            dir.path(),
            &format!("db_path = \"/srv/platpulse/other.db\"\n{SOCKET_SECTION}"),
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::StorageDbPathConflict { .. }));
    }

    #[test]
    fn storage_postgres_refuses_capacity_protection() {
        let dir = tempdir().unwrap();
        // No capacity policy works on PostgreSQL: the database disk belongs to
        // the database operator, so the section is refused instead of being
        // accepted as an inert one (ADR 0013).
        let error = storage_config(
            dir.path(),
            &format!(
                "{SOCKET_SECTION}[capacity]\nenabled = true\npause_below_bytes = 1073741824\nresume_above_bytes = 2147483648\n"
            ),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            matches!(error, ConfigError::CapacityWithPostgres { .. }),
            "expected a refused [capacity] section, got {message}"
        );
        assert!(message.contains("database operator"), "{message}");

        // The same policy is accepted on the SQLite backend.
        assert!(
            ServerConfig::resolve(
                Some(&write_config(
                    dir.path(),
                    "state_dir = \"/srv/platpulse\"\n[capacity]\nenabled = true\npause_below_bytes = 1073741824\nresume_above_bytes = 2147483648\n",
                )),
                &CliOverrides::default(),
            )
            .is_ok()
        );
    }

    #[test]
    fn storage_postgres_resolves_a_socket_host_and_the_adr_keys() {
        let dir = tempdir().unwrap();
        let config = storage_config(
            dir.path(),
            &format!(
                "{SOCKET_SECTION}sslmode = \"verify-ca\"\nssl_root_cert_file = \"/etc/platpulse/pg-ca.pem\"\nconnect_timeout_secs = 20\nownership_heartbeat_secs = 4\n"
            ),
        )
        .unwrap();
        assert!(config.uses_postgres());
        let StorageSettings::Postgres(settings) = &config.storage else {
            panic!("the PostgreSQL section did not select the PostgreSQL Storage Backend");
        };
        assert_eq!(
            settings.host,
            PostgresHost::Socket(PathBuf::from("/run/postgresql"))
        );
        assert_eq!(settings.port, DEFAULT_POSTGRES_PORT);
        assert_eq!(settings.database, "platpulse");
        assert_eq!(settings.user, "platpulse");
        assert_eq!(
            settings.password_file,
            PathBuf::from("/etc/platpulse/postgres-password")
        );
        assert_eq!(settings.ssl_mode, PostgresSslMode::VerifyCa);
        assert_eq!(
            settings.ssl_root_cert.as_deref(),
            Some(Path::new("/etc/platpulse/pg-ca.pem"))
        );
        assert_eq!(settings.connect_timeout, Duration::from_secs(20));
        assert_eq!(settings.ownership_heartbeat, Duration::from_secs(4));
    }

    #[test]
    fn storage_postgres_defaults_sslmode_to_verify_full_even_over_a_socket() {
        let dir = tempdir().unwrap();
        let config = storage_config(dir.path(), SOCKET_SECTION).unwrap();
        let StorageSettings::Postgres(settings) = &config.storage else {
            panic!("the PostgreSQL section did not select the PostgreSQL Storage Backend");
        };
        assert_eq!(settings.ssl_mode, PostgresSslMode::VerifyFull);
        assert!(settings.ssl_root_cert.is_none());
        assert_eq!(
            settings.connect_timeout,
            crate::database::POSTGRES_DEFAULT_CONNECT_TIMEOUT
        );
        assert_eq!(
            settings.ownership_heartbeat,
            crate::database::POSTGRES_DEFAULT_OWNERSHIP_HEARTBEAT
        );

        let config = storage_config(dir.path(), TCP_SECTION).unwrap();
        let StorageSettings::Postgres(settings) = &config.storage else {
            panic!("the PostgreSQL section did not select the PostgreSQL Storage Backend");
        };
        assert_eq!(settings.host, PostgresHost::Tcp("db.internal".to_owned()));
        assert_eq!(settings.port, DEFAULT_POSTGRES_PORT);
        assert_eq!(settings.ssl_mode, PostgresSslMode::VerifyFull);
    }

    #[test]
    fn storage_postgres_refuses_sslmode_disable_over_tcp() {
        let dir = tempdir().unwrap();
        let error = storage_config(dir.path(), &format!("{TCP_SECTION}sslmode = \"disable\"\n"))
            .unwrap_err();
        let reason = invalid_storage_reason(error);
        assert!(reason.contains("always encrypted"), "{reason}");
    }

    #[test]
    fn storage_postgres_refuses_unknown_sslmode_and_certificate_without_tls() {
        let dir = tempdir().unwrap();
        let error = storage_config(
            dir.path(),
            &format!("{SOCKET_SECTION}sslmode = \"prefer\"\n"),
        )
        .unwrap_err();
        assert!(invalid_storage_reason(error).contains("unknown sslmode"));

        let error = storage_config(
            dir.path(),
            &format!(
                "{SOCKET_SECTION}sslmode = \"disable\"\nssl_root_cert_file = \"/etc/platpulse/pg-ca.pem\"\n"
            ),
        )
        .unwrap_err();
        assert!(invalid_storage_reason(error).contains("requires TLS"));
    }

    #[test]
    fn storage_postgres_refuses_url_dsn_and_inline_password_keys() {
        let dir = tempdir().unwrap();
        for key in [
            "url = \"postgres://user:pass@db.internal/platpulse\"",
            "dsn = \"postgres://user:pass@db.internal/platpulse\"",
            "password = \"secret\"",
        ] {
            let error = storage_config(dir.path(), &format!("{SOCKET_SECTION}{key}\n"))
                .expect_err("a URL, DSN or inline password key must be refused");
            assert!(matches!(error, ConfigError::Parse { .. }), "{key}");
        }
    }

    #[test]
    fn storage_postgres_requires_a_host_and_an_absolute_password_file() {
        let dir = tempdir().unwrap();
        let error = storage_config(
            dir.path(),
            "[storage]\nbackend = \"postgres\"\n[storage.postgres]\ndatabase = \"platpulse\"\nuser = \"platpulse\"\npassword_file = \"/etc/platpulse/postgres-password\"\n",
        )
        .unwrap_err();
        assert!(invalid_storage_reason(error).contains("requires `host`"));

        let error = storage_config(
            dir.path(),
            "[storage]\nbackend = \"postgres\"\n[storage.postgres]\nhost = \"db.internal\"\ndatabase = \"platpulse\"\nuser = \"platpulse\"\npassword_file = \"postgres-password\"\n",
        )
        .unwrap_err();
        assert!(invalid_storage_reason(error).contains("absolute path"));
    }

    #[test]
    fn storage_postgres_requires_a_heartbeat_shorter_than_the_connect_timeout() {
        let dir = tempdir().unwrap();
        let error = storage_config(
            dir.path(),
            &format!("{SOCKET_SECTION}connect_timeout_secs = 5\nownership_heartbeat_secs = 5\n"),
        )
        .unwrap_err();
        assert!(invalid_storage_reason(error).contains("shorter than"));
    }

    #[test]
    fn storage_postgres_refuses_an_unknown_backend_name() {
        let dir = tempdir().unwrap();
        let error = storage_config(dir.path(), "[storage]\nbackend = \"mysql\"\n").unwrap_err();
        assert!(invalid_storage_reason(error).contains("unknown storage backend"));
    }

    #[cfg(unix)]
    #[test]
    fn storage_config_reads_the_password_file_and_never_exposes_it() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let password_path = dir.path().join("postgres-password");
        fs::write(&password_path, "s3cret-password\n").unwrap();
        fs::set_permissions(&password_path, fs::Permissions::from_mode(0o600)).unwrap();
        let config = storage_config(
            dir.path(),
            &format!(
                "[storage]\nbackend = \"postgres\"\n[storage.postgres]\nhost = \"/run/postgresql\"\ndatabase = \"platpulse\"\nuser = \"platpulse\"\npassword_file = \"{}\"\n",
                password_path.display()
            ),
        )
        .unwrap();
        let storage = config.storage_config().unwrap();
        let StorageConfig::Postgres(connect) = &storage else {
            panic!("the PostgreSQL section did not produce a PostgreSQL configuration");
        };
        assert_eq!(connect.user(), "platpulse");
        assert_eq!(connect.database(), "platpulse");
        let debug = format!("{connect:?}");
        assert!(!debug.contains("s3cret-password"), "{debug}");
        assert!(debug.contains("redacted"), "{debug}");

        // A password file the Server may not read is refused rather than
        // silently dropped, so a broken deployment never starts on '.pgpass'.
        fs::set_permissions(&password_path, fs::Permissions::from_mode(0o644)).unwrap();
        let error = config.storage_config().unwrap_err();
        assert!(matches!(error, PostgresSecretError::Unreadable { .. }));
    }
}
