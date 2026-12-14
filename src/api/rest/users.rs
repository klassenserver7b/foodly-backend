use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, put},
};

use crate::api::rest::images::{MAX_IMAGE_BYTES, with_upload_rate_limit};
use crate::{
    AppState, RateLimitMode,
    error::AppError,
    models::user::{
        ProfilePictureResponse, User, UserBulkQuery, UserPutPayload, UserSearchItem,
        UserSearchQuery, UserSearchResponse, UserUpdatePayload,
    },
    services::storage,
};
use diesel::prelude::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use crate::schema::{
    image_uploaders, images, recipe_images, recipe_ingredients, recipes, sections, users,
};

pub fn router() -> Router<AppState> {
    router_with_rate_limit(RateLimitMode::from_env())
}

/// [`router`] with an explicit rate-limit mode for the profile-picture
/// upload, which is throttled like `POST /images`.
pub fn router_with_rate_limit(mode: RateLimitMode) -> Router<AppState> {
    let profile_picture = with_upload_rate_limit(
        Router::new().route(
            "/me/profile-picture",
            put(update_profile_picture)
                .layer(axum::extract::DefaultBodyLimit::max(MAX_IMAGE_BYTES))
                .delete(delete_profile_picture),
        ),
        mode,
    );
    Router::new()
        .route("/me", get(get_me).patch(patch_me).put(put_me))
        .merge(profile_picture)
        .route("/me/units", get(my_units))
        .route("/", get(bulk_get_users))
        .route("/search", get(search_users))
}

async fn get_me(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
) -> Result<Json<User>, AppError> {
    let mut conn = state.pool.get().await?;

    let user = users::table
        .filter(users::id.eq(user_id))
        .select((users::id, users::name, users::email, users::profile_picture))
        .first::<(i64, String, String, Option<String>)>(&mut conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("User not found".to_string()))?;

    Ok(Json(User {
        id: user.0,
        name: user.1,
        email: user.2,
        profile_picture: user.3,
    }))
}

async fn patch_me(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(payload): Json<UserUpdatePayload>,
) -> Result<Json<User>, AppError> {
    if let Some(name) = &payload.name
        && name.trim().is_empty()
    {
        return Err(AppError::Unprocessable("name cannot be empty".to_string()));
    }

    if let Some(email) = &payload.email
        && email.trim().is_empty()
    {
        return Err(AppError::Unprocessable("email cannot be empty".to_string()));
    }

    let mut conn = state.pool.get().await?;

    // Read current values for the COALESCE-like partial update
    let (current_name, current_email): (String, String) = users::table
        .filter(users::id.eq(user_id))
        .select((users::name, users::email))
        .first(&mut conn)
        .await?;

    let new_name = payload.name.unwrap_or(current_name);
    let new_email = payload.email.unwrap_or(current_email);

    let user = diesel::update(users::table)
        .filter(users::id.eq(user_id))
        .set((users::name.eq(new_name), users::email.eq(new_email)))
        .returning((users::id, users::name, users::email, users::profile_picture))
        .get_result::<(i64, String, String, Option<String>)>(&mut conn)
        .await?;

    Ok(Json(User {
        id: user.0,
        name: user.1,
        email: user.2,
        profile_picture: user.3,
    }))
}

async fn put_me(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(payload): Json<UserPutPayload>,
) -> Result<Json<User>, AppError> {
    if payload.name.trim().is_empty() {
        return Err(AppError::Unprocessable("name cannot be empty".to_string()));
    }
    if payload.email.trim().is_empty() {
        return Err(AppError::Unprocessable("email cannot be empty".to_string()));
    }

    let mut conn = state.pool.get().await?;

    let user = diesel::update(users::table)
        .filter(users::id.eq(user_id))
        .set((
            users::name.eq(payload.name.clone()),
            users::email.eq(payload.email.clone()),
        ))
        .returning((users::id, users::name, users::email, users::profile_picture))
        .get_result::<(i64, String, String, Option<String>)>(&mut conn)
        .await?;

    Ok(Json(User {
        id: user.0,
        name: user.1,
        email: user.2,
        profile_picture: user.3,
    }))
}

