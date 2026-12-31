//! Meal planner (Foodly-FE #658): a personal plan per user and one plan per
//! group. Every person of a group (owner and members) plans in the group's
//! plan; everyone else gets 404, so entry and group ids are not confirmed.
//!
//! A recipe may only be planned where it is visible: in the personal plan to
//! the caller, in a group's plan to every current person of the group (via
//! `recipe_access`, #598). Nothing is shared automatically. Losing access
//! later keeps the entry; reads then show the recipe without name and image.
//!
//! An entry stands in one of the plan's slots or in none ([`meal_slots`], #841).
//!
//! `servings` is NUMERIC(6,2) like a recipe's `sizeNumber` (#634): read as
//! `float8`, written as `CAST(float8 AS numeric)`, since diesel's `Numeric`
//! needs the bigdecimal crate.
use std::collections::HashMap;

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{patch, post, put},
};
use chrono::{Datelike, NaiveDate};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::{Array, BigInt, Bool, Date, Double, Integer, Nullable, Text};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use crate::api::rest::groups::visible_group;
use crate::api::rest::meal_slots::{
    self, PlanLock, locked_plan, meal_of_slot, plan_slots, slot_not_in_plan, slot_of_meal,
    slot_of_same_name,
};
use crate::models::meal_plan::{
    CopyMealPlan, CreateMealPlanEntry, Meal, MealPlanCopyResult, MealPlanEntry, MealPlanList,
    MealPlanQuery, MealPlanRecipe, UpdateMealPlanEntry,
};
use crate::models::recipe::ImageRef;
use crate::schema::{images, meal_plan_entries, meal_slots as slots_table};
use crate::services::validation::check_two_decimals;
use crate::{AppState, error::AppError};

/// Longest range of `GET /meal-plan`, in days: a month view with its edge days.
pub const MAX_RANGE_DAYS: i64 = 62;
/// Longest range of `POST /meal-plan/copy`, in days.
pub const MAX_COPY_DAYS: i64 = 31;
pub const MAX_ENTRY_TEXT_CHARS: usize = 120;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", axum::routing::get(list_entries))
        .route("/entries", post(create_entry))
        .route("/entries/{id}", patch(update_entry).delete(delete_entry))
        .route("/copy", post(copy_entries))
        .route(
            "/slots",
            axum::routing::get(meal_slots::list_slots).post(meal_slots::create_slot),
        )
        .route("/slots/order", put(meal_slots::order_slots))
        .route(
            "/slots/{id}",
            patch(meal_slots::update_slot).delete(meal_slots::delete_slot),
        )
}

/// The plan an entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    Personal(i64),
    Group(i64),
}

impl Plan {
    pub const fn user_id(self) -> Option<i64> {
        match self {
            Self::Personal(u_id) => Some(u_id),
            Self::Group(_) => None,
        }
    }

    pub const fn group_id(self) -> Option<i64> {
        match self {
            Self::Personal(_) => None,
            Self::Group(g_id) => Some(g_id),
        }
    }
}

/// 422 for dates outside the years 1–9999: chrono parses far more than Postgres'
/// `date` holds, which would otherwise fail in the database as a 500.
fn check_date(field: &str, date: NaiveDate) -> Result<(), AppError> {
    if (1..=9999).contains(&date.year()) {
        Ok(())
    } else {
        Err(AppError::Unprocessable(format!(
            "{field} must be a date in the years 1 to 9999"
        )))
    }
}

/// 422 unless `from..=to` is a forward range of at most `max_days` days.
fn check_range(from: NaiveDate, to: NaiveDate, max_days: i64) -> Result<(), AppError> {
    check_date("from", from)?;
    check_date("to", to)?;
    if to < from {
        return Err(AppError::Unprocessable("to must not be before from".into()));
    }
    if (to - from).num_days() + 1 > max_days {
        return Err(AppError::Unprocessable(format!(
            "the range may span at most {max_days} days"
        )));
    }
    Ok(())
}

