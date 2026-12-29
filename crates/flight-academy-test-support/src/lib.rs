//! Test fixtures shared across `apps/api`, `flight-academy-auth`, and
//! `flight-academy-db` integration tests. Consumed only as a
//! `dev-dependency`; never on the runtime dependency graph.
//!
//! Strategy:
//! - **One Postgres container per test binary**, lazily started via a
//!   tokio `OnceCell` on first call. The container lives in a `static`, and
//!   Rust does not drop statics at exit, so nothing stops it when the
//!   binary ends. Instead each container is labelled with the owning
//!   process and boot, and every binary removes containers whose owner has
//!   gone before starting its own (see `remove_orphaned_containers`). Its
//!   data directory is a tmpfs, so no volume outlives it on disk.
//! - Ownership is judged through this host's `/proc`. Test runs that share
//!   one container engine from different PID namespaces (toolbox,
//!   distrobox, a containerised CI runner) cannot see each other's
//!   processes, so each would remove the other's containers. Run them
//!   against separate engines.
//! - **Fresh database per test**, created inside the shared container with
//!   a UUID-suffixed name. Migrations applied automatically.
//! - **Two connections to each database** when a test needs them
//!   ([`fresh_test_db`]): one as `app_api`, the role the API runs as, for
//!   the code under test, and one as the superuser for seeding and
//!   assertions.
//! - The pattern sidesteps `sqlx::test`'s implicit transaction-rollback,
//!   which would wrap the transactions under test (and their
//!   transaction-local settings) in one the test cannot see.
#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use std::collections::{BTreeSet, HashMap};

use flight_academy_auth::{ActorClass, Role, Subject};
use flight_academy_core::{TenantId, UserId};
use flight_academy_db::{AuditContext, Chain, Db, Tenant};
use sqlx::PgPool;
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{
        ContainerAsync, ImageExt,
        bollard::{
            Docker,
            query_parameters::{ListContainersOptionsBuilder, RemoveContainerOptionsBuilder},
        },
        core::Mount,
        runners::AsyncRunner,
    },
};
use tokio::sync::{Mutex, OnceCell};
use uuid::Uuid;

static CONTAINER: OnceCell<ContainerAsync<Postgres>> = OnceCell::const_new();

/// Serialises the CREATE DATABASE + migration phase of [`fresh_db`].
/// Without this, parallel tests race on the role-creation step of the
/// init migration (roles are cluster-global; the DO-block IF NOT EXISTS
/// check is not atomic with CREATE ROLE). Tests still run their bodies
/// in parallel once `fresh_db` returns.
static MIGRATE_LOCK: Mutex<()> = Mutex::const_new(());

/// Label carrying the PID of the test process that owns a container.
const OWNER_PID_LABEL: &str = "flight-academy.test-support.owner-pid";
/// Label carrying the kernel boot ID at the time the container started.
/// PIDs restart at boot, so a container from an earlier boot is orphaned
/// whatever its PID label says.
const OWNER_BOOT_LABEL: &str = "flight-academy.test-support.owner-boot";

/// The kernel's boot ID; `None` where `/proc` does not provide one, in
/// which case ownership cannot be checked and nothing is removed.
fn boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|id| id.trim().to_owned())
}

/// Whether a container's owner labels name a process still running on
/// this boot. A container without well-formed labels counts as owned, so
/// it is left alone.
fn owner_is_running(labels: &HashMap<String, String>, boot: &str) -> bool {
    let Some(pid) = labels
        .get(OWNER_PID_LABEL)
        .and_then(|p| p.parse::<u32>().ok())
    else {
        return true;
    };
    match labels.get(OWNER_BOOT_LABEL) {
        Some(container_boot) if container_boot == boot => {
            std::path::Path::new("/proc").join(pid.to_string()).exists()
        }
        Some(_) => false,
        None => true,
    }
}

/// Remove test containers left by test processes that have exited.
///
/// The container in [`CONTAINER`] is never dropped, so it outlives its
/// binary however that binary ends: normal exit, panic, or signal. Each
/// binary therefore removes, before starting its own, every container
/// carrying [`OWNER_PID_LABEL`] whose owner is no longer running. Only
/// containers this helper labelled are considered, and a container whose
/// owner is still running (another test binary in parallel) is kept. Any
/// failure here is ignored: cleanup must never fail a test run.
async fn remove_orphaned_containers() {
    let Some(boot) = boot_id() else { return };
    let Ok(docker) = Docker::connect_with_defaults() else {
        return;
    };
    let filters = HashMap::from([("label", vec![OWNER_PID_LABEL])]);
    let options = ListContainersOptionsBuilder::new()
        .all(true)
        .filters(&filters)
        .build();
    let Ok(containers) = docker.list_containers(Some(options)).await else {
        return;
    };
    for container in containers {
        let labels = container.labels.unwrap_or_default();
        if owner_is_running(&labels, &boot) {
            continue;
        }
        if let Some(id) = container.id {
            let remove = RemoveContainerOptionsBuilder::new()
                .force(true)
                .v(true)
                .build();
            let _ = docker.remove_container(&id, Some(remove)).await;
        }
    }
}

