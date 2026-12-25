//! Admin API under `/api/v1/admin` (Foodly-FE #602). Admins are the users whose
//! current email is in `ADMIN_EMAILS` ([`crate::services::admin`]); everyone
//! else gets 403 `ADMIN_ONLY` on every route. Admins manage users (edit,
//! reset password, disable), groups and invite codes. Group and invite rules
//! are the ones of the normal endpoints and the `invite` CLI, reused here.
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::{BigInt, Nullable, Text, Timestamptz};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use serde::{Deserialize, Serialize};

use crate::api::rest::auth::revoke_all_sessions;
use crate::api::rest::category_sharing;
use crate::api::rest::groups::{
    MAX_GROUP_MEMBERS, members_of, normalize_name, normalize_user_ids, replace_members,
};
use crate::api::rest::recipes::{MAX_PAGE, PaginatedResponse};
use crate::schema::{group_members, groups, invite_codes, recipe_groups, users};
use crate::services::{admin::is_admin_email, auth, invites, validation};
use crate::{AppState, IsAdmin, error::AppError};

/// Most invite codes per `POST /admin/invites`.
pub const MAX_INVITES_PER_REQUEST: usize = 20;
/// Longest invite note in characters.
pub const MAX_INVITE_NOTE_CHARS: usize = 200;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/users", get(list_users))
        .route("/users/{id}", axum::routing::patch(update_user))
        .route("/users/{id}/reset-password", post(reset_password))
        .route("/users/{id}/disable", post(disable_user))
        .route("/users/{id}/enable", post(enable_user))
        .route("/groups", get(list_groups))
        .route("/groups/{id}", put(rename_group).delete(delete_group))
        .route("/groups/{id}/members", put(set_group_members))
        .route("/groups/{id}/owner", put(set_group_owner))
        .route("/invites", get(list_invites).post(create_invites))
        .route("/invites/{code}", delete(delete_invite))
        .route(
            "/ingredient-texts",
            get(crate::api::rest::admin_ingredients::ingredient_texts),
        )
        .route(
            "/ingredient-usage",
            get(crate::api::rest::admin_ingredients::ingredient_usage),
        )
        .route_layer(middleware::from_fn(require_admin))
}

/// Runs after the auth middleware, which sets [`IsAdmin`].
async fn require_admin(req: Request, next: Next) -> Response {
    match req.extensions().get::<IsAdmin>() {
        Some(IsAdmin(true)) => next.run(req).await,
        _ => AppError::ForbiddenWithCode("ADMIN_ONLY", "Admins only".into()).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub page: Option<i64>,
    pub limit: Option<i64>,
    pub q: Option<String>,
}

impl ListQuery {
    /// `(page, limit, ILIKE pattern)`; a blank `q` matches everything.
    fn parts(&self) -> (i64, i64, String) {
        let limit = self.limit.unwrap_or(20).clamp(1, 100);
        let page = self.page.unwrap_or(1).clamp(1, MAX_PAGE);
        let escaped = self
            .q
            .as_deref()
            .unwrap_or("")
            .trim()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        (page, limit, format!("%{escaped}%"))
    }
}

/// Cuts the `limit + 1` probe row and builds the page envelope.
fn page_of<T>(mut rows: Vec<T>, page: i64, limit: i64) -> PaginatedResponse<T> {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    PaginatedResponse {
        data: rows,
        cursor: (has_more && page < MAX_PAGE).then(|| (page + 1).to_string()),
        total: None,
    }
}

// ─── Users ─────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminUser {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub created_at: String,
    pub disabled_at: Option<String>,
    /// Recipes the user owns.
    pub recipe_count: i64,
    /// Groups the user owns or is a member of.
    pub group_count: i64,
    pub is_admin: bool,
}

#[derive(QueryableByName)]
struct UserRow {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Text)]
    email: String,
    #[diesel(sql_type = Timestamptz)]
    created_at: DateTime<Utc>,
    #[diesel(sql_type = Nullable<Timestamptz>)]
    disabled_at: Option<DateTime<Utc>>,
    #[diesel(sql_type = BigInt)]
    recipe_count: i64,
    #[diesel(sql_type = BigInt)]
    group_count: i64,
}