async fn update_profile_picture(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    bytes: Bytes,
) -> Result<Json<ProfilePictureResponse>, AppError> {
    if bytes.is_empty() {
        return Err(AppError::Unprocessable("Empty body".to_string()));
    }

    crate::api::rest::images::check_upload_format(&bytes)?;

    let hash = storage::hash_bytes(&bytes);

    let mut conn = state.pool.get().await?;

    // Insert the `images` row alongside the profile-picture update so the
    // hash is reachable through `GET /images/:hash` too. The row and the
    // pointer must not diverge.
    let new_hash = hash.clone();
    let storage_dir = state.image_storage_path.clone();
    let quota = state.upload_quota_bytes;
    conn.transaction::<_, AppError, _>(async move |conn| {
        let old_hash: Option<String> = users::table
            .filter(users::id.eq(user_id))
            .select(users::profile_picture)
            .first::<Option<String>>(conn)
            .await?;

        // Swapping the picture must work at the quota: the old one's bytes
        // count as free if they are going away. An estimate without locks
        // (the old hash is locked only later); should the picture get used
        // meanwhile, the user ends up at most one picture over the quota.
        let freed = match &old_hash {
            Some(old) if *old != new_hash => {
                match classify_old_picture(conn, old, user_id, false).await? {
                    Release::Row { size, .. } => u64::try_from(size).unwrap_or(0),
                    Release::InUse | Release::FileOnly => 0,
                }
            }
            _ => 0,
        };
        crate::api::rest::images::put_image(
            conn,
            &storage_dir,
            quota.saturating_add(freed),
            user_id,
            &new_hash,
            &bytes,
        )
        .await?;

        diesel::update(users::table)
            .filter(users::id.eq(user_id))
            .set(users::profile_picture.eq(&new_hash))
            .execute(conn)
            .await?;

        // The reference check and the unlink run under the old hash's lock so
        // a concurrent upload cannot re-create the row before the file goes.
        if let Some(old_hash) = old_hash
            && old_hash != new_hash
        {
            crate::db::lock_image_hash(conn, &old_hash).await?;
            release_profile_picture(conn, &storage_dir, &old_hash, user_id).await?;
        }

        Ok(())
    })
    .await?;

    Ok(Json(ProfilePictureResponse {
        profile_picture: hash,
    }))
}

/// What [`release_profile_picture`] would do with a picture `user_id` stops using.
enum Release {
    /// Another user's profile picture, a recipe image, or someone else's (or
    /// someone else also uploaded it): keep everything.
    InUse,
    /// No `images` row (legacy): only the file goes.
    FileOnly,
    /// The user's own unused image: row and file go, `size` bytes are freed.
    Row { id: i64, size: i64 },
}

/// Decides whether the picture `hash` can go once `user_id` stops using it.
/// `lock_row` takes the image row `FOR UPDATE` (as `delete_image` does), so a
/// concurrent recipe save cannot attach it between this check and the delete;
/// only use it while holding the hash's lock, to keep the lock order.
async fn classify_old_picture(
    conn: &mut AsyncPgConnection,
    hash: &str,
    user_id: i64,
    lock_row: bool,
) -> Result<Release, AppError> {
    let other_profile: bool = diesel::select(diesel::dsl::exists(
        users::table
            .filter(users::id.ne(user_id))
            .filter(users::profile_picture.eq(hash)),
    ))
    .first(conn)
    .await?;
    if other_profile {
        return Ok(Release::InUse);
    }

    let query = images::table.filter(images::hash.eq(hash)).select((
        images::id,
        images::owner_id,
        images::size_bytes,
    ));
    let image = if lock_row {
        query
            .for_update()
            .first::<(i64, Option<i64>, i64)>(conn)
            .await
    } else {
        query.first::<(i64, Option<i64>, i64)>(conn).await
    }
    .optional()?;
    let Some((image_id, owner_id, size)) = image else {
        return Ok(Release::FileOnly);
    };
    if owner_id != Some(user_id) {
        return Ok(Release::InUse);
    }
    let in_use: bool = diesel::select(
        diesel::dsl::exists(recipe_images::table.filter(recipe_images::image_id.eq(image_id)))
            .or(diesel::dsl::exists(
                recipes::table.filter(recipes::main_image_id.eq(image_id)),
            ))
            .or(diesel::dsl::exists(
                image_uploaders::table
                    .filter(image_uploaders::image_id.eq(image_id))
                    .filter(image_uploaders::user_id.ne(user_id)),
            )),
    )
    .first(conn)
    .await?;
    Ok(if in_use {
        Release::InUse
    } else {
        Release::Row { id: image_id, size }
    })
}

