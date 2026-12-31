//! `PUT /recipes/{id}/editors` and `PUT /recipes/{id}/viewers`: who may change
//! the share lists follows the caller's effective role (Foodly-FE #599,
//! replaces decision F3 a): owner and editors maintain them fully, viewers may
//! only add viewers. Editor and viewer exclude each other; a user moved
//! between the lists keeps their `added_at` (`myAccessSince`).
//! `PUT /recipes/{id}/groups`: shares with groups, one role per group
//! (Foodly-FE #598), same permissions; every current person of a group gets
//! its role.
//! `DELETE /recipes/{id}/members/me`: a direct editor or viewer leaves the share.
//! `PUT /recipes/{id}/owner`: the owner hands the recipe to one of its editors.
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::{Array, BigInt, Text};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use crate::api::rest::groups::normalize_user_ids;
use crate::models::category::RecipeCategoryAccess;
use crate::models::group::{RecipeMembers, SetRecipeGroups, SetRecipeMembers, TransferOwnership};
use crate::models::recipe::{Recipe, RecipeRole};
use crate::schema::{
    recipe_access, recipe_base_access, recipe_editors, recipe_groups, recipe_viewers, recipes,
};
use crate::{AppState, error::AppError};

/// Upper bound per share list.
pub const MAX_SHARE_IDS: usize = 100;

/// A role that can be given to a person, i.e. one of the two share lists.
#[derive(Clone, Copy)]
pub(super) enum Role {
    Editor,
    Viewer,
}

impl Role {
    /// `(target, other)` join tables. Static names only, never user input,
    /// so they can be spliced into the SQL below.
    const fn tables(self) -> (&'static str, &'static str) {
        match self {
            Self::Editor => ("recipe_editors", "recipe_viewers"),
            Self::Viewer => ("recipe_viewers", "recipe_editors"),
        }
    }

    /// The role as stored in `share_invites.role`.
    pub(super) const fn as_db(self) -> &'static str {
        match self {
            Self::Editor => "editor",
            Self::Viewer => "viewer",
        }
    }
}

impl From<Role> for RecipeRole {
    fn from(role: Role) -> Self {
        match role {
            Role::Editor => Self::Editor,
            Role::Viewer => Self::Viewer,
        }
    }
}

pub async fn set_editors(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Json(payload): Json<SetRecipeMembers>,
) -> Result<Json<RecipeMembers>, AppError> {
    set_members(&state, user_id, r_id, payload.user_ids, Role::Editor).await
}

pub async fn set_viewers(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Json(payload): Json<SetRecipeMembers>,
) -> Result<Json<RecipeMembers>, AppError> {
    set_members(&state, user_id, r_id, payload.user_ids, Role::Viewer).await
}

