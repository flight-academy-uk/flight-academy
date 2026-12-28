//! CLI surface for the `flight-academy` binary: subcommand parsing,
//! configuration and dispatch. `main.rs` only calls [`run`].
//!
//! Every setting is read once at startup, from a flag or its environment
//! variable. A required setting that is missing (`DATABASE_URL`) stops the
//! process before anything else happens.
//!
//! Subcommands:
//!
//! * `serve` (default): bind and serve the HTTP API.
//! * `emit-spec`: write the OpenAPI document as pretty JSON to stdout
//!   (ADR-006 §A; format per ADR-018).
//! * `migrate`: apply pending database migrations (ADR-003 §C).

mod error;

pub use error::Error;
use error::Result;

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::time::Duration;

use clap::builder::BoolishValueParser;
use clap::{Args, Parser, Subcommand};
use flight_academy_auth::{ActorClass, Role, Subject};
use flight_academy_core::{TenantId, UserId};
use flight_academy_db::PoolSettings;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "flight-academy", about = "Flight Academy API", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the HTTP API (default if no subcommand given).
    Serve(ServeArgs),
    /// Emit the OpenAPI document as pretty JSON to stdout.
    EmitSpec,
    /// Apply pending database migrations, then create any missing audit
    /// partitions. Uses migration credentials.
    Migrate(DatabaseArgs),
    /// Create any missing audit partitions ahead of time, as a scheduled
    /// job. Uses migration credentials; exits non-zero on failure.
    EnsurePartitions(DatabaseArgs),
}

#[derive(Args)]
struct DatabaseArgs {
    /// PostgreSQL connection URL.
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    database_url: String,
}

#[derive(Args)]
struct ServeArgs {
    #[command(flatten)]
    database: DatabaseArgs,

    /// Address to listen on. Loopback by default; containers set 0.0.0.0.
    #[arg(long, env = "BIND_ADDR", default_value = "127.0.0.1:8080")]
    bind_addr: SocketAddr,

    /// Whole-request deadline in seconds, including the request body.
    #[arg(long, env = "FA_REQUEST_TIMEOUT_SECS", default_value_t = 30)]
    request_timeout_secs: u64,

    /// Largest request body in bytes.
    #[arg(long, env = "FA_BODY_LIMIT_BYTES", default_value_t = 256 * 1024)]
    body_limit_bytes: usize,

    /// Seconds to wait for in-flight requests after SIGTERM before exiting.
    #[arg(long, env = "FA_SHUTDOWN_GRACE_SECS", default_value_t = 25)]
    shutdown_grace_secs: u64,

    /// Maximum open database connections.
    #[arg(long, env = "FA_DB_MAX_CONNECTIONS", default_value_t = 10)]
    db_max_connections: u32,

    /// Seconds to wait for a free connection before failing the request.
    #[arg(long, env = "FA_DB_ACQUIRE_TIMEOUT_SECS", default_value_t = 5)]
    db_acquire_timeout_secs: u64,

    /// Per-statement limit in seconds, applied as `statement_timeout`.
    #[arg(long, env = "FA_DB_STATEMENT_TIMEOUT_SECS", default_value_t = 15)]
    db_statement_timeout_secs: u64,

    /// File holding the secret for keyed hashes in audit rows: at least 32
    /// random bytes, for example from `head -c 32 /dev/urandom`. Keep it
    /// stable across restarts so recorded hashes stay comparable.
    #[arg(long, env = "FA_AUDIT_KEY_FILE")]
    audit_key_file: std::path::PathBuf,

    #[command(flatten)]
    dev_auth: DevAuthArgs,
}

