use crate::error::AppError;
use crate::models::recipe::{
    CreateRecipe, CreateSection, ImageRef, IngredientRef, Nutrition, Recipe, RecipeIngredient,
    RecipeRole, Section,
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use diesel::dsl::sql;
use diesel::expression::SqlLiteral;
use diesel::prelude::*;
use diesel::result::OptionalExtension;
use diesel::sql_types::{Double, Nullable, Numeric};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use std::collections::{HashMap, HashSet};

use crate::schema::{
    image_uploaders, images, ingredients, recipe_access, recipe_images, recipe_ingredients,
    recipe_tags, recipes, sections, steps,
};

/// Rejects payloads over the field limits in [`crate::services::validation`]:
/// title length, free-text lengths, and the step and ingredient counts summed
/// across all sections (which also bounds the batch insert statements).
pub(super) fn validate_recipe_limits(payload: &CreateRecipe) -> Result<(), AppError> {
    use crate::services::validation::{
        MAX_RECIPE_INGREDIENTS, MAX_RECIPE_NOTES, MAX_RECIPE_SECTIONS, MAX_RECIPE_STEPS,
        MAX_RECIPE_TAGS, MAX_TEXT_CHARS, MAX_TITLE_CHARS, check_max_chars, check_opt_max_chars,
        check_two_decimals,
    };

    for (field, count, max) in [
        ("sections", payload.sections.len(), MAX_RECIPE_SECTIONS),
        ("notes", payload.notes.len(), MAX_RECIPE_NOTES),
        ("tags", payload.tags.len(), MAX_RECIPE_TAGS),
    ] {
        if count > max {
            return Err(AppError::Unprocessable(format!(
                "{field} accepts at most {max} entries"
            )));
        }
    }
    for tag in &payload.tags {
        check_max_chars("tags", tag, MAX_TITLE_CHARS)?;
    }

    check_max_chars("name", &payload.name, MAX_TITLE_CHARS)?;
    check_opt_max_chars("source", payload.source.as_deref(), MAX_TEXT_CHARS)?;
    check_opt_max_chars("time", payload.time.as_deref(), MAX_TEXT_CHARS)?;
    check_opt_max_chars("sizeText", payload.size_text.as_deref(), MAX_TEXT_CHARS)?;
    check_opt_max_chars("sizeNote", payload.size_note.as_deref(), MAX_TEXT_CHARS)?;
    if let Some(size) = payload.size_number {
        check_two_decimals("sizeNumber", size)?;
    }
    for note in &payload.notes {
        check_max_chars("notes", note, MAX_TEXT_CHARS)?;
    }

    let mut steps = 0;
    let mut ingredients = 0;
    for section in &payload.sections {
        check_opt_max_chars("sections.name", section.name.as_deref(), MAX_TEXT_CHARS)?;
        for step in &section.steps {
            check_max_chars("sections.steps", step, MAX_TEXT_CHARS)?;
        }
        for item in &section.ingredients {
            check_opt_max_chars("ingredients.text", item.text.as_deref(), MAX_TEXT_CHARS)?;
            check_opt_max_chars("ingredients.amount", item.amount.as_deref(), MAX_TEXT_CHARS)?;
            check_opt_max_chars(
                "ingredients.amountPrefix",
                item.amount_prefix.as_deref(),
                MAX_TEXT_CHARS,
            )?;
            check_opt_max_chars("ingredients.unit", item.unit.as_deref(), MAX_TEXT_CHARS)?;
            check_opt_max_chars(
                "ingredients.displayName",
                item.display_name.as_deref(),
                MAX_TEXT_CHARS,
            )?;
        }
        steps += section.steps.len();
        ingredients += section.ingredients.len();
    }
    if steps > MAX_RECIPE_STEPS {
        return Err(AppError::Unprocessable(format!(
            "sections accept at most {MAX_RECIPE_STEPS} steps in total"
        )));
    }
    if ingredients > MAX_RECIPE_INGREDIENTS {
        return Err(AppError::Unprocessable(format!(
            "sections accept at most {MAX_RECIPE_INGREDIENTS} ingredients in total"
        )));
    }
    if matches!(&payload.nutrition, Some(Some(n)) if !n.is_valid()) {
        return Err(AppError::Unprocessable(
            "nutrition values must be numbers >= 0".into(),
        ));
    }
    Ok(())
}

/// JSONB value for `recipes.nutrition` (`None` = SQL `NULL`).
pub(super) fn nutrition_json(
    nutrition: Option<&Nutrition>,
) -> Result<Option<serde_json::Value>, AppError> {
    nutrition
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| AppError::Internal(e.into()))
}