/// Trimmed free text of 1 to 120 characters.
fn normalize_text(text: &str) -> Result<String, AppError> {
    let text = text.trim();
    let chars = text.chars().count();
    if chars == 0 || chars > MAX_ENTRY_TEXT_CHARS {
        return Err(AppError::Unprocessable(format!(
            "text must have 1 to {MAX_ENTRY_TEXT_CHARS} characters"
        )));
    }
    Ok(text.to_owned())
}

#[derive(QueryableByName)]
struct Visible {
    #[diesel(sql_type = Bool)]
    ok: bool,
}

/// Whether `recipe_id` may be planned in `plan` (rule 4 of #658): the caller
/// must see it, or every current person of the group (owner and members).
async fn recipe_visible(
    conn: &mut AsyncPgConnection,
    plan: Plan,
    recipe_id: i64,
) -> Result<bool, AppError> {
    let row: Visible = match plan {
        Plan::Personal(u_id) => {
            diesel::sql_query(
                "SELECT EXISTS (SELECT 1 FROM recipe_access WHERE recipe_id = $1 AND user_id = $2) AS ok",
            )
            .bind::<BigInt, _>(recipe_id)
            .bind::<BigInt, _>(u_id)
            .get_result(conn)
            .await?
        }
        Plan::Group(g_id) => {
            diesel::sql_query(
                "SELECT EXISTS (SELECT 1 FROM recipes WHERE id = $1) AND NOT EXISTS (
                     SELECT 1 FROM (
                         SELECT owner_id AS user_id FROM groups WHERE id = $2
                         UNION SELECT user_id FROM group_members WHERE group_id = $2
                     ) AS person
                     WHERE NOT EXISTS (
                         SELECT 1 FROM recipe_access ra
                         WHERE ra.recipe_id = $1 AND ra.user_id = person.user_id
                     )
                 ) AS ok",
            )
            .bind::<BigInt, _>(recipe_id)
            .bind::<BigInt, _>(g_id)
            .get_result(conn)
            .await?
        }
    };
    Ok(row.ok)
}

/// 422 with a code the FE branches on when the recipe may not be planned in
/// `plan`. An unknown recipe gets the same answer, so ids are not confirmed.
async fn check_recipe_visible(
    conn: &mut AsyncPgConnection,
    plan: Plan,
    recipe_id: i64,
) -> Result<(), AppError> {
    if recipe_visible(conn, plan, recipe_id).await? {
        return Ok(());
    }
    Err(match plan {
        Plan::Personal(_) => AppError::Coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "RECIPE_NOT_VISIBLE",
            "recipeId: you cannot see this recipe".into(),
        ),
        Plan::Group(_) => AppError::Coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "RECIPE_NOT_VISIBLE_TO_GROUP",
            "recipeId: not every person of the group can see this recipe".into(),
        ),
    })
}

/// Which entries [`fetch_entries`] returns, always limited to the plans the
/// caller belongs to.
#[derive(Default)]
struct EntryFilter {
    ids: Option<Vec<i64>>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    group_id: Option<i64>,
    personal_only: bool,
}

#[derive(QueryableByName)]
struct EntryRow {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Nullable<BigInt>)]
    group_id: Option<i64>,
    #[diesel(sql_type = Date)]
    date: NaiveDate,
    #[diesel(sql_type = Nullable<BigInt>)]
    slot_id: Option<i64>,
    #[diesel(sql_type = Text)]
    meal: String,
    #[diesel(sql_type = Integer)]
    position: i32,
    #[diesel(sql_type = Nullable<Double>)]
    servings: Option<f64>,
    #[diesel(sql_type = Nullable<Text>)]
    text: Option<String>,
    #[diesel(sql_type = Nullable<BigInt>)]
    created_by: Option<i64>,
    #[diesel(sql_type = Nullable<BigInt>)]
    recipe_id: Option<i64>,
    #[diesel(sql_type = Nullable<Text>)]
    recipe_name: Option<String>,
    #[diesel(sql_type = Nullable<BigInt>)]
    main_image_id: Option<i64>,
}