/// Development-only identity, removed when real authentication lands.
#[derive(Args)]
struct DevAuthArgs {
    /// Inject a fixed subject on tenant routes. Never enable in production.
    #[arg(
        long = "dev-auth",
        env = "FA_DEV_AUTH",
        value_parser = BoolishValueParser::new(),
        default_value = "false",
        action = clap::ArgAction::Set
    )]
    enabled: bool,

    /// The development user, as a public ID (`usr_...`).
    #[arg(long = "dev-user-id", env = "FA_DEV_USER_ID")]
    user_id: Option<UserId>,

    /// The development user's tenant, as a public ID (`ten_...`).
    #[arg(long = "dev-tenant-id", env = "FA_DEV_TENANT_ID")]
    tenant_id: Option<TenantId>,

    /// Comma-separated roles, e.g. `tenant-admin`. Unknown names are ignored.
    #[arg(long = "dev-roles", env = "FA_DEV_ROLES", default_value = "")]
    roles: String,
}

impl DevAuthArgs {
    fn subject(&self) -> Result<Option<Subject>> {
        if !self.enabled {
            return Ok(None);
        }
        let (Some(user_id), Some(tenant_id)) = (self.user_id, self.tenant_id) else {
            return Err(Error::Config {
                reason: "FA_DEV_AUTH is on but FA_DEV_USER_ID or FA_DEV_TENANT_ID is missing",
            });
        };
        let roles: BTreeSet<Role> = self
            .roles
            .split(',')
            .filter_map(|s| s.trim().parse::<Role>().ok())
            .collect();
        Ok(Some(Subject {
            user_id,
            actor_class: ActorClass::Member,
            tenant_id: Some(tenant_id),
            roles,
        }))
    }
}

/// Parse the CLI args and dispatch the chosen subcommand.
pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Serve(args)) => serve(args).await,
        None => serve(ServeArgs::from_env()).await,
        Some(Command::EmitSpec) => emit_spec(),
        Some(Command::Migrate(args)) => migrate(args).await,
        Some(Command::EnsurePartitions(args)) => ensure_partitions(args).await,
    }
}

impl ServeArgs {
    /// `serve` is the default subcommand; parse its settings from the
    /// environment alone when no subcommand is given. A missing required
    /// setting prints clap's error and exits, as it does for `serve`.
    fn from_env() -> Self {
        #[derive(Parser)]
        #[command(name = "flight-academy")]
        struct Only {
            #[command(flatten)]
            serve: ServeArgs,
        }
        Only::parse_from(["flight-academy"]).serve
    }
}

fn emit_spec() -> Result<()> {
    let json = flight_academy_api::openapi().to_pretty_json()?;
    println!("{json}");
    Ok(())
}

async fn serve(args: ServeArgs) -> Result<()> {
    init_tracing();

    let pool = PoolSettings {
        max_connections: args.db_max_connections,
        acquire_timeout: Duration::from_secs(args.db_acquire_timeout_secs),
        idle_timeout: Duration::from_secs(300),
        max_lifetime: Duration::from_secs(1800),
        statement_timeout: Some(Duration::from_secs(args.db_statement_timeout_secs)),
    };
    let app_config = flight_academy_api::AppConfig {
        request_timeout: Duration::from_secs(args.request_timeout_secs),
        body_limit: args.body_limit_bytes,
        dev_subject: args.dev_auth.subject()?,
        audit_key: read_audit_key(&args.audit_key_file)?,
    };
    if app_config.dev_subject.is_some() {
        tracing::warn!("development authentication is enabled; never use this in production");
    }

    let db = flight_academy_db::Db::connect(&args.database.database_url, &pool).await?;
    // Refuse to start on a server older than the oldest supported release.
    db.verify_server_version().await?;
    // The pool must run as an ordinary role that row-level security
    // applies to, writing audit rows only through the audit functions; see
    // `flight_academy_db::runtime_role::verify_runtime_role`.
    db.verify_runtime_role().await?;
    // Audit partitions are created by `migrate` and `ensure-partitions`,
    // never by the API. Watch their coverage once a day and say when it
    // runs short; `/readyz` fails only when it is about to run out.
    tokio::spawn(watch_audit_partitions(db.clone()));

    let listener = tokio::net::TcpListener::bind(args.bind_addr).await?;
    tracing::info!(addr = %args.bind_addr, "flight-academy listening");
    let app = flight_academy_api::app(&app_config).layer(axum::Extension(db));

    let (stopping_tx, stopping_rx) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        shutdown_signal().await;
        tracing::info!("shutdown signal received; draining in-flight requests");
        let _ = stopping_tx.send(());
    });
    let grace = Duration::from_secs(args.shutdown_grace_secs);
    tokio::select! {
        result = server => result?,
        () = async {
            if stopping_rx.await.is_ok() {
                tokio::time::sleep(grace).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            tracing::warn!(grace_secs = args.shutdown_grace_secs, "grace period elapsed; exiting with requests still in flight");
        }
    }
    Ok(())
}

