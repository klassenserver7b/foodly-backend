//! Shopping lists (Foodly-FE #659), personal or per group. Permissions as in
//! the planner: a personal list only for its user, a group's list for every
//! person of the group (owner and members), everyone else gets 404.
//!
//! Adding items merges on the server: an open item with the same catalog
//! ingredient and the same unit, or a unit of the same dimension (g/kg,
//! ml/l), is summed up and gets the new source. Every write locks the list
//! row before reading or changing its items, so two people adding the same
//! ingredient at once still end up with one item.
//!
//! Each list has its own category order and remembers, per ingredient, a
//! category other than the default (Foodly-FE #856, [`set_category`]).
//!
//! Each source keeps the amount it brought along, so a recipe can be taken
//! off the list again (Foodly-FE #886, [`without_share`]).
//!
//! `GET /shopping-lists/{id}` answers `If-None-Match` with the list's
//! `version` (kept current by triggers, migration 028) without building the
//! list, for the FE's polling every few seconds.
//!
//! `amount` is NUMERIC (12,3 for items, 15,6 for sources): read as `float8`, written as `CAST(float8 AS
//! numeric)`, since diesel's `Numeric` needs the bigdecimal crate.
use std::collections::HashMap;

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post, put},
};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::{Array, BigInt, Bool, Double, Integer, Nullable, Text, Timestamptz};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use crate::api::rest::etag::{matches_any, set_cache_headers};
use crate::api::rest::groups::visible_group;
use crate::models::shopping::{
    AddShoppingItems, CATEGORIES, CreateShoppingList, DEFAULT_CATEGORY, NewShoppingItem,
    RenameShoppingList, SetCategoryOrder, ShoppingItem, ShoppingItemSource, ShoppingList,
    ShoppingListSummaries, ShoppingListSummary, UpdateShoppingItem, complete_category_order,
};
use crate::schema::{ingredients, shopping_list_item_sources, shopping_list_items, shopping_lists};
use crate::{AppState, error::AppError};

pub const MAX_LIST_NAME_CHARS: usize = 60;
pub const MAX_ITEM_NAME_CHARS: usize = 200;
pub const MAX_UNIT_CHARS: usize = 40;
pub const MAX_NOTE_CHARS: usize = 500;
/// Items per list and per `POST …/items`.
pub const MAX_LIST_ITEMS: i64 = 500;
pub const MAX_BATCH_ITEMS: usize = 200;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_lists).post(create_list))
        .route("/{id}", get(get_list).put(rename_list).delete(delete_list))
        .route("/{id}/category-order", put(set_category_order))
        .route("/{id}/items", post(add_items))
        .route(
            "/{id}/items/{item_id}",
            patch(update_item).delete(delete_item),
        )
        .route("/{id}/clear-checked", post(clear_checked))
        .route("/{id}/recipes/{recipe_id}", delete(remove_recipe))
}

fn list_not_found() -> AppError {
    AppError::NotFound("Shopping list not found".into())
}

/// Trimmed name of 1 to 60 characters.
fn normalize_list_name(name: &str) -> Result<String, AppError> {
    let name = name.trim();
    let chars = name.chars().count();
    if chars == 0 || chars > MAX_LIST_NAME_CHARS {
        return Err(AppError::Unprocessable(format!(
            "name must have 1 to {MAX_LIST_NAME_CHARS} characters"
        )));
    }
    Ok(name.to_owned())
}

fn normalize_item_name(name: &str) -> Result<String, AppError> {
    let name = name.trim();
    let chars = name.chars().count();
    if chars == 0 || chars > MAX_ITEM_NAME_CHARS {
        return Err(AppError::Unprocessable(format!(
            "items.name must have 1 to {MAX_ITEM_NAME_CHARS} characters"
        )));
    }
    Ok(name.to_owned())
}

/// Trimmed optional text; blank counts as absent.
fn normalize_opt(field: &str, value: Option<&str>, max: usize) -> Result<Option<String>, AppError> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if value.chars().count() > max {
        return Err(AppError::Unprocessable(format!(
            "{field} must be at most {max} characters"
        )));
    }
    Ok(Some(value.to_owned()))
}

/// To the three decimals of NUMERIC(12,3).
fn rounded(amount: f64) -> f64 {
    (amount * 1000.0).round() / 1000.0
}

/// To three decimals after subtracting a share, a half down: adding it rounded
/// that half up, so the two cancel out. The margin absorbs float noise and is
/// below the last decimal of a share.
fn rounded_rest(amount: f64) -> f64 {
    amount.mul_add(1000.0, -0.5005).ceil() / 1000.0
}

/// What NUMERIC(12,3) stores of `amount` must be above 0 and fit.
fn check_amount(amount: f64) -> Result<(), AppError> {
    // Checked as stored: NUMERIC(12,3) rounds, so 999999999.9995 would become 1e9 and overflow.
    let stored = rounded(amount);
    if stored.is_finite() && stored > 0.0 && stored < 1e9 {
        Ok(())
    } else {
        Err(AppError::Unprocessable(
            "amount must be greater than 0 and below 1000000000 (three decimals)".into(),
        ))
    }
}

type AmountValue = diesel::expression::SqlLiteral<
    Nullable<diesel::sql_types::Numeric>,
    diesel::expression::UncheckedBind<
        diesel::expression::SqlLiteral<Nullable<diesel::sql_types::Numeric>>,
        diesel::dsl::AsExprOf<Option<f64>, Nullable<Double>>,
    >,
>;

/// `amount` for an insert or update (see the module docs).
fn amount_value(amount: Option<f64>) -> AmountValue {
    diesel::dsl::sql::<Nullable<diesel::sql_types::Numeric>>("CAST(")
        .bind::<Nullable<Double>, _>(amount)
        .sql(" AS numeric)")
}

/// Mass and volume units the merge converts, as (dimension, factor to the
/// base unit g or ml). Matched case-insensitively.
fn unit_dimension(unit: &str) -> Option<(&'static str, f64)> {
    match unit.to_lowercase().as_str() {
        "g" => Some(("g", 1.0)),
        "kg" => Some(("g", 1000.0)),
        "ml" => Some(("ml", 1.0)),
        "l" => Some(("ml", 1000.0)),
        _ => None,
    }
}

