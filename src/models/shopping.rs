//! Shopping lists (Foodly-FE #659): personal or per group, items with the
//! recipes (and plan entries) they were added for.
use serde::{Deserialize, Serialize};

use crate::models::recipe::present;

/// A list in `GET /shopping-lists`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShoppingListSummary {
    pub id: i64,
    /// `null` = the caller's personal list.
    pub group_id: Option<i64>,
    pub name: String,
    pub open_count: i64,
    pub total_count: i64,
    pub version: i64,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
pub struct ShoppingListSummaries {
    pub data: Vec<ShoppingListSummary>,
}

/// A recipe an item was added for; `recipeName` only with access to it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShoppingItemSource {
    pub recipe_id: i64,
    pub recipe_name: Option<String>,
    pub meal_plan_entry_id: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShoppingItem {
    pub id: i64,
    pub position: i32,
    pub name: String,
    pub ingredient_id: Option<i64>,
    pub category: String,
    #[serde(serialize_with = "serialize_amount")]
    pub amount: Option<f64>,
    pub unit: Option<String>,
    pub note: Option<String>,
    pub checked: bool,
    pub checked_by: Option<i64>,
    pub checked_at: Option<String>,
    pub created_by: Option<i64>,
    pub created_at: String,
    pub sources: Vec<ShoppingItemSource>,
}

/// `GET /shopping-lists/{id}` and the answer of every write on a list.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShoppingList {
    pub id: i64,
    pub group_id: Option<i64>,
    pub name: String,
    pub version: i64,
    pub created_by: Option<i64>,
    pub updated_at: String,
    /// Ordered by `position`, then `id`.
    pub items: Vec<ShoppingItem>,
}

/// Writes whole amounts as integers (`500`, not `500.0`), others as stored
/// (up to three decimals).
#[allow(clippy::ref_option, clippy::cast_possible_truncation)]
pub fn serialize_amount<S: serde::Serializer>(
    amount: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match amount {
        Some(n) if n.fract() == 0.0 && n.abs() < 1e15 => serializer.serialize_i64(*n as i64),
        Some(n) => serializer.serialize_f64(*n),
        None => serializer.serialize_none(),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateShoppingList {
    pub name: String,
    pub group_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct RenameShoppingList {
    pub name: String,
}

/// One item of `POST /shopping-lists/{id}/items`. Amounts arrive already
/// scaled to the planned servings; the server only merges.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewShoppingItem {
    pub name: String,
    pub ingredient_id: Option<i64>,
    pub amount: Option<f64>,
    pub unit: Option<String>,
    pub note: Option<String>,
    pub recipe_id: Option<i64>,
    pub meal_plan_entry_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct AddShoppingItems {
    pub items: Vec<NewShoppingItem>,
}

/// Body of `PATCH /shopping-lists/{id}/items/{itemId}`: absent fields stay,
/// `null` clears `amount`/`unit`/`note`. `checked` sets, it never toggles.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateShoppingItem {
    pub checked: Option<bool>,
    pub name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub amount: Option<Option<f64>>,
    #[serde(default, deserialize_with = "present")]
    pub unit: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub note: Option<Option<String>>,
    /// New index of the item in the list (0 = first); larger = last.
    pub position: Option<usize>,
}
