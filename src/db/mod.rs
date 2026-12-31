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
    include_str!("migrations/032_tag_aliases.sql"),
    include_str!("migrations/033_share_invites.sql"),
    include_str!("migrations/034_shopping_list_categories.sql"),
    include_str!("migrations/035_shopping_list_shares.sql"),
    include_str!("migrations/036_shared_categories.sql"),
    include_str!("migrations/037_category_public_links.sql"),
    include_str!("migrations/038_meal_slots.sql"),
    include_str!("migrations/039_drop_recipe_time_nutrition.sql"),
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
    let dry_run = env::var("TAG_MIGRATION_DRY_RUN").is_ok_and(|v| v == "1");
    migrate_legacy_tags(&mut conn, dry_run).await?;
    remove_svg_tags(&mut conn, dry_run).await?;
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
            // Through to_jsonb, as 040 drops the column.
            "SELECT id, to_jsonb(t) ->> 'svg' IS NOT NULL AS curated FROM tags t \
             ORDER BY curated DESC, id",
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

/// Moves the recipes and aliases (`tag_aliases`, which forbid deleting their target) of the tags
/// `from` to `into` (smallest position per recipe, as in 018) and deletes `from`.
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
    diesel::sql_query("UPDATE tag_aliases SET new_id = $2 WHERE new_id = ANY($1)")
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
            let lookup = load_tag_token_lookup(conn).await?;
            let counts = rewrite_all_tag_tokens(conn, &lookup).await?;
            Ok(Some(counts))
        })
        .await?;
    if let Some(counts) = counts {
        eprintln!("030_tag_tokens: changed rows: {}", count_summary(&counts));
    }
    Ok(())
}

/// The tag ids as a [`tag_token_lookup`], plus the aliases of renamed tags
/// ([`add_tag_aliases`]): what recipe saves and the token migrations rewrite tokens with.
///
/// [`tag_token_lookup`]: crate::services::tag_tokens::tag_token_lookup
/// [`add_tag_aliases`]: crate::services::tag_tokens::add_tag_aliases
pub async fn load_tag_token_lookup(
    conn: &mut AsyncPgConnection,
) -> diesel::QueryResult<std::collections::HashMap<String, String>> {
    use crate::schema::{tag_aliases, tags};
    use crate::services::tag_tokens::{add_tag_aliases, tag_token_lookup};
    use diesel::QueryDsl;

    let ids: Vec<String> = tags::table.select(tags::id).load(conn).await?;
    let aliases: Vec<(String, String)> = tag_aliases::table
        .select((tag_aliases::old_id_lower, tag_aliases::new_id))
        .load(conn)
        .await?;
    let mut lookup = tag_token_lookup(ids);
    add_tag_aliases(&mut lookup, aliases);
    Ok(lookup)
}

