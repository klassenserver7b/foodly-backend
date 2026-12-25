//! Public read-only recipe links (Foodly-FE #515): anyone with the token reads
//! the current state of one recipe without an account.
use serde::{Deserialize, Serialize};

use crate::models::recipe::{ImageRef, Nutrition, Section};

/// An active public link of a recipe or category. `createdBy` is `null` once the creating
/// account no longer exists.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicLink {
    pub id: i64,
    pub token: String,
    pub created_at: String,
    pub created_by: Option<i64>,
    pub expires_at: Option<String>,
}

/// Body of `POST /recipes/{id}/public-links`. `expiresAt` absent or `null`
/// means the link never expires; kept as raw JSON so a wrong type answers 400
/// like a malformed timestamp.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePublicLink {
    #[serde(default)]
    pub expires_at: Option<serde_json::Value>,
}

/// Body of `POST /recipes/from-public-link`: either `recipeToken`, or
/// `categoryToken` with the `recipeId` of one of the category's recipes.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyFromPublicLink {
    pub recipe_token: Option<String>,
    pub category_token: Option<String>,
    pub recipe_id: Option<i64>,
}

/// A category as `GET /public/categories/{token}` shows it. No ids of users and
/// nobody it is shared with, only the owner's display name.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicCategory {
    pub name: String,
    pub color: String,
    pub color_light: Option<String>,
    pub color_dark: Option<String>,
    pub owner: PublicAuthor,
    pub recipes: Vec<PublicRecipePreview>,
}

/// A recipe in the list of a [`PublicCategory`]; `id` is for
/// `GET /public/categories/{token}/recipes/{recipeId}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicRecipePreview {
    pub id: i64,
    pub name: String,
    pub tags: Vec<String>,
    pub time: Option<String>,
    pub work_minutes: Option<i32>,
    pub overall_minutes: Option<i32>,
    pub main_image: Option<ImageRef>,
}

/// The author as the public view shows them: the display name only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicAuthor {
    pub display_name: String,
}

/// A catalog ingredient in the public view. The catalog itself needs a login,
/// so the plural comes along, with names and `null`s as in `GET /ingredients`
/// (Foodly-FE #896).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicIngredientRef {
    pub id: i64,
    pub name: String,
    pub plural: Option<String>,
    pub weight_plural: Option<bool>,
}

/// A recipe as `GET /public/recipes/{token}` shows it: the recipe content
/// only. No ids of users, no shares, ratings, comments or personal notes.
/// `notes` are the recipe's own notes (its description), not personal notes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicRecipe {
    pub name: String,
    pub author: PublicAuthor,
    pub tags: Vec<String>,
    pub source: Option<String>,
    pub time: Option<String>,
    pub work_minutes: Option<i32>,
    pub overall_minutes: Option<i32>,
    #[serde(serialize_with = "crate::models::recipe::serialize_size_number")]
    pub size_number: Option<f64>,
    pub size_text: Option<String>,
    pub size_note: Option<String>,
    pub notes: Vec<String>,
    pub main_image: Option<ImageRef>,
    pub images: Vec<ImageRef>,
    pub sections: Vec<Section<PublicIngredientRef>>,
    pub nutrition: Option<Nutrition>,
    pub updated_at: String,
}
