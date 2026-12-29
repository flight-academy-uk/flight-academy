//! The startup check on the API pool's role
//! (`runtime_role::verify_runtime_role`): `app_api` passes, and every role
//! that could bypass row-level security or the audit write functions, or
//! lacks what the API needs, is refused with the problem named.
#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use flight_academy_db::{Db, Error, runtime_role};
use flight_academy_test_support::fresh_test_db;
use uuid::Uuid;

/// The problems the check reports for `conn`'s current role, or an empty
/// list when it passes.
async fn problems(conn: &mut sqlx::PgConnection) -> Vec<&'static str> {
    match runtime_role::verify_runtime_role(conn).await {
        Ok(()) => Vec::new(),
        Err(Error::RuntimeRoleUnfit { problems, .. }) => problems,
        Err(other) => panic!("expected RuntimeRoleUnfit, got {other:?}"),
    }
}

/// Create a uuid-suffixed role set up by `setup` (run with the role's
/// name), check it, then drop it.
async fn problems_of_role(admin: &Db, setup: &[&str]) -> Vec<&'static str> {
    let role = format!("runtime_check_{}", Uuid::new_v4().simple());
    let mut conn = admin.pool().acquire().await.unwrap();
    for statement in setup {
        sqlx::query(sqlx::AssertSqlSafe(statement.replace("{role}", &role)))
            .execute(&mut *conn)
            .await
            .unwrap();
    }
    sqlx::query(sqlx::AssertSqlSafe(format!("SET ROLE {role}")))
        .execute(&mut *conn)
        .await
        .unwrap();
    let found = problems(&mut conn).await;
    sqlx::query("RESET ROLE").execute(&mut *conn).await.unwrap();
    for statement in [format!("DROP OWNED BY {role}"), format!("DROP ROLE {role}")] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&mut *conn)
            .await
            .unwrap();
    }
    found
}

#[tokio::test]
async fn app_api_passes() {
    let db = fresh_test_db().await;
    let mut conn = db.api.pool().acquire().await.unwrap();
    assert_eq!(problems(&mut conn).await, Vec::<&str>::new());
}

#[tokio::test]
async fn a_superuser_is_refused() {
    let db = fresh_test_db().await;
    let mut conn = db.admin.pool().acquire().await.unwrap();
    let found = problems(&mut conn).await;
    assert!(found.contains(&"is a superuser"), "{found:?}");
    assert!(found.contains(&"bypasses row-level security"), "{found:?}");
}

#[tokio::test]
async fn a_role_that_bypasses_rls_is_refused() {
    let db = fresh_test_db().await;
    let found = problems_of_role(
        &db.admin,
        &[
            "CREATE ROLE {role} NOLOGIN BYPASSRLS",
            "GRANT app_api TO {role}",
        ],
    )
    .await;
    assert_eq!(found, vec!["bypasses row-level security"]);
}

#[tokio::test]
async fn a_role_that_can_insert_audit_rows_is_refused() {
    let db = fresh_test_db().await;
    let found = problems_of_role(
        &db.admin,
        &[
            "CREATE ROLE {role} NOLOGIN",
            "GRANT app_api TO {role}",
            "GRANT INSERT ON audit_events TO {role}",
        ],
    )
    .await;
    assert_eq!(
        found,
        vec!["can write audit_events or access audit_chain_heads directly"]
    );
}

#[tokio::test]
async fn a_role_that_can_insert_into_a_partition_is_refused() {
    let db = fresh_test_db().await;
    let partition: String = sqlx::query_scalar(
        "SELECT i.inhrelid::regclass::text FROM pg_inherits i
          WHERE i.inhparent = 'audit_events'::regclass
          ORDER BY 1 LIMIT 1",
    )
    .fetch_one(db.admin.pool())
    .await
    .unwrap();
    let grant = format!("GRANT INSERT ON {partition} TO {{role}}");
    let found = problems_of_role(
        &db.admin,
        &[
            "CREATE ROLE {role} NOLOGIN",
            "GRANT app_api TO {role}",
            grant.as_str(),
        ],
    )
    .await;
    assert_eq!(
        found,
        vec!["can write audit_events or access audit_chain_heads directly"]
    );
}

#[tokio::test]
async fn a_role_with_a_column_grant_on_audit_events_is_refused() {
    let db = fresh_test_db().await;
    let found = problems_of_role(
        &db.admin,
        &[
            "CREATE ROLE {role} NOLOGIN",
            "GRANT app_api TO {role}",
            "GRANT INSERT (payload) ON audit_events TO {role}",
        ],
    )
    .await;
    assert_eq!(
        found,
        vec!["can write audit_events or access audit_chain_heads directly"]
    );
}

#[tokio::test]
async fn a_role_with_access_to_chain_heads_is_refused() {
    let db = fresh_test_db().await;
    let found = problems_of_role(
        &db.admin,
        &[
            "CREATE ROLE {role} NOLOGIN",
            "GRANT app_api TO {role}",
            "GRANT SELECT ON audit_chain_heads TO {role}",
        ],
    )
    .await;
    assert_eq!(
        found,
        vec!["can write audit_events or access audit_chain_heads directly"]
    );
}

#[tokio::test]
async fn a_member_of_audit_writer_is_refused() {
    let db = fresh_test_db().await;
    let found = problems_of_role(
        &db.admin,
        &[
            "CREATE ROLE {role} NOLOGIN",
            "GRANT app_api TO {role}",
            "GRANT audit_writer TO {role}",
        ],
    )
    .await;
    assert!(
        found.contains(&"is a member of audit_writer or app_migrator"),
        "{found:?}"
    );
}

#[tokio::test]
async fn a_member_of_the_schema_owner_is_refused() {
    let db = fresh_test_db().await;
    let found = problems_of_role(
        &db.admin,
        &[
            "CREATE ROLE {role} NOLOGIN",
            "GRANT app_api TO {role}",
            "GRANT app_migrator TO {role}",
        ],
    )
    .await;
    assert!(
        found.contains(&"is a member of audit_writer or app_migrator"),
        "{found:?}"
    );
}

#[tokio::test]
async fn a_role_without_grants_is_refused_for_each_missing_privilege() {
    let db = fresh_test_db().await;
    let found = problems_of_role(&db.admin, &["CREATE ROLE {role} NOLOGIN"]).await;
    assert_eq!(
        found,
        vec![
            "cannot execute audit_lock_tip and audit_append",
            "cannot read audit_events",
            "cannot read and update tenants",
        ]
    );
}

#[tokio::test]
async fn app_api_is_refused_when_tenants_rls_is_off() {
    let db = fresh_test_db().await;
    sqlx::query("ALTER TABLE tenants DISABLE ROW LEVEL SECURITY")
        .execute(db.admin.pool())
        .await
        .unwrap();
    let mut conn = db.api.pool().acquire().await.unwrap();
    assert_eq!(
        problems(&mut conn).await,
        vec!["tenants is not protected by row-level security"]
    );
}
