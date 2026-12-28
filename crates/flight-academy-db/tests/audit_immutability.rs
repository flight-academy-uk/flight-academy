//! audit_events is INSERT-only on the parent and on every partition
//! (ADR-009 §A). DML that names a partition directly must be refused as
//! firmly as DML through the parent.
#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use flight_academy_core::UserId;
use flight_academy_db::{AuditContext, Chain, Db, migrator};
use flight_academy_test_support::{empty_db, fresh_db, seed_tenant};

/// Write one real audit row and return the name of the partition holding it.
async fn row_partition(db: &Db) -> String {
    let tenant = seed_tenant(db, "guarded", "Guarded", "ato").await;
    db.write_audit_event(
        AuditContext::Subject {
            user_id: UserId::random(),
            tenant_id: Some(tenant.id),
            actor_class: "member",
        },
        Chain::Tenant(tenant.id),
        serde_json::json!({ "n": 1 }),
    )
    .await
    .unwrap();
    sqlx::query_scalar("SELECT tableoid::regclass::text FROM audit_events LIMIT 1")
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn assert_refused(db: &Db, sql: &str) {
    let err = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(db.pool())
        .await
        .expect_err(&format!("{sql} must be refused"));
    assert!(
        err.to_string().contains("INSERT-only"),
        "{sql}: unexpected error {err}"
    );
}

#[tokio::test]
async fn updates_and_deletes_are_refused_through_the_parent_and_the_partition() {
    let db = fresh_db().await;
    let partition = row_partition(&db).await;

    assert_refused(&db, "UPDATE audit_events SET payload = '{}'").await;
    assert_refused(&db, "DELETE FROM audit_events").await;
    assert_refused(&db, &format!("UPDATE {partition} SET payload = '{{}}'")).await;
    assert_refused(&db, &format!("DELETE FROM {partition}")).await;
}

#[tokio::test]
async fn truncate_is_refused_on_the_parent_and_on_a_partition() {
    let db = fresh_db().await;
    let partition = row_partition(&db).await;

    assert_refused(&db, "TRUNCATE audit_events").await;
    assert_refused(&db, &format!("TRUNCATE {partition}")).await;
}

/// Every partition must carry both guards, enabled and calling the guard
/// function: the row trigger cloned from the parent's
/// `audit_events_no_update_or_delete`, and its own TRUNCATE trigger, which
/// PostgreSQL does not clone. This fails when a partition is added without
/// its TRUNCATE guard, or when either guard is disabled or replaced by a
/// trigger of the same name that does something else, including one that
/// fires after the statement or on fewer events.
#[tokio::test]
async fn every_partition_carries_both_guards() {
    let db = fresh_db().await;
    let partitions: Vec<(String, bool, bool)> = sqlx::query_as(
        "WITH guard AS (
             SELECT oid FROM pg_trigger
              WHERE tgrelid = 'audit_events'::regclass
                AND tgname = 'audit_events_no_update_or_delete'
         )
         SELECT c.relname::text,
                EXISTS (
                    SELECT 1 FROM pg_trigger t
                     WHERE t.tgrelid = c.oid
                       AND t.tgparentid = (SELECT oid FROM guard)
                       AND t.tgenabled <> 'D'
                       AND t.tgfoid = 'audit_events_immutable'::regproc
                       -- ROW (1), BEFORE (2), DELETE (8), UPDATE (16)
                       AND t.tgtype & 27 = 27
                ),
                EXISTS (
                    SELECT 1 FROM pg_trigger t
                     WHERE t.tgrelid = c.oid
                       AND t.tgname = 'audit_events_no_truncate'
                       AND NOT t.tgisinternal
                       AND t.tgenabled <> 'D'
                       AND t.tgfoid = 'audit_events_immutable'::regproc
                       -- BEFORE (2), TRUNCATE (32)
                       AND t.tgtype & 34 = 34
                )
           FROM pg_inherits i
           JOIN pg_class c ON c.oid = i.inhrelid
          WHERE i.inhparent = 'audit_events'::regclass
          ORDER BY 1",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert!(!partitions.is_empty(), "audit_events has no partitions");
    let missing: Vec<_> = partitions
        .into_iter()
        .filter(|(_, row_guard, truncate_guard)| !(*row_guard && *truncate_guard))
        .collect();
    assert!(
        missing.is_empty(),
        "partitions missing a guard (name, update/delete, truncate): {missing:?}"
    );
}

/// Grants of UPDATE, DELETE or TRUNCATE on `audit_events` or a partition
/// to any role other than the table's owner, as `relation grantee
/// privilege`.
async fn mutation_grant_offenders(db: &Db) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT DISTINCT c.relname || ' ' ||
                CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_get_userbyid(a.grantee) END
                || ' ' || a.privilege_type
           FROM pg_class c
           LEFT JOIN pg_inherits i ON i.inhrelid = c.oid
          CROSS JOIN LATERAL aclexplode(c.relacl) a
          WHERE (c.oid = 'audit_events'::regclass OR i.inhparent = 'audit_events'::regclass)
            AND a.privilege_type IN ('UPDATE', 'DELETE', 'TRUNCATE')
            AND a.grantee <> c.relowner
          ORDER BY 1",
    )
    .fetch_all(db.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn no_role_but_the_owner_may_change_audit_rows() {
    let db = fresh_db().await;
    let offenders = mutation_grant_offenders(&db).await;
    assert!(offenders.is_empty(), "mutation grants: {offenders:?}");
}

/// Grants made before the revoke migration, including one a grantee made
/// onward with GRANT OPTION and one to PUBLIC, are removed by it.
#[tokio::test]
async fn the_revoke_migration_removes_earlier_mutation_grants() {
    let (db, guard) = empty_db().await;
    migrator()
        .run_to(20261228120000, db.pool())
        .await
        .expect("migrate up to the revoke");
    sqlx::raw_sql(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'fa_test_granter') THEN
             CREATE ROLE fa_test_granter NOLOGIN;
           END IF;
           IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'fa_test_grantee') THEN
             CREATE ROLE fa_test_grantee NOLOGIN;
           END IF;
         END $$;
         GRANT UPDATE ON audit_events TO fa_test_granter WITH GRANT OPTION;
         SET ROLE fa_test_granter;
         GRANT UPDATE ON audit_events TO fa_test_grantee;
         RESET ROLE;
         GRANT TRUNCATE ON audit_events_2027_01 TO PUBLIC;
         GRANT DELETE ON audit_events TO app_api;",
    )
    .execute(db.pool())
    .await
    .expect("grant mutation privileges");
    let before = mutation_grant_offenders(&db).await;
    assert_eq!(before.len(), 4, "{before:?}");

    db.migrate().await.expect("migrate the rest");
    drop(guard);
    let after = mutation_grant_offenders(&db).await;
    assert!(after.is_empty(), "mutation grants left: {after:?}");
}
