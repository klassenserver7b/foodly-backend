//! Slots of the meal planner (Foodly-FE #841): the rows of a day, own ones per
//! plan. Apps from before the slots know only the three meals: every entry
//! keeps a `meal` for them, and what they send as `meal` lands in the slot
//! with that `standard_meal`.
//!
//! Every person of a plan manages its slots (#842).
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::{Array, BigInt, Double, Integer, Nullable, Text};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use crate::api::rest::groups::visible_group;
use crate::api::rest::meal_plan::{Plan, delete_entries, servings_value};
use crate::models::meal_plan::{
    CreateMealSlot, DeleteMealSlot, Meal, MealSlot, MealSlotList, OrderMealSlots, UpdateMealSlot,
};
use crate::schema::{groups, meal_plan_entries, meal_slots, users};
use crate::services::validation::{check_two_decimals, is_creatable_icon_ref};
use crate::{AppState, error::AppError};

pub const MAX_SLOTS: usize = 12;
pub const MAX_SLOT_NAME_CHARS: usize = 30;

/// What a transaction is about to change in a plan.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PlanLock {
    /// Entries: any number at a time.
    Entries,
    /// Slots: alone, no entry comes or goes meanwhile.
    Slots,
}

/// The caller's personal plan, or the group's plan if the caller is one of its
/// persons (404 otherwise), with its user or group row locked for the rest of
/// the transaction. Taken before any lock on entries or slots: in the other
/// order, moving an entry and deleting its slot at the same moment would
/// deadlock.
pub async fn locked_plan(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    group_id: Option<i64>,
    lock: PlanLock,
) -> Result<Plan, AppError> {
    let Some(g_id) = group_id else {
        let row = users::table.find(u_id).select(users::id);
        let _: i64 = match lock {
            PlanLock::Entries => row.for_share().first(conn).await?,
            PlanLock::Slots => row.for_no_key_update().first(conn).await?,
        };
        return Ok(Plan::Personal(u_id));
    };
    let row = groups::table.find(g_id).select(groups::id);
    let _: Option<i64> = match lock {
        PlanLock::Entries => row.for_share().first(conn).await.optional()?,
        PlanLock::Slots => row.for_no_key_update().first(conn).await.optional()?,
    };
    // Only now: whoever left the group while this waited is out.
    visible_group(conn, g_id, u_id).await?;
    Ok(Plan::Group(g_id))
}

/// Gives a new plan its standard slots (migration 038 for the plans from before).
pub async fn create_default_slots(
    conn: &mut AsyncPgConnection,
    plan: Plan,
) -> Result<(), AppError> {
    diesel::sql_query(
        "INSERT INTO meal_slots (user_id, group_id, name, icon, color, position, standard_meal)
         SELECT $1, $2, name, icon, color, position, standard_meal FROM default_meal_slots",
    )
    .bind::<Nullable<BigInt>, _>(plan.user_id())
    .bind::<Nullable<BigInt>, _>(plan.group_id())
    .execute(conn)
    .await?;
    Ok(())
}

/// What placing an entry needs to know of a slot.
pub struct SlotRef {
    pub id: i64,
    pub name: String,
    pub standard_meal: Option<Meal>,
}

/// The slots of `plan` in their order. For a write under [`locked_plan`], so none
/// goes meanwhile.
pub async fn plan_slots(
    conn: &mut AsyncPgConnection,
    plan: Plan,
) -> Result<Vec<SlotRef>, AppError> {
    let rows: Vec<(i64, String, Option<String>)> = meal_slots::table
        .filter(
            meal_slots::user_id
                .eq(plan.user_id())
                .or(meal_slots::group_id.eq(plan.group_id())),
        )
        .order((meal_slots::position, meal_slots::id))
        .select((meal_slots::id, meal_slots::name, meal_slots::standard_meal))
        .load(conn)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, meal)| SlotRef {
            id,
            name,
            standard_meal: meal.as_deref().and_then(Meal::from_db),
        })
        .collect())
}

