//! Invite links (Foodly-FE #868): accepting one gives a role on a recipe or a
//! category (#872).
use serde::{Deserialize, Serialize};

use crate::models::public_link::PublicAuthor;
use crate::models::recipe::{ImageRef, RecipeRole};

/// An active invite link. `createdBy` is `null` once the creating account no
/// longer exists; `uses` counts the people who got their role through it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareInvite {
    pub id: i64,
    pub token: String,
    pub role: RecipeRole,
    pub created_at: String,
    pub created_by: Option<i64>,
    pub expires_at: Option<String>,
    pub max_uses: Option<i32>,
    pub uses: i64,
}

/// Body of `POST /recipes/{id}/invites` and `POST /categories/{id}/invites`. Kept as raw JSON so a wrong type gets
/// the same JSON error as a wrong value.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateShareInvite {
    #[serde(default)]
    pub role: Option<serde_json::Value>,
    #[serde(default)]
    pub expires_at: Option<serde_json::Value>,
    #[serde(default)]
    pub max_uses: Option<serde_json::Value>,
}

/// What an invite leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InviteKind {
    Recipe,
    Category,
}

/// What `GET /public/invites/{token}` shows without an account: enough to
/// decide, no user ids and nothing of the recipe beyond title and image.
/// `recipeCount` and the colours are for categories, `null` for a recipe;
/// `image` the other way round.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitePreview {
    pub kind: InviteKind,
    pub title: String,
    pub image: Option<ImageRef>,
    pub recipe_count: Option<i64>,
    pub color: Option<String>,
    pub color_light: Option<String>,
    pub color_dark: Option<String>,
    pub role: RecipeRole,
    pub inviter: PublicAuthor,
    pub expires_at: Option<String>,
}

/// Response of `POST /invites/{token}/accept`. `role` is the caller's effective
/// role afterwards; `changed` is `false` when they already had it or a higher one.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptedInvite {
    pub kind: InviteKind,
    pub id: i64,
    pub role: RecipeRole,
    pub changed: bool,
}
