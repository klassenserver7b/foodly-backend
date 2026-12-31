//! Sharing a category with people and groups (Foodly-FE #871). Only the owner
//! shares it, people and groups are set one at a time: a list sent as a whole
//! would throw out whoever joined while the dialog was open. What the roles
//! give on the recipes in it is decided by the views of migration 036.
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, get, put},
};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::{BigInt, Integer, Nullable};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use super::categories::{
    NEXT_POSITION, category_role, fetch_category, lock_as_owner, lock_category,
};
use crate::models::category::{
    Category, CategoryGroup, CategoryMember, CategoryMembers, SetCategoryRole, ShareRole,
};
use crate::models::group::TransferOwnership;
use crate::models::recipe::RecipeRole;
use crate::schema::{groups, user_categories, user_category_groups, user_category_members};
use crate::{AppState, error::AppError};

/// Most people, and most groups, a category can be shared with.
pub const MAX_CATEGORY_SHARES: i64 = 100;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/{id}/owner", put(transfer_ownership))
        .route("/{id}/members", get(get_members))
        .route("/{id}/members/me", delete(leave_category))
        .route(
            "/{id}/members/{user_id}",
            put(set_member).delete(remove_member),
        )
        .route(
            "/{id}/groups/{group_id}",
            put(set_group).delete(remove_group),
        )
}

async fn get_members(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
) -> Result<Json<CategoryMembers>, AppError> {
    let mut conn = state.pool.get().await?;
    category_role(&mut conn, id, u_id).await?;
    Ok(Json(load_members(&mut conn, id).await?))
}

async fn load_members(conn: &mut AsyncPgConnection, id: i64) -> Result<CategoryMembers, AppError> {
    let owner: i64 = user_categories::table
        .find(id)
        .select(user_categories::user_id)
        .first(conn)
        .await?;
    let members: Vec<(i64, String, DateTime<Utc>)> = user_category_members::table
        .filter(user_category_members::category_id.eq(id))
        .order(user_category_members::user_id.asc())
        .select((
            user_category_members::user_id,
            user_category_members::role,
            user_category_members::added_at,
        ))
        .load(conn)
        .await?;
    let groups: Vec<(i64, String, String, DateTime<Utc>)> = user_category_groups::table
        .inner_join(groups::table.on(groups::id.eq(user_category_groups::group_id)))
        .filter(user_category_groups::category_id.eq(id))
        .order(user_category_groups::group_id.asc())
        .select((
            user_category_groups::group_id,
            groups::name,
            user_category_groups::role,
            user_category_groups::added_at,
        ))
        .load(conn)
        .await?;
    Ok(CategoryMembers {
        owner,
        members: members
            .into_iter()
            .map(|(user_id, role, added_at)| CategoryMember {
                user_id,
                role,
                added_at: added_at.to_rfc3339(),
            })
            .collect(),
        groups: groups
            .into_iter()
            .map(|(group_id, name, role, added_at)| CategoryGroup {
                group_id,
                name,
                role,
                added_at: added_at.to_rfc3339(),
            })
            .collect(),
    })
}

async fn set_member(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, target)): Path<(i64, i64)>,
    Json(payload): Json<SetCategoryRole>,
) -> Result<Json<CategoryMembers>, AppError> {
    let mut conn = state.pool.get().await?;
    let members = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_as_owner(conn, id, u_id).await?;
            if target == u_id {
                return Err(AppError::Unprocessable(
                    "the owner cannot be a member of their own category".into(),
                ));
            }
            put_member(conn, id, target, payload.role).await?;
            load_members(conn, id).await
        })
        .await?;
    Ok(Json(members))
}

/// Adds a person or changes their role, which keeps `added_at`. The caller
/// holds the lock on the category; 422 for an unknown user or a full list.
pub(super) async fn put_member(
    conn: &mut AsyncPgConnection,
    id: i64,
    target: i64,
    role: ShareRole,
) -> Result<(), AppError> {
    let updated = diesel::update(
        user_category_members::table
            .filter(user_category_members::category_id.eq(id))
            .filter(user_category_members::user_id.eq(target)),
    )
    .set(user_category_members::role.eq(role.as_db()))
    .execute(conn)
    .await?;
    if updated > 0 {
        return Ok(());
    }
    let count: i64 = user_category_members::table
        .filter(user_category_members::category_id.eq(id))
        .count()
        .get_result(conn)
        .await?;
    check_room(count, "people")?;
    diesel::insert_into(user_category_members::table)
        .values((
            user_category_members::category_id.eq(id),
            user_category_members::user_id.eq(target),
            user_category_members::role.eq(role.as_db()),
        ))
        .execute(conn)
        .await?;
    Ok(())
}

