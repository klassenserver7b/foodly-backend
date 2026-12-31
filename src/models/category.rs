//! Categories: a user's ordered lists of recipes, which can be shared with
//! people and groups (Foodly-FE #870, #871).
use serde::{Deserialize, Serialize};

use crate::models::recipe::RecipeRole;

/// A category as the requesting user sees it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Category {
    pub id: i64,
    /// The owner.
    pub user: i64,
    pub name: String,
    /// The recipes the requesting user sees in it; for the owner also those
    /// they added and can no longer read.
    pub recipes: Vec<i64>,
    /// Position among the requesting user's categories.
    pub order: i32,
    pub color: String,
    pub color_light: Option<String>,
    pub color_dark: Option<String>,
    pub my_role: RecipeRole,
    /// Shared with at least one person or group.
    pub shared: bool,
    /// Of `recipes`, those the requesting user added.
    pub my_recipes: Vec<i64>,
    /// Of `recipes`, those the owner cannot pass on, so nobody else sees them
    /// here. Only the owner gets them, for others the list is empty.
    pub private_recipes: Vec<i64>,
    /// Whether the category has an active public link (Foodly-FE #872). Everyone
    /// in it learns that, the link itself only the owner sees.
    pub has_public_link: bool,
}

/// The role a category is shared in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShareRole {
    Editor,
    Viewer,
}

impl ShareRole {
    #[must_use]
    pub const fn as_db(self) -> &'static str {
        match self {
            Self::Editor => "editor",
            Self::Viewer => "viewer",
        }
    }
}

/// Body of `PUT /categories/{id}/members/{userId}` and `.../groups/{groupId}`.
#[derive(Debug, Deserialize)]
pub struct SetCategoryRole {
    pub role: ShareRole,
}

/// Response of `GET /categories/{id}/members`: everyone the category is shared
/// with, besides its owner.
#[derive(Debug, Serialize)]
pub struct CategoryMembers {
    pub owner: i64,
    pub members: Vec<CategoryMember>,
    pub groups: Vec<CategoryGroup>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryMember {
    pub user_id: i64,
    pub role: String,
    pub added_at: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryGroup {
    pub group_id: i64,
    pub name: String,
    pub role: String,
    pub added_at: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateCategory {
    pub name: String,
    pub color: String,
    #[serde(rename = "colorLight")]
    pub color_light: Option<String>,
    #[serde(rename = "colorDark")]
    pub color_dark: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateCategoryRecipes {
    #[serde(rename = "recipeIds")]
    pub recipe_ids: Vec<i64>,
}

#[derive(Debug, Deserialize)]
pub struct ReorderCategories {
    #[serde(rename = "categoryIds")]
    pub category_ids: Vec<i64>,
}

#[derive(Debug, Serialize)]
pub struct CategoryOrderPair {
    pub id: i64,
    pub order: i32,
}

#[derive(Debug, Serialize)]
pub struct CategoryOrderResponse {
    pub data: Vec<CategoryOrderPair>,
}

/// Response of `GET /recipes/{id}/access`.
#[derive(Debug, Serialize)]
pub struct RecipeCategoryAccess {
    pub categories: Vec<CategoryPassingOn>,
}

/// A shared category a recipe is in, without its name. `role` is the highest it
/// passes on, `personCount` everyone in it, its owner included.
#[derive(Debug, Serialize, diesel::QueryableByName)]
#[serde(rename_all = "camelCase")]
pub struct CategoryPassingOn {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub owner_id: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub added_by: i64,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub role: String,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub person_count: i64,
}
