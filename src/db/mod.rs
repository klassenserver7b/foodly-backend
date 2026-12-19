//! Database connection and migration management for diesel-async.
//!
//! Exposes functionality to connect to the PostgreSQL instance and apply
//! schema migrations automatically on startup.

use diesel_async::AsyncPgConnection;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use diesel_async::pooled_connection::deadpool::Pool;
use std::env;

use diesel_async::RunQueryDsl;

pub type DbPool = Pool<AsyncPgConnection>;

/// Serializes all mutations of the same image hash for the duration of the
/// current transaction.
///
/// Every insert/delete of a file-backed `images` hash must take this lock
/// first, otherwise the database row and the file on disk can diverge (e.g.
/// a concurrent upload re-creating a row right after a delete commits but
/// before the file is removed). Released automatically on commit/rollback.
pub async fn lock_image_hash(conn: &mut AsyncPgConnection, hash: &str) -> diesel::QueryResult<()> {
    diesel::sql_query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind::<diesel::sql_types::Text, _>(hash)
        .execute(conn)
        .await?;
    Ok(())
}

/// Idempotent schema migrations applied in order on startup.
///
/// They re-run on every startup, so each must be idempotent: schema changes are
/// guarded by `IF NOT EXISTS` (or, for CHECK constraints meant to be edited
/// in place, dropped and re-added, see 014); one-off data migrations claim a row in
/// `data_migrations` and only act when the claim inserted it (see 008). A plain
/// `WHERE NOT EXISTS` is not enough there: it re-applies after users undo it.
const MIGRATIONS: &[&str] = &[
    include_str!("migrations/001_users_and_auth.sql"),
    include_str!("migrations/002_catalog.sql"),
    include_str!("migrations/003_images.sql"),
    include_str!("migrations/004_recipes.sql"),
    include_str!("migrations/005_user_organizations.sql"),
    include_str!("migrations/006_add_access_since.sql"),
    include_str!("migrations/007_invite_codes.sql"),
    include_str!("migrations/008_default_favorites.sql"),
    include_str!("migrations/009_recipe_nutrition.sql"),
    include_str!("migrations/010_recipe_notes_comments.sql"),
    include_str!("migrations/011_image_uploaders.sql"),
    include_str!("migrations/012_image_sizes.sql"),
    include_str!("migrations/013_refresh_token_families.sql"),
    include_str!("migrations/014_ingredient_catalog.sql"),
    include_str!("migrations/015_ingredient_starter_list.sql"),
    include_str!("migrations/016_rating_quarters.sql"),
    include_str!("migrations/017_image_orphan_grace.sql"),
    include_str!("migrations/018_free_tags.sql"),
    include_str!("migrations/019_recipe_groups.sql"),
    include_str!("migrations/020_recipe_public_links.sql"),
    include_str!("migrations/021_user_disabled.sql"),
    include_str!("migrations/022_ingredient_aliases.sql"),
    include_str!("migrations/023_recipe_ingredient_display_name.sql"),
    include_str!("migrations/024_ingredient_saturated_fat.sql"),
    include_str!("migrations/025_recipe_sync_version.sql"),
    include_str!("migrations/026_recipe_size_decimal.sql"),
    include_str!("migrations/027_meal_plan.sql"),
    include_str!("migrations/028_shopping_lists.sql"),
    include_str!("migrations/029_canonical_tags.sql"),
    include_str!("migrations/031_tag_variants.sql"),
];

/// Initializes the diesel-async connection pool and applies pending migrations.
///
/// Reads connection configuration from environment variables, defaults
/// to reasonable local dev values, and connects using `diesel-async`.
pub async fn init_pool() -> anyhow::Result<DbPool> {
    let database_url = env::var("DATABASE_URL").unwrap_or_else(|_| {
        let user = env::var("POSTGRES_USER").unwrap_or_else(|_| "postgres".to_string());
        let password = env::var("POSTGRES_PASSWORD").unwrap_or_else(|_| "password".to_string());
        let db = env::var("POSTGRES_DB").unwrap_or_else(|_| "foodly".to_string());
        let host = env::var("POSTGRES_HOST").unwrap_or_else(|_| "localhost".to_string());
        let port = env::var("POSTGRES_PORT").unwrap_or_else(|_| "5432".to_string());
        format!("postgres://{user}:{password}@{host}:{port}/{db}")
    });

    let config = AsyncDieselConnectionManager::<AsyncPgConnection>::new(database_url);
    let pool = Pool::builder(config).build()?;

    run_migrations(&pool).await?;

    Ok(pool)
}