/// Amount and unit after adding `new` to `existing`, or `None` if they stay
/// separate lines: same unit (also both without unit) and both with or both
/// without amount; or the same dimension with amounts, summed in its base
/// unit (200 g + 0.3 kg = 500 g).
fn merged(
    existing: (Option<f64>, Option<&str>),
    new: (Option<f64>, Option<&str>),
) -> Option<(Option<f64>, Option<String>)> {
    let same_unit = match (existing.1, new.1) {
        (None, None) => true,
        (Some(a), Some(b)) => a.to_lowercase() == b.to_lowercase(),
        _ => false,
    };
    match (existing.0, new.0) {
        (None, None) if same_unit => Some((None, existing.1.map(str::to_owned))),
        (Some(a), Some(b)) if same_unit => Some((Some(a + b), existing.1.map(str::to_owned))),
        (Some(a), Some(b)) => {
            let (dim_a, fa) = unit_dimension(existing.1?)?;
            let (dim_b, fb) = unit_dimension(new.1?)?;
            (dim_a == dim_b).then(|| (Some(b.mul_add(fb, a * fa)), Some(dim_a.to_owned())))
        }
        _ => None,
    }
}

/// Amount and unit of an item, or what one source contributes to it. Without
/// an amount, a contribution is none or unknown.
type Share = (Option<f64>, Option<String>);

/// The sum of `shares`; unknown if one is, or if they do not add up.
fn total(shares: impl IntoIterator<Item = Share>) -> Share {
    shares
        .into_iter()
        .reduce(|a, b| {
            merged((a.0, a.1.as_deref()), (b.0, b.1.as_deref()))
                .filter(|(amount, _)| amount.is_none_or(|a| check_amount(a).is_ok()))
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

/// What is left of an item without the `removed` share, or `None` if it goes.
/// `others` are the shares of its other recipes.
fn without_share(item: Share, manual: bool, removed: &Share, others: Vec<Share>) -> Option<Share> {
    if others.is_empty() && !manual {
        return None;
    }
    let rest = removed.0.and_then(|amount| {
        let (rest, unit) = merged(
            (item.0, item.1.as_deref()),
            (Some(-amount), removed.1.as_deref()),
        )?;
        Some((rounded_rest(rest?), unit))
    });
    match rest {
        Some((amount, _)) if amount <= 0.0 => {
            // Bought less than planned: what the others need, if that is known.
            if others.is_empty() {
                return None;
            }
            let needed = total(others);
            Some(if needed.0.is_some() { needed } else { item })
        }
        // Too large only in the base unit (an edited 1000001 kg): not convertible.
        Some((amount, unit)) if check_amount(amount).is_ok() => Some((Some(amount), unit)),
        _ => Some(item),
    }
}

/// The list's version, locked for the transaction if `lock`; 404 unless the
/// caller may use the list.
async fn accessible_list(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    list_id: i64,
    lock: bool,
) -> Result<i64, AppError> {
    let query = shopping_lists::table
        .filter(shopping_lists::id.eq(list_id))
        .select((
            shopping_lists::user_id,
            shopping_lists::group_id,
            shopping_lists::version,
        ));
    let row: Option<(Option<i64>, Option<i64>, i64)> = if lock {
        query.for_update().first(conn).await.optional()?
    } else {
        query.first(conn).await.optional()?
    };
    let (user_id, group_id, version) = row.ok_or_else(list_not_found)?;
    match (user_id, group_id) {
        (Some(owner), _) if owner == u_id => Ok(version),
        (None, Some(g_id)) => {
            visible_group(conn, g_id, u_id).await.map_err(|e| match e {
                AppError::NotFound(_) => list_not_found(),
                other => other,
            })?;
            Ok(version)
        }
        _ => Err(list_not_found()),
    }
}

#[derive(QueryableByName)]
struct ItemRow {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Integer)]
    position: i32,
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Nullable<BigInt>)]
    ingredient_id: Option<i64>,
    #[diesel(sql_type = Text)]
    category: String,
    #[diesel(sql_type = Nullable<Text>)]
    catalog_category: Option<String>,
    #[diesel(sql_type = Nullable<Double>)]
    amount: Option<f64>,
    #[diesel(sql_type = Nullable<Text>)]
    unit: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    note: Option<String>,
    #[diesel(sql_type = Bool)]
    checked: bool,
    #[diesel(sql_type = Nullable<BigInt>)]
    checked_by: Option<i64>,
    #[diesel(sql_type = Nullable<Timestamptz>)]
    checked_at: Option<chrono::DateTime<chrono::Utc>>,
    #[diesel(sql_type = Nullable<BigInt>)]
    created_by: Option<i64>,
    #[diesel(sql_type = Timestamptz)]
    created_at: chrono::DateTime<chrono::Utc>,
    #[diesel(sql_type = Bool)]
    manual: bool,
}

#[derive(QueryableByName)]
struct SourceRow {
    #[diesel(sql_type = BigInt)]
    item_id: i64,
    #[diesel(sql_type = BigInt)]
    recipe_id: i64,
    #[diesel(sql_type = Nullable<Text>)]
    recipe_name: Option<String>,
    #[diesel(sql_type = Nullable<BigInt>)]
    meal_plan_entry_id: Option<i64>,
    #[diesel(sql_type = Nullable<Double>)]
    amount: Option<f64>,
    #[diesel(sql_type = Nullable<Text>)]
    unit: Option<String>,
}

/// id, group, name, version, creator, last update, stored category order.
type ListRow = (
    i64,
    Option<i64>,
    String,
    i64,
    Option<i64>,
    chrono::DateTime<chrono::Utc>,
    Option<Vec<String>>,
);

