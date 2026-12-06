//! `platpulse-server` CLI: `init`, `owner create`, and
//! `serve`. Binary crates keep a thin `main.rs`; all logic lives here so it
//! can be exercised from tests.

use crate::http::realtime::{AdminResource, PublicResource};
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use thiserror::Error;

use crate::auth::{
    AuthConfig, create_owner, create_viewer, hash_password, validate_password, validate_username,
};
use crate::config::{CliOverrides, ServerConfig};
use crate::database::{ServerDatabase, ServerDatabaseConfig, initialize};
use crate::enrollment::{EnrollmentError, create_enrollment_token};
use crate::network::create_network;
use crate::secrets::load_pepper_file;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "PlatPulse central ingestion, projection, and Web asset server"
)]
pub struct Cli {
    /// Print the OpenAPI 3 document as JSON and exit.
    #[arg(long)]
    pub print_openapi: bool,
    #[command(flatten)]
    pub log: crate::logging::LogArgs,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create the state directory, Server SQLite schema, and pepper file.
    Init(InitArgs),
    /// Owner account administration.
    #[command(subcommand)]
    Owner(OwnerCommand),
    /// Viewer account administration (design §10.2).
    #[command(subcommand)]
    Viewer(ViewerCommand),
    /// Network Registry administration (design §4.5).
    #[command(subcommand)]
    Network(NetworkCommand),
    /// Agent administration.
    #[command(subcommand)]
    Agent(AgentCommand),
    /// Create one sanitized backup artifact using the configured backup_dir.
    Backup(BackupArgs),
    /// Verify the stopped Server database's physical integrity and exit
    /// non-zero on a corrupt or unreadable database (ADR 0008, issue #194).
    VerifyIntegrity(VerifyIntegrityArgs),
    /// Offline Restore (design §12): the only path that may replace
    /// the database. Requires an exclusive stopped-Server condition, the
    /// artifact id, and a typed confirmation phrase (or explicit `--yes`).
    Restore(RestoreArgs),
    /// Coordinated upgrade checkpoint (design 15.10.4): create, verify, or
    /// restore-into-isolation the exact Server/Agent checkpoint that the
    /// Server-managed Inventory cutover must be able to reproduce.
    #[command(subcommand)]
    Checkpoint(CheckpointCommand),
    /// Coordinated v1 -> v2 production cutover gate (design 15.10.4/15.10.5,
    /// issue #192): resume the converted deployment only after re-verifying the
    /// preparation, checkpoint and conversion, roll back before business writes
    /// resume, or report the current state.
    #[command(subcommand)]
    Cutover(CutoverCommand),
    /// Storage Backend Migration (ADR 0013, issue #257): offline, one-way
    /// SQLite -> PostgreSQL. `migrate` copies a stopped SQLite deployment into
    /// an empty PostgreSQL database and records the migration baseline; its
    /// `abort` subcommand undoes that only while the target has accepted no
    /// write since the baseline.
    #[command(subcommand)]
    Storage(StorageCommand),
    /// Run the HTTP Server.
    Serve(ServeArgs),
}

#[derive(Debug, Subcommand)]
pub enum StorageCommand {
    /// Copy a stopped SQLite deployment into an empty PostgreSQL database.
    Migrate(StorageMigrateArgs),
}

#[derive(Debug, Args)]
pub struct StorageMigrateArgs {
    /// server.toml of the SQLite deployment to copy.
    #[arg(long)]
    pub source: PathBuf,
    /// server.toml of the empty PostgreSQL deployment that receives the copy.
    #[arg(long)]
    pub target: PathBuf,
    #[command(subcommand)]
    pub action: Option<StorageMigrateAction>,
}

#[derive(Debug, Subcommand)]
pub enum StorageMigrateAction {
    /// Undo a completed migration while the PostgreSQL target has accepted no
    /// write since the migration baseline.
    ///
    /// The Storage Backend Migration's own `--source` and `--target` identify the marker and the
    /// PostgreSQL database, so they are given once, before `abort`
    /// (ADR 0013, issue #257).
    Abort,
}

#[derive(Debug, Subcommand)]
pub enum CheckpointCommand {
    /// Create the coordinated checkpoint from a verified Agent half.
    Create(CheckpointCreateArgs),
    /// Verify every artifact, identity, Boot linkage and evidence binding.
    Verify(CheckpointVerifyArgs),
    /// Restore a verified checkpoint into an isolated directory and prove the
    /// restored copy is the same closed-Boot checkpoint.
    Restore(CheckpointRestoreArgs),
    /// Offline baseline conversion (issue #191): re-verify the checkpoint and
    /// write an isolated v2 deployment with the converted Server baseline and
    /// Agent Inventory Declaration Record. Starts no Server worker.
    Convert(CheckpointConvertArgs),
    /// Offline validation of a converted deployment against its source
    /// checkpoint. Starts no Server worker.
    VerifyConversion(CheckpointVerifyConversionArgs),
}

#[derive(Debug, Args)]
pub struct CheckpointCreateArgs {
    /// `server.toml` with db_path and pepper_file.
    #[arg(long)]
    pub config: PathBuf,
    /// Agent half produced by `platpulse-agent checkpoint create`.
    #[arg(long)]
    pub agent_checkpoint: PathBuf,
    /// Empty or non-existent directory that receives the coordinated
    /// checkpoint. Every artifact is written owner-only.
    #[arg(long)]
    pub output: PathBuf,
}

#[derive(Debug, Args)]
pub struct CheckpointVerifyArgs {
    /// The coordinated checkpoint directory to verify.
    #[arg(long)]
    pub checkpoint: PathBuf,
}

#[derive(Debug, Args)]
pub struct CheckpointRestoreArgs {
    /// The coordinated checkpoint directory to restore.
    #[arg(long)]
    pub checkpoint: PathBuf,
    /// Empty or non-existent directory that receives the isolated restore.
    #[arg(long)]
    pub restore_dir: PathBuf,
}

#[derive(Debug, Args)]
pub struct CheckpointConvertArgs {
    /// The verified coordinated checkpoint to convert.
    #[arg(long)]
    pub checkpoint: PathBuf,
    /// Empty or non-existent directory that receives the converted deployment.
    /// Every artifact is written owner-only.
    #[arg(long)]
    pub output: PathBuf,
}

#[derive(Debug, Args)]
pub struct CheckpointVerifyConversionArgs {
    /// The source coordinated checkpoint the conversion was derived from.
    #[arg(long)]
    pub checkpoint: PathBuf,
    /// The converted deployment produced by `checkpoint convert`.
    #[arg(long)]
    pub converted: PathBuf,
}

#[derive(Debug, Subcommand)]
pub enum CutoverCommand {
    /// Report whether this deployment is converted and whether the coordinated
    /// v2 switch has been resumed. Read-only; starts no worker.
    Status(CutoverStatusArgs),
    /// Pass the explicit switch gate for a verified converted deployment:
    /// re-verify the coordination checkpoint and the offline conversion, prove
    /// the converted baseline still matches, then authorize v2-only business
    /// writes. A stopped-Server operation.
    Resume(CutoverResumeArgs),
    /// Restore the coordinated checkpoint wholesale while business writes are
    /// still stopped. Refused once the cutover resumed business writes.
    Rollback(CutoverRollbackArgs),
}

#[derive(Debug, Args)]
pub struct CutoverStatusArgs {
    /// server.toml of the deployment to inspect.
    #[arg(long)]
    pub config: PathBuf,
}

#[derive(Debug, Args)]
pub struct CutoverResumeArgs {
    /// server.toml of the converted deployment (its db_path must be the
    /// verified converted database).
    #[arg(long)]
    pub config: PathBuf,
    /// The verified coordinated checkpoint produced by checkpoint create.
    #[arg(long)]
    pub checkpoint: PathBuf,
    /// The verified converted deployment produced by checkpoint convert.
    #[arg(long)]
    pub converted: PathBuf,
}

#[derive(Debug, Args)]
pub struct CutoverRollbackArgs {
    /// The verified coordinated checkpoint to restore.
    #[arg(long)]
    pub checkpoint: PathBuf,
    /// Empty or non-existent directory that receives the isolated restore.
    #[arg(long)]
    pub restore_dir: PathBuf,
    /// Optional converted deployment. When it already recorded a resumed
    /// cutover the rollback is refused as a software rollback.
    #[arg(long)]
    pub converted: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// `server.toml` with at least `state_dir`.
    #[arg(long)]
    pub config: PathBuf,
}

#[derive(Debug, Args)]
pub struct BackupArgs {
    /// `server.toml` containing db_path, pepper_file, and backup_dir.
    #[arg(long)]
    pub config: PathBuf,
}

#[derive(Debug, Args)]
pub struct VerifyIntegrityArgs {
    /// `server.toml` containing db_path.
    #[arg(long)]
    pub config: PathBuf,
}

#[derive(Debug, Subcommand)]
pub enum OwnerCommand {
    /// Create an Owner; the password is read from the TTY or stdin only.
    Create(OwnerCreateArgs),
}

#[derive(Debug, Args)]
pub struct OwnerCreateArgs {
    /// `server.toml`.
    #[arg(long)]
    pub config: PathBuf,
    /// Username of the new Owner. Never pass a password on the command
    /// line: it is read from the TTY (hidden) or from stdin.
    #[arg(long)]
    pub username: String,
}

#[derive(Debug, Subcommand)]
pub enum ViewerCommand {
    /// Create a Viewer; the password is read from the TTY or stdin only.
    Create(ViewerCreateArgs),
}

#[derive(Debug, Args)]
pub struct ViewerCreateArgs {
    /// `server.toml`.
    #[arg(long)]
    pub config: PathBuf,
    /// Username of the new Viewer. Never pass a password on the command
    /// line: it is read from the TTY (hidden) or from stdin.
    #[arg(long)]
    pub username: String,
}

