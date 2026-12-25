use crate::api::rest::recipes::{MAX_PAGE, PaginatedResponse, PaginationQuery};
use crate::models::category::{
    Category, CategoryOrderPair, CategoryOrderResponse, CreateCategory, ReorderCategories,
    UpdateCategoryRecipes,
};
use crate::{AppState, error::AppError};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    routing::{get, put},
};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use crate::schema::user_categories;
use crate::schema::user_category_recipes;

/// Row shape for the raw access-check count query (`QueryableByName` is
/// required by `diesel::sql_query`, which cannot deserialize into tuples).
#[derive(Debug, QueryableByName)]
struct CountRow {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    count: i64,
}

/// Row shape for the bulk reorder `UPDATE ... RETURNING` query.
#[derive(Debug, QueryableByName)]
struct ReorderedRow {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    id: i64,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    sort_order: i32,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/",
            get(list_categories)
                .layer(axum::middleware::from_fn(
                    crate::api::rest::etag::conditional_get,
                ))
                .post(create_category),
        )
        .route("/order", put(reorder_categories))
        .route("/{id}", put(update_category).delete(delete_category))
        .route("/{id}/recipes", put(update_category_recipes))
}

async fn list_categories(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Query(pagination): Query<PaginationQuery>,
) -> Result<Json<PaginatedResponse<Category>>, AppError> {
    let u_id = user_id;
    let limit = pagination.limit.unwrap_or(20).clamp(1, 100);
    let page = pagination.page.unwrap_or(1).clamp(1, MAX_PAGE);
    let offset = (page - 1) * limit;

    let mut conn = state.pool.get().await?;

    let mut records = user_categories::table
        .filter(user_categories::user_id.eq(u_id))
        .order(user_categories::sort_order.asc())
        .then_order_by(user_categories::id.asc())
        .limit(limit + 1)
        .offset(offset)
        .load::<(
            i64,
            i64,
            String,
            Option<i32>,
            String,
            Option<String>,
            Option<String>,
        )>(&mut conn)
        .await?;

    let has_more = records.len() > limit as usize;
    if has_more {
        records.pop();
    }

    // Load the recipes of every category on this page in one round-trip and
    // group them in memory, instead of one SELECT per category.
    let category_ids: Vec<i64> = records.iter().map(|r| r.0).collect();
    let mut recipes_by_category: std::collections::HashMap<i64, Vec<i64>> =
        std::collections::HashMap::with_capacity(category_ids.len());

    if !category_ids.is_empty() {
        let rows: Vec<(i64, i64)> = user_category_recipes::table
            .filter(user_category_recipes::category_id.eq_any(&category_ids))
            .order_by((
                user_category_recipes::category_id.asc(),
                user_category_recipes::position.asc(),
            ))
            .select((
                user_category_recipes::category_id,
                user_category_recipes::recipe_id,
            ))
            .load(&mut conn)
            .await?;

        for (category_id, recipe_id) in rows {
            recipes_by_category
                .entry(category_id)
                .or_default()
                .push(recipe_id);
        }
    }

    let data = records
        .into_iter()
        .map(|rec| Category {
            id: rec.0,
            user: rec.1,
            name: rec.2.clone(),
            recipes: recipes_by_category.remove(&rec.0).unwrap_or_default(),
            order: rec.3.unwrap_or(0),
            color: rec.4.clone(),
            color_light: rec.5.clone(),
            color_dark: rec.6.clone(),
        })
        .collect();

    // Stop emitting cursors at the page ceiling, otherwise a client following
    // them would be pinned to the last allowed page and loop forever.
    let cursor = if has_more && page < MAX_PAGE {
        Some((page + 1).to_string())
    } else {
        None
    };

    Ok(Json(PaginatedResponse {
        data,
        cursor,
        total: None,
    }))
}

/// Non-empty name and color; name and colors at most
/// [`MAX_TITLE_CHARS`](crate::services::validation::MAX_TITLE_CHARS) characters.
fn validate_category(payload: &CreateCategory) -> Result<(), AppError> {
    use crate::services::validation::{MAX_TITLE_CHARS, check_max_chars, check_opt_max_chars};

    if payload.name.is_empty() {
        return Err(AppError::Unprocessable("Name cannot be empty".into()));
    }
    if payload.color.is_empty() {
        return Err(AppError::Unprocessable("Color cannot be empty".into()));
    }
    check_max_chars("name", &payload.name, MAX_TITLE_CHARS)?;
    check_max_chars("color", &payload.color, MAX_TITLE_CHARS)?;
    check_opt_max_chars(
        "colorLight",
        payload.color_light.as_deref(),
        MAX_TITLE_CHARS,
    )?;
    check_opt_max_chars("colorDark", payload.color_dark.as_deref(), MAX_TITLE_CHARS)
}

