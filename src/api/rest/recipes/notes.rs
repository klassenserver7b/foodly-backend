//! `GET`/`PUT /recipes/{id}/notes/me`: one private note per user and recipe.
//!
//! Needs read access to the recipe. Writing a note does not touch the
//! recipe's `updatedAt`.

use axum::{
    Extension, Json,
    extract::{Path, State},
};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel_async::RunQueryDsl;

use super::helpers;
use crate::models::note::{Note, NotePayload};
use crate::schema::recipe_notes;
use crate::{AppState, error::AppError};

pub(super) const MAX_NOTE_CHARS: usize = 5000;

const fn empty_note() -> Note {
    Note {
        text: String::new(),
        updated_at: None,
    }
}

pub(super) async fn get_my_note(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
) -> Result<Json<Note>, AppError> {
    let mut conn = state.pool.get().await?;
    helpers::check_can_read(r_id, user_id, &mut conn).await?;

    let note = recipe_notes::table
        .filter(recipe_notes::recipe_id.eq(r_id))
        .filter(recipe_notes::user_id.eq(user_id))
        .select((recipe_notes::text, recipe_notes::updated_at))
        .first::<(String, DateTime<Utc>)>(&mut conn)
        .await
        .optional()?;

    Ok(Json(note.map_or_else(empty_note, |(text, updated_at)| {
        Note {
            text,
            updated_at: Some(updated_at.to_rfc3339()),
        }
    })))
}

pub(super) async fn put_my_note(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Path(r_id): Path<i64>,
    Json(payload): Json<NotePayload>,
) -> Result<Json<Note>, AppError> {
    let text = payload.text.trim();
    if text.chars().count() > MAX_NOTE_CHARS {
        return Err(AppError::Unprocessable(format!(
            "Note must be at most {MAX_NOTE_CHARS} characters"
        )));
    }

    let mut conn = state.pool.get().await?;
    helpers::check_can_read(r_id, user_id, &mut conn).await?;

    if text.is_empty() {
        diesel::delete(recipe_notes::table)
            .filter(recipe_notes::recipe_id.eq(r_id))
            .filter(recipe_notes::user_id.eq(user_id))
            .execute(&mut conn)
            .await?;
        return Ok(Json(empty_note()));
    }

    // Tag tokens in the stored spelling (#762), like the recipe texts.
    let lookup = helpers::load_tag_token_lookup(&mut conn).await?;
    let text = crate::services::tag_tokens::rewrite_tag_tokens(text, &lookup);
    let text = text.as_str();

    let updated_at: DateTime<Utc> = diesel::insert_into(recipe_notes::table)
        .values((
            recipe_notes::recipe_id.eq(r_id),
            recipe_notes::user_id.eq(user_id),
            recipe_notes::text.eq(text),
            recipe_notes::updated_at.eq(diesel::dsl::now),
        ))
        .on_conflict((recipe_notes::recipe_id, recipe_notes::user_id))
        .do_update()
        .set((
            recipe_notes::text.eq(text),
            recipe_notes::updated_at.eq(diesel::dsl::now),
        ))
        .returning(recipe_notes::updated_at)
        .get_result(&mut conn)
        .await?;

    Ok(Json(Note {
        text: text.to_string(),
        updated_at: Some(updated_at.to_rfc3339()),
    }))
}
