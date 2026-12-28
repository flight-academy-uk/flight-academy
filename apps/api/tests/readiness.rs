//! `/readyz` against a real database: ready once partitions are ensured,
//! not ready when a month ahead is missing or the database cannot be read,
//! with a body that does not say why.
#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use axum::{
    Extension,
    body::Body,
    http::{Request, StatusCode},
};
use flight_academy_db::Db;
use flight_academy_test_support::fresh_db;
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

/// Next month's partition, detached or reattached with its UTC bounds.
const NEXT_MONTH: &str = "date_trunc('month', now() AT TIME ZONE 'UTC')::date + interval '1 month'";

async fn detach_next_month(db: &Db) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DO $$ DECLARE m date := ({NEXT_MONTH})::date; BEGIN
           EXECUTE format('ALTER TABLE audit_events DETACH PARTITION %I',
                          'audit_events_' || to_char(m, 'YYYY_MM'));
         END $$;"
    )))
    .execute(db.pool())
    .await
    .expect("detach next month");
}

async fn reattach_next_month(db: &Db) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DO $$ DECLARE m date := ({NEXT_MONTH})::date; BEGIN
           EXECUTE format('ALTER TABLE audit_events ATTACH PARTITION %I FOR VALUES FROM (%L) TO (%L)',
                          'audit_events_' || to_char(m, 'YYYY_MM'),
                          m::text || ' 00:00:00+00',
                          (m + interval '1 month')::date::text || ' 00:00:00+00');
         END $$;"
    )))
    .execute(db.pool())
    .await
    .expect("reattach next month");
}

#[tokio::test]
async fn ready_once_partitions_are_ensured() {
    let db = fresh_db().await;
    db.ensure_audit_partitions(3).await.unwrap();
    let (status, body) = readyz(&db).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], br#"{"status":"ready"}"#);
}

#[tokio::test]
async fn a_missing_month_ahead_is_not_ready_until_it_returns() {
    let db = fresh_db().await;
    db.ensure_audit_partitions(3).await.unwrap();

    detach_next_month(&db).await;
    let (status, body) = readyz(&db).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_says_only_unavailable(&body);

    reattach_next_month(&db).await;
    assert_eq!(readyz(&db).await.0, StatusCode::OK);
}

#[tokio::test]
async fn an_unreadable_database_is_not_ready() {
    let db = fresh_db().await;
    db.pool().close().await;
    let (status, body) = readyz(&db).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_says_only_unavailable(&body);
}