/// Entries as the caller sees them, ordered by date, slot (those without one
/// last) and position; the id breaks ties of concurrent appends.
async fn fetch_entries(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    filter: EntryFilter,
) -> Result<Vec<MealPlanEntry>, AppError> {
    let rows: Vec<EntryRow> = diesel::sql_query(
        "SELECT e.id, e.group_id, e.date, e.slot_id, e.meal, e.position, e.servings::float8 AS servings,
                e.text, e.created_by, e.recipe_id,
                CASE WHEN ra.user_id IS NOT NULL THEN r.name END AS recipe_name,
                CASE WHEN ra.user_id IS NOT NULL THEN r.main_image_id END AS main_image_id
         FROM meal_plan_entries e
         LEFT JOIN meal_slots slot ON slot.id = e.slot_id
         LEFT JOIN recipes r ON r.id = e.recipe_id
         LEFT JOIN recipe_access ra ON ra.recipe_id = e.recipe_id AND ra.user_id = $1
         WHERE (e.user_id = $1 OR e.group_id IN (
                    SELECT id FROM groups WHERE owner_id = $1
                    UNION SELECT group_id FROM group_members WHERE user_id = $1))
           AND ($2::bigint[] IS NULL OR e.id = ANY($2))
           AND ($3::date IS NULL OR e.date >= $3)
           AND ($4::date IS NULL OR e.date <= $4)
           AND ($5::bigint IS NULL OR e.group_id = $5)
           AND (NOT $6 OR e.user_id = $1)
         ORDER BY e.date, slot.position NULLS LAST, e.position, e.id",
    )
    .bind::<BigInt, _>(u_id)
    .bind::<Nullable<Array<BigInt>>, _>(filter.ids)
    .bind::<Nullable<Date>, _>(filter.from)
    .bind::<Nullable<Date>, _>(filter.to)
    .bind::<Nullable<BigInt>, _>(filter.group_id)
    .bind::<Bool, _>(filter.personal_only)
    .load(conn)
    .await?;

    let image_ids: Vec<i64> = rows.iter().filter_map(|r| r.main_image_id).collect();
    let images: HashMap<i64, ImageRef> = if image_ids.is_empty() {
        HashMap::new()
    } else {
        images::table
            .filter(images::id.eq_any(&image_ids))
            .select((images::id, images::hash, images::name))
            .load::<(i64, String, Option<String>)>(conn)
            .await?
            .into_iter()
            .map(|(id, hash, name)| (id, ImageRef { id, hash, name }))
            .collect()
    };

    rows.into_iter()
        .map(|row| {
            let meal = Meal::from_db(&row.meal).ok_or_else(|| {
                AppError::Internal(anyhow::anyhow!("unknown meal {:?}", row.meal))
            })?;
            Ok(MealPlanEntry {
                id: row.id,
                group_id: row.group_id,
                date: row.date,
                slot_id: row.slot_id,
                meal,
                position: row.position,
                servings: row.servings,
                text: row.text,
                created_by: row.created_by,
                recipe: row.recipe_id.map(|id| MealPlanRecipe {
                    id,
                    name: row.recipe_name,
                    main_image: row.main_image_id.and_then(|i| images.get(&i).cloned()),
                }),
            })
        })
        .collect()
}

async fn fetch_entry(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    id: i64,
) -> Result<MealPlanEntry, AppError> {
    fetch_entries(
        conn,
        u_id,
        EntryFilter {
            ids: Some(vec![id]),
            ..EntryFilter::default()
        },
    )
    .await?
    .pop()
    .ok_or_else(|| AppError::NotFound("Meal plan entry not found".into()))
}

#[derive(QueryableByName)]
struct NewPosition {
    #[diesel(sql_type = Integer)]
    position: i32,
}

/// The position after the last entry of `plan`, `date` and `slot_id`.
async fn next_position(
    conn: &mut AsyncPgConnection,
    plan: Plan,
    date: NaiveDate,
    slot_id: Option<i64>,
) -> Result<i32, AppError> {
    let row: NewPosition = diesel::sql_query(
        "SELECT COALESCE(MAX(position) + 1, 0) AS position FROM meal_plan_entries
         WHERE (user_id = $1 OR group_id = $2) AND date = $3
           AND slot_id IS NOT DISTINCT FROM $4",
    )
    .bind::<Nullable<BigInt>, _>(plan.user_id())
    .bind::<Nullable<BigInt>, _>(plan.group_id())
    .bind::<Date, _>(date)
    .bind::<Nullable<BigInt>, _>(slot_id)
    .get_result(conn)
    .await?;
    Ok(row.position)
}

