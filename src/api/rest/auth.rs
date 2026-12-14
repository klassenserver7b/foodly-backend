//! Authentication endpoints: register, login, refresh, logout, sessions.
//!
//! Public endpoints (`register`, `login`, `refresh`) are NOT wrapped by
//! the auth middleware. Protected endpoints (`logout`, `sessions`) are.

use axum::{
    Extension, Json, Router,
    extract::State,
    http::StatusCode,
    routing::{delete, post},
};
use diesel::prelude::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

use crate::{
    AppState,
    error::AppError,
    models::auth::{
        LoginPayload, RefreshPayload, RegisterPayload, TokenPairResponse, UserWithTokens,
    },
    schema::{invite_codes, refresh_tokens, user_categories, users},
    services::auth::{
        REFRESH_FAMILY_MAX_DAYS, REFRESH_REUSE_GRACE_SECS, create_access_token, generate_family_id,
        generate_refresh_token, hash_password_async, hash_token, jwt_expiry_minutes, jwt_secret,
        refresh_token_expiry_days, verify_password_async,
    },
    services::invites::{RegistrationMode, normalize_code},
    services::validation::{validate_email, validate_user_name},
};

pub fn public_router() -> Router<AppState> {
    Router::new()
        .route("/register", post(register))
        .route("/login", post(login))
        .route("/refresh", post(refresh))
}

pub fn protected_router() -> Router<AppState> {
    Router::new()
        .route("/logout", post(logout))
        .route("/sessions", delete(sessions))
}

/// A valid argon2id hash of a throwaway password, used to equalize the
/// timing of the user-not-found path in `login` so response-time
/// differences do not leak whether an email exists.
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$nhLgEhJ6GGcRqjzCh2Cibw$qMEyg1seXV3uM6myzINmp1SF2iRCSlChggiIXbdCLp4";

// ─── Register ──────────────────────────────────────────────────────────

const DEFAULT_CATEGORY_NAME: &str = "Favoriten";
const DEFAULT_CATEGORY_COLOR: &str = "#e11d48";

async fn register(
    State(state): State<AppState>,
    Json(payload): Json<RegisterPayload>,
) -> Result<(StatusCode, Json<UserWithTokens>), AppError> {
    // The code is checked before anything else, so a caller without a valid
    // code learns nothing about the other fields or (via 409) existing emails,
    // and cannot make us spend an argon2 hash.
    let invite_code = match state.registration_mode {
        RegistrationMode::Closed => {
            return Err(AppError::ForbiddenWithCode(
                "REGISTRATION_CLOSED",
                "registration is closed".into(),
            ));
        }
        RegistrationMode::Open => None,
        RegistrationMode::Invite => {
            let code = payload
                .invite_code
                .as_deref()
                .map(normalize_code)
                .filter(|c| !c.is_empty())
                .ok_or_else(invite_invalid)?;
            // Cheap pre-check without a lock; the claim in the transaction below
            // is what actually decides.
            let mut conn = state.pool.get().await?;
            let usable: bool = diesel::select(diesel::dsl::exists(
                invite_codes::table
                    .filter(invite_codes::code.eq(&code))
                    .filter(invite_codes::used_at.is_null()),
            ))
            .get_result(&mut conn)
            .await?;
            if !usable {
                return Err(invite_invalid());
            }
            Some(code)
        }
    };

    validate_user_name(&payload.name)?;
    validate_email(&payload.email)?;
    if payload.password.len() < 8 {
        return Err(AppError::Unprocessable(
            "password must be at least 8 characters".into(),
        ));
    }

    let hashed = hash_password_async(payload.password.clone())
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("hash: {e}")))?;

    let name = payload.name.trim().to_string();
    let email = payload.email.trim().to_string();

    let mut conn = state.pool.get().await?;

    // No pre-check: the CITEXT UNIQUE index on email enforces this.
    // A case-variant duplicate (e.g. USER@ vs user@) hits the same
    // unique index, so both paths return the same 409 "Duplicate value"
    // from the UniqueViolation mapping in error.rs.
    //
    // The user row and its initial refresh token are committed together:
    // a failed token insert must not leave behind an account the client
    // was told about but can no longer authenticate with.
    let (inserted, access, refresh) = conn
        .transaction::<_, AppError, _>(async move |conn| {
            // Claimed with one conditional UPDATE: a concurrent registration
            // with the same code blocks on the row lock, re-checks
            // `used_at IS NULL` after this transaction commits, updates 0 rows
            // and gets 403, so exactly one wins. Claiming before the user
            // insert keeps a 409 (email taken) from leaking to invalid codes;
            // a rollback (e.g. that 409) releases the code again.
            if let Some(code) = &invite_code {
                let claimed = diesel::update(
                    invite_codes::table
                        .filter(invite_codes::code.eq(code))
                        .filter(invite_codes::used_at.is_null()),
                )
                .set(invite_codes::used_at.eq(chrono::Utc::now()))
                .execute(conn)
                .await?;
                if claimed != 1 {
                    return Err(invite_invalid());
                }
            }

            let inserted: (i64, String, String, Option<String>) = diesel::insert_into(users::table)
                .values((
                    users::name.eq(name),
                    users::email.eq(email),
                    users::password_hash.eq(hashed),
                    users::profile_picture.eq(Option::<String>::None),
                ))
                .returning((users::id, users::name, users::email, users::profile_picture))
                .get_result(conn)
                .await?;

            // Every account starts with one ordinary, empty category (see
            // migration 008 for users created before this existed).
            diesel::insert_into(user_categories::table)
                .values((
                    user_categories::user_id.eq(inserted.0),
                    user_categories::name.eq(DEFAULT_CATEGORY_NAME),
                    user_categories::sort_order.eq(0),
                    user_categories::color.eq(DEFAULT_CATEGORY_COLOR),
                ))
                .execute(conn)
                .await?;

            if let Some(code) = &invite_code {
                diesel::update(invite_codes::table.filter(invite_codes::code.eq(code)))
                    .set(invite_codes::used_by.eq(inserted.0))
                    .execute(conn)
                    .await?;
            }

            let secret = jwt_secret();
            let access = create_access_token(inserted.0, secret, jwt_expiry_minutes())?;
            let refresh = issue_refresh_token(conn, inserted.0, None).await?;

            Ok((inserted, access, refresh))
        })
        .await?;

    let user = crate::models::user::User {
        id: inserted.0,
        name: inserted.1,
        email: inserted.2,
        profile_picture: inserted.3,
    };

    Ok((
        StatusCode::CREATED,
        Json(UserWithTokens {
            user,
            access_token: access,
            refresh_token: refresh,
        }),
    ))
}