/// The list as the caller sees it (access checked by the caller of this).
async fn fetch_list(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    list_id: i64,
) -> Result<ShoppingList, AppError> {
    let (id, group_id, name, version, created_by, updated_at, category_order): ListRow =
        shopping_lists::table
            .filter(shopping_lists::id.eq(list_id))
            .select((
                shopping_lists::id,
                shopping_lists::group_id,
                shopping_lists::name,
                shopping_lists::version,
                shopping_lists::created_by,
                shopping_lists::updated_at,
                shopping_lists::category_order,
            ))
            .first(conn)
            .await?;

    let rows: Vec<ItemRow> = diesel::sql_query(
        "SELECT i.id, i.position, i.name, i.ingredient_id, i.category, g.category AS catalog_category,
                i.amount::float8 AS amount, i.unit, i.note,
                i.checked, i.checked_by, i.checked_at, i.created_by, i.created_at, i.manual
         FROM shopping_list_items i
         LEFT JOIN ingredients g ON g.id = i.ingredient_id
         WHERE i.list_id = $1 ORDER BY i.position, i.id",
    )
    .bind::<BigInt, _>(list_id)
    .load(conn)
    .await?;
    // Sources in insertion order would need a column; recipe id order is stable.
    let sources: Vec<SourceRow> = diesel::sql_query(
        "SELECT s.item_id, s.recipe_id, s.meal_plan_entry_id, s.amount::float8 AS amount, s.unit,
                CASE WHEN ra.user_id IS NOT NULL THEN r.name END AS recipe_name
         FROM shopping_list_item_sources s
         JOIN shopping_list_items i ON i.id = s.item_id
         JOIN recipes r ON r.id = s.recipe_id
         LEFT JOIN recipe_access ra ON ra.recipe_id = s.recipe_id AND ra.user_id = $2
         WHERE i.list_id = $1
         ORDER BY s.item_id, s.recipe_id, s.meal_plan_entry_id NULLS FIRST, s.amount, s.unit",
    )
    .bind::<BigInt, _>(list_id)
    .bind::<BigInt, _>(u_id)
    .load(conn)
    .await?;
    let mut by_item: HashMap<i64, Vec<ShoppingItemSource>> = HashMap::new();
    for s in sources {
        let of_item = by_item.entry(s.item_id).or_default();
        // Equal sources (their plan entries were deleted) are one, with the sum of their shares.
        if let Some(last) = of_item.last_mut()
            && (last.recipe_id, last.meal_plan_entry_id) == (s.recipe_id, s.meal_plan_entry_id)
        {
            (last.amount, last.unit) = total([(last.amount, last.unit.take()), (s.amount, s.unit)]);
        } else {
            of_item.push(ShoppingItemSource {
                recipe_id: s.recipe_id,
                recipe_name: s.recipe_name,
                meal_plan_entry_id: s.meal_plan_entry_id,
                amount: s.amount,
                unit: s.unit,
            });
        }
    }
    for source in by_item.values_mut().flatten() {
        source.amount = source.amount.map(rounded);
    }

    let items = rows
        .into_iter()
        .map(|r| ShoppingItem {
            sources: by_item.remove(&r.id).unwrap_or_default(),
            id: r.id,
            position: r.position,
            name: r.name,
            ingredient_id: r.ingredient_id,
            category: r.category,
            default_category: r
                .catalog_category
                .unwrap_or_else(|| DEFAULT_CATEGORY.to_owned()),
            amount: r.amount,
            unit: r.unit,
            note: r.note,
            checked: r.checked,
            checked_by: r.checked_by,
            checked_at: r.checked_at.map(|t| t.to_rfc3339()),
            created_by: r.created_by,
            created_at: r.created_at.to_rfc3339(),
            manual: r.manual,
        })
        .collect();
    Ok(ShoppingList {
        id,
        group_id,
        name,
        version,
        created_by,
        updated_at: updated_at.to_rfc3339(),
        category_order: complete_category_order(category_order),
        items,
    })
}

fn version_tag(version: i64) -> String {
    format!("\"{version}\"")
}

/// The list with its `ETag`, as every endpoint that returns a list answers.
fn list_response(status: StatusCode, list: ShoppingList) -> Response {
    let tag = version_tag(list.version);
    let mut response = (status, Json(list)).into_response();
    set_cache_headers(response.headers_mut(), &tag);
    response
}

/// After a write: the list as it is now (the version the triggers left).
async fn respond_with_list(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    list_id: i64,
    status: StatusCode,
) -> Result<Response, AppError> {
    Ok(list_response(
        status,
        fetch_list(conn, u_id, list_id).await?,
    ))
}

#[derive(QueryableByName)]
struct SummaryRow {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Nullable<BigInt>)]
    group_id: Option<i64>,
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = BigInt)]
    version: i64,
    #[diesel(sql_type = Timestamptz)]
    updated_at: chrono::DateTime<chrono::Utc>,
    #[diesel(sql_type = BigInt)]
    open_count: i64,
    #[diesel(sql_type = BigInt)]
    total_count: i64,
}

async fn list_lists(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
) -> Result<Json<ShoppingListSummaries>, AppError> {
    let mut conn = state.pool.get().await?;
    let rows: Vec<SummaryRow> = diesel::sql_query(
        "SELECT l.id, l.group_id, l.name, l.version, l.updated_at,
                count(i.id) FILTER (WHERE NOT i.checked) AS open_count,
                count(i.id) AS total_count
         FROM shopping_lists l
         LEFT JOIN shopping_list_items i ON i.list_id = l.id
         WHERE l.user_id = $1 OR l.group_id IN (
             SELECT id FROM groups WHERE owner_id = $1
             UNION SELECT group_id FROM group_members WHERE user_id = $1)
         GROUP BY l.id
         ORDER BY lower(l.name), l.id",
    )
    .bind::<BigInt, _>(u_id)
    .load(&mut conn)
    .await?;
    let data = rows
        .into_iter()
        .map(|r| ShoppingListSummary {
            id: r.id,
            group_id: r.group_id,
            name: r.name,
            open_count: r.open_count,
            total_count: r.total_count,
            version: r.version,
            updated_at: r.updated_at.to_rfc3339(),
        })
        .collect();
    Ok(Json(ShoppingListSummaries { data }))
}

async fn create_list(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Json(payload): Json<CreateShoppingList>,
) -> Result<Response, AppError> {
    let name = normalize_list_name(&payload.name)?;
    let mut conn = state.pool.get().await?;
    if let Some(g_id) = payload.group_id {
        visible_group(&mut conn, g_id, u_id).await?;
    }
    let id: i64 = diesel::insert_into(shopping_lists::table)
        .values((
            shopping_lists::user_id.eq(payload.group_id.is_none().then_some(u_id)),
            shopping_lists::group_id.eq(payload.group_id),
            shopping_lists::name.eq(name),
            shopping_lists::created_by.eq(u_id),
        ))
        .returning(shopping_lists::id)
        .get_result(&mut conn)
        .await?;
    respond_with_list(&mut conn, u_id, id, StatusCode::CREATED).await
}

