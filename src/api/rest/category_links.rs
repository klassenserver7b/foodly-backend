//! Invite links and public links of a category (Foodly-FE #872), managed by its
//! owner only. The rules are those of the links to recipes, whose code they
//! share ([`share_invites`], [`public_links`]). Links belong to the category: a
//! new owner takes them over.
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, get},
};
use diesel_async::{AsyncConnection, AsyncPgConnection};

use super::categories::{category_role, lock_as_owner, only_owner};
use super::recipes::public_links::{self, LinkTarget};
use super::recipes::{PaginatedResponse, share_invites};
use crate::models::public_link::{CreatePublicLink, PublicLink};
use crate::models::share_invite::{CreateShareInvite, ShareInvite};
use crate::{AppState, error::AppError};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/{id}/invites", get(list_invites).post(create_invite))
        .route("/{id}/invites/{invite_id}", delete(revoke_invite))
        .route("/{id}/public-links", get(list_links).post(create_link))
        .route("/{id}/public-links/{link_id}", delete(revoke_link))
}

async fn check_owner(conn: &mut AsyncPgConnection, id: i64, u_id: i64) -> Result<(), AppError> {
    only_owner(category_role(conn, id, u_id).await?)
}

async fn list_invites(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
) -> Result<Json<PaginatedResponse<ShareInvite>>, AppError> {
    let mut conn = state.pool.get().await?;
    check_owner(&mut conn, id, u_id).await?;
    let invites = share_invites::active_invites(&mut conn, LinkTarget::Category(id)).await?;
    Ok(Json(invites))
}

async fn create_invite(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<CreateShareInvite>,
) -> Result<(StatusCode, Json<ShareInvite>), AppError> {
    let mut conn = state.pool.get().await?;
    let invite = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_as_owner(conn, id, u_id).await?;
            share_invites::insert_invite(conn, LinkTarget::Category(id), u_id, &payload).await
        })
        .await?;
    Ok((StatusCode::CREATED, Json(invite)))
}

async fn revoke_invite(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, invite_id)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    check_owner(&mut conn, id, u_id).await?;
    share_invites::revoke(&mut conn, LinkTarget::Category(id), invite_id).await
}

async fn list_links(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
) -> Result<Json<PaginatedResponse<PublicLink>>, AppError> {
    let mut conn = state.pool.get().await?;
    check_owner(&mut conn, id, u_id).await?;
    let links = public_links::active_links(&mut conn, LinkTarget::Category(id)).await?;
    Ok(Json(links))
}

async fn create_link(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path(id): Path<i64>,
    Json(payload): Json<CreatePublicLink>,
) -> Result<(StatusCode, Json<PublicLink>), AppError> {
    let mut conn = state.pool.get().await?;
    let link = conn
        .transaction::<_, AppError, _>(async move |conn| {
            lock_as_owner(conn, id, u_id).await?;
            let expires_at = public_links::parse_expires_at(payload.expires_at.as_ref())?;
            public_links::insert_link(conn, LinkTarget::Category(id), u_id, expires_at).await
        })
        .await?;
    Ok((StatusCode::CREATED, Json(link)))
}

async fn revoke_link(
    State(state): State<AppState>,
    Extension(u_id): Extension<i64>,
    Path((id, link_id)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    check_owner(&mut conn, id, u_id).await?;
    public_links::revoke(&mut conn, LinkTarget::Category(id), link_id).await
}