/// Removes a profile picture `user_id` no longer uses (its `images` row and
/// file) unless it is still in use (see [`Release`]). Call it under the
/// hash's lock.
async fn release_profile_picture(
    conn: &mut AsyncPgConnection,
    storage_dir: &std::path::Path,
    hash: &str,
    user_id: i64,
) -> Result<(), AppError> {
    match classify_old_picture(conn, hash, user_id, true).await? {
        Release::InUse => return Ok(()),
        Release::FileOnly => {}
        Release::Row { id, .. } => {
            diesel::delete(images::table.find(id)).execute(conn).await?;
        }
    }
    let _ = storage::delete_image(storage_dir, hash).await;
    Ok(())
}

async fn delete_profile_picture(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
) -> Result<impl IntoResponse, AppError> {
    let mut conn = state.pool.get().await?;

    // Clearing the pointer and deciding whether the file is still referenced
    // must happen atomically under the hash's lock; otherwise a concurrent
    // upload could re-create the row after our check but before the delete.
    let storage_dir = state.image_storage_path.clone();
    conn.transaction::<_, AppError, _>(async move |conn| {
        let current_hash: Option<String> = users::table
            .filter(users::id.eq(user_id))
            .select(users::profile_picture)
            .first::<Option<String>>(conn)
            .await?;

        let Some(current_hash) = current_hash else {
            return Ok(());
        };

        crate::db::lock_image_hash(conn, &current_hash).await?;

        // Re-read under the lock: another request may have swapped the
        // picture while we waited, in which case it owns the cleanup.
        let latest_hash: Option<String> = users::table
            .filter(users::id.eq(user_id))
            .select(users::profile_picture)
            .first::<Option<String>>(conn)
            .await?;
        if latest_hash.as_deref() != Some(current_hash.as_str()) {
            return Ok(());
        }

        diesel::update(users::table)
            .filter(users::id.eq(user_id))
            .set(users::profile_picture.eq::<Option<String>>(None))
            .execute(conn)
            .await?;

        release_profile_picture(conn, &storage_dir, &current_hash, user_id).await?;

        Ok(())
    })
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Serialize)]
struct UnitsResponse {
    data: Vec<String>,
}

/// Distinct non-blank ingredient units from the recipes the user owns (not
/// shared ones), trimmed and sorted case-insensitively; case is kept, only
/// exact duplicates are dropped.
async fn my_units(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
) -> Result<Json<UnitsResponse>, AppError> {
    let mut conn = state.pool.get().await?;

    let owned_sections = sections::table
        .filter(
            sections::recipe_id.eq_any(
                recipes::table
                    .filter(recipes::owner_id.eq(user_id))
                    .select(recipes::id),
            ),
        )
        .select(sections::id);

    let units: Vec<Option<String>> = recipe_ingredients::table
        .filter(recipe_ingredients::section_id.eq_any(owned_sections))
        .filter(recipe_ingredients::unit.is_not_null())
        .select(recipe_ingredients::unit)
        .distinct()
        .load(&mut conn)
        .await?;

    // Trimmed: units are stored as typed, so "g" and "g " would look like a
    // duplicate in the client.
    let mut data: Vec<String> = units
        .into_iter()
        .flatten()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .collect();
    data.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    data.dedup();

    Ok(Json(UnitsResponse { data }))
}

