//! Invite-only registration: the `REGISTRATION_MODE` switch and the
//! single-use invite codes the owners hand out (`invite` binary).

use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use rand::rngs::SysRng;
use rand::{RngExt, TryRng, rng};

use crate::schema::{invite_codes, users};

/// Who may create an account via `POST /api/v1/auth/register`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationMode {
    /// Only with an unused invite code (default).
    Invite,
    /// Anyone; an invite code is ignored.
    Open,
    /// Nobody.
    Closed,
}

impl RegistrationMode {
    /// Parses `REGISTRATION_MODE` (default `invite`).
    ///
    /// # Panics
    ///
    /// On an unknown value, so a typo cannot silently open registration.
    #[must_use]
    pub fn from_env() -> Self {
        let raw = std::env::var("REGISTRATION_MODE").unwrap_or_else(|_| "invite".to_string());
        match raw.trim().to_ascii_lowercase().as_str() {
            "invite" => Self::Invite,
            "open" => Self::Open,
            "closed" => Self::Closed,
            other => panic!("invalid REGISTRATION_MODE {other:?}: expected invite|open|closed"),
        }
    }
}

/// `A-Z2-9` without the look-alikes `I`, `O` (vs. `1`, `0`). 32 symbols, so
/// `byte % 32` maps random bytes onto it without bias.
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 10;

/// Generates one random invite code of 10 characters from [`CODE_ALPHABET`].
#[must_use]
pub fn generate_code() -> String {
    let mut bytes = [0u8; CODE_LEN];
    if SysRng.try_fill_bytes(&mut bytes).is_err() {
        rng().fill(&mut bytes);
    }
    bytes
        .iter()
        .map(|b| char::from(CODE_ALPHABET[usize::from(*b) % CODE_ALPHABET.len()]))
        .collect()
}

/// Codes are shown to people and typed by hand; accept any case and
/// surrounding whitespace.
#[must_use]
pub fn normalize_code(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

/// Inserts `count` fresh codes with an optional note and returns them.
///
/// # Errors
///
/// On any database error.
pub async fn create_codes(
    conn: &mut AsyncPgConnection,
    count: usize,
    note: Option<&str>,
) -> anyhow::Result<Vec<String>> {
    let mut codes = Vec::with_capacity(count);
    while codes.len() < count {
        let code = generate_code();
        // A collision in 32^10 is practically impossible; skip it rather than fail.
        let inserted = diesel::insert_into(invite_codes::table)
            .values((invite_codes::code.eq(&code), invite_codes::note.eq(note)))
            .on_conflict_do_nothing()
            .execute(conn)
            .await?;
        if inserted == 1 {
            codes.push(code);
        }
    }
    Ok(codes)
}

/// One row of `invite list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteStatus {
    pub code: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub note: Option<String>,
    pub used_at: Option<chrono::DateTime<chrono::Utc>>,
    /// `(name, email)` of the user who redeemed it, if still present.
    pub used_by: Option<(String, String)>,
    /// Id of the user who redeemed it, if still present.
    pub used_by_id: Option<i64>,
}

/// All codes, oldest first, with the redeeming user.
///
/// # Errors
///
/// On any database error.
pub async fn list_codes(conn: &mut AsyncPgConnection) -> anyhow::Result<Vec<InviteStatus>> {
    type Row = (
        String,
        chrono::DateTime<chrono::Utc>,
        Option<String>,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<String>,
        Option<String>,
        Option<i64>,
    );
    let rows: Vec<Row> = invite_codes::table
        .left_join(users::table)
        .select((
            invite_codes::code,
            invite_codes::created_at,
            invite_codes::note,
            invite_codes::used_at,
            users::name.nullable(),
            users::email.nullable(),
            invite_codes::used_by,
        ))
        .order((invite_codes::created_at.asc(), invite_codes::code.asc()))
        .load(conn)
        .await?;

    Ok(rows
        .into_iter()
        .map(
            |(code, created_at, note, used_at, name, email, used_by_id)| InviteStatus {
                code,
                created_at,
                note,
                used_at,
                used_by: name.zip(email),
                used_by_id,
            },
        )
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_codes_use_only_the_unambiguous_alphabet() {
        for _ in 0..200 {
            let code = generate_code();
            assert_eq!(code.len(), CODE_LEN);
            assert!(code.bytes().all(|b| CODE_ALPHABET.contains(&b)), "{code}");
            assert!(!code.contains(['I', 'O', '0', '1']));
        }
    }

    #[test]
    fn normalize_trims_and_uppercases() {
        assert_eq!(normalize_code("  abc23xyz \n"), "ABC23XYZ");
    }
}
