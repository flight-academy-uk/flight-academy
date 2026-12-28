//! `/healthz` (liveness: no auth, no DB) and `/readyz` (readiness: the
//! database answers and audit partitions reach far enough ahead).

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use flight_academy_db::Db;
use serde::Serialize;
use time::OffsetDateTime;
use utoipa::ToSchema;

use crate::error::ProblemDetails;

#[derive(Serialize, ToSchema)]
pub struct HealthResponse {
    pub status: &'static str,
}

/// Liveness probe. Returned 200 means the process is running and the HTTP
/// stack is responsive; readiness (DB, KMS, object store) will live behind
/// a separate `/readyz` per ADR-002 §G when those dependencies land.
#[utoipa::path(
    get,
    path = "/healthz",
    responses(
        (status = 200, description = "Service is up", body = HealthResponse),
    ),
)]
pub async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

/// Readiness probe, for the orchestrator inside the cluster; not routed
/// at the edge. `200` when the audit partitions cover at least
/// [`flight_academy_db::PARTITION_READY_HEADROOM`] ahead without a gap, so
/// audited writes are not about to fail for want of a partition; `503`
/// otherwise, including when the database cannot be read. Every instance
/// reads the same partitions, so the threshold is short: shortfalls
/// before that are reported by `serve`'s daily warning, not by taking
/// the service out of rotation. The `503` body is the
/// standard problem document and does not say why.
#[utoipa::path(
    get,
    path = "/readyz",
    responses(
        (status = 200, description = "Ready for traffic", body = HealthResponse),
        (status = 503, description = "Not ready", body = ProblemDetails),
    ),
)]
pub async fn readyz(Extension(db): Extension<Db>) -> Response {
    match db.audit_partition_coverage().await {
        Ok(coverage) if coverage.is_ready(OffsetDateTime::now_utc()) => {
            Json(HealthResponse { status: "ready" }).into_response()
        }
        Ok(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(err) => {
            tracing::error!(%err, "readiness check could not read audit partitions");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}
