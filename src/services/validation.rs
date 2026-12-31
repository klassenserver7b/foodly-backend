//! Shared input limits and validators for user-supplied text.
//!
//! Violations map to `422 Unprocessable` with a message naming the field.

use crate::error::AppError;

pub const MAX_USER_NAME_CHARS: usize = 60;
/// RFC 5321 path limit.
pub const MAX_EMAIL_CHARS: usize = 254;
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_TEXT_CHARS: usize = 10_000;
pub const MAX_RECIPE_STEPS: usize = 100;
pub const MAX_RECIPE_INGREDIENTS: usize = 200;
/// Counts not named in the issue, but each item costs work on insert
/// (sections one statement each), so they are bounded too.
pub const MAX_RECIPE_SECTIONS: usize = 100;
pub const MAX_RECIPE_NOTES: usize = 100;
pub const MAX_RECIPE_TAGS: usize = 100;
/// Limit for tags created by a recipe save; existing longer tags stay usable.
pub const MAX_TAG_CHARS: usize = 40;

/// Icon refs a recipe save may create (Foodly-FE #763): `^(lucide|tabler|fluent):[a-z0-9-]{1,64}$`.
#[must_use]
pub fn is_creatable_icon_ref(icon: &str) -> bool {
    let Some((set, name)) = icon.split_once(':') else {
        return false;
    };
    matches!(set, "lucide" | "tabler" | "fluent")
        && (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The former operator icons were named by the SHA-256 hex digest of their file.
#[must_use]
pub fn is_svg_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `Name` for an entry `Name~svg:<64 hex>`: the operator icons of earlier versions are gone
/// (Foodly-FE #969), but older apps and offline queues may still send such ids.
#[must_use]
pub fn without_svg_icon(tag: &str) -> Option<&str> {
    let (name, icon) = tag.split_once('~')?;
    is_svg_hash(icon.strip_prefix("svg:")?).then_some(name)
}

/// Rejects `value` if it is longer than `max` characters (not bytes).
pub fn check_max_chars(field: &str, value: &str, max: usize) -> Result<(), AppError> {
    if value.chars().count() > max {
        return Err(AppError::Unprocessable(format!(
            "{field} must be at most {max} characters"
        )));
    }
    Ok(())
}

/// Like [`check_max_chars`] for an optional value.
pub fn check_opt_max_chars(field: &str, value: Option<&str>, max: usize) -> Result<(), AppError> {
    value.map_or(Ok(()), |v| check_max_chars(field, v, max))
}

/// Rejects a value for a NUMERIC(6,2) column with `> 0` check (recipe `sizeNumber`, plan
/// `servings`) unless what will be stored lies between 0.01 and 9999.99. The column rounds
/// half away from zero, so below 0.005 it would become 0 and from 9999.995 on it overflows.
/// Postgres reads a float8 with 15 significant digits, so this compares that reading
/// (9999.994999999996 becomes 9999.995 there). JSON has no NaN/inf; the check is a guard.
pub fn check_two_decimals(field: &str, value: f64) -> Result<(), AppError> {
    let as_postgres_reads_it: f64 = format!("{value:.14e}").parse().unwrap_or(f64::NAN);
    if !(value.is_finite() && (0.005..9999.995).contains(&as_postgres_reads_it)) {
        return Err(AppError::Unprocessable(format!(
            "{field} must be greater than 0 and at most 9999.99 (two decimals)"
        )));
    }
    Ok(())
}

/// Canonical spelling of a user-entered tag: whitespace trimmed and collapsed
/// to single spaces, one leading `#` removed (`" #Meal   Prep "` → `"Meal Prep"`).
/// May return an empty string; case is kept, identity is case-insensitive.
#[must_use]
pub fn normalize_tag(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_hash = trimmed.strip_prefix('#').unwrap_or(trimmed);
    without_hash
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The spelling a new tag gets (Foodly-FE #714, „Satzanfang groß, Rest klein“): [`normalize_tag`],
/// everything lowercase, then the first letter that starts a word part (not right after a letter
/// or digit) uppercase: `LOW CARB` → `Low carb`, `BBQ` → `Bbq`, `5 minuten` → `5 Minuten`,
/// `(vegan)` → `(Vegan)`, `5min` stays. A letter whose capital has several characters (`ß` →
/// `SS`) stays lowercase and no later letter is raised instead (`ßa b` stays), so the result is
/// stable when canonicalized again.
///
/// No exception for abbreviations (owner decision on #714): those come only from tags an
/// operator named before #764, which keep their name and never pass through here.
#[must_use]
pub fn canonical_tag_name(raw: &str) -> String {
    let lowered = normalize_tag(raw).to_lowercase();
    let mut previous = None::<char>;
    let first = lowered.char_indices().find(|&(_, c)| {
        let starts = c.is_alphabetic() && !previous.is_some_and(char::is_alphanumeric);
        previous = Some(c);
        starts
    });
    match first {
        Some((i, c)) if c.to_uppercase().count() == 1 => {
            let rest = &lowered[i + c.len_utf8()..];
            format!("{}{}{rest}", &lowered[..i], c.to_uppercase())
        }
        _ => lowered,
    }
}

/// Minimum length of a password in bytes (register and password change).
pub const MIN_PASSWORD_LEN: usize = 8;

/// A new password: at least [`MIN_PASSWORD_LEN`] bytes.
pub fn validate_password(password: &str) -> Result<(), AppError> {
    if password.len() < MIN_PASSWORD_LEN {
        return Err(AppError::Unprocessable(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    Ok(())
}

/// A user's display name: non-blank and at most [`MAX_USER_NAME_CHARS`].
pub fn validate_user_name(name: &str) -> Result<(), AppError> {
    if name.trim().is_empty() {
        return Err(AppError::Unprocessable("name cannot be empty".into()));
    }
    check_max_chars("name", name.trim(), MAX_USER_NAME_CHARS)
}

/// An email address (already trimmed by the caller or not; it is trimmed
/// here): at most [`MAX_EMAIL_CHARS`] and of the shape `local@domain.tld`.
///
/// Deliberately a plausibility check, not full RFC 5322: no quoted local
/// parts, no IP-literal domains, no whitespace or control characters.
pub fn validate_email(email: &str) -> Result<(), AppError> {
    let email = email.trim();
    if email.is_empty() {
        return Err(AppError::Unprocessable("email cannot be empty".into()));
    }
    check_max_chars("email", email, MAX_EMAIL_CHARS)?;
    if !is_plausible_email(email) {
        return Err(AppError::Unprocessable(
            "email is not a valid address".into(),
        ));
    }
    Ok(())
}

fn is_plausible_email(email: &str) -> bool {
    if email.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    if local.is_empty() || local.len() > 64 || domain.contains('@') {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    labels.len() >= 2
        && labels
            .iter()
            .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_tags() {
        assert_eq!(normalize_tag("Meal Prep"), "Meal Prep");
        assert_eq!(normalize_tag(" meal  prep "), "meal prep");
        assert_eq!(normalize_tag("#Meal Prep"), "Meal Prep");
        assert_eq!(normalize_tag(" # Meal\tPrep"), "Meal Prep");
        assert_eq!(normalize_tag("##vegan"), "#vegan");
        assert_eq!(normalize_tag("C#"), "C#");
        assert_eq!(normalize_tag("   "), "");
        assert_eq!(normalize_tag("#"), "");
    }

    #[test]
    fn canonical_tag_names() {
        for (raw, canonical) in [
            ("vegan", "Vegan"),
            ("VEGAN", "Vegan"),
            (" Vegan ", "Vegan"),
            ("low carb", "Low carb"),
            ("Low Carb", "Low carb"),
            ("LOW CARB", "Low carb"),
            ("bbq", "Bbq"),
            ("BBQ", "Bbq"),
            ("BBQ sauce", "Bbq sauce"),
            ("grill XXL", "Grill xxl"),
            ("REIS", "Reis"),
            ("schnell & einfach", "Schnell & einfach"),
            ("ÄPFEL", "Äpfel"),
            ("äpfel", "Äpfel"),
            ("SÜSS", "Süss"),
            ("süß", "Süß"),
            ("LOW-CARB", "Low-carb"),
            ("5MIN", "5min"),
            ("5 minuten", "5 Minuten"),
            ("(vegan)", "(Vegan)"),
            ("x BBQ", "X bbq"),
            ("ßa", "ßa"),
            ("ßa b", "ßa b"),
            ("#meal  PREP", "Meal prep"),
            ("A", "A"),
        ] {
            assert_eq!(canonical_tag_name(raw), canonical, "{raw:?}");
            assert_eq!(
                canonical_tag_name(canonical),
                canonical,
                "idempotent for {canonical:?}"
            );
        }
        assert_eq!(canonical_tag_name("   "), "");
        assert_eq!(canonical_tag_name("#"), "");
    }

    #[test]
    fn accepts_ordinary_addresses() {
        for ok in [
            "kolja@example.com",
            "a.b+tag@sub.example.co",
            "  x@y.de  ",
            "ümlaut@bücher.de",
        ] {
            assert!(validate_email(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn rejects_malformed_addresses() {
        for bad in [
            "",
            "plain",
            "@example.com",
            "a@",
            "a@localhost",
            "a@b@c.de",
            "a b@c.de",
            "a@.de",
            "a@c..de",
            "a@-c.de",
        ] {
            assert!(validate_email(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_overlong_email() {
        let email = format!("a@{}.de", "b".repeat(MAX_EMAIL_CHARS));
        assert!(validate_email(&email).is_err());
    }

    #[test]
    fn name_limit_counts_characters() {
        assert!(validate_user_name(&"ä".repeat(MAX_USER_NAME_CHARS)).is_ok());
        assert!(validate_user_name(&"ä".repeat(MAX_USER_NAME_CHARS + 1)).is_err());
        assert!(validate_user_name("   ").is_err());
    }
}
