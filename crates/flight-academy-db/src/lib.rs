//! flight-academy-db — sqlx access + embedded migrations per ADR-005 §C /
//! ADR-003 §A. RLS-aware repositories land alongside the first domain
//! slice; this crate is the connection-and-migration foundation.
//!
//! Migrations live under `./migrations/`. `sqlx::migrate!` embeds them at
//! compile time so the binary needs no external `sqlx-cli` at runtime
//! (ADR-003 §C — the same binary serves the hosted K8s Job and the
//! self-host install script per ADR-002 §F / §I).

pub mod audit;
mod dek_wrappings;
mod error;
mod partitions;
pub mod runtime_role;
pub use partitions::{
    AUDIT_PARTITION_MONTHS_AHEAD, PARTITION_READY_HEADROOM, PARTITION_WARNING_HEADROOM,
    PartitionCoverage,
};
mod tenants;

pub use audit::{AuditContext, AuditEvent, Chain};
pub use dek_wrappings::SqlxKeyProvider;
pub use error::{Error, Result};
pub use tenants::Tenant;

// `test-util` exposes `Db::pool()` to tests. Production code must never use
// the raw pool, so an optimised build with the feature on does not compile.
// CI enables it only for debug builds (clippy and tests use --all-features).
#[cfg(all(feature = "test-util", not(debug_assertions)))]
compile_error!("the `test-util` feature exposes Db::pool(); never enable it in a release build");

use std::str::FromStr;
use std::time::Duration;

use flight_academy_core::TenantId;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

pub(crate) type Tx = Transaction<'static, Postgres>;

/// Oldest supported PostgreSQL server, in `server_version_num` form. The
/// tenant update uses `RETURNING old.*`, which PostgreSQL 18 introduced.
const MIN_SERVER_VERSION_NUM: i32 = 180_000;

/// Embedded migrator. Returned as a value so `flight-academy-test-support`
/// can drive migrations against a fresh per-test database without needing
/// to invoke `sqlx::migrate!` from outside this crate (the macro is
/// path-relative to where it is invoked).
pub fn migrator() -> sqlx::migrate::Migrator {
    sqlx::migrate!("./migrations")
}

/// The newest migration written before `app_migrator` owned the schema.
/// Migrations up to and including this one are applied by the connecting
/// administrative role, as they always were, so a database stopped at
/// any earlier point upgrades exactly as before; every later migration
/// runs as `app_migrator`. A backfill in a later migration therefore runs
/// subject to row-level security on any table with `FORCE ROW LEVEL
/// SECURITY`.
const LAST_ADMIN_MIGRATION: i64 = 20261123130000;

