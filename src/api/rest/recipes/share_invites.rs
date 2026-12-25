//! Invite links to a recipe (Foodly-FE #868) or a category (#872).
//!
//! `GET/POST /recipes/{id}/invites` and `DELETE /recipes/{id}/invites/{inviteId}`:
//! same permissions and rules as the public links ([`super::public_links`]).
//! Those of a category are in [`crate::api::rest::category_links`].
//! `GET /public/invites/{token}` (no auth): what the link leads to.
//! `POST /invites/{token}/accept`: the caller becomes a direct editor or viewer.
//! Not to be confused with the registration codes in [`crate::services::invites`].
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use chrono::{DateTime, Utc};
use diesel::pg::Pg;
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::{Bool, Nullable, Timestamptz};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use super::public_links::{
    LinkTarget, MAX_ACTIVE_LINKS, check_link_active, generate_token, parse_expires_at,
};
use super::{PaginatedResponse, helpers, sharing};
use crate::api::rest::{categories, category_sharing};
use crate::models::category::ShareRole;
use crate::models::public_link::PublicAuthor;
use crate::models::recipe::{ImageRef, RecipeRole};
use crate::models::share_invite::{AcceptedInvite, CreateShareInvite, InvitePreview, ShareInvite};
use crate::schema::{
    category_active_recipes, images, recipes, share_invite_uses, share_invites, user_categories,
    users,
};
use crate::{AppState, error::AppError};

/// Largest `maxUses` of an invite; the table has the same CHECK (033).
pub const MAX_INVITE_USES: i32 = 100;

/// Routes under `/api/v1/invites` (with auth).
pub fn invites_router() -> Router<AppState> {
    Router::new().route("/{token}/accept", post(accept_invite))
}

fn stored_role(role: &str) -> Result<RecipeRole, AppError> {
    RecipeRole::from_db(role)
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("unknown invite role {role:?}")))
}

fn parse_role(raw: Option<&serde_json::Value>) -> Result<sharing::Role, AppError> {
    match raw.and_then(serde_json::Value::as_str) {
        Some("editor") => Ok(sharing::Role::Editor),
        Some("viewer") => Ok(sharing::Role::Viewer),
        _ => Err(AppError::Unprocessable(
            "role must be \"editor\" or \"viewer\"".into(),
        )),
    }
}

/// `maxUses`: absent or `null` = no limit.
fn parse_max_uses(raw: Option<&serde_json::Value>) -> Result<Option<i32>, AppError> {
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    raw.as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| (1..=MAX_INVITE_USES).contains(n))
        .map(Some)
        .ok_or_else(|| {
            AppError::Unprocessable(format!(
                "maxUses must be a whole number from 1 to {MAX_INVITE_USES}"
            ))
        })
}

type InviteFilter = Box<dyn BoxableExpression<share_invites::table, Pg, SqlType = Nullable<Bool>>>;

/// The invites of the target.
fn of(target: LinkTarget) -> InviteFilter {
    match target {
        LinkTarget::Recipe(id) => Box::new(share_invites::recipe_id.eq(id)),
        LinkTarget::Category(id) => Box::new(share_invites::category_id.eq(id)),
    }
}

/// The target's active invites, newest first. A used-up invite is still active:
/// its participants can open it, and it can be revoked.
pub(in crate::api::rest) async fn active_invites(
    conn: &mut AsyncPgConnection,
    target: LinkTarget,
) -> Result<PaginatedResponse<ShareInvite>, AppError> {
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        i64,
        String,
        String,
        DateTime<Utc>,
        Option<i64>,
        Option<DateTime<Utc>>,
        Option<i32>,
        Option<i64>,
    )> = share_invites::table
        .filter(of(target))
        .filter(share_invites::revoked_at.is_null())
        .filter(
            share_invites::expires_at
                .is_null()
                .or(share_invites::expires_at.gt(Utc::now())),
        )
        .order((share_invites::created_at.desc(), share_invites::id.desc()))
        .select((
            share_invites::id,
            share_invites::token,
            share_invites::role,
            share_invites::created_at,
            share_invites::created_by,
            share_invites::expires_at,
            share_invites::max_uses,
            share_invite_uses::table
                .filter(share_invite_uses::invite_id.eq(share_invites::id))
                .count()
                .single_value(),
        ))
        .load(conn)
        .await?;
    let data = rows
        .into_iter()
        .map(
            |(id, token, role, created_at, created_by, expires_at, max_uses, uses)| {
                Ok(ShareInvite {
                    id,
                    token,
                    role: stored_role(&role)?,
                    created_at: created_at.to_rfc3339(),
                    created_by,
                    expires_at: expires_at.map(|t| t.to_rfc3339()),
                    max_uses,
                    uses: uses.unwrap_or(0),
                })
            },
        )
        .collect::<Result<_, AppError>>()?;
    Ok(PaginatedResponse {
        data,
        cursor: None,
        total: None,
    })
}