/// The slot an app from before the slots means with `meal`; `None` once it is deleted.
pub fn slot_of_meal(slots: &[SlotRef], meal: Meal) -> Option<i64> {
    slots
        .iter()
        .find(|s| s.standard_meal == Some(meal))
        .map(|s| s.id)
}

/// The `meal` such an app sees for an entry in slot `id`: its own, else that of
/// the nearest standard slot before it. `None` when the plan has no such slot.
pub fn meal_of_slot(slots: &[SlotRef], id: i64) -> Option<Meal> {
    let at = slots.iter().position(|s| s.id == id)?;
    let before = slots[..=at].iter().rev().find_map(|s| s.standard_meal);
    Some(before.unwrap_or_else(|| {
        if slots.iter().any(|s| s.standard_meal.is_some()) {
            Meal::Breakfast
        } else {
            Meal::Dinner
        }
    }))
}

/// The slot of another plan with the name that slot `id` has in `slots`, whatever
/// the case.
pub fn slot_of_same_name(slots: &[SlotRef], id: i64, others: &[SlotRef]) -> Option<i64> {
    let name = slots.iter().find(|s| s.id == id)?.name.to_lowercase();
    others
        .iter()
        .find(|s| s.name.to_lowercase() == name)
        .map(|s| s.id)
}

pub fn slot_not_in_plan(field: &str) -> AppError {
    AppError::Coded(
        StatusCode::UNPROCESSABLE_ENTITY,
        "SLOT_NOT_IN_PLAN",
        format!("{field}: not a slot of this plan"),
    )
}

#[derive(QueryableByName)]
struct SlotRow {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Nullable<BigInt>)]
    group_id: Option<i64>,
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Text)]
    icon: String,
    #[diesel(sql_type = Text)]
    color: String,
    #[diesel(sql_type = Integer)]
    position: i32,
    #[diesel(sql_type = Nullable<Text>)]
    time: Option<String>,
    #[diesel(sql_type = Nullable<Double>)]
    default_servings: Option<f64>,
    #[diesel(sql_type = BigInt)]
    entry_count: i64,
}

/// The slots of all the caller's plans: the personal one, then each group's;
/// with `ids` only those.
async fn fetch_slots(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    ids: Option<Vec<i64>>,
) -> Result<Vec<MealSlot>, AppError> {
    let rows: Vec<SlotRow> = diesel::sql_query(
        "SELECT s.id, s.group_id, s.name, s.icon, s.color, s.position, s.time,
                s.default_servings::float8 AS default_servings,
                (SELECT count(*) FROM meal_plan_entries e WHERE e.slot_id = s.id) AS entry_count
         FROM meal_slots s
         WHERE (s.user_id = $1 OR s.group_id IN (
                    SELECT id FROM groups WHERE owner_id = $1
                    UNION SELECT group_id FROM group_members WHERE user_id = $1))
           AND ($2::bigint[] IS NULL OR s.id = ANY($2))
         ORDER BY s.group_id NULLS FIRST, s.position, s.id",
    )
    .bind::<BigInt, _>(u_id)
    .bind::<Nullable<Array<BigInt>>, _>(ids)
    .load(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| MealSlot {
            id: row.id,
            group_id: row.group_id,
            name: row.name,
            icon: row.icon,
            color: row.color,
            position: row.position,
            time: row.time,
            default_servings: row.default_servings,
            entry_count: row.entry_count,
        })
        .collect())
}

pub async fn list_slots(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
) -> Result<Json<MealSlotList>, AppError> {
    let mut conn = state.pool.get().await?;
    let data = fetch_slots(&mut conn, u_id, None).await?;
    Ok(Json(MealSlotList { data }))
}

fn normalize_slot_name(name: &str) -> Result<String, AppError> {
    let name = name.trim();
    if !(1..=MAX_SLOT_NAME_CHARS).contains(&name.chars().count()) {
        return Err(AppError::Unprocessable(format!(
            "name must be 1 to {MAX_SLOT_NAME_CHARS} characters"
        )));
    }
    Ok(name.to_owned())
}