async fn container() -> &'static ContainerAsync<Postgres> {
    CONTAINER
        .get_or_init(|| async {
            remove_orphaned_containers().await;
            let mut request = Postgres::default()
                // PG 18 matches docker-compose.dev.yml and is what
                // production CNPG can target (ADR-002 §G).
                .with_tag("18")
                // The image declares /var/lib/postgresql a volume; a tmpfs
                // there keeps the cluster in memory and stops an anonymous
                // volume being left on disk for every test binary.
                .with_mount(Mount::tmpfs_mount("/var/lib/postgresql"))
                .with_label(OWNER_PID_LABEL, std::process::id().to_string());
            if let Some(boot) = boot_id() {
                request = request.with_label(OWNER_BOOT_LABEL, boot);
            }
            request
                .start()
                .await
                .expect("failed to start test Postgres container")
        })
        .await
}

async fn admin_dsn() -> String {
    let c = container().await;
    let port = c.get_host_port_ipv4(5432).await.unwrap();
    // `testcontainers-modules` Postgres module defaults: user=postgres,
    // password=postgres, db=postgres.
    format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres")
}

/// Create a fresh database inside the shared container, apply all
/// migrations, and return a `Db` handle. Each call yields an isolated
/// database — tests do not see each other's rows.
///
/// The CREATE DATABASE + migration phase holds `MIGRATE_LOCK` to
/// serialise across parallel tests. This is needed because roles
/// (`app_migrator`, `app_api`) are cluster-global in PostgreSQL, and the
/// init migration's `IF NOT EXISTS` check is not atomic with the
/// subsequent `CREATE ROLE` — parallel migrations race, one wins, the
/// rest fail with a duplicate-key violation. Tests run their bodies in
/// parallel once `fresh_db` returns.
pub async fn fresh_db() -> Db {
    let (db, _guard) = empty_db().await;
    db.migrate().await.expect("run migrations");
    db
}

/// A new, empty database (no migrations applied) on the shared
/// container, connected as the superuser, with `MIGRATE_LOCK` held.
/// Hold the guard while migrating; drop it once migrations are done.
/// For tests that need a database in a state other than fully migrated.
pub async fn empty_db() -> (Db, tokio::sync::MutexGuard<'static, ()>) {
    let (db, guard, _) = create_database().await;
    (db, guard)
}

/// A migrated test database, connected twice.
pub struct TestDb {
    /// Connected as `app_api`, the role the API runs as: row-level
    /// security applies, and audit rows go only through the audit
    /// functions. Hand this one to the code under test.
    pub api: Db,
    /// Connected as the superuser, for seeding and for assertions that
    /// must see every row.
    pub admin: Db,
}

/// Like [`fresh_db`], but also connects as `app_api`. The role is
/// cluster-wide; it is given a login and a password here, under
/// `MIGRATE_LOCK`, once its migration has created it.
pub async fn fresh_test_db() -> TestDb {
    let (admin, guard, db_name) = create_database().await;
    admin.migrate().await.expect("run migrations");
    sqlx::query("ALTER ROLE app_api LOGIN PASSWORD 'app_api'")
        .execute(admin.pool())
        .await
        .expect("let app_api log in");
    drop(guard);
    let port = container().await.get_host_port_ipv4(5432).await.unwrap();
    let api = PgPool::connect(&format!(
        "postgres://app_api:app_api@127.0.0.1:{port}/{db_name}"
    ))
    .await
    .expect("connect as app_api");
    TestDb {
        api: Db::from_pool(api),
        admin,
    }
}

