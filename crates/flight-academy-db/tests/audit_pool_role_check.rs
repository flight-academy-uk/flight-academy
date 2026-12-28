//! Verifies the audit pool-role pre-flight (`audit::verify_pool_role`)
//! distinguishes the happy path from a pool whose session role cannot
//! drive the audit writer and the tenant mutations beside it: one subject
//! to RLS, or without EXECUTE on the audit write functions.
#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use flight_academy_db::{Error, audit};
use flight_academy_test_support::fresh_db;

#[tokio::test]
async fn happy_path_default_pool_role_passes() {
    let db = fresh_db().await;
    let mut conn = db.pool().acquire().await.unwrap();
    audit::verify_pool_role(&mut conn)
        .await
        .expect("test container's superuser pool bypasses RLS");
}

#[tokio::test]
async fn rls_subjected_role_is_flagged_as_unfit() {
    let db = fresh_db().await;
    let mut conn = db.pool().acquire().await.unwrap();

    // Drop to `app_api` on this connection. The role exists from the
    // init migration (NOLOGIN, no BYPASSRLS): it may execute the audit
    // write functions and read audit_events, but does not bypass RLS.
    sqlx::query("SET ROLE app_api")
        .execute(&mut *conn)
        .await
        .unwrap();

    let err = audit::verify_pool_role(&mut conn)
        .await
        .expect_err("app_api lacks BYPASSRLS so the check must fail");

    match err {
        Error::AuditPoolRoleUnfit {
            role,
            can_append,
            can_select,
            bypasses_rls,
        } => {
            assert_eq!(role, "app_api");
            assert!(can_append, "app_api may execute the audit write functions");
            assert!(can_select, "init migration grants SELECT to app_api");
            assert!(!bypasses_rls, "app_api must not bypass RLS");
        }
        other => panic!("expected AuditPoolRoleUnfit, got {other:?}"),
    }
}

#[tokio::test]
async fn a_role_without_the_write_functions_is_flagged_as_unfit() {
    let db = fresh_db().await;
    let mut conn = db.pool().acquire().await.unwrap();
    // A role with no grants at all. (app_migrator would not do: it is a
    // member of audit_writer, which owns the functions.)
    sqlx::query(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'pool_role_without_grants') THEN
             CREATE ROLE pool_role_without_grants NOLOGIN;
           END IF;
         END $$",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query("SET ROLE pool_role_without_grants")
        .execute(&mut *conn)
        .await
        .unwrap();

    let err = audit::verify_pool_role(&mut conn)
        .await
        .expect_err("the role can neither execute the functions nor bypass RLS");
    match err {
        Error::AuditPoolRoleUnfit { can_append, .. } => assert!(!can_append),
        other => panic!("expected AuditPoolRoleUnfit, got {other:?}"),
    }
}
