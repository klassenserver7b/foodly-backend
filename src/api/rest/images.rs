use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use diesel::prelude::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use tower_governor::GovernorLayer;
use tower_governor::governor::GovernorConfigBuilder;

use crate::error::AppError;
use crate::models::image::Image;
use crate::services::storage;
use crate::{AppState, RateLimitMode, SecureClientIpKeyExtractor, governor_error_response};

use crate::schema::{image_uploaders, images, recipe_images, recipes, users};

/// Largest accepted image body (upload and URL import).
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Public routes: anyone can view an image by hash (no auth required).
pub fn public_router() -> Router<AppState> {
    Router::new().route("/{hash}", get(get_image))
}

/// Protected routes: require auth. Upload records the uploader as owner;
/// delete is restricted to the owner. Rate limited per client IP
/// (unless `RATE_LIMIT_MODE=disabled`, e.g. in tests).
pub fn protected_router() -> Router<AppState> {
    with_upload_rate_limit(
        Router::new()
            .route(
                "/",
                post(upload_image).layer(axum::extract::DefaultBodyLimit::max(MAX_IMAGE_BYTES)),
            )
            .route("/{hash}", delete(delete_image)),
        RateLimitMode::from_env(),
    )
}

/// The image upload rate limit per client IP (1 upload/min sustained, bursts
/// of 10) on every route of `router`; a no-op for [`RateLimitMode::Disabled`].
/// Each call creates its own bucket.
///
/// # Panics
///
/// Never: the governor configuration is a constant, valid one.
pub fn with_upload_rate_limit<S>(router: Router<S>, mode: RateLimitMode) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    if mode == RateLimitMode::Disabled {
        return router;
    }
    let governor_conf = Arc::new(
        GovernorConfigBuilder::default()
            .per_second(60) // 1 token per 60s = 1 upload/min sustained
            .burst_size(10)
            .key_extractor(SecureClientIpKeyExtractor { mode })
            .finish()
            .unwrap(),
    );
    router.route_layer(GovernorLayer::new(governor_conf).error_handler(governor_error_response))
}

/// Default per-user storage quota when `UPLOAD_QUOTA_MB` is unset or invalid.
pub const DEFAULT_UPLOAD_QUOTA_MB: u64 = 200;

/// `UPLOAD_QUOTA_MB` (MiB, > 0) in bytes, else [`DEFAULT_UPLOAD_QUOTA_MB`].
#[must_use]
pub fn upload_quota_from_env() -> u64 {
    std::env::var("UPLOAD_QUOTA_MB")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|mb| *mb > 0)
        .unwrap_or(DEFAULT_UPLOAD_QUOTA_MB)
        .saturating_mul(1024 * 1024)
}

async fn upload_image(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    bytes: Bytes,
) -> Result<(StatusCode, Json<Image>), AppError> {
    store_image(&state, user_id, bytes).await
}

/// Validates and stores image bytes for `user_id`, as `POST /images` does:
/// `201` for a new image, `200` with the existing row for known bytes.
///
/// # Errors
///
/// `422` for an empty body or a format other than JPEG, PNG or WEBP, `413`
/// over the user's storage quota (see [`put_image`]).
pub async fn store_image(
    state: &AppState,
    user_id: i64,
    bytes: Bytes,
) -> Result<(StatusCode, Json<Image>), AppError> {
    if bytes.is_empty() {
        return Err(AppError::Unprocessable("Empty image body".to_string()));
    }

    check_upload_format(&bytes)?;
    let hash = storage::hash_bytes(&bytes);

    let mut conn = state.pool.get().await?;
    let storage_dir = state.image_storage_path.clone();
    let quota = state.upload_quota_bytes;
    let (image, created) = conn
        .transaction::<_, AppError, _>(async move |conn| {
            put_image(conn, &storage_dir, quota, user_id, &hash, &bytes).await
        })
        .await?;
    let status_code = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };

    Ok((
        status_code,
        Json(Image {
            id: image.0,
            hash: image.1,
            name: image.2,
        }),
    ))
}

