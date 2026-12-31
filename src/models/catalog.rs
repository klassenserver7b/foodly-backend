//! Catalog data models (Tags, Ingredients).

use crate::models::recipe::AlwaysNull;
use serde::Serialize;

/// One entry of `GET /api/v1/tags`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Tag {
    /// `name`, or `name~icon` for a variant with an icon (#763).
    pub id: String,
    /// What is shown, searched and compared.
    pub name: String,
    /// Icon ref (`lucide:…`, `tabler:…`, `fluent:…`) or `None`.
    pub icon: Option<String>,
    /// Shipped apps test `svg !== null` and would load every icon from the removed route if the
    /// field were missing.
    pub svg: AlwaysNull,
    /// All recipes with this tag, of all users (global like hashtags, #694).
    pub recipe_count: i64,
    /// Of those, the user's own recipes.
    pub own_count: i64,
}

/// One entry of the ingredient catalog (`GET /api/v1/ingredients`).
///
/// Every `Option` is `null` when the value is unknown, never 0.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ingredient {
    pub id: i64,
    pub name: String,
    pub plural: Option<String>,
    pub weight_plural: Option<bool>,
    pub category: String,
    pub aliases: Vec<String>,
    pub density_g_per_ml: Option<f64>,
    pub piece_weight_g: Option<f64>,
    pub unit_weights: Vec<UnitWeight>,
    /// `null` when every value is unknown.
    pub nutrition_per_100g: Option<NutritionPer100g>,
    pub nutrition_source: Option<String>,
}

/// Grams of one (normalized) unit of an ingredient, e.g. `{ "unit": "stück", "grams": 80 }`.
#[derive(Serialize)]
pub struct UnitWeight {
    pub unit: String,
    pub grams: f64,
}

/// Nutrition values per 100 g of an ingredient.
#[derive(Serialize)]
pub struct NutritionPer100g {
    pub kcal: Option<f64>,
    pub fat: Option<f64>,
    /// Part of `fat`, never more than it.
    #[serde(rename = "saturatedFat")]
    pub saturated_fat: Option<f64>,
    pub carbs: Option<f64>,
    pub sugar: Option<f64>,
    pub protein: Option<f64>,
    pub fiber: Option<f64>,
    pub salt: Option<f64>,
}

impl NutritionPer100g {
    /// `None` when every value is unknown, so the API sends `null` instead of an
    /// object full of `null`s.
    #[must_use]
    pub const fn known(self) -> Option<Self> {
        if self.kcal.is_none()
            && self.fat.is_none()
            && self.saturated_fat.is_none()
            && self.carbs.is_none()
            && self.sugar.is_none()
            && self.protein.is_none()
            && self.fiber.is_none()
            && self.salt.is_none()
        {
            None
        } else {
            Some(self)
        }
    }
}

#[derive(Serialize)]
pub struct CatalogResponse<T> {
    pub data: Vec<T>,
}
