//! `/readyz` against a real database: ready once partitions are ensured,
//! not ready when partitions are about to run out or the database cannot be
//! read,
//! with a body that does not say why.
#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use axum::{
    Extension,
    body::Body,
    http::{Request, StatusCode},
};
use flight_academy_db::Db;
use flight_academy_test_support::{fresh_db, fresh_test_db};
use http_body_util::BodyExt;
use tower::ServiceExt;

async fn readyz(db: &Db) -> (StatusCode, Vec<u8>) {
    let app = flight_academy_api::app_for_test().layer(Extension(db.clone()));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, body)
}

/// A not-ready body is the standard problem document and says only that
/// the service is unavailable, never why.
fn assert_says_only_unavailable(body: &[u8]) {
    let doc: serde_json::Value = serde_json::from_slice(body).expect("problem+json");
    assert_eq!(doc["title"], "Service Unavailable");
    assert_eq!(doc["status"], 503);
    assert!(doc.get("detail").is_none(), "{doc}");
}

/// This month's partition, detached or reattached with its UTC bounds.
/// Without it nothing covers now, whatever the day of the month.
const THIS_MONTH: &str = "date_trunc('month', now() AT TIME ZONE 'UTC')::date";

async fn detach_this_month(db: &Db) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DO $$ DECLARE m date := ({THIS_MONTH})::date; BEGIN
           EXECUTE format('ALTER TABLE audit_events DETACH PARTITION %I',
                          'audit_events_' || to_char(m, 'YYYY_MM'));
         END $$;"
    )))
    .execute(db.pool())
    .await
    .expect("detach this month");
}

async fn reattach_this_month(db: &Db) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DO $$ DECLARE m date := ({THIS_MONTH})::date; BEGIN
           EXECUTE format('ALTER TABLE audit_events ATTACH PARTITION %I FOR VALUES FROM (%L) TO (%L)',
                          'audit_events_' || to_char(m, 'YYYY_MM'),
                          m::text || ' 00:00:00+00',
                          (m + interval '1 month')::date::text || ' 00:00:00+00');
         END $$;"
    )))
    .execute(db.pool())
    .await
    .expect("reattach this month");
}

#[tokio::test]
async fn ready_once_partitions_are_ensured() {
    let db = fresh_test_db().await;
    db.admin.ensure_audit_partitions(3).await.unwrap();
    let (status, body) = readyz(&db.api).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], br#"{"status":"ready"}"#);
}

#[tokio::test]
async fn a_missing_current_month_is_not_ready_until_it_returns() {
    let db = fresh_test_db().await;
    db.admin.ensure_audit_partitions(3).await.unwrap();

    detach_this_month(&db.admin).await;
    let (status, body) = readyz(&db.api).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_says_only_unavailable(&body);

    reattach_this_month(&db.admin).await;
    assert_eq!(readyz(&db.api).await.0, StatusCode::OK);
}

#[tokio::test]
async fn an_unreadable_database_is_not_ready() {
    let db = fresh_db().await;
    db.pool().close().await;
    let (status, body) = readyz(&db).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_says_only_unavailable(&body);
}
