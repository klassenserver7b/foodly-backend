//! Sets or clears the SVG icon of a tag. Icons are global, so they are only
//! maintained by the operator, never over the API.
//!
//! ```text
//! tag-icon set <tag-id> <file.svg | ->   store the SVG (`-` reads stdin)
//! tag-icon clear <tag-id>                remove the icon
//! ```
//!
//! In the production stack:
//! `docker compose exec -T backend tag-icon set Hauptgericht - < hauptgericht.svg`.

use std::io::Read;
use std::path::PathBuf;

use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use foodly_backend::db;
use foodly_backend::schema::tags;
use foodly_backend::services::storage;

const USAGE: &str = "usage: tag-icon set <tag-id> <file.svg | -> | tag-icon clear <tag-id>";

/// Same cap as image uploads; real icons are a few KiB.
const MAX_ICON_BYTES: usize = 8 * 1024 * 1024;

enum Command {
    Set { tag: String, source: String },
    Clear { tag: String },
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    match args {
        [cmd, tag, source] if cmd == "set" => Ok(Command::Set {
            tag: tag.clone(),
            source: source.clone(),
        }),
        [cmd, tag] if cmd == "clear" => Ok(Command::Clear { tag: tag.clone() }),
        _ => Err(USAGE.to_string()),
    }
}

/// A sanity check against passing the wrong file, not a sanitizer: the
/// operator's SVG is trusted, and responses carry a script-blocking CSP.
fn check_svg(bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        return Err(format!("icon must be 1..={MAX_ICON_BYTES} bytes"));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "icon is not UTF-8 text".to_string())?;
    if !text.contains("<svg") {
        return Err("icon is not an SVG (no <svg element)".to_string());
    }
    Ok(())
}

fn read_source(source: &str) -> std::io::Result<Vec<u8>> {
    if source == "-" {
        let mut bytes = Vec::new();
        std::io::stdin().read_to_end(&mut bytes)?;
        Ok(bytes)
    } else {
        std::fs::read(source)
    }
}

fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = parse_args(&args).unwrap_or_else(|msg| {
        eprintln!("{msg}");
        std::process::exit(2);
    });

    let icon = match &command {
        Command::Set { source, .. } => {
            let bytes =
                read_source(source).map_err(|e| anyhow::anyhow!("cannot read {source:?}: {e}"))?;
            if let Err(msg) = check_svg(&bytes) {
                eprintln!("{msg}");
                std::process::exit(2);
            }
            Some(bytes)
        }
        Command::Clear { .. } => None,
    };
    let tag = match command {
        Command::Set { tag, .. } | Command::Clear { tag } => tag,
    };
    let storage_dir = PathBuf::from(
        std::env::var("IMAGE_STORAGE_PATH").unwrap_or_else(|_| "./storage/images".to_string()),
    );

    tokio::runtime::Runtime::new()?.block_on(async {
        let pool = db::init_pool().await?;
        let mut conn = pool.get().await?;
        // Checked before writing the file so a typo leaves no orphaned bytes.
        let exists: bool = diesel::select(diesel::dsl::exists(tags::table.find(&tag)))
            .get_result(&mut conn)
            .await?;
        if !exists {
            anyhow::bail!("tag {tag:?} does not exist");
        }
        let hash = match &icon {
            Some(bytes) => Some(storage::save_image(&storage_dir, bytes).await?),
            None => None,
        };
        diesel::update(tags::table.find(&tag))
            .set(tags::svg.eq(&hash))
            .execute(&mut conn)
            .await?;
        match hash {
            Some(hash) => println!("{tag}: icon {hash}"),
            None => println!("{tag}: icon cleared"),
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn parses_commands() {
        assert!(matches!(
            parse_args(&args(&["set", "Vegan", "-"])),
            Ok(Command::Set { .. })
        ));
        assert!(matches!(
            parse_args(&args(&["clear", "Vegan"])),
            Ok(Command::Clear { .. })
        ));
        assert!(parse_args(&args(&[])).is_err());
        assert!(parse_args(&args(&["set", "Vegan"])).is_err());
        assert!(parse_args(&args(&["clear", "Vegan", "x"])).is_err());
    }

    #[test]
    fn checks_svg() {
        assert!(check_svg(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>").is_ok());
        assert!(check_svg(b"").is_err());
        assert!(check_svg(b"\x89PNG\r\n\x1a\n").is_err());
        assert!(check_svg(b"<html></html>").is_err());
    }
}
