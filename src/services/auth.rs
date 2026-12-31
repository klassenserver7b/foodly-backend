//! Authentication service module.
//!
//! Contains all business logic for user registration, login, token
//! refresh, logout, and session management using JWT access tokens
//! and opaque refresh tokens stored as SHA-256 hashes.

use std::sync::{Arc, OnceLock};

use argon2::{
    Argon2, PasswordHash,
    password_hash::{PasswordHasher, PasswordVerifier},
};
use chrono::{Duration, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use rand::rngs::SysRng;
use rand::{RngExt, TryRng, rng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// JWT claims for the access token.
#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub exp: usize,
    pub iat: usize,
}

/// Resolved JWT signing secret, loaded once and cached for the process
/// lifetime.
static JWT_SECRET: OnceLock<String> = OnceLock::new();

/// Returns the JWT signing secret, failing fast if it is unset or shorter
/// than 32 characters. HS256 with a weak secret allows token forgery, so
/// this refuses to run instead of silently degrading security.
pub fn jwt_secret() -> &'static str {
    JWT_SECRET.get_or_init(|| {
        let secret = std::env::var("JWT_SECRET").unwrap_or_default();
        assert!(
            secret.len() >= 32,
            "JWT_SECRET must be set to at least 32 characters \
             (generate one with `openssl rand -hex 32`)"
        );
        secret
    })
}

/// Server-wide password pepper, loaded once and cached for the process
/// lifetime. Unlike the salt (which is per-password and stored in the
/// hash), the pepper is a secret kept outside the database so an
/// attacker with only a DB dump cannot brute-force passwords.
static PASSWORD_PEPPER: OnceLock<String> = OnceLock::new();

/// Returns the server-wide password pepper from `PASSWORD_PEPPER`.
/// Panics if unset — the pepper is mandatory for password hashing.
pub fn password_pepper() -> &'static str {
    PASSWORD_PEPPER.get_or_init(|| {
        let pepper = std::env::var("PASSWORD_PEPPER").unwrap_or_default();
        assert!(
            !pepper.is_empty(),
            "PASSWORD_PEPPER must be set (generate one with `openssl rand -hex 32`)"
        );
        pepper
    })
}

/// Hash a password with argon2id and return the Phc string.
///
/// The password is peppered (the server-wide `PASSWORD_PEPPER` secret
/// is prepended), salted (a unique random salt per password, embedded
/// in the Phc string), then hashed with argon2id.
pub fn hash_password(password: &str) -> anyhow::Result<String> {
    let pepper = password_pepper();
    let peppered = format!("{pepper}{password}");

    let argon2 = Argon2::default();

    let hash = argon2
        .hash_password(peppered.as_bytes())
        .map_err(|e| anyhow::anyhow!("hash failed: {e}"))?
        .to_string();

    Ok(hash)
}

/// Verify a password against a stored argon2id hash.
/// Returns Ok(true) on match, Ok(false) on mismatch.
pub fn verify_password(password: &str, hash: &str) -> anyhow::Result<bool> {
    let pepper = password_pepper();
    let peppered = format!("{pepper}{password}");

    let parsed_hash = PasswordHash::new(hash).map_err(|e| anyhow::anyhow!("parse: {e}"))?;
    match Argon2::default().verify_password(peppered.as_bytes(), &parsed_hash) {
        Ok(()) => Ok(true),
        Err(_) => Ok(false),
    }
}

/// Caps concurrent argon2 runs at the number of CPU cores, so a burst of
/// logins queues instead of starving the blocking pool and the runtime.
static ARGON2_PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();

fn argon2_permits() -> Arc<tokio::sync::Semaphore> {
    ARGON2_PERMITS
        .get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
            Arc::new(tokio::sync::Semaphore::new(cores))
        })
        .clone()
}

/// [`hash_password`] on the blocking pool, limited by the argon2 semaphore.
/// Use this from async handlers: argon2 takes tens of milliseconds of CPU.
pub async fn hash_password_async(password: String) -> anyhow::Result<String> {
    let permit = argon2_permits().acquire_owned().await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        hash_password(&password)
    })
    .await?
}

/// [`verify_password`] on the blocking pool, limited by the argon2 semaphore.
pub async fn verify_password_async(password: String, hash: String) -> anyhow::Result<bool> {
    let permit = argon2_permits().acquire_owned().await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        verify_password(&password, &hash)
    })
    .await?
}