/// Reads `recipes.nutrition` back; a stored value that no longer matches
/// [`Nutrition`] is reported as missing instead of failing the whole recipe.
pub(super) fn nutrition_from_json(value: Option<serde_json::Value>) -> Option<Nutrition> {
    value.and_then(|v| serde_json::from_value(v).ok())
}

pub(super) async fn insert_section(
    sec: CreateSection,
    r_id: i64,
    s_pos: usize,
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    let sec_id = diesel::insert_into(sections::table)
        .values((
            sections::recipe_id.eq(r_id),
            sections::name.eq(sec.name),
            sections::position.eq(s_pos as i32),
        ))
        .returning(sections::id)
        .get_result::<i64>(conn)
        .await?;

    if !sec.steps.is_empty() {
        let values: Vec<_> = sec
            .steps
            .into_iter()
            .enumerate()
            .map(|(pos, text)| {
                (
                    steps::section_id.eq(sec_id),
                    steps::text.eq(text),
                    steps::position.eq(pos as i32),
                )
            })
            .collect();
        diesel::insert_into(steps::table)
            .values(&values)
            .execute(conn)
            .await?;
    }

    for ing in &sec.ingredients {
        if !ing.is_valid() {
            return Err(AppError::Unprocessable(format!(
                "Invalid ingredient: {ing:?}"
            )));
        }
    }

    if !sec.ingredients.is_empty() {
        // One multi-row statement: a single round-trip regardless of item count.
        let values: Vec<_> = sec
            .ingredients
            .iter()
            .enumerate()
            .map(|(i_pos, ing)| {
                (
                    recipe_ingredients::section_id.eq(sec_id),
                    recipe_ingredients::ingredient_id.eq(ing.ingredient),
                    recipe_ingredients::text.eq(ing.text.clone()),
                    recipe_ingredients::amount.eq(ing.amount.clone()),
                    recipe_ingredients::amount_prefix.eq(ing.amount_prefix.clone()),
                    recipe_ingredients::unit.eq(ing.unit.clone()),
                    recipe_ingredients::position.eq(i_pos as i32),
                    recipe_ingredients::display_name.eq(ing.display_name.clone()),
                )
            })
            .collect();
        diesel::insert_into(recipe_ingredients::table)
            .values(&values)
            .execute(conn)
            .await?;
    }
    Ok(())
}

pub(super) async fn fetch_sections(
    r_id: i64,
    conn: &mut AsyncPgConnection,
) -> Result<Vec<Section>, AppError> {
    let sec_rows = sections::table
        .filter(sections::recipe_id.eq(r_id))
        .order(sections::position.asc())
        .select((sections::id, sections::name))
        .load::<(i64, Option<String>)>(conn)
        .await?;

    let mut result = Vec::with_capacity(sec_rows.len());
    for (sec_id, sec_name) in sec_rows {
        let step_rows: Vec<String> = steps::table
            .filter(steps::section_id.eq(sec_id))
            .order(steps::position.asc())
            .select(steps::text)
            .load(conn)
            .await?;

        let ing_rows = recipe_ingredients::table
            .left_join(ingredients::table)
            .filter(recipe_ingredients::section_id.eq(sec_id))
            .order(recipe_ingredients::position.asc())
            .select((
                recipe_ingredients::id,
                recipe_ingredients::ingredient_id,
                ingredients::name.nullable(),
                recipe_ingredients::text,
                recipe_ingredients::amount,
                recipe_ingredients::amount_prefix,
                recipe_ingredients::unit,
                recipe_ingredients::display_name,
            ))
            .load::<(
                i64,
                Option<i64>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            )>(conn)
            .await?;

        let ings: Vec<RecipeIngredient> = ing_rows
            .into_iter()
            .map(
                |(
                    id,
                    ingredient_id,
                    ingredient_name,
                    text,
                    amount,
                    amount_prefix,
                    unit,
                    display_name,
                )| {
                    RecipeIngredient {
                        id,
                        ingredient: ingredient_id.map(|iid| IngredientRef {
                            id: iid,
                            name: ingredient_name.unwrap_or_default(),
                        }),
                        text,
                        amount,
                        amount_prefix,
                        unit,
                        display_name,
                    }
                },
            )
            .collect();

        result.push(Section {
            id: sec_id,
            name: sec_name,
            steps: step_rows,
            ingredients: ings,
        });
    }
    Ok(result)
}