/// Stores `bytes` (content hash `hash`) for `user_id`; call it inside a
/// transaction. Returns the `images` row `(id, hash, name)` and whether it is new.
///
/// Re-uploading identical bytes is idempotent: the existing row and its owner
/// are kept, the caller is only recorded as an uploader. New bytes count
/// against the owner's quota.
///
/// # Errors
///
/// `413 QUOTA_EXCEEDED` when new bytes would take the user over `quota` bytes.
pub async fn put_image(
    conn: &mut AsyncPgConnection,
    storage_dir: &std::path::Path,
    quota: u64,
    user_id: i64,
    hash: &str,
    bytes: &[u8],
) -> Result<((i64, String, Option<String>), bool), AppError> {
    // The advisory lock serializes this write/insert with a concurrent
    // `delete_image` of the same hash. The file is (re)written *after*
    // acquiring the lock so a delete that removed it just before cannot
    // leave a live row pointing at a missing file.
    crate::db::lock_image_hash(conn, hash).await?;

    let existing = images::table
        .filter(images::hash.eq(hash))
        .select((images::id, images::hash, images::name))
        .first::<(i64, String, Option<String>)>(conn)
        .await
        .optional()?;
    if existing.is_none() {
        check_quota(conn, quota, user_id, bytes.len()).await?;
    }

    storage::write_image(storage_dir, hash, bytes).await?;

    let (image, created) = if let Some(image) = existing {
        // Restarts the orphan cleanup's grace period: the caller is about to
        // reference these bytes again (see `services::image_cleanup`).
        diesel::update(images::table.find(image.0))
            .set(images::uploaded_at.eq(diesel::dsl::now))
            .execute(conn)
            .await?;
        (image, false)
    } else {
        let image = diesel::insert_into(images::table)
            .values((
                images::hash.eq(hash),
                images::name.eq::<Option<String>>(None),
                images::owner_id.eq(user_id),
                images::size_bytes.eq(i64::try_from(bytes.len()).unwrap_or(i64::MAX)),
            ))
            .returning((images::id, images::hash, images::name))
            .get_result::<(i64, String, Option<String>)>(conn)
            .await?;
        (image, true)
    };

    // Uploading the bytes entitles the caller to reference the image in their
    // recipes, even when someone else uploaded it first.
    diesel::insert_into(image_uploaders::table)
        .values((
            image_uploaders::image_id.eq(image.0),
            image_uploaders::user_id.eq(user_id),
        ))
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;

    Ok((image, created))
}

/// `413` when `new_bytes` more would exceed the user's quota. Takes a per-user
/// lock so parallel uploads cannot both pass the check.
async fn check_quota(
    conn: &mut AsyncPgConnection,
    quota: u64,
    user_id: i64,
    new_bytes: usize,
) -> Result<(), AppError> {
    // Two-key form: a separate key space from the single-key hash locks.
    diesel::sql_query("SELECT pg_advisory_xact_lock(499, hashtext($1::text))")
        .bind::<diesel::sql_types::BigInt, _>(user_id)
        .execute(conn)
        .await?;
    let used: i64 = images::table
        .filter(images::owner_id.eq(user_id))
        .select(diesel::dsl::sql::<diesel::sql_types::BigInt>(
            "COALESCE(SUM(size_bytes), 0)::BIGINT",
        ))
        .first(conn)
        .await?;
    let used = u64::try_from(used).unwrap_or(0);
    if used.saturating_add(new_bytes as u64) > quota {
        return Err(AppError::Coded(
            StatusCode::PAYLOAD_TOO_LARGE,
            "QUOTA_EXCEEDED",
            format!(
                "Storage quota of {} MiB exceeded; delete images to free space",
                quota / (1024 * 1024)
            ),
        ));
    }
    Ok(())
}

/// A valid image hash: exactly 64 lowercase hex characters (SHA-256).
/// Rejects path traversal, mixed case, and non-hex input before the
/// value is ever used as a filesystem path component.
fn validate_hash(hash: &str) -> Result<(), AppError> {
    crate::services::storage::validate_hash(hash)
        .map_err(|_| AppError::NotFound("Image not found".to_string()))
}

async fn get_image(
    State(state): State<AppState>,
    Path(hash): Path<String>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    // Validate BEFORE any other logic so a malformed hash can never
    // reach the filesystem path construction, even via the etag path.
    validate_hash(&hash)?;

    let mut conn = state.pool.get().await?;

    // Only serve images that have a row in the `images` table.
    // This prevents serving profile pictures, tag icons, or any other
    // file that happens to be in the storage directory without a
    // corresponding `images` row.
    let image = images::table
        .filter(images::hash.eq(&hash))
        .select((images::id, images::hash, images::name))
        .first::<(i64, String, Option<String>)>(&mut conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("Image not found".to_string()))?;

    let etag_value = format!("\"{}\"", image.1);
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|h| h.to_str().ok())
        == Some(&etag_value)
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        insert_no_script_headers(response.headers_mut());
        return Ok(response);
    }

    let bytes = storage::read_image(&state.image_storage_path, &image.1)
        .await
        .map_err(|_| AppError::NotFound("Image not found".to_string()))?;
    let content_type = infer_content_type(&bytes);

    let mut response = bytes.into_response();
    let response_headers = response.headers_mut();
    response_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response_headers.insert(header::ETAG, HeaderValue::from_str(&etag_value).unwrap());
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    insert_no_script_headers(response_headers);

    Ok(response)
}