async fn get_list(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    let version = accessible_list(&mut conn, u_id, id, false).await?;
    let tag = version_tag(version);
    let unchanged = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| matches_any(v, &tag));
    if unchanged {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        set_cache_headers(response.headers_mut(), &tag);
        return Ok(response);
    }
    respond_with_list(&mut conn, u_id, id, StatusCode::OK).await
}

async fn rename_list(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<RenameShoppingList>,
) -> Result<Response, AppError> {
    let name = normalize_list_name(&payload.name)?;
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        accessible_list(conn, u_id, id, true).await?;
        diesel::update(shopping_lists::table.find(id))
            .set(shopping_lists::name.eq(name))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;
    respond_with_list(&mut conn, u_id, id, StatusCode::OK).await
}

/// 422 unless `order` names every category exactly once.
fn check_category_order(order: &[String]) -> Result<(), AppError> {
    let complete =
        order.len() == CATEGORIES.len() && CATEGORIES.iter().all(|c| order.iter().any(|o| o == c));
    if complete {
        Ok(())
    } else {
        Err(AppError::Unprocessable(
            "order must contain every category exactly once".into(),
        ))
    }
}

async fn set_category_order(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<SetCategoryOrder>,
) -> Result<Response, AppError> {
    if let Some(order) = &payload.order {
        check_category_order(order)?;
    }
    // The catalog order is the default, so choosing it is a reset, as with an item's category.
    let order = payload.order.filter(|o| *o != CATEGORIES);
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        accessible_list(conn, u_id, id, true).await?;
        // The same order again does not move the version: the row trigger compares.
        diesel::update(shopping_lists::table.find(id))
            .set(shopping_lists::category_order.eq(order))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;
    respond_with_list(&mut conn, u_id, id, StatusCode::OK).await
}

async fn delete_list(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        accessible_list(conn, u_id, id, true).await?;
        diesel::delete(shopping_lists::table.find(id))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A new item, validated and normalized, with what the merge needs.
struct ValidItem {
    name: String,
    ingredient_id: Option<i64>,
    amount: Option<f64>,
    unit: Option<String>,
    note: Option<String>,
    recipe_id: Option<i64>,
    meal_plan_entry_id: Option<i64>,
}

fn validate_item(item: &NewShoppingItem) -> Result<ValidItem, AppError> {
    if let Some(amount) = item.amount {
        check_amount(amount)?;
    }
    if item.meal_plan_entry_id.is_some() && item.recipe_id.is_none() {
        return Err(AppError::Unprocessable(
            "items.mealPlanEntryId needs the entry's recipeId".into(),
        ));
    }
    Ok(ValidItem {
        name: normalize_item_name(&item.name)?,
        ingredient_id: item.ingredient_id,
        amount: item.amount,
        unit: normalize_opt("items.unit", item.unit.as_deref(), MAX_UNIT_CHARS)?,
        note: normalize_opt("items.note", item.note.as_deref(), MAX_NOTE_CHARS)?,
        recipe_id: item.recipe_id,
        meal_plan_entry_id: item.meal_plan_entry_id,
    })
}

#[derive(QueryableByName)]
struct Found {
    #[diesel(sql_type = Bool)]
    ok: bool,
}

/// 422 unless the caller can see the recipe and, if given, the plan entry is
/// one of the caller's plans and plans that recipe.
async fn check_source(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    recipe_id: i64,
    entry_id: Option<i64>,
) -> Result<(), AppError> {
    let found: Found = diesel::sql_query(
        "SELECT EXISTS (SELECT 1 FROM recipe_access WHERE recipe_id = $1 AND user_id = $2) AS ok",
    )
    .bind::<BigInt, _>(recipe_id)
    .bind::<BigInt, _>(u_id)
    .get_result(conn)
    .await?;
    if !found.ok {
        return Err(AppError::Unprocessable(
            "items.recipeId: you cannot see this recipe".into(),
        ));
    }
    if let Some(entry_id) = entry_id {
        let found: Found = diesel::sql_query(
            "SELECT EXISTS (
                 SELECT 1 FROM meal_plan_entries e
                 WHERE e.id = $1 AND e.recipe_id = $2
                   AND (e.user_id = $3 OR e.group_id IN (
                        SELECT id FROM groups WHERE owner_id = $3
                        UNION SELECT group_id FROM group_members WHERE user_id = $3))
             ) AS ok",
        )
        .bind::<BigInt, _>(entry_id)
        .bind::<BigInt, _>(recipe_id)
        .bind::<BigInt, _>(u_id)
        .get_result(conn)
        .await?;
        if !found.ok {
            return Err(AppError::Unprocessable(
                "items.mealPlanEntryId: not an entry of your plans for this recipe".into(),
            ));
        }
    }
    Ok(())
}

/// What a list remembers a category for: the catalog ingredient, or the
/// lower-cased name of free text.
struct CategoryKey {
    ingredient_id: Option<i64>,
    name: Option<String>,
}

impl CategoryKey {
    fn of(ingredient_id: Option<i64>, name: &str) -> Self {
        Self {
            ingredient_id,
            name: ingredient_id.is_none().then(|| name.to_lowercase()),
        }
    }
}

/// The ingredient's catalog category, `sonstiges` without an ingredient;
/// `None` for an unknown one.
async fn default_category(
    conn: &mut AsyncPgConnection,
    ingredient_id: Option<i64>,
) -> Result<Option<String>, AppError> {
    let Some(ingredient_id) = ingredient_id else {
        return Ok(Some(DEFAULT_CATEGORY.to_owned()));
    };
    Ok(ingredients::table
        .filter(ingredients::id.eq(ingredient_id))
        .select(ingredients::category)
        .first(conn)
        .await
        .optional()?)
}

#[derive(QueryableByName)]
struct Remembered {
    #[diesel(sql_type = Text)]
    category: String,
}

