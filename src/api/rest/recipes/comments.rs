//! Recipe comments: everyone with access to the recipe (owner, editors,
//! viewers) reads and writes; the author and the recipe owner may delete.
//! Comments cannot be edited.

use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel_async::RunQueryDsl;

use super::{MAX_PAGE, PaginatedResponse, PaginationQuery, helpers};
use crate::models::comment::{Comment, CommentPayload};
use crate::schema::recipe_comments;
use crate::{AppState, error::AppError};

pub(super) const MAX_COMMENT_CHARS: usize = 2000;

type CommentRow = (i64, i64, String, DateTime<Utc>);

fn to_comment((id, user, text, created_at): CommentRow) -> Comment {
    Comment {
        id,
        user,
        text,
        created_at: created_at.to_rfc3339(),
    }
}

pub(super) async fn list_comments(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Query(pagination): Query<PaginationQuery>,
) -> Result<Json<PaginatedResponse<Comment>>, AppError> {
    let limit = pagination.limit.unwrap_or(20).clamp(1, 100);
    let page = pagination.page.unwrap_or(1).clamp(1, MAX_PAGE);
    let offset = (page - 1) * limit;

    let mut conn = state.pool.get().await?;
    helpers::check_can_read(r_id, user_id, &mut conn).await?;

    let mut rows: Vec<CommentRow> = recipe_comments::table
        .filter(recipe_comments::recipe_id.eq(r_id))
        .order((recipe_comments::created_at.asc(), recipe_comments::id.asc()))
        .select((
            recipe_comments::id,
            recipe_comments::user_id,
            recipe_comments::text,
            recipe_comments::created_at,
        ))
        .limit(limit + 1)
        .offset(offset)
        .load(&mut conn)
        .await?;

    let has_more = rows.len() > usize::try_from(limit).unwrap_or(usize::MAX);
    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));

    let cursor = (has_more && page < MAX_PAGE).then(|| (page + 1).to_string());
    Ok(Json(PaginatedResponse {
        data: rows.into_iter().map(to_comment).collect(),
        cursor,
        total: None,
    }))
}

pub(super) async fn add_comment(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Json(payload): Json<CommentPayload>,
) -> Result<(StatusCode, Json<Comment>), AppError> {
    let text = payload.text.trim();
    let len = text.chars().count();
    if len == 0 || len > MAX_COMMENT_CHARS {
        return Err(AppError::Unprocessable(format!(
            "Comment must be 1 to {MAX_COMMENT_CHARS} characters"
        )));
    }

    let mut conn = state.pool.get().await?;
    helpers::check_can_read(r_id, user_id, &mut conn).await?;

    let row: CommentRow = diesel::insert_into(recipe_comments::table)
        .values((
            recipe_comments::recipe_id.eq(r_id),
            recipe_comments::user_id.eq(user_id),
            recipe_comments::text.eq(text),
        ))
        .returning((
            recipe_comments::id,
            recipe_comments::user_id,
            recipe_comments::text,
            recipe_comments::created_at,
        ))
        .get_result(&mut conn)
        .await?;

    Ok((StatusCode::CREATED, Json(to_comment(row))))
}

pub(super) async fn delete_comment(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path((r_id, comment_id)): Path<(i64, i64)>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;
    let owner_id = helpers::check_can_read(r_id, user_id, &mut conn).await?;

    let author: i64 = recipe_comments::table
        .filter(recipe_comments::id.eq(comment_id))
        .filter(recipe_comments::recipe_id.eq(r_id))
        .select(recipe_comments::user_id)
        .first(&mut conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("Comment not found".into()))?;

    if author != user_id && owner_id != user_id {
        return Err(AppError::Forbidden);
    }

    diesel::delete(recipe_comments::table)
        .filter(recipe_comments::id.eq(comment_id))
        .execute(&mut conn)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}