fn check_icon(icon: &str) -> Result<(), AppError> {
    if is_creatable_icon_ref(icon) {
        Ok(())
    } else {
        Err(AppError::Unprocessable(
            "icon must be an icon reference like lucide:coffee".into(),
        ))
    }
}

/// `#rrggbb`, stored in lower case.
fn normalize_color(color: &str) -> Result<String, AppError> {
    let hex = color.strip_prefix('#').unwrap_or_default();
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(color.to_ascii_lowercase())
    } else {
        Err(AppError::Unprocessable("color must be #rrggbb".into()))
    }
}

/// `HH:MM`, 00:00 to 23:59. Such times sort as text.
fn check_time(time: &str) -> Result<(), AppError> {
    let valid = match time.as_bytes() {
        [h1, h2, b':', m1, m2] => {
            [h1, h2, m1, m2].iter().all(|b| b.is_ascii_digit()) && time < "24:00" && *m1 < b'6'
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(AppError::Unprocessable("time must be HH:MM".into()))
    }
}

/// A slot as the rules for its plan see it.
struct PlanSlot {
    id: i64,
    name: String,
    time: Option<String>,
}

/// The plan's slots in their order, for a change under [`PlanLock::Slots`].
async fn slots_to_change(
    conn: &mut AsyncPgConnection,
    plan: Plan,
) -> Result<Vec<PlanSlot>, AppError> {
    let rows: Vec<(i64, String, Option<String>)> = meal_slots::table
        .filter(
            meal_slots::user_id
                .eq(plan.user_id())
                .or(meal_slots::group_id.eq(plan.group_id())),
        )
        .order((meal_slots::position, meal_slots::id))
        .select((meal_slots::id, meal_slots::name, meal_slots::time))
        .load(conn)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, time)| PlanSlot { id, name, time })
        .collect())
}

/// The plan of slot `id`, locked for changing its slots; 404 unless the caller
/// belongs to it.
async fn plan_of_slot(conn: &mut AsyncPgConnection, u_id: i64, id: i64) -> Result<Plan, AppError> {
    let not_found = || AppError::NotFound("Meal slot not found".into());
    let find = || {
        meal_slots::table
            .find(id)
            .select((meal_slots::user_id, meal_slots::group_id))
    };
    let (owner, group_id): (Option<i64>, Option<i64>) =
        find().first(conn).await.optional()?.ok_or_else(not_found)?;
    if owner.is_some_and(|owner| owner != u_id) {
        return Err(not_found());
    }
    let plan = locked_plan(conn, u_id, group_id, PlanLock::Slots)
        .await
        .map_err(|e| match e {
            AppError::NotFound(_) => not_found(),
            e => e,
        })?;
    // Gone while this waited for the lock?
    find()
        .first::<(Option<i64>, Option<i64>)>(conn)
        .await
        .optional()?
        .ok_or_else(not_found)?;
    Ok(plan)
}

/// 409 when another slot of the plan than `except` has this name. In Rust, as
/// `lower()` would follow the database's locale.
fn check_name_free(slots: &[PlanSlot], name: &str, except: Option<i64>) -> Result<(), AppError> {
    let name = name.to_lowercase();
    if slots
        .iter()
        .any(|s| Some(s.id) != except && s.name.to_lowercase() == name)
    {
        return Err(conflict(
            "SLOT_NAME_TAKEN",
            "another slot of this plan has this name",
        ));
    }
    Ok(())
}

fn conflict(code: &'static str, message: &str) -> AppError {
    AppError::Coded(StatusCode::CONFLICT, code, message.into())
}

