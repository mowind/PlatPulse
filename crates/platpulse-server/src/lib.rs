//! `platpulse-server` — the central collection point and trust boundary for
//! PlatPulse: report ingestion, SQLite projections, auth, alerts, and Web
//! asset hosting.
//!
//! Phase 0 provided the thin-binary/library split, the Server-local SQLite
//! startup/migration harness, the HTTP route group skeleton with health
//! routes and Web asset hosting, and the OpenAPI 3 document. P1-01 adds
//! local initialization (`init`), first-Owner creation, human sessions and
//! the private Home/Admin gates. Keep startup logic in this library so it
//! can be exercised from tests; `main.rs` stays a thin entry point.

pub mod agent_removal;
pub mod alerts;
pub mod attention;
pub mod auth;
pub mod backup;
pub mod block_aggregates;
pub(crate) mod block_history;
pub mod capacity;
pub mod checkpoint;
pub mod cli;
pub mod config;
pub mod cutover;
pub mod database;
pub mod doctor;
pub mod enrollment;
pub mod file_security;
pub mod geo;
pub mod geo_backfill;
pub mod geo_external;
pub mod geo_geojs;
pub mod geo_ipinfo;
pub mod geo_refresh;
/// Test-only Geo helpers shared by the crate's suites (see the module docs).
#[cfg(test)]
pub(crate) mod geo_test_support;
pub mod http;
pub mod init;
pub mod investigation;
pub mod logging;
pub mod metric_history;
pub mod metrics;
pub mod migration;
pub mod network;
pub mod node_currency;
pub mod node_purge;
pub mod notifications;
pub mod observation_time;
pub mod openapi;
pub mod operations;
pub(crate) mod outbound_http;
pub mod ownership;
pub mod peer_history;
pub(crate) mod public_projection;
pub mod redaction;
/// Server-recorded Node relationship intervals (issue #221).
pub mod relationships;
pub mod restore;
pub mod retention;
/// Reward Wallet Balance refresher and reading (issue #246).
pub mod reward_wallet;
pub mod secrets;
/// Spool Backlog Age derived at Report receipt (ADR 0014, issue #272).
pub mod spool_backlog;
pub mod state_history;
/// Storage Backend Migration: offline SQLite -> PostgreSQL copy and its abort
/// (ADR 0013, issue #257).
pub mod storage_migration;
pub mod subject_deletion;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod transport;
pub mod validator;

pub use database::{
    DEFAULT_BUSY_TIMEOUT, JournalMode, POSTGRES_WORK_CONNECTIONS, SERVER_MIGRATOR,
    SERVER_SCHEMA_VERSION, SERVER_WRITE_CONNECTIONS, ServerDatabase, ServerDatabaseConfig,
    ServerDatabaseError, SqlitePragmas, initialize,
};
pub use http::{ApiError, ApiErrorBody, AppState};

/// Name of the server binary, as declared in `Cargo.toml`.
pub const BINARY_NAME: &str = env!("CARGO_PKG_NAME");

/// Version of the server crate, as declared in `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// One-line identity printed at process start.
pub fn startup_version_line() -> String {
    format!("{BINARY_NAME} {VERSION}")
}

/// Refusal to bind a listener outside the loopback interface.
#[derive(thiserror::Error, PartialEq, Eq)]
pub enum ListenAddressError {
    #[error(
        "refusing to bind {0}: non-loopback binds require TLS or a trusted reverse proxy (design §10.3)"
    )]
    NonLoopback(std::net::SocketAddr),
}

impl std::fmt::Debug for ListenAddressError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.to_string())
    }
}

/// Startup guard from design §10.3: the Server must not expose plaintext
/// service on a non-loopback interface until TLS/trusted-proxy
/// configuration exists (Phase 1).
pub fn validate_listen_address(addr: std::net::SocketAddr) -> Result<(), ListenAddressError> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(ListenAddressError::NonLoopback(addr))
    }
}

pub fn validate_listen_address_with_proxy(
    addr: std::net::SocketAddr,
    trusted_proxy_cidrs: &[ipnet::IpNet],
    trusted_proxy_scheme: Option<&str>,
) -> Result<(), ListenAddressError> {
    validate_listen_address_with_transport(addr, false, trusted_proxy_cidrs, trusted_proxy_scheme)
}

/// Validate the listener against the configured production transport. A
/// non-loopback listener is safe only when native TLS or a configured HTTPS
/// reverse proxy protects the connection.
pub fn validate_listen_address_with_transport(
    addr: std::net::SocketAddr,
    native_tls: bool,
    trusted_proxy_cidrs: &[ipnet::IpNet],
    trusted_proxy_scheme: Option<&str>,
) -> Result<(), ListenAddressError> {
    if addr.ip().is_loopback()
        || native_tls
        || (!trusted_proxy_cidrs.is_empty() && trusted_proxy_scheme == Some("https"))
    {
        Ok(())
    } else {
        Err(ListenAddressError::NonLoopback(addr))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_line_names_the_server() {
        assert!(startup_version_line().starts_with("platpulse-server "));
    }

    #[test]
    fn loopback_listen_addresses_are_accepted() {
        for addr in [
            "127.0.0.1:8080".parse().unwrap(),
            "[::1]:8080".parse().unwrap(),
        ] {
            assert_eq!(validate_listen_address(addr), Ok(()));
        }
    }

    #[test]
    fn configured_proxy_does_not_change_legacy_guard() {
        let cidr: ipnet::IpNet = "10.0.0.0/8".parse().unwrap();
        assert!(
            validate_listen_address_with_proxy(
                "0.0.0.0:8080".parse().unwrap(),
                &[cidr],
                Some("https")
            )
            .is_ok()
        );
        assert!(
            validate_listen_address_with_proxy("0.0.0.0:8080".parse().unwrap(), &[], Some("https"))
                .is_err()
        );
    }
    #[test]
    fn native_tls_allows_non_loopback_listeners_without_proxy_headers() {
        let addr = "0.0.0.0:8443".parse().unwrap();
        assert!(validate_listen_address_with_transport(addr, true, &[], None).is_ok());
        assert!(validate_listen_address_with_transport(addr, false, &[], None).is_err());
        let cidr: ipnet::IpNet = "10.0.0.0/8".parse().unwrap();
        assert!(
            validate_listen_address_with_transport(addr, false, &[cidr], Some("https")).is_ok()
        );
        assert!(
            validate_listen_address_with_transport(addr, false, &[cidr], Some("http")).is_err()
        );
    }
    #[test]
    fn non_loopback_listen_addresses_are_refused() {
        for addr in [
            "0.0.0.0:8080".parse().unwrap(),
            "192.168.1.10:8080".parse().unwrap(),
        ] {
            assert_eq!(
                validate_listen_address(addr),
                Err(ListenAddressError::NonLoopback(addr))
            );
        }
    }
}