/// Where an entry goes: its slot and the `meal` for apps from before the slots.
/// The request names `slot_id` or `meal`; neither leaves the entry where it is
/// (`current`, `None` for a new one).
async fn place(
    conn: &mut AsyncPgConnection,
    plan: Plan,
    meal: Option<Meal>,
    slot_id: Option<Option<i64>>,
    current: Option<(Option<i64>, Meal)>,
) -> Result<(Option<i64>, Meal), AppError> {
    match (slot_id, meal) {
        (Some(_), Some(_)) => Err(AppError::Unprocessable(
            "use either slotId or meal, not both".into(),
        )),
        (Some(Some(id)), None) => {
            let slots = plan_slots(conn, plan).await?;
            let meal = meal_of_slot(&slots, id).ok_or_else(|| slot_not_in_plan("slotId"))?;
            Ok((Some(id), meal))
        }
        (Some(None), None) => Ok((None, current.map_or(Meal::Dinner, |(_, meal)| meal))),
        (None, Some(meal)) => {
            let slots = plan_slots(conn, plan).await?;
            Ok((slot_of_meal(&slots, meal), meal))
        }
        (None, None) => current.ok_or_else(|| {
            AppError::Unprocessable("an entry needs a slotId (null for none) or a meal".into())
        }),
    }
}

async fn list_entries(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Query(query): Query<MealPlanQuery>,
) -> Result<Json<MealPlanList>, AppError> {
    check_range(query.from, query.to, MAX_RANGE_DAYS)?;
    if query.personal && query.group_id.is_some() {
        return Err(AppError::Unprocessable(
            "use either groupId or personal, not both".into(),
        ));
    }
    let mut conn = state.pool.get().await?;
    if let Some(g_id) = query.group_id {
        visible_group(&mut conn, g_id, u_id).await?;
    }
    let data = fetch_entries(
        &mut conn,
        u_id,
        EntryFilter {
            ids: None,
            from: Some(query.from),
            to: Some(query.to),
            group_id: query.group_id,
            personal_only: query.personal,
        },
    )
    .await?;
    Ok(Json(MealPlanList { data }))
}

async fn create_entry(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Json(payload): Json<CreateMealPlanEntry>,
) -> Result<(StatusCode, Json<MealPlanEntry>), AppError> {
    check_date("date", payload.date)?;
    let text = match (&payload.recipe_id, &payload.text) {
        (Some(_), None) => None,
        (None, Some(text)) => Some(normalize_text(text)?),
        _ => {
            return Err(AppError::Unprocessable(
                "an entry has exactly one of recipeId and text".into(),
            ));
        }
    };
    if let Some(servings) = payload.servings {
        if text.is_some() {
            return Err(AppError::Unprocessable(
                "servings: only recipe entries have servings".into(),
            ));
        }
        check_two_decimals("servings", servings)?;
    }

    let mut conn = state.pool.get().await?;
    let id = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let plan = locked_plan(conn, u_id, payload.group_id, PlanLock::Entries).await?;
            if let Some(recipe_id) = payload.recipe_id {
                check_recipe_visible(conn, plan, recipe_id).await?;
            }
            let (slot_id, meal) = place(conn, plan, payload.meal, payload.slot_id, None).await?;
            let position = next_position(conn, plan, payload.date, slot_id).await?;
            let id: i64 = diesel::insert_into(meal_plan_entries::table)
                .values((
                    meal_plan_entries::user_id.eq(plan.user_id()),
                    meal_plan_entries::group_id.eq(plan.group_id()),
                    meal_plan_entries::date.eq(payload.date),
                    meal_plan_entries::slot_id.eq(slot_id),
                    meal_plan_entries::meal.eq(meal.as_db()),
                    meal_plan_entries::position.eq(position),
                    meal_plan_entries::recipe_id.eq(payload.recipe_id),
                    meal_plan_entries::text.eq(text),
                    meal_plan_entries::servings.eq(servings_value(payload.servings)),
                    meal_plan_entries::created_by.eq(u_id),
                ))
                .returning(meal_plan_entries::id)
                .get_result(conn)
                .await?;
            Ok(id)
        })
        .await?;
    let entry = fetch_entry(&mut conn, u_id, id).await?;
    Ok((StatusCode::CREATED, Json(entry)))
}

