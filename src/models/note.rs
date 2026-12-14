//! A user's private note on a recipe.

use serde::{Deserialize, Serialize};

/// `GET`/`PUT /recipes/{id}/notes/me` response. Without a note the text is
/// empty and `updatedAt` is `null`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    pub text: String,
    pub updated_at: Option<String>,
}

/// `PUT /recipes/{id}/notes/me` body.
#[derive(Debug, Clone, Deserialize)]
pub struct NotePayload {
    pub text: String,
}
