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
    Ok(())
}