async fn remembered_category(
    conn: &mut AsyncPgConnection,
    list_id: i64,
    key: &CategoryKey,
) -> Result<Option<String>, AppError> {
    let found: Option<Remembered> = diesel::sql_query(
        "SELECT category FROM shopping_list_item_categories
         WHERE list_id = $1 AND (ingredient_id = $2 OR name_key = $3)",
    )
    .bind::<BigInt, _>(list_id)
    .bind::<Nullable<BigInt>, _>(key.ingredient_id)
    .bind::<Nullable<Text>, _>(&key.name)
    .get_result(conn)
    .await
    .optional()?;
    Ok(found.map(|r| r.category))
}

/// Puts the item's ingredient into `category` (`None` = the default) for the
/// whole list: every item of it, open or checked, and those added later. The
/// default itself is not remembered.
async fn set_category(
    conn: &mut AsyncPgConnection,
    list_id: i64,
    item_id: i64,
    category: Option<String>,
) -> Result<(), AppError> {
    let (ingredient_id, name): (Option<i64>, String) = shopping_list_items::table
        .find(item_id)
        .select((
            shopping_list_items::ingredient_id,
            shopping_list_items::name,
        ))
        .first(conn)
        .await?;
    let key = CategoryKey::of(ingredient_id, &name);
    let default = default_category(conn, ingredient_id)
        .await?
        .unwrap_or_else(|| DEFAULT_CATEGORY.to_owned());
    let category = category.unwrap_or_else(|| default.clone());

    if category == default {
        diesel::sql_query(
            "DELETE FROM shopping_list_item_categories
             WHERE list_id = $1 AND (ingredient_id = $2 OR name_key = $3)",
        )
        .bind::<BigInt, _>(list_id)
        .bind::<Nullable<BigInt>, _>(key.ingredient_id)
        .bind::<Nullable<Text>, _>(&key.name)
        .execute(conn)
        .await?;
    } else {
        diesel::sql_query(
            "INSERT INTO shopping_list_item_categories (list_id, ingredient_id, name_key, category)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT ON CONSTRAINT shopping_list_item_categories_unique
             DO UPDATE SET category = EXCLUDED.category",
        )
        .bind::<BigInt, _>(list_id)
        .bind::<Nullable<BigInt>, _>(key.ingredient_id)
        .bind::<Nullable<Text>, _>(&key.name)
        .bind::<Text, _>(&category)
        .execute(conn)
        .await?;
    }

    let rows: Vec<(i64, Option<i64>, String)> = shopping_list_items::table
        .filter(shopping_list_items::list_id.eq(list_id))
        .filter(shopping_list_items::ingredient_id.is_not_distinct_from(ingredient_id))
        .filter(shopping_list_items::category.ne(&category))
        .select((
            shopping_list_items::id,
            shopping_list_items::ingredient_id,
            shopping_list_items::name,
        ))
        .load(conn)
        .await?;
    let same: Vec<i64> = rows
        .into_iter()
        .filter(|(_, ingredient_id, name)| CategoryKey::of(*ingredient_id, name).name == key.name)
        .map(|(id, ..)| id)
        .collect();
    diesel::update(shopping_list_items::table.filter(shopping_list_items::id.eq_any(same)))
        .set(shopping_list_items::category.eq(&category))
        .execute(conn)
        .await?;
    Ok(())
}

#[derive(QueryableByName)]
struct Candidate {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Nullable<Double>)]
    amount: Option<f64>,
    #[diesel(sql_type = Nullable<Text>)]
    unit: Option<String>,
}

#[derive(QueryableByName)]
struct NextPosition {
    #[diesel(sql_type = Integer)]
    position: i32,
}

/// Adds one item to a locked list: merged into an open item if it can be,
/// otherwise as a new line at the end.
async fn add_item(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    list_id: i64,
    item: ValidItem,
) -> Result<(), AppError> {
    let target = if let Some(ingredient_id) = item.ingredient_id {
        let candidates: Vec<Candidate> = diesel::sql_query(
            "SELECT id, amount::float8 AS amount, unit FROM shopping_list_items
             WHERE list_id = $1 AND ingredient_id = $2 AND NOT checked
             ORDER BY position, id",
        )
        .bind::<BigInt, _>(list_id)
        .bind::<BigInt, _>(ingredient_id)
        .load(conn)
        .await?;
        candidates.into_iter().find_map(|c| {
            merged(
                (c.amount, c.unit.as_deref()),
                (item.amount, item.unit.as_deref()),
            )
            // A sum the column cannot hold stays a separate line instead of failing.
            .filter(|(amount, _)| amount.is_none_or(|a| check_amount(a).is_ok()))
            .map(|(amount, unit)| (c.id, amount, unit))
        })
    } else {
        None
    };

    let item_id = if let Some((id, amount, unit)) = target {
        diesel::update(shopping_list_items::table.find(id))
            .set((
                shopping_list_items::amount.eq(amount_value(amount)),
                shopping_list_items::unit.eq(unit),
            ))
            .execute(conn)
            .await?;
        if item.recipe_id.is_none() {
            diesel::update(shopping_list_items::table.find(id))
                .set(shopping_list_items::manual.eq(true))
                .execute(conn)
                .await?;
        }
        id
    } else {
        let default = default_category(conn, item.ingredient_id)
            .await?
            .ok_or_else(|| {
                AppError::Unprocessable("items.ingredientId: unknown ingredient".into())
            })?;
        let key = CategoryKey::of(item.ingredient_id, &item.name);
        let category = remembered_category(conn, list_id, &key)
            .await?
            .unwrap_or(default);
        let next: NextPosition = diesel::sql_query(
            "SELECT COALESCE(MAX(position) + 1, 0) AS position
             FROM shopping_list_items WHERE list_id = $1",
        )
        .bind::<BigInt, _>(list_id)
        .get_result(conn)
        .await?;
        let id: i64 = diesel::insert_into(shopping_list_items::table)
            .values((
                shopping_list_items::list_id.eq(list_id),
                shopping_list_items::position.eq(next.position),
                shopping_list_items::name.eq(&item.name),
                shopping_list_items::ingredient_id.eq(item.ingredient_id),
                shopping_list_items::category.eq(category),
                shopping_list_items::amount.eq(amount_value(item.amount)),
                shopping_list_items::unit.eq(&item.unit),
                shopping_list_items::note.eq(&item.note),
                shopping_list_items::created_by.eq(u_id),
                shopping_list_items::manual.eq(item.recipe_id.is_none()),
            ))
            .returning(shopping_list_items::id)
            .get_result(conn)
            .await?;
        id
    };

    if let Some(recipe_id) = item.recipe_id {
        add_source(
            conn,
            item_id,
            recipe_id,
            item.meal_plan_entry_id,
            (item.amount, item.unit),
        )
        .await?;
    }
    Ok(())
}

