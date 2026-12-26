use crate::error::AppError;
use crate::models::public_link::PublicRecipe;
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
    image_uploaders, images, ingredients, recipe_access, recipe_category_shares, recipe_images,
    recipe_ingredients, recipe_tags, recipes, sections, steps,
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

/// One entry of a recipe's `tags`, split for the lookup (Foodly-FE #763): the name part before the first `~`,
/// normalized and canonical, and the icon ref after it (unchecked here, see [`check_new_tag`]).
struct TagEntry {
    raw: String,
    name: String,
    canonical: String,
    icon: Option<String>,
}

impl TagEntry {
    fn parse(raw: &str) -> Self {
        use crate::services::validation::{canonical_tag_name, normalize_tag};
        let (name, icon) = match raw.split_once('~') {
            Some((name, icon)) => (name, Some(icon.to_string())),
            None => (raw, None),
        };
        Self {
            raw: raw.to_string(),
            name: normalize_tag(name),
            canonical: canonical_tag_name(name),
            icon,
        }
    }
}

#[derive(QueryableByName)]
struct ResolvedTag {
    /// The matching tag.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    id: Option<String>,
    /// The name of an existing variant with the same name (any icon), which a new variant takes over.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    spelling: Option<String>,
}

/// Looks up each entry case-insensitively. First the whole entry as an id, so an existing id is kept as is: curated
/// tags need not be normalized (`"BBQ  & Grill"`), legacy ids may contain `~`. Then the variant with the same name
/// (normalized or canonical, because `lower()` follows the database's locale, which may leave `Ä` and `ä` apart) and
/// the same icon. `created` (after the insert) are the ids [`check_new_tag`] built; they are matched as ids too, because
/// a legacy id such as `Foo~lucide:leaf` (from before #763, `name = id`) holds the id without matching name and icon.
async fn lookup_tags(
    entries: &[TagEntry],
    created: &[Option<String>],
    conn: &mut AsyncPgConnection,
) -> Result<Vec<ResolvedTag>, AppError> {
    use diesel::sql_types::{Array, Nullable, Text};
    let raw: Vec<&str> = entries.iter().map(|e| e.raw.as_str()).collect();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    let canonical: Vec<&str> = entries.iter().map(|e| e.canonical.as_str()).collect();
    let icons: Vec<Option<&str>> = entries.iter().map(|e| e.icon.as_deref()).collect();
    let created: Vec<Option<&str>> = (0..entries.len())
        .map(|i| created.get(i).and_then(Option::as_deref))
        .collect();
    Ok(diesel::sql_query(
        "SELECT t.id, s.name AS spelling \
         FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::text[]) \
              WITH ORDINALITY AS n(raw, name, canonical, icon, created, ord) \
         LEFT JOIN LATERAL ( \
             SELECT id FROM tags \
             WHERE lower(id) = lower(n.raw) OR lower(id) = lower(n.created) \
                OR (lower(tags.name) IN (lower(n.name), lower(n.canonical)) \
                    AND tags.icon IS NOT DISTINCT FROM n.icon) \
             ORDER BY lower(id) = lower(n.raw) DESC, lower(tags.name) = lower(n.name) DESC LIMIT 1 \
         ) t ON true \
         LEFT JOIN LATERAL ( \
             SELECT tags.name FROM tags \
             WHERE lower(tags.name) IN (lower(n.name), lower(n.canonical)) \
             ORDER BY lower(tags.name) = lower(n.name) DESC, tags.icon IS NULL DESC, tags.name LIMIT 1 \
         ) s ON true \
         ORDER BY n.ord",
    )
    .bind::<Array<Text>, _>(raw)
    .bind::<Array<Text>, _>(names)
    .bind::<Array<Text>, _>(canonical)
    .bind::<Array<Nullable<Text>>, _>(icons)
    .bind::<Array<Nullable<Text>>, _>(created)
    .load(conn)
    .await?)
}

