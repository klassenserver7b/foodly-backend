//! URL import helpers (Foodly-FE #477): the server fetches the foreign page or
//! image, the client parses the page itself (`schema.org/Recipe`). Both
//! endpoints follow the rules in `services::fetch` (no private addresses,
//! max. 5 redirects, 10 s) and are rate limited per user.

use std::sync::Arc;

use axum::{Extension, Json, Router, body::Bytes, extract::State, http::StatusCode, routing::post};
use serde::{Deserialize, Serialize};
use tower_governor::GovernorLayer;
use tower_governor::governor::GovernorConfigBuilder;

use super::images::{MAX_IMAGE_BYTES, store_image};
use crate::error::AppError;
use crate::models::image::Image;
use crate::services::fetch::{self, FetchError};
use crate::{AppState, RateLimitMode, UserKeyExtractor, governor_error_response};

/// Largest page `POST /import/page` returns.
pub const MAX_PAGE_BYTES: usize = 5 * 1024 * 1024;

/// `/import/page` and `/import/image`; mounted behind the auth middleware,
/// which the per-user rate limit relies on for the user id.
///
/// # Panics
///
/// Never in practice: the governor config is a valid constant.
pub fn router() -> Router<AppState> {
    let routes = Router::new()
        .route("/page", post(import_page))
        .route("/image", post(import_image));
    if RateLimitMode::from_env() == RateLimitMode::Disabled {
        return routes;
    }
    // 10 per minute and user: one slot every 6 s, burst of 10.
    let governor_conf = Arc::new(
        GovernorConfigBuilder::default()
            .per_second(6)
            .burst_size(10)
            .key_extractor(UserKeyExtractor)
            .finish()
            .unwrap(),
    );
    routes.route_layer(GovernorLayer::new(governor_conf).error_handler(governor_error_response))
}

#[derive(Deserialize)]
struct ImportRequest {
    url: String,
}

#[derive(Serialize)]
struct PageResponse {
    url: String,
    html: String,
}

fn import_error(err: FetchError, wrong_type: &str) -> AppError {
    let (status, code, message) = match err {
        FetchError::InvalidUrl => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "IMPORT_URL_INVALID",
            "Only absolute http(s) URLs can be imported",
        ),
        FetchError::Blocked => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "IMPORT_BLOCKED",
            "The address is not publicly reachable",
        ),
        FetchError::Failed => (
            StatusCode::BAD_GATEWAY,
            "IMPORT_FETCH_FAILED",
            "The page could not be fetched",
        ),
        FetchError::TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "IMPORT_TOO_LARGE",
            "The response is too large",
        ),
        FetchError::WrongType => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "IMPORT_WRONG_TYPE",
            wrong_type,
        ),
    };
    AppError::Coded(status, code, message.to_string())
}

/// `POST /import/page` `{ url }` → `{ url, html }` (`url` after redirects).
async fn import_page(
    State(state): State<AppState>,
    Json(payload): Json<ImportRequest>,
) -> Result<Json<PageResponse>, AppError> {
    let fetched = fetch::fetch(&payload.url, &state.fetch_policy, MAX_PAGE_BYTES, |mime| {
        mime == "text/html"
    })
    .await
    .map_err(|e| import_error(e, "The address is not an HTML page"))?;

    Ok(Json(PageResponse {
        url: fetched.url.to_string(),
        html: fetch::decode_html(&fetched.content_type, &fetched.body),
    }))
}

/// `POST /import/image` `{ url }`: downloads the image and stores it like
/// `POST /images` (owner = caller), with the same response.
async fn import_image(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(payload): Json<ImportRequest>,
) -> Result<(StatusCode, Json<Image>), AppError> {
    // The header is only a pre-filter (some CDNs serve images untyped);
    // store_image decides by the bytes.
    let fetched = fetch::fetch(&payload.url, &state.fetch_policy, MAX_IMAGE_BYTES, |mime| {
        mime.starts_with("image/")
            || matches!(
                mime,
                "" | "application/octet-stream" | "binary/octet-stream"
            )
    })
    .await
    .map_err(|e| import_error(e, "The address is not an image"))?;

    store_image(&state, user_id, Bytes::from(fetched.body)).await
}
