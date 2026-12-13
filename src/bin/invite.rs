//! Manages invite codes for `REGISTRATION_MODE=invite`.
//!
//! ```text
//! invite create [--count N] [--note TEXT]   print N new codes (default 1)
//! invite list                               all codes with their status
//! ```
//!
//! In the production stack: `docker compose exec backend invite create`.

use foodly_backend::db;
use foodly_backend::services::invites::{create_codes, list_codes};

const USAGE: &str = "usage: invite create [--count N] [--note TEXT] | invite list";

enum Command {
    Create { count: usize, note: Option<String> },
    List,
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("list") if args.len() == 1 => Ok(Command::List),
        Some("create") => {
            let mut count = 1;
            let mut note = None;
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                let value = rest.next().ok_or_else(|| format!("{flag} needs a value"))?;
                match flag.as_str() {
                    "--count" => {
                        count = value
                            .parse::<usize>()
                            .ok()
                            .filter(|n| (1..=1000).contains(n))
                            .ok_or_else(|| format!("--count must be 1..=1000, got {value:?}"))?;
                    }
                    "--note" => note = Some(value.clone()),
                    other => return Err(format!("unknown option {other:?}")),
                }
            }
            Ok(Command::Create { count, note })
        }
        _ => Err(USAGE.to_string()),
    }
}

fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse_args(&args) {
        Ok(command) => command,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };

    tokio::runtime::Runtime::new()?.block_on(async {
        let pool = db::init_pool().await?;
        let mut conn = pool.get().await?;
        match command {
            Command::Create { count, note } => {
                for code in create_codes(&mut conn, count, note.as_deref()).await? {
                    println!("{code}");
                }
            }
            Command::List => {
                for invite in list_codes(&mut conn).await? {
                    let status = match (&invite.used_at, &invite.used_by) {
                        (None, _) => "unused".to_string(),
                        (Some(at), Some((name, email))) => {
                            format!("used {} by {name} <{email}>", at.format("%Y-%m-%d %H:%M"))
                        }
                        (Some(at), None) => {
                            format!("used {} (user deleted)", at.format("%Y-%m-%d %H:%M"))
                        }
                    };
                    let note = invite.note.as_deref().unwrap_or("");
                    println!("{}  {status}  {note}", invite.code);
                }
            }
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
    fn parses_create_with_options() {
        let Ok(Command::Create { count, note }) =
            parse_args(&args(&["create", "--count", "3", "--note", "Familie"]))
        else {
            panic!("expected create");
        };
        assert_eq!(count, 3);
        assert_eq!(note.as_deref(), Some("Familie"));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_args(&args(&[])).is_err());
        assert!(parse_args(&args(&["create", "--count", "0"])).is_err());
        assert!(parse_args(&args(&["create", "--count"])).is_err());
        assert!(parse_args(&args(&["create", "--bogus", "1"])).is_err());
        assert!(matches!(parse_args(&args(&["list"])), Ok(Command::List)));
    }
}