#[derive(QueryableByName)]
struct ShareRow {
    #[diesel(sql_type = Nullable<Double>)]
    amount: Option<f64>,
    #[diesel(sql_type = Nullable<Text>)]
    unit: Option<String>,
}

/// Adds `share` to the item's source for this recipe and plan entry, or adds
/// the source. Rows that became equal (NULLs are distinct in the unique key)
/// end up as one; the list lock makes this race-free.
async fn add_source(
    conn: &mut AsyncPgConnection,
    item_id: i64,
    recipe_id: i64,
    entry_id: Option<i64>,
    share: Share,
) -> Result<(), AppError> {
    let before: Vec<ShareRow> = diesel::sql_query(
        "DELETE FROM shopping_list_item_sources
         WHERE item_id = $1 AND recipe_id = $2 AND meal_plan_entry_id IS NOT DISTINCT FROM $3
         RETURNING amount::float8 AS amount, unit",
    )
    .bind::<BigInt, _>(item_id)
    .bind::<BigInt, _>(recipe_id)
    .bind::<Nullable<BigInt>, _>(entry_id)
    .load(conn)
    .await?;
    let (amount, unit) = total(
        before
            .into_iter()
            .map(|r| (r.amount, r.unit))
            .chain([share]),
    );
    diesel::insert_into(shopping_list_item_sources::table)
        .values((
            shopping_list_item_sources::item_id.eq(item_id),
            shopping_list_item_sources::recipe_id.eq(recipe_id),
            shopping_list_item_sources::meal_plan_entry_id.eq(entry_id),
            shopping_list_item_sources::amount.eq(amount_value(amount)),
            shopping_list_item_sources::unit.eq(unit),
        ))
        .execute(conn)
        .await?;
    Ok(())
}

async fn add_items(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<AddShoppingItems>,
) -> Result<Response, AppError> {
    if payload.items.is_empty() || payload.items.len() > MAX_BATCH_ITEMS {
        return Err(AppError::Unprocessable(format!(
            "items must have 1 to {MAX_BATCH_ITEMS} entries"
        )));
    }
    let items = payload
        .items
        .iter()
        .map(validate_item)
        .collect::<Result<Vec<_>, _>>()?;

    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        // Recipes, entries, list, each by id: deleting a recipe or plan entries (`delete_entries`)
        // locks in this order, too.
        diesel::sql_query("SELECT id FROM recipes WHERE id = ANY($1) ORDER BY id FOR KEY SHARE")
            .bind::<Array<BigInt>, _>(items.iter().filter_map(|i| i.recipe_id).collect::<Vec<_>>())
            .execute(conn)
            .await?;
        diesel::sql_query(
            "SELECT id FROM meal_plan_entries WHERE id = ANY($1) ORDER BY id FOR KEY SHARE",
        )
        .bind::<Array<BigInt>, _>(
            items
                .iter()
                .filter_map(|i| i.meal_plan_entry_id)
                .collect::<Vec<_>>(),
        )
        .execute(conn)
        .await?;
        // The row lock makes concurrent batches on this list wait for each other.
        accessible_list(conn, u_id, id, true).await?;
        for item in &items {
            if let Some(recipe_id) = item.recipe_id {
                check_source(conn, u_id, recipe_id, item.meal_plan_entry_id).await?;
            }
        }
        for item in items {
            add_item(conn, u_id, id, item).await?;
        }
        let count: i64 = shopping_list_items::table
            .filter(shopping_list_items::list_id.eq(id))
            .count()
            .get_result(conn)
            .await?;
        if count > MAX_LIST_ITEMS {
            return Err(AppError::Unprocessable(format!(
                "a list holds at most {MAX_LIST_ITEMS} items"
            )));
        }
        Ok(())
    })
    .await?;
    respond_with_list(&mut conn, u_id, id, StatusCode::OK).await
}

fn item_not_found() -> AppError {
    AppError::NotFound("Shopping list item not found".into())
}