#[derive(Debug, Subcommand)]
pub enum NetworkCommand {
    /// Register a Network with its complete identity tuple (design §4.5).
    Create(NetworkCreateArgs),
}

#[derive(Debug, Args)]
pub struct NetworkCreateArgs {
    /// `server.toml`.
    #[arg(long)]
    pub config: PathBuf,
    /// Stable Registry key, e.g. `platon-mainnet`.
    #[arg(long)]
    pub key: String,
    /// Human-readable display name, e.g. `PlatON Mainnet`.
    #[arg(long)]
    pub display_name: String,
    /// Genesis block hash as `0x` + 64 lowercase hex nibbles.
    #[arg(long)]
    pub genesis_hash: String,
    /// Chain ID (non-negative, registry-bounded).
    #[arg(long)]
    pub chain_id: u64,
    /// P2P network ID (non-negative, registry-bounded).
    #[arg(long)]
    pub p2p_network_id: u64,
    /// Bech32 address HRP, e.g. `lat`.
    #[arg(long)]
    pub address_hrp: String,
}

#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Create a short-lived single-use Enrollment Token for a new Agent.
    CreateEnrollmentToken(EnrollmentTokenCreateArgs),
}

#[derive(Debug, Args)]
pub struct EnrollmentTokenCreateArgs {
    /// `server.toml`.
    #[arg(long)]
    pub config: PathBuf,
    /// Token lifetime in hours (1..=168; default 24). Short-lived on purpose
    /// (design §15.2): the token is single-use and must not sit around.
    #[arg(long)]
    pub expires_in: Option<u64>,
}

#[derive(Debug, Args)]
pub struct RestoreArgs {
    /// `server.toml`.
    #[arg(long)]
    pub config: PathBuf,
    /// The backup artifact id to restore (identity selection).
    #[arg(long)]
    pub artifact_id: String,
    /// Explicit automation marker: skip the typed confirmation phrase
    /// (destructive commands require the confirm phrase;
    /// automation must pass `--yes`).
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args, Default)]
pub struct ServeArgs {
    /// `server.toml`; individual flags below override its settings.
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// SQLite database file for the Server.
    #[arg(long)]
    pub db_path: Option<PathBuf>,
    /// Pepper secret file (created by `init`).
    #[arg(long)]
    pub pepper_file: Option<PathBuf>,
    /// Directory containing the built WebUI (`index.html` plus hashed
    /// assets). Optional: the Server starts without Web assets and reports
    /// `web_assets_missing` from `/health/ready` instead.
    #[arg(long)]
    pub web_assets: Option<PathBuf>,
    /// Dedicated backup directory for Admin-triggered backup artifacts
    /// (never the Server state directory).
    #[arg(long)]
    pub backup_dir: Option<PathBuf>,
    /// Optional operator-provided GeoLite2 Country MMDB. The Server never
    /// downloads this file and never accepts credentials on the CLI.
    #[arg(long)]
    pub geo_mmdb: Option<PathBuf>,
    /// Address the HTTP listener binds to.
    #[arg(long)]
    pub listen: Option<SocketAddr>,
    /// Origin used for strict login validation, e.g.
    /// `https://platpulse.example.com`.
    #[arg(long)]
    pub base_url: Option<String>,
    /// Explicit development mode: separate non-`__Host-` cookie without
    /// `Secure` (design §10.3).
    #[arg(long)]
    pub dev: bool,
    /// PEM certificate chain for direct native Rustls HTTPS.
    #[arg(long)]
    pub tls_cert_chain: Option<PathBuf>,
    /// PEM private key for direct native Rustls HTTPS. The file must be a
    /// private regular file owned by the Server user.
    #[arg(long)]
    pub tls_private_key: Option<PathBuf>,
}