const USER_SELECT: &str = "SELECT u.id, u.name, u.email::text AS email, u.created_at, u.disabled_at, \
     (SELECT count(*) FROM recipes r WHERE r.owner_id = u.id) AS recipe_count, \
     (SELECT count(*) FROM groups g WHERE g.owner_id = u.id \
        OR EXISTS (SELECT 1 FROM group_members m WHERE m.group_id = g.id AND m.user_id = u.id)) \
        AS group_count \
     FROM users u";

fn to_admin_user(state: &AppState, row: UserRow) -> AdminUser {
    AdminUser {
        is_admin: is_admin_email(&state.admin_emails, &row.email),
        id: row.id,
        name: row.name,
        email: row.email,
        created_at: row.created_at.to_rfc3339(),
        disabled_at: row.disabled_at.map(|t| t.to_rfc3339()),
        recipe_count: row.recipe_count,
        group_count: row.group_count,
    }
}

async fn load_user(
    state: &AppState,
    conn: &mut AsyncPgConnection,
    u_id: i64,
) -> Result<AdminUser, AppError> {
    let row = diesel::sql_query(format!("{USER_SELECT} WHERE u.id = $1"))
        .bind::<BigInt, _>(u_id)
        .get_result::<UserRow>(conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("User not found".into()))?;
    Ok(to_admin_user(state, row))
}

/// Locks the user row (concurrent admin changes apply one after the other);
/// 404 for an unknown id.
async fn lock_user(conn: &mut AsyncPgConnection, u_id: i64) -> Result<(), AppError> {
    users::table
        .filter(users::id.eq(u_id))
        .select(users::id)
        .for_no_key_update()
        .first::<i64>(conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("User not found".into()))?;
    Ok(())
}

/// Users by id, `q` matching name or email (case-insensitive substring).
async fn list_users(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<PaginatedResponse<AdminUser>>, AppError> {
    let (page, limit, pattern) = query.parts();
    let mut conn = state.pool.get().await?;
    let rows = diesel::sql_query(format!(
        "{USER_SELECT} WHERE u.name ILIKE $1 OR u.email::text ILIKE $1 \
         ORDER BY u.id LIMIT $2 OFFSET $3"
    ))
    .bind::<Text, _>(pattern)
    .bind::<BigInt, _>(limit + 1)
    .bind::<BigInt, _>((page - 1) * limit)
    .load::<UserRow>(&mut conn)
    .await?;
    let rows = rows
        .into_iter()
        .map(|row| to_admin_user(&state, row))
        .collect();
    Ok(Json(page_of(rows, page, limit)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminUserUpdate {
    pub name: Option<String>,
    pub email: Option<String>,
}

/// Same validation as `PATCH /users/me`; an email in use is 409. No password
/// needed, and the user's sessions stay.
async fn update_user(
    State(state): State<AppState>,
    Path(u_id): Path<i64>,
    Json(payload): Json<AdminUserUpdate>,
) -> Result<Json<AdminUser>, AppError> {
    let name = payload.name.map(|n| n.trim().to_string());
    let email = payload.email.map(|e| e.trim().to_string());
    if let Some(name) = &name {
        validation::validate_user_name(name)?;
    }
    if let Some(email) = &email {
        validation::validate_email(email)?;
    }
    let mut conn = state.pool.get().await?;
    let st = state.clone();
    let user = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_user(conn, u_id).await?;
            if let Some(name) = name {
                diesel::update(users::table.filter(users::id.eq(u_id)))
                    .set(users::name.eq(name))
                    .execute(conn)
                    .await?;
            }
            if let Some(email) = email {
                let taken: bool = diesel::select(diesel::dsl::exists(
                    users::table
                        .filter(users::id.ne(u_id))
                        .filter(users::email.eq(&email)),
                ))
                .get_result(conn)
                .await?;
                if taken {
                    return Err(AppError::Conflict("email is already in use".into()));
                }
                diesel::update(users::table.filter(users::id.eq(u_id)))
                    .set(users::email.eq(email))
                    .execute(conn)
                    .await?;
            }
            load_user(&st, conn, u_id).await
        })
        .await?;
    Ok(Json(user))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemporaryPassword {
    pub temporary_password: String,
}

/// Sets a random 20-character password, shown only in this response, and
/// ends every session of the user.
async fn reset_password(
    State(state): State<AppState>,
    Path(u_id): Path<i64>,
) -> Result<Json<TemporaryPassword>, AppError> {
    let password = format!("{}{}", invites::generate_code(), invites::generate_code());
    let hash = auth::hash_password_async(password.clone())
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("hash: {e}")))?;
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        lock_user(conn, u_id).await?;
        diesel::update(users::table.filter(users::id.eq(u_id)))
            .set(users::password_hash.eq(hash))
            .execute(conn)
            .await?;
        revoke_all_sessions(conn, u_id).await
    })
    .await?;
    Ok(Json(TemporaryPassword {
        temporary_password: password,
    }))
}