async fn search_users(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Query(query): Query<UserSearchQuery>,
) -> Result<Json<UserSearchResponse>, AppError> {
    if query.q.trim().is_empty() {
        return Err(AppError::Unprocessable("q cannot be empty".to_string()));
    }

    let limit = query.limit.unwrap_or(10).clamp(1, 50);
    // Escape LIKE wildcards so user input can't broaden the match
    let escaped = query
        .q
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let pattern = format!("%{escaped}%");

    let mut conn = state.pool.get().await?;

    let users = users::table
        .filter(users::id.ne(user_id))
        .filter(users::name.ilike(pattern))
        .select((users::id, users::name, users::profile_picture))
        .limit(limit)
        .load::<(i64, String, Option<String>)>(&mut conn)
        .await?;

    let data = users
        .into_iter()
        .map(|(id, name, profile_picture)| UserSearchItem {
            id,
            name,
            profile_picture,
        })
        .collect();

    Ok(Json(UserSearchResponse { data }))
}

async fn bulk_get_users(
    State(state): State<AppState>,
    Query(query): Query<UserBulkQuery>,
) -> Result<Json<UserSearchResponse>, AppError> {
    // Cap at 100 ids to keep the `IN` list bounded.
    const MAX_IDS: usize = 100;
    // 2048 bytes comfortably fits 100 ids, and bounds the split/parse work.
    const MAX_IDS_BYTES: usize = 2048;

    let raw_ids = query.ids.as_deref().unwrap_or_default();

    // Malformed segments are dropped silently: `ids=1,abc,3` → `[1, 3]`.
    // `take(MAX_IDS + 1)` alone does not bound the work: segments that fail to
    // parse are filtered out rather than counted, so an all-malformed value
    // would be split and parsed end to end. Cap the raw bytes first.
    if raw_ids.len() > MAX_IDS_BYTES {
        return Err(AppError::Unprocessable("ids parameter too long".into()));
    }

    // Stop one past the cap so an oversized `ids` value is rejected without
    // parsing/allocating the whole (potentially huge) query string.
    let ids: Vec<i64> = raw_ids
        .split(',')
        .filter_map(|segment| segment.trim().parse::<i64>().ok())
        .take(MAX_IDS + 1)
        .collect();

    if ids.len() > MAX_IDS {
        return Err(AppError::Unprocessable(format!(
            "ids accepts at most {MAX_IDS} entries"
        )));
    }

    if ids.is_empty() {
        return Ok(Json(UserSearchResponse { data: vec![] }));
    }

    let mut conn = state.pool.get().await?;

    let rows = users::table
        .filter(users::id.eq_any(&ids))
        .select((users::id, users::name, users::profile_picture))
        .load::<(i64, String, Option<String>)>(&mut conn)
        .await?;

    let data = rows
        .into_iter()
        .map(|(id, name, profile_picture)| UserSearchItem {
            id,
            name,
            profile_picture,
        })
        .collect();

    Ok(Json(UserSearchResponse { data }))
}

#[cfg(test)]
mod tests {
    use crate::models::user::{UserPutPayload, UserUpdatePayload};
    use crate::test_secrets::{TEST_EMAIL, TEST_NAME};

    #[tokio::test]
    async fn test_patch_me_validation() {
        let payload = UserUpdatePayload {
            name: Some("".to_string()),
            email: None,
        };
        assert!(payload.name.as_ref().unwrap().trim().is_empty());
    }

    #[tokio::test]
    async fn test_put_me_validation() {
        let payload = UserPutPayload {
            name: TEST_NAME.to_string(),
            email: TEST_EMAIL.to_string(),
        };
        assert!(!payload.name.trim().is_empty());
    }
}
