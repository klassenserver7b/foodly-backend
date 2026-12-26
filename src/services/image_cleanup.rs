//! Periodic removal of orphaned images (Foodly-FE #554).
//!
//! Images are uploaded as soon as they are picked in the editor, before the
//! recipe is saved, so discarded edits, deleted recipes and removed gallery
//! entries leave `images` rows and files behind that nothing references.
//! Rule: an image lives only while a recipe (main or gallery image) or a
//! user's profile picture references it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use diesel::dsl::{exists, not, sql};
use diesel::prelude::*;
use diesel::sql_types::Timestamptz;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use crate::db::{DbPool, lock_image_hash};
use crate::schema::{image_releases, images, recipe_images, recipes, tags, users};
use crate::services::storage;

/// Grace period when `IMAGE_ORPHAN_GRACE_HOURS` is unset or invalid.
pub const DEFAULT_GRACE_HOURS: i32 = 24;

/// How often the server runs the cleanup (and once right after start).
pub const CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Cleanup settings from the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupConfig {
    /// `false` with `IMAGE_CLEANUP=off`.
    pub enabled: bool,
    /// Unreferenced images younger than this (by `images.uploaded_at` and `image_releases`) are kept,
    /// for edits in progress and the offline queue.
    pub grace_hours: i32,
}

impl CleanupConfig {
    /// Reads `IMAGE_CLEANUP` (`off` disables) and `IMAGE_ORPHAN_GRACE_HOURS`
    /// (whole hours > 0, else [`DEFAULT_GRACE_HOURS`]).
    #[must_use]
    pub fn from_env() -> Self {
        Self::parse(
            std::env::var("IMAGE_CLEANUP").ok().as_deref(),
            std::env::var("IMAGE_ORPHAN_GRACE_HOURS").ok().as_deref(),
        )
    }

    fn parse(cleanup: Option<&str>, grace_hours: Option<&str>) -> Self {
        let enabled = !cleanup.is_some_and(|v| v.trim().eq_ignore_ascii_case("off"));
        let grace_hours = grace_hours
            .and_then(|raw| raw.trim().parse::<i32>().ok())
            .filter(|h| *h > 0)
            .unwrap_or(DEFAULT_GRACE_HOURS);
        Self {
            enabled,
            grace_hours,
        }
    }
}

/// What one cleanup run removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CleanupReport {
    /// Deleted `images` rows (their `image_uploaders` go by `ON DELETE CASCADE`).
    pub images: u64,
    /// Deleted files.
    pub files: u64,
    /// Size of the deleted files.
    pub bytes: u64,
    /// Images skipped because of an error (retried on the next run), and files
    /// that could not be deleted after their row was (logged, not retried).
    pub failed: u64,
}

/// Starts the hourly cleanup on the current runtime, the first run right away;
/// `None` when disabled.
pub fn spawn(
    pool: DbPool,
    storage_dir: PathBuf,
    config: CleanupConfig,
) -> Option<tokio::task::JoinHandle<()>> {
    if !config.enabled {
        println!("image cleanup: disabled (IMAGE_CLEANUP=off)");
        return None;
    }
    Some(tokio::spawn(async move {
        let mut interval = tokio::time::interval(CLEANUP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match cleanup_orphan_images(&pool, &storage_dir, config.grace_hours).await {
                Ok(report) => println!(
                    "image cleanup: removed {} orphaned images, {} files, {} bytes ({} failed; grace {} h)",
                    report.images, report.files, report.bytes, report.failed, config.grace_hours
                ),
                Err(err) => eprintln!("image cleanup failed: {err:?}"),
            }
        }
    }))
}

/// Deletes every image that nothing references and that was neither uploaded
/// nor dropped by a recipe or profile picture in the last `grace_hours`: its row in one transaction per image, then its file
/// unless a profile picture or tag icon still uses the same bytes.
///
/// # Errors
///
/// Only when the candidates cannot be listed; a failing image is counted in
/// [`CleanupReport::failed`] and the run continues.
pub async fn cleanup_orphan_images(
    pool: &DbPool,
    storage_dir: &Path,
    grace_hours: i32,
) -> anyhow::Result<CleanupReport> {
    let mut conn = pool.get().await?;
    let candidates: Vec<(i64, String)> = images::table
        .filter(orphaned(grace_hours))
        .select((images::id, images::hash))
        .order(images::id)
        .load(&mut conn)
        .await?;

    // Releases older than the grace period no longer protect anything.
    diesel::delete(image_releases::table)
        .filter(image_releases::released_at.lt(cutoff(grace_hours)))
        .execute(&mut conn)
        .await?;

    let mut report = CleanupReport::default();
    for (id, hash) in candidates {
        match remove_orphan(&mut conn, id, &hash, grace_hours).await {
            Ok(false) => continue,
            Ok(true) => report.images += 1,
            Err(err) => {
                report.failed += 1;
                eprintln!("image cleanup: image {id} skipped: {err:?}");
                continue;
            }
        }
        match remove_file_if_unused(&mut conn, storage_dir, &hash).await {
            Ok(None) => {}
            Ok(Some(bytes)) => {
                report.files += 1;
                report.bytes += bytes;
            }
            // The row is gone, so no later run retries this file.
            Err(err) => {
                report.failed += 1;
                eprintln!("image cleanup: file of image {id} ({hash}) left on disk: {err:?}");
            }
        }
    }
    Ok(report)
}