/// Applies all migrations (idempotent, see [`MIGRATIONS`]).
pub async fn run_migrations(pool: &DbPool) -> anyhow::Result<()> {
    use diesel_async::SimpleAsyncConnection;

    let mut conn = pool.get().await?;
    for sql in MIGRATIONS {
        conn.batch_execute(sql).await?;
    }
    canonicalize_tags(&mut conn).await?;
    rewrite_stored_tag_tokens(&mut conn).await?;
    Ok(())
}

/// One-off data part of migration 029 (Foodly-FE #714, claim `029_canonical_tags`): every tag
/// without an icon gets its [`canonical_tag_name`] spelling, so recipe saves and existing tags
/// follow the same rule. Tags that become the same tag (same name after [`normalize_tag`], case
/// ignored) are merged as in 018: the curated one wins, else the smallest id; the losers' recipes
/// move to the winner with their smallest position. Renaming cascades to `recipe_tags` (029), whose
/// triggers bump the recipes' `sync_version` (025). Done in Rust, not SQL, because SQL
/// `lower()`/`upper()` follow the database's locale.
///
/// [`canonical_tag_name`]: crate::services::validation::canonical_tag_name
/// [`normalize_tag`]: crate::services::validation::normalize_tag
pub async fn canonicalize_tags(conn: &mut AsyncPgConnection) -> anyhow::Result<()> {
    use crate::services::validation::{canonical_tag_name, normalize_tag};
    use diesel::OptionalExtension;
    use diesel::sql_types::{Bool, Text};
    use diesel_async::AsyncConnection;

    #[derive(diesel::QueryableByName)]
    struct Tag {
        #[diesel(sql_type = Text)]
        id: String,
        #[diesel(sql_type = Bool)]
        curated: bool,
    }

    conn.transaction::<_, diesel::result::Error, _>(async move |conn| {
        let claimed = diesel::sql_query(
            "INSERT INTO data_migrations (name) VALUES ('029_canonical_tags') \
             ON CONFLICT (name) DO NOTHING",
        )
        .execute(conn)
        .await?;
        if claimed == 0 {
            return Ok(());
        }
        // Winners first within each group: curated, then the smallest id.
        let tags: Vec<Tag> = diesel::sql_query(
            "SELECT id, svg IS NOT NULL AS curated FROM tags ORDER BY (svg IS NULL), id",
        )
        .load(conn)
        .await?;
        let mut groups: Vec<Vec<&Tag>> = Vec::new();
        let mut group_of: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for tag in &tags {
            let key = normalize_tag(&tag.id).to_lowercase();
            if key.is_empty() {
                continue;
            }
            match group_of.get(&key) {
                Some(&i) => groups[i].push(tag),
                None => {
                    group_of.insert(key, groups.len());
                    groups.push(vec![tag]);
                }
            }
        }
        for members in &groups {
            let (winner, losers) = (members[0], &members[1..]);
            if !losers.is_empty() {
                for curated in losers.iter().filter(|t| t.curated) {
                    eprintln!(
                        "029_canonical_tags: curated tag {:?} merged into {:?}, its icon is dropped",
                        curated.id, winner.id
                    );
                }
                let ids: Vec<String> = losers.iter().map(|t| t.id.clone()).collect();
                merge_tags(conn, &ids, &winner.id).await?;
            }
            if winner.curated {
                continue;
            }
            let target = canonical_tag_name(&winner.id);
            if target == winner.id {
                continue;
            }
            // Groups follow Rust's lowercase, the unique index the database's lower(); should they
            // ever disagree, merge into the tag that already holds the name instead of failing
            // every start.
            #[derive(diesel::QueryableByName)]
            struct Holder {
                #[diesel(sql_type = Text)]
                id: String,
            }
            let holder: Option<Holder> = diesel::sql_query(
                "SELECT id FROM tags WHERE lower(id) = lower($1) AND id <> $2 LIMIT 1",
            )
            .bind::<Text, _>(&target)
            .bind::<Text, _>(&winner.id)
            .get_result(conn)
            .await
            .optional()?;
            match holder {
                Some(holder) => {
                    eprintln!(
                        "029_canonical_tags: {:?} merged into {:?} instead of renamed to {target:?}",
                        winner.id, holder.id
                    );
                    merge_tags(conn, std::slice::from_ref(&winner.id), &holder.id).await?;
                }
                None => {
                    diesel::sql_query("UPDATE tags SET id = $2 WHERE id = $1")
                        .bind::<Text, _>(&winner.id)
                        .bind::<Text, _>(&target)
                        .execute(conn)
                        .await?;
                }
            }
        }
        Ok(())
    })
    .await?;
    Ok(())
}