#[derive(QueryableByName)]
struct ResolvedTag {
    #[diesel(sql_type = diesel::sql_types::Text)]
    name: String,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    id: Option<String>,
}

/// Looks up each `(raw, normalized, canonical)` triple case-insensitively,
/// preferring a tag that matches the raw entry: curated tags need not be
/// normalized (`"BBQ  & Grill"`), and a client sending such an id back must
/// keep it. The canonical form is matched too because `lower()` follows the
/// database's locale, which may leave `Ä` and `ä` apart.
async fn lookup_tags(
    raw: &[String],
    names: &[String],
    canonical: &[String],
    conn: &mut AsyncPgConnection,
) -> Result<Vec<ResolvedTag>, AppError> {
    Ok(diesel::sql_query(
        "SELECT n.name, t.id \
         FROM unnest($1::text[], $2::text[], $3::text[]) \
              WITH ORDINALITY AS n(raw, name, canonical, ord) \
         LEFT JOIN LATERAL ( \
             SELECT id FROM tags \
             WHERE lower(id) IN (lower(n.raw), lower(n.name), lower(n.canonical)) \
             ORDER BY lower(id) = lower(n.raw) DESC, lower(id) = lower(n.name) DESC LIMIT 1 \
         ) t ON true \
         ORDER BY n.ord",
    )
    .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(raw)
    .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(names)
    .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(canonical)
    .load(conn)
    .await?)
}