/// Locks the categories a recipe of the user is in, before deleting it. Every
/// other change locks the category first and then its recipes; the cascade
/// would do it the other way round and could deadlock with one.
pub async fn lock_categories_with_recipe(
    conn: &mut AsyncPgConnection,
    r_id: i64,
    owner: i64,
) -> Result<(), AppError> {
    diesel::sql_query(
        "SELECT lock_categories(ARRAY(
             SELECT ucr.category_id FROM user_category_recipes ucr JOIN recipes r ON r.id = ucr.recipe_id
             WHERE r.id = $1 AND r.owner_id = $2))",
    )
    .bind::<BigInt, _>(r_id)
    .bind::<BigInt, _>(owner)
    .execute(conn)
    .await?;
    Ok(())
}

/// Like [`lock_categories_with_recipe`], before deleting a group.
pub async fn lock_categories_with_group(
    conn: &mut AsyncPgConnection,
    g_id: i64,
) -> Result<(), AppError> {
    diesel::sql_query(
        "SELECT lock_categories(ARRAY(
             SELECT category_id FROM user_category_groups WHERE group_id = $1))",
    )
    .bind::<BigInt, _>(g_id)
    .execute(conn)
    .await?;
    Ok(())
}

fn check_room(count: i64, what: &str) -> Result<(), AppError> {
    if count >= MAX_CATEGORY_SHARES {
        return Err(AppError::Unprocessable(format!(
            "a category is shared with at most {MAX_CATEGORY_SHARES} {what}"
        )));
    }
    Ok(())
}

/// 204 also when the category was not shared with this person.
async fn remove_member(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, target)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        lock_as_owner(conn, id, u_id).await?;
        delete_member(conn, id, target).await?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_member(
    conn: &mut AsyncPgConnection,
    id: i64,
    target: i64,
) -> Result<usize, AppError> {
    Ok(diesel::delete(
        user_category_members::table
            .filter(user_category_members::category_id.eq(id))
            .filter(user_category_members::user_id.eq(target)),
    )
    .execute(conn)
    .await?)
}

/// A participant leaves. Access through a group ends only by leaving the group
/// (409), and the owner cannot leave at all.
async fn leave_category(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        if lock_category(conn, id, u_id).await? == RecipeRole::Owner {
            return Err(AppError::Conflict(
                "The owner cannot leave the category, only transfer or delete it".into(),
            ));
        }
        if delete_member(conn, id, u_id).await? == 0 {
            return Err(AppError::Coded(
                StatusCode::CONFLICT,
                "ACCESS_VIA_GROUP",
                "Access comes from a group; leave the group instead".into(),
            ));
        }
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Shares with a group the owner can see (owns or belongs to). One that is
/// already there may be sent again in its role, also after the owner left it.
async fn set_group(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, g_id)): Path<(i64, i64)>,
    Json(payload): Json<SetCategoryRole>,
) -> Result<Json<CategoryMembers>, AppError> {
    let mut conn = state.pool.get().await?;
    let members = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_as_owner(conn, id, u_id).await?;
            let role = payload.role.as_db();
            let current: Option<String> = user_category_groups::table
                .find((id, g_id))
                .select(user_category_groups::role)
                .first(conn)
                .await
                .optional()?;
            if current.as_deref() == Some(role) {
                return load_members(conn, id).await;
            }
            match super::groups::visible_group(conn, g_id, u_id).await {
                Err(AppError::NotFound(_)) => {
                    return Err(AppError::Unprocessable(
                        "the group does not exist or is not visible".into(),
                    ));
                }
                other => other?,
            };
            if current.is_none() {
                let count: i64 = user_category_groups::table
                    .filter(user_category_groups::category_id.eq(id))
                    .count()
                    .get_result(conn)
                    .await?;
                check_room(count, "groups")?;
            }
            diesel::insert_into(user_category_groups::table)
                .values((
                    user_category_groups::category_id.eq(id),
                    user_category_groups::group_id.eq(g_id),
                    user_category_groups::role.eq(role),
                ))
                .on_conflict((
                    user_category_groups::category_id,
                    user_category_groups::group_id,
                ))
                .do_update()
                .set(user_category_groups::role.eq(role))
                .execute(conn)
                .await?;
            load_members(conn, id).await
        })
        .await?;
    Ok(Json(members))
}