/// Removes the caller from the direct editors and viewers of a recipe. Their
/// notes, ratings and comments stay, as when the owner removes them. Without
/// access the caller gets 404 (other recipe routes answer 403), so a repeated
/// leave looks the same as never having been shared. Access only through a
/// group or a category cannot be left here (409); the caller leaves the group
/// or the category instead.
pub async fn leave_recipe(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(r_id): Path<i64>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;

    conn.transaction::<_, AppError, _>(async move |conn| {
        // Same row lock as `set_members`, so a concurrent PUT moving the
        // caller between the lists cannot re-add them half-way.
        let owner_id: Option<i64> = recipes::table
            .filter(recipes::id.eq(r_id))
            .select(recipes::owner_id)
            .for_no_key_update()
            .first(conn)
            .await
            .optional()?;
        if owner_id == Some(u_id) {
            return Err(AppError::Conflict(
                "The owner cannot leave the recipe, only delete it".into(),
            ));
        }
        let removed = diesel::delete(
            recipe_editors::table
                .filter(recipe_editors::recipe_id.eq(r_id))
                .filter(recipe_editors::user_id.eq(u_id)),
        )
        .execute(conn)
        .await?
            + diesel::delete(
                recipe_viewers::table
                    .filter(recipe_viewers::recipe_id.eq(r_id))
                    .filter(recipe_viewers::user_id.eq(u_id)),
            )
            .execute(conn)
            .await?;
        if removed == 0 {
            let via_group: bool = diesel::select(diesel::dsl::exists(
                recipe_base_access::table
                    .filter(recipe_base_access::recipe_id.eq(r_id))
                    .filter(recipe_base_access::user_id.eq(u_id)),
            ))
            .get_result(conn)
            .await?;
            if via_group {
                return Err(AppError::Conflict(
                    "Access comes from a group; leave the group instead".into(),
                ));
            }
            let via_category: bool = diesel::select(diesel::dsl::exists(
                recipe_access::table
                    .filter(recipe_access::recipe_id.eq(r_id))
                    .filter(recipe_access::user_id.eq(u_id)),
            ))
            .get_result(conn)
            .await?;
            if via_category {
                return Err(AppError::Coded(
                    StatusCode::CONFLICT,
                    "ACCESS_VIA_CATEGORY",
                    "Access comes from a category; leave the category instead".into(),
                ));
            }
            return Err(AppError::NotFound("Recipe not found".into()));
        }
        Ok(())
    })
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

/// `GET /recipes/{id}/access`: the shared categories that pass the recipe on
/// (Foodly-FE #871), for its owner and editors. It says who is behind each one,
/// so access can be ended by taking it from the person who added the recipe,
/// but not the category's name.
pub async fn category_access(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(r_id): Path<i64>,
) -> Result<Json<RecipeCategoryAccess>, AppError> {
    let mut conn = state.pool.get().await?;
    super::helpers::check_can_edit(r_id, u_id, &mut conn).await?;
    let categories = diesel::sql_query(
        "SELECT r.owner_id, r.added_by,
                CASE WHEN bool_or(s.role = 'editor') THEN 'editor' ELSE 'viewer' END AS role,
                (SELECT count(*) FROM category_access a WHERE a.category_id = r.category_id)
                    AS person_count
         FROM recipe_category_shares s
         JOIN category_active_recipes r USING (category_id, recipe_id)
         WHERE s.recipe_id = $1 AND r.recipe_id = $1
         GROUP BY r.category_id, r.owner_id, r.added_by
         ORDER BY r.category_id",
    )
    .bind::<BigInt, _>(r_id)
    .load(&mut conn)
    .await?;
    Ok(Json(RecipeCategoryAccess { categories }))
}

/// Replaces the group shares of a recipe. Same permissions as the user share
/// lists (see [`lock_for_sharing`]). Allowed are groups
/// the caller can see (owner or member); a group already shared with the
/// recipe is also accepted in its current role, so a list read back from the
/// recipe can always be sent again. A group moved between the lists keeps its
/// `added_at`.
pub async fn set_groups(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Json(payload): Json<SetRecipeGroups>,
) -> Result<Json<RecipeMembers>, AppError> {
    let mut conn = state.pool.get().await?;

    let members = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let (_, role) = lock_for_sharing(conn, r_id, u_id).await?;

            let editors = dedupe_group_ids(payload.editors, "editors")?;
            let viewers = dedupe_group_ids(payload.viewers, "viewers")?;
            if let Some(g) = editors.iter().find(|g| viewers.contains(g)) {
                return Err(AppError::Unprocessable(format!(
                    "group {g} is in both editors and viewers"
                )));
            }
            if role == RecipeRole::Viewer {
                let current: Vec<(i64, String)> = recipe_groups::table
                    .filter(recipe_groups::recipe_id.eq(r_id))
                    .select((recipe_groups::group_id, recipe_groups::role))
                    .load(conn)
                    .await?;
                let (old_editors, old_viewers) = super::split_group_roles(current);
                check_viewer_change(&old_editors, &old_viewers, &editors, &viewers)?;
            }
            let ids: Vec<i64> = editors.iter().chain(&viewers).copied().collect();
            let roles: Vec<&str> = editors
                .iter()
                .map(|_| "editor")
                .chain(viewers.iter().map(|_| "viewer"))
                .collect();

            // A group the caller cannot see (e.g. after leaving it) may only
            // stay as it is, so a list read back from the recipe can be sent
            // again. KEY SHARE keeps the groups from being deleted before the
            // insert.
            #[derive(QueryableByName)]
            struct Allowed {
                #[diesel(sql_type = BigInt)]
                n: i64,
            }
            let allowed = diesel::sql_query(
                "SELECT count(*) AS n FROM ( \
                     SELECT g.id FROM groups g \
                     JOIN unnest($1::bigint[], $4::text[]) AS req(id, role) ON req.id = g.id \
                     WHERE g.owner_id = $2 \
                        OR EXISTS (SELECT 1 FROM group_members m \
                                   WHERE m.group_id = g.id AND m.user_id = $2) \
                        OR EXISTS (SELECT 1 FROM recipe_groups rg \
                                   WHERE rg.group_id = g.id AND rg.recipe_id = $3 \
                                     AND rg.role = req.role) \
                     FOR KEY SHARE OF g \
                 ) AS allowed",
            )
            .bind::<Array<BigInt>, _>(&ids)
            .bind::<BigInt, _>(u_id)
            .bind::<BigInt, _>(r_id)
            .bind::<Array<Text>, _>(&roles)
            .get_result::<Allowed>(conn)
            .await?;
            if allowed.n != ids.len() as i64 {
                return Err(AppError::Unprocessable(
                    "groups contains groups that do not exist or are not visible".into(),
                ));
            }

            diesel::sql_query(
                "DELETE FROM recipe_groups WHERE recipe_id = $1 AND NOT (group_id = ANY($2))",
            )
            .bind::<BigInt, _>(r_id)
            .bind::<Array<BigInt>, _>(&ids)
            .execute(conn)
            .await?;
            diesel::sql_query(
                "INSERT INTO recipe_groups (recipe_id, group_id, role) \
                 SELECT $1, g.id, g.role FROM unnest($2::bigint[], $3::text[]) AS g(id, role) \
                 ON CONFLICT (recipe_id, group_id) DO UPDATE SET role = EXCLUDED.role",
            )
            .bind::<BigInt, _>(r_id)
            .bind::<Array<BigInt>, _>(&ids)
            .bind::<Array<Text>, _>(&roles)
            .execute(conn)
            .await?;

            load_members(conn, r_id).await
        })
        .await?;

    Ok(Json(members))
}