/// Generate a random refresh token (32 bytes, hex-encoded).
#[must_use]
pub fn generate_refresh_token() -> String {
    let mut bytes = [0u8; 32];
    if SysRng.try_fill_bytes(&mut bytes).is_err() {
        rng().fill(&mut bytes);
    }
    hex::encode(bytes)
}

/// Absolute lifetime of a refresh-token family (one login): after this a new
/// login is required, however often the token was rotated.
pub const REFRESH_FAMILY_MAX_DAYS: i64 = 90;

/// A used refresh token replayed within this window is answered with 401 but
/// does not revoke its family: two tabs refreshing at the same moment is not
/// theft.
pub const REFRESH_REUSE_GRACE_SECS: i64 = 10;

/// Random id of a refresh-token family (16 bytes, hex-encoded).
#[must_use]
pub fn generate_family_id() -> String {
    let mut bytes = [0u8; 16];
    if SysRng.try_fill_bytes(&mut bytes).is_err() {
        rng().fill(&mut bytes);
    }
    hex::encode(bytes)
}

/// Hash a refresh token with SHA-256 for storage.
#[must_use]
pub fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

/// Returns the configured access-token lifetime in minutes
/// (`JWT_EXPIRY_MINUTES` env var, default 15).
#[must_use]
pub fn jwt_expiry_minutes() -> i64 {
    std::env::var("JWT_EXPIRY_MINUTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15)
}

/// Returns the configured refresh-token lifetime in days
/// (`REFRESH_TOKEN_EXPIRY_DAYS` env var, default 30).
#[must_use]
pub fn refresh_token_expiry_days() -> i64 {
    std::env::var("REFRESH_TOKEN_EXPIRY_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30)
}

/// Create a signed HS256 access token for the given user.
pub fn create_access_token(
    user_id: i64,
    secret: &str,
    expiry_minutes: i64,
) -> anyhow::Result<String> {
    let now = Utc::now();

    let claims = Claims {
        sub: user_id.to_string(),
        exp: (now + Duration::minutes(expiry_minutes)).timestamp() as usize,
        iat: now.timestamp() as usize,
    };

    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| anyhow::anyhow!("sign: {e}"))
}

/// Verify a JWT access token and return the `user_id` from the `sub` claim.
///
/// # Errors
///
/// -
pub fn verify_access_token(token: &str, secret: &str) -> anyhow::Result<i64> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 60;

    let token_data = decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .map_err(|e| anyhow::anyhow!("decode: {e}"))?;

    token_data
        .claims
        .sub
        .parse::<i64>()
        .map_err(|e| anyhow::anyhow!("sub not numeric: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_secrets::*;

    #[test]
    fn test_hash_password_roundtrip() {
        // Set a test pepper so hash_password doesn't panic when
        // PASSWORD_PEPPER is unset in the test environment.
        unsafe {
            std::env::set_var("PASSWORD_PEPPER", TEST_PEPPER);
        }
        let hash = hash_password(TEST_PASSWORD).unwrap();
        assert!(hash.starts_with("$argon2"));
        assert!(verify_password(TEST_PASSWORD, &hash).unwrap());
        assert!(!verify_password("wrong", &hash).unwrap());
        unsafe {
            std::env::remove_var("PASSWORD_PEPPER");
        }
    }

    #[test]
    fn test_generate_refresh_token() {
        let token = generate_refresh_token();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_hash_token() {
        let hash = hash_token("abc");
        assert_eq!(hash.len(), 64);
    }

    #[test]
    fn test_jwt_roundtrip() {
        let secret = TEST_JWT_SECRET;
        let token = create_access_token(42, secret, 15).unwrap();
        let user_id = verify_access_token(&token, secret).unwrap();
        assert_eq!(user_id, 42);
    }

    #[test]
    fn test_jwt_wrong_secret_rejected() {
        let secret = TEST_JWT_SECRET;
        let wrong = WRONG_JWT_SECRET;
        let token = create_access_token(42, secret, 15).unwrap();
        assert!(verify_access_token(&token, wrong).is_err());
    }

    #[test]
    fn test_jwt_expired_rejected() {
        let secret = TEST_JWT_SECRET;
        let old = create_access_token(42, secret, -120).unwrap();
        assert!(verify_access_token(&old, secret).is_err());
    }
}