/// The id a new tag gets: the name in the spelling of an existing variant, else canonical, plus `~icon`. 422 for an
/// empty name, a `~` in the name, an invalid or `svg:` icon, or a new name over [`MAX_TAG_CHARS`].
///
/// [`MAX_TAG_CHARS`]: crate::services::validation::MAX_TAG_CHARS
fn check_new_tag(entry: &TagEntry, spelling: Option<String>) -> Result<String, AppError> {
    use crate::services::validation::MAX_TAG_CHARS;
    if entry.name.is_empty() {
        return Err(AppError::Unprocessable("tags cannot be empty".into()));
    }
    let name = match spelling {
        Some(existing) => existing,
        None => {
            if entry.canonical.chars().count() > MAX_TAG_CHARS {
                return Err(AppError::Unprocessable(format!(
                    "tags must be at most {MAX_TAG_CHARS} characters"
                )));
            }
            entry.canonical.clone()
        }
    };
    match entry.icon.as_deref() {
        None => Ok(name),
        Some(icon) if icon.starts_with("svg:") => Err(AppError::Unprocessable(
            "tags: svg: icons cannot be created".into(),
        )),
        Some(icon)
            if icon.contains('~') || !crate::services::validation::is_creatable_icon_ref(icon) =>
        {
            Err(AppError::Unprocessable(format!(
                "tags: {:?} is not a valid tag: \"~\" is not allowed in a tag name and only separates an icon \
                 matching ^(lucide|tabler|fluent):[a-z0-9-]{{1,64}}$",
                entry.raw
            )))
        }
        Some(icon) => Ok(format!("{name}~{icon}")),
    }
}

/// Replaces every entry that is an old id of a renamed tag (`tag_aliases`, matched by
/// [`tag_token_key`], #764) with the tag's id, so an old client cannot bring the old tag back.
///
/// [`tag_token_key`]: crate::services::tag_tokens::tag_token_key
async fn apply_tag_aliases(
    tags: &[String],
    conn: &mut AsyncPgConnection,
) -> Result<Vec<String>, AppError> {
    use crate::schema::tag_aliases;
    use crate::services::tag_tokens::tag_token_key;
    let keys: Vec<String> = tags.iter().map(|t| tag_token_key(t)).collect();
    let aliases: HashMap<String, String> = tag_aliases::table
        .filter(tag_aliases::old_id_lower.eq_any(&keys))
        .select((tag_aliases::old_id_lower, tag_aliases::new_id))
        .load::<(String, String)>(conn)
        .await?
        .into_iter()
        .collect();
    Ok(tags
        .iter()
        .zip(&keys)
        .map(|(tag, key)| aliases.get(key).unwrap_or(tag).clone())
        .collect())
}

