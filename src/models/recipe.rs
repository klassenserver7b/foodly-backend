//! Domain models and data structures for recipes.
//!
//! This module contains the core structs used for representing recipes,
//! their ingredients, sections, and associated metadata.

use serde::{Deserialize, Serialize};

/// One user's rating, 1.00–5.00 in 0.25 steps (Foodly-FE #534).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRating {
    pub user: i64,
    pub rating: f64,
}

impl UserRating {
    /// Builds the wire value from the stored `user_ratings.rating_quarters`.
    #[must_use]
    pub fn from_quarters(user: i64, quarters: i16) -> Self {
        Self {
            user,
            rating: f64::from(quarters) / 4.0,
        }
    }
}

/// A user's effective role on a recipe: the highest over ownership, direct
/// shares, group shares and shared categories (view `recipe_access`,
/// Foodly-FE #598, #870).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecipeRole {
    Viewer,
    Editor,
    Owner,
}

impl RecipeRole {
    /// Parses `recipe_access.role`.
    #[must_use]
    pub fn from_db(role: &str) -> Option<Self> {
        match role {
            "owner" => Some(Self::Owner),
            "editor" => Some(Self::Editor),
            "viewer" => Some(Self::Viewer),
            _ => None,
        }
    }
}

/// Body of `PUT /recipes/{id}/ratings/me`.
#[derive(Debug, Deserialize)]
pub struct SetRating {
    pub rating: f64,
}

/// Converts a rating to the stored quarter count (4–20). `None` unless the
/// value is a multiple of 0.25 between 1 and 5. Multiples of 0.25 are exact
/// in binary floating point, so the `fract` check has no rounding slack.
#[must_use]
pub fn rating_to_quarters(rating: f64) -> Option<i16> {
    let quarters = rating * 4.0;
    if !(4.0..=20.0).contains(&quarters) || quarters.fract() != 0.0 {
        return None;
    }
    Some(quarters as i16)
}

/// Nutrition values per serving, stored as JSONB on the recipe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Nutrition {
    pub kcal: f64,
    pub fat: f64,
    pub carbs: f64,
    pub protein: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sugar: Option<f64>,
    /// Stored and returned like `sugar` (Foodly-FE #618).
    #[serde(
        default,
        rename = "saturatedFat",
        skip_serializing_if = "Option::is_none"
    )]
    pub saturated_fat: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fiber: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub salt: Option<f64>,
}

impl Nutrition {
    /// Every present value must be a finite number `>= 0`.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        [
            Some(self.kcal),
            Some(self.fat),
            Some(self.carbs),
            Some(self.protein),
            self.sugar,
            self.saturated_fat,
            self.fiber,
            self.salt,
        ]
        .into_iter()
        .flatten()
        .all(|v| v.is_finite() && v >= 0.0)
    }
}

/// Deserializes a present field (value or `null`) into `Some(..)`, so that
/// together with `#[serde(default)]` an absent field stays `None`: lets a
/// `PUT` tell "keep the old value" (absent) from "clear it" (`null`).
pub(crate) fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngredientRef {
    pub id: i64,
    pub name: String,
}

