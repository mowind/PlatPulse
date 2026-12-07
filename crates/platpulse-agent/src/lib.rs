//! `platpulse-agent` — the collector process that runs on a Host next to its
//! PlatON Nodes and reports each Node's observations independently.
//!
//! Phase 0 provided the thin-binary/library split and the Agent-local SQLite
//! startup/migration harness. P1-03 adds the Agent configuration, the
//! credential file policy, and the Enrollment client (`platpulse-agent
//! enroll`). The per-Node collectors, the full AgentStore spool behavior,
//! and the report sender arrive in later tickets. Keep startup logic in
//! this library so it can be exercised from tests; `main.rs` stays a thin
//! entry point.

pub mod block;
mod boot;
pub mod checkpoint;
pub mod cli;
mod closing;
pub mod collector;
pub mod config;
pub mod credential;
pub mod data_directory;
pub mod database;
pub mod enroll;
pub mod http_client;
pub mod inventory_declaration;
pub mod logging;
pub mod preparation;
pub mod process;
pub mod recover;
pub mod redaction;
pub mod reporting;
pub mod rpc;
pub mod runtime;
pub mod shutdown;
mod shutdown_record;
mod spool;
pub mod time_exchange;

#[cfg(test)]
pub(crate) mod http_test_support;

pub use database::{
    AGENT_MIGRATOR, AGENT_SCHEMA_VERSION, AgentDatabaseConfig, AgentDatabaseError,
    AgentRuntimeLock, AgentRuntimeLockError, DEFAULT_BUSY_TIMEOUT, JournalMode, SqlitePragmas,
};

/// Name of the agent binary, as declared in `Cargo.toml`.
pub const BINARY_NAME: &str = env!("CARGO_PKG_NAME");

/// Version of the agent crate, as declared in `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// One-line identity printed at process start.
pub fn startup_version_line() -> String {
    format!("{BINARY_NAME} {VERSION}")
}

/// Truncate `value` at the largest UTF-8 character boundary whose byte length
/// does not exceed `max_bytes`.
pub(crate) fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_line_names_the_agent() {
        assert!(startup_version_line().starts_with("platpulse-agent "));
    }
}