/// Creates an invite. The caller holds the lock on the target, so the cap
/// holds.
pub(in crate::api::rest) async fn insert_invite(
    conn: &mut AsyncPgConnection,
    target: LinkTarget,
    u_id: i64,
    payload: &CreateShareInvite,
) -> Result<ShareInvite, AppError> {
    let role = parse_role(payload.role.as_ref())?;
    let expires_at = parse_expires_at(payload.expires_at.as_ref())?;
    let max_uses = parse_max_uses(payload.max_uses.as_ref())?;

    if active_invites(conn, target).await?.data.len() as i64 >= MAX_ACTIVE_LINKS {
        return Err(AppError::Conflict(format!(
            "a {} has at most {MAX_ACTIVE_LINKS} active invite links",
            target.noun()
        )));
    }

    let (recipe_id, category_id) = match target {
        LinkTarget::Recipe(id) => (Some(id), None),
        LinkTarget::Category(id) => (None, Some(id)),
    };
    let (id, token, created_at): (i64, String, DateTime<Utc>) =
        diesel::insert_into(share_invites::table)
            .values((
                share_invites::recipe_id.eq(recipe_id),
                share_invites::category_id.eq(category_id),
                share_invites::role.eq(role.as_db()),
                share_invites::token.eq(generate_token()),
                share_invites::created_by.eq(u_id),
                share_invites::expires_at.eq(expires_at),
                share_invites::max_uses.eq(max_uses),
            ))
            .returning((
                share_invites::id,
                share_invites::token,
                share_invites::created_at,
            ))
            .get_result(conn)
            .await?;
    Ok(ShareInvite {
        id,
        token,
        role: role.into(),
        created_at: created_at.to_rfc3339(),
        created_by: Some(u_id),
        expires_at: expires_at.map(|t| t.to_rfc3339()),
        max_uses,
        uses: 0,
    })
}