#[derive(Debug, Error)]
pub enum HumanCreateError {
    #[error("{0}")]
    InvalidUsername(&'static str),
    #[error("{0}")]
    InvalidPassword(&'static str),
    #[error("failed to read the password from the TTY or stdin: {0}")]
    PasswordInput(std::io::Error),
    #[error("passwords do not match")]
    PasswordMismatch,
    #[error("failed to hash the password: {0}")]
    Hash(argon2::password_hash::Error),
    #[error(transparent)]
    Database(#[from] crate::database::ServerDatabaseError),
    #[error(transparent)]
    Ownership(#[from] crate::ownership::OwnershipError),
    #[error("{0}")]
    Storage(String),
    #[error(transparent)]
    Identity(#[from] crate::auth::IdentityError),
}

/// Resolve settings for `owner create` and `serve` from the optional
/// config file plus CLI overrides.
pub fn resolve_serve_config(args: &ServeArgs) -> Result<ServerConfig, crate::config::ConfigError> {
    ServerConfig::resolve(
        args.config.as_deref(),
        &CliOverrides {
            db_path: args.db_path.clone(),
            pepper_file: args.pepper_file.clone(),
            web_root: args.web_assets.clone(),
            backup_dir: args.backup_dir.clone(),
            geo_mmdb: args.geo_mmdb.clone(),
            listen: args.listen,
            base_url: args.base_url.clone(),
            development: args.dev,
            tls_cert_chain_file: args.tls_cert_chain.clone(),
            tls_private_key_file: args.tls_private_key.clone(),
        },
    )
}

/// Create an Owner. The password is read exclusively from the TTY (hidden,
/// with confirmation) or from a secure stdin/fd; it never comes from argv
/// or a default.
pub async fn run_owner_create(
    config: &ServerConfig,
    username: &str,
) -> Result<(), HumanCreateError> {
    let (guarded, password_hash) = open_database_with_new_password(config, username).await?;
    let result = create_owner(&guarded.database, username, &password_hash).await;
    guarded.database.close().await;
    result.map_err(HumanCreateError::Identity)?;
    println!("Created owner '{username}'.");
    Ok(())
}

/// Create a Viewer with the same local provisioning baseline as an Owner:
/// the password is read exclusively from the TTY (hidden, with
/// confirmation) or from a secure stdin/fd, never from argv or a default,
/// and the creation writes its audit event (design §10.2). There is no
/// public or HTTP registration path.
pub async fn run_viewer_create(
    config: &ServerConfig,
    username: &str,
) -> Result<(), HumanCreateError> {
    let (guarded, password_hash) = open_database_with_new_password(config, username).await?;
    let result = create_viewer(&guarded.database, username, &password_hash).await;
    guarded.database.close().await;
    result.map_err(HumanCreateError::Identity)?;
    println!("Created viewer '{username}'.");
    Ok(())
}

/// Shared local provisioning steps for Owner/Viewer creation: strict
/// umask, username validation, password input from the TTY or stdin,
/// password validation, Argon2id hashing, and an initialized Server
/// database. The caller owns the database and must close it.
/// An initialized Server database together with the ownership guard that must
/// outlive it. Field order is deliberate: the database is dropped before the
/// guard is released.
struct GuardedDatabase {
    database: ServerDatabase,
    _ownership: Option<crate::ownership::OwnershipGuard>,
}

/// Take the exclusive stopped-Server guard for an Admin CLI command.
///
/// A running Server must refuse an offline Admin command before the database
/// opens, so every caller takes this first and hands the guard to
/// [`open_database_for_admin_cli`]. The PostgreSQL backend takes its own
/// session advisory lock when it connects, so the guard is `None` there and
/// the advisory lock is the mutual exclusion.
fn acquire_admin_ownership(
    config: &ServerConfig,
) -> Result<Option<crate::ownership::OwnershipGuard>, Box<dyn std::error::Error>> {
    if config.uses_postgres() {
        return Ok(None);
    }
    Ok(crate::ownership::acquire_for_deployment(
        &config.db_path,
        config.development,
    )?)
}

/// Open the configured Storage Backend for an Admin CLI command under the
/// ownership guard taken by [`acquire_admin_ownership`].
///
/// The returned [`GuardedDatabase`] keeps the guard alive until the caller
/// closes the database.
async fn open_database_for_admin_cli(
    config: &ServerConfig,
    ownership: Option<crate::ownership::OwnershipGuard>,
) -> Result<GuardedDatabase, Box<dyn std::error::Error>> {
    let database = initialize(config.storage_config()?).await?;
    Ok(GuardedDatabase {
        database,
        _ownership: ownership,
    })
}

/// Refuse a command that operates on the SQLite database file when this
/// deployment stores its data in PostgreSQL (ADR 0013).
///
/// Offline backup, restore, integrity verification, checkpoint coordination,
/// cutover, and `init` are file operations on a SQLite deployment. They have no
/// PostgreSQL counterpart in this release, so they fail with guidance instead
/// of touching a path that is not this deployment's database.
pub fn require_sqlite_storage(
    config: &ServerConfig,
    command: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if config.uses_postgres() {
        return Err(format!(
            "`platpulse-server {command}` operates on the Server SQLite database file and is not available on the PostgreSQL Storage Backend (ADR 0013); back that database up and restore it with the PostgreSQL tooling that owns it (pg_basebackup, pg_dump, pg_restore, pg_verifybackup), or run this command against a SQLite deployment"
        )
        .into());
    }
    Ok(())
}

async fn open_database_with_new_password(
    config: &ServerConfig,
    username: &str,
) -> Result<(GuardedDatabase, String), HumanCreateError> {
    crate::init::restrict_umask();
    validate_username(username).map_err(HumanCreateError::InvalidUsername)?;
    let password = read_password()?;
    validate_password(&password).map_err(HumanCreateError::InvalidPassword)?;

    let password_hash = hash_password(password.as_bytes()).map_err(HumanCreateError::Hash)?;
    // Ownership before SQLite, handed back with the database so it is retained
    // through close.
    let ownership = acquire_admin_ownership(config)
        .map_err(|error| HumanCreateError::Storage(error.to_string()))?;
    let guarded = open_database_for_admin_cli(config, ownership)
        .await
        .map_err(|error| HumanCreateError::Storage(error.to_string()))?;
    Ok((guarded, password_hash))
}

/// Register a Network from the local CLI (design §4.5): the command
/// requires the complete identity tuple and writes the row plus its
/// minimal audit event in one transaction. The Server never derives
/// Registry entries from Agent input.
pub async fn run_network_create(
    config: &ServerConfig,
    args: &NetworkCreateArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    crate::init::restrict_umask();
    // The guard lives until this command returns, after the database closes.
    let ownership = acquire_admin_ownership(config)?;
    let guarded = open_database_for_admin_cli(config, ownership).await?;
    let result = create_network(
        &guarded.database,
        &args.key,
        &args.display_name,
        &args.genesis_hash,
        args.chain_id,
        args.p2p_network_id,
        &args.address_hrp,
    )
    .await;
    guarded.database.close().await;
    let record = result?;
    println!(
        "Registered network '{}' ({}).",
        record.network_key, record.display_name
    );
    Ok(())
}

/// Create a single-use Enrollment Token from the local CLI (design §4.3).
/// The plaintext token is printed exactly once and never stored;
/// the CLI output is the operator's only copy.
pub async fn run_create_enrollment_token(
    config: &ServerConfig,
    args: &EnrollmentTokenCreateArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    crate::init::restrict_umask();
    // A running Server is refused before the database opens, and the guard is
    // released on both success and failure.
    let ownership = acquire_admin_ownership(config)?;
    let lifetime_hours = args.expires_in.unwrap_or(24);
    if !(1..=168).contains(&lifetime_hours) {
        return Err(EnrollmentError::InvalidLifetime(
            "enrollment token lifetime must be 1..=168 hours",
        )
        .into());
    }
    let lifetime = std::time::Duration::from_secs(lifetime_hours * 3600);

    let pepper = load_pepper_file(&config.pepper_file)?;
    let guarded = open_database_for_admin_cli(config, ownership).await?;
    let result = create_enrollment_token(&guarded.database, &pepper, None, lifetime).await;
    guarded.database.close().await;
    let record = result?;
    println!(
        "Enrollment token {} (single use, expires in {}h):",
        record.token_id, lifetime_hours
    );
    println!("{}", record.token);
    Ok(())
}

/// Offline Restore (design §12, issue #51): the only path that may
/// replace the database. Refuses while a Server is running (exclusive
/// stopped-Server condition), re-validates identity/checksum/integrity/
/// schema, preserves the current database on every failure, never touches
/// secret files, and records the outcome into the restored database so the
/// WebUI can present it after the next Server start. Destructive commands
/// require the typed confirmation phrase; automation must pass `--yes`.
pub async fn run_restore(
    config: &ServerConfig,
    args: &RestoreArgs,
) -> Result<(), crate::restore::RestoreError> {
    crate::init::restrict_umask();
    let confirmation = if args.yes {
        crate::restore::Confirmation::Explicit
    } else {
        print!("Type the backup file name to confirm the restore: ");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let mut phrase = String::new();
        std::io::stdin()
            .read_line(&mut phrase)
            .map_err(crate::restore::RestoreError::Io)?;
        crate::restore::Confirmation::Phrase(phrase.trim().to_owned())
    };
    let outcome = crate::restore::apply(config, &args.artifact_id, confirmation).await?;
    if outcome.already_matching {
        println!(
            "Nothing to restore: the current database already matches backup '{}'.",
            outcome.filename
        );
        return Ok(());
    }
    println!(
        "Restored backup '{}' (schema {}).",
        outcome.filename, outcome.schema_version
    );
    for warning in &outcome.warnings {
        println!("warning: {warning}");
    }
    if let Some(safety) = &outcome.safety_copy {
        println!("Safety copy of the previous database: {}", safety.display());
    }
    if outcome.outcome_recorded {
        println!("Restore outcome recorded in the restored database.");
    } else {
        println!(
            "warning: the Restore outcome could not be recorded in the restored database; the restore itself completed."
        );
    }
    Ok(())
}

/// Create the coordinated upgrade checkpoint: verify the Agent half, snapshot
/// the Server database exactly under the exclusive ownership guard, and bind
/// both halves into one manifest.
pub async fn run_checkpoint_create(
    config: &ServerConfig,
    args: &CheckpointCreateArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let summary =
        crate::checkpoint::create_checkpoint(config, &args.agent_checkpoint, &args.output).await?;
    println!(
        "Coordinated upgrade checkpoint created at {}.",
        args.output.display()
    );
    print_checkpoint_summary(&summary);
    Ok(())
}

/// Verify a coordinated checkpoint without touching any live database.
pub async fn run_checkpoint_verify(
    args: &CheckpointVerifyArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let summary = crate::checkpoint::verify_checkpoint(&args.checkpoint)
        .await
        .map_err(|error| format!("checkpoint verification failed: {error}"))?;
    println!(
        "Coordinated upgrade checkpoint verified: {}",
        args.checkpoint.display()
    );
    print_checkpoint_summary(&summary);
    Ok(())
}

/// Restore a verified checkpoint into an isolated directory and prove the
/// restored copy is the same closed-Boot checkpoint. No Server starts, no
/// collector runs, and no external notification is sent.
pub async fn run_checkpoint_restore(
    args: &CheckpointRestoreArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let summary = crate::checkpoint::restore_checkpoint(&args.checkpoint, &args.restore_dir)
        .await
        .map_err(|error| format!("checkpoint restore failed: {error}"))?;
    println!(
        "Coordinated upgrade checkpoint restored in isolation to {}.",
        args.restore_dir.display()
    );
    print_checkpoint_summary(&summary);
    println!("No collector, ingestion, Admin write or external notification worker was started.");
    Ok(())
}

fn print_checkpoint_summary(summary: &crate::checkpoint::CheckpointSummary) {
    println!(
        "  Agent: {} (Epoch {})",
        summary.agent_id, summary.agent_epoch
    );
    println!("  Closed Boot: {}", summary.closed_boot_id);
    println!("  Pending Boot: {}", summary.next_boot_id);
    println!(
        "  Frozen v1 Inventory: revision {} sha256 {}",
        summary.inventory_revision, summary.inventory_sha256
    );
    println!("  Closing report: {}", summary.closing_report_id);
    println!("  Preserved deletion identities: {}", summary.deleted_nodes);
    println!(
        "  Preserved artifacts: agent {} / server {}",
        summary.agent_artifacts, summary.server_artifacts
    );
}

/// Offline baseline conversion (issue #191): re-verify the coordinated
/// checkpoint, derive the v2 canonical fingerprint from the verified frozen-v1
/// declaration, and write an isolated converted deployment. It starts no
/// collector, ingestion path, Admin mutation or external-effect worker, and it
/// does not authorize a production switch.
pub async fn run_checkpoint_convert(
    args: &CheckpointConvertArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let summary = crate::migration::convert_checkpoint(&args.checkpoint, &args.output).await?;
    println!(
        "Offline Inventory baseline conversion written to {}.",
        args.output.display()
    );
    print_conversion_summary(&summary);
    println!(
        "This converted deployment is not authorized for production cutover; run 'platpulse-server checkpoint verify-conversion' before any switch."
    );
    Ok(())
}

/// Offline validation of a converted deployment against its source checkpoint.
pub async fn run_checkpoint_verify_conversion(
    args: &CheckpointVerifyConversionArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let summary = crate::migration::verify_conversion(&args.checkpoint, &args.converted)
        .await
        .map_err(|error| format!("conversion verification failed: {error}"))?;
    println!(
        "Offline Inventory baseline conversion verified: {}",
        args.converted.display()
    );
    print_conversion_summary(&summary);
    println!("No collector, ingestion, Admin write or external notification worker was started.");
    Ok(())
}

fn print_conversion_summary(summary: &crate::migration::ConversionSummary) {
    println!("  Agent: {}", summary.agent_id);
    println!("  Closed Boot: {}", summary.closed_boot_id);
    println!("  Pending Boot: {}", summary.next_boot_id);
    if summary.uninitialized {
        println!(
            "  Inventory: never accepted (still uninitialized; the first v2 acceptance assigns revision 1)"
        );
    } else {
        println!("  Preserved revision: {}", summary.inventory_revision);
        println!(
            "  Frozen v1 hash: {}",
            summary.previous_sha256.as_deref().unwrap_or("unset")
        );
        println!(
            "  v2 fingerprint: {}",
            summary.fingerprint_sha256.as_deref().unwrap_or("unset")
        );
    }
    println!("  Preserved deletion identities: {}", summary.deleted_nodes);
}

/// Report the coordinated Inventory cutover state (issue #192). Read-only.
pub async fn run_cutover_status(
    args: &CutoverStatusArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = ServerConfig::resolve(Some(args.config.as_path()), &Default::default())?;
    require_sqlite_storage(&config, "cutover status")?;
    let status = crate::cutover::cutover_status(&config).await?;
    match status.mode {
        crate::cutover::InventoryCutover::NotConverted => println!(
            "Inventory protocol: v1 baseline (no conversion marker). The coordinated v2 cutover does not apply to this deployment yet."
        ),
        crate::cutover::InventoryCutover::AwaitingResume => println!(
            "Inventory protocol: converted, awaiting cutover resume. Business writes are refused; run 'platpulse-server cutover resume --config <converted server.toml> --checkpoint <dir> --converted <dir>'."
        ),
        crate::cutover::InventoryCutover::Resumed => println!(
            "Inventory protocol: v2 active. Ordinary Reports must use v2; the frozen v1 route replays retained Receipts exactly."
        ),
    }
    if let Some(binding) = &status.binding {
        println!("  Cutover state: {}", binding.state);
        println!("  Resumed at: {}", binding.resumed_at);
        println!("  Agent: {}", binding.agent_id);
        println!("  Preserved revision: {}", binding.preserved_revision);
        println!(
            "  Frozen v1 hash: {}",
            binding.previous_sha256.as_deref().unwrap_or("unset")
        );
        println!(
            "  v2 fingerprint: {}",
            binding.fingerprint_sha256.as_deref().unwrap_or("unset")
        );
    }
    Ok(())
}

/// Pass the explicit coordinated cutover gate for a verified converted
/// deployment. It re-verifies the preparation, checkpoint and offline
/// conversion, proves the converted baseline still matches, and only then
/// writes the durable cutover marker. A stopped-Server operation.
pub async fn run_cutover_resume(
    args: &CutoverResumeArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = ServerConfig::resolve(Some(args.config.as_path()), &Default::default())?;
    require_sqlite_storage(&config, "cutover resume")?;
    let summary =
        crate::cutover::resume_cutover(&config, &args.checkpoint, &args.converted).await?;
    println!(
        "Coordinated Inventory cutover resumed for Agent {}.",
        summary.agent_id.as_deref().unwrap_or("unknown")
    );
    if let Some(revision) = summary.preserved_revision {
        println!("  Preserved revision: {revision}");
    }
    if let Some(fingerprint) = &summary.fingerprint_sha256 {
        println!("  v2 fingerprint: {fingerprint}");
    }
    if let Some(resumed_at) = &summary.resumed_at {
        println!("  Resumed at: {resumed_at}");
    }
    println!(
        "Business writes are now authorized: ordinary Reports are v2-only and the frozen v1 route replays retained Receipts exactly. Restoring the coordinated checkpoint is no longer a software rollback."
    );
    Ok(())
}

/// Restore a coordinated checkpoint while the cutover has not resumed business
/// writes. After resume this is refused; forward repair or a separate
/// disaster-recovery action is required instead.
pub async fn run_cutover_rollback(
    args: &CutoverRollbackArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let summary = crate::cutover::rollback_cutover(
        &args.checkpoint,
        &args.restore_dir,
        args.converted.as_deref(),
    )
    .await
    .map_err(|error| format!("cutover rollback failed: {error}"))?;
    println!(
        "Coordinated checkpoint restored in isolation to {}.",
        args.restore_dir.display()
    );
    print_checkpoint_summary(&summary);
    println!(
        "Point the old binaries at the restored deployment (server.isolated.toml and agent.isolated.toml). Do not start the old binary against the converted database."
    );
    println!("No collector, ingestion, Admin write or external notification worker was started.");
    Ok(())
}

/// Create one sanitized backup artifact inside an Offline Backup Window. This
/// is the only creation path (ADR 0008): it takes the exclusive ownership
/// guard, applies the optional `backup_required_mount` layout guard, and
/// writes to the configured `backup_dir`.
pub async fn run_backup(config: &ServerConfig) -> Result<String, Box<dyn std::error::Error>> {
    crate::init::restrict_umask();
    // Never open a database the running Server owns (issue #160).
    let _ownership = crate::ownership::acquire_for_deployment(&config.db_path, config.development)?;
    crate::backup::check_layout(
        &config.db_path,
        config.backup_dir.as_ref(),
        config.backup_required_mount.as_deref(),
    )?;
    let pepper = load_pepper_file(&config.pepper_file)?;
    let auth = if config.development {
        AuthConfig::development(pepper, config.public_base_url.clone())
    } else {
        AuthConfig::production(pepper, config.public_base_url.clone())
    };
    let database = ServerDatabase::open_existing(ServerDatabaseConfig::for_deployment(
        &config.db_path,
        config.development,
    ))
    .await?;
    let state =
        crate::http::AppState::new(database, None, auth).with_backup_dir(config.backup_dir.clone());
    let artifact = crate::backup::create_offline(&state).await?;
    println!(
        "Redaction rewrote {} text value(s) and {} receipt(s).",
        artifact.sanitize_summary.rewritten_text_values,
        artifact.sanitize_summary.rewritten_receipts
    );
    Ok(artifact.filename)
}

/// Run one authoritative integrity check against the stopped Server database
/// and report the verdict. This is the offline decision the serving process no
/// longer attempts: it needs the exclusive ownership guard, opens read-write so
/// SQLite can attach its WAL sidecars, and reuses the bounded start-up check
/// (ADR 0008, issue #194).
pub async fn run_verify_integrity(config: &ServerConfig) -> Result<(), Box<dyn std::error::Error>> {
    crate::init::restrict_umask();
    let _ownership = crate::ownership::acquire_for_deployment(&config.db_path, config.development)?;
    match ServerDatabase::open_existing(ServerDatabaseConfig::for_deployment(
        &config.db_path,
        config.development,
    ))
    .await
    {
        Ok(database) => {
            database.close().await;
            println!("SQLite integrity check: ok");
            Ok(())
        }
        Err(crate::database::ServerDatabaseError::IntegrityFailed(message)) => {
            Err(format!("SQLite integrity check failed: {message}").into())
        }
        Err(error) => Err(Box::new(error)),
    }
}

/// Report per-table progress of the Storage Backend Migration.
fn human_duration(duration: Duration) -> String {
    let seconds = duration.as_secs_f64();
    if seconds < 60.0 {
        format!("{seconds:.1}s")
    } else if seconds < 3600.0 {
        format!("{:.1}min", seconds / 60.0)
    } else {
        format!("{:.1}h", seconds / 3600.0)
    }
}

/// Run the offline Storage Backend Migration (ADR 0013, issue #257): copy a
/// stopped SQLite deployment into an empty PostgreSQL database, verify every
/// table, record the baseline, and write the source's sibling marker.
pub async fn run_storage_migrate(
    args: &StorageMigrateArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let source = ServerConfig::resolve(Some(args.source.as_path()), &Default::default())?;
    let target = ServerConfig::resolve(Some(args.target.as_path()), &Default::default())?;
    let mut progress = |table: crate::storage_migration::TableProgress<'_>| {
        let remaining = match table.estimated_remaining {
            Some(remaining) => format!(", about {} remaining", human_duration(remaining)),
            None => String::new(),
        };
        println!(
            "table {}/{} {}: {} row(s); {} of {} row(s) copied in {}{}",
            table.index,
            table.tables,
            table.table,
            table.rows,
            table.copied_rows,
            table.total_rows,
            human_duration(table.elapsed),
            remaining
        );
    };
    let summary = crate::storage_migration::migrate(&source, &target, &mut progress).await?;
    println!(
        "Migrated {} row(s) in {} table(s) from {} into {} (content digest {}, {} identity sequence(s) advanced).",
        summary.row_count,
        summary.table_count,
        summary.source_path.display(),
        summary.target_description,
        summary.content_sha256,
        summary.sequence_count
    );
    println!(
        "The source file is unchanged; its migration marker is {}.",
        summary.marker_path.display()
    );
    println!(
        "Start the Server on PostgreSQL with {} next.",
        args.target.display()
    );
    Ok(())
}

/// Abort a completed Storage Backend Migration while the PostgreSQL target has
/// accepted no write since the baseline, and remove the source marker.
pub async fn run_storage_migrate_abort(
    source: &Path,
    target: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let source = ServerConfig::resolve(Some(source), &Default::default())?;
    let target = ServerConfig::resolve(Some(target), &Default::default())?;
    let summary = crate::storage_migration::abort(&source, &target).await?;
    println!(
        "Aborted the Storage Backend Migration recorded at {}: {} table(s) and {} row(s) were removed from {}, which is empty again.",
        summary.completed_at, summary.table_count, summary.row_count, summary.target_description
    );
    println!(
        "The SQLite database may serve again; {} is gone.",
        crate::storage_migration::marker_path(&source.db_path).display()
    );
    Ok(())
}

/// Run the HTTP Server: validate the listen address, load the pepper and
/// database with strict permission checks, and serve the API plus Web
/// assets until shutdown.
pub async fn run_serve(config: &ServerConfig) -> Result<(), Box<dyn std::error::Error>> {
    crate::init::restrict_umask();
    // The stop signals are taken over before anything else, so a SIGTERM or
    // SIGINT that arrives while the Server is still starting is held and
    // answered by the same graceful drain once startup finishes, instead of
    // falling through to the default disposition that kills the process with
    // no drain and no checkpoint.
    let mut shutdown_signals = ShutdownSignals::install()?;
    tracing::info!("{} starting", crate::startup_version_line());
    let native_tls = match config.tls.as_ref() {
        Some(tls) => Some(crate::transport::load_rustls_config(tls).await?),
        None => None,
    };
    let listener_is_loopback = config.listen.ip().is_loopback();
    let trusted_proxy_cidrs: &[ipnet::IpNet] = if config.development && !listener_is_loopback {
        &[]
    } else {
        &config.trusted_proxy_cidrs
    };
    crate::validate_listen_address_with_transport(
        config.listen,
        native_tls.is_some(),
        trusted_proxy_cidrs,
        config.trusted_proxy_scheme.as_deref(),
    )?;

    // Exclusive stopped-Server detection (design §12, issues #51/#160): the
    // serving process holds the database ownership guard for its lifetime, so
    // every offline CLI command refuses while a Server is running, and a
    // second Server refuses to start over the same database. The PostgreSQL
    // backend owns its schema through the session advisory lock it takes when
    // it connects (ADR 0013, issue #255), so no file guard applies there.
    let _ownership = if config.uses_postgres() {
        None
    } else {
        Some(crate::ownership::acquire(&config.db_path)?)
    };

    let pepper = load_pepper_file(&config.pepper_file)?;
    let auth = if config.development {
        AuthConfig::development(pepper, config.public_base_url.clone())
    } else {
        AuthConfig::production(pepper, config.public_base_url.clone())
    };

    let database = crate::database::ServerDatabase::open_existing(config.storage_config()?).await?;
    // Issue #192: a converted deployment that has not passed the explicit
    // cutover gate must not start a single business writer. It still serves
    // read-only diagnostics and reports itself not ready, so an operator can
    // inspect the deployment without any write or external side effect.
    let cutover_blocked = database.inventory_cutover().business_writes_blocked();
    if cutover_blocked {
        tracing::warn!(
            "Inventory cutover not resumed: serving read-only diagnostics only. No collection, ingestion, Admin mutation or external-effect worker will start. Run 'platpulse-server cutover resume' against the converted deployment."
        );
    }
    // Issue #210: the retention catalog is a compile-time contract
    // (investigation floors, and one bounded cleanup target per supported
    // family). It is checked on every start — including a read-only cutover
    // deployment, which does no I/O for it — so a violated contract is visible
    // before any policy or cleanup surface is served.
    if let Err(violation) = crate::retention::audit_catalog() {
        tracing::error!(error = %violation, "retention catalog contract violated");
    }
    if !cutover_blocked {
        // Retention is a fixed, bounded startup task. Re-running after a crash
        // is safe: each invocation deletes at most one batch and never touches
        // the history state/coverage/evidence tables.
        if let Err(error) =
            crate::retention::cleanup_raw_block_summaries(database.pool(), crate::auth::now_utc())
                .await
        {
            tracing::warn!(error = %error, "raw block retention cleanup deferred");
        }
        if let Err(error) =
            crate::metric_history::release_expired(database.pool(), crate::auth::now_utc()).await
        {
            tracing::warn!(error = %error, "raw metric retention cleanup deferred");
        }
        // Issue #217: the recorded synchronization and consensus states expire
        // by the same fixed, bounded startup task.
        if let Err(error) = crate::retention::cleanup_expired_observation_state(
            database.pool(),
            crate::auth::now_utc(),
        )
        .await
        {
            tracing::warn!(error = %error, "state retention cleanup deferred");
        }
        // Issue #214: each aggregate tier expires by its own window, so the
        // 1-minute buckets a widened read can no longer be served leave while
        // the 5-minute buckets covering the same stretch stay.
        if let Err(error) = crate::retention::cleanup_expired_metric_aggregates(
            database.pool(),
            crate::auth::now_utc(),
        )
        .await
        {
            tracing::warn!(error = %error, "aggregate metric retention cleanup deferred");
        }
        // Retention policies are seeded idempotently with the design §11.4
        // defaults; existing rows are never rewritten.
        if let Err(error) = crate::retention::ensure_seeded(database.pool()).await {
            tracing::warn!(error = %error, "retention policy seeding deferred");
        }
    }
    let geo_loader = std::sync::Arc::new(crate::geo::GeoLoader::new(config.geo.clone()));
    if config.geo.is_some() {
        let initial_geo_loader = std::sync::Arc::clone(&geo_loader);
        let _initial_load = tokio::task::spawn_blocking(move || initial_geo_loader.reload())
            .await
            .unwrap_or(false);
    }
    let mut state = crate::AppState::new_with_proxy_policy(
        database,
        config.web_root.clone(),
        auth,
        config.trusted_proxy_cidrs.clone(),
        config.trusted_proxy_scheme.clone(),
        config.notifications.clone(),
    )
    .with_backup_dir(config.backup_dir.clone())
    .with_geo_loader(geo_loader);
    // The declared capacity policy (issue #212) is adopted before anything can
    // ingest a report, so a restart under pressure never records optional
    // history that the policy meant to pause. Reconcile also adopts an interval
    // an earlier process left open, and closes one whose policy is now off.
    let capacity = std::sync::Arc::new(crate::capacity::CapacityProtection::new(
        config.capacity.clone(),
        state.db().path(),
    ));
    // A failure here is deferred rather than fatal: the sampling worker
    // retries the same reconciliation on its next tick before it decides
    // anything, so a database that was briefly unreadable at startup cannot
    // quietly leave optional history running.
    if let Err(error) = capacity.reconcile(state.db().pool()).await {
        tracing::warn!(error = %error, "capacity protection reconcile deferred until the next sample");
    }
    state = state.with_capacity(std::sync::Arc::clone(&capacity));
    // The durable Geo provider selection is resolved once per installation
    // (issue #132). Before the key exists, the deployment's MMDB
    // configuration decides, so an upgrade keeps resolving with the same
    // local database and an installation without one stays Disabled. Neither
    // branch adds outbound traffic.
    let geo_selection = if cutover_blocked {
        // No durable selection write before the cutover gate. A quiesced
        // deployment keeps the disabled provider and starts no outbound work.
        crate::geo::GeoSelection {
            provider: crate::geo::GeoProvider::Disabled,
            generation: 0,
        }
    } else {
        match crate::geo::ensure_provider_selection(state.db().pool(), config.geo.is_some()).await {
            Ok(selection) => selection,
            Err(error) => {
                tracing::warn!(error = %error, "Geo provider selection deferred");
                crate::geo::GeoSelection {
                    provider: crate::geo::GeoProvider::Disabled,
                    generation: 0,
                }
            }
        }
    };
    state = state.with_geo_provider(geo_selection);
    if let Some(provider_config) = config.validator_provider.clone() {
        // The configured calendar is a read contract for retained Validator
        // evidence, so it is installed even when the Provider itself cannot
        // start: a disabled or failed Provider must never silently re-read
        // stored days in UTC (#219).
        state = state.with_validator_timezone(provider_config.timezone.clone());
        match crate::validator::PlatScanValidatorProvider::new(
            provider_config.networks.clone(),
            std::time::Duration::from_secs(provider_config.timeout_seconds),
        ) {
            Ok(provider) => {
                state = state
                    .with_validator_provider(std::sync::Arc::new(provider))
                    .with_validator_freshness_seconds(provider_config.stale_after_seconds());
            }
            Err(error) => tracing::warn!(error = %error, "Validator Provider disabled"),
        }
    }
    // Development mode never touches a real provider: the e2e suite and
    // local development observe delivery state machines deterministically
    // through the fixed-failure double (production uses TelegramProvider).
    if config.development {
        state = state
            .with_delivery_provider(std::sync::Arc::new(crate::notifications::DevNullProvider));
    }
    let app = crate::http::build_app_with_native_tls(state.clone(), native_tls.is_some());
    enum BoundMainListener {
        Tls {
            listener: std::net::TcpListener,
            tls_config: axum_server::tls_rustls::RustlsConfig,
        },
        Plain(tokio::net::TcpListener),
    }
    let bound_listener = match native_tls.clone() {
        Some(tls_config) => {
            let listener = match std::net::TcpListener::bind(config.listen) {
                Ok(listener) => listener,
                Err(error) => {
                    state.db().close().await;
                    return Err(Box::new(error));
                }
            };
            if let Err(error) = listener.set_nonblocking(true) {
                state.db().close().await;
                return Err(Box::new(error));
            }
            BoundMainListener::Tls {
                listener,
                tls_config,
            }
        }
        None => match tokio::net::TcpListener::bind(config.listen).await {
            Ok(listener) => BoundMainListener::Plain(listener),
            Err(error) => {
                state.db().close().await;
                return Err(Box::new(error));
            }
        },
    };
    state.metrics().set_listener_enabled(config.metrics.enabled);
    let mut metrics_handle = None;
    if config.metrics.enabled {
        let metrics_proxy_cidrs: &[ipnet::IpNet] =
            if config.development && !config.metrics.listen.ip().is_loopback() {
                &[]
            } else {
                &config.trusted_proxy_cidrs
            };
        if let Err(error) = crate::validate_listen_address_with_transport(
            config.metrics.listen,
            native_tls.is_some(),
            metrics_proxy_cidrs,
            config.trusted_proxy_scheme.as_deref(),
        ) {
            state.metrics().observe_listener_failure();
            state.db().close().await;
            return Err(Box::new(error));
        }
        match start_metrics_listener(&state, config.metrics.listen, native_tls.clone()) {
            Ok(handle) => metrics_handle = Some(handle),
            Err(error) => {
                state.metrics().observe_listener_failure();
                state.db().close().await;
                return Err(error);
            }
        }
        state.metrics().set_listener_ready(true);
    }

    let mut worker_handles = Vec::new();

    if !cutover_blocked {
        // Geo database reload and raw-IP cache cleanup are deliberately
        // best-effort. A malformed replacement keeps the last-good reader and
        // never interrupts report ingestion or readiness. A provider that does
        // not read a local database is never reloaded.
        {
            let geo_state = state.clone();
            worker_handles.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
                loop {
                    if geo_state.is_shutting_down() {
                        break;
                    }
                    tokio::select! {
                        _ = geo_state.shutdown_signal() => break,
                        _ = tick.tick() => {}
                    }
                    if geo_state.is_shutting_down() {
                        break;
                    }
                    let before_geo = geo_state.geo_status();
                    let reload_changed = if geo_state.geo_config().provider.needs_local_database() {
                        let geo_loader = std::sync::Arc::clone(geo_state.geo());
                        tokio::task::spawn_blocking(move || geo_loader.reload_if_changed())
                            .await
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    let after_geo = geo_state.geo_status();
                    let cleanup_changed = {
                        let now = crate::auth::format_rfc3339(crate::auth::now_utc());
                        match crate::geo::cleanup_cache(
                            geo_state.db().pool(),
                            &now,
                            geo_state.geo_config().provider,
                        )
                        .await
                        {
                            Ok(removed) => removed > 0,
                            Err(error) => {
                                tracing::warn!(error = %error, "geo cache cleanup deferred");
                                false
                            }
                        }
                    };
                    if reload_changed || before_geo != after_geo || cleanup_changed {
                        geo_state
                            .admin_realtime()
                            .publish(AdminResource::Geo, None::<String>);
                        geo_state
                            .public_realtime()
                            .publish(PublicResource::Geo, None::<String>);
                    }
                }
            }));
        }

        // Background Geo resolution (issue #132): report ingestion only records
        // Peer references; this worker owns country lookups and cache writes, so
        // a slow or replaced database never occupies the receipt transaction and
        // a provider change never leaves work running under the old selection.
        {
            let geo_state = state.clone();
            worker_handles.push(tokio::spawn(crate::geo_backfill::run_worker(geo_state)));
        }

        // Retention sweeps (issues #213/#214/#217): each family is bounded by
        // its own window on a fixed cadence. The sweep is deliberately not part
        // of the receipt path - a cleanup statement and a concurrent Report
        // took the same series-state rows in opposite orders and deadlocked on
        // PostgreSQL (40P01), where the Report must never be the victim.
        {
            let retention_state = state.clone();
            worker_handles.push(tokio::spawn(crate::retention::run_worker(retention_state)));
        }

        // Capacity sampling (issue #212): the worker below only samples when a
        // policy is declared. It opens a protection interval when the state
        // filesystem falls under the floor and closes it when the declared
        // release level is reached, so optional history pauses and resumes with
        // a durable gap between the two, never a silent one. Startup reconcile
        // above already ran once, so a disabled policy spawns nothing.
        if capacity.config().enabled() {
            let capacity_state = state.clone();
            let capacity_worker = std::sync::Arc::clone(&capacity);
            worker_handles.push(tokio::spawn(async move {
                let pool = capacity_state.db().pool().clone();
                capacity_worker
                    .run_worker(pool, capacity_state.shutdown_signal())
                    .await;
            }));
        }

        // Operations left `running` by a crash are honestly failed (issue #50,
        // webui.md §5.5); queued rows survive and the worker below picks them up.
        if let Err(error) =
            crate::operations::requeue_interrupted_operations(state.db().pool()).await
        {
            tracing::warn!(error = %error, "operation re-arm deferred");
        }

        // Alert evaluation sweep: persists rule state and Incident transitions
        // for every active subject on a fixed cadence. Report
        // ingestion already evaluates its reported subjects in-transaction; the
        // sweep covers time-based facts and restores timers after restart. The
        // loop stops on shutdown and every sweep drains before the WAL
        // checkpoint.
        {
            let sweep_state = state.clone();
            worker_handles.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(crate::alerts::SWEEP_INTERVAL);
                loop {
                    if sweep_state.is_shutting_down() {
                        break;
                    }
                    tokio::select! {
                        _ = sweep_state.shutdown_signal() => break,
                        _ = tick.tick() => {}
                    }
                    if sweep_state.is_shutting_down() {
                        break;
                    }
                    sweep_state
                        .mark_critical_worker_heartbeat(crate::http::ALERT_WORKER_HEARTBEAT_INDEX);
                    match crate::alerts::sweep(&sweep_state).await {
                        Ok(changes) if changes > 0 => {
                            sweep_state
                                .admin_realtime()
                                .publish(AdminResource::Alerts, None::<String>);
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(error = %error, "alert evaluation sweep deferred");
                        }
                    }
                }
            }));
        }

