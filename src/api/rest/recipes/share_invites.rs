//! Invite links to a recipe (Foodly-FE #868).
//!
//! `GET/POST /recipes/{id}/invites` and `DELETE /recipes/{id}/invites/{inviteId}`:
//! same permissions and rules as the public links ([`super::public_links`]).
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
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use super::public_links::{MAX_ACTIVE_LINKS, check_link_active, generate_token, parse_expires_at};
use super::{PaginatedResponse, helpers, sharing};
use crate::models::public_link::PublicAuthor;
use crate::models::recipe::{ImageRef, RecipeRole};
use crate::models::share_invite::{
    AcceptedInvite, CreateShareInvite, InviteKind, InvitePreview, ShareInvite,
};
use crate::schema::{images, recipes, share_invite_uses, share_invites, users};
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

/// The recipe's active invites, newest first. A used-up invite is still active:
/// its participants can open it, and it can be revoked.
pub(super) async fn list_invites(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(r_id): Path<i64>,
) -> Result<Json<PaginatedResponse<ShareInvite>>, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_edit(r_id, u_id, &mut conn).await?;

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
        .filter(share_invites::recipe_id.eq(r_id))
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
        .load(&mut conn)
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
    Ok(Json(PaginatedResponse {
        data,
        cursor: None,
        total: None,
    }))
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
            // concurrent share change must not get a link back in. It also
            // serializes concurrent creates, so the cap holds.
            let (_, caller_role) = sharing::lock_for_sharing(conn, r_id, u_id).await?;
            if caller_role < RecipeRole::Editor {
                return Err(AppError::Forbidden);
            }
            let role = parse_role(payload.role.as_ref())?;
            let expires_at = parse_expires_at(payload.expires_at.as_ref())?;
            let max_uses = parse_max_uses(payload.max_uses.as_ref())?;

            let active: i64 = share_invites::table
                .filter(share_invites::recipe_id.eq(r_id))
                .filter(share_invites::revoked_at.is_null())
                .filter(
                    share_invites::expires_at
                        .is_null()
                        .or(share_invites::expires_at.gt(Utc::now())),
                )
                .count()
                .get_result(conn)
                .await?;
            if active >= MAX_ACTIVE_LINKS {
                return Err(AppError::Conflict(format!(
                    "a recipe has at most {MAX_ACTIVE_LINKS} active invite links"
                )));
            }

            let (id, token, created_at): (i64, String, DateTime<Utc>) =
                diesel::insert_into(share_invites::table)
                    .values((
                        share_invites::recipe_id.eq(r_id),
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
        })
        .await?;
    Ok((StatusCode::CREATED, Json(invite)))
}

/// Revokes an invite of the recipe; whoever accepted it keeps their role.
/// Revoking it again (or an expired one) answers 204 too; an invite of another
/// recipe or an unknown id is 404.
pub(super) async fn revoke_invite(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((r_id, invite_id)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_edit(r_id, u_id, &mut conn).await?;

    let found = diesel::update(
        share_invites::table
            .filter(share_invites::id.eq(invite_id))
            .filter(share_invites::recipe_id.eq(r_id)),
    )
    .set(share_invites::revoked_at.eq(diesel::dsl::sql::<
        diesel::sql_types::Nullable<diesel::sql_types::Timestamptz>,
    >("COALESCE(revoked_at, now())")))
    .execute(&mut conn)
    .await?;
    if found == 0 {
        return Err(not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Shows what an invite leads to without using it up. A used-up invite still
/// answers 200: without auth the server cannot tell whether a participant asks.
pub(super) async fn preview_invite(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<InvitePreview>, AppError> {
    let mut conn = state.pool.get().await?;

    // Recipe invites only: `recipe_id` is null for a category (033).
    #[allow(clippy::type_complexity)]
    let (r_id, role, created_by, expires_at, revoked_at): (
        i64,
        String,
        Option<i64>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
    ) = share_invites::table
        .filter(share_invites::token.eq(&token))
        .filter(share_invites::recipe_id.is_not_null())
        .select((
            share_invites::recipe_id.assume_not_null(),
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

    let (title, owner_id, main_image_id): (String, i64, Option<i64>) = recipes::table
        .filter(recipes::id.eq(r_id))
        .select((recipes::name, recipes::owner_id, recipes::main_image_id))
        .first(&mut conn)
        .await?;
    let inviter: String = users::table
        .filter(users::id.eq(created_by.unwrap_or(owner_id)))
        .select(users::name)
        .first(&mut conn)
        .await?;
    let image = match main_image_id {
        Some(id) => images::table
            .filter(images::id.eq(id))
            .select((images::id, images::hash, images::name))
            .first::<(i64, String, Option<String>)>(&mut conn)
            .await
            .optional()?
            .map(|(id, hash, name)| ImageRef { id, hash, name }),
        None => None,
    };

    Ok(Json(InvitePreview {
        kind: InviteKind::Recipe,
        title,
        image,
        recipe_count: None,
        role: stored_role(&role)?,
        inviter: PublicAuthor {
            display_name: inviter,
        },
        expires_at: expires_at.map(|t| t.to_rfc3339()),
    }))
}

/// Makes the caller a direct editor or viewer of the recipe. Everyone redeems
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
            let r_id: i64 = share_invites::table
                .filter(share_invites::token.eq(&token))
                .filter(share_invites::recipe_id.is_not_null())
                .select(share_invites::recipe_id.assume_not_null())
                .first(conn)
                .await
                .optional()?
                .ok_or_else(not_found)?;
            // The lock the share lists take: no accept interleaves with them or
            // with another accept, so neither `maxUses` nor the list limit is
            // exceeded. The invite is read again under its own lock, because
            // revoking it does not lock the recipe.
            lock_recipe(conn, r_id).await?;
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
            let list = match stored_role(&role)? {
                RecipeRole::Editor => sharing::Role::Editor,
                _ => sharing::Role::Viewer,
            };

            let invited: RecipeRole = list.into();
            if let (_, Some(current)) = helpers::effective_role(r_id, u_id, conn).await?
                && current >= invited
            {
                return Ok(AcceptedInvite {
                    kind: InviteKind::Recipe,
                    id: r_id,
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

            sharing::add_member(conn, r_id, u_id, list).await?;
            diesel::insert_into(share_invite_uses::table)
                .values((
                    share_invite_uses::invite_id.eq(invite_id),
                    share_invite_uses::user_id.eq(u_id),
                ))
                .execute(conn)
                .await?;
            Ok(AcceptedInvite {
                kind: InviteKind::Recipe,
                id: r_id,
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

/// Locks the recipe row until the transaction ends. A recipe deleted meanwhile
/// took its invites along, hence the same 404.
async fn lock_recipe(conn: &mut AsyncPgConnection, r_id: i64) -> Result<(), AppError> {
    recipes::table
        .filter(recipes::id.eq(r_id))
        .select(recipes::id)
        .for_no_key_update()
        .first::<i64>(conn)
        .await
        .optional()?
        .ok_or_else(not_found)?;
    Ok(())
}