/// A lightweight reference to an image, embedded in Recipe responses.
///
/// Provides the `hash` needed to construct the serve URL (`GET /images/{hash}`)
/// plus the `name` for display. Write bodies keep sending bare image IDs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageRef {
    pub id: i64,
    pub hash: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeIngredient<I = IngredientRef> {
    #[serde(skip_deserializing, default)]
    pub id: i64,
    pub ingredient: Option<I>,
    pub text: Option<String>,
    pub amount: Option<String>,
    pub amount_prefix: Option<String>,
    pub unit: Option<String>,
    /// The catalog alias the line was entered with (e.g. "Mehl" for
    /// "Weizenmehl Type 405"); `None` = show the catalog name.
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Section<I = IngredientRef> {
    #[serde(skip_deserializing, default)]
    pub id: i64,
    pub name: Option<String>,
    pub ingredients: Vec<RecipeIngredient<I>>,
    pub steps: Vec<String>,
}

/// The core `Recipe` entity representing a complete recipe in the system.
///
/// Contains metadata, lists of ingredients structured by `Section`, and
/// associated imagery and tags.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Recipe {
    pub id: i64,
    pub owner: i64,
    #[serde(default)]
    pub editors: Vec<i64>,
    #[serde(default)]
    pub viewers: Vec<i64>,
    /// Groups the recipe is shared with as editor.
    #[serde(default)]
    pub editor_groups: Vec<i64>,
    /// Groups the recipe is shared with as viewer.
    #[serde(default)]
    pub viewer_groups: Vec<i64>,
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub source: Option<String>,
    #[serde(default)]
    pub rating: Vec<UserRating>,
    pub time: Option<String>,
    pub work_minutes: Option<i32>,
    pub overall_minutes: Option<i32>,
    #[serde(serialize_with = "crate::models::recipe::serialize_size_number")]
    pub size_number: Option<f64>,
    pub size_text: Option<String>,
    /// Reference size or form shown next to the servings ("1 Auflaufform (30×20 cm)", #634);
    /// TagText like `size_text`, display only, never scaled.
    pub size_note: Option<String>,
    #[serde(default)]
    pub notes: Vec<String>,
    pub main_image: Option<ImageRef>,
    #[serde(default)]
    pub images: Vec<ImageRef>,
    #[serde(default)]
    pub sections: Vec<Section>,
    /// Detail only; `null` when the recipe has none.
    #[serde(default)]
    pub nutrition: Option<Nutrition>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    /// Grows with every change visible in this response for any user
    /// (content, images, ratings, shares, owner); `updated_at` only moves on
    /// content changes. See migration 025.
    #[serde(default)]
    pub sync_version: i64,
    /// When the requesting user gained access: the earliest over all their
    /// access paths (`created_at` for the owner, the share's `added_at`,
    /// for a group share the later of share and joining the group).
    #[serde(default)]
    pub my_access_since: Option<String>,
    /// The requesting user's effective role.
    #[serde(default)]
    pub my_role: Option<RecipeRole>,
    /// The highest role (`editor` or `viewer`) shared categories pass on for
    /// this recipe, to anyone; `null` = not shared through a category.
    #[serde(default)]
    pub category_share: Option<RecipeRole>,
}

/// One entry of `GET /recipes/sync-state`: what a client compares to decide
/// whether its cached copy of the recipe is stale. `my_role` and
/// `my_access_since` are per user and change without a new `sync_version`
/// (e.g. on joining a group).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeSyncState {
    pub id: i64,
    pub sync_version: i64,
    pub my_role: Option<RecipeRole>,
    pub my_access_since: String,
}

// For List endpoint
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipePreview {
    pub id: i64,
    pub owner: i64,
    pub editors: Vec<i64>,
    pub viewers: Vec<i64>,
    pub editor_groups: Vec<i64>,
    pub viewer_groups: Vec<i64>,
    pub name: String,
    pub tags: Vec<String>,
    pub source: Option<String>,
    pub rating: Vec<UserRating>,
    pub time: Option<String>,
    pub work_minutes: Option<i32>,
    pub overall_minutes: Option<i32>,
    #[serde(serialize_with = "crate::models::recipe::serialize_size_number")]
    pub size_number: Option<f64>,
    pub size_text: Option<String>,
    /// Reference size or form shown next to the servings ("1 Auflaufform (30×20 cm)", #634);
    /// TagText like `size_text`, display only, never scaled.
    pub size_note: Option<String>,
    pub main_image: Option<ImageRef>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub sync_version: i64,
    pub my_access_since: Option<String>,
    pub my_role: Option<RecipeRole>,
    /// See [`Recipe::category_share`].
    pub category_share: Option<RecipeRole>,
}

impl From<Recipe> for RecipePreview {
    fn from(recipe: Recipe) -> Self {
        Self {
            id: recipe.id,
            owner: recipe.owner,
            editors: recipe.editors,
            viewers: recipe.viewers,
            editor_groups: recipe.editor_groups,
            viewer_groups: recipe.viewer_groups,
            name: recipe.name,
            tags: recipe.tags,
            source: recipe.source,
            rating: recipe.rating,
            time: recipe.time,
            work_minutes: recipe.work_minutes,
            overall_minutes: recipe.overall_minutes,
            size_number: recipe.size_number,
            size_text: recipe.size_text,
            size_note: recipe.size_note,
            main_image: recipe.main_image,
            created_at: recipe.created_at,
            updated_at: recipe.updated_at,
            sync_version: recipe.sync_version,
            my_access_since: recipe.my_access_since,
            my_role: recipe.my_role,
            category_share: recipe.category_share,
        }
    }
}