        // Notification delivery worker: sends due Outbox rows
        // through the configured channels with bounded retry/backoff and
        // Retry-After awareness, reaches DeadLetter after max attempts, and
        // re-arms Deliveries left in_flight by a crash. The loop stops on
        // shutdown; the worker publishes Admin invalidations only.
        {
            let worker_state = state.clone();
            worker_handles.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(crate::notifications::DELIVERY_INTERVAL);
                loop {
                    if worker_state.is_shutting_down() {
                        break;
                    }
                    tokio::select! {
                        _ = worker_state.shutdown_signal() => break,
                        _ = tick.tick() => {}
                    }
                    if worker_state.is_shutting_down() {
                        break;
                    }
                    worker_state.mark_critical_worker_heartbeat(
                        crate::http::NOTIFICATION_WORKER_HEARTBEAT_INDEX,
                    );
                    match crate::notifications::process_due_deliveries(
                        &worker_state,
                        &*worker_state.delivery_provider(),
                    )
                    .await
                    {
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(error = %error, "notification delivery deferred");
                        }
                    }
                }
            }));
        }

        // Operations worker (issue #50, webui.md §5.5): advances one queued
        // retention/backup/Doctor Operation per tick in bounded steps. State is
        // persisted per step, so navigation, browser close, or SSE loss never
        // loses progress; SSE publishes only accelerate REST refetches.
        {
            let worker_state = state.clone();
            worker_handles.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(crate::operations::OPERATION_INTERVAL);
                loop {
                    if worker_state.is_shutting_down() {
                        break;
                    }
                    tokio::select! {
                        _ = worker_state.shutdown_signal() => break,
                        _ = tick.tick() => {}
                    }
                    if worker_state.is_shutting_down() {
                        break;
                    }
                    worker_state.mark_critical_worker_heartbeat(
                        crate::http::OPERATION_WORKER_HEARTBEAT_INDEX,
                    );
                    match crate::operations::process_operations(&worker_state).await {
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(error = %error, "operation worker deferred");
                        }
                    }
                }
            }));
        }

        // Automatic Validator identity discovery and Provider refresh are
        // Server-owned. Discovery runs even when no Provider is configured, so a
        // Node with a validated Network and a full P2P public key still gets an
        // automatic correspondence whose Current Validator Status is an explicit
        // Unknown/not-configured. Provider refresh is deduplicated by the
        // registered Validator table, never by Node links, and its failures are
        // persisted as diagnostics without entering Node health or readiness.
        {
            let refresh_seconds = config
                .validator_provider
                .as_ref()
                .map(|provider| provider.refresh_seconds)
                .unwrap_or(60);
            let timezone = config
                .validator_provider
                .as_ref()
                .map(|provider| provider.timezone.clone())
                .unwrap_or_else(|| "UTC".to_owned());
            // Whether a Provider is configured at all. Discovery still runs for an
            // unconfigured deployment so an observed chain key establishes its
            // automatic correspondence. Without a deployment there is no source to
            // query, so the refresh pass is skipped instead of replacing every
            // established observation with a blanket NotConfigured result.
            let provider_configured = config.validator_provider.is_some();
            let provider_state = state.clone();
            worker_handles.push(tokio::spawn(async move {
                let mut tick =
                    tokio::time::interval(std::time::Duration::from_secs(refresh_seconds));
                loop {
                    if provider_state.is_shutting_down() {
                        break;
                    }
                    tokio::select! {
                        _ = provider_state.shutdown_signal() => break,
                        _ = tick.tick() => {}
                    }
                    if provider_state.is_shutting_down() {
                        break;
                    }
                    // Automatic identity discovery runs first so a newly observed
                    // chain key is registered and fetched in the same cycle
                    // (#173). It only writes Validator identity state and never
                    // enters Node health or Server readiness.
                    match crate::validator::discover_automatic_links(provider_state.db()).await {
                        // A pass that opened or closed an automatic Link changes what
                        // the Admin identity coverage, the Validator registry and the
                        // Node identity panel answer. Publish the same canonical
                        // invalidation the Provider refresh uses, because with no
                        // Provider configured this loop is the only publisher: without
                        // it an already-open page would keep its stale answer until the
                        // operator navigated or reloaded.
                        Ok(summary) if summary.changed_associations() => {
                            provider_state
                                .admin_realtime()
                                .publish(AdminResource::Validator, None::<String>);
                            provider_state
                                .public_realtime()
                                .publish(PublicResource::Validator, None::<String>);
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(error = %error, "Validator identity discovery deferred");
                        }
                    }
                    if !provider_configured {
                        continue;
                    }
                    match crate::validator::refresh_all_fenced(
                        provider_state.db(),
                        &*provider_state.validator_provider(),
                        provider_state.channels(),
                        &timezone,
                        Some(&provider_state.write_fences().validators),
                    )
                    .await
                    {
                        Ok(summary)
                            if summary.invalidations > 0 || summary.alert_invalidations > 0 =>
                        {
                            if summary.invalidations > 0 {
                                for validator_id in &summary.invalidated_validator_ids {
                                    provider_state.admin_realtime().publish(
                                        AdminResource::Validator,
                                        Some(validator_id.clone()),
                                    );
                                    provider_state.public_realtime().publish(
                                        PublicResource::Validator,
                                        Some(validator_id.clone()),
                                    );
                                }
                                for network_key in &summary.invalidated_network_keys {
                                    provider_state
                                        .admin_realtime()
                                        .publish(AdminResource::Network, Some(network_key.clone()));
                                    provider_state.public_realtime().publish(
                                        PublicResource::Network,
                                        Some(network_key.clone()),
                                    );
                                }
                            }
                            if summary.alert_invalidations > 0 {
                                provider_state
                                    .admin_realtime()
                                    .publish(AdminResource::Alerts, None::<String>);
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(error = %error, "Validator Provider refresh deferred");
                        }
                    }
                }
            }));
        }

        // Reward Wallet Balance (issue #246): one fixed-address PlatScan read
        // per minute, independent of Home traffic and unrelated to the
        // Validator Provider. Development mode starts nothing, so local runs
        // and the e2e suite never contact PlatScan.
        match crate::reward_wallet::PlatScanBalanceSource::platscan() {
            Ok(source) => {
                if let Some(worker) =
                    crate::reward_wallet::start(&state, config.development, source)
                {
                    worker_handles.push(worker);
                }
            }
            Err(error) => tracing::warn!(error = %error, "Reward Wallet refresher disabled"),
        }
    }

    // Storage Backend ownership (ADR 0013, issue #255): the PostgreSQL backend
    // proves on a heartbeat that this process still owns the schema. The future
    // completes only when that proof fails, so the select below stops serving
    // and exits non-zero instead of writing into a database another Server may
    // have taken over. The SQLite backend never completes it.
    let ownership_lost = state.db().ownership_lost();
    tokio::pin!(ownership_lost);

    tracing::info!(listen = %config.listen, "listening");
    match bound_listener {
        BoundMainListener::Tls {
            listener,
            tls_config,
        } => {
            let handle = axum_server::Handle::new();
            let server = match axum_server::from_tcp_rustls(listener, tls_config) {
                Ok(server) => server
                    .handle(handle.clone())
                    .serve(app.into_make_service_with_connect_info::<std::net::SocketAddr>()),
                Err(error) => {
                    state.begin_shutdown();
                    let _ = drain_runtime::<std::future::Ready<Result<(), std::io::Error>>, _>(
                        &state,
                        None,
                        || {},
                        &mut worker_handles,
                        &mut metrics_handle,
                    )
                    .await;
                    let _ = state.checkpoint_wal().await;
                    state.db().close().await;
                    return Err(Box::new(error));
                }
            };
            serve_listener(
                &state,
                server,
                || handle.graceful_shutdown(Some(SHUTDOWN_DRAIN_TIMEOUT)),
                &mut shutdown_signals,
                ownership_lost,
                &mut worker_handles,
                &mut metrics_handle,
            )
            .await?;
        }
        BoundMainListener::Plain(listener) => {
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            let server = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .into_future();
            serve_listener(
                &state,
                server,
                || {
                    let _ = shutdown_tx.send(());
                },
                &mut shutdown_signals,
                ownership_lost,
                &mut worker_handles,
                &mut metrics_handle,
            )
            .await?;
        }
    }
    tracing::info!(outcome = "complete", "shutdown complete");
    Ok(())
}

