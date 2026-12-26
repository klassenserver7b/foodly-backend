//! Groups: a list of people a recipe can be shared with (Foodly-FE #598).
//! Owner and members see it; only the owner changes or deletes it, a member
//! can only leave. Others get 404 here, so these routes don't confirm group
//! ids; a recipe's `editorGroups`/`viewerGroups` show its shares' ids to
//! everyone with access to the recipe.
use std::collections::{HashMap, HashSet};

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, get},
};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use crate::api::rest::category_sharing;
use crate::api::rest::meal_plan::Plan;
use crate::api::rest::meal_slots::create_default_slots;
use crate::models::group::{CreateGroup, Group, GroupList, UpdateGroup};
use crate::schema::{group_members, groups, users};
use crate::{AppState, error::AppError};

pub const MAX_GROUP_NAME_CHARS: usize = 60;
pub const MAX_GROUP_MEMBERS: usize = 50;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_groups).post(create_group))
        .route(
            "/{id}",
            get(get_group).put(update_group).delete(delete_group),
        )
        .route("/{id}/members/me", delete(leave_group))
}

/// Dedupes `ids` (first occurrence wins) and rejects with 422: more than `max`
/// distinct ids, the `owner` in the list, or ids that are no user.
pub(crate) async fn normalize_user_ids(
    conn: &mut AsyncPgConnection,
    ids: Vec<i64>,
    owner: i64,
    max: usize,
    field: &str,
) -> Result<Vec<i64>, AppError> {
    let mut seen = HashSet::new();
    let ids: Vec<i64> = ids.into_iter().filter(|id| seen.insert(*id)).collect();
    if ids.len() > max {
        return Err(AppError::Unprocessable(format!(
            "{field} accepts at most {max} entries"
        )));
    }
    if ids.contains(&owner) {
        return Err(AppError::Unprocessable(format!(
            "{field} must not contain the owner"
        )));
    }
    if !ids.is_empty() {
        let known: i64 = users::table
            .filter(users::id.eq_any(&ids))
            .count()
            .get_result(conn)
            .await?;
        if known != ids.len() as i64 {
            return Err(AppError::Unprocessable(format!(
                "{field} contains unknown users"
            )));
        }
    }
    Ok(ids)
}

pub(crate) fn normalize_name(name: &str) -> Result<String, AppError> {
    let name = name.trim();
    let len = name.chars().count();
    if len == 0 || len > MAX_GROUP_NAME_CHARS {
        return Err(AppError::Unprocessable(format!(
            "name must be 1 to {MAX_GROUP_NAME_CHARS} characters"
        )));
    }
    Ok(name.to_string())
}

/// `(name, owner)` of a group the user may see; 404 otherwise.
pub(crate) async fn visible_group(
    conn: &mut AsyncPgConnection,
    g_id: i64,
    u_id: i64,
) -> Result<(String, i64), AppError> {
    groups::table
        .filter(groups::id.eq(g_id))
        .filter(
            groups::owner_id.eq(u_id).or(diesel::dsl::exists(
                group_members::table
                    .filter(group_members::group_id.eq(groups::id))
                    .filter(group_members::user_id.eq(u_id)),
            )),
        )
        .select((groups::name, groups::owner_id))
        .first(conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("Group not found".into()))
}

/// Like [`visible_group`], but members get 403. Locks the group row so
/// concurrent updates apply one after the other.
async fn owned_group(conn: &mut AsyncPgConnection, g_id: i64, u_id: i64) -> Result<(), AppError> {
    let (_, owner) = visible_group(conn, g_id, u_id).await?;
    if owner != u_id {
        return Err(AppError::Forbidden);
    }
    groups::table
        .filter(groups::id.eq(g_id))
        .select(groups::id)
        .for_no_key_update()
        .first::<i64>(conn)
        .await?;
    Ok(())
}

pub(crate) async fn members_of(
    conn: &mut AsyncPgConnection,
    g_ids: &[i64],
) -> Result<HashMap<i64, Vec<i64>>, AppError> {
    let mut by_group: HashMap<i64, Vec<i64>> = HashMap::new();
    if g_ids.is_empty() {
        return Ok(by_group);
    }
    let rows: Vec<(i64, i64)> = group_members::table
        .filter(group_members::group_id.eq_any(g_ids))
        .order((group_members::group_id.asc(), group_members::user_id.asc()))
        .select((group_members::group_id, group_members::user_id))
        .load(conn)
        .await?;
    for (g_id, u_id) in rows {
        by_group.entry(g_id).or_default().push(u_id);
    }
    Ok(by_group)
}

async fn fetch_group(
    conn: &mut AsyncPgConnection,
    g_id: i64,
    u_id: i64,
) -> Result<Group, AppError> {
    let (name, owner) = visible_group(conn, g_id, u_id).await?;
    let members = members_of(conn, &[g_id])
        .await?
        .remove(&g_id)
        .unwrap_or_default();
    Ok(Group {
        id: g_id,
        name,
        owner,
        members,
    })
}

