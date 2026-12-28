//! `app_migrator` owns the schema and every object the migrations
//! create, apart from the audit write functions that `audit_writer` owns,
//! and is an ordinary role (ADR-002 §F).

#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use flight_academy_db::{Db, migrator};
use flight_academy_test_support::{empty_db, fresh_db, seed_tenant, seed_tenant_audit_events};

/// Relations and routines in `public` owned by anyone but
/// `app_migrator`, other than extension members (`pgcrypto`) and the
/// three audit write functions owned by `audit_writer` (checked in
/// `audit_privileges.rs`). Empty when ownership is as intended.
async fn objects_not_owned_by_app_migrator(db: &Db) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT c.oid::regclass::text || ' (' || pg_get_userbyid(c.relowner) || ')'
           FROM pg_class c
          WHERE c.relnamespace = 'public'::regnamespace
            AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f', 'i', 'I')
            AND c.relowner <> 'app_migrator'::regrole
            AND NOT EXISTS (SELECT 1 FROM pg_depend d
                             WHERE d.classid = 'pg_class'::regclass
                               AND d.objid = c.oid AND d.deptype = 'e')
         UNION ALL
         SELECT p.oid::regprocedure::text || ' (' || pg_get_userbyid(p.proowner) || ')'
           FROM pg_proc p
          WHERE p.pronamespace = 'public'::regnamespace
            AND p.proowner <> 'app_migrator'::regrole
            AND NOT (pg_get_userbyid(p.proowner) = 'audit_writer'
                     AND p.proname IN ('audit_append', 'audit_lock_tip',
                                       'audit_context_permits'))
            AND NOT EXISTS (SELECT 1 FROM pg_depend d
                             WHERE d.classid = 'pg_proc'::regclass
                               AND d.objid = p.oid AND d.deptype = 'e')
         UNION ALL
         SELECT 'schema public (' || pg_get_userbyid(n.nspowner) || ')'
           FROM pg_namespace n
          WHERE n.nspname = 'public' AND n.nspowner <> 'app_migrator'::regrole
         ORDER BY 1",
    )
    .fetch_all(db.pool())
    .await
    .expect("list owners")
}

async fn object_count(db: &Db) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM pg_class
                  WHERE relnamespace = 'public'::regnamespace
                    AND relkind IN ('r', 'p'))
              + (SELECT count(*) FROM pg_proc
                  WHERE pronamespace = 'public'::regnamespace
                    AND proowner = 'app_migrator'::regrole)",
    )
    .fetch_one(db.pool())
    .await
    .expect("count objects")
}

#[tokio::test]
async fn migrations_leave_every_object_owned_by_app_migrator() {
    let db = fresh_db().await;
    let others = objects_not_owned_by_app_migrator(&db).await;
    assert!(others.is_empty(), "objects with another owner: {others:?}");
    // Guard against the query matching nothing at all.
    assert!(object_count(&db).await > 20);
}

#[tokio::test]
async fn app_migrator_is_an_ordinary_role() {
    let db = fresh_db().await;
    let (superuser, bypass_rls, create_role, create_db): (bool, bool, bool, bool) = sqlx::query_as(
        "SELECT rolsuper, rolbypassrls, rolcreaterole, rolcreatedb
               FROM pg_roles WHERE rolname = 'app_migrator'",
    )
    .fetch_one(db.pool())
    .await
    .expect("read app_migrator");
    assert!(!superuser && !bypass_rls && !create_role && !create_db);
}