async fn serve_listener<F, E>(
    state: &crate::AppState,
    server: F,
    stop_listener: impl FnOnce(),
    shutdown_signals: &mut ShutdownSignals,
    ownership_lost: impl std::future::Future<Output = ()>,
    worker_handles: &mut [tokio::task::JoinHandle<()>],
    metrics_handle: &mut Option<tokio::task::JoinHandle<Result<(), String>>>,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: std::future::Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    tokio::pin!(server);
    tokio::pin!(ownership_lost);
    let mut cause = ShutdownCause::Signal;
    let mut server_exited: Option<Result<(), String>> = None;
    tokio::select! {
        result = &mut server => {
            server_exited = Some(result.map_err(|error| error.to_string()));
            cause = ShutdownCause::ListenerExited;
        }
        _ = shutdown_signals.recv() => {}
        _ = &mut ownership_lost => cause = ShutdownCause::OwnershipLost,
    }
    log_shutdown_cause(
        cause,
        server_exited
            .as_ref()
            .and_then(|result| result.as_ref().err())
            .map(String::as_str),
    );
    state.begin_shutdown();
    let mut outcome = drain_runtime(
        state,
        server_exited.is_none().then_some(&mut server),
        stop_listener,
        worker_handles,
        metrics_handle,
    )
    .await;
    if let Some(exited) = &server_exited {
        outcome.listener_stopped = exited.is_ok();
    }
    let checkpointed = state.checkpoint_wal().await.is_ok();
    state.db().close().await;
    finish_shutdown(cause, outcome, checkpointed)
}