/// Maps user-entered tags to tag ids, creating the unknown ones.
///
/// Each tag is normalized ([`normalize_tag`]) and matched case-insensitively,
/// so an existing tag keeps its spelling; a new one is created in its
/// [`canonical_tag_name`] spelling (#714). Returns the ids in input order
/// without duplicates. 422 for a tag that is empty after normalizing, or new
/// and longer than [`MAX_TAG_CHARS`].
///
/// [`normalize_tag`]: crate::services::validation::normalize_tag
/// [`canonical_tag_name`]: crate::services::validation::canonical_tag_name
/// [`MAX_TAG_CHARS`]: crate::services::validation::MAX_TAG_CHARS
pub(super) async fn resolve_tags(
    tags: &[String],
    conn: &mut AsyncPgConnection,
) -> Result<Vec<String>, AppError> {
    use crate::services::validation::{MAX_TAG_CHARS, canonical_tag_name, normalize_tag};

    let names: Vec<String> = tags.iter().map(|t| normalize_tag(t)).collect();
    let canonical: Vec<String> = tags.iter().map(|t| canonical_tag_name(t)).collect();
    if names.iter().any(String::is_empty) {
        return Err(AppError::Unprocessable("tags cannot be empty".into()));
    }
    if names.is_empty() {
        return Ok(Vec::new());
    }

    let mut resolved = lookup_tags(tags, &names, &canonical, conn).await?;
    let missing: Vec<String> = resolved
        .iter()
        .zip(&canonical)
        .filter(|(r, _)| r.id.is_none())
        .map(|(_, c)| c.clone())
        .collect();
    if !missing.is_empty() {
        if missing.iter().any(|m| m.chars().count() > MAX_TAG_CHARS) {
            return Err(AppError::Unprocessable(format!(
                "tags must be at most {MAX_TAG_CHARS} characters"
            )));
        }
        // All new names are canonical, so spellings of one tag in the payload
        // are the same string; rows go in in a fixed order
        // so two saves creating the same tags cannot deadlock. ON CONFLICT
        // covers the unique index on lower(id) when a concurrent save created
        // the tag first; read committed lets the second lookup see it.
        diesel::sql_query(
            "INSERT INTO tags (id) \
             SELECT name FROM ( \
                 SELECT DISTINCT ON (lower(name)) name \
                 FROM unnest($1::text[]) WITH ORDINALITY AS n(name, ord) \
                 ORDER BY lower(name), ord \
             ) firsts ORDER BY lower(name) \
             ON CONFLICT DO NOTHING",
        )
        .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(&missing)
        .execute(conn)
        .await?;
        resolved = lookup_tags(tags, &names, &canonical, conn).await?;
    }

    let mut seen = HashSet::new();
    let mut ids = Vec::with_capacity(resolved.len());
    for r in resolved {
        let id = r
            .id
            .ok_or_else(|| AppError::Internal(anyhow::anyhow!("tag {:?} not created", r.name)))?;
        if seen.insert(id.clone()) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// The existing tag ids as a [`tag_token_lookup`].
///
/// [`tag_token_lookup`]: crate::services::tag_tokens::tag_token_lookup
pub(super) async fn load_tag_token_lookup(
    conn: &mut AsyncPgConnection,
) -> Result<HashMap<String, String>, AppError> {
    use crate::schema::tags;
    let ids: Vec<String> = tags::table.select(tags::id).load(conn).await?;
    Ok(crate::services::tag_tokens::tag_token_lookup(ids))
}

/// Rewrites the tag tokens in every text field of `payload` that the editor allows them in to the
/// existing tag ids (#762), so old spellings from old clients, the offline queue or drafts are not
/// stored again. Call it after [`resolve_tags`], so tags created by the same save count.
pub(super) async fn rewrite_payload_tag_tokens(
    payload: &mut CreateRecipe,
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    use crate::services::tag_tokens::rewrite_tag_tokens;
    let lookup = load_tag_token_lookup(conn).await?;
    let rewrite = |value: &mut String| *value = rewrite_tag_tokens(value, &lookup);
    let rewrite_opt = |value: &mut Option<String>| {
        if let Some(v) = value {
            *v = rewrite_tag_tokens(v, &lookup);
        }
    };
    rewrite(&mut payload.name);
    rewrite_opt(&mut payload.time);
    rewrite_opt(&mut payload.size_text);
    rewrite_opt(&mut payload.size_note);
    payload.notes.iter_mut().for_each(rewrite);
    for section in &mut payload.sections {
        rewrite_opt(&mut section.name);
        section.steps.iter_mut().for_each(rewrite);
        for line in &mut section.ingredients {
            rewrite_opt(&mut line.text);
            rewrite_opt(&mut line.amount);
            rewrite_opt(&mut line.amount_prefix);
            rewrite_opt(&mut line.unit);
            rewrite_opt(&mut line.display_name);
        }
    }
    Ok(())
}

/// Links the recipe to the tag ids from [`resolve_tags`], in their order.
pub(super) async fn insert_recipe_tags(
    r_id: i64,
    tags: Vec<String>,
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    if tags.is_empty() {
        return Ok(());
    }
    let values: Vec<_> = tags
        .into_iter()
        .enumerate()
        .map(|(pos, tag)| {
            (
                recipe_tags::recipe_id.eq(r_id),
                recipe_tags::tag_id.eq(tag),
                recipe_tags::position.eq(pos as i32),
            )
        })
        .collect();
    diesel::insert_into(recipe_tags::table)
        .values(&values)
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(())
}

pub(super) async fn insert_recipe_images(
    r_id: i64,
    images: Vec<i64>,
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    if images.is_empty() {
        return Ok(());
    }
    let values: Vec<_> = images
        .into_iter()
        .enumerate()
        .map(|(pos, img)| {
            (
                recipe_images::recipe_id.eq(r_id),
                recipe_images::image_id.eq(img),
                recipe_images::position.eq(pos as i32),
            )
        })
        .collect();
    diesel::insert_into(recipe_images::table)
        .values(&values)
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(())
}

/// Rejects image ids in `images` / `mainImage` the user may not attach (422).
///
/// Allowed are images the user owns or has uploaded, and images already
/// attached (gallery or main image) to one of `attached_to`: the recipe being
/// edited, so an editor keeps the owner's photos, or the source of a copy.
/// Unknown ids are rejected the same way, so ids cannot be probed.
pub(super) async fn check_image_refs(
    u_id: i64,
    payload: &CreateRecipe,
    attached_to: &[i64],
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    let requested: Vec<i64> = payload
        .images
        .iter()
        .copied()
        .chain(payload.main_image)
        .collect();
    if requested.is_empty() {
        return Ok(());
    }

    let allowed: HashSet<i64> = images::table
        .filter(images::id.eq_any(&requested))
        .filter(
            images::owner_id
                .assume_not_null()
                .eq(u_id)
                .or(diesel::dsl::exists(
                    image_uploaders::table
                        .filter(image_uploaders::image_id.eq(images::id))
                        .filter(image_uploaders::user_id.eq(u_id)),
                ))
                .or(diesel::dsl::exists(
                    recipe_images::table
                        .filter(recipe_images::recipe_id.eq_any(attached_to))
                        .filter(recipe_images::image_id.eq(images::id)),
                ))
                .or(diesel::dsl::exists(
                    recipes::table
                        .filter(recipes::id.eq_any(attached_to))
                        .filter(recipes::main_image_id.eq(images::id.nullable())),
                )),
        )
        .select(images::id)
        .load::<i64>(conn)
        .await?
        .into_iter()
        .collect();

    if let Some(id) = payload.main_image.filter(|id| !allowed.contains(id)) {
        return Err(AppError::Unprocessable(format!(
            "mainImage: image {id} does not exist or may not be used"
        )));
    }
    if let Some((pos, id)) = payload
        .images
        .iter()
        .enumerate()
        .find(|(_, id)| !allowed.contains(id))
    {
        return Err(AppError::Unprocessable(format!(
            "images[{pos}]: image {id} does not exist or may not be used"
        )));
    }
    Ok(())
}

pub(super) async fn replace_recipe_tags(
    r_id: i64,
    tags: Vec<String>,
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    diesel::delete(recipe_tags::table)
        .filter(recipe_tags::recipe_id.eq(r_id))
        .execute(conn)
        .await?;
    insert_recipe_tags(r_id, tags, conn).await
}

pub(super) async fn replace_recipe_images(
    r_id: i64,
    images: Vec<i64>,
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    diesel::delete(recipe_images::table)
        .filter(recipe_images::recipe_id.eq(r_id))
        .execute(conn)
        .await?;
    insert_recipe_images(r_id, images, conn).await
}

pub(super) async fn replace_recipe_sections(
    r_id: i64,
    secs: Vec<CreateSection>,
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    diesel::delete(sections::table)
        .filter(sections::recipe_id.eq(r_id))
        .execute(conn)
        .await?;
    for (s_pos, sec) in secs.into_iter().enumerate() {
        insert_section(sec, r_id, s_pos, conn).await?;
    }
    Ok(())
}

/// The recipe's tag names in their stored order.
pub(super) async fn fetch_tags(
    r_id: i64,
    conn: &mut AsyncPgConnection,
) -> Result<Vec<String>, AppError> {
    Ok(recipe_tags::table
        .filter(recipe_tags::recipe_id.eq(r_id))
        .order(recipe_tags::position.asc())
        .select(recipe_tags::tag_id)
        .load(conn)
        .await?)
}

/// The recipe's main image and its gallery in order.
pub(super) async fn fetch_images(
    r_id: i64,
    main_image_id: Option<i64>,
    conn: &mut AsyncPgConnection,
) -> Result<(Option<ImageRef>, Vec<ImageRef>), AppError> {
    let main_image = match main_image_id {
        Some(image_id) => images::table
            .filter(images::id.eq(image_id))
            .select((images::id, images::hash, images::name))
            .first::<(i64, String, Option<String>)>(conn)
            .await
            .optional()?
            .map(|(id, hash, name)| ImageRef { id, hash, name }),
        None => None,
    };
    let gallery = recipe_images::table
        .inner_join(images::table)
        .filter(recipe_images::recipe_id.eq(r_id))
        .order(recipe_images::position.asc())
        .select((images::id, images::hash, images::name))
        .load::<(i64, String, Option<String>)>(conn)
        .await?
        .into_iter()
        .map(|(id, hash, name)| ImageRef { id, hash, name })
        .collect();
    Ok((main_image, gallery))
}

/// The recipe's owner and the user's effective role on it (view
/// `recipe_access`: owner, direct and group shares, highest role wins), `None`
/// without access. 404 when the recipe does not exist. Every access check
/// goes through here, so no route derives roles on its own.
pub(super) async fn effective_role(
    r_id: i64,
    u_id: i64,
    conn: &mut AsyncPgConnection,
) -> Result<(i64, Option<RecipeRole>), AppError> {
    let (owner_id, role): (i64, Option<String>) = recipes::table
        .left_join(
            recipe_access::table.on(recipe_access::recipe_id
                .eq(recipes::id)
                .and(recipe_access::user_id.eq(u_id))),
        )
        .filter(recipes::id.eq(r_id))
        .select((recipes::owner_id, recipe_access::role.nullable()))
        .first(conn)
        .await
        .optional()?
        .ok_or_else(|| AppError::NotFound("Recipe not found".into()))?;
    Ok((owner_id, role.as_deref().and_then(RecipeRole::from_db)))
}

/// Read access as for `GET /recipes/{id}`: 404 when the recipe does not exist,
/// 403 without any role. Returns the owner id.
pub(super) async fn check_can_read(
    r_id: i64,
    u_id: i64,
    conn: &mut AsyncPgConnection,
) -> Result<i64, AppError> {
    match effective_role(r_id, u_id, conn).await? {
        (owner_id, Some(_)) => Ok(owner_id),
        (_, None) => Err(AppError::Forbidden),
    }
}

/// 404 for an unknown recipe, 403 unless the user is owner or editor.
pub(super) async fn check_can_edit(
    r_id: i64,
    u_id: i64,
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    match effective_role(r_id, u_id, conn).await?.1 {
        Some(RecipeRole::Owner | RecipeRole::Editor) => Ok(()),
        _ => Err(AppError::Forbidden),
    }
}

/// 400 for a `baseUpdatedAt` that is not an RFC 3339 timestamp string.
pub(super) fn parse_base_updated_at(
    raw: Option<&serde_json::Value>,
) -> Result<Option<DateTime<Utc>>, AppError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    raw.as_str()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|ts| Some(ts.with_timezone(&Utc)))
        .ok_or_else(|| {
            AppError::Coded(
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
                format!("baseUpdatedAt is not an RFC 3339 timestamp (got {raw})"),
            )
        })
}