async fn delete_image(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(hash): Path<String>,
) -> Result<StatusCode, AppError> {
    validate_hash(&hash)?;

    let mut conn = state.pool.get().await?;

    // The reference checks and the delete must be one atomic decision:
    // a concurrent recipe insert taking a foreign-key lock on this row
    // waits for us (FOR UPDATE conflicts with FOR KEY SHARE), so it can
    // neither slip in a new `recipe_images` row before we re-check nor
    // resurrect a link we just cascaded away.
    let hash_for_tx = hash.clone();
    let storage_dir = state.image_storage_path.clone();
    conn.transaction::<_, AppError, _>(async move |conn| {
        // Serialize with concurrent uploads/deletes of the same hash. The
        // file is unlinked below while this transaction still holds the lock,
        // so a concurrent upload waits and rewrites the file afterwards
        // instead of leaving a live row without bytes on disk.
        crate::db::lock_image_hash(conn, &hash_for_tx).await?;

        // Find the image (must exist and be owned by the caller)
        let image = images::table
            .filter(images::hash.eq(&hash_for_tx))
            .select((images::id, images::owner_id))
            .for_update()
            .first::<(i64, Option<i64>)>(conn)
            .await
            .optional()?
            .ok_or_else(|| AppError::NotFound("Image not found".to_string()))?;

        let (image_id, owner_id) = image;

        if owner_id != Some(user_id) {
            return Err(AppError::NotFound("Image not found".to_string()));
        }

        // Check if anyone uses this hash as their profile picture
        let profile_pic_used: bool = diesel::select(diesel::dsl::exists(
            users::table.filter(users::profile_picture.eq(&hash_for_tx)),
        ))
        .first(conn)
        .await?;

        // Check if the image is referenced by any recipe (as main image or
        // gallery image)
        let is_referenced: bool = diesel::select(diesel::dsl::exists(
            recipe_images::table.filter(recipe_images::image_id.eq(image_id)),
        ))
        .first(conn)
        .await?;

        let is_main: bool = diesel::select(diesel::dsl::exists(
            recipes::table.filter(recipes::main_image_id.eq(image_id)),
        ))
        .first(conn)
        .await?;

        if profile_pic_used || is_referenced || is_main {
            // Still referenced: keep the row (and its owner) and the file.
            // Ownership must survive, otherwise the image can never be
            // deleted once the last reference goes away.
            return Ok(false);
        }

        diesel::delete(images::table)
            .filter(images::id.eq(image_id))
            .execute(conn)
            .await?;

        // Remove the bytes while still under the lock (and before the row
        // delete commits) so no upload can interleave.
        let _ = storage::delete_image(&storage_dir, &hash_for_tx).await;

        Ok(true)
    })
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Image formats accepted for uploads (`POST /images`, URL import, profile
/// picture), decided by the magic bytes; the client's `Content-Type` is ignored.
pub const UPLOAD_TYPES: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];

/// `422` unless the bytes are PNG, JPEG or WEBP (SVG, HTML, GIF, … are refused).
///
/// # Errors
///
/// [`AppError::Unprocessable`] for any other format.
pub fn check_upload_format(bytes: &[u8]) -> Result<(), AppError> {
    if UPLOAD_TYPES.contains(&infer_content_type(bytes)) {
        Ok(())
    } else {
        Err(AppError::Unprocessable(
            "Invalid image format. Only JPEG, PNG, and WEBP are allowed".to_string(),
        ))
    }
}

/// Headers for user-controlled bytes served from our origin: no MIME sniffing,
/// and a sandbox without any script or resource loads should a browser still
/// render the response as a document (e.g. an SVG icon opened directly).
pub fn insert_no_script_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
}

#[must_use]
pub fn infer_content_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"RIFF") && bytes.len() > 11 && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else {
        "application/octet-stream"
    }
}