/// Pool for the migration-credential commands. No statement timeout: a
/// migration may legitimately run long.
fn migration_pool() -> PoolSettings {
    PoolSettings {
        max_connections: 1,
        acquire_timeout: Duration::from_secs(30),
        idle_timeout: Duration::from_secs(300),
        max_lifetime: Duration::from_secs(1800),
        statement_timeout: None,
    }
}

async fn migrate(args: DatabaseArgs) -> Result<()> {
    init_tracing();

    let db = flight_academy_db::Db::connect(&args.database_url, &migration_pool()).await?;
    db.migrate().await?;
    tracing::info!("migrations applied");
    // The migrations are applied; a deploy need not stop over a failed
    // partition run while coverage is still comfortably sufficient.
    let created = ensure_and_verify(&db, OnEnsureError::Tolerate).await?;
    tracing::info!(created, "audit partitions ensured");
    Ok(())
}

async fn ensure_partitions(args: DatabaseArgs) -> Result<()> {
    init_tracing();
    let db = flight_academy_db::Db::connect(&args.database_url, &migration_pool()).await?;
    let created = ensure_and_verify(&db, OnEnsureError::Fail).await?;
    tracing::info!(created, "audit partitions ensured");
    Ok(())
}

/// Attempts at creating partitions. Creation gives up quickly when another
/// session holds a lock on `audit_events`, so a failed attempt is retried
/// after [`RETRY_DELAY`].
const PARTITION_ATTEMPTS: u32 = 5;
const RETRY_DELAY: Duration = Duration::from_secs(10);