/// Dedupes (first occurrence wins) and caps a group id list at [`MAX_SHARE_IDS`].
fn dedupe_group_ids(ids: Vec<i64>, field: &str) -> Result<Vec<i64>, AppError> {
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<i64> = ids.into_iter().filter(|id| seen.insert(*id)).collect();
    if ids.len() > MAX_SHARE_IDS {
        return Err(AppError::Unprocessable(format!(
            "{field} accepts at most {MAX_SHARE_IDS} entries"
        )));
    }
    Ok(ids)
}

/// Locks the recipe row until the transaction ends (two concurrent share
/// requests must not interleave) and returns the owner id and the caller's
/// effective role (Foodly-FE #599): 404 for an unknown recipe, 403 without
/// any role. Owner and editors may then change the share lists freely, a
/// viewer only as [`check_viewer_change`] allows.
pub(super) async fn lock_for_sharing(
    conn: &mut AsyncPgConnection,
    r_id: i64,
    u_id: i64,
) -> Result<(i64, RecipeRole), AppError> {
    recipes::table
        .filter(recipes::id.eq(r_id))
        .select(recipes::id)
        .for_no_key_update()
        .first::<i64>(conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("Recipe not found".into()))?;
    match super::helpers::effective_role(r_id, u_id, conn).await? {
        (owner_id, Some(role)) => Ok((owner_id, role)),
        (_, None) => Err(AppError::Forbidden),
    }
}