/// Database time minus the grace period (an `i32`, so formatting it is safe).
fn cutoff(grace_hours: i32) -> diesel::expression::SqlLiteral<Timestamptz> {
    sql::<Timestamptz>(&format!("now() - make_interval(hours => {grace_hours})"))
}

/// The cleanup rule for `images` rows: unreferenced and past the grace period.
#[allow(clippy::type_complexity)]
fn orphaned(
    grace_hours: i32,
) -> Box<dyn BoxableExpression<images::table, diesel::pg::Pg, SqlType = diesel::sql_types::Bool>> {
    Box::new(
        images::uploaded_at
            .lt(cutoff(grace_hours))
            .and(not(exists(
                image_releases::table
                    .filter(image_releases::image_id.eq(images::id))
                    .filter(image_releases::released_at.ge(cutoff(grace_hours))),
            )))
            .and(not(exists(
                recipe_images::table.filter(recipe_images::image_id.eq(images::id)),
            )))
            .and(not(exists(
                recipes::table.filter(recipes::main_image_id.eq(images::id.nullable())),
            )))
            .and(not(exists(
                users::table.filter(users::profile_picture.eq(images::hash.nullable())),
            ))),
    )
}

/// Deletes the row of one candidate if it is still orphaned; `false` when it
/// was kept (attached, re-uploaded or busy meanwhile).
async fn remove_orphan(
    conn: &mut AsyncPgConnection,
    id: i64,
    hash: &str,
    grace_hours: i32,
) -> anyhow::Result<bool> {
    conn.transaction::<_, anyhow::Error, _>(async |conn| {
        // Same order as uploads and `DELETE /images`: hash lock, then the
        // row lock. A row another transaction holds (e.g. a recipe save
        // attaching it, whose foreign-key check takes a key-share lock) is
        // skipped until the next run: once that save commits, the image is
        // referenced; waiting would only stall the run.
        lock_image_hash(conn, hash).await?;
        let locked = images::table
            .find(id)
            .select(images::id)
            .for_update()
            .skip_locked()
            .first::<i64>(conn)
            .await
            .optional()?;
        if locked.is_none() {
            return Ok(false);
        }
        let still_orphaned: bool = diesel::select(exists(
            images::table
                .filter(images::id.eq(id))
                .filter(orphaned(grace_hours)),
        ))
        .get_result(conn)
        .await?;
        if !still_orphaned {
            return Ok(false);
        }
        diesel::delete(images::table.find(id)).execute(conn).await?;
        Ok(true)
    })
    .await
}

/// Deletes the file of `hash` unless an `images` row (a re-upload since the
/// row was deleted), a profile picture or a tag icon uses it. Runs after the
/// row's deletion has committed, under the hash lock so no upload can write
/// the file in between. Returns the size of the deleted file.
async fn remove_file_if_unused(
    conn: &mut AsyncPgConnection,
    storage_dir: &Path,
    hash: &str,
) -> anyhow::Result<Option<u64>> {
    let storage_dir = storage_dir.to_path_buf();
    conn.transaction::<_, anyhow::Error, _>(async |conn| {
        lock_image_hash(conn, hash).await?;
        let in_use: bool = diesel::select(
            exists(images::table.filter(images::hash.eq(hash)))
                .or(exists(users::table.filter(users::profile_picture.eq(hash))))
                .or(exists(tags::table.filter(tags::svg.eq(hash)))),
        )
        .get_result(conn)
        .await?;
        if in_use {
            return Ok(None);
        }
        // Legacy rows may carry hashes that are no file name (e.g. seed data).
        let Ok(path) = storage::get_image_path(&storage_dir, hash) else {
            return Ok(None);
        };
        let size = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        tokio::fs::remove_file(&path).await?;
        Ok(Some(size))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_to_enabled_with_24_hours() {
        assert_eq!(
            CleanupConfig::parse(None, None),
            CleanupConfig {
                enabled: true,
                grace_hours: 24
            }
        );
    }

    #[test]
    fn config_reads_off_and_grace_hours() {
        let config = CleanupConfig::parse(Some(" OFF "), Some("48"));
        assert!(!config.enabled);
        assert_eq!(config.grace_hours, 48);
        assert!(CleanupConfig::parse(Some("on"), None).enabled);
    }

    #[test]
    fn config_falls_back_on_invalid_grace_hours() {
        for raw in ["0", "-3", "abc", ""] {
            assert_eq!(CleanupConfig::parse(None, Some(raw)).grace_hours, 24);
        }
    }
}