/// Locks the recipe row until the transaction ends and rejects the update with
/// 409 `STALE_RECIPE` if the recipe changed since `base`. The lock keeps two
/// concurrent PUTs with the same `base` from both passing the check.
pub(super) async fn check_not_stale(
    r_id: i64,
    base: DateTime<Utc>,
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    let current: DateTime<Utc> = recipes::table
        .find(r_id)
        .select(recipes::updated_at)
        .for_update()
        .first(conn)
        .await?;
    if current != base {
        return Err(AppError::Coded(
            StatusCode::CONFLICT,
            "STALE_RECIPE",
            "Recipe was changed in the meantime".into(),
        ));
    }
    Ok(())
}

pub(super) async fn update_recipe_metadata(
    r_id: i64,
    payload: &CreateRecipe,
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    diesel::update(recipes::table.find(r_id))
        .set((
            recipes::name.eq(payload.name.clone()),
            recipes::source.eq(payload.source.clone()),
            recipes::time_display.eq(payload.time.clone()),
            recipes::work_minutes.eq(payload.work_minutes),
            recipes::overall_minutes.eq(payload.overall_minutes),
            recipes::size_number.eq(size_number_value(payload.size_number)),
            recipes::size_text.eq(payload.size_text.clone()),
            recipes::size_note.eq(payload.size_note.clone()),
            recipes::notes.eq(payload.notes.clone()),
            recipes::main_image_id.eq(payload.main_image),
            recipes::updated_at.eq(diesel::dsl::now),
        ))
        .execute(conn)
        .await?;
    if let Some(nutrition) = &payload.nutrition {
        diesel::update(recipes::table.find(r_id))
            .set(recipes::nutrition.eq(nutrition_json(nutrition.as_ref())?))
            .execute(conn)
            .await?;
    }
    Ok(())
}