/// Revokes an invite of the target; whoever accepted it keeps their role.
/// Revoking it again (or an expired one) is fine; an invite of another target
/// or an unknown id is 404.
pub(in crate::api::rest) async fn revoke(
    conn: &mut AsyncPgConnection,
    target: LinkTarget,
    invite_id: i64,
) -> Result<StatusCode, AppError> {
    let found = diesel::update(
        share_invites::table
            .filter(share_invites::id.eq(invite_id))
            .filter(of(target)),
    )
    .set(
        share_invites::revoked_at.eq(diesel::dsl::sql::<Nullable<Timestamptz>>(
            "COALESCE(revoked_at, now())",
        )),
    )
    .execute(conn)
    .await?;
    if found == 0 {
        return Err(not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn list_invites(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(r_id): Path<i64>,
) -> Result<Json<PaginatedResponse<ShareInvite>>, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_edit(r_id, u_id, &mut conn).await?;
    let invites = active_invites(&mut conn, LinkTarget::Recipe(r_id)).await?;
    Ok(Json(invites))
}

pub(super) async fn create_invite(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Json(payload): Json<CreateShareInvite>,
) -> Result<(StatusCode, Json<ShareInvite>), AppError> {
    let mut conn = state.pool.get().await?;

    let invite = conn
        .transaction::<_, AppError, _>(async move |conn| {
            // The lock comes before the role check: someone being removed by a
            // concurrent share change must not get a link back in.
            let (_, caller_role) = sharing::lock_for_sharing(conn, r_id, u_id).await?;
            if caller_role < RecipeRole::Editor {
                return Err(AppError::Forbidden);
            }
            insert_invite(conn, LinkTarget::Recipe(r_id), u_id, &payload).await
        })
        .await?;
    Ok((StatusCode::CREATED, Json(invite)))
}

pub(super) async fn revoke_invite(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((r_id, invite_id)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_edit(r_id, u_id, &mut conn).await?;
    revoke(&mut conn, LinkTarget::Recipe(r_id), invite_id).await
}

/// The target of an invite row; the table's CHECK allows exactly one.
fn invite_target(recipe_id: Option<i64>, category_id: Option<i64>) -> Result<LinkTarget, AppError> {
    recipe_id
        .map(LinkTarget::Recipe)
        .or_else(|| category_id.map(LinkTarget::Category))
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("invite without a target")))
}

/// Shows what an invite leads to without using it up. A used-up invite still
/// answers 200: without auth the server cannot tell whether a participant asks.
pub(super) async fn preview_invite(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<InvitePreview>, AppError> {
    let mut conn = state.pool.get().await?;

    #[allow(clippy::type_complexity)]
    let (r_id, c_id, role, created_by, expires_at, revoked_at): (
        Option<i64>,
        Option<i64>,
        String,
        Option<i64>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
    ) = share_invites::table
        .filter(share_invites::token.eq(&token))
        .select((
            share_invites::recipe_id,
            share_invites::category_id,
            share_invites::role,
            share_invites::created_by,
            share_invites::expires_at,
            share_invites::revoked_at,
        ))
        .first(&mut conn)
        .await
        .optional()?
        .ok_or_else(not_found)?;
    check_link_active(expires_at, revoked_at)?;

    let target = invite_target(r_id, c_id)?;
    let shown = match target {
        LinkTarget::Recipe(id) => preview_recipe(&mut conn, id).await?,
        LinkTarget::Category(id) => preview_category(&mut conn, id).await?,
    };
    let inviter: String = users::table
        .filter(users::id.eq(created_by.unwrap_or(shown.owner_id)))
        .select(users::name)
        .first(&mut conn)
        .await?;

    Ok(Json(InvitePreview {
        kind: target.into(),
        title: shown.title,
        image: shown.image,
        recipe_count: shown.recipe_count,
        color: shown.color,
        color_light: shown.color_light,
        color_dark: shown.color_dark,
        role: stored_role(&role)?,
        inviter: PublicAuthor {
            display_name: inviter,
        },
        expires_at: expires_at.map(|t| t.to_rfc3339()),
    }))
}

struct Previewed {
    owner_id: i64,
    title: String,
    image: Option<ImageRef>,
    recipe_count: Option<i64>,
    color: Option<String>,
    color_light: Option<String>,
    color_dark: Option<String>,
}

async fn preview_recipe(conn: &mut AsyncPgConnection, r_id: i64) -> Result<Previewed, AppError> {
    let (title, owner_id, main_image_id): (String, i64, Option<i64>) = recipes::table
        .filter(recipes::id.eq(r_id))
        .select((recipes::name, recipes::owner_id, recipes::main_image_id))
        .first(conn)
        .await?;
    let image = match main_image_id {
        Some(id) => images::table
            .filter(images::id.eq(id))
            .select((images::id, images::hash, images::name))
            .first::<(i64, String, Option<String>)>(conn)
            .await
            .optional()?
            .map(|(id, hash, name)| ImageRef { id, hash, name }),
        None => None,
    };
    Ok(Previewed {
        owner_id,
        title,
        image,
        recipe_count: None,
        color: None,
        color_light: None,
        color_dark: None,
    })
}

/// `recipe_count` is what a new participant will see, without the recipes only
/// the owner sees in it.
async fn preview_category(conn: &mut AsyncPgConnection, c_id: i64) -> Result<Previewed, AppError> {
    let (title, owner_id, color, color_light, color_dark): (
        String,
        i64,
        String,
        Option<String>,
        Option<String>,
    ) = user_categories::table
        .filter(user_categories::id.eq(c_id))
        .select((
            user_categories::name,
            user_categories::user_id,
            user_categories::color,
            user_categories::color_light,
            user_categories::color_dark,
        ))
        .first(conn)
        .await?;
    let count: i64 = category_active_recipes::table
        .filter(category_active_recipes::category_id.eq(c_id))
        .filter(category_active_recipes::rank.is_not_null())
        .count()
        .get_result(conn)
        .await?;
    Ok(Previewed {
        owner_id,
        title,
        image: None,
        recipe_count: Some(count),
        color: Some(color),
        color_light,
        color_dark,
    })
}

/// Makes the caller a direct editor or viewer of the recipe or category. Everyone redeems
/// an invite once; opening it again with the role still in place changes and
/// counts nothing, even when it is used up.
async fn accept_invite(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(token): Path<String>,
) -> Result<Json<AcceptedInvite>, AppError> {
    let mut conn = state.pool.get().await?;

    let accepted = conn
        .transaction::<_, AppError, _>(async move |conn| {
            let (r_id, c_id): (Option<i64>, Option<i64>) = share_invites::table
                .filter(share_invites::token.eq(&token))
                .select((share_invites::recipe_id, share_invites::category_id))
                .first(conn)
                .await
                .optional()?
                .ok_or_else(not_found)?;
            // The lock the share lists take: no accept interleaves with them or
            // with another accept, so neither `maxUses` nor the list limit is
            // exceeded. The invite is read again under its own lock, because
            // revoking it does not lock the target.
            let target = invite_target(r_id, c_id)?;
            let current = lock_target(conn, target, u_id).await?;
            #[allow(clippy::type_complexity)]
            let (invite_id, role, expires_at, revoked_at, max_uses): (
                i64,
                String,
                Option<DateTime<Utc>>,
                Option<DateTime<Utc>>,
                Option<i32>,
            ) = share_invites::table
                .filter(share_invites::token.eq(&token))
                .select((
                    share_invites::id,
                    share_invites::role,
                    share_invites::expires_at,
                    share_invites::revoked_at,
                    share_invites::max_uses,
                ))
                .for_no_key_update()
                .first(conn)
                .await
                .optional()?
                .ok_or_else(not_found)?;
            check_link_active(expires_at, revoked_at)?;
            let invited = stored_role(&role)?;
            if let Some(current) = current
                && current >= invited
            {
                return Ok(AcceptedInvite {
                    kind: target.into(),
                    id: target.id(),
                    role: current,
                    changed: false,
                });
            }

            let used_by: Vec<i64> = share_invite_uses::table
                .filter(share_invite_uses::invite_id.eq(invite_id))
                .select(share_invite_uses::user_id)
                .load(conn)
                .await?;
            if used_by.contains(&u_id) {
                return Err(AppError::Coded(
                    StatusCode::CONFLICT,
                    "INVITE_ALREADY_USED",
                    "You have already used this invite; ask for a new one".into(),
                ));
            }
            if max_uses.is_some_and(|max| used_by.len() as i64 >= i64::from(max)) {
                return Err(AppError::Coded(
                    StatusCode::GONE,
                    "INVITE_USED_UP",
                    "This invite has reached its number of people".into(),
                ));
            }

            let is_editor = invited == RecipeRole::Editor;
            match target {
                LinkTarget::Recipe(id) => {
                    let list = if is_editor {
                        sharing::Role::Editor
                    } else {
                        sharing::Role::Viewer
                    };
                    sharing::add_member(conn, id, u_id, list).await?;
                }
                LinkTarget::Category(id) => {
                    let role = if is_editor {
                        ShareRole::Editor
                    } else {
                        ShareRole::Viewer
                    };
                    // Full is a conflict, as with the lists of a recipe.
                    category_sharing::put_member(conn, id, u_id, role)
                        .await
                        .map_err(|e| match e {
                            AppError::Unprocessable(message) => AppError::Conflict(message),
                            e => e,
                        })?;
                }
            }
            diesel::insert_into(share_invite_uses::table)
                .values((
                    share_invite_uses::invite_id.eq(invite_id),
                    share_invite_uses::user_id.eq(u_id),
                ))
                .execute(conn)
                .await?;
            Ok(AcceptedInvite {
                kind: target.into(),
                id: target.id(),
                role: invited,
                changed: true,
            })
        })
        .await?;
    Ok(Json(accepted))
}

fn not_found() -> AppError {
    AppError::NotFound("Invite not found".into())
}

/// Locks the target until the transaction ends and returns the user's role on
/// it as it is then. A target deleted meanwhile took its invites along, hence
/// the same 404.
async fn lock_target(
    conn: &mut AsyncPgConnection,
    target: LinkTarget,
    u_id: i64,
) -> Result<Option<RecipeRole>, AppError> {
    match target {
        LinkTarget::Recipe(id) => {
            recipes::table
                .filter(recipes::id.eq(id))
                .select(recipes::id)
                .for_no_key_update()
                .first::<i64>(conn)
                .await
                .optional()?
                .ok_or_else(not_found)?;
            Ok(helpers::effective_role(id, u_id, conn).await?.1)
        }
        LinkTarget::Category(id) => {
            user_categories::table
                .filter(user_categories::id.eq(id))
                .select(user_categories::id)
                .for_no_key_update()
                .first::<i64>(conn)
                .await
                .optional()?
                .ok_or_else(not_found)?;
            match categories::category_role(conn, id, u_id).await {
                Ok(role) => Ok(Some(role)),
                Err(AppError::NotFound(_)) => Ok(None),
                Err(e) => Err(e),
            }
        }
    }
}
