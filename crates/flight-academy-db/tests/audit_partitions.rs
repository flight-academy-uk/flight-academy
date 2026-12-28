//! Audit partitions created at runtime: missing months are created ahead
//! of time with UTC bounds and both guards, neither function is open
//! to `app_api` at all, and concurrent or repeated calls are safe.
#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use flight_academy_db::Db;
use flight_academy_test_support::fresh_db;
use time::macros::datetime;

async fn ensure_from(db: &Db, months_ahead: i32, from_month: &str) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("SELECT audit_ensure_partitions_from($1, $2::date)")
        .bind(months_ahead)
        .bind(from_month)
        .fetch_one(db.pool())
        .await
}

/// From a month past the migrated partitions, so the test does not depend
/// on today's date.
#[tokio::test]
async fn missing_months_are_created_once_with_utc_bounds_and_both_guards() {
    let db = fresh_db().await;

    assert_eq!(
        ensure_from(&db, 2, "2028-01-15").await.unwrap(),
        3,
        "Jan-Mar 2028"
    );
    assert_eq!(
        ensure_from(&db, 2, "2028-01-15").await.unwrap(),
        0,
        "a repeat creates none"
    );

    let bounds: String = sqlx::query_scalar(
        "SELECT pg_get_expr(relpartbound, oid) FROM pg_class WHERE relname = 'audit_events_2028_02'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(
        bounds.contains("2028-02-01 00:00:00+00") && bounds.contains("2028-03-01 00:00:00+00"),
        "{bounds}"
    );

    let (row_guard, truncate_guard, grants): (bool, bool, Option<String>) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM pg_trigger t
                         WHERE t.tgrelid = c.oid AND t.tgtype & 27 = 27
                           AND t.tgfoid = 'audit_events_immutable'::regproc),
                EXISTS (SELECT 1 FROM pg_trigger t
                         WHERE t.tgrelid = c.oid AND t.tgname = 'audit_events_no_truncate'
                           AND t.tgtype & 34 = 34
                           AND t.tgfoid = 'audit_events_immutable'::regproc),
                c.relacl::text
           FROM pg_class c WHERE c.relname = 'audit_events_2028_03'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(
        row_guard && truncate_guard,
        "a new partition carries both guards"
    );
    assert_eq!(
        grants, None,
        "a new partition grants nothing beyond its owner"
    );

    let owner: String = sqlx::query_scalar(
        "SELECT pg_get_userbyid(relowner) FROM pg_class WHERE relname = 'audit_events_2028_03'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(owner, "app_migrator");

    let coverage = db.audit_partition_coverage().await.unwrap();
    assert_eq!(
        coverage.covered_until(datetime!(2027-12-15 0:00 UTC)),
        datetime!(2028-04-01 0:00 UTC)
    );
}

#[tokio::test]
async fn months_ahead_is_bounded() {
    let db = fresh_db().await;
    for months in [0, 25] {
        let err = ensure_from(&db, months, "2028-01-01")
            .await
            .expect_err("out-of-range months_ahead must be refused");
        assert!(err.to_string().contains("between 1 and 24"), "{err}");
    }
}

/// A table with a month's name that is not attached is reported, not
/// skipped; nothing is created by the failed call.
#[tokio::test]
async fn a_detached_month_is_an_error_not_a_skip() {
    let db = fresh_db().await;
    sqlx::query("CREATE TABLE audit_events_2028_05 (LIKE audit_events)")
        .execute(db.pool())
        .await
        .unwrap();
    let err = ensure_from(&db, 1, "2028-04-15")
        .await
        .expect_err("a detached table of that name must be refused");
    assert!(
        err.to_string()
            .contains("is not a partition of audit_events"),
        "{err}"
    );
    let april: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('audit_events_2028_04')::text")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(april, None, "the failed call created nothing");
}

/// The API's role holds no DDL, so it cannot run either function.
#[tokio::test]
async fn app_api_can_run_neither_function() {
    let db = fresh_db().await;
    for call in [
        "SELECT audit_ensure_partitions(3)",
        "SELECT audit_ensure_partitions_from(1, '2030-01-01')",
    ] {
        let mut tx = db.pool().begin().await.unwrap();
        sqlx::query("SET LOCAL ROLE app_api")
            .execute(&mut *tx)
            .await
            .unwrap();
        let err = sqlx::query(call)
            .execute(&mut *tx)
            .await
            .expect_err("app_api must not create partitions");
        assert!(
            err.to_string().contains("permission denied"),
            "{call}: {err}"
        );
    }
}

/// Concurrent calls both succeed, and each month is created once: a call
/// that finds the advisory lock held returns 0 instead of waiting.
#[tokio::test]
async fn concurrent_calls_create_each_month_once() {
    let db = fresh_db().await;
    let (a, b) = tokio::join!(
        ensure_from(&db, 3, "2029-01-01"),
        ensure_from(&db, 3, "2029-01-01")
    );
    assert_eq!(
        a.unwrap() + b.unwrap(),
        4,
        "January to April 2029, once each"
    );
}

/// Through the Db method, anchored at today and run as `app_migrator`.
#[tokio::test]
async fn ensuring_from_today_leaves_coverage_ready() {
    let db = fresh_db().await;
    db.ensure_audit_partitions(3).await.unwrap();
    let coverage = db.audit_partition_coverage().await.unwrap();
    assert!(coverage.is_ready(time::OffsetDateTime::now_utc()));
}
