//! Verifies the audit_events RLS policy directly at the DB layer. Seeds
//! multi-tenant + multi-chain rows as the superuser, then counts as
//! `app_api`, the role the API runs as, via `Db::begin_tenant`, and checks that
//! per-tenant queries see only their own chain's rows and that
//! user-chain rows are invisible to tenant-scoped queries.
#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use flight_academy_core::TenantId;
use flight_academy_db::Db;
use flight_academy_test_support::{fresh_test_db, seed_tenant_audit_events};
use uuid::Uuid;

async fn count_for(db: &Db, tenant: TenantId) -> i64 {
    let mut tx = db.begin_tenant(tenant).await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
        .fetch_one(tx.conn())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    count
}

#[tokio::test]
async fn rls_isolates_tenants_and_excludes_user_chain() {
    let db = fresh_test_db().await;
    let tenant_a = TenantId::random();
    let tenant_b = TenantId::random();

    seed_tenant_audit_events(&db.admin, tenant_a, 3).await;
    seed_tenant_audit_events(&db.admin, tenant_b, 2).await;

    // User-chain seed row. RLS policy filters chain_kind = 'tenant' so
    // this should be invisible to all tenant-scoped queries below.
    sqlx::query(
        "INSERT INTO audit_events
            (actor_class, chain_kind, chain_id, seq, payload, payload_hash)
         VALUES ('system', 'user', $1, 1, '{}', '\\x00')",
    )
    .bind(Uuid::new_v4())
    .execute(db.admin.pool())
    .await
    .unwrap();

    assert_eq!(
        count_for(&db.api, tenant_a).await,
        3,
        "tenant A sees its 3 rows"
    );
    assert_eq!(
        count_for(&db.api, tenant_b).await,
        2,
        "tenant B sees its 2 rows"
    );
    assert_eq!(
        count_for(&db.api, TenantId::random()).await,
        0,
        "random tenant sees nothing"
    );
}