/// Create a database with a uuid-derived name, connected as the
/// superuser, with `MIGRATE_LOCK` held.
async fn create_database() -> (Db, tokio::sync::MutexGuard<'static, ()>, String) {
    let guard = MIGRATE_LOCK.lock().await;
    let admin = admin_dsn().await;
    let admin_pool = PgPool::connect(&admin).await.expect("connect to admin DB");

    let db_name = format!("test_{}", Uuid::new_v4().simple());
    // CREATE DATABASE cannot be parameterised; identifier is uuid-derived
    // (`test_<hex>` — no quotes, no whitespace), so the only character
    // class that could break out of the quoted identifier doesn't appear.
    // `AssertSqlSafe` is sqlx 0.9's explicit opt-in for dynamic DDL
    // (`sqlx::query` and `raw_sql` require a static SQL string by default
    // to deter accidental injections).
    let create = format!(r#"CREATE DATABASE "{db_name}""#);
    sqlx::raw_sql(sqlx::AssertSqlSafe(create))
        .execute(&admin_pool)
        .await
        .expect("create test DB");

    let test_dsn = {
        let c = container().await;
        let port = c.get_host_port_ipv4(5432).await.unwrap();
        format!("postgres://postgres:postgres@127.0.0.1:{port}/{db_name}")
    };
    let pool = PgPool::connect(&test_dsn)
        .await
        .expect("connect to test DB");
    (Db::from_pool(pool), guard, db_name)
}

/// Seed a tenant row and return the resulting Tenant. Uses the connecting
/// (superuser) session, so tenant_type is whatever the caller supplied —
/// the CHECK constraint will reject invalid values, surfacing as a panic
/// here which is intentional for tests.
pub async fn seed_tenant(db: &Db, slug: &str, name: &str, tenant_type: &str) -> Tenant {
    let id = TenantId::random();
    sqlx::query(
        "INSERT INTO tenants (id, slug, name, tenant_type)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(id)
    .bind(slug)
    .bind(name)
    .bind(tenant_type)
    .execute(db.pool())
    .await
    .expect("seed tenant");

    db.visible_tenant_by_slug(slug, Some(id))
        .await
        .expect("read seeded tenant")
        .expect("seeded tenant is visible to itself")
}

/// Build a Member-class `Subject` for tests. The richer slots
/// (attributes, elevation) stay at their stub defaults — those slots
/// are not yet read by any policy and exercising them belongs in the
/// PRs that populate them.
pub fn member_subject(tenant_id: TenantId) -> Subject {
    Subject {
        user_id: UserId::random(),
        actor_class: ActorClass::Member,
        tenant_id: Some(tenant_id),
        roles: BTreeSet::new(),
    }
}

/// Build a Member-class `Subject` carrying the `TenantAdmin` role. The
/// caller passes the tenant id the subject is a member-admin of; the
/// role only unlocks administration of *that* tenant via the
/// `TenantAdministration` policy.
pub fn tenant_admin_subject(tenant_id: TenantId) -> Subject {
    let mut roles = BTreeSet::new();
    roles.insert(Role::TenantAdmin);
    Subject {
        user_id: UserId::random(),
        actor_class: ActorClass::Member,
        tenant_id: Some(tenant_id),
        roles,
    }
}

/// Seed N tenant-chain audit events with synthetic payloads, appended
/// through the real chain writer so the rows link, carry `seq`, and keep
/// the chain head in step. The point is to give later tenant-scoped reads
/// something to filter against.
pub async fn seed_tenant_audit_events(db: &Db, tenant_id: TenantId, count: usize) {
    for i in 0..count {
        db.write_audit_event(
            AuditContext::System,
            Chain::Tenant(tenant_id),
            serde_json::json!({ "seed_index": i }),
        )
        .await
        .expect("seed audit event");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    const BOOT: &str = "this-boot";

    #[test]
    fn a_running_owner_on_this_boot_keeps_its_container() {
        let own = std::process::id().to_string();
        let l = labels(&[(OWNER_PID_LABEL, &own), (OWNER_BOOT_LABEL, BOOT)]);
        assert!(owner_is_running(&l, BOOT));
    }

    #[test]
    fn an_exited_owner_on_this_boot_does_not() {
        // PIDs never reach u32::MAX on Linux (pid_max is at most 2^22).
        let gone = u32::MAX.to_string();
        let l = labels(&[(OWNER_PID_LABEL, &gone), (OWNER_BOOT_LABEL, BOOT)]);
        assert!(!owner_is_running(&l, BOOT));
    }

    #[test]
    fn an_owner_from_an_earlier_boot_does_not_whatever_its_pid() {
        let own = std::process::id().to_string();
        let l = labels(&[(OWNER_PID_LABEL, &own), (OWNER_BOOT_LABEL, "earlier-boot")]);
        assert!(!owner_is_running(&l, BOOT));
    }

    /// The leak this module guards against is an anonymous volume per
    /// test binary, so check the running container itself: no mount of
    /// type `volume`, and labelled with this process as its owner. A new
    /// image tag that moved the data directory would leave the tmpfs in
    /// place but bring a volume back, which this catches.
    #[tokio::test]
    async fn the_shared_container_has_no_volume_and_names_its_owner() {
        let id = container().await.id().to_owned();
        let docker = Docker::connect_with_defaults().expect("container engine");
        let inspect = docker
            .inspect_container(&id, None)
            .await
            .expect("inspect test container");
        let volumes: Vec<_> = inspect
            .mounts
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.typ.as_deref() == Some("volume"))
            .collect();
        assert!(volumes.is_empty(), "volume mounts: {volumes:?}");
        let labels = inspect.config.and_then(|c| c.labels).unwrap_or_default();
        assert_eq!(
            labels.get(OWNER_PID_LABEL).map(String::as_str),
            Some(std::process::id().to_string().as_str())
        );
    }

    #[test]
    fn labels_that_cannot_be_checked_keep_the_container() {
        let gone = u32::MAX.to_string();
        for l in [
            labels(&[]),
            labels(&[(OWNER_PID_LABEL, "not-a-pid"), (OWNER_BOOT_LABEL, BOOT)]),
            labels(&[(OWNER_PID_LABEL, "../1"), (OWNER_BOOT_LABEL, BOOT)]),
            labels(&[(OWNER_PID_LABEL, &gone)]),
        ] {
            assert!(owner_is_running(&l, BOOT), "{l:?}");
        }
    }
}