pub type ServingsValue = diesel::expression::SqlLiteral<
    Nullable<diesel::sql_types::Numeric>,
    diesel::expression::UncheckedBind<
        diesel::expression::SqlLiteral<Nullable<diesel::sql_types::Numeric>>,
        diesel::dsl::AsExprOf<Option<f64>, Nullable<Double>>,
    >,
>;

/// `servings` for an insert or update (see the module docs).
pub fn servings_value(servings: Option<f64>) -> ServingsValue {
    diesel::dsl::sql::<Nullable<diesel::sql_types::Numeric>>("CAST(")
        .bind::<Nullable<Double>, _>(servings)
        .sql(" AS numeric)")
}

/// What a change needs to know of an entry.
struct Editable {
    plan: Plan,
    date: NaiveDate,
    slot_id: Option<i64>,
    meal: Meal,
    recipe_id: Option<i64>,
}

/// An entry's plan and fields, locked for the rest of the transaction; 404
/// unless the caller belongs to its plan.
async fn editable_entry(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    id: i64,
) -> Result<Editable, AppError> {
    let not_found = || AppError::NotFound("Meal plan entry not found".into());
    // An entry never changes its plan, so that is safe to read without a lock.
    let (user_id, group_id): (Option<i64>, Option<i64>) = meal_plan_entries::table
        .find(id)
        .select((meal_plan_entries::user_id, meal_plan_entries::group_id))
        .first(conn)
        .await
        .optional()?
        .ok_or_else(not_found)?;
    if user_id.is_some_and(|owner| owner != u_id) {
        return Err(not_found());
    }
    let plan = locked_plan(conn, u_id, group_id, PlanLock::Entries)
        .await
        .map_err(|e| match e {
            AppError::NotFound(_) => not_found(),
            e => e,
        })?;
    let (date, slot_id, meal, recipe_id): (NaiveDate, Option<i64>, String, Option<i64>) =
        meal_plan_entries::table
            .find(id)
            .select((
                meal_plan_entries::date,
                meal_plan_entries::slot_id,
                meal_plan_entries::meal,
                meal_plan_entries::recipe_id,
            ))
            .for_no_key_update()
            .first(conn)
            .await
            .optional()?
            .ok_or_else(not_found)?;
    let meal = Meal::from_db(&meal)
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("unknown meal {meal:?}")))?;
    Ok(Editable {
        plan,
        date,
        slot_id,
        meal,
        recipe_id,
    })
}

async fn update_entry(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateMealPlanEntry>,
) -> Result<Json<MealPlanEntry>, AppError> {
    if payload.group_id.is_some() || payload.personal.is_some() || payload.recipe_id.is_some() {
        return Err(AppError::Unprocessable(
            "the plan, the recipe and the kind of an entry cannot change; delete it and create a new one"
                .into(),
        ));
    }
    if let Some(date) = payload.date {
        check_date("date", date)?;
    }
    let text = payload.text.as_deref().map(normalize_text).transpose()?;
    if let Some(Some(servings)) = payload.servings {
        check_two_decimals("servings", servings)?;
    }

    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        let entry = editable_entry(conn, u_id, id).await?;
        if entry.recipe_id.is_some() && text.is_some() {
            return Err(AppError::Unprocessable(
                "text: only free-text entries have a text".into(),
            ));
        }
        if entry.recipe_id.is_none() && matches!(payload.servings, Some(Some(_))) {
            return Err(AppError::Unprocessable(
                "servings: only recipe entries have servings".into(),
            ));
        }

        let date = payload.date.unwrap_or(entry.date);
        let current = Some((entry.slot_id, entry.meal));
        let (slot_id, meal) =
            place(conn, entry.plan, payload.meal, payload.slot_id, current).await?;
        if meal != entry.meal {
            diesel::update(meal_plan_entries::table.find(id))
                .set(meal_plan_entries::meal.eq(meal.as_db()))
                .execute(conn)
                .await?;
        }
        if (date, slot_id) != (entry.date, entry.slot_id) {
            // A moved entry goes to the end of its new slot.
            let position = next_position(conn, entry.plan, date, slot_id).await?;
            diesel::update(meal_plan_entries::table.find(id))
                .set((
                    meal_plan_entries::date.eq(date),
                    meal_plan_entries::slot_id.eq(slot_id),
                    meal_plan_entries::position.eq(position),
                ))
                .execute(conn)
                .await?;
        }
        if let Some(text) = text {
            diesel::update(meal_plan_entries::table.find(id))
                .set(meal_plan_entries::text.eq(text))
                .execute(conn)
                .await?;
        }
        if let Some(servings) = payload.servings {
            diesel::update(meal_plan_entries::table.find(id))
                .set(meal_plan_entries::servings.eq(servings_value(servings)))
                .execute(conn)
                .await?;
        }
        diesel::update(meal_plan_entries::table.find(id))
            .set(meal_plan_entries::updated_at.eq(diesel::dsl::now))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;
    Ok(Json(fetch_entry(&mut conn, u_id, id).await?))
}