fn start_metrics_listener(
    state: &crate::AppState,
    listen: SocketAddr,
    tls: Option<axum_server::tls_rustls::RustlsConfig>,
) -> Result<tokio::task::JoinHandle<Result<(), String>>, Box<dyn std::error::Error>> {
    let listener =
        std::net::TcpListener::bind(listen).map_err(|_| "metrics listener bind failed")?;
    listener
        .set_nonblocking(true)
        .map_err(|_| "metrics listener setup failed")?;
    let require_trusted_proxy = !listen.ip().is_loopback() && tls.is_none();
    let app =
        crate::metrics::build_app_with_native_tls(state, require_trusted_proxy, tls.is_some());
    if let Some(tls_config) = tls {
        let server = axum_server::from_tcp_rustls(listener, tls_config)
            .map_err(|_| "metrics TLS listener could not be prepared")?;
        let handle = axum_server::Handle::new();
        let server = server
            .handle(handle.clone())
            .serve(app.into_make_service_with_connect_info::<std::net::SocketAddr>());
        let shutdown_state = state.clone();
        let metrics_state = state.clone();
        Ok(tokio::spawn(async move {
            tokio::pin!(server);
            let result = tokio::select! {
                result = &mut server => result.map_err(|_| "metrics TLS listener failed".to_owned()),
                _ = shutdown_state.shutdown_signal() => {
                    handle.graceful_shutdown(Some(Duration::from_secs(10)));
                    server.await.map_err(|_| "metrics TLS listener failed during shutdown".to_owned())
                }
            };
            if result.is_err() {
                metrics_state.metrics().observe_listener_failure();
                metrics_state.metrics().set_listener_ready(false);
            }
            result
        }))
    } else {
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let shutdown_state = state.clone();
        let metrics_state = state.clone();
        let server = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown_state.shutdown_signal().await;
        })
        .into_future();
        Ok(tokio::spawn(async move {
            let result = server
                .await
                .map_err(|_| "metrics listener failed".to_owned());
            if result.is_err() {
                metrics_state.metrics().observe_listener_failure();
                metrics_state.metrics().set_listener_ready(false);
            }
            result
        }))
    }
}