/// Disables the account and ends its sessions; running access tokens are
/// rejected by the auth middleware. The user's data stays. Disabling oneself
/// is 422; disabling a disabled account keeps its first `disabledAt`.
async fn disable_user(
    State(state): State<AppState>,
    Extension(admin_id): Extension<i64>,
    Path(u_id): Path<i64>,
) -> Result<Json<AdminUser>, AppError> {
    if u_id == admin_id {
        return Err(AppError::Unprocessable(
            "admins cannot disable themselves".into(),
        ));
    }
    let mut conn = state.pool.get().await?;
    let st = state.clone();
    let user = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_user(conn, u_id).await?;
            diesel::update(
                users::table
                    .filter(users::id.eq(u_id))
                    .filter(users::disabled_at.is_null()),
            )
            .set(users::disabled_at.eq(Utc::now()))
            .execute(conn)
            .await?;
            revoke_all_sessions(conn, u_id).await?;
            load_user(&st, conn, u_id).await
        })
        .await?;
    Ok(Json(user))
}

async fn enable_user(
    State(state): State<AppState>,
    Path(u_id): Path<i64>,
) -> Result<Json<AdminUser>, AppError> {
    let mut conn = state.pool.get().await?;
    let st = state.clone();
    let user = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_user(conn, u_id).await?;
            diesel::update(users::table.filter(users::id.eq(u_id)))
                .set(users::disabled_at.eq(None::<DateTime<Utc>>))
                .execute(conn)
                .await?;
            load_user(&st, conn, u_id).await
        })
        .await?;
    Ok(Json(user))
}

// ─── Groups ────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminGroup {
    pub id: i64,
    pub name: String,
    pub owner_id: i64,
    /// Without the owner, as in `GET /groups`.
    pub member_ids: Vec<i64>,
    /// Recipes shared with the group.
    pub recipe_count: i64,
}

async fn admin_groups(
    conn: &mut AsyncPgConnection,
    rows: Vec<(i64, String, i64)>,
) -> Result<Vec<AdminGroup>, AppError> {
    let ids: Vec<i64> = rows.iter().map(|r| r.0).collect();
    let mut members = members_of(conn, &ids).await?;
    let counts: Vec<(i64, i64)> = recipe_groups::table
        .filter(recipe_groups::group_id.eq_any(&ids))
        .group_by(recipe_groups::group_id)
        .select((recipe_groups::group_id, diesel::dsl::count_star()))
        .load(conn)
        .await?;
    let counts: std::collections::HashMap<i64, i64> = counts.into_iter().collect();
    Ok(rows
        .into_iter()
        .map(|(id, name, owner_id)| AdminGroup {
            member_ids: members.remove(&id).unwrap_or_default(),
            recipe_count: counts.get(&id).copied().unwrap_or(0),
            id,
            name,
            owner_id,
        })
        .collect())
}

async fn load_group(conn: &mut AsyncPgConnection, g_id: i64) -> Result<AdminGroup, AppError> {
    let row: (i64, String, i64) = groups::table
        .filter(groups::id.eq(g_id))
        .select((groups::id, groups::name, groups::owner_id))
        .first(conn)
        .await?;
    Ok(admin_groups(conn, vec![row]).await?.remove(0))
}

/// Locks the group row and returns its owner; 404 for an unknown group.
async fn lock_group(conn: &mut AsyncPgConnection, g_id: i64) -> Result<i64, AppError> {
    groups::table
        .filter(groups::id.eq(g_id))
        .select(groups::owner_id)
        .for_no_key_update()
        .first(conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("Group not found".into()))
}