async fn delete_entry(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        editable_entry(conn, u_id, id).await?;
        delete_entries(conn, &[id]).await
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes entries. That clears them from the sources of shopping list items,
/// which bumps those lists' versions. So both are locked first, in the order in
/// which adding items does it, or the two at the same moment would deadlock.
pub async fn delete_entries(conn: &mut AsyncPgConnection, ids: &[i64]) -> Result<(), AppError> {
    // As strong as the deletion needs it: waiting for that later would be too late.
    diesel::sql_query("SELECT id FROM meal_plan_entries WHERE id = ANY($1) ORDER BY id FOR UPDATE")
        .bind::<Array<BigInt>, _>(ids)
        .execute(conn)
        .await?;
    diesel::sql_query(
        "SELECT l.id FROM shopping_lists l
         WHERE l.id IN (SELECT i.list_id FROM shopping_list_items i
                        JOIN shopping_list_item_sources s ON s.item_id = i.id
                        WHERE s.meal_plan_entry_id = ANY($1))
         ORDER BY l.id FOR UPDATE",
    )
    .bind::<Array<BigInt>, _>(ids)
    .execute(conn)
    .await?;
    diesel::delete(meal_plan_entries::table.filter(meal_plan_entries::id.eq_any(ids)))
        .execute(conn)
        .await?;
    Ok(())
}

#[derive(QueryableByName)]
struct NewId {
    #[diesel(sql_type = BigInt)]
    id: i64,
}

/// Id, date, recipe and slot of an entry to copy.
type SourceEntry = (i64, NaiveDate, Option<i64>, Option<i64>);

async fn copy_entries(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Json(payload): Json<CopyMealPlan>,
) -> Result<Json<MealPlanCopyResult>, AppError> {
    check_range(payload.from, payload.to, MAX_COPY_DAYS)?;
    check_date("targetFrom", payload.target_from)?;
    let offset = payload.target_from - payload.from;
    let target_to = payload.target_from + (payload.to - payload.from);
    check_date("targetFrom", target_to)?;
    let mut assigned: HashMap<i64, (NaiveDate, Option<i64>)> = HashMap::new();
    for a in &payload.assignments {
        if !(payload.target_from..=target_to).contains(&a.date) {
            return Err(AppError::Unprocessable(
                "assignments.date must be in the target range".into(),
            ));
        }
        if assigned.insert(a.entry_id, (a.date, a.slot_id)).is_some() {
            return Err(AppError::Unprocessable(
                "assignments.entryId must not repeat".into(),
            ));
        }
    }

    let mut conn = state.pool.get().await?;
    let (ids, skipped) = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let plan = locked_plan(conn, u_id, payload.group_id, PlanLock::Entries).await?;
            let target = match &payload.target {
                Some(target) => {
                    locked_plan(conn, u_id, target.group_id, PlanLock::Entries).await?
                }
                None => plan,
            };
            let slots = plan_slots(conn, plan).await?;
            let target_slots = plan_slots(conn, target).await?;
            if assigned
                .values()
                .filter_map(|(_, slot_id)| *slot_id)
                .any(|id| target_slots.iter().all(|s| s.id != id))
            {
                return Err(slot_not_in_plan("assignments.slotId"));
            }
            // Read the whole source first: a target overlapping the source must not
            // copy the copies again.
            let mut source = meal_plan_entries::table
                .left_join(slots_table::table)
                .filter(meal_plan_entries::date.between(payload.from, payload.to))
                .into_boxed();
            source = match plan {
                Plan::Personal(owner) => source.filter(meal_plan_entries::user_id.eq(owner)),
                Plan::Group(g_id) => source.filter(meal_plan_entries::group_id.eq(g_id)),
            };
            let source: Vec<SourceEntry> = source
                .order((
                    meal_plan_entries::date.asc(),
                    slots_table::position.nullable().asc().nulls_last(),
                    meal_plan_entries::position.asc(),
                    meal_plan_entries::id.asc(),
                ))
                .select((
                    meal_plan_entries::id,
                    meal_plan_entries::date,
                    meal_plan_entries::recipe_id,
                    meal_plan_entries::slot_id,
                ))
                .load(conn)
                .await?;
            if assigned
                .keys()
                .any(|id| source.iter().all(|(entry, ..)| entry != id))
            {
                return Err(AppError::Unprocessable(
                    "assignments.entryId must be an entry of the copied range".into(),
                ));
            }

            let mut visible: HashMap<i64, bool> = HashMap::new();
            let mut ids = Vec::with_capacity(source.len());
            let mut skipped = 0;
            for (source_id, date, recipe_id, slot_id) in source {
                if let Some(recipe_id) = recipe_id {
                    let ok = match visible.get(&recipe_id) {
                        Some(ok) => *ok,
                        None => {
                            let ok = recipe_visible(conn, target, recipe_id).await?;
                            visible.insert(recipe_id, ok);
                            ok
                        }
                    };
                    if !ok {
                        skipped += 1;
                        continue;
                    }
                }
                let (date, slot_id) = assigned.get(&source_id).copied().unwrap_or_else(|| {
                    let slot_id = if target == plan {
                        slot_id
                    } else {
                        slot_id.and_then(|id| slot_of_same_name(&slots, id, &target_slots))
                    };
                    (date + offset, slot_id)
                });
                // Without a slot the copy keeps the `meal` of the original.
                let meal = slot_id.and_then(|id| meal_of_slot(&target_slots, id));
                // One entry at a time so each lands after the ones copied before it.
                let position = next_position(conn, target, date, slot_id).await?;
                let row: Option<NewId> = diesel::sql_query(
                    "INSERT INTO meal_plan_entries
                         (user_id, group_id, date, slot_id, meal, position, recipe_id, text, servings, created_by)
                     SELECT $2, $3, $4, $5, COALESCE($6, s.meal), $7, s.recipe_id, s.text, s.servings, $8
                     FROM meal_plan_entries s WHERE s.id = $1
                     RETURNING id",
                )
                .bind::<BigInt, _>(source_id)
                .bind::<Nullable<BigInt>, _>(target.user_id())
                .bind::<Nullable<BigInt>, _>(target.group_id())
                .bind::<Date, _>(date)
                .bind::<Nullable<BigInt>, _>(slot_id)
                .bind::<Nullable<Text>, _>(meal.map(Meal::as_db))
                .bind::<Integer, _>(position)
                .bind::<BigInt, _>(u_id)
                .get_result(conn)
                .await
                .optional()?;
                // None: the original was deleted in the meantime.
                ids.extend(row.map(|r| r.id));
            }
            Ok((ids, skipped))
        })
        .await?;

    let data = if ids.is_empty() {
        Vec::new()
    } else {
        fetch_entries(
            &mut conn,
            u_id,
            EntryFilter {
                ids: Some(ids),
                ..EntryFilter::default()
            },
        )
        .await?
    };
    Ok(Json(MealPlanCopyResult { data, skipped }))
}