fn invite_invalid() -> AppError {
    AppError::ForbiddenWithCode(
        "INVITE_INVALID",
        "invite code is missing, unknown or already used".into(),
    )
}

// ─── Login ─────────────────────────────────────────────────────────────

async fn login(
    State(state): State<AppState>,
    Json(payload): Json<LoginPayload>,
) -> Result<Json<UserWithTokens>, AppError> {
    let mut conn = state.pool.get().await?;

    let user: Option<(i64, String, String, Option<String>, String)> = users::table
        .filter(users::columns::email.eq(payload.email.trim()))
        .select((
            users::id,
            users::name,
            users::email,
            users::profile_picture,
            users::password_hash,
        ))
        .first::<(i64, String, String, Option<String>, String)>(&mut conn)
        .await
        .optional()?;

    let Some((id, name, email, profile_picture, password_hash)) = user else {
        // User not found — verify against dummy hash for timing equalization
        let _ = verify_password_async(payload.password, DUMMY_HASH.to_string()).await;
        return Err(AppError::Unauthorized("invalid credentials".into()));
    };

    if !verify_password_async(payload.password, password_hash)
        .await
        .unwrap_or(false)
    {
        return Err(AppError::Unauthorized("invalid credentials".into()));
    }

    let secret = jwt_secret();
    let access = create_access_token(id, secret, jwt_expiry_minutes())?;

    // Housekeeping: used tokens are kept until their family expires (see
    // `refresh`); a login is a cheap moment to drop this user's dead families.
    diesel::delete(refresh_tokens::table)
        .filter(refresh_tokens::user_id.eq(id))
        .filter(refresh_tokens::family_expires_at.lt(chrono::Utc::now()))
        .execute(&mut conn)
        .await?;
    let refresh = issue_refresh_token(&mut conn, id, None).await?;

    let user_model = crate::models::user::User {
        id,
        name,
        email,
        profile_picture,
    };

    Ok(Json(UserWithTokens {
        user: user_model,
        access_token: access,
        refresh_token: refresh,
    }))
}

// ─── Refresh ───────────────────────────────────────────────────────────

/// Stores a new refresh token and returns it (raw; only its hash is stored).
///
/// `family = None` starts a new family (login/register) that ends after
/// [`REFRESH_FAMILY_MAX_DAYS`]; `Some((id, family_expires_at))` continues one
/// (rotation). A token never outlives its family.
async fn issue_refresh_token(
    conn: &mut AsyncPgConnection,
    user_id: i64,
    family: Option<(String, chrono::DateTime<chrono::Utc>)>,
) -> Result<String, AppError> {
    let now = chrono::Utc::now();
    let (family_id, family_expires_at) = family.unwrap_or_else(|| {
        (
            generate_family_id(),
            now + chrono::Duration::days(REFRESH_FAMILY_MAX_DAYS),
        )
    });
    let expires_at =
        (now + chrono::Duration::days(refresh_token_expiry_days())).min(family_expires_at);

    let token = generate_refresh_token();
    diesel::insert_into(refresh_tokens::table)
        .values((
            refresh_tokens::user_id.eq(user_id),
            refresh_tokens::token_hash.eq(hash_token(&token)),
            refresh_tokens::expires_at.eq(expires_at),
            refresh_tokens::created_at.eq(now),
            refresh_tokens::family_id.eq(family_id),
            refresh_tokens::family_expires_at.eq(family_expires_at),
        ))
        .execute(conn)
        .await?;
    Ok(token)
}