/// Rewrites the tag tokens in every column the editor allows them in (see 030) with `lookup`;
/// returns the number of changed rows per column.
async fn rewrite_all_tag_tokens(
    conn: &mut AsyncPgConnection,
    lookup: &std::collections::HashMap<String, String>,
) -> diesel::QueryResult<Vec<(&'static str, usize)>> {
    let mut counts: Vec<(&'static str, usize)> = Vec::new();
    rewrite_recipe_row_tokens(conn, lookup, &mut counts).await?;
    for (table, column, label) in [
        ("sections", "name", "sections.name"),
        ("steps", "text", "steps.text"),
    ] {
        counts.push((
            label,
            rewrite_column_tokens(conn, lookup, table, column).await?,
        ));
    }
    rewrite_ingredient_tokens(conn, lookup, &mut counts).await?;
    counts.push((
        "recipe_notes.text",
        rewrite_note_tokens(conn, lookup).await?,
    ));
    Ok(counts)
}

fn count_summary(counts: &[(&str, usize)]) -> String {
    counts
        .iter()
        .map(|(column, n)| format!("{column} {n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a legacy tag (no icon yet) becomes in 032.
#[derive(Debug, PartialEq, Eq)]
enum LegacyTarget {
    /// Stays as it is.
    Keep,
    /// Keeps its id and becomes the variant it already looks like: the FE splits `X~lucide:leaf`
    /// into name and icon anyway, so renaming it would only break the tokens new clients write.
    Variant { name: String, icon: String },
    /// Gets a new id from `name` and `icon`.
    Rename { name: String, icon: Option<String> },
}

/// An operator SVG (valid hash) makes the tag `Name~svg:<hash>`; otherwise a name with a `~`
/// (now the icon separator) whose part after the first `~` is a creatable ref and whose part
/// before it is a normalized name becomes that variant, any other `~` turns into `-`. Renamed
/// names are [`normalize_tag`]ged.
///
/// [`normalize_tag`]: crate::services::validation::normalize_tag
fn legacy_tag_target(name: &str, svg: Option<&str>) -> LegacyTarget {
    use crate::services::validation::{is_creatable_icon_ref, is_svg_hash, normalize_tag};
    let renamed = normalize_tag(&name.replace('~', "-"));
    if let Some(hash) = svg.filter(|s| is_svg_hash(s)) {
        if renamed.is_empty() {
            return LegacyTarget::Keep;
        }
        return LegacyTarget::Rename {
            name: renamed,
            icon: Some(format!("svg:{hash}")),
        };
    }
    let Some((prefix, icon)) = name.split_once('~') else {
        return LegacyTarget::Keep;
    };
    if is_creatable_icon_ref(icon) && !prefix.is_empty() && normalize_tag(prefix) == prefix {
        return LegacyTarget::Variant {
            name: prefix.to_string(),
            icon: icon.to_string(),
        };
    }
    if renamed.is_empty() {
        return LegacyTarget::Keep;
    }
    LegacyTarget::Rename {
        name: renamed,
        icon: None,
    }
}

/// One-off data migration 032 (Foodly-FE #764, claim `032_tag_aliases`): legacy tags become
/// variants (#763) and the texts follow.
///
/// - A tag with an operator SVG (formerly "curated") becomes `Name~svg:<hash>`, its name
///   normalized; a tag whose name still holds a `~` (from before `~` separated the icon) becomes
///   the variant it looks like or gets `-` instead (see [`legacy_tag_target`]). Renames cascade to
///   `recipe_tags`; should the new id already exist (case-insensitively) or be an alias, the tag
///   is merged into that tag as in 029.
/// - Every old id is kept in `tag_aliases`, so saves map it to the new id from now on.
/// - Then all tag tokens are rewritten with the ids and the aliases, as in 030.
///
/// Each rename and the changed rows per column are logged. Changed recipes bump their
/// `sync_version` through the triggers of 025 (personal notes here, see
/// [`rewrite_stored_tag_tokens`]); `updated_at` stays. With `dry_run` (env
/// `TAG_MIGRATION_DRY_RUN=1` on start) everything is done and logged, then rolled back including
/// the claim, so the next normal start migrates.
pub async fn migrate_legacy_tags(
    conn: &mut AsyncPgConnection,
    dry_run: bool,
) -> anyhow::Result<()> {
    use diesel::sql_types::{Nullable, Text};
    use diesel_async::AsyncConnection;

    #[derive(diesel::QueryableByName)]
    struct Legacy {
        #[diesel(sql_type = Text)]
        id: String,
        #[diesel(sql_type = Text)]
        name: String,
        #[diesel(sql_type = Nullable<Text>)]
        svg: Option<String>,
    }
    let log = if dry_run {
        "032_tag_aliases (dry run, rolled back)"
    } else {
        "032_tag_aliases"
    };
    let result = conn
        .transaction::<_, diesel::result::Error, _>(async move |conn| {
            let claimed = diesel::sql_query(
                "INSERT INTO data_migrations (name) VALUES ('032_tag_aliases') \
                 ON CONFLICT (name) DO NOTHING",
            )
            .execute(conn)
            .await?;
            if claimed == 0 {
                return Ok(());
            }
            let legacy: Vec<Legacy> = diesel::sql_query(
                // `svg` through to_jsonb, as 040 drops the column.
                "SELECT id, name, svg FROM ( \
                     SELECT id, name, icon, to_jsonb(t) ->> 'svg' AS svg FROM tags t \
                 ) t \
                 WHERE icon IS NULL AND (svg IS NOT NULL OR strpos(name, '~') > 0) ORDER BY id",
            )
            .load(conn)
            .await?;
            let mut renamed = 0_usize;
            for tag in legacy {
                let (name, icon) = match legacy_tag_target(&tag.name, tag.svg.as_deref()) {
                    LegacyTarget::Keep => {
                        eprintln!("{log}: tag {:?} keeps its id (svg {:?})", tag.id, tag.svg);
                        continue;
                    }
                    LegacyTarget::Variant { name, icon } => {
                        eprintln!(
                            "{log}: {:?} is now the variant {name:?} with icon {icon:?}",
                            tag.id
                        );
                        diesel::sql_query("UPDATE tags SET name = $2, icon = $3 WHERE id = $1")
                            .bind::<Text, _>(&tag.id)
                            .bind::<Text, _>(&name)
                            .bind::<Text, _>(&icon)
                            .execute(conn)
                            .await?;
                        continue;
                    }
                    LegacyTarget::Rename { name, icon } => (name, icon),
                };
                move_tag(conn, log, &tag.id, &name, icon.as_deref()).await?;
                renamed += 1;
            }
            let lookup = load_tag_token_lookup(conn).await?;
            let counts = rewrite_all_tag_tokens(conn, &lookup).await?;
            eprintln!(
                "{log}: tags renamed or merged: {renamed}; changed rows: {}",
                count_summary(&counts)
            );
            if dry_run {
                return Err(diesel::result::Error::RollbackTransaction);
            }
            Ok(())
        })
        .await;
    match result {
        Err(diesel::result::Error::RollbackTransaction) if dry_run => Ok(()),
        other => Ok(other?),
    }
}

/// Gives the tag `id` the id built from `name` and `icon`, or merges it into the tag that already
/// has that id (case-insensitively) or alias; either way `id` becomes an alias of the result.
async fn move_tag(
    conn: &mut AsyncPgConnection,
    log: &str,
    id: &str,
    name: &str,
    icon: Option<&str>,
) -> diesel::QueryResult<()> {
    use crate::services::tag_tokens::tag_token_key;
    use diesel::OptionalExtension;
    use diesel::sql_types::{Nullable, Text};

    #[derive(diesel::QueryableByName)]
    struct Holder {
        #[diesel(sql_type = Text)]
        id: String,
    }

    let new_id = icon.map_or_else(|| name.to_string(), |icon| format!("{name}~{icon}"));
    // An earlier rename may have left the new id as an alias (`A-b` with an SVG became
    // `A-b~svg:…`, then `A~b` → `A-b`): follow it, so no tag lives under the alias key of another.
    // The alias may also name this very tag (040 takes `Portionen~svg:…` back to `Portionen`):
    // merging a tag into itself would delete it.
    let holder: Option<Holder> = diesel::sql_query(
        "SELECT new_id AS id FROM tag_aliases WHERE old_id_lower = $1 AND new_id <> $3 \
         UNION ALL \
         (SELECT id FROM tags WHERE lower(id) = lower($2) AND id <> $3 LIMIT 1) \
         LIMIT 1",
    )
    .bind::<Text, _>(tag_token_key(&new_id))
    .bind::<Text, _>(&new_id)
    .bind::<Text, _>(id)
    .get_result(conn)
    .await
    .optional()?;
    let target = match holder {
        Some(holder) => {
            eprintln!("{log}: {id:?} merged into {:?}", holder.id);
            merge_tags(conn, &[id.to_string()], &holder.id).await?;
            holder.id
        }
        None => {
            eprintln!("{log}: {id:?} renamed to {new_id:?}");
            diesel::sql_query("UPDATE tags SET id = $2, name = $3, icon = $4 WHERE id = $1")
                .bind::<Text, _>(id)
                .bind::<Text, _>(&new_id)
                .bind::<Text, _>(name)
                .bind::<Nullable<Text>, _>(icon)
                .execute(conn)
                .await?;
            new_id
        }
    };
    let inserted = diesel::sql_query(
        "INSERT INTO tag_aliases (old_id_lower, new_id) VALUES ($1, $2) \
         ON CONFLICT (old_id_lower) DO NOTHING",
    )
    .bind::<Text, _>(tag_token_key(id))
    .bind::<Text, _>(&target)
    .execute(conn)
    .await?;
    if inserted == 0 {
        eprintln!("{log}: no alias for {id:?}, its key is taken");
    }
    Ok(())
}

/// One-off data migration 040 (Foodly-FE #969, claim `040_remove_svg_tags`): the operator icons of
/// earlier versions are gone. Runs after [`migrate_legacy_tags`], which creates `svg:` variants from
/// `tags.svg` on a database from before 032.
///
/// - Every variant `Name~svg:<hash>` becomes `Name`, or is merged into the tag `Name` if there is
///   one. Its id stays valid as an alias, and the aliases it had follow it.
/// - All tag tokens are rewritten as in 032.
/// - Then the column `tags.svg` is dropped. Everything that runs on each start must therefore cope
///   without it (see 018, [`canonicalize_tags`], [`migrate_legacy_tags`]).
///
/// One transaction. `dry_run` logs and rolls back as in [`migrate_legacy_tags`]; if 032 itself was
/// only a dry run, the log misses the variants 032 would have created.
pub async fn remove_svg_tags(conn: &mut AsyncPgConnection, dry_run: bool) -> anyhow::Result<()> {
    use diesel::sql_types::Text;
    use diesel_async::AsyncConnection;

    #[derive(diesel::QueryableByName)]
    struct SvgTag {
        #[diesel(sql_type = Text)]
        id: String,
        #[diesel(sql_type = Text)]
        name: String,
    }

    let log = if dry_run {
        "040_remove_svg_tags (dry run, rolled back)"
    } else {
        "040_remove_svg_tags"
    };
    let result = conn
        .transaction::<_, diesel::result::Error, _>(async move |conn| {
            let claimed = diesel::sql_query(
                "INSERT INTO data_migrations (name) VALUES ('040_remove_svg_tags') \
                 ON CONFLICT (name) DO NOTHING",
            )
            .execute(conn)
            .await?;
            if claimed == 0 {
                return Ok(());
            }
            let tags: Vec<SvgTag> =
                diesel::sql_query("SELECT id, name FROM tags WHERE icon LIKE 'svg:%' ORDER BY id")
                    .load(conn)
                    .await?;
            for tag in &tags {
                move_tag(conn, log, &tag.id, &tag.name, None).await?;
            }
            let lookup = load_tag_token_lookup(conn).await?;
            let counts = rewrite_all_tag_tokens(conn, &lookup).await?;
            eprintln!(
                "{log}: tags renamed or merged: {}; changed rows: {}",
                tags.len(),
                count_summary(&counts)
            );
            diesel::sql_query("ALTER TABLE tags DROP COLUMN IF EXISTS svg")
                .execute(conn)
                .await?;
            if dry_run {
                return Err(diesel::result::Error::RollbackTransaction);
            }
            Ok(())
        })
        .await;
    match result {
        Err(diesel::result::Error::RollbackTransaction) if dry_run => Ok(()),
        other => Ok(other?),
    }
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

/// `recipes.name`, `size_text`, `size_note` and each element of `notes`; one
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
        size_text: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        size_note: Option<String>,
        #[diesel(sql_type = Array<Nullable<Text>>)]
        notes: Vec<Option<String>>,
    }

    let rows: Vec<Row> = diesel::sql_query(
        "SELECT id, name, size_text, size_note, notes FROM recipes \
         WHERE concat_ws(' ', name, size_text, size_note, \
                         array_to_string(notes, ' ')) LIKE '%{%}%' \
         ORDER BY id",
    )
    .load(conn)
    .await?;
    let mut changed = [0_usize; 4];
    for row in rows {
        let name = rewrite_tag_tokens(&row.name, lookup);
        let size_text = rewrite_opt(row.size_text.as_deref(), lookup);
        let size_note = rewrite_opt(row.size_note.as_deref(), lookup);
        let notes: Vec<Option<String>> = row
            .notes
            .iter()
            .map(|n| rewrite_opt(n.as_deref(), lookup))
            .collect();
        let diffs = [
            name != row.name,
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
            "UPDATE recipes SET name = $2, size_text = $3, size_note = $4, \
             notes = $5 WHERE id = $1",
        )
        .bind::<BigInt, _>(row.id)
        .bind::<Text, _>(&name)
        .bind::<Nullable<Text>, _>(&size_text)
        .bind::<Nullable<Text>, _>(&size_note)
        .bind::<Array<Nullable<Text>>, _>(&notes)
        .execute(conn)
        .await?;
    }
    for (column, n) in [
        "recipes.name",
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

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn rename(name: &str, icon: Option<&str>) -> LegacyTarget {
        LegacyTarget::Rename {
            name: name.to_string(),
            icon: icon.map(ToString::to_string),
        }
    }

    #[test]
    fn legacy_tag_targets() {
        let svg = format!("svg:{HASH}");
        assert_eq!(
            legacy_tag_target("Portionen", Some(HASH)),
            rename("Portionen", Some(&svg))
        );
        assert_eq!(
            legacy_tag_target("BBQ  & Grill", Some(HASH)),
            rename("BBQ & Grill", Some(&svg))
        );
        assert_eq!(
            legacy_tag_target("A~lucide:leaf", Some(HASH)),
            rename("A-lucide:leaf", Some(&svg))
        );
        assert_eq!(legacy_tag_target("A~b", None), rename("A-b", None));
        assert_eq!(legacy_tag_target("A~b~c", None), rename("A-b-c", None));
        assert_eq!(legacy_tag_target("~", None), rename("-", None));
        assert_eq!(
            legacy_tag_target("X~lucide:leaf", None),
            LegacyTarget::Variant {
                name: "X".to_string(),
                icon: "lucide:leaf".to_string()
            }
        );
        // Not a normalized name, not a creatable ref, or no name: renamed instead.
        assert_eq!(
            legacy_tag_target("X ~lucide:leaf", None),
            rename("X -lucide:leaf", None)
        );
        assert_eq!(
            legacy_tag_target("X~svg:ab", None),
            rename("X-svg:ab", None)
        );
        assert_eq!(
            legacy_tag_target("~lucide:leaf", None),
            rename("-lucide:leaf", None)
        );
        assert_eq!(
            legacy_tag_target("Kaputt", Some("keinhash")),
            LegacyTarget::Keep
        );
        assert_eq!(legacy_tag_target("Plain", None), LegacyTarget::Keep);
    }
}