/// The order with slot `id` once put before the first slot with a later time, at
/// the end without one. From then on the order set by hand counts.
fn order_by_time(slots: &[PlanSlot], id: i64, time: &str) -> Vec<i64> {
    let others: Vec<&PlanSlot> = slots.iter().filter(|s| s.id != id).collect();
    let at = others
        .iter()
        .position(|s| s.time.as_deref().is_some_and(|t| t > time))
        .unwrap_or(others.len());
    let mut ids: Vec<i64> = others.iter().map(|s| s.id).collect();
    ids.insert(at, id);
    ids
}

async fn store_order(conn: &mut AsyncPgConnection, ids: &[i64]) -> Result<(), AppError> {
    diesel::sql_query(
        "UPDATE meal_slots s SET position = o.at - 1
         FROM unnest($1::bigint[]) WITH ORDINALITY AS o (id, at)
         WHERE s.id = o.id AND s.position <> o.at - 1",
    )
    .bind::<Array<BigInt>, _>(ids)
    .execute(conn)
    .await?;
    Ok(())
}

async fn fetch_slot(
    conn: &mut AsyncPgConnection,
    u_id: i64,
    id: i64,
) -> Result<MealSlot, AppError> {
    fetch_slots(conn, u_id, Some(vec![id]))
        .await?
        .pop()
        .ok_or_else(|| AppError::NotFound("Meal slot not found".into()))
}

pub async fn create_slot(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Json(payload): Json<CreateMealSlot>,
) -> Result<(StatusCode, Json<MealSlot>), AppError> {
    let name = normalize_slot_name(&payload.name)?;
    check_icon(&payload.icon)?;
    let color = normalize_color(&payload.color)?;
    if let Some(time) = &payload.time {
        check_time(time)?;
    }
    if let Some(servings) = payload.default_servings {
        check_two_decimals("defaultServings", servings)?;
    }

    let mut conn = state.pool.get().await?;
    let slot = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let plan = locked_plan(conn, u_id, payload.group_id, PlanLock::Slots).await?;
            let slots = slots_to_change(conn, plan).await?;
            if slots.len() >= MAX_SLOTS {
                return Err(conflict(
                    "TOO_MANY_SLOTS",
                    &format!("a plan has at most {MAX_SLOTS} slots"),
                ));
            }
            check_name_free(&slots, &name, None)?;
            let id: i64 = diesel::insert_into(meal_slots::table)
                .values((
                    meal_slots::user_id.eq(plan.user_id()),
                    meal_slots::group_id.eq(plan.group_id()),
                    meal_slots::name.eq(name),
                    meal_slots::icon.eq(payload.icon),
                    meal_slots::color.eq(color),
                    meal_slots::position.eq(0),
                    meal_slots::time.eq(&payload.time),
                    meal_slots::default_servings.eq(servings_value(payload.default_servings)),
                ))
                .returning(meal_slots::id)
                .get_result(conn)
                .await?;
            let ids = payload.time.as_ref().map_or_else(
                || slots.iter().map(|s| s.id).chain([id]).collect(),
                |time| order_by_time(&slots, id, time),
            );
            store_order(conn, &ids).await?;
            fetch_slot(conn, u_id, id).await
        })
        .await?;
    Ok((StatusCode::CREATED, Json(slot)))
}