async fn update_item(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, item_id)): Path<(i64, i64)>,
    Json(payload): Json<UpdateShoppingItem>,
) -> Result<Response, AppError> {
    let name = payload
        .name
        .as_deref()
        .map(normalize_item_name)
        .transpose()?;
    if let Some(Some(amount)) = payload.amount {
        check_amount(amount)?;
    }
    let unit = payload
        .unit
        .as_ref()
        .map(|u| normalize_opt("unit", u.as_deref(), MAX_UNIT_CHARS))
        .transpose()?;
    let note = payload
        .note
        .as_ref()
        .map(|n| normalize_opt("note", n.as_deref(), MAX_NOTE_CHARS))
        .transpose()?;
    if let Some(Some(category)) = &payload.category
        && !CATEGORIES.contains(&category.as_str())
    {
        return Err(AppError::Unprocessable("category: unknown category".into()));
    }

    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        accessible_list(conn, u_id, id, true).await?;
        let exists: bool = diesel::select(diesel::dsl::exists(
            shopping_list_items::table
                .filter(shopping_list_items::id.eq(item_id))
                .filter(shopping_list_items::list_id.eq(id)),
        ))
        .get_result(conn)
        .await?;
        if !exists {
            return Err(item_not_found());
        }
        let item = shopping_list_items::table.find(item_id);

        // Each write only touches rows it changes, so repeating a request (the
        // offline queue does) leaves the version alone.
        if let Some(checked) = payload.checked {
            let (by, at) = if checked {
                (Some(u_id), Some(chrono::Utc::now()))
            } else {
                (None, None)
            };
            diesel::update(item.filter(shopping_list_items::checked.ne(checked)))
                .set((
                    shopping_list_items::checked.eq(checked),
                    shopping_list_items::checked_by.eq(by),
                    shopping_list_items::checked_at.eq(at),
                ))
                .execute(conn)
                .await?;
        }
        if let Some(name) = name {
            diesel::update(item.filter(shopping_list_items::name.ne(&name)))
                .set(shopping_list_items::name.eq(&name))
                .execute(conn)
                .await?;
        }
        if let Some(amount) = payload.amount {
            diesel::sql_query(
                "UPDATE shopping_list_items SET amount = CAST($2 AS numeric)
                 WHERE id = $1 AND amount IS DISTINCT FROM CAST($2 AS numeric(12,3))",
            )
            .bind::<BigInt, _>(item_id)
            .bind::<Nullable<Double>, _>(amount)
            .execute(conn)
            .await?;
        }
        if let Some(unit) = unit {
            diesel::sql_query(
                "UPDATE shopping_list_items SET unit = $2 WHERE id = $1 AND unit IS DISTINCT FROM $2",
            )
            .bind::<BigInt, _>(item_id)
            .bind::<Nullable<Text>, _>(unit)
            .execute(conn)
            .await?;
        }
        if let Some(note) = note {
            diesel::sql_query(
                "UPDATE shopping_list_items SET note = $2 WHERE id = $1 AND note IS DISTINCT FROM $2",
            )
            .bind::<BigInt, _>(item_id)
            .bind::<Nullable<Text>, _>(note)
            .execute(conn)
            .await?;
        }
        // After the name: with both, the choice is remembered for the new one.
        if let Some(category) = payload.category {
            set_category(conn, id, item_id, category).await?;
        }
        if let Some(index) = payload.position {
            move_item(conn, id, item_id, index).await?;
        }
        Ok(())
    })
    .await?;
    respond_with_list(&mut conn, u_id, id, StatusCode::OK).await
}

/// Puts the item at `index` (0 = first, past the end = last) and numbers the
/// list 0, 1, 2, … again; only rows whose position changes are written.
async fn move_item(
    conn: &mut AsyncPgConnection,
    list_id: i64,
    item_id: i64,
    index: usize,
) -> Result<(), AppError> {
    let mut ids: Vec<i64> = shopping_list_items::table
        .filter(shopping_list_items::list_id.eq(list_id))
        .order((
            shopping_list_items::position.asc(),
            shopping_list_items::id.asc(),
        ))
        .select(shopping_list_items::id)
        .load(conn)
        .await?;
    ids.retain(|&i| i != item_id);
    ids.insert(index.min(ids.len()), item_id);
    let positions: Vec<i32> = (0..).take(ids.len()).collect();
    diesel::sql_query(
        "UPDATE shopping_list_items i SET position = v.position
         FROM unnest($1::bigint[], $2::int[]) AS v(id, position)
         WHERE i.id = v.id AND i.position <> v.position",
    )
    .bind::<Array<BigInt>, _>(ids)
    .bind::<Array<Integer>, _>(positions)
    .execute(conn)
    .await?;
    Ok(())
}

async fn delete_item(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, item_id)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        accessible_list(conn, u_id, id, true).await?;
        let deleted = diesel::delete(
            shopping_list_items::table
                .filter(shopping_list_items::id.eq(item_id))
                .filter(shopping_list_items::list_id.eq(id)),
        )
        .execute(conn)
        .await?;
        if deleted == 0 {
            return Err(item_not_found());
        }
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn clear_checked(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        accessible_list(conn, u_id, id, true).await?;
        diesel::delete(
            shopping_list_items::table
                .filter(shopping_list_items::list_id.eq(id))
                .filter(shopping_list_items::checked),
        )
        .execute(conn)
        .await?;
        Ok(())
    })
    .await?;
    respond_with_list(&mut conn, u_id, id, StatusCode::OK).await
}

#[derive(QueryableByName)]
struct AffectedItem {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Nullable<Double>)]
    amount: Option<f64>,
    #[diesel(sql_type = Nullable<Text>)]
    unit: Option<String>,
    #[diesel(sql_type = Bool)]
    manual: bool,
}

#[derive(QueryableByName)]
struct ItemShare {
    #[diesel(sql_type = BigInt)]
    item_id: i64,
    #[diesel(sql_type = Bool)]
    removed: bool,
    #[diesel(sql_type = Nullable<Double>)]
    amount: Option<f64>,
    #[diesel(sql_type = Nullable<Text>)]
    unit: Option<String>,
}

/// Takes a recipe off the list, with all its plan entries: its share leaves
/// every item, open or checked ([`without_share`]). Access to the recipe is
/// not needed, so a group can remove one it no longer sees.
async fn remove_recipe(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, recipe_id)): Path<(i64, i64)>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        accessible_list(conn, u_id, id, true).await?;
        let affected: Vec<AffectedItem> = diesel::sql_query(
            "SELECT i.id, i.amount::float8 AS amount, i.unit, i.manual FROM shopping_list_items i
             WHERE i.list_id = $1 AND EXISTS (
                 SELECT 1 FROM shopping_list_item_sources s WHERE s.item_id = i.id AND s.recipe_id = $2)",
        )
        .bind::<BigInt, _>(id)
        .bind::<BigInt, _>(recipe_id)
        .load(conn)
        .await?;
        if affected.is_empty() {
            return Err(AppError::NotFound("Recipe not on this shopping list".into()));
        }
        let ids: Vec<i64> = affected.iter().map(|i| i.id).collect();
        let shares: Vec<ItemShare> = diesel::sql_query(
            "SELECT item_id, recipe_id = $2 AS removed, amount::float8 AS amount, unit
             FROM shopping_list_item_sources WHERE item_id = ANY($1)
             ORDER BY item_id, recipe_id, meal_plan_entry_id NULLS FIRST, amount, unit",
        )
        .bind::<Array<BigInt>, _>(&ids)
        .bind::<BigInt, _>(recipe_id)
        .load(conn)
        .await?;
        let mut by_item: HashMap<i64, (Vec<Share>, Vec<Share>)> = HashMap::new();
        for s in shares {
            let (removed, others) = by_item.entry(s.item_id).or_default();
            let side = if s.removed { removed } else { others };
            side.push((s.amount, s.unit));
        }

        diesel::delete(
            shopping_list_item_sources::table
                .filter(shopping_list_item_sources::item_id.eq_any(&ids))
                .filter(shopping_list_item_sources::recipe_id.eq(recipe_id)),
        )
        .execute(conn)
        .await?;
        for item in affected {
            let (removed, others) = by_item.remove(&item.id).unwrap_or_default();
            let row = shopping_list_items::table.find(item.id);
            let before = (item.amount, item.unit);
            match without_share(before.clone(), item.manual, &total(removed), others) {
                None => {
                    diesel::delete(row).execute(conn).await?;
                }
                Some(rest) if rest != before => {
                    diesel::update(row)
                        .set((
                            shopping_list_items::amount.eq(amount_value(rest.0)),
                            shopping_list_items::unit.eq(rest.1),
                        ))
                        .execute(conn)
                        .await?;
                }
                Some(_) => {}
            }
        }
        Ok(())
    })
    .await?;
    respond_with_list(&mut conn, u_id, id, StatusCode::OK).await
}