/// Groups by name (case-insensitive) and id, `q` matching the name.
async fn list_groups(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<PaginatedResponse<AdminGroup>>, AppError> {
    let (page, limit, pattern) = query.parts();
    let mut conn = state.pool.get().await?;
    let rows: Vec<(i64, String, i64)> = groups::table
        .filter(groups::name.ilike(pattern))
        .order((
            diesel::dsl::sql::<Text>("lower(groups.name)").asc(),
            groups::id.asc(),
        ))
        .select((groups::id, groups::name, groups::owner_id))
        .limit(limit + 1)
        .offset((page - 1) * limit)
        .load(&mut conn)
        .await?;
    let groups = admin_groups(&mut conn, rows).await?;
    Ok(Json(page_of(groups, page, limit)))
}

#[derive(Debug, Deserialize)]
pub struct RenameGroup {
    pub name: String,
}

async fn rename_group(
    State(state): State<AppState>,
    Path(g_id): Path<i64>,
    Json(payload): Json<RenameGroup>,
) -> Result<Json<AdminGroup>, AppError> {
    let mut conn = state.pool.get().await?;
    let group = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_group(conn, g_id).await?;
            let name = normalize_name(&payload.name)?;
            diesel::update(groups::table.filter(groups::id.eq(g_id)))
                .set(groups::name.eq(name))
                .execute(conn)
                .await?;
            load_group(conn, g_id).await
        })
        .await?;
    Ok(Json(group))
}

/// Deletes the group; its recipe shares go with it (CASCADE).
async fn delete_group(
    State(state): State<AppState>,
    Path(g_id): Path<i64>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    let deleted = conn
        .transaction::<_, AppError, _>(async move |conn| {
            category_sharing::lock_categories_with_group(conn, g_id).await?;
            Ok(diesel::delete(groups::table.filter(groups::id.eq(g_id)))
                .execute(conn)
                .await?)
        })
        .await?;
    if deleted == 0 {
        return Err(AppError::NotFound("Group not found".into()));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetGroupMembers {
    pub user_ids: Vec<i64>,
}

/// Replaces the members with the rules of `PUT /groups/{id}`: at most
/// [`MAX_GROUP_MEMBERS`], known users, not the owner (who always stays owner).
async fn set_group_members(
    State(state): State<AppState>,
    Path(g_id): Path<i64>,
    Json(payload): Json<SetGroupMembers>,
) -> Result<Json<AdminGroup>, AppError> {
    let mut conn = state.pool.get().await?;
    let group = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let owner = lock_group(conn, g_id).await?;
            let members =
                normalize_user_ids(conn, payload.user_ids, owner, MAX_GROUP_MEMBERS, "userIds")
                    .await?;
            replace_members(conn, g_id, &members).await?;
            load_group(conn, g_id).await
        })
        .await?;
    Ok(Json(group))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetGroupOwner {
    pub user_id: i64,
}

/// Makes a member the owner; the previous owner becomes a member. A user who
/// is not a member (or already the owner) is 422.
async fn set_group_owner(
    State(state): State<AppState>,
    Path(g_id): Path<i64>,
    Json(payload): Json<SetGroupOwner>,
) -> Result<Json<AdminGroup>, AppError> {
    let target = payload.user_id;
    let mut conn = state.pool.get().await?;
    let group = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let owner = lock_group(conn, g_id).await?;
            let removed: Option<DateTime<Utc>> = diesel::delete(
                group_members::table
                    .filter(group_members::group_id.eq(g_id))
                    .filter(group_members::user_id.eq(target)),
            )
            .returning(group_members::added_at)
            .get_result(conn)
            .await
            .optional()?;
            let Some(target_since) = removed else {
                return Err(AppError::Unprocessable(
                    "userId: the new owner must be a member of the group".into(),
                ));
            };
            diesel::update(groups::table.filter(groups::id.eq(g_id)))
                .set(groups::owner_id.eq(target))
                .execute(conn)
                .await?;
            // The old owner's access through the group's recipe and category
            // shares counted from each share (`recipe_access`); as a member it counts
            // from the later of share and joining. Joining no later than the
            // earliest share keeps their `myAccessSince` as it was.
            diesel::sql_query(
                "INSERT INTO group_members (group_id, user_id, added_at) \
                 SELECT $1, $2, LEAST($3, \
                     (SELECT min(added_at) FROM recipe_groups WHERE group_id = $1), \
                     (SELECT min(added_at) FROM user_category_groups WHERE group_id = $1))",
            )
            .bind::<BigInt, _>(g_id)
            .bind::<BigInt, _>(owner)
            .bind::<Timestamptz, _>(target_since)
            .execute(conn)
            .await?;
            load_group(conn, g_id).await
        })
        .await?;
    Ok(Json(group))
}

