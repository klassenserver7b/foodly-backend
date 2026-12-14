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
use diesel_async::{AsyncConnection, RunQueryDsl};

use crate::{
    AppState,
    error::AppError,
    models::auth::{
        LoginPayload, RefreshPayload, RegisterPayload, TokenPairResponse, UserWithTokens,
    },
    schema::{invite_codes, refresh_tokens, user_categories, users},
    services::auth::{
        create_access_token, generate_refresh_token, hash_password, hash_token, jwt_expiry_minutes,
        jwt_secret, refresh_token_expiry_days, verify_password,
    },
    services::invites::{RegistrationMode, normalize_code},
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

    if payload.name.trim().is_empty() {
        return Err(AppError::Unprocessable("name cannot be empty".into()));
    }
    if payload.email.trim().is_empty() {
        return Err(AppError::Unprocessable("email cannot be empty".into()));
    }
    if payload.password.len() < 8 {
        return Err(AppError::Unprocessable(
            "password must be at least 8 characters".into(),
        ));
    }

    let hashed = hash_password(&payload.password)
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
            let refresh = generate_refresh_token();

            let refresh_hash = hash_token(&refresh);
            let expires_at =
                chrono::Utc::now() + chrono::Duration::days(refresh_token_expiry_days());
            diesel::insert_into(refresh_tokens::table)
                .values((
                    refresh_tokens::user_id.eq(inserted.0),
                    refresh_tokens::token_hash.eq(&refresh_hash),
                    refresh_tokens::expires_at.eq(expires_at.naive_utc()),
                    refresh_tokens::created_at.eq(chrono::Utc::now().naive_utc()),
                ))
                .execute(conn)
                .await?;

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
        let _ = verify_password(&payload.password, DUMMY_HASH);
        return Err(AppError::Unauthorized("invalid credentials".into()));
    };

    if !verify_password(&payload.password, &password_hash).unwrap_or(false) {
        return Err(AppError::Unauthorized("invalid credentials".into()));
    }

    let secret = jwt_secret();
    let access = create_access_token(id, secret, jwt_expiry_minutes())?;
    let refresh = generate_refresh_token();

    // Store refresh token hash
    let refresh_hash = hash_token(&refresh);
    let expires_at = chrono::Utc::now() + chrono::Duration::days(refresh_token_expiry_days());
    diesel::insert_into(refresh_tokens::table)
        .values((
            refresh_tokens::user_id.eq(id),
            refresh_tokens::token_hash.eq(&refresh_hash),
            refresh_tokens::expires_at.eq(expires_at.naive_utc()),
            refresh_tokens::created_at.eq(chrono::Utc::now().naive_utc()),
        ))
        .execute(&mut conn)
        .await?;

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

async fn refresh(
    State(state): State<AppState>,
    Json(payload): Json<RefreshPayload>,
) -> Result<Json<TokenPairResponse>, AppError> {
    let mut conn = state.pool.get().await?;

    let token_hash = hash_token(&payload.refresh_token);
    let now = chrono::Utc::now();

    // Rotation must be all-or-nothing: DELETE ... RETURNING consumes the old
    // token, and a failed replacement INSERT would otherwise force the client
    // to log in again on a transient error.
    let (access, new_refresh) = conn
        .transaction::<_, AppError, _>(async move |conn| {
            // Atomic rotation: DELETE ... RETURNING in a single statement.
            // A concurrent refresh with the same token sees zero rows and 401s.
            let stored: Option<(i64, chrono::NaiveDateTime)> =
                diesel::delete(refresh_tokens::table)
                    .filter(refresh_tokens::token_hash.eq(&token_hash))
                    .returning((refresh_tokens::user_id, refresh_tokens::expires_at))
                    .get_result(conn)
                    .await
                    .optional()?;

            let Some((user_id, expires_at)) = stored else {
                return Err(AppError::Unauthorized("invalid refresh token".into()));
            };

            if expires_at < now.naive_utc() {
                return Err(AppError::Unauthorized("invalid refresh token".into()));
            }

            let secret = jwt_secret();
            let access = create_access_token(user_id, secret, jwt_expiry_minutes())?;
            let new_refresh = generate_refresh_token();

            let new_hash = hash_token(&new_refresh);
            let new_expires =
                chrono::Utc::now() + chrono::Duration::days(refresh_token_expiry_days());
            diesel::insert_into(refresh_tokens::table)
                .values((
                    refresh_tokens::user_id.eq(user_id),
                    refresh_tokens::token_hash.eq(&new_hash),
                    refresh_tokens::expires_at.eq(new_expires.naive_utc()),
                    refresh_tokens::created_at.eq(chrono::Utc::now().naive_utc()),
                ))
                .execute(conn)
                .await?;

            Ok((access, new_refresh))
        })
        .await?;

    Ok(Json(TokenPairResponse {
        access_token: access,
        refresh_token: new_refresh,
    }))
}

// ─── Logout ────────────────────────────────────────────────────────────

async fn logout(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(payload): Json<RefreshPayload>,
) -> Result<StatusCode, AppError> {
    let mut conn = state.pool.get().await?;

    let token_hash = hash_token(&payload.refresh_token);
    // Logout deletes the refresh token by hash AND user_id scope
    diesel::delete(refresh_tokens::table)
        .filter(refresh_tokens::token_hash.eq(&token_hash))
        .filter(refresh_tokens::user_id.eq(user_id))
        .execute(&mut conn)
        .await?;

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
