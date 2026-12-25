//! The recipes of a category (Foodly-FE #884): one at a time by its owner and
//! editors, and as a whole list by the owner, for sorting and for older apps.
use std::collections::{HashMap, HashSet};

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::put,
};
use diesel::prelude::*;
use diesel::sql_types::{Array, BigInt, Bool, Integer};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use super::categories::{fetch_category, lock_as_owner, lock_category};
use crate::models::category::{Category, UpdateCategoryRecipes};
use crate::models::recipe::RecipeRole;
use crate::schema::{recipe_access, recipe_base_access, user_category_recipes};
use crate::{AppState, error::AppError};

/// Most recipes in a category, and most IDs in one request.
const MAX_RECIPE_IDS: usize = 500;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/{id}/recipes", put(update_category_recipes))
        .route(
            "/{id}/recipes/{recipe_id}",
            put(add_recipe).delete(remove_recipe),
        )
}

/// A row of the category, also one that does not count at the moment.
#[derive(Debug, QueryableByName)]
struct StoredRecipe {
    #[diesel(sql_type = BigInt)]
    recipe_id: i64,
    #[diesel(sql_type = BigInt)]
    added_by: i64,
    #[diesel(sql_type = Integer)]
    position: i32,
    /// Its owner sees it in the category.
    #[diesel(sql_type = Bool)]
    counts: bool,
    /// Everyone in the category sees it there.
    #[diesel(sql_type = Bool)]
    passed_on: bool,
}

async fn stored_recipes(
    conn: &mut AsyncPgConnection,
    id: i64,
) -> Result<Vec<StoredRecipe>, AppError> {
    Ok(diesel::sql_query(
        "SELECT ucr.recipe_id, ucr.added_by, ucr.position,
                a.recipe_id IS NOT NULL AS counts, a.rank IS NOT NULL AS passed_on
         FROM user_category_recipes ucr
         LEFT JOIN category_active_recipes a
                ON a.category_id = $1 AND a.recipe_id = ucr.recipe_id
         WHERE ucr.category_id = $1
         ORDER BY ucr.position, ucr.recipe_id",
    )
    .bind::<BigInt, _>(id)
    .load(conn)
    .await?)
}

/// Puts recipes in as added by the user, now. A row that is already there
/// becomes theirs.
async fn put_rows(
    conn: &mut AsyncPgConnection,
    id: i64,
    u_id: i64,
    recipe_ids: &[i64],
    positions: &[i32],
) -> Result<(), AppError> {
    diesel::sql_query(
        "INSERT INTO user_category_recipes (category_id, recipe_id, position, added_by)
         SELECT $1, v.id, v.position, $2 FROM unnest($3::bigint[], $4::int[]) AS v(id, position)
         ON CONFLICT (category_id, recipe_id) DO UPDATE
         SET position = EXCLUDED.position, added_by = EXCLUDED.added_by, added_at = now()",
    )
    .bind::<BigInt, _>(id)
    .bind::<BigInt, _>(u_id)
    .bind::<Array<BigInt>, _>(recipe_ids)
    .bind::<Array<Integer>, _>(positions)
    .execute(conn)
    .await?;
    Ok(())
}

fn check_room(count: usize) -> Result<(), AppError> {
    if count > MAX_RECIPE_IDS {
        return Err(AppError::Unprocessable(format!(
            "a category holds at most {MAX_RECIPE_IDS} recipes"
        )));
    }
    Ok(())
}

/// Adds one recipe at the end. One that is already there stays as it is,
/// unless its row stopped counting: then it is the caller's from now on.
async fn add_recipe(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, r_id)): Path<(i64, i64)>,
) -> Result<Json<Category>, AppError> {
    let mut conn = state.pool.get().await?;
    let category = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let role = lock_category(conn, id, u_id).await?;
            if role == RecipeRole::Viewer {
                return Err(AppError::Forbidden);
            }
            let is_owner = role == RecipeRole::Owner;
            let stored = stored_recipes(conn, id).await?;
            // An editor does not see what only the owner sees, so for them it
            // is not there yet.
            let is_in = |r: &StoredRecipe| if is_owner { r.counts } else { r.passed_on };
            if stored.iter().any(|r| r.recipe_id == r_id && is_in(r)) {
                return fetch_category(conn, id, u_id).await;
            }

            if is_owner {
                if visible_recipes(conn, u_id, &[r_id]).await?.is_empty() {
                    return Err(not_accessible());
                }
            } else {
                // Passing on needs a base role: what someone sees only through
                // a category, this one included, stops there.
                let shareable: bool = diesel::select(diesel::dsl::exists(
                    recipe_base_access::table
                        .filter(recipe_base_access::recipe_id.eq(r_id))
                        .filter(recipe_base_access::user_id.eq(u_id)),
                ))
                .get_result(conn)
                .await?;
                if !shareable {
                    return Err(AppError::Coded(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "RECIPE_NOT_SHAREABLE",
                        "Only a recipe that is yours or shared with you directly or through a \
                         group can be added"
                            .into(),
                    ));
                }
            }
            let others = stored.iter().filter(|r| r.counts && r.recipe_id != r_id);
            check_room(others.count() + 1)?;
            // What only the owner saw so far keeps its place in their list.
            let position = stored
                .iter()
                .find(|r| r.counts && r.recipe_id == r_id)
                .map(|r| r.position)
                .or_else(|| stored.iter().map(|r| r.position + 1).max())
                .unwrap_or(0);
            put_rows(conn, id, u_id, &[r_id], &[position]).await?;
            fetch_category(conn, id, u_id).await
        })
        .await?;
    Ok(Json(category))
}