/// Moves the recipes of the tags `from` to `into` (smallest position per recipe, as in 018) and
/// deletes `from`.
async fn merge_tags(
    conn: &mut AsyncPgConnection,
    from: &[String],
    into: &str,
) -> diesel::QueryResult<()> {
    use diesel::sql_types::{Array, Text};
    diesel::sql_query(
        "INSERT INTO recipe_tags (recipe_id, tag_id, position) \
         SELECT recipe_id, $2, min(position) FROM recipe_tags WHERE tag_id = ANY($1) \
         GROUP BY recipe_id \
         ON CONFLICT (recipe_id, tag_id) DO UPDATE SET position = EXCLUDED.position \
         WHERE EXCLUDED.position < recipe_tags.position",
    )
    .bind::<Array<Text>, _>(from)
    .bind::<Text, _>(into)
    .execute(conn)
    .await?;
    // Cascades to their recipe_tags rows.
    diesel::sql_query("DELETE FROM tags WHERE id = ANY($1)")
        .bind::<Array<Text>, _>(from)
        .execute(conn)
        .await?;
    Ok(())
}

/// One-off data migration 030 (Foodly-FE #762, claim `030_tag_tokens`): tag tokens (`{Tag}`,
/// `{!Tag}`) in the recipe texts the editor allows them in are rewritten to the existing tag ids
/// with [`rewrite_tag_tokens`]; 029 renamed the tags but not the tokens. Runs after
/// [`canonicalize_tags`] so it sees the final ids.
///
/// Changed recipe rows and child rows bump `sync_version` through the triggers of 025;
/// `updated_at` is not touched. Personal notes have no trigger, so their recipes are bumped here.
///
/// [`rewrite_tag_tokens`]: crate::services::tag_tokens::rewrite_tag_tokens
pub async fn rewrite_stored_tag_tokens(conn: &mut AsyncPgConnection) -> anyhow::Result<()> {
    use crate::services::tag_tokens::tag_token_lookup;
    use diesel::QueryDsl;
    use diesel_async::AsyncConnection;

    let counts = conn
        .transaction::<_, diesel::result::Error, _>(async move |conn| {
            let claimed = diesel::sql_query(
                "INSERT INTO data_migrations (name) VALUES ('030_tag_tokens') \
                 ON CONFLICT (name) DO NOTHING",
            )
            .execute(conn)
            .await?;
            if claimed == 0 {
                return Ok(None);
            }
            let ids: Vec<String> = crate::schema::tags::table
                .select(crate::schema::tags::id)
                .load(conn)
                .await?;
            let lookup = tag_token_lookup(ids);
            let mut counts: Vec<(&'static str, usize)> = Vec::new();
            rewrite_recipe_row_tokens(conn, &lookup, &mut counts).await?;
            for (table, column, label) in [
                ("sections", "name", "sections.name"),
                ("steps", "text", "steps.text"),
            ] {
                counts.push((
                    label,
                    rewrite_column_tokens(conn, &lookup, table, column).await?,
                ));
            }
            rewrite_ingredient_tokens(conn, &lookup, &mut counts).await?;
            counts.push((
                "recipe_notes.text",
                rewrite_note_tokens(conn, &lookup).await?,
            ));
            Ok(Some(counts))
        })
        .await?;
    if let Some(counts) = counts {
        let summary: Vec<String> = counts.iter().map(|(c, n)| format!("{c} {n}")).collect();
        eprintln!("030_tag_tokens: changed rows: {}", summary.join(", "));
    }
    Ok(())
}

/// Rows of the one-text-column tables in [`rewrite_column_tokens`].
#[derive(diesel::QueryableByName)]
struct IdText {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    id: i64,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    value: Option<String>,
}

fn rewrite_opt(
    value: Option<&str>,
    lookup: &std::collections::HashMap<String, String>,
) -> Option<String> {
    value.map(|v| crate::services::tag_tokens::rewrite_tag_tokens(v, lookup))
}

/// `recipes.name`, `time_display`, `size_text`, `size_note` and each element of `notes`; one
/// UPDATE per changed recipe (the row trigger bumps it once).
async fn rewrite_recipe_row_tokens(
    conn: &mut AsyncPgConnection,
    lookup: &std::collections::HashMap<String, String>,
    counts: &mut Vec<(&'static str, usize)>,
) -> diesel::QueryResult<()> {
    use crate::services::tag_tokens::rewrite_tag_tokens;
    use diesel::sql_types::{Array, BigInt, Nullable, Text};

    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = BigInt)]
        id: i64,
        #[diesel(sql_type = Text)]
        name: String,
        #[diesel(sql_type = Nullable<Text>)]
        time_display: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        size_text: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        size_note: Option<String>,
        #[diesel(sql_type = Array<Nullable<Text>>)]
        notes: Vec<Option<String>>,
    }

    let rows: Vec<Row> = diesel::sql_query(
        "SELECT id, name, time_display, size_text, size_note, notes FROM recipes \
         WHERE concat_ws(' ', name, time_display, size_text, size_note, \
                         array_to_string(notes, ' ')) LIKE '%{%}%' \
         ORDER BY id",
    )
    .load(conn)
    .await?;
    let mut changed = [0_usize; 5];
    for row in rows {
        let name = rewrite_tag_tokens(&row.name, lookup);
        let time_display = rewrite_opt(row.time_display.as_deref(), lookup);
        let size_text = rewrite_opt(row.size_text.as_deref(), lookup);
        let size_note = rewrite_opt(row.size_note.as_deref(), lookup);
        let notes: Vec<Option<String>> = row
            .notes
            .iter()
            .map(|n| rewrite_opt(n.as_deref(), lookup))
            .collect();
        let diffs = [
            name != row.name,
            time_display != row.time_display,
            size_text != row.size_text,
            size_note != row.size_note,
            notes != row.notes,
        ];
        if !diffs.contains(&true) {
            continue;
        }
        for (count, diff) in changed.iter_mut().zip(diffs) {
            *count += usize::from(diff);
        }
        diesel::sql_query(
            "UPDATE recipes SET name = $2, time_display = $3, size_text = $4, size_note = $5, \
             notes = $6 WHERE id = $1",
        )
        .bind::<BigInt, _>(row.id)
        .bind::<Text, _>(&name)
        .bind::<Nullable<Text>, _>(&time_display)
        .bind::<Nullable<Text>, _>(&size_text)
        .bind::<Nullable<Text>, _>(&size_note)
        .bind::<Array<Nullable<Text>>, _>(&notes)
        .execute(conn)
        .await?;
    }
    for (column, n) in [
        "recipes.name",
        "recipes.time_display",
        "recipes.size_text",
        "recipes.size_note",
        "recipes.notes",
    ]
    .into_iter()
    .zip(changed)
    {
        counts.push((column, n));
    }
    Ok(())
}

