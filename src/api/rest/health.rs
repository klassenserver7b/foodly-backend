//! Liveness/readiness probe for container healthchecks and the reverse proxy.
//!
//! Public, unauthenticated and outside the rate limiter: Docker polls it every
//! few seconds and must never be throttled or locked out.

use std::sync::OnceLock;
use std::time::Duration;

use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use diesel_async::RunQueryDsl;
use serde_json::{Value, json};

use crate::AppState;

/// Upper bound for the DB round trip. Without it a half-open TCP connection
/// to Postgres would hang the probe until Docker's own timeout fires, which
/// reports "unhealthy" without telling us why.
const DB_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// Release version from `Cargo.toml`, the one source of truth for releases
/// (Foodly-FE decision 0008). The app shows it next to its own version.
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn router() -> Router<AppState> {
    Router::new().route("/health", get(health))
}

/// The git commit this binary was built from: `FOODLY_COMMIT`, set by the
/// Dockerfile from its build arg. `deploy/auto-update.sh` waits for it to show
/// the new SHA before it counts a deploy as done.
fn commit() -> &'static str {
    static COMMIT: OnceLock<String> = OnceLock::new();
    COMMIT.get_or_init(|| commit_label(std::env::var("FOODLY_COMMIT").ok().as_deref()))
}

fn commit_label(value: Option<&str>) -> String {
    match value.map(str::trim) {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => "unknown".to_string(),
    }
}

async fn health(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let check = async {
        let mut conn = state.pool.get().await.ok()?;
        diesel::sql_query("SELECT 1").execute(&mut conn).await.ok()
    };

    match tokio::time::timeout(DB_CHECK_TIMEOUT, check).await {
        Ok(Some(_)) => (
            StatusCode::OK,
            Json(json!({ "status": "ok", "commit": commit(), "version": VERSION })),
        ),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "db_unavailable",
                "commit": commit(),
                "version": VERSION
            })),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::commit_label;

    #[test]
    fn commit_label_falls_back_to_unknown() {
        assert_eq!(commit_label(Some("abc123")), "abc123");
        assert_eq!(commit_label(Some("  abc123\n")), "abc123");
        assert_eq!(commit_label(Some("")), "unknown");
        assert_eq!(commit_label(None), "unknown");
    }
}