/// Hands the application's objects to `app_migrator`; runs on an
/// administrative connection once the migrations up to
/// [`LAST_ADMIN_MIGRATION`] are applied. Safe to repeat. Makes
/// `app_migrator` the owner of schema `public` and of every relation and
/// routine in it owned by the connecting role, other than extension
/// members, so objects in the same database that belong to other roles
/// are left alone. Indexes and sequences owned by a column follow their
/// table. Each change is reported as a `NOTICE`.
async fn hand_over_to_app_migrator(conn: &mut sqlx::PgConnection) -> Result<()> {
    sqlx::query!(
        r#"DO $hand_over$
DECLARE
    obj record;
BEGIN
    IF (SELECT nspowner FROM pg_namespace WHERE nspname = 'public')
           <> 'app_migrator'::regrole THEN
        ALTER SCHEMA public OWNER TO app_migrator;
        RAISE NOTICE 'schema public now owned by app_migrator';
    END IF;

    FOR obj IN
        SELECT c.oid::regclass AS name
          FROM pg_class c
         WHERE c.relnamespace = 'public'::regnamespace
           AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f')
           AND c.relowner = (SELECT oid FROM pg_roles WHERE rolname = current_user)
           AND NOT EXISTS (
               SELECT 1 FROM pg_depend d
                WHERE d.classid = 'pg_class'::regclass
                  AND d.objid = c.oid
                  AND (d.deptype = 'e'
                       OR (c.relkind = 'S' AND d.deptype IN ('a', 'i'))))
    LOOP
        EXECUTE format('ALTER TABLE %s OWNER TO app_migrator', obj.name);
        RAISE NOTICE '% now owned by app_migrator', obj.name;
    END LOOP;

    FOR obj IN
        SELECT p.oid::regprocedure AS name
          FROM pg_proc p
         WHERE p.pronamespace = 'public'::regnamespace
           AND p.proowner = (SELECT oid FROM pg_roles WHERE rolname = current_user)
           AND NOT EXISTS (
               SELECT 1 FROM pg_depend d
                WHERE d.classid = 'pg_proc'::regclass
                  AND d.objid = p.oid
                  AND d.deptype = 'e')
    LOOP
        EXECUTE format('ALTER ROUTINE %s OWNER TO app_migrator', obj.name);
        RAISE NOTICE '% now owned by app_migrator', obj.name;
    END LOOP;
END
$hand_over$;"#
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Creates `audit_writer`, the role that owns the audit write functions,
/// and lets `app_migrator` hand those functions to it; runs on an
/// administrative connection, because creating roles needs rights
/// `app_migrator` does not have. Safe to repeat. The role cannot log in,
/// is not a superuser and does not bypass row-level security; an existing
/// role with any of those attributes has them removed. A change is
/// reported as a `NOTICE`.
async fn ensure_audit_writer_role(conn: &mut sqlx::PgConnection) -> Result<()> {
    sqlx::query!(
        r#"DO $audit_writer$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'audit_writer') THEN
        CREATE ROLE audit_writer NOLOGIN NOSUPERUSER NOBYPASSRLS;
        RAISE NOTICE 'role audit_writer created';
    ELSIF EXISTS (SELECT 1 FROM pg_roles
                   WHERE rolname = 'audit_writer'
                     AND (rolcanlogin OR rolsuper OR rolbypassrls)) THEN
        ALTER ROLE audit_writer NOLOGIN NOSUPERUSER NOBYPASSRLS;
        RAISE NOTICE 'role audit_writer reset to NOLOGIN NOSUPERUSER NOBYPASSRLS';
    END IF;
    IF NOT pg_has_role('app_migrator', 'audit_writer', 'MEMBER') THEN
        GRANT audit_writer TO app_migrator;
        RAISE NOTICE 'app_migrator granted audit_writer';
    END IF;
END
$audit_writer$;"#
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Connection pool handle. Constructed via [`Db::connect`], drives
/// migrations via [`Db::migrate`], and runs every query the application
/// issues as one of its methods. The raw pool is reachable only by tests,
/// through `Db::pool` under the `test-util` feature.
#[derive(Clone, Debug)]
pub struct Db {
    pool: PgPool,
}

/// Connection-pool limits, set explicitly instead of relying on sqlx's
/// defaults. `statement_timeout` is applied to every connection as a
/// PostgreSQL session setting; `None` leaves the server default (no limit).
#[derive(Clone, Debug)]
pub struct PoolSettings {
    pub max_connections: u32,
    pub acquire_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_lifetime: Duration,
    pub statement_timeout: Option<Duration>,
}

impl Db {
    pub async fn connect(database_url: &str, settings: &PoolSettings) -> Result<Self> {
        let mut connect = PgConnectOptions::from_str(database_url)?;
        if let Some(timeout) = settings.statement_timeout {
            connect =
                connect.options([("statement_timeout", format!("{}ms", timeout.as_millis()))]);
        }
        let pool = PgPoolOptions::new()
            .max_connections(settings.max_connections)
            .acquire_timeout(settings.acquire_timeout)
            .idle_timeout(settings.idle_timeout)
            .max_lifetime(settings.max_lifetime)
            .connect_with(connect)
            .await?;
        Ok(Self { pool })
    }

    /// Wrap an externally-constructed pool. The test-support crate uses
    /// this to hand `Db` a pool pointing at a fresh per-test database
    /// inside a shared testcontainer.
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The underlying pool, for tests that seed data or inspect the
    /// catalogue directly. Not part of the production API: every query the
    /// application runs is a method on `Db`.
    #[cfg(feature = "test-util")]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Begin a transaction for a write that appends to an audit chain.
    ///
    /// The isolation level is stated explicitly as READ COMMITTED rather
    /// than left to the server's `default_transaction_isolation`: the audit
    /// writer serialises appends by locking the chain's head row, and under
    /// REPEATABLE READ or SERIALIZABLE a writer that waited on that lock
    /// would fail with a serialization error once the holder commits,
    /// instead of carrying on from the new tip. A wait on the lock counts
    /// towards the pool's `statement_timeout`.
    ///
    /// `ctx` is set on the transaction (see [`audit::set_audit_context`]),
    /// and every audit row it appends is checked against it.
    pub(crate) async fn begin_audited(&self, ctx: audit::AuditContext) -> Result<Tx> {
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        audit::set_audit_context(&mut tx, ctx).await?;
        Ok(tx)
    }

    /// Apply all pending migrations from the embedded set
    /// (`crates/flight-academy-db/migrations/`) so that `app_migrator`
    /// owns every object they create (ADR-002 §F). Idempotent: the
    /// `_sqlx_migrations` table records what has been applied; this is a
    /// no-op when the database is already at the latest version.
    ///
    /// The connecting role is either `app_migrator`, or a login role that
    /// is a member of it and not a superuser, or an administrative role
    /// that can `SET ROLE app_migrator` (a superuser in CI, docker-compose
    /// and the tests). An administrative connection first applies the
    /// migrations up to `LAST_ADMIN_MIGRATION` as itself, hands what it
    /// owns to `app_migrator`, and creates the `audit_writer` role that
    /// owns the audit write functions; then every connection switches to
    /// `app_migrator` for the rest. A new database is therefore first
    /// migrated through an administrative connection.
    ///
    /// The connection is detached from the pool so the role switch can
    /// never reach a later query.
    pub async fn migrate(&self) -> Result<()> {
        let mut conn = self.pool.acquire().await?.detach();
        let acts_as_migrator = sqlx::query_scalar!(
            r#"SELECT CASE
                 WHEN NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'app_migrator')
                   THEN false
                 ELSE current_user = 'app_migrator'
                   OR (NOT (SELECT rolsuper FROM pg_roles WHERE rolname = current_user)
                       AND pg_has_role(current_user, 'app_migrator', 'MEMBER'))
               END AS "acts_as_migrator!""#
        )
        .fetch_one(&mut conn)
        .await?;
        if !acts_as_migrator {
            migrator().run_to(LAST_ADMIN_MIGRATION, &mut conn).await?;
            hand_over_to_app_migrator(&mut conn).await?;
            ensure_audit_writer_role(&mut conn).await?;
        }
        sqlx::query!("SET ROLE app_migrator")
            .execute(&mut conn)
            .await?;
        migrator().run(&mut conn).await?;
        Ok(())
    }

    /// Refuse to serve on a pool whose role could bypass row-level
    /// security or the audit write functions. Acquires a connection and
    /// runs [`runtime_role::verify_runtime_role`] on it; called once on
    /// the `serve` startup path, before binding the listener.
    pub async fn verify_runtime_role(&self) -> Result<()> {
        let mut conn = self.pool.acquire().await?;
        runtime_role::verify_runtime_role(&mut conn).await
    }

    /// Refuse a PostgreSQL server older than the oldest supported version,
    /// so that an unsupported server stops the process at startup rather
    /// than failing the first query that uses newer SQL.
    pub async fn verify_server_version(&self) -> Result<()> {
        let found = sqlx::query_scalar!(
            r#"SELECT current_setting('server_version_num')::int AS "version!""#
        )
        .fetch_one(&self.pool)
        .await?;
        check_server_version(found)
    }

    /// Begin a transaction with the active tenant context set.
    ///
    /// `app.current_tenant` is set with a transaction-local `set_config`,
    /// so it resets at commit or rollback and cannot leak to the next user
    /// of the pooled connection. Row-level security applies because the
    /// pool's role is `app_api` (see [`Db::verify_runtime_role`]); the
    /// setting is what the `audit_events_context_read`, `tenants_context_read`
    /// and `tenants_context_update` policies read.
    pub async fn begin_tenant(&self, tenant_id: TenantId) -> Result<TenantTx> {
        Ok(TenantTx {
            tx: self.begin_tenant_context(Some(tenant_id)).await?,
        })
    }

    /// Begin a transaction with `app.current_tenant` set to `tenant`, or
    /// left empty for `None`, which the policies match against nothing.
    /// The one place that writes the setting for tenant-scoped reads.
    pub(crate) async fn begin_tenant_context(&self, tenant: Option<TenantId>) -> Result<Tx> {
        let mut tx = self.pool.begin().await?;
        sqlx::query!(
            "SELECT set_config('app.current_tenant', $1, true) AS tenant",
            tenant
                .map(|id| id.as_uuid().to_string())
                .unwrap_or_default()
        )
        .fetch_one(&mut *tx)
        .await?;
        Ok(tx)
    }
}

/// Transaction handle scoped to a single tenant. Obtained via
/// [`Db::begin_tenant`]; queries on [`TenantTx::conn`] see only the
/// rows RLS permits for that tenant.
pub struct TenantTx {
    tx: Transaction<'static, Postgres>,
}

impl TenantTx {
    pub fn conn(&mut self) -> &mut PgConnection {
        &mut self.tx
    }

    pub async fn commit(self) -> Result<()> {
        self.tx.commit().await?;
        Ok(())
    }

    pub async fn rollback(self) -> Result<()> {
        self.tx.rollback().await?;
        Ok(())
    }
}

fn check_server_version(found: i32) -> Result<()> {
    if found < MIN_SERVER_VERSION_NUM {
        return Err(Error::ServerVersionUnsupported {
            found,
            minimum: MIN_SERVER_VERSION_NUM,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_version_floor_is_postgresql_18() {
        assert!(check_server_version(180_000).is_ok());
        assert!(check_server_version(180_006).is_ok());
        assert!(check_server_version(190_000).is_ok());
        assert!(matches!(
            check_server_version(170_005),
            Err(Error::ServerVersionUnsupported {
                found: 170_005,
                minimum: 180_000
            })
        ));
    }
}