/// Bound on the graceful drain that follows a stop: the listener, in-flight
/// ingestion, background workers, and the metrics listener all share it.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Why the serving process is stopping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownCause {
    /// A termination signal arrived; the deployment is still ours.
    Signal,
    /// The Storage Backend proved this process no longer owns the schema
    /// (ADR 0013, issue #255). The process must stop writing and exit non-zero.
    OwnershipLost,
    /// The HTTP listener exited before a stop signal or ownership loss.
    ListenerExited,
}

/// What the graceful drain managed before its deadline.
#[derive(Debug, Clone, Copy)]
struct DrainOutcome {
    listener_stopped: bool,
    drained: bool,
    workers_drained: bool,
    metrics_drained: bool,
}

impl DrainOutcome {
    fn complete(self) -> bool {
        self.listener_stopped && self.drained && self.workers_drained && self.metrics_drained
    }

    fn summary(self) -> String {
        format!(
            "listener={}, drained={}, workers={}, metrics={}",
            self.listener_stopped, self.drained, self.workers_drained, self.metrics_drained
        )
    }
}

/// Record why the Server is draining, at the severity the cause deserves.
fn log_shutdown_cause(cause: ShutdownCause, listener_error: Option<&str>) {
    match cause {
        ShutdownCause::Signal => {
            tracing::info!("shutdown signal received; draining for up to 10s");
        }
        ShutdownCause::OwnershipLost => {
            tracing::error!(
                "storage backend ownership lost; stopping the Server and draining for up to 10s"
            );
        }
        ShutdownCause::ListenerExited => match listener_error {
            Some(error) => {
                tracing::error!(error = %error, "HTTP listener exited with error; draining")
            }
            None => tracing::warn!("HTTP listener exited unexpectedly; draining"),
        },
    }
}

/// Stop the listener and drain in-flight ingestion, background workers, and the
/// metrics listener within [`SHUTDOWN_DRAIN_TIMEOUT`].
async fn drain_runtime<F, E>(
    state: &crate::AppState,
    server: Option<F>,
    stop_listener: impl FnOnce(),
    worker_handles: &mut [tokio::task::JoinHandle<()>],
    metrics_handle: &mut Option<tokio::task::JoinHandle<Result<(), String>>>,
) -> DrainOutcome
where
    F: std::future::Future<Output = Result<(), E>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    let (listener_stopped, drained) = match server {
        Some(mut server) => {
            stop_listener();
            let shutdown_result = tokio::time::timeout_at(deadline, async {
                tokio::join!(&mut server, state.wait_for_ingestion(deadline))
            })
            .await;
            match shutdown_result {
                Ok((server_result, drained)) => (server_result.is_ok(), drained),
                Err(_) => (false, false),
            }
        }
        None => (
            true,
            tokio::time::timeout_at(deadline, state.wait_for_ingestion(deadline))
                .await
                .unwrap_or(false),
        ),
    };
    let workers_drained = drain_workers(worker_handles, deadline).await;
    let refreshes_drained = state.geo_refresh().drain(deadline).await;
    DrainOutcome {
        listener_stopped,
        drained,
        workers_drained: workers_drained && refreshes_drained,
        metrics_drained: drain_metrics_listener(metrics_handle, deadline).await,
    }
}

/// Turn a completed stop into the process result.
///
/// A signal stop that drained cleanly succeeds. A stop caused by lost Storage
/// Backend ownership always fails, even when the drain was clean: this process
/// may no longer be the writer, so an operator must see a non-zero exit.
fn finish_shutdown(
    cause: ShutdownCause,
    outcome: DrainOutcome,
    checkpointed: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    match cause {
        ShutdownCause::Signal if outcome.complete() && checkpointed => Ok(()),
        ShutdownCause::Signal => Err(format!(
            "graceful shutdown incomplete ({}, checkpointed={checkpointed})",
            outcome.summary()
        )
        .into()),
        ShutdownCause::OwnershipLost => Err(format!(
            "Storage Backend ownership lost ({}, checkpointed={checkpointed})",
            outcome.summary()
        )
        .into()),
        ShutdownCause::ListenerExited => Err(format!(
            "HTTP listener exited ({}, checkpointed={checkpointed})",
            outcome.summary()
        )
        .into()),
    }
}

async fn drain_metrics_listener(
    handle: &mut Option<tokio::task::JoinHandle<Result<(), String>>>,
    deadline: tokio::time::Instant,
) -> bool {
    let Some(handle) = handle.take() else {
        return true;
    };
    match tokio::time::timeout_at(deadline, handle).await {
        Ok(Ok(Ok(()))) => true,
        Ok(Ok(Err(_))) | Ok(Err(_)) | Err(_) => false,
    }
}