/// A viewer may only add viewers: the editor list stays exactly as it is and
/// the new viewer list keeps every current viewer. Moving a current editor
/// into the viewers is a role change and fails the editor check. 403
/// otherwise. Works for user ids and group ids alike.
fn check_viewer_change(
    old_editors: &[i64],
    old_viewers: &[i64],
    new_editors: &[i64],
    new_viewers: &[i64],
) -> Result<(), AppError> {
    use std::collections::HashSet;
    let old_e: HashSet<_> = old_editors.iter().collect();
    let new_e: HashSet<_> = new_editors.iter().collect();
    let new_v: HashSet<_> = new_viewers.iter().collect();
    let editors_unchanged = old_e == new_e && !new_viewers.iter().any(|id| old_e.contains(id));
    let viewers_kept = old_viewers.iter().all(|id| new_v.contains(id));
    if editors_unchanged && viewers_kept {
        Ok(())
    } else {
        Err(AppError::Forbidden)
    }
}

/// Makes a direct editor the owner; the previous owner becomes an editor with
/// `added_at = now()`. Everything attached to the recipe (other shares,
/// ratings, comments, notes, images, per-user categories) stays as it is.
/// Responds with the recipe as `GET /recipes/{id}` shows it to the caller,
/// who is an editor afterwards.
pub async fn transfer_ownership(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Json(payload): Json<TransferOwnership>,
) -> Result<Json<Recipe>, AppError> {
    let target = payload.user_id;
    let mut conn = state.pool.get().await?;

    conn.transaction::<_, AppError, _>(async move |conn| {
        // Same row lock as `set_members`: a concurrent share or second
        // transfer must not see the recipe half-way through the swap.
        let owner_id: i64 = recipes::table
            .filter(recipes::id.eq(r_id))
            .select(recipes::owner_id)
            .for_no_key_update()
            .first(conn)
            .await
            .optional()?
            .ok_or_else(|| AppError::NotFound("Recipe not found".into()))?;
        if owner_id != u_id {
            return Err(AppError::Forbidden);
        }
        if target == owner_id {
            return Err(AppError::Unprocessable(
                "userId: the owner cannot transfer the recipe to themselves".into(),
            ));
        }

        // Taking the target out of the editors doubles as the editor check.
        let removed = diesel::delete(
            recipe_editors::table
                .filter(recipe_editors::recipe_id.eq(r_id))
                .filter(recipe_editors::user_id.eq(target)),
        )
        .execute(conn)
        .await?;
        if removed == 0 {
            return Err(AppError::Unprocessable(
                "userId: only an editor of the recipe can become its owner".into(),
            ));
        }

        diesel::update(recipes::table.filter(recipes::id.eq(r_id)))
            .set(recipes::owner_id.eq(target))
            .execute(conn)
            .await?;
        diesel::insert_into(recipe_editors::table)
            .values((
                recipe_editors::recipe_id.eq(r_id),
                recipe_editors::user_id.eq(owner_id),
            ))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;
    drop(conn);

    super::get_recipe(State(state), Extension(u_id), Path(r_id)).await
}

async fn set_members(
    state: &AppState,
    u_id: i64,
    r_id: i64,
    user_ids: Vec<i64>,
    role: Role,
) -> Result<Json<RecipeMembers>, AppError> {
    let mut conn = state.pool.get().await?;

    let members = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let (owner_id, caller_role) = lock_for_sharing(conn, r_id, u_id).await?;

            // The viewer check runs before the id validation, so a forbidden
            // change answers 403 whatever ids it contains (as `set_groups`).
            if caller_role == RecipeRole::Viewer {
                let current = load_members(conn, r_id).await?;
                let (new_editors, new_viewers) = match role {
                    Role::Editor => (&user_ids, &current.viewers),
                    Role::Viewer => (&current.editors, &user_ids),
                };
                check_viewer_change(&current.editors, &current.viewers, new_editors, new_viewers)?;
            }
            let ids =
                normalize_user_ids(conn, user_ids, owner_id, MAX_SHARE_IDS, "userIds").await?;
            let (target, _) = role.tables();

            diesel::sql_query(format!(
                "DELETE FROM {target} WHERE recipe_id = $1 AND NOT (user_id = ANY($2))"
            ))
            .bind::<BigInt, _>(r_id)
            .bind::<Array<BigInt>, _>(&ids)
            .execute(conn)
            .await?;

            put_into_list(conn, r_id, &ids, role).await?;

            load_members(conn, r_id).await
        })
        .await?;

    Ok(Json(members))
}