/// Create missing audit partitions, retrying up to [`PARTITION_ATTEMPTS`]
/// times.
async fn ensure_audit_partitions(db: &flight_academy_db::Db) -> flight_academy_db::Result<i32> {
    let mut attempt = 1;
    loop {
        match db
            .ensure_audit_partitions(flight_academy_db::AUDIT_PARTITION_MONTHS_AHEAD)
            .await
        {
            Ok(created) => return Ok(created),
            Err(err) if attempt < PARTITION_ATTEMPTS => {
                tracing::warn!(%err, attempt, "could not ensure audit partitions; retrying");
                tokio::time::sleep(RETRY_DELAY).await;
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// What a failed partition run means for the command.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OnEnsureError {
    /// `migrate`: the migrations are applied, so warn and carry on while
    /// coverage is still comfortably sufficient.
    Tolerate,
    /// `ensure-partitions`: the run is the job's whole purpose, so fail.
    Fail,
}

/// Ensure partitions, then re-read coverage and fail while it is short of
/// [`flight_academy_db::PARTITION_WARNING_HEADROOM`]. The re-read catches
/// a run that created nothing because another session held the lock and
/// then failed, which would otherwise look like success.
async fn ensure_and_verify(db: &flight_academy_db::Db, on_error: OnEnsureError) -> Result<i32> {
    let ensured = ensure_audit_partitions(db).await;
    let now = time::OffsetDateTime::now_utc();
    let shortfall = db
        .audit_partition_coverage()
        .await
        .map(|c| c.needs_attention(now).then(|| c.covered_until(now)));
    partition_outcome(ensured, shortfall, on_error)
}

/// Decide a partition command's result from the run and the coverage
/// read after it. `shortfall` is `Some(covered_until)` when coverage
/// needs attention.
fn partition_outcome(
    ensured: flight_academy_db::Result<i32>,
    shortfall: flight_academy_db::Result<Option<time::OffsetDateTime>>,
    on_error: OnEnsureError,
) -> Result<i32> {
    match (ensured, shortfall) {
        (Err(err), _) if on_error == OnEnsureError::Fail => Err(err.into()),
        // Coverage cannot be confirmed, so the run cannot count as done.
        (Err(err), Err(read_err)) => {
            tracing::warn!(err = %read_err, "could not read audit partition coverage");
            Err(err.into())
        }
        (Ok(_), Err(err)) => Err(err.into()),
        (Err(err), Ok(Some(covered_until))) => {
            // Keep the run's cause in the log; the error says only what.
            tracing::warn!(%err, "could not ensure audit partitions");
            Err(Error::PartitionsShort { covered_until })
        }
        (Ok(_), Ok(Some(covered_until))) => Err(Error::PartitionsShort { covered_until }),
        (Err(err), Ok(None)) => {
            tracing::warn!(%err, "could not ensure audit partitions; coverage is still sufficient");
            Ok(0)
        }
        (Ok(created), Ok(None)) => Ok(created),
    }
}

/// Read partition coverage once a day for the life of the process and log
/// when it needs attention. Reads only; never creates anything.
async fn watch_audit_partitions(db: flight_academy_db::Db) {
    let mut daily = tokio::time::interval(Duration::from_secs(24 * 60 * 60));
    loop {
        daily.tick().await;
        let now = time::OffsetDateTime::now_utc();
        match db.audit_partition_coverage().await {
            Ok(coverage) if !coverage.is_ready(now) => tracing::error!(
                covered_until = %coverage.covered_until(now),
                "audit partitions are about to run out; run ensure-partitions"
            ),
            Ok(coverage) if coverage.needs_attention(now) => tracing::warn!(
                covered_until = %coverage.covered_until(now),
                "audit partitions are running short; check the ensure-partitions job"
            ),
            Ok(_) => {}
            Err(err) => tracing::error!(%err, "could not read audit partition coverage"),
        }
    }
}

/// Resolves on SIGTERM (what Kubernetes sends) or Ctrl-C.
async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            tracing::warn!("could not install the Ctrl-C handler; relying on SIGTERM");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => {
                tracing::warn!("could not install the SIGTERM handler; relying on Ctrl-C");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .json()
        .with_current_span(true)
        .with_span_list(false)
        .init();
}

/// Read the audit key file, refusing one shorter than the minimum. A file
/// that group or others have any access to is allowed but warned about: the
/// key is what keeps the slug hashes in Deny rows from being reversed, and
/// whoever can write it can replace it.
fn read_audit_key(path: &std::path::Path) -> Result<flight_academy_api::AuditKey> {
    let key_file = |source| Error::KeyFile {
        path: path.to_owned(),
        source,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(key_file)?
            .permissions()
            .mode();
        if accessible_by_others(mode) {
            tracing::warn!(
                path = %path.display(),
                mode = format!("{:o}", mode & 0o777),
                "FA_AUDIT_KEY_FILE is accessible to group or others; restrict it to the server's user (chmod 600)"
            );
        }
    }
    let bytes = std::fs::read(path).map_err(key_file)?;
    flight_academy_api::AuditKey::from_bytes(bytes).ok_or(Error::Config {
        reason: "FA_AUDIT_KEY_FILE holds fewer than 32 bytes",
    })
}

/// Whether a Unix file mode gives the group or others any access (read,
/// write or execute).
#[cfg(unix)]
fn accessible_by_others(mode: u32) -> bool {
    mode & 0o077 != 0
}

#[cfg(test)]
mod tests {
    use super::{OnEnsureError, partition_outcome};
    use time::macros::datetime;

    fn db_err() -> flight_academy_db::Error {
        flight_academy_db::Error::from(sqlx::Error::PoolTimedOut)
    }

    const SHORT: Option<time::OffsetDateTime> = Some(datetime!(2027-01-10 0:00 UTC));

    #[test]
    fn a_partition_run_passes_only_with_comfortable_coverage() {
        for on_error in [OnEnsureError::Tolerate, OnEnsureError::Fail] {
            assert_eq!(partition_outcome(Ok(2), Ok(None), on_error).unwrap(), 2);
            // A lost lock race returns 0; short coverage afterwards fails.
            assert!(matches!(
                partition_outcome(Ok(0), Ok(SHORT), on_error),
                Err(super::Error::PartitionsShort { .. })
            ));
            // Coverage that cannot be read is not success.
            assert!(partition_outcome(Ok(0), Err(db_err()), on_error).is_err());
            assert!(partition_outcome(Err(db_err()), Ok(SHORT), on_error).is_err());
        }
    }

    #[test]
    fn only_migrate_tolerates_a_failed_run_with_comfortable_coverage() {
        assert_eq!(
            partition_outcome(Err(db_err()), Ok(None), OnEnsureError::Tolerate).unwrap(),
            0
        );
        assert!(partition_outcome(Err(db_err()), Ok(None), OnEnsureError::Fail).is_err());
    }

    use super::*;

    fn dev(
        enabled: bool,
        user: Option<UserId>,
        tenant: Option<TenantId>,
        roles: &str,
    ) -> DevAuthArgs {
        DevAuthArgs {
            enabled,
            user_id: user,
            tenant_id: tenant,
            roles: roles.to_owned(),
        }
    }

    #[test]
    fn dev_auth_off_yields_no_subject() {
        assert!(dev(false, None, None, "").subject().unwrap().is_none());
    }

    #[test]
    fn dev_auth_on_without_ids_refuses_to_start() {
        let err = dev(true, Some(UserId::random()), None, "")
            .subject()
            .unwrap_err();
        assert!(matches!(err, Error::Config { .. }));
    }

    #[test]
    fn dev_auth_on_builds_subject_once_and_ignores_unknown_roles() {
        let (user, tenant) = (UserId::random(), TenantId::random());
        let subject = dev(true, Some(user), Some(tenant), "tenant-admin, no-such-role")
            .subject()
            .unwrap()
            .unwrap();
        assert_eq!(subject.user_id, user);
        assert_eq!(subject.tenant_id, Some(tenant));
        assert_eq!(subject.roles.len(), 1);
    }

    #[test]
    fn missing_database_url_is_a_parse_error() {
        // SAFETY: test-only; this test is the only one in the binary that
        // touches DATABASE_URL.
        unsafe { std::env::remove_var("DATABASE_URL") };
        assert!(Cli::try_parse_from(["flight-academy", "serve"]).is_err());
        assert!(Cli::try_parse_from(["flight-academy", "migrate"]).is_err());
        assert!(Cli::try_parse_from(["flight-academy", "emit-spec"]).is_ok());
    }

    #[test]
    fn a_missing_key_file_names_its_path() {
        let path = std::path::Path::new("/nonexistent/flight-academy-audit.key");
        let err = read_audit_key(path).expect_err("no such file");
        assert!(matches!(&err, Error::KeyFile { path: p, .. } if p == path));
        assert!(err.to_string().contains("flight-academy-audit.key"));
    }

    #[cfg(unix)]
    #[test]
    fn only_owner_only_modes_pass_quietly() {
        assert!(!accessible_by_others(0o100_600));
        assert!(!accessible_by_others(0o100_400));
        assert!(accessible_by_others(0o100_640));
        assert!(accessible_by_others(0o100_604));
        // Write-only access for group or others is flagged too: whoever
        // can write the key can replace it.
        assert!(accessible_by_others(0o100_620));
        assert!(accessible_by_others(0o100_602));
    }
}