async fn drain_workers(
    workers: &mut [tokio::task::JoinHandle<()>],
    deadline: tokio::time::Instant,
) -> bool {
    let mut drained = true;
    let mut timed_out = false;
    for worker in workers.iter_mut() {
        match tokio::time::timeout_at(deadline, worker).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(error = %error, "background worker panicked during shutdown");
                drained = false;
            }
            Err(_) => {
                drained = false;
                timed_out = true;
                break;
            }
        }
    }
    if timed_out {
        for worker in workers.iter() {
            if !worker.is_finished() {
                worker.abort();
            }
        }
    }
    drained
}

/// The stop signals of a serving process (SIGTERM and SIGINT on Unix).
///
/// Installing replaces the default disposition at once, and a signal that
/// arrives before [`ShutdownSignals::recv`] is first awaited is kept, so the
/// Server can install these first and still answer a stop sent during startup.
struct ShutdownSignals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
}

impl ShutdownSignals {
    fn install() -> Result<Self, String> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let handler = |kind: SignalKind, name: &str| {
                signal(kind).map_err(|error| format!("cannot install the {name} handler: {error}"))
            };
            Ok(Self {
                terminate: handler(SignalKind::terminate(), "SIGTERM")?,
                interrupt: handler(SignalKind::interrupt(), "SIGINT")?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    /// Wait until a stop signal has arrived since [`ShutdownSignals::install`].
    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.terminate.recv() => {}
                _ = self.interrupt.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

fn read_password() -> Result<String, HumanCreateError> {
    if std::io::stdin().is_terminal() {
        let first =
            rpassword::prompt_password("Password: ").map_err(HumanCreateError::PasswordInput)?;
        let second = rpassword::prompt_password("Confirm password: ")
            .map_err(HumanCreateError::PasswordInput)?;
        if first != second {
            return Err(HumanCreateError::PasswordMismatch);
        }
        Ok(first)
    } else {
        // Secure stdin/fd: the first line is the password; trailing line
        // endings are stripped, all other characters are kept verbatim.
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(HumanCreateError::PasswordInput)?;
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::{DrainOutcome, ShutdownCause, finish_shutdown, require_sqlite_storage};
    use crate::config::{CliOverrides, ServerConfig};

    /// A minimal PostgreSQL Storage Backend over a Unix-domain socket: it
    /// resolves without a reachable server, so the refusal paths can be
    /// exercised on any machine.
    const POSTGRES_CONFIG: &str = "\
state_dir = \"/srv/platpulse\"
[storage]
backend = \"postgres\"
[storage.postgres]
host = \"/run/postgresql\"
database = \"platpulse\"
user = \"platpulse\"
password_file = \"/etc/platpulse/postgres-password\"
";

    fn postgres_config() -> (tempfile::TempDir, ServerConfig) {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("platpulse.toml");
        std::fs::write(&path, POSTGRES_CONFIG).expect("the configuration file is writable");
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default())
            .expect("a PostgreSQL section resolves without a server");
        (dir, config)
    }

    #[test]
    fn file_operations_refuse_to_run_on_the_postgresql_storage_backend() {
        let (_dir, config) = postgres_config();
        for command in [
            "init",
            "backup",
            "restore",
            "verify-integrity",
            "checkpoint create",
            "cutover status",
            "cutover resume",
        ] {
            let error = require_sqlite_storage(&config, command)
                .expect_err("a SQLite file operation must refuse on PostgreSQL");
            let message = error.to_string();
            assert!(
                message.contains(command),
                "{command} is not named: {message}"
            );
            assert!(
                message.contains("PostgreSQL Storage Backend (ADR 0013)"),
                "{command} does not name the Storage Backend: {message}"
            );
            // The refusal points at the tooling that owns that database
            // instead of leaving the Operator to guess (ADR 0013 Q10/Q11).
            assert!(
                message.contains("pg_basebackup") && message.contains("pg_dump"),
                "{command} does not point at the PostgreSQL tooling: {message}"
            );
        }
    }

    #[test]
    fn a_sqlite_deployment_keeps_its_file_operations() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("platpulse.toml");
        std::fs::write(&path, "state_dir = \"/srv/platpulse\"\n").expect("writable");
        let config = ServerConfig::resolve(Some(&path), &CliOverrides::default())
            .expect("the default SQLite backend resolves");
        for command in ["backup", "restore", "verify-integrity", "checkpoint create"] {
            assert!(
                require_sqlite_storage(&config, command).is_ok(),
                "{command} must stay available on SQLite"
            );
        }
    }

    #[test]
    fn the_abort_mode_reuses_the_storage_backend_migration_paths() {
        use clap::Parser;
        let cli = super::Cli::try_parse_from([
            "platpulse-server",
            "storage",
            "migrate",
            "--source",
            "/etc/platpulse/server.toml",
            "--target",
            "/etc/platpulse/postgres.toml",
            "abort",
        ])
        .expect("storage migrate --source … --target … abort parses");
        match cli.command {
            Some(super::Command::Storage(super::StorageCommand::Migrate(args))) => {
                assert_eq!(
                    args.source,
                    std::path::PathBuf::from("/etc/platpulse/server.toml")
                );
                assert_eq!(
                    args.target,
                    std::path::PathBuf::from("/etc/platpulse/postgres.toml")
                );
                assert!(
                    matches!(args.action, Some(super::StorageMigrateAction::Abort)),
                    "the abort mode must be selected"
                );
            }
            other => panic!("expected storage migrate, got {other:?}"),
        }
    }

    #[test]
    fn migrate_without_a_mode_is_the_copy() {
        use clap::Parser;
        let cli = super::Cli::try_parse_from([
            "platpulse-server",
            "storage",
            "migrate",
            "--source",
            "/etc/platpulse/server.toml",
            "--target",
            "/etc/platpulse/postgres.toml",
        ])
        .expect("the copy needs no mode");
        match cli.command {
            Some(super::Command::Storage(super::StorageCommand::Migrate(args))) => {
                assert!(args.action.is_none(), "no mode means copy")
            }
            other => panic!("expected storage migrate, got {other:?}"),
        }
    }

    #[test]
    fn abort_without_the_storage_backend_migration_paths_is_a_usage_error() {
        use clap::Parser;
        let error = super::Cli::try_parse_from(["platpulse-server", "storage", "migrate", "abort"])
            .expect_err("abort without --source/--target must not parse");
        let rendered = error.to_string();
        assert!(rendered.contains("--source <SOURCE>"), "{rendered}");
        assert!(rendered.contains("--target <TARGET>"), "{rendered}");
    }

    fn drained() -> DrainOutcome {
        DrainOutcome {
            listener_stopped: true,
            drained: true,
            workers_drained: true,
            metrics_drained: true,
        }
    }

    #[test]
    fn a_complete_drain_after_a_signal_shuts_down_cleanly() {
        assert!(
            finish_shutdown(ShutdownCause::Signal, drained(), true).is_ok(),
            "a signal after a complete drain and a checkpoint is a clean exit"
        );
    }

    #[test]
    fn lost_ownership_exits_non_zero_even_after_a_clean_drain() {
        let error = finish_shutdown(ShutdownCause::OwnershipLost, drained(), true)
            .expect_err("losing the Storage Backend must fail the process");
        let message = error.to_string();
        assert!(
            message.contains("ownership lost"),
            "unexpected exit reason: {message}"
        );
    }

    #[test]
    fn stdin_password_keeps_spaces_and_strips_only_line_endings() {
        // read_password reads the real process stdin, which is not
        // injectable here; this test pins the trimming rule it applies.
        assert_eq!("a b c".trim_end_matches(['\r', '\n']), "a b c");
        assert_eq!("secret\r\n".trim_end_matches(['\r', '\n']), "secret");
        assert_eq!(" secret ".trim_end_matches(['\r', '\n']), " secret ");
    }

    #[tokio::test]
    async fn drain_workers_does_not_abort_healthy_workers_when_one_panics() {
        let healthy_finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&healthy_finished);
        let panicked = tokio::spawn(async {
            panic!("simulated worker panic");
        });
        let healthy = tokio::spawn(async move {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            flag.store(true, std::sync::atomic::Ordering::Release);
        });
        while !panicked.is_finished() {
            tokio::task::yield_now().await;
        }
        let mut workers = vec![panicked, healthy];
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let drained = super::drain_workers(&mut workers, deadline).await;
        assert!(
            !drained,
            "a panicked worker must mark worker drain incomplete"
        );
        assert!(
            healthy_finished.load(std::sync::atomic::Ordering::Acquire),
            "healthy worker must finish draining instead of being aborted"
        );
    }

    #[tokio::test]
    async fn drain_runtime_skips_completed_server_future_without_double_poll() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::test_support::test_database_in(dir.path()).await;
        let pepper_path = dir.path().join("pepper");
        crate::secrets::create_pepper_file(&pepper_path).unwrap();
        let auth = crate::auth::AuthConfig::development(
            crate::secrets::load_pepper_file(&pepper_path).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        );
        let state = crate::AppState::new(db, None, auth);
        let mut workers = vec![tokio::spawn(async {})];
        let mut metrics = None;
        let outcome = super::drain_runtime::<std::future::Ready<Result<(), std::io::Error>>, _>(
            &state,
            None,
            || panic!("stop_listener must not be called when server already exited"),
            &mut workers,
            &mut metrics,
        )
        .await;
        assert!(outcome.complete());
        let error = finish_shutdown(ShutdownCause::ListenerExited, outcome, true)
            .expect_err("unexpected listener exit must return an error");
        assert!(error.to_string().contains("listener exited"));
    }
}
