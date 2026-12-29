//! Row-level security on `tenants`: as `app_api`, a transaction sees and
//! updates only the tenant row of its tenant context, whatever its query
//! asks for, and nothing without one.
#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use flight_academy_core::{TenantId, UserId};
use flight_academy_db::{AuditContext, Db};
use flight_academy_test_support::{TestDb, fresh_test_db, seed_tenant};

fn member_of(tenant: TenantId) -> AuditContext {
    AuditContext::Subject {
        user_id: UserId::random(),
        tenant_id: Some(tenant),
        actor_class: "member",
    }
}

/// Rows of `tenants` visible to `db` with `context` as the tenant setting
/// ('' for none), and the rows an UPDATE naming `target` changes.
async fn visible_and_updated(db: &Db, context: &str, target: TenantId) -> (i64, u64) {
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('app.current_tenant', $1, true)")
        .bind(context)
        .execute(&mut *tx)
        .await
        .unwrap();
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM tenants")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let updated = sqlx::query("UPDATE tenants SET name = 'Renamed' WHERE id = $1")
        .bind(target.as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap()
        .rows_affected();
    tx.rollback().await.unwrap();
    (visible, updated)
}

#[tokio::test]
async fn app_api_sees_and_updates_only_its_context_tenant() {
    let TestDb { api, admin } = fresh_test_db().await;
    let alpha = seed_tenant(&admin, "alpha-academy", "Alpha Academy", "ato").await;
    let bravo = seed_tenant(&admin, "bravo-flight", "Bravo Flight", "part_145").await;
    let alpha_ctx = alpha.id.as_uuid().to_string();

    assert_eq!(
        visible_and_updated(&api, &alpha_ctx, alpha.id).await,
        (1, 1),
        "its own tenant: one row seen, one updated"
    );
    assert_eq!(
        visible_and_updated(&api, &alpha_ctx, bravo.id).await,
        (1, 0),
        "another tenant's row cannot be updated, even by id"
    );
    assert_eq!(
        visible_and_updated(&api, "", alpha.id).await,
        (0, 0),
        "no tenant context: nothing seen or updated"
    );
}

#[tokio::test]
async fn the_slug_lookup_finds_only_the_viewers_own_tenant() {
    let TestDb { api, admin } = fresh_test_db().await;
    let alpha = seed_tenant(&admin, "alpha-academy", "Alpha Academy", "ato").await;
    let bravo = seed_tenant(&admin, "bravo-flight", "Bravo Flight", "part_145").await;

    let own = api
        .visible_tenant_by_slug("alpha-academy", Some(alpha.id))
        .await
        .unwrap();
    assert_eq!(own.map(|t| t.id), Some(alpha.id));
    for (slug, viewer) in [
        ("bravo-flight", Some(alpha.id)),
        ("alpha-academy", None),
        ("no-such-tenant", Some(bravo.id)),
    ] {
        assert!(
            api.visible_tenant_by_slug(slug, viewer)
                .await
                .unwrap()
                .is_none(),
            "{slug} for {viewer:?}"
        );
    }
}

/// An audited update acts in its context's tenant: a member of one
/// tenant cannot change another, even when the code names it, and no
/// audit row is written for the attempt.
#[tokio::test]
async fn an_update_for_another_tenant_changes_nothing() {
    let TestDb { api, admin } = fresh_test_db().await;
    let alpha = seed_tenant(&admin, "alpha-academy", "Alpha Academy", "ato").await;
    let bravo = seed_tenant(&admin, "bravo-flight", "Bravo Flight", "part_145").await;

    let updated = api
        .update_tenant(member_of(alpha.id), bravo.id, Some("Taken over"), None)
        .await
        .unwrap();
    assert!(updated.is_none());
    let deleted = api
        .soft_delete_tenant(member_of(alpha.id), bravo.id, "nope")
        .await
        .unwrap();
    assert!(!deleted);

    let (name, deleted_at): (String, Option<time::OffsetDateTime>) =
        sqlx::query_as("SELECT name, deleted_at FROM tenants WHERE id = $1")
            .bind(bravo.id.as_uuid())
            .fetch_one(admin.pool())
            .await
            .unwrap();
    assert_eq!(name, "Bravo Flight");
    assert!(deleted_at.is_none());
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_events")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    assert_eq!(rows, 0, "nothing audited");
}
