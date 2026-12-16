use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub profile_picture: Option<String>,
}

/// `GET /users/me`: the user plus whether they are an admin (Foodly-FE #602).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Me {
    #[serde(flatten)]
    pub user: User,
    pub is_admin: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserUpdatePayload {
    pub name: Option<String>,
    pub email: Option<String>,
    /// Required (and verified) when `email` changes.
    #[serde(default)]
    pub current_password: Option<String>,
    /// The caller's own refresh token: it survives the revocation that
    /// follows an email change. Without it every session is revoked.
    #[serde(default)]
    pub refresh_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPutPayload {
    pub name: String,
    pub email: String,
    /// Required (and verified) when `email` changes.
    #[serde(default)]
    pub current_password: Option<String>,
    /// See [`UserUpdatePayload::refresh_token`].
    #[serde(default)]
    pub refresh_token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UserSearchQuery {
    pub q: String,
    pub limit: Option<i64>,
}

/// Query for the bulk lookup: comma-separated ids (`?ids=2,3,5`).
#[derive(Debug, Deserialize)]
pub struct UserBulkQuery {
    pub ids: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserSearchItem {
    pub id: i64,
    pub name: String,
    pub profile_picture: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct UserSearchResponse {
    pub data: Vec<UserSearchItem>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilePictureResponse {
    pub profile_picture: String,
}