/// A database migrated before ownership moved (every object owned by the
/// connecting superuser) and holding rows is handed over on the next
/// `migrate`, with its rows intact and audit writes still working.
#[tokio::test]
async fn migrating_an_existing_database_hands_its_objects_to_app_migrator() {
    let (db, guard) = empty_db().await;
    // Every migration from before ownership moved, as the superuser.
    migrator()
        .run_to(20261123130000, db.pool())
        .await
        .expect("migrate as the superuser");
    drop(guard);

    let before = objects_not_owned_by_app_migrator(&db).await;
    assert!(
        before.iter().any(|o| o.starts_with("audit_events ")),
        "setup should leave audit_events with the superuser: {before:?}"
    );

    // Three chained rows and their head, written directly: the write
    // functions do not exist yet at this point in the history.
    let tenant = seed_tenant(&db, "existing-academy", "Existing Academy", "ato").await;
    sqlx::query(
        "INSERT INTO audit_events
             (occurred_at, actor_class, tenant_id, chain_kind, chain_id, seq,
              prev_hash, payload, payload_hash)
         SELECT now() + n * interval '1 microsecond', 'system', $1, 'tenant', $1, n,
                CASE WHEN n > 1 THEN sha256((n - 1)::text::bytea) END,
                jsonb_build_object('seed_index', n), sha256(n::text::bytea)
           FROM generate_series(1, 3) n",
    )
    .bind(tenant.id.as_uuid())
    .execute(db.pool())
    .await
    .expect("seed chained rows");
    sqlx::query(
        "INSERT INTO audit_chain_heads (chain_kind, chain_id, seq, tip_hash, last_occurred_at)
         SELECT 'tenant', $1, 3, sha256('3'::bytea), max(occurred_at) FROM audit_events",
    )
    .bind(tenant.id.as_uuid())
    .execute(db.pool())
    .await
    .expect("seed the chain head");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_events")
        .fetch_one(db.pool())
        .await
        .unwrap();

    db.migrate().await.expect("migrate hands ownership over");

    let after = objects_not_owned_by_app_migrator(&db).await;
    assert!(after.is_empty(), "objects with another owner: {after:?}");
    let rows_after: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_events")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(rows, rows_after);

    seed_tenant_audit_events(&db, tenant.id, 1).await;
    let seq: i64 = sqlx::query_scalar(
        "SELECT seq FROM audit_chain_heads WHERE chain_kind = 'tenant' AND chain_id = $1",
    )
    .bind(tenant.id)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(seq, 4, "the chain continues after the handover");

    // A second run changes nothing.
    db.migrate().await.expect("migrate again");
    assert!(objects_not_owned_by_app_migrator(&db).await.is_empty());
}

/// A database stopped part-way through the migration history, with audit
/// rows, upgrades as before: the existing migrations, including the one
/// that copies chain heads into a table with forced RLS, still run as the
/// connecting role.
#[tokio::test]
async fn a_part_migrated_database_with_audit_rows_still_upgrades() {
    let (db, guard) = empty_db().await;
    // Up to the monthly partitions, before chain heads existed.
    migrator()
        .run_to(20261122120000, db.pool())
        .await
        .expect("migrate part-way as the superuser");
    sqlx::query(
        "INSERT INTO audit_events
             (actor_class, chain_kind, payload, payload_hash)
         VALUES ('system', 'platform', '{}', '\\x00')",
    )
    .execute(db.pool())
    .await
    .expect("seed an audit row");

    db.migrate().await.expect("migrate the rest");
    drop(guard);

    let others = objects_not_owned_by_app_migrator(&db).await;
    assert!(others.is_empty(), "objects with another owner: {others:?}");
    let seq: i64 =
        sqlx::query_scalar("SELECT seq FROM audit_chain_heads WHERE chain_kind = 'platform'")
            .fetch_one(db.pool())
            .await
            .expect("the platform chain has a head");
    assert_eq!(seq, 1);
}

/// The usual production login: a separate non-superuser role granted
/// `app_migrator`. It migrates without the administrative steps.
#[tokio::test]
async fn a_login_role_granted_app_migrator_can_migrate() {
    let db = fresh_db().await;
    sqlx::raw_sql(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'fa_test_migrate_login') THEN
             CREATE ROLE fa_test_migrate_login LOGIN PASSWORD 'fa_test_migrate_login';
           END IF;
         END $$;
         GRANT app_migrator TO fa_test_migrate_login;",
    )
    .execute(db.pool())
    .await
    .expect("create the login role");

    let options = db
        .pool()
        .connect_options()
        .as_ref()
        .clone()
        .username("fa_test_migrate_login")
        .password("fa_test_migrate_login");
    let login = Db::from_pool(
        sqlx::PgPool::connect_with(options)
            .await
            .expect("connect as the login role"),
    );
    login
        .migrate()
        .await
        .expect("migrate as a member of app_migrator");

    let others = objects_not_owned_by_app_migrator(&db).await;
    assert!(others.is_empty(), "objects with another owner: {others:?}");
}

/// Objects in the same database that belong to another role, such as
/// another tool's tables, are not handed over.
#[tokio::test]
async fn objects_owned_by_other_roles_are_left_alone() {
    let (db, guard) = empty_db().await;
    sqlx::raw_sql(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'fa_test_other_tool') THEN
             CREATE ROLE fa_test_other_tool NOLOGIN;
           END IF;
         END $$;
         CREATE TABLE other_tool_metrics (id int);
         ALTER TABLE other_tool_metrics OWNER TO fa_test_other_tool;",
    )
    .execute(db.pool())
    .await
    .expect("create another tool's table");

    db.migrate().await.expect("migrate");
    drop(guard);

    let others = objects_not_owned_by_app_migrator(&db).await;
    assert_eq!(others, ["other_tool_metrics (fa_test_other_tool)"]);
}