pub(super) fn create_recipe_copy(original: Recipe) -> CreateRecipe {
    CreateRecipe {
        name: format!("{} (Copy)", original.name),
        tags: original.tags,
        source: original.source,
        time: original.time,
        work_minutes: original.work_minutes,
        overall_minutes: original.overall_minutes,
        size_number: original.size_number,
        size_text: original.size_text,
        size_note: original.size_note,
        notes: original.notes,
        main_image: original.main_image.map(|img| img.id),
        images: original.images.into_iter().map(|img| img.id).collect(),
        sections: original
            .sections
            .into_iter()
            .map(|s| CreateSection {
                name: s.name,
                ingredients: s
                    .ingredients
                    .into_iter()
                    .map(|i| crate::models::recipe::CreateRecipeIngredient {
                        ingredient: i.ingredient.map(|ing| ing.id),
                        text: i.text,
                        amount: i.amount,
                        amount_prefix: i.amount_prefix,
                        unit: i.unit,
                        display_name: i.display_name,
                    })
                    .collect(),
                steps: s.steps,
            })
            .collect(),
        nutrition: Some(original.nutrition),
        base_updated_at: None,
    }
}

#[derive(QueryableByName)]
struct CatalogMatch {
    #[diesel(sql_type = diesel::sql_types::Text)]
    key: String,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    ingredient_id: i64,
    /// The alias in its catalog spelling, `None` for a name or plural match.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    alias: Option<String>,
}

