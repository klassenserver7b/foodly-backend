//! Liveness/readiness probe for container healthchecks and the reverse proxy.
//!
//! Public, unauthenticated and outside the rate limiter: Docker polls it every
//! few seconds and must never be throttled or locked out.

use std::time::Duration;

use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use diesel_async::RunQueryDsl;
use serde_json::{Value, json};

use crate::AppState;

/// Upper bound for the DB round trip. Without it a half-open TCP connection
/// to Postgres would hang the probe until Docker's own timeout fires, which
/// reports "unhealthy" without telling us why.
const DB_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

pub fn router() -> Router<AppState> {
    Router::new().route("/health", get(health))
}

async fn health(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let check = async {
        let mut conn = state.pool.get().await.ok()?;
        diesel::sql_query("SELECT 1").execute(&mut conn).await.ok()
    };

    match tokio::time::timeout(DB_CHECK_TIMEOUT, check).await {
        Ok(Some(_)) => (StatusCode::OK, Json(json!({ "status": "ok" }))),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "db_unavailable" })),
        ),
    }
}