/// Outcome of the rotation transaction. Revoking a family must commit even
/// though the caller gets a 401, so it is not expressed as an `Err` (which
/// would roll the revocation back).
enum Rotation {
    Rotated(String, String),
    Rejected,
}

async fn refresh(
    State(state): State<AppState>,
    Json(payload): Json<RefreshPayload>,
) -> Result<Json<TokenPairResponse>, AppError> {
    let mut conn = state.pool.get().await?;

    let token_hash = hash_token(&payload.refresh_token);

    // Rotation is all-or-nothing: the old token is marked used and its
    // successor inserted in one transaction, so a transient error does not
    // force a new login.
    let rotation = conn
        .transaction::<_, AppError, _>(async move |conn| {
            // Every refresh of a family is serialized on the family, not only
            // on the presented token's row: otherwise a revoking replay (which
            // locks an old row) could run concurrently with a rotation of the
            // newest token and miss the successor that rotation inserts.
            let family: Option<String> = refresh_tokens::table
                .filter(refresh_tokens::token_hash.eq(&token_hash))
                .select(refresh_tokens::family_id)
                .first(conn)
                .await
                .optional()?;
            let Some(family) = family else {
                return Ok(Rotation::Rejected);
            };
            diesel::sql_query("SELECT pg_advisory_xact_lock(hashtext($1))")
                .bind::<diesel::sql_types::Text, _>(&family)
                .execute(conn)
                .await?;

            let now = chrono::Utc::now();
            // Re-read under the lock (FOR UPDATE as a second guard): a
            // concurrent refresh with the same token has committed by now, so
            // this one sees the token as used, and exactly one of them rotates.
            type Row = (
                i64,
                String,
                chrono::DateTime<chrono::Utc>,
                chrono::DateTime<chrono::Utc>,
                Option<chrono::DateTime<chrono::Utc>>,
            );
            let stored: Option<Row> = refresh_tokens::table
                .filter(refresh_tokens::token_hash.eq(&token_hash))
                .select((
                    refresh_tokens::user_id,
                    refresh_tokens::family_id,
                    refresh_tokens::expires_at,
                    refresh_tokens::family_expires_at,
                    refresh_tokens::used_at,
                ))
                .for_update()
                .first(conn)
                .await
                .optional()?;

            let Some((user_id, family_id, expires_at, family_expires_at, used_at)) = stored else {
                return Ok(Rotation::Rejected);
            };

            if let Some(used_at) = used_at {
                // Replay of a rotated token. Outside the grace window someone
                // other than the current holder has it: end the whole session,
                // including the newest token of the family.
                if now - used_at > chrono::Duration::seconds(REFRESH_REUSE_GRACE_SECS) {
                    diesel::delete(
                        refresh_tokens::table.filter(refresh_tokens::family_id.eq(&family_id)),
                    )
                    .execute(conn)
                    .await?;
                }
                return Ok(Rotation::Rejected);
            }

            if expires_at < now || family_expires_at < now {
                return Ok(Rotation::Rejected);
            }

            diesel::update(
                refresh_tokens::table.filter(refresh_tokens::token_hash.eq(&token_hash)),
            )
            .set(refresh_tokens::used_at.eq(now))
            .execute(conn)
            .await?;

            let access = create_access_token(user_id, jwt_secret(), jwt_expiry_minutes())?;
            let new_refresh =
                issue_refresh_token(conn, user_id, Some((family_id, family_expires_at))).await?;
            Ok(Rotation::Rotated(access, new_refresh))
        })
        .await?;

    match rotation {
        Rotation::Rotated(access_token, refresh_token) => Ok(Json(TokenPairResponse {
            access_token,
            refresh_token,
        })),
        Rotation::Rejected => Err(AppError::Unauthorized("invalid refresh token".into())),
    }
}

// ─── Logout ────────────────────────────────────────────────────────────

async fn logout(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(payload): Json<RefreshPayload>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;

    let token_hash = hash_token(&payload.refresh_token);
    // Logout ends the whole family (this session), scoped to the caller, so
    // its used tokens do not linger until the family expires.
    let family: Option<String> = refresh_tokens::table
        .filter(refresh_tokens::token_hash.eq(&token_hash))
        .filter(refresh_tokens::user_id.eq(user_id))
        .select(refresh_tokens::family_id)
        .first(&mut conn)
        .await
        .optional()?;
    if let Some(family) = family {
        diesel::delete(refresh_tokens::table)
            .filter(refresh_tokens::user_id.eq(user_id))
            .filter(refresh_tokens::family_id.eq(family))
            .execute(&mut conn)
            .await?;
    }

    Ok(StatusCode::NO_CONTENT)
}

// ─── Sessions (logout all) ─────────────────────────────────────────────

async fn sessions(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;

    diesel::delete(refresh_tokens::table)
        .filter(refresh_tokens::user_id.eq(user_id))
        .execute(&mut conn)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}