/// The owner removes every recipe, an editor those they added. 204 also when
/// the recipe is not in the category.
async fn remove_recipe(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, r_id)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        let role = lock_category(conn, id, u_id).await?;
        if role == RecipeRole::Viewer {
            return Err(AppError::Forbidden);
        }
        let stored = stored_recipes(conn, id).await?;
        let Some(row) = stored.iter().find(|r| r.recipe_id == r_id) else {
            return Ok(());
        };
        if role != RecipeRole::Owner && row.added_by != u_id {
            // One the editor does not see is not there for them.
            return if row.passed_on {
                Err(AppError::Forbidden)
            } else {
                Ok(())
            };
        }
        diesel::delete(user_category_recipes::table.find((id, r_id)))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Those of the recipes the user can read.
async fn visible_recipes(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    recipe_ids: &[i64],
) -> Result<HashSet<i64>, AppError> {
    let ids: Vec<i64> = recipe_access::table
        .filter(recipe_access::recipe_id.eq_any(recipe_ids))
        .filter(recipe_access::user_id.eq(u_id))
        .select(recipe_access::recipe_id)
        .load(conn)
        .await?;
    Ok(ids.into_iter().collect())
}

fn not_accessible() -> AppError {
    AppError::Unprocessable("One or more recipes not accessible".into())
}

/// Sets order and content as the owner's list. It only ever removes what the
/// owner added: an older app, or one with an outdated list, does not know the
/// recipes the editors added since. Those go to the end.
async fn update_category_recipes(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateCategoryRecipes>,
) -> Result<Json<Category>, AppError> {
    let ids = payload.recipe_ids;
    if ids.len() > MAX_RECIPE_IDS {
        return Err(AppError::Unprocessable(format!(
            "recipeIds accepts at most {MAX_RECIPE_IDS} entries"
        )));
    }
    let listed: HashSet<i64> = ids.iter().copied().collect();
    if listed.len() != ids.len() {
        return Err(not_accessible());
    }

    let mut conn = state.pool.get().await?;
    let category = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_as_owner(conn, id, u_id).await?;
            let stored = stored_recipes(conn, id).await?;
            let by_id: HashMap<i64, &StoredRecipe> =
                stored.iter().map(|r| (r.recipe_id, r)).collect();

            // A row that stopped counting is taken over if the owner can read
            // the recipe. If not, it stays as it is: it may be in the list
            // because the app has not noticed yet.
            let missing: Vec<i64> = ids
                .iter()
                .copied()
                .filter(|r_id| by_id.get(r_id).is_none_or(|r| !r.counts))
                .collect();
            let visible = visible_recipes(conn, u_id, &missing).await?;
            if missing
                .iter()
                .any(|r_id| !by_id.contains_key(r_id) && !visible.contains(r_id))
            {
                return Err(not_accessible());
            }
            let added: Vec<i64> = missing
                .into_iter()
                .filter(|r_id| visible.contains(r_id))
                .collect();
            let removed: Vec<i64> = stored
                .iter()
                .filter(|r| r.added_by == u_id && !listed.contains(&r.recipe_id))
                .map(|r| r.recipe_id)
                .collect();
            if !added.is_empty() {
                let kept = stored
                    .iter()
                    .filter(|r| r.counts && !removed.contains(&r.recipe_id));
                check_room(kept.count() + added.len())?;
            }

            // Adding and removing each bump the `sync_version` of their recipes
            // in a shared category (036). Locking all of them in id order
            // first keeps two such requests from deadlocking.
            let changed: Vec<i64> = added.iter().chain(&removed).copied().collect();
            diesel::sql_query(
                "SELECT r.id FROM recipes r
                 WHERE r.id = ANY($2)
                   AND (EXISTS (SELECT 1 FROM user_category_members WHERE category_id = $1)
                        OR EXISTS (SELECT 1 FROM user_category_groups WHERE category_id = $1))
                 ORDER BY r.id FOR NO KEY UPDATE OF r",
            )
            .bind::<BigInt, _>(id)
            .bind::<Array<BigInt>, _>(&changed)
            .execute(conn)
            .await?;

            let order: Vec<i64> = ids
                .iter()
                .copied()
                .chain(
                    stored
                        .iter()
                        .filter(|r| r.added_by != u_id && !listed.contains(&r.recipe_id))
                        .map(|r| r.recipe_id),
                )
                .collect();
            let positions: Vec<i32> = (0..order.len() as i32).collect();
            if !removed.is_empty() {
                diesel::delete(user_category_recipes::table)
                    .filter(user_category_recipes::category_id.eq(id))
                    .filter(user_category_recipes::recipe_id.eq_any(&removed))
                    .execute(conn)
                    .await?;
            }
            if !added.is_empty() {
                put_rows(conn, id, u_id, &added, &vec![0; added.len()]).await?;
            }
            // Only the differences: who added a recipe and when stays.
            diesel::sql_query(
                "UPDATE user_category_recipes ucr SET position = v.position
                 FROM unnest($2::bigint[], $3::int[]) AS v(id, position)
                 WHERE ucr.category_id = $1 AND ucr.recipe_id = v.id
                   AND ucr.position <> v.position",
            )
            .bind::<BigInt, _>(id)
            .bind::<Array<BigInt>, _>(&order)
            .bind::<Array<Integer>, _>(&positions)
            .execute(conn)
            .await?;

            fetch_category(conn, id, u_id).await
        })
        .await?;
    Ok(Json(category))
}
