//! Slots of the meal planner (Foodly-FE #841): the rows of a day, own ones per
//! plan. Apps from before the slots know only the three meals: every entry
//! keeps a `meal` for them, and what they send as `meal` lands in the slot
//! with that `standard_meal`.
use axum::{Extension, Json, extract::State, http::StatusCode};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Double, Integer, Nullable, Text};
use diesel_async::{AsyncPgConnection, RunQueryDsl};

use crate::api::rest::meal_plan::Plan;
use crate::models::meal_plan::{Meal, MealSlot, MealSlotList};
use crate::schema::meal_slots;
use crate::{AppState, error::AppError};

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
    pub standard_meal: Option<Meal>,
}

/// The slots of `plan` in their order, kept from being deleted for the rest of
/// the transaction.
pub async fn plan_slots(
    conn: &mut AsyncPgConnection,
    plan: Plan,
) -> Result<Vec<SlotRef>, AppError> {
    let rows: Vec<(i64, Option<String>)> = meal_slots::table
        .filter(
            meal_slots::user_id
                .eq(plan.user_id())
                .or(meal_slots::group_id.eq(plan.group_id())),
        )
        .order((meal_slots::position, meal_slots::id))
        .select((meal_slots::id, meal_slots::standard_meal))
        .for_key_share()
        .load(conn)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, meal)| SlotRef {
            id,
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

pub fn slot_not_in_plan() -> AppError {
    AppError::Coded(
        StatusCode::UNPROCESSABLE_ENTITY,
        "SLOT_NOT_IN_PLAN",
        "slotId: not a slot of this plan".into(),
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

/// The slots of all the caller's plans: the personal one, then each group's.
async fn fetch_slots(conn: &mut AsyncPgConnection, u_id: i64) -> Result<Vec<MealSlot>, AppError> {
    let rows: Vec<SlotRow> = diesel::sql_query(
        "SELECT s.id, s.group_id, s.name, s.icon, s.color, s.position, s.time,
                s.default_servings::float8 AS default_servings,
                (SELECT count(*) FROM meal_plan_entries e WHERE e.slot_id = s.id) AS entry_count
         FROM meal_slots s
         WHERE s.user_id = $1 OR s.group_id IN (
                   SELECT id FROM groups WHERE owner_id = $1
                   UNION SELECT group_id FROM group_members WHERE user_id = $1)
         ORDER BY s.group_id NULLS FIRST, s.position, s.id",
    )
    .bind::<BigInt, _>(u_id)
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
    let data = fetch_slots(&mut conn, u_id).await?;
    Ok(Json(MealSlotList { data }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(meals: &[Option<Meal>]) -> Vec<SlotRef> {
        (1..)
            .zip(meals)
            .map(|(id, &standard_meal)| SlotRef { id, standard_meal })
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
    fn a_meal_finds_its_standard_slot() {
        let plan = slots(&[None, Some(Meal::Dinner), Some(Meal::Lunch)]);
        assert_eq!(slot_of_meal(&plan, Meal::Lunch), Some(3));
        assert_eq!(slot_of_meal(&plan, Meal::Breakfast), None);
    }
}
