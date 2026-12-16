//! Groups: user-curated lists of people for sharing a recipe with several
//! users at once. A group grants no access by itself (decision F1 a).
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

/// Response of both share endpoints: the two lists after the change, since
/// setting one list can also remove users from the other.
#[derive(Debug, Serialize)]
pub struct RecipeMembers {
    pub editors: Vec<i64>,
    pub viewers: Vec<i64>,
}