/// One nullable text column of a table with a `bigint id`, all changed rows in one statement, so
/// the statement triggers of 025 bump each recipe once. Returns the number of changed rows.
async fn rewrite_column_tokens(
    conn: &mut AsyncPgConnection,
    lookup: &std::collections::HashMap<String, String>,
    table: &'static str,
    column: &'static str,
) -> diesel::QueryResult<usize> {
    use diesel::sql_types::{Array, BigInt, Nullable, Text};

    let rows: Vec<IdText> = diesel::sql_query(format!(
        "SELECT id, {column} AS value FROM {table} WHERE {column} LIKE '%{{%}}%' ORDER BY id"
    ))
    .load(conn)
    .await?;
    let (ids, values): (Vec<i64>, Vec<Option<String>>) = rows
        .into_iter()
        .filter_map(|row| {
            let new = rewrite_opt(row.value.as_deref(), lookup);
            (new != row.value).then_some((row.id, new))
        })
        .unzip();
    if ids.is_empty() {
        return Ok(0);
    }
    diesel::sql_query(format!(
        "UPDATE {table} t SET {column} = v.value \
         FROM unnest($1::bigint[], $2::text[]) AS v(id, value) WHERE t.id = v.id"
    ))
    .bind::<Array<BigInt>, _>(&ids)
    .bind::<Array<Nullable<Text>>, _>(&values)
    .execute(conn)
    .await?;
    Ok(ids.len())
}

