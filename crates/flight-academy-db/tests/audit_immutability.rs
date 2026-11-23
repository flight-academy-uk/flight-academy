//! audit_events is INSERT-only on the parent and on every partition
//! (ADR-009 §A). DML that names a partition directly must be refused as
//! firmly as DML through the parent.
#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use flight_academy_core::UserId;
use flight_academy_db::Db;
use flight_academy_test_support::{fresh_db, seed_tenant};

/// Write one real audit row and return the name of the partition holding it.
async fn row_partition(db: &Db) -> String {
    let tenant = seed_tenant(db, "guarded", "Guarded", "ato").await;
    db.write_tenant_audit_event(
        "member",
        Some(UserId::random()),
        tenant.id,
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

/// TRUNCATE triggers are not cloned onto partitions, so each partition
/// needs its own. This fails when a migration adds a partition without one.
#[tokio::test]
async fn every_partition_has_a_truncate_guard() {
    let db = fresh_db().await;
    let unguarded: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text
           FROM pg_inherits i
           JOIN pg_class c ON c.oid = i.inhrelid
          WHERE i.inhparent = 'audit_events'::regclass
            AND NOT EXISTS (
                SELECT 1 FROM pg_trigger t
                 WHERE t.tgrelid = c.oid
                   AND t.tgname = 'audit_events_no_truncate'
                   AND NOT t.tgisinternal
            )
          ORDER BY 1",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert!(
        unguarded.is_empty(),
        "partitions without a TRUNCATE guard: {unguarded:?}"
    );
}