async fn create_category(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(payload): Json<CreateCategory>,
) -> Result<Json<Category>, AppError> {
    validate_category(&payload)?;

    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    // Get current max sort_order for this user
    let max_order: Option<i32> = user_categories::table
        .filter(user_categories::user_id.eq(u_id))
        .select(diesel::dsl::max(user_categories::sort_order))
        .first(&mut conn)
        .await?;

    let new_order = max_order.unwrap_or(-1) + 1;

    let rec = diesel::insert_into(user_categories::table)
        .values((
            user_categories::user_id.eq(u_id),
            user_categories::name.eq(payload.name.clone()),
            user_categories::sort_order.eq(new_order),
            user_categories::color.eq(payload.color.clone()),
            user_categories::color_light.eq(payload.color_light.clone()),
            user_categories::color_dark.eq(payload.color_dark.clone()),
        ))
        .returning(user_categories::id)
        .get_result::<i64>(&mut conn)
        .await?;

    let category = fetch_category(&mut conn, rec).await?;
    Ok(Json(category))
}

async fn update_category(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<CreateCategory>,
) -> Result<Json<Category>, AppError> {
    validate_category(&payload)?;

    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    let res = diesel::update(user_categories::table)
        .filter(user_categories::id.eq(id))
        .filter(user_categories::user_id.eq(u_id))
        .set((
            user_categories::name.eq(payload.name.clone()),
            user_categories::color.eq(payload.color.clone()),
            user_categories::color_light.eq(payload.color_light.clone()),
            user_categories::color_dark.eq(payload.color_dark.clone()),
        ))
        .execute(&mut conn)
        .await?;

    if res == 0 {
        return Err(AppError::NotFound("Category not found".into()));
    }

    let category = fetch_category(&mut conn, id).await?;
    Ok(Json(category))
}

