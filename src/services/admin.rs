//! Who is an admin (Foodly-FE #602): every user whose **current** email is in
//! `ADMIN_EMAILS` (comma-separated, case-insensitive, empty = nobody). Read
//! once at startup and checked per request against the stored email, so
//! removing an address takes effect with the next restart and an email
//! change takes effect at once.
use std::sync::Arc;

/// Parses a comma-separated list into lowercase, trimmed, non-empty entries.
#[must_use]
pub fn parse_admin_emails(raw: &str) -> Arc<[String]> {
    raw.split(',')
        .map(|e| e.trim().to_lowercase())
        .filter(|e| !e.is_empty())
        .collect()
}

/// `ADMIN_EMAILS` from the environment (unset = nobody).
#[must_use]
pub fn admin_emails_from_env() -> Arc<[String]> {
    parse_admin_emails(&std::env::var("ADMIN_EMAILS").unwrap_or_default())
}

/// Whether `email` is in `admins` (case-insensitive).
#[must_use]
pub fn is_admin_email(admins: &[String], email: &str) -> bool {
    let email = email.trim().to_lowercase();
    admins.contains(&email)
}

/// 403 `EMAIL_RESERVED` when `email` is an admin address: an address in
/// `ADMIN_EMAILS` grants admin rights to whoever holds it and is not
/// verified, so nobody may claim it themselves (register, own email change).
/// Only an admin can give it to an account.
///
/// # Errors
///
/// `EMAIL_RESERVED` for an admin address.
pub fn check_not_reserved(admins: &[String], email: &str) -> Result<(), crate::error::AppError> {
    if is_admin_email(admins, email) {
        return Err(crate::error::AppError::ForbiddenWithCode(
            "EMAIL_RESERVED",
            "this email is reserved for an admin; an admin can assign it".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_matches_case_insensitively() {
        let admins = parse_admin_emails(" Kolja@Example.com,,daniel@example.com ,");
        assert_eq!(admins.len(), 2);
        assert!(is_admin_email(&admins, "kolja@example.COM"));
        assert!(!is_admin_email(&admins, "other@example.com"));
        assert!(parse_admin_emails("").is_empty());
        assert!(!is_admin_email(&parse_admin_emails(""), ""));
    }
}