// ─── Invites ───────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminInvite {
    pub code: String,
    pub note: Option<String>,
    pub created_at: String,
    /// Id of the user who redeemed the code; `null` while unused or after
    /// that user was deleted.
    pub used_by: Option<i64>,
    pub used_at: Option<String>,
}

impl From<invites::InviteStatus> for AdminInvite {
    fn from(i: invites::InviteStatus) -> Self {
        Self {
            code: i.code,
            note: i.note,
            created_at: i.created_at.to_rfc3339(),
            used_by: i.used_by_id,
            used_at: i.used_at.map(|t| t.to_rfc3339()),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct InviteList {
    pub data: Vec<AdminInvite>,
}

/// All codes, oldest first (as `invite list`).
async fn list_invites(State(state): State<AppState>) -> Result<Json<InviteList>, AppError> {
    let mut conn = state.pool.get().await?;
    let data = invites::list_codes(&mut conn)
        .await?
        .into_iter()
        .map(AdminInvite::from)
        .collect();
    Ok(Json(InviteList { data }))
}

#[derive(Debug, Deserialize)]
pub struct CreateInvites {
    pub count: i64,
    pub note: Option<String>,
}

/// Creates `count` (1–20) codes with the function behind `invite create`.
async fn create_invites(
    State(state): State<AppState>,
    Json(payload): Json<CreateInvites>,
) -> Result<(StatusCode, Json<InviteList>), AppError> {
    let count = usize::try_from(payload.count)
        .ok()
        .filter(|n| (1..=MAX_INVITES_PER_REQUEST).contains(n))
        .ok_or_else(|| {
            AppError::Unprocessable(format!(
                "count must be between 1 and {MAX_INVITES_PER_REQUEST}"
            ))
        })?;
    let note = payload
        .note
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty());
    validation::check_opt_max_chars("note", note.as_deref(), MAX_INVITE_NOTE_CHARS)?;

    let mut conn = state.pool.get().await?;
    let codes = invites::create_codes(&mut conn, count, note.as_deref()).await?;
    let rows: Vec<(String, Option<String>, DateTime<Utc>)> = invite_codes::table
        .filter(invite_codes::code.eq_any(&codes))
        .select((
            invite_codes::code,
            invite_codes::note,
            invite_codes::created_at,
        ))
        .load(&mut conn)
        .await?;
    // In the order they were created.
    let mut data: Vec<AdminInvite> = rows
        .into_iter()
        .map(|(code, note, created_at)| AdminInvite {
            code,
            note,
            created_at: created_at.to_rfc3339(),
            used_by: None,
            used_at: None,
        })
        .collect();
    data.sort_by_key(|i| codes.iter().position(|c| *c == i.code));
    Ok((StatusCode::CREATED, Json(InviteList { data })))
}

/// Deletes an unused code (any case, surrounding whitespace ignored); a used
/// one is 409, an unknown one 404.
async fn delete_invite(
    State(state): State<AppState>,
    Path(code): Path<String>,
) -> Result<StatusCode, AppError> {
    let code = invites::normalize_code(&code);
    let mut conn = state.pool.get().await?;
    let deleted = diesel::delete(
        invite_codes::table
            .filter(invite_codes::code.eq(&code))
            .filter(invite_codes::used_at.is_null()),
    )
    .execute(&mut conn)
    .await?;
    if deleted == 1 {
        return Ok(StatusCode::NO_CONTENT);
    }
    let exists: bool = diesel::select(diesel::dsl::exists(
        invite_codes::table.filter(invite_codes::code.eq(&code)),
    ))
    .get_result(&mut conn)
    .await?;
    if exists {
        Err(AppError::Conflict(
            "the invite code was already used".into(),
        ))
    } else {
        Err(AppError::NotFound("Invite code not found".into()))
    }
}