async fn delete_category(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(id): Path<i64>,
) -> Result<axum::http::StatusCode, AppError> {
    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    let res = diesel::delete(user_categories::table)
        .filter(user_categories::id.eq(id))
        .filter(user_categories::user_id.eq(u_id))
        .execute(&mut conn)
        .await?;

    if res == 0 {
        return Err(AppError::NotFound("Category not found".into()));
    }

    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Upper bound on the recipe IDs accepted in one update request, keeping the
/// single bulk INSERT's statement size bounded.
const MAX_RECIPE_IDS: usize = 500;

async fn update_category_recipes(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateCategoryRecipes>,
) -> Result<Json<Category>, AppError> {
    if payload.recipe_ids.len() > MAX_RECIPE_IDS {
        return Err(AppError::Unprocessable(format!(
            "recipeIds accepts at most {MAX_RECIPE_IDS} entries"
        )));
    }

    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    let category = conn
        .transaction::<_, AppError, _>(async |conn| {
            // The row lock lets concurrent changes of the list apply one after
            // the other.
            user_categories::table
                .filter(user_categories::id.eq(id))
                .filter(user_categories::user_id.eq(u_id))
                .select(user_categories::id)
                .for_no_key_update()
                .first::<i64>(conn)
                .await
                .optional()?
                .ok_or_else(|| AppError::NotFound("Category not found".into()))?;

            // Verify user has access to all recipes (any role in `recipe_access`).
            // Must run inside this transaction so a share revoked concurrently
            // cannot slip a mapping row in between the check and the INSERT.
            if !payload.recipe_ids.is_empty() {
                let r_ids: Vec<i64> = payload.recipe_ids.clone();

                let count = diesel::sql_query(
                    r"
                    SELECT COUNT(DISTINCT a.recipe_id) AS count
                    FROM recipe_access a
                    WHERE a.recipe_id = ANY($1) AND a.user_id = $2
                    ",
                )
                .bind::<diesel::sql_types::Array<diesel::sql_types::BigInt>, _>(&r_ids)
                .bind::<diesel::sql_types::BigInt, _>(u_id)
                .get_result::<CountRow>(conn)
                .await?;

                if count.count != r_ids.len() as i64 {
                    return Err(AppError::Unprocessable(
                        "One or more recipes not accessible".into(),
                    ));
                }
            }

            // Adding and removing each bump the `sync_version` of their recipes
            // in a shared category (036). Locking all of them in id order
            // first keeps two such requests from deadlocking.
            diesel::sql_query(
                "SELECT r.id FROM recipes r \
                 WHERE (EXISTS (SELECT 1 FROM user_category_members WHERE category_id = $1) \
                        OR EXISTS (SELECT 1 FROM user_category_groups WHERE category_id = $1)) \
                   AND (r.id = ANY($2) \
                        OR r.id IN (SELECT recipe_id FROM user_category_recipes WHERE category_id = $1)) \
                 ORDER BY r.id FOR NO KEY UPDATE OF r",
            )
            .bind::<diesel::sql_types::BigInt, _>(id)
            .bind::<diesel::sql_types::Array<diesel::sql_types::BigInt>, _>(&payload.recipe_ids)
            .execute(conn)
            .await?;

            // Only the differences: a recipe that stays keeps who added it
            // and when, which its access through the category depends on.
            diesel::delete(user_category_recipes::table)
                .filter(user_category_recipes::category_id.eq(id))
                .filter(diesel::dsl::not(
                    user_category_recipes::recipe_id.eq_any(&payload.recipe_ids),
                ))
                .execute(conn)
                .await?;
            diesel::sql_query(
                "INSERT INTO user_category_recipes (category_id, recipe_id, position, added_by) \
                 SELECT $1, v.id, v.ord - 1, $3 \
                 FROM unnest($2::bigint[]) WITH ORDINALITY AS v(id, ord) \
                 ON CONFLICT (category_id, recipe_id) DO UPDATE SET position = EXCLUDED.position \
                 WHERE user_category_recipes.position <> EXCLUDED.position",
            )
            .bind::<diesel::sql_types::BigInt, _>(id)
            .bind::<diesel::sql_types::Array<diesel::sql_types::BigInt>, _>(&payload.recipe_ids)
            .bind::<diesel::sql_types::BigInt, _>(u_id)
            .execute(conn)
            .await?;

            fetch_category(conn, id).await
        })
        .await?;

    Ok(Json(category))
}

/// Upper bound on the category IDs accepted in one reorder request.
/// The handler updates all rows in a single statement, so the cap keeps
/// the statement (and its bound arrays) reasonably small.
const MAX_REORDER_IDS: usize = 100;

async fn reorder_categories(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(payload): Json<ReorderCategories>,
) -> Result<Json<CategoryOrderResponse>, AppError> {
    if payload.category_ids.len() > MAX_REORDER_IDS {
        return Err(AppError::Unprocessable(format!(
            "categoryIds accepts at most {MAX_REORDER_IDS} entries"
        )));
    }

    let u_id = user_id;
    let mut conn = state.pool.get().await?;

    let ids: Vec<i64> = payload.category_ids;
    let ords: Vec<i32> = (0..ids.len() as i32).collect();

    // One round-trip instead of one UPDATE per category id. `unnest` turns the
    // two bound arrays into the (id, ord) value list; every parameter is bound,
    // so nothing user-controlled is interpolated into the SQL.
    let mut rows = diesel::sql_query(
        r"
        UPDATE user_categories AS uc
        SET sort_order = v.ord
        FROM unnest($1::bigint[], $2::int[]) AS v(id, ord)
        WHERE uc.id = v.id AND uc.user_id = $3
        RETURNING uc.id, uc.sort_order
        ",
    )
    .bind::<diesel::sql_types::Array<diesel::sql_types::BigInt>, _>(&ids)
    .bind::<diesel::sql_types::Array<diesel::sql_types::Integer>, _>(&ords)
    .bind::<diesel::sql_types::BigInt, _>(u_id)
    .get_results::<ReorderedRow>(&mut conn)
    .await?;

    // RETURNING has no defined row order; `sort_order` carries the payload
    // position, so sorting by it restores the caller's ordering.
    rows.sort_by_key(|row| row.sort_order);

    let data = rows
        .into_iter()
        .map(|row| CategoryOrderPair {
            id: row.id,
            order: row.sort_order,
        })
        .collect();

    Ok(Json(CategoryOrderResponse { data }))
}

async fn fetch_category(conn: &mut AsyncPgConnection, id: i64) -> Result<Category, AppError> {
    let rec = user_categories::table
        .find(id)
        .first::<(
            i64,
            i64,
            String,
            Option<i32>,
            String,
            Option<String>,
            Option<String>,
        )>(conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("Category not found".into()))?;

    let recipes: Vec<i64> = user_category_recipes::table
        .filter(user_category_recipes::category_id.eq(id))
        .order(user_category_recipes::position.asc())
        .select(user_category_recipes::recipe_id)
        .load(conn)
        .await?;

    Ok(Category {
        id: rec.0,
        user: rec.1,
        name: rec.2.clone(),
        recipes,
        order: rec.3.unwrap_or(0),
        color: rec.4.clone(),
        color_light: rec.5.clone(),
        color_dark: rec.6.clone(),
    })
}
