//! Shopping lists (Foodly-FE #659): personal or per group, items with the
//! recipes (and plan entries) they were added for.
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::models::recipe::present;

/// The ingredient categories in catalog order, which is also a list's default
/// order. The same list as in the checks of migrations 014, 028 and 034.
pub const CATEGORIES: [&str; 18] = [
    "gemuese",
    "obst",
    "kraeuter",
    "gewuerze",
    "getreide_mehl",
    "nudeln_reis",
    "huelsenfruechte",
    "nuesse_samen",
    "milchprodukte_eier",
    "fleisch",
    "fisch",
    "oele_fette",
    "backzutaten",
    "brot_backwaren",
    "zucker_suesses",
    "saucen_wuerzmittel",
    "getraenke",
    DEFAULT_CATEGORY,
];

/// The category of an item without a catalog ingredient.
pub const DEFAULT_CATEGORY: &str = "sonstiges";

/// Every category once: the stored order, without categories the catalog no
/// longer has, then those it has gained since in catalog order.
pub fn complete_category_order(stored: Option<Vec<String>>) -> Vec<String> {
    let mut seen = HashSet::new();
    stored
        .unwrap_or_default()
        .into_iter()
        .filter(|c| CATEGORIES.contains(&c.as_str()))
        .chain(CATEGORIES.map(str::to_owned))
        .filter(|c| seen.insert(c.clone()))
        .collect()
}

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
    /// What this source contributes, as sent; `null` = without an amount, or
    /// unknown.
    #[serde(serialize_with = "serialize_amount")]
    pub amount: Option<f64>,
    pub unit: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShoppingItem {
    pub id: i64,
    pub position: i32,
    pub name: String,
    pub ingredient_id: Option<i64>,
    /// The category that applies: the list's choice for the ingredient, else
    /// the default at the time the item was added.
    pub category: String,
    /// What resetting `category` leads to: the ingredient's catalog category,
    /// `sonstiges` without one.
    pub default_category: String,
    #[serde(serialize_with = "serialize_amount")]
    pub amount: Option<f64>,
    pub unit: Option<String>,
    pub note: Option<String>,
    pub checked: bool,
    pub checked_by: Option<i64>,
    pub checked_at: Option<String>,
    pub created_by: Option<i64>,
    pub created_at: String,
    /// Something without a recipe went into this item.
    pub manual: bool,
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
    /// All categories, in the list's own order or in catalog order.
    pub category_order: Vec<String>,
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

/// Body of `PUT /shopping-lists/{id}/category-order`. `null` resets to the
/// catalog order; a missing field is an error, not a reset.
#[derive(Debug, Deserialize)]
pub struct SetCategoryOrder {
    #[serde(deserialize_with = "Option::deserialize")]
    pub order: Option<Vec<String>>,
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
/// `null` clears `amount`/`unit`/`note` and resets `category`. `checked` sets,
/// it never toggles.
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
    /// Applies to the ingredient in this list, not only to this item.
    #[serde(default, deserialize_with = "present")]
    pub category: Option<Option<String>>,
    /// New index of the item in the list (0 = first); larger = last.
    pub position: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::{CATEGORIES, complete_category_order};

    #[test]
    fn category_order_is_completed() {
        assert_eq!(complete_category_order(None), CATEGORIES);
        let stored = ["sonstiges", "abgeschafft", "obst", "obst"].map(str::to_owned);
        let order = complete_category_order(Some(stored.to_vec()));
        assert_eq!(order[..4], ["sonstiges", "obst", "gemuese", "kraeuter"]);
        assert_eq!(order.len(), CATEGORIES.len());
    }
}