/// Sets the member list. Members who stay keep their row and so their
/// `added_at`, which dates their access through the group's recipe shares.
pub(crate) async fn replace_members(
    conn: &mut AsyncPgConnection,
    g_id: i64,
    members: &[i64],
) -> Result<(), AppError> {
    diesel::delete(
        group_members::table
            .filter(group_members::group_id.eq(g_id))
            .filter(diesel::dsl::not(group_members::user_id.eq_any(members))),
    )
    .execute(conn)
    .await?;
    let rows: Vec<_> = members
        .iter()
        .map(|m| {
            (
                group_members::group_id.eq(g_id),
                group_members::user_id.eq(*m),
            )
        })
        .collect();
    diesel::insert_into(group_members::table)
        .values(&rows)
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(())
}

async fn list_groups(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
) -> Result<Json<GroupList>, AppError> {
    let mut conn = state.pool.get().await?;

    let rows: Vec<(i64, String, i64)> = groups::table
        .filter(
            groups::owner_id.eq(u_id).or(diesel::dsl::exists(
                group_members::table
                    .filter(group_members::group_id.eq(groups::id))
                    .filter(group_members::user_id.eq(u_id)),
            )),
        )
        .select((groups::id, groups::name, groups::owner_id))
        .load(&mut conn)
        .await?;

    let ids: Vec<i64> = rows.iter().map(|r| r.0).collect();
    let mut members = members_of(&mut conn, &ids).await?;

    let mut data: Vec<Group> = rows
        .into_iter()
        .map(|(id, name, owner)| Group {
            id,
            name,
            owner,
            members: members.remove(&id).unwrap_or_default(),
        })
        .collect();
    data.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.id.cmp(&b.id))
    });

    Ok(Json(GroupList { data }))
}

async fn get_group(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(g_id): Path<i64>,
) -> Result<Json<Group>, AppError> {
    let mut conn = state.pool.get().await?;
    Ok(Json(fetch_group(&mut conn, g_id, u_id).await?))
}

async fn create_group(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Json(payload): Json<CreateGroup>,
) -> Result<(StatusCode, Json<Group>), AppError> {
    let name = normalize_name(&payload.name)?;
    let mut conn = state.pool.get().await?;

    let group = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let members =
                normalize_user_ids(conn, payload.members, u_id, MAX_GROUP_MEMBERS, "members")
                    .await?;
            let g_id: i64 = diesel::insert_into(groups::table)
                .values((groups::name.eq(name), groups::owner_id.eq(u_id)))
                .returning(groups::id)
                .get_result(conn)
                .await?;
            replace_members(conn, g_id, &members).await?;
            create_default_slots(conn, Plan::Group(g_id)).await?;
            fetch_group(conn, g_id, u_id).await
        })
        .await?;

    Ok((StatusCode::CREATED, Json(group)))
}

async fn update_group(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(g_id): Path<i64>,
    Json(payload): Json<UpdateGroup>,
) -> Result<Json<Group>, AppError> {
    let mut conn = state.pool.get().await?;

    let group = conn
        .transaction::<_, AppError, _>(async move |conn| {
            // Permission first: members get 403 and strangers 404 even for an
            // invalid body.
            owned_group(conn, g_id, u_id).await?;
            let name = payload.name.as_deref().map(normalize_name).transpose()?;
            if let Some(name) = name {
                diesel::update(groups::table.filter(groups::id.eq(g_id)))
                    .set(groups::name.eq(name))
                    .execute(conn)
                    .await?;
            }
            if let Some(members) = payload.members {
                let members =
                    normalize_user_ids(conn, members, u_id, MAX_GROUP_MEMBERS, "members").await?;
                replace_members(conn, g_id, &members).await?;
            }
            fetch_group(conn, g_id, u_id).await
        })
        .await?;

    Ok(Json(group))
}

async fn delete_group(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(g_id): Path<i64>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        category_sharing::lock_categories_with_group(conn, g_id).await?;
        owned_group(conn, g_id, u_id).await?;
        diesel::delete(groups::table.filter(groups::id.eq(g_id)))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A member removes themselves and with that loses the access the group's
/// recipe shares gave them; direct shares stay.
async fn leave_group(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(g_id): Path<i64>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        let (_, owner) = visible_group(conn, g_id, u_id).await?;
        if owner == u_id {
            return Err(AppError::Conflict(
                "The owner cannot leave the group, only delete it".into(),
            ));
        }
        // Wait for a running owner update, so the outcome (204 or 404)
        // reflects the member list after it.
        groups::table
            .filter(groups::id.eq(g_id))
            .select(groups::id)
            .for_no_key_update()
            .first::<i64>(conn)
            .await
            .optional()?;
        let removed = diesel::delete(
            group_members::table
                .filter(group_members::group_id.eq(g_id))
                .filter(group_members::user_id.eq(u_id)),
        )
        .execute(conn)
        .await?;
        // The owner removed us or deleted the group in the meantime.
        if removed == 0 {
            return Err(AppError::NotFound("Group not found".into()));
        }
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
