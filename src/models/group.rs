//! Groups: user-curated lists of people. A recipe shared with a group, as
//! editor or viewer, is shared with every current person of the group, its
//! owner included (Foodly-FE #598, replaces decision F1 a).
use serde::{Deserialize, Serialize};

/// A group as returned by the API. `members` never contains the `owner`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Group {
    pub id: i64,
    pub name: String,
    pub owner: i64,
    pub members: Vec<i64>,
}

#[derive(Debug, Deserialize)]
pub struct CreateGroup {
    pub name: String,
    #[serde(default)]
    pub members: Vec<i64>,
}

/// Partial update: absent fields stay unchanged.
#[derive(Debug, Deserialize)]
pub struct UpdateGroup {
    pub name: Option<String>,
    pub members: Option<Vec<i64>>,
}

#[derive(Debug, Serialize)]
pub struct GroupList {
    pub data: Vec<Group>,
}

/// Body of `PUT /recipes/{id}/editors` and `PUT /recipes/{id}/viewers`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetRecipeMembers {
    pub user_ids: Vec<i64>,
}

/// Body of `PUT /recipes/{id}/owner`: the editor who becomes the new owner.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferOwnership {
    pub user_id: i64,
}

/// Body of `PUT /recipes/{id}/groups`: replaces all group shares.
#[derive(Debug, Deserialize)]
pub struct SetRecipeGroups {
    pub editors: Vec<i64>,
    pub viewers: Vec<i64>,
}

/// Response of the share endpoints: all shares after the change, since
/// setting one list can also remove entries from another.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeMembers {
    pub editors: Vec<i64>,
    pub viewers: Vec<i64>,
    pub editor_groups: Vec<i64>,
    pub viewer_groups: Vec<i64>,
}