/// Puts users into the list of `role` and takes them out of the other one.
/// Users coming over from there carry their `added_at` along; new users get
/// now(); users already in the list keep theirs.
async fn put_into_list(
    conn: &mut AsyncPgConnection,
    r_id: i64,
    ids: &[i64],
    role: Role,
) -> Result<(), AppError> {
    let (target, other) = role.tables();
    diesel::sql_query(format!(
        "WITH moved AS (
             DELETE FROM {other} WHERE recipe_id = $1 AND user_id = ANY($2)
             RETURNING user_id, added_at
         )
         INSERT INTO {target} (recipe_id, user_id, added_at)
         SELECT $1, u.id, COALESCE(moved.added_at, now())
         FROM unnest($2::bigint[]) AS u(id)
         LEFT JOIN moved ON moved.user_id = u.id
         ON CONFLICT (recipe_id, user_id) DO NOTHING"
    ))
    .bind::<BigInt, _>(r_id)
    .bind::<Array<BigInt>, _>(ids)
    .execute(conn)
    .await?;
    Ok(())
}

/// Adds one person who is not in the list of `role` yet; 409 when that list is
/// full. The caller holds the lock on the recipe row and has checked that the
/// person's effective role is lower.
pub(super) async fn add_member(
    conn: &mut AsyncPgConnection,
    r_id: i64,
    u_id: i64,
    role: Role,
) -> Result<(), AppError> {
    let members: i64 = match role {
        Role::Editor => {
            recipe_editors::table
                .filter(recipe_editors::recipe_id.eq(r_id))
                .count()
                .get_result(conn)
                .await?
        }
        Role::Viewer => {
            recipe_viewers::table
                .filter(recipe_viewers::recipe_id.eq(r_id))
                .count()
                .get_result(conn)
                .await?
        }
    };
    if members >= MAX_SHARE_IDS as i64 {
        return Err(AppError::Conflict(format!(
            "the recipe already has {MAX_SHARE_IDS} {}s",
            role.as_db()
        )));
    }
    put_into_list(conn, r_id, &[u_id], role).await
}

async fn load_members(conn: &mut AsyncPgConnection, r_id: i64) -> Result<RecipeMembers, AppError> {
    let editors = recipe_editors::table
        .filter(recipe_editors::recipe_id.eq(r_id))
        .order(recipe_editors::user_id.asc())
        .select(recipe_editors::user_id)
        .load(conn)
        .await?;
    let viewers = recipe_viewers::table
        .filter(recipe_viewers::recipe_id.eq(r_id))
        .order(recipe_viewers::user_id.asc())
        .select(recipe_viewers::user_id)
        .load(conn)
        .await?;
    let groups: Vec<(i64, String)> = recipe_groups::table
        .filter(recipe_groups::recipe_id.eq(r_id))
        .order(recipe_groups::group_id.asc())
        .select((recipe_groups::group_id, recipe_groups::role))
        .load(conn)
        .await?;
    let (editor_groups, viewer_groups) = super::split_group_roles(groups);
    Ok(RecipeMembers {
        editors,
        viewers,
        editor_groups,
        viewer_groups,
    })
}