pub async fn update_slot(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateMealSlot>,
) -> Result<Json<MealSlot>, AppError> {
    if payload.group_id.is_some() {
        return Err(AppError::Unprocessable(
            "the plan of a slot cannot change".into(),
        ));
    }
    let name = payload
        .name
        .as_deref()
        .map(normalize_slot_name)
        .transpose()?;
    if let Some(icon) = &payload.icon {
        check_icon(icon)?;
    }
    let color = payload.color.as_deref().map(normalize_color).transpose()?;
    if let Some(Some(time)) = &payload.time {
        check_time(time)?;
    }
    if let Some(Some(servings)) = payload.default_servings {
        check_two_decimals("defaultServings", servings)?;
    }

    let mut conn = state.pool.get().await?;
    let slot = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let plan = plan_of_slot(conn, u_id, id).await?;
            let slots = slots_to_change(conn, plan).await?;
            let slot = meal_slots::table.find(id);
            if let Some(name) = name {
                check_name_free(&slots, &name, Some(id))?;
                diesel::update(slot)
                    .set(meal_slots::name.eq(name))
                    .execute(conn)
                    .await?;
            }
            if let Some(icon) = payload.icon {
                diesel::update(slot)
                    .set(meal_slots::icon.eq(icon))
                    .execute(conn)
                    .await?;
            }
            if let Some(color) = color {
                diesel::update(slot)
                    .set(meal_slots::color.eq(color))
                    .execute(conn)
                    .await?;
            }
            if let Some(servings) = payload.default_servings {
                diesel::update(slot)
                    .set(meal_slots::default_servings.eq(servings_value(servings)))
                    .execute(conn)
                    .await?;
            }
            // The time it already has moves nothing: a form that sends every field
            // must not undo the order set by hand.
            let before = slots.iter().find(|s| s.id == id);
            if let Some(time) = payload.time
                && before.is_some_and(|s| s.time != time)
            {
                diesel::update(slot)
                    .set(meal_slots::time.eq(&time))
                    .execute(conn)
                    .await?;
                if let Some(time) = &time {
                    store_order(conn, &order_by_time(&slots, id, time)).await?;
                }
            }
            fetch_slot(conn, u_id, id).await
        })
        .await?;
    Ok(Json(slot))
}

pub async fn order_slots(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Json(payload): Json<OrderMealSlots>,
) -> Result<Json<MealSlotList>, AppError> {
    let mut conn = state.pool.get().await?;
    let data = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let plan = locked_plan(conn, u_id, payload.group_id, PlanLock::Slots).await?;
            let slots = slots_to_change(conn, plan).await?;
            let mut has: Vec<i64> = slots.iter().map(|s| s.id).collect();
            let mut wanted = payload.ids.clone();
            has.sort_unstable();
            wanted.sort_unstable();
            if has != wanted {
                return Err(conflict(
                    "SLOTS_CHANGED",
                    "ids must be exactly the slots of the plan",
                ));
            }
            store_order(conn, &payload.ids).await?;
            fetch_slots(conn, u_id, Some(payload.ids)).await
        })
        .await?;
    Ok(Json(MealSlotList { data }))
}

