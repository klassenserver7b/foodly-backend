//! Comments on a recipe, visible to everyone with access to it.

use serde::{Deserialize, Serialize};

/// A comment as returned by the comment endpoints; `user` is the author's id.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub id: i64,
    pub user: i64,
    pub text: String,
    pub created_at: String,
}

/// `POST /recipes/{id}/comments` body.
#[derive(Debug, Clone, Deserialize)]
pub struct CommentPayload {
    pub text: String,
}