/// Maps the entries of a recipe's `tags` to tag ids, creating the unknown ones (#763, #714).
///
/// An entry that is an existing id (case-insensitively) keeps it, even with a `~`. Otherwise it is split at the first
/// `~` into name and icon ref; the name is normalized ([`normalize_tag`]) and matched case-insensitively together with
/// the icon, so an existing variant keeps its spelling. A new variant takes the name spelling of an existing variant
/// with the same name, else the [`canonical_tag_name`] spelling, and gets the id `name` or `name~icon`. Returns the ids
/// in input order without duplicates. 422: see [`check_new_tag`]. Old ids of renamed tags are mapped first
/// ([`apply_tag_aliases`]).
///
/// [`normalize_tag`]: crate::services::validation::normalize_tag
/// [`canonical_tag_name`]: crate::services::validation::canonical_tag_name
pub(super) async fn resolve_tags(
    tags: &[String],
    conn: &mut AsyncPgConnection,
) -> Result<Vec<String>, AppError> {
    use crate::services::validation::normalize_tag;

    if tags.iter().any(|t| normalize_tag(t).is_empty()) {
        return Err(AppError::Unprocessable("tags cannot be empty".into()));
    }
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let tags = apply_tag_aliases(tags, conn).await?;
    let entries: Vec<TagEntry> = tags.iter().map(|t| TagEntry::parse(t)).collect();

    let mut resolved = lookup_tags(&entries, &[], conn).await?;
    let mut created: Vec<Option<String>> = Vec::with_capacity(entries.len());
    for (entry, r) in entries.iter().zip(&mut resolved) {
        created.push(match r.id {
            Some(_) => None,
            None => Some(check_new_tag(entry, r.spelling.take())?),
        });
    }
    let missing: Vec<String> = created.iter().flatten().cloned().collect();
    if !missing.is_empty() {
        // Spellings of one variant in the payload got the same id; rows go in in a fixed order so two saves creating
        // the same tags cannot deadlock. ON CONFLICT covers the unique index on lower(id) when a concurrent save
        // created the tag first; read committed lets the second lookup see it.
        diesel::sql_query(
            "INSERT INTO tags (id, name, icon) \
             SELECT id, split_part(id, '~', 1), nullif(substr(id, length(split_part(id, '~', 1)) + 2), '') \
             FROM ( \
                 SELECT DISTINCT ON (lower(id)) id \
                 FROM unnest($1::text[]) WITH ORDINALITY AS n(id, ord) \
                 ORDER BY lower(id), ord \
             ) firsts ORDER BY lower(id) \
             ON CONFLICT DO NOTHING",
        )
        .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(&missing)
        .execute(conn)
        .await?;
        resolved = lookup_tags(&entries, &created, conn).await?;
    }

    let mut seen = HashSet::new();
    let mut ids = Vec::with_capacity(resolved.len());
    for (entry, r) in entries.iter().zip(resolved) {
        let id = r.id.ok_or_else(|| {
            AppError::Internal(anyhow::anyhow!("tag {:?} not created", entry.raw))
        })?;
        if seen.insert(id.clone()) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// The existing tag ids and the aliases of renamed tags as a token lookup, see
/// [`crate::db::load_tag_token_lookup`].
pub(super) async fn load_tag_token_lookup(
    conn: &mut AsyncPgConnection,
) -> Result<HashMap<String, String>, AppError> {
    Ok(crate::db::load_tag_token_lookup(conn).await?)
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
/// `recipe_access`: owner, direct, group and category shares, highest role wins), `None`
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

/// The highest role shared categories pass on, for each of `r_ids` that is in
/// one (Foodly-FE #870).
pub(super) async fn category_shares(
    r_ids: &[i64],
    conn: &mut AsyncPgConnection,
) -> Result<HashMap<i64, RecipeRole>, AppError> {
    let mut shares = HashMap::new();
    if r_ids.is_empty() {
        return Ok(shares);
    }
    let rows: Vec<(i64, String)> = recipe_category_shares::table
        .filter(recipe_category_shares::recipe_id.eq_any(r_ids))
        .select((
            recipe_category_shares::recipe_id,
            recipe_category_shares::role,
        ))
        .distinct()
        .load(conn)
        .await?;
    for (r_id, role) in rows {
        if let Some(role) = RecipeRole::from_db(&role) {
            let share = shares.entry(r_id).or_insert(role);
            *share = role.max(*share);
        }
    }
    Ok(shares)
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
        sections: copy_sections(original.sections, |ing| ing.id),
        nutrition: Some(original.nutrition),
        base_updated_at: None,
    }
}

/// The copy of a publicly shared recipe (Foodly-FE #869): what the public view
/// shows and nothing else, under the same name.
pub(super) fn create_public_recipe_copy(original: PublicRecipe) -> CreateRecipe {
    CreateRecipe {
        name: original.name,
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
        sections: copy_sections(original.sections, |ing| ing.id),
        nutrition: Some(original.nutrition),
        base_updated_at: None,
    }
}

fn copy_sections<I>(sections: Vec<Section<I>>, id_of: fn(I) -> i64) -> Vec<CreateSection> {
    sections
        .into_iter()
        .map(|s| CreateSection {
            name: s.name,
            ingredients: s
                .ingredients
                .into_iter()
                .map(|i| crate::models::recipe::CreateRecipeIngredient {
                    ingredient: i.ingredient.map(id_of),
                    text: i.text,
                    amount: i.amount,
                    amount_prefix: i.amount_prefix,
                    unit: i.unit,
                    display_name: i.display_name,
                })
                .collect(),
            steps: s.steps,
        })
        .collect()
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