// Input Models
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRecipeIngredient {
    pub ingredient: Option<i64>,
    pub text: Option<String>,
    pub amount: Option<String>,
    pub amount_prefix: Option<String>,
    pub unit: Option<String>,
    /// Must be an alias of `ingredient` (any case); missing = `None`. See
    /// `link_ingredient_lines` in the recipe helpers.
    #[serde(default)]
    pub display_name: Option<String>,
}

impl CreateRecipeIngredient {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.ingredient.is_some() || {
            self.text
                .as_ref()
                .is_some_and(|text| !text.trim().is_empty())
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSection {
    pub name: Option<String>,
    pub ingredients: Vec<CreateRecipeIngredient>,
    pub steps: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRecipe {
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub source: Option<String>,
    pub time: Option<String>,
    pub work_minutes: Option<i32>,
    pub overall_minutes: Option<i32>,
    pub size_number: Option<f64>,
    pub size_text: Option<String>,
    /// Missing = `null` (#634), so writes from older clients clear it.
    #[serde(default)]
    pub size_note: Option<String>,
    #[serde(default)]
    pub notes: Vec<String>,
    pub main_image: Option<i64>,
    #[serde(default)]
    pub images: Vec<i64>,
    #[serde(default)]
    pub sections: Vec<CreateSection>,
    /// `None` = field absent (keep on update, none on create),
    /// `Some(None)` = `null` (clear).
    #[serde(default, deserialize_with = "present")]
    pub nutrition: Option<Option<Nutrition>>,
    /// Only read by `PUT /recipes/{id}`: the `updatedAt` the client last saw.
    /// If set and the recipe changed since, the update is rejected with 409
    /// `STALE_RECIPE`; if absent or `null`, the last write wins. Kept as a raw
    /// JSON value so any unparsable value (wrong type included) can be answered
    /// with 400 instead of the extractor's 422.
    #[serde(default)]
    pub base_updated_at: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RecipeSearchQuery {
    pub filters: Option<RecipeFilters>,
    pub sort: Option<RecipeSort>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeFilters {
    pub categories: Option<Vec<i64>>,
    pub tags: Option<Vec<String>>,
    pub ingredients: Option<Vec<i64>>,
    pub max_work_time: Option<i32>,
    pub access_rights: Option<Vec<RecipeAccessRights>>,
    pub share_states: Option<Vec<RecipeShareState>>,
    /// Recipes shared with this group, directly or through a category, in
    /// either role.
    pub group: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeSort {
    pub field: String,
    pub order: Order,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecipeAccessRights {
    Owner,
    Editor,
    Viewer,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecipeShareState {
    Private,
    Shared,
    Collaborative,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Order {
    Asc,
    Desc,
}

/// Writes whole servings as an integer (`4`, not `4.0`) as before #634, fractions as they are
/// (`2.5`). The value comes from NUMERIC(6,2), so a whole number fits an `i64` exactly.
#[allow(clippy::ref_option, clippy::cast_possible_truncation)]
pub fn serialize_size_number<S: serde::Serializer>(
    size: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match size {
        Some(n) if n.fract() == 0.0 => serializer.serialize_i64(*n as i64),
        Some(n) => serializer.serialize_f64(*n),
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::rating_to_quarters;

    #[test]
    fn accepts_quarter_steps_between_one_and_five() {
        assert_eq!(rating_to_quarters(1.0), Some(4));
        assert_eq!(rating_to_quarters(4.25), Some(17));
        assert_eq!(rating_to_quarters(4.0), Some(16));
        assert_eq!(rating_to_quarters(5.0), Some(20));
    }

    #[test]
    fn rejects_other_values() {
        for r in [
            4.3,
            0.75,
            5.25,
            0.0,
            -1.0,
            4.125,
            f64::NAN,
            f64::INFINITY,
            1e300,
        ] {
            assert_eq!(rating_to_quarters(r), None, "{r}");
        }
    }
}