const fn invalid_display_name(message: String) -> AppError {
    AppError::Coded(
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_DISPLAY_NAME",
        message,
    )
}

/// Checks and normalizes the ingredient lines of a recipe save (create,
/// update, copy with a body) against the catalog (Foodly-FE #607):
///
/// - `displayName` of a linked line must be an alias of that entry (any
///   case) and is stored in the catalog's spelling; the entry's name or
///   plural is stored as `None`, anything else is `422 INVALID_DISPLAY_NAME`.
///   A free-text line must not have one. A blank value counts as missing.
/// - A free-text line whose whole text (trimmed, any case) is the name,
///   plural or alias of exactly **one** entry gets linked to it, with the
///   alias as `displayName` and no `text`. Ambiguous and partial matches
///   stay free text.
///
/// Matching runs in SQL with `lower()`, like the catalog's unique indexes.
pub(super) async fn link_ingredient_lines(
    sections: &mut [CreateSection],
    conn: &mut AsyncPgConnection,
) -> Result<(), AppError> {
    let mut keys: Vec<String> = Vec::new();
    for line in sections.iter_mut().flat_map(|s| s.ingredients.iter_mut()) {
        if line
            .display_name
            .as_deref()
            .is_some_and(|d| d.trim().is_empty())
        {
            line.display_name = None;
        }
        match (line.ingredient, &line.display_name, &line.text) {
            (None, Some(_), _) => {
                return Err(invalid_display_name(
                    "displayName needs an ingredient".into(),
                ));
            }
            (Some(_), Some(display), _) => keys.push(display.trim().to_string()),
            (None, None, Some(text)) if !text.trim().is_empty() => {
                keys.push(text.trim().to_string());
            }
            _ => {}
        }
    }
    if keys.is_empty() {
        return Ok(());
    }
    keys.sort_unstable();
    keys.dedup();

    let matches: Vec<CatalogMatch> = diesel::sql_query(
        "SELECT k.key, f.ingredient_id, f.alias
         FROM unnest($1::text[]) AS k (key)
         JOIN (SELECT id AS ingredient_id, name AS form, NULL::text AS alias FROM ingredients
               UNION ALL
               SELECT id, name_plural, NULL FROM ingredients WHERE name_plural IS NOT NULL
               UNION ALL
               SELECT ingredient_id, alias, alias FROM ingredient_aliases) AS f
           ON lower(f.form) = lower(k.key)",
    )
    .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(&keys)
    .load(conn)
    .await?;
    let mut by_key: std::collections::HashMap<&str, Vec<&CatalogMatch>> =
        std::collections::HashMap::new();
    for m in &matches {
        by_key.entry(m.key.as_str()).or_default().push(m);
    }
    // The spelling to store for `ingredient_id`: `Some(None)` for its name or
    // plural, `Some(Some(alias))` for an alias, `None` if `key` is neither.
    let spelling = |key: &str, ingredient_id: i64| -> Option<Option<String>> {
        let mut forms = by_key
            .get(key)?
            .iter()
            .filter(|m| m.ingredient_id == ingredient_id)
            .peekable();
        forms.peek()?;
        let mut alias = None;
        for form in forms {
            match &form.alias {
                None => return Some(None),
                Some(a) => alias = Some(a.clone()),
            }
        }
        Some(alias)
    };

    for line in sections.iter_mut().flat_map(|s| s.ingredients.iter_mut()) {
        match line.ingredient {
            Some(ingredient_id) => {
                if let Some(display) = &line.display_name {
                    line.display_name = spelling(display.trim(), ingredient_id).ok_or_else(|| {
                        invalid_display_name(format!(
                            "displayName {display:?} is not an alias of ingredient {ingredient_id}"
                        ))
                    })?;
                }
            }
            None => {
                let Some(key) = line.text.as_deref().map(str::trim) else {
                    continue;
                };
                let Some(found) = by_key.get(key) else {
                    continue;
                };
                let ids: HashSet<i64> = found.iter().map(|m| m.ingredient_id).collect();
                if let [ingredient_id] = ids.into_iter().collect::<Vec<_>>()[..] {
                    line.display_name = spelling(key, ingredient_id).flatten();
                    line.ingredient = Some(ingredient_id);
                    line.text = None;
                }
            }
        }
    }
    Ok(())
}

/// `recipes.size_number` for a `select`: the column is NUMERIC(6,2) (#634), read as `float8`
/// because diesel's `Numeric` needs the bigdecimal crate (as in the catalog query). Only valid
/// in queries on the unaliased `recipes` table.
pub(super) fn size_number_f64() -> SqlLiteral<Nullable<Double>> {
    sql("recipes.size_number::float8")
}

type SizeNumberValue = SqlLiteral<
    Nullable<Numeric>,
    diesel::expression::UncheckedBind<
        SqlLiteral<Nullable<Numeric>>,
        diesel::dsl::AsExprOf<Option<f64>, Nullable<Double>>,
    >,
>;

/// `recipes.size_number` for an insert or update. The value goes in as `float8` and Postgres
/// converts it with 15 significant digits (2.555, not 2.55499…) before NUMERIC(6,2) rounds
/// half away from zero, so 2.555 is stored as 2.56.
pub(super) fn size_number_value(size: Option<f64>) -> SizeNumberValue {
    sql::<Nullable<Numeric>>("CAST(")
        .bind::<Nullable<Double>, _>(size)
        .sql(" AS numeric)")
}