pub async fn delete_slot(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    Query(query): Query<DeleteMealSlot>,
) -> Result<StatusCode, AppError> {
    if query.move_to.is_some() && query.entries.is_some() {
        return Err(AppError::Unprocessable(
            "use either moveTo or entries, not both".into(),
        ));
    }
    if query.move_to == Some(id) {
        return Err(AppError::Unprocessable(
            "moveTo must be another slot".into(),
        ));
    }

    let mut conn = state.pool.get().await?;
    conn.transaction::<_, AppError, _>(async move |conn| {
        let plan = plan_of_slot(conn, u_id, id).await?;
        let slots = plan_slots(conn, plan).await?;
        if slots.len() == 1 {
            return Err(conflict("LAST_SLOT", "a plan keeps at least one slot"));
        }
        // By id, see `delete_entries`.
        let entries: Vec<i64> = meal_plan_entries::table
            .filter(meal_plan_entries::slot_id.eq(id))
            .order(meal_plan_entries::id)
            .select(meal_plan_entries::id)
            .for_update()
            .load(conn)
            .await?;
        if let Some(target) = query.move_to {
            // As the plan is now, still with the slot that goes: the same `meal` as the
            // entries that are in the target already.
            let meal = meal_of_slot(&slots, target).ok_or_else(|| slot_not_in_plan("moveTo"))?;
            move_entries(conn, id, target, meal).await?;
        } else if query.entries.is_some() {
            delete_entries(conn, &entries).await?;
        } else if !entries.is_empty() {
            return Err(conflict(
                "SLOT_NOT_EMPTY",
                "the slot has entries: move them (moveTo) or delete them (entries=delete)",
            ));
        }
        diesel::delete(meal_slots::table.find(id))
            .execute(conn)
            .await?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Appends the entries of slot `from` to slot `to` of the same plan, day by day
/// in their order.
async fn move_entries(
    conn: &mut AsyncPgConnection,
    from: i64,
    to: i64,
    meal: Meal,
) -> Result<(), AppError> {
    diesel::sql_query(
        "UPDATE meal_plan_entries e
         SET slot_id = $2, meal = $3, position = m.base + m.at, updated_at = now()
         FROM (SELECT s.id,
                      (row_number() OVER (PARTITION BY s.date ORDER BY s.position, s.id))::int - 1
                          AS at,
                      (SELECT COALESCE(MAX(t.position) + 1, 0) FROM meal_plan_entries t
                       WHERE t.slot_id = $2 AND t.date = s.date) AS base
               FROM meal_plan_entries s WHERE s.slot_id = $1) m
         WHERE e.id = m.id",
    )
    .bind::<BigInt, _>(from)
    .bind::<BigInt, _>(to)
    .bind::<Text, _>(meal.as_db())
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(meals: &[Option<Meal>]) -> Vec<SlotRef> {
        (1..)
            .zip(meals)
            .map(|(id, &standard_meal)| SlotRef {
                id,
                name: String::new(),
                standard_meal,
            })
            .collect()
    }

    #[test]
    fn an_own_slot_shows_as_the_standard_slot_before_it() {
        use Meal::{Breakfast, Dinner, Lunch};
        // Snack, Frühstück, Mittag, Kaffee, Abend, Nachts
        let plan = slots(&[None, Some(Breakfast), Some(Lunch), None, Some(Dinner), None]);
        let meals: Vec<_> = (1..=6).map(|id| meal_of_slot(&plan, id).unwrap()).collect();
        assert_eq!(meals, [Breakfast, Breakfast, Lunch, Lunch, Dinner, Dinner]);
        assert_eq!(meal_of_slot(&plan, 7), None);
        // Before the first standard slot it is breakfast, whichever one that is.
        assert_eq!(
            meal_of_slot(&slots(&[None, Some(Dinner)]), 1),
            Some(Breakfast)
        );
        assert_eq!(meal_of_slot(&slots(&[None, None]), 2), Some(Dinner));
    }

    #[test]
    fn a_time_puts_a_slot_before_the_first_later_one() {
        let slot = |id: i64, time: Option<&str>| PlanSlot {
            id,
            name: String::new(),
            time: time.map(Into::into),
        };
        let plan = [
            slot(1, Some("08:00")),
            slot(2, None),
            slot(3, Some("18:00")),
            slot(4, Some("12:00")),
        ];
        assert_eq!(order_by_time(&plan, 9, "10:00"), [1, 2, 9, 3, 4]);
        assert_eq!(order_by_time(&plan, 1, "07:00"), [2, 1, 3, 4]);
        // The same time is not later.
        assert_eq!(order_by_time(&plan, 9, "18:00"), [1, 2, 3, 4, 9]);
    }

    #[test]
    fn times_and_colors() {
        for ok in ["00:00", "09:30", "23:59"] {
            assert!(check_time(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "9:30", "24:00", "29:00", "12:60", "12:3a", "12-30", "12:30:00", "١٢:30",
        ] {
            assert!(check_time(bad).is_err(), "{bad}");
        }
        assert_eq!(normalize_color("#AbCdE0").unwrap(), "#abcde0");
        for bad in ["", "abcdef", "#abc", "#abcdeg", "#abcdeü"] {
            assert!(normalize_color(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_meal_finds_its_standard_slot() {
        let plan = slots(&[None, Some(Meal::Dinner), Some(Meal::Lunch)]);
        assert_eq!(slot_of_meal(&plan, Meal::Lunch), Some(3));
        assert_eq!(slot_of_meal(&plan, Meal::Breakfast), None);
    }
}
