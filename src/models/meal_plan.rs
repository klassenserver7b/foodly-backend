//! Meal planner (Foodly-FE #658): entries per calendar day and slot (#841), in
//! the caller's personal plan or in a group's plan.
use chrono::NaiveDate;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::models::recipe::{ImageRef, present, serialize_size_number};

/// The meal of a day an entry belongs to, in the order of the day. Since the
/// slots only for apps from before them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Meal {
    Breakfast,
    Lunch,
    Dinner,
}

impl Meal {
    #[must_use]
    pub const fn as_db(self) -> &'static str {
        match self {
            Self::Breakfast => "breakfast",
            Self::Lunch => "lunch",
            Self::Dinner => "dinner",
        }
    }

    #[must_use]
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "breakfast" => Some(Self::Breakfast),
            "lunch" => Some(Self::Lunch),
            "dinner" => Some(Self::Dinner),
            _ => None,
        }
    }
}

/// A planned recipe as the caller may see it: without access (any more) only
/// the id, `name` and `mainImage` are `null` ("Kein Zugriff").
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MealPlanRecipe {
    pub id: i64,
    pub name: Option<String>,
    pub main_image: Option<ImageRef>,
}

/// One entry of a plan: a recipe (`recipe`) or a free text (`text`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MealPlanEntry {
    pub id: i64,
    /// `null` = the caller's personal plan.
    pub group_id: Option<i64>,
    pub date: NaiveDate,
    /// `null` = planned for the day without a slot („Überlegung“).
    pub slot_id: Option<i64>,
    /// Always set, for apps from before the slots.
    pub meal: Meal,
    pub position: i32,
    #[serde(serialize_with = "serialize_size_number")]
    pub servings: Option<f64>,
    pub text: Option<String>,
    pub created_by: Option<i64>,
    pub recipe: Option<MealPlanRecipe>,
}

#[derive(Debug, Serialize)]
pub struct MealPlanList {
    pub data: Vec<MealPlanEntry>,
}

/// One slot of a plan: a row of its days.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MealSlot {
    pub id: i64,
    /// `null` = the caller's personal plan.
    pub group_id: Option<i64>,
    pub name: String,
    pub icon: String,
    pub color: String,
    pub position: i32,
    /// `HH:MM`, local.
    pub time: Option<String>,
    #[serde(serialize_with = "serialize_size_number")]
    pub default_servings: Option<f64>,
    /// All entries, past ones too.
    pub entry_count: i64,
}

#[derive(Debug, Serialize)]
pub struct MealSlotList {
    pub data: Vec<MealSlot>,
}

/// Body of `POST /meal-plan/slots`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMealSlot {
    pub group_id: Option<i64>,
    pub name: String,
    pub icon: String,
    pub color: String,
    pub time: Option<String>,
    pub default_servings: Option<f64>,
}

/// Body of `PATCH /meal-plan/slots/{id}`: absent fields stay, `null` clears
/// `time` and `defaultServings`. The plan is fixed; `groupId` is only read to
/// reject it with a clear message.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMealSlot {
    pub name: Option<String>,
    pub icon: Option<String>,
    pub color: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub time: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub default_servings: Option<Option<f64>>,
    #[serde(default, deserialize_with = "present")]
    pub group_id: Option<Option<IgnoredAny>>,
}

/// Body of `PUT /meal-plan/slots/order`: all slots of the plan in their new order.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderMealSlots {
    pub group_id: Option<i64>,
    pub ids: Vec<i64>,
}

/// Query of `DELETE /meal-plan/slots/{id}`: what happens to its entries.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteMealSlot {
    pub move_to: Option<i64>,
    pub entries: Option<SlotEntries>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SlotEntries {
    Delete,
}

/// Response of `POST /meal-plan/copy`: the new entries and how many were left
/// out because their recipe is not visible to the plan.
#[derive(Debug, Serialize)]
pub struct MealPlanCopyResult {
    pub data: Vec<MealPlanEntry>,
    pub skipped: usize,
}

/// Query of `GET /meal-plan`. Without `groupId`/`personal` the personal plan
/// and the plans of all the caller's groups.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MealPlanQuery {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub group_id: Option<i64>,
    #[serde(default)]
    pub personal: bool,
}

/// Body of `POST /meal-plan/entries`; exactly one of `recipeId` and `text`, and
/// of `slotId` (may be `null`) and `meal`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMealPlanEntry {
    pub group_id: Option<i64>,
    pub date: NaiveDate,
    pub meal: Option<Meal>,
    #[serde(default, deserialize_with = "present")]
    pub slot_id: Option<Option<i64>>,
    pub recipe_id: Option<i64>,
    pub text: Option<String>,
    pub servings: Option<f64>,
}

/// Body of `PATCH /meal-plan/entries/{id}`: absent fields stay, `servings: null`
/// clears. `meal` or `slotId` move the entry, not both. Plan, recipe and kind are fixed; the fields that would change them
/// are only read to reject them with a clear message.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMealPlanEntry {
    pub date: Option<NaiveDate>,
    pub meal: Option<Meal>,
    #[serde(default, deserialize_with = "present")]
    pub slot_id: Option<Option<i64>>,
    #[serde(default, deserialize_with = "present")]
    pub servings: Option<Option<f64>>,
    pub text: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub group_id: Option<Option<IgnoredAny>>,
    #[serde(default, deserialize_with = "present")]
    pub personal: Option<Option<IgnoredAny>>,
    #[serde(default, deserialize_with = "present")]
    pub recipe_id: Option<Option<IgnoredAny>>,
}

/// Body of `POST /meal-plan/copy`: copies `from`..=`to` of one plan so that
/// `from` lands on `targetFrom`, into the same plan or into `target`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyMealPlan {
    pub group_id: Option<i64>,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub target_from: NaiveDate,
    /// The plan to copy into; without it the source's own.
    pub target: Option<CopyTarget>,
    /// Where single entries go, before the rule for all others.
    #[serde(default)]
    pub assignments: Vec<CopyAssignment>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyTarget {
    /// `null` = the caller's personal plan.
    #[serde(deserialize_with = "Option::deserialize")]
    pub group_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyAssignment {
    pub entry_id: i64,
    pub date: NaiveDate,
    /// A slot of the target plan; `null` = none. Has to be there: forgotten, it
    /// would silently take the entry out of its slot.
    #[serde(deserialize_with = "Option::deserialize")]
    pub slot_id: Option<i64>,
}