/// 204 also when the category was not shared with this group.
async fn remove_group(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, g_id)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        lock_as_owner(conn, id, u_id).await?;
        diesel::delete(user_category_groups::table.find((id, g_id)))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Makes a direct editor the owner, the previous owner becomes an editor. Both
/// keep the category at its place in their own list. The recipes stay, with
/// who added them, so the access of everyone stays too.
async fn transfer_ownership(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<TransferOwnership>,
) -> Result<Json<Category>, AppError> {
    #[derive(QueryableByName)]
    struct Position {
        #[diesel(sql_type = Integer)]
        sort_order: i32,
    }

    let target = payload.user_id;
    let mut conn = state.pool.get().await?;
    let category = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_as_owner(conn, id, u_id).await?;
            // The target's shared categories without a position all come last
            // and follow each other by id. Writing that down first keeps this
            // one between the others.
            diesel::sql_query(format!(
                "INSERT INTO user_category_positions (user_id, category_id, sort_order)
                 SELECT $1, a.category_id,
                        {NEXT_POSITION} + (row_number() OVER (ORDER BY a.category_id))::int - 1
                 FROM category_access a
                 WHERE a.user_id = $1 AND a.role <> 'owner'
                   AND NOT EXISTS (SELECT 1 FROM user_category_positions p
                                   WHERE p.user_id = $1 AND p.category_id = a.category_id)
                 ON CONFLICT (user_id, category_id) DO NOTHING"
            ))
            .bind::<BigInt, _>(target)
            .execute(conn)
            .await?;
            // Taking the target out of the members doubles as the editor check.
            let removed = diesel::delete(
                user_category_members::table
                    .find((id, target))
                    .filter(user_category_members::role.eq(ShareRole::Editor.as_db())),
            )
            .execute(conn)
            .await?;
            if removed == 0 {
                return Err(AppError::Unprocessable(
                    "userId: only an editor of the category can become its owner".into(),
                ));
            }

            let new_position: Position = diesel::sql_query(
                "DELETE FROM user_category_positions WHERE user_id = $1 AND category_id = $2
                 RETURNING sort_order",
            )
            .bind::<BigInt, _>(target)
            .bind::<BigInt, _>(id)
            .get_result(conn)
            .await?;
            let old_position: Option<i32> = user_categories::table
                .find(id)
                .select(user_categories::sort_order)
                .first(conn)
                .await?;

            diesel::update(user_categories::table.find(id))
                .set((
                    user_categories::user_id.eq(target),
                    user_categories::sort_order.eq(new_position.sort_order),
                ))
                .execute(conn)
                .await?;
            diesel::sql_query(
                "INSERT INTO user_category_positions (user_id, category_id, sort_order)
                 VALUES ($1, $2, COALESCE($3, 0))
                 ON CONFLICT (user_id, category_id) DO UPDATE SET sort_order = EXCLUDED.sort_order",
            )
            .bind::<BigInt, _>(u_id)
            .bind::<BigInt, _>(id)
            .bind::<Nullable<Integer>, _>(old_position)
            .execute(conn)
            .await?;
            // As the owner, the access to what others added counted from each
            // recipe; as a member it counts from the later of recipe and
            // joining. Joining no later than the first recipe keeps it.
            diesel::sql_query(
                "INSERT INTO user_category_members (category_id, user_id, role, added_at)
                 SELECT $1, $2, 'editor', LEAST(now(), (
                     SELECT min(added_at) FROM user_category_recipes WHERE category_id = $1))",
            )
            .bind::<BigInt, _>(id)
            .bind::<BigInt, _>(u_id)
            .execute(conn)
            .await?;
            fetch_category(conn, id, u_id).await
        })
        .await?;
    Ok(Json(category))
}