#[cfg(test)]
mod tests {
    use super::{Share, check_amount, merged, total, without_share};

    fn share(amount: impl Into<Option<f64>>, unit: &str) -> Share {
        (amount.into(), (!unit.is_empty()).then(|| unit.to_owned()))
    }

    #[test]
    fn shares_add_up_or_are_unknown() {
        assert_eq!(total([]), (None, None));
        assert_eq!(
            total([share(200.0, "g"), share(0.3, "kg")]),
            share(500.0, "g")
        );
        assert_eq!(
            total([share(None, "Prise"), share(None, "prise")]),
            share(None, "Prise")
        );
        // Unknown stays unknown, whatever follows.
        assert_eq!(
            total([share(None, ""), share(5.0, "g"), share(5.0, "g")]),
            (None, None)
        );
        assert_eq!(
            total([share(1.0, "g"), share(1.0, "Stück"), share(1.0, "g")]),
            (None, None)
        );
        assert_eq!(
            total([share(9e8, "g"), share(9e8, "g")]),
            (None, None),
            "too large"
        );
    }

    #[test]
    fn removing_a_share() {
        let g = |amount: f64| share(amount, "g");
        // Rule 1: only this recipe, whatever the amount is by now.
        assert_eq!(without_share(g(900.0), false, &g(200.0), vec![]), None);
        // Rule 2: subtract, converted.
        assert_eq!(
            without_share(g(500.0), false, &g(200.0), vec![g(300.0)]),
            Some(g(300.0))
        );
        assert_eq!(
            without_share(g(300.0), true, &share(0.2, "KG"), vec![]),
            Some(g(100.0))
        );
        assert_eq!(
            without_share(share(1.0, "l"), true, &share(250.0, "ml"), vec![]),
            Some(share(750.0, "ml"))
        );
        // What adding rounded up comes off again: 1 kg + 0.0625 kg is stored as 1.063 kg.
        assert_eq!(
            without_share(share(1.063, "kg"), true, &share(0.0625, "kg"), vec![]),
            Some(share(1.0, "kg"))
        );
        assert_eq!(
            without_share(share(1_000_001.0, "kg"), true, &g(200.0), vec![]),
            Some(share(1_000_001.0, "kg")),
            "too large in g"
        );
        // Rule 3: nothing left.
        assert_eq!(without_share(g(150.0), true, &g(200.0), vec![]), None);
        assert_eq!(
            without_share(g(200.0004), true, &g(200.0), vec![]),
            None,
            "0 as stored"
        );
        assert_eq!(
            without_share(g(150.0), false, &g(200.0), vec![g(100.0), share(0.2, "kg")]),
            Some(g(300.0))
        );
        for unknown in [share(None, ""), share(2.0, "Stück")] {
            assert_eq!(
                without_share(g(150.0), true, &g(200.0), vec![g(100.0), unknown]),
                Some(g(150.0))
            );
        }
        // Rule 4: unknown or another unit.
        for removed in [share(None, ""), share(2.0, "Stück")] {
            assert_eq!(
                without_share(g(500.0), false, &removed, vec![g(300.0)]),
                Some(g(500.0))
            );
        }
        assert_eq!(
            without_share(share(None, ""), true, &g(5.0), vec![]),
            Some(share(None, ""))
        );
        assert_eq!(
            without_share(share(None, ""), true, &share(None, ""), vec![]),
            Some(share(None, ""))
        );
    }

    #[test]
    fn amounts_are_checked_as_stored() {
        assert!(check_amount(999_999_999.999_f64).is_ok());
        assert!(check_amount(999_999_999.999_5).is_err(), "rounds to 1e9");
        assert!(check_amount(0.0005).is_ok());
        assert!(check_amount(0.0004).is_err(), "rounds to 0");
        assert!(check_amount(f64::NAN).is_err());
    }

    #[test]
    fn merge_rules() {
        assert_eq!(
            merged((Some(200.0), Some("g")), (Some(0.3), Some("kg"))),
            Some((Some(500.0), Some("g".into())))
        );
        assert_eq!(
            merged((Some(1.0), Some("kg")), (Some(1.0), Some("KG"))),
            Some((Some(2.0), Some("kg".into())))
        );
        assert_eq!(
            merged((Some(0.5), Some("l")), (Some(250.0), Some("ml"))),
            Some((Some(750.0), Some("ml".into())))
        );
        assert_eq!(
            merged((Some(2.0), Some("EL")), (Some(1.0), Some("el"))),
            Some((Some(3.0), Some("EL".into())))
        );
        assert_eq!(merged((None, None), (None, None)), Some((None, None)));
        assert_eq!(
            merged((Some(2.0), None), (Some(1.0), None)),
            Some((Some(3.0), None))
        );
        // Pieces and grams, mass and volume, one without amount: separate lines.
        assert_eq!(merged((Some(2.0), None), (Some(100.0), Some("g"))), None);
        assert_eq!(
            merged((Some(2.0), Some("Stück")), (Some(100.0), Some("g"))),
            None
        );
        assert_eq!(
            merged((Some(1.0), Some("l")), (Some(100.0), Some("g"))),
            None
        );
        assert_eq!(merged((None, Some("g")), (Some(100.0), Some("g"))), None);
    }
}