/// `recipe_ingredients.text`, `amount`, `amount_prefix`, `unit`, `display_name` in one statement.
async fn rewrite_ingredient_tokens(
    conn: &mut AsyncPgConnection,
    lookup: &std::collections::HashMap<String, String>,
    counts: &mut Vec<(&'static str, usize)>,
) -> diesel::QueryResult<()> {
    use diesel::sql_types::{Array, BigInt, Nullable, Text};

    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = BigInt)]
        id: i64,
        #[diesel(sql_type = Nullable<Text>)]
        text: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        amount: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        amount_prefix: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        unit: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        display_name: Option<String>,
    }

    let rows: Vec<Row> = diesel::sql_query(
        "SELECT id, text, amount, amount_prefix, unit, display_name FROM recipe_ingredients \
         WHERE concat_ws(' ', text, amount, amount_prefix, unit, display_name) LIKE '%{%}%' \
         ORDER BY id",
    )
    .load(conn)
    .await?;
    let mut changed = [0_usize; 5];
    let mut ids = Vec::new();
    let mut columns: [Vec<Option<String>>; 5] = Default::default();
    for row in rows {
        let old = [
            row.text,
            row.amount,
            row.amount_prefix,
            row.unit,
            row.display_name,
        ];
        let new = old.clone().map(|v| rewrite_opt(v.as_deref(), lookup));
        if old == new {
            continue;
        }
        ids.push(row.id);
        for (i, value) in new.into_iter().enumerate() {
            changed[i] += usize::from(value != old[i]);
            columns[i].push(value);
        }
    }
    if !ids.is_empty() {
        let [text, amount, amount_prefix, unit, display_name] = &columns;
        diesel::sql_query(
            "UPDATE recipe_ingredients t SET text = v.text, amount = v.amount, \
             amount_prefix = v.amount_prefix, unit = v.unit, display_name = v.display_name \
             FROM unnest($1::bigint[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[]) \
                 AS v(id, text, amount, amount_prefix, unit, display_name) \
             WHERE t.id = v.id",
        )
        .bind::<Array<BigInt>, _>(&ids)
        .bind::<Array<Nullable<Text>>, _>(text)
        .bind::<Array<Nullable<Text>>, _>(amount)
        .bind::<Array<Nullable<Text>>, _>(amount_prefix)
        .bind::<Array<Nullable<Text>>, _>(unit)
        .bind::<Array<Nullable<Text>>, _>(display_name)
        .execute(conn)
        .await?;
    }
    for (column, n) in [
        "recipe_ingredients.text",
        "recipe_ingredients.amount",
        "recipe_ingredients.amount_prefix",
        "recipe_ingredients.unit",
        "recipe_ingredients.display_name",
    ]
    .into_iter()
    .zip(changed)
    {
        counts.push((column, n));
    }
    Ok(())
}

/// Personal notes (`recipe_notes.text`), keeping their `updated_at`; bumps the recipes'
/// `sync_version` itself, as no trigger watches this table.
async fn rewrite_note_tokens(
    conn: &mut AsyncPgConnection,
    lookup: &std::collections::HashMap<String, String>,
) -> diesel::QueryResult<usize> {
    use crate::services::tag_tokens::rewrite_tag_tokens;
    use diesel::sql_types::{Array, BigInt, Text};

    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = BigInt)]
        recipe_id: i64,
        #[diesel(sql_type = BigInt)]
        user_id: i64,
        #[diesel(sql_type = Text)]
        text: String,
    }

    let rows: Vec<Row> = diesel::sql_query(
        "SELECT recipe_id, user_id, text FROM recipe_notes WHERE text LIKE '%{%}%' \
         ORDER BY recipe_id, user_id",
    )
    .load(conn)
    .await?;
    let mut recipe_ids = Vec::new();
    let mut user_ids = Vec::new();
    let mut texts = Vec::new();
    for row in rows {
        let text = rewrite_tag_tokens(&row.text, lookup);
        if text != row.text {
            recipe_ids.push(row.recipe_id);
            user_ids.push(row.user_id);
            texts.push(text);
        }
    }
    if recipe_ids.is_empty() {
        return Ok(0);
    }
    diesel::sql_query(
        "UPDATE recipe_notes t SET text = v.text \
         FROM unnest($1::bigint[], $2::bigint[], $3::text[]) AS v(recipe_id, user_id, text) \
         WHERE t.recipe_id = v.recipe_id AND t.user_id = v.user_id",
    )
    .bind::<Array<BigInt>, _>(&recipe_ids)
    .bind::<Array<BigInt>, _>(&user_ids)
    .bind::<Array<Text>, _>(&texts)
    .execute(conn)
    .await?;
    diesel::sql_query(
        "UPDATE recipes SET sync_version = sync_version + 1 WHERE id IN (SELECT unnest($1::bigint[]))",
    )
    .bind::<Array<BigInt>, _>(&recipe_ids)
    .execute(conn)
    .await?;
    Ok(texts.len())
}
