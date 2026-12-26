//! Authentication endpoints: register, login, refresh, logout, sessions.
//!
//! Public endpoints (`register`, `login`, `refresh`) are NOT wrapped by
//! the auth middleware. Protected endpoints (`logout`, `sessions`,
//! `password`) are.

use axum::{
    Extension, Json, Router,
    extract::State,
    http::StatusCode,
    routing::{delete, post},
};
use diesel::prelude::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use tower_governor::{GovernorLayer, governor::GovernorConfigBuilder};

use crate::api::rest::meal_plan::Plan;
use crate::api::rest::meal_slots::create_default_slots;
use crate::{
    AppState, RateLimitMode, UserKeyExtractor,
    error::AppError,
    governor_error_response,
    models::auth::{
        ChangePasswordPayload, LoginPayload, RefreshPayload, RegisterPayload, TokenPairResponse,
        UserWithTokens,
    },
    schema::{invite_codes, refresh_tokens, user_categories, users},
    services::auth::{
        REFRESH_FAMILY_MAX_DAYS, REFRESH_REUSE_GRACE_SECS, create_access_token, generate_family_id,
        generate_refresh_token, hash_password_async, hash_token, jwt_expiry_minutes, jwt_secret,
        refresh_token_expiry_days, verify_password_async,
    },
    services::invites::{RegistrationMode, normalize_code},
    services::validation::{validate_email, validate_password, validate_user_name},
};

pub fn public_router() -> Router<AppState> {
    Router::new()
        .route("/register", post(register))
        .route("/login", post(login))
        .route("/refresh", post(refresh))
}

/// The authenticated auth routes; `mode` is the rate-limit mode for
/// `POST /password`. Must be wrapped by the auth middleware: the limit is
/// keyed by the user id that middleware stores.
pub fn protected_router_with_rate_limit(mode: RateLimitMode) -> Router<AppState> {
    let password = Router::new().route("/password", post(change_password));
    let password = if mode == RateLimitMode::Disabled {
        password
    } else {
        // The login budget, but per account instead of per IP: a stolen
        // access token must not become a password oracle from many IPs.
        let governor_conf = std::sync::Arc::new(
            GovernorConfigBuilder::default()
                .per_second(u64::from(crate::env_u32("RATE_LIMIT_PER_SECOND", 12)))
                .burst_size(crate::env_u32("RATE_LIMIT_BURST_SIZE", 5))
                .key_extractor(UserKeyExtractor)
                .finish()
                .expect("env_u32 only yields positive values"),
        );
        password
            .route_layer(GovernorLayer::new(governor_conf).error_handler(governor_error_response))
    };
    Router::new()
        .route("/logout", post(logout))
        .route("/sessions", delete(sessions))
        .merge(password)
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
    validate_password(&payload.password)?;
    crate::services::admin::check_not_reserved(&state.admin_emails, &payload.email)?;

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
            create_default_slots(conn, Plan::Personal(inserted.0)).await?;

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

    type LoginRow = (
        i64,
        String,
        String,
        Option<String>,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
    );
    let user: Option<LoginRow> = users::table
        .filter(users::columns::email.eq(payload.email.trim()))
        .select((
            users::id,
            users::name,
            users::email,
            users::profile_picture,
            users::password_hash,
            users::disabled_at,
        ))
        .first::<LoginRow>(&mut conn)
        .await
        .optional()?;

    let Some((id, name, email, profile_picture, password_hash, disabled_at)) = user else {
        // User not found — verify against dummy hash for timing equalization
        let _ = verify_password_async(payload.password, DUMMY_HASH.to_string()).await;
        return Err(AppError::Unauthorized("invalid credentials".into()));
    };

    if !verify_password_async(payload.password, password_hash.clone())
        .await
        .unwrap_or(false)
    {
        return Err(AppError::Unauthorized("invalid credentials".into()));
    }
    // Only after the password check, so the code does not reveal to anyone
    // without the password that the account exists and is disabled.
    if disabled_at.is_some() {
        return Err(AppError::account_disabled());
    }

    let secret = jwt_secret();
    let access = create_access_token(id, secret, jwt_expiry_minutes())?;

    let refresh = conn
        .transaction::<_, AppError, _>(async move |conn| {
            // The password was checked without a lock (argon2 is slow). An
            // admin reset or disable (or a password change) committed in the
            // meantime must win: re-check under a share lock, which waits for
            // those (they lock the row FOR NO KEY UPDATE) and keeps them from
            // running until this session's token exists, so their revocation
            // catches it.
            let (current_hash, disabled_at): (String, Option<chrono::DateTime<chrono::Utc>>) =
                users::table
                    .filter(users::id.eq(id))
                    .select((users::password_hash, users::disabled_at))
                    .for_share()
                    .first(conn)
                    .await?;
            if current_hash != password_hash {
                return Err(AppError::Unauthorized("invalid credentials".into()));
            }
            if disabled_at.is_some() {
                return Err(AppError::account_disabled());
            }
            // Housekeeping: used tokens are kept until their family expires
            // (see `refresh`); a login is a cheap moment to drop this user's
            // dead families.
            diesel::delete(refresh_tokens::table)
                .filter(refresh_tokens::user_id.eq(id))
                .filter(refresh_tokens::family_expires_at.lt(chrono::Utc::now()))
                .execute(conn)
                .await?;
            issue_refresh_token(conn, id, None).await
        })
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
            // A disabled account gets no new tokens. No row lock here (it
            // would deadlock with a password change, which holds the user row
            // and waits for this family's lock): a disable committing after
            // this read revokes all families and waits for this lock, so it
            // deletes the successor issued below.
            let disabled: bool = users::table
                .filter(users::id.eq(user_id))
                .select(users::disabled_at.is_not_null())
                .first(conn)
                .await?;
            if disabled {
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

// ─── Password change ───────────────────────────────────────────────────

fn password_invalid() -> AppError {
    // 403 as for the email change, not 401: clients answer a 401 with a
    // refresh and, if it repeats, a sign-out.
    AppError::ForbiddenWithCode("PASSWORD_INVALID", "currentPassword is wrong".into())
}

/// Deletes every refresh token of the user (all sessions end; running access
/// tokens expire on their own). Run inside a transaction: it takes every
/// family's refresh lock before deleting, so a rotation already in progress
/// commits its successor first and the delete sees it, and a later one finds
/// its token gone.
///
/// # Errors
///
/// On any database error.
pub(crate) async fn revoke_all_sessions(
    conn: &mut AsyncPgConnection,
    user_id: i64,
) -> Result<(), AppError> {
    diesel::sql_query(
        "SELECT pg_advisory_xact_lock(hashtext(family_id)) FROM \
         (SELECT DISTINCT family_id FROM refresh_tokens WHERE user_id = $1 \
          ORDER BY family_id) AS families",
    )
    .bind::<diesel::sql_types::BigInt, _>(user_id)
    .execute(conn)
    .await?;
    diesel::delete(refresh_tokens::table.filter(refresh_tokens::user_id.eq(user_id)))
        .execute(conn)
        .await?;
    Ok(())
}

/// Sets a new password and ends every session of the user, including the
/// caller's; the caller gets a fresh one (same shape as `login`).
async fn change_password(
    State(state): State<AppState>,
    Extension(user_id): Extension<i64>,
    Json(payload): Json<ChangePasswordPayload>,
) -> Result<Json<UserWithTokens>, AppError> {
    validate_password(&payload.new_password)?;

    let mut conn = state.pool.get().await?;
    let verified_hash: String = users::table
        .filter(users::id.eq(user_id))
        .select(users::password_hash)
        .first(&mut conn)
        .await?;

    if !verify_password_async(payload.current_password.clone(), verified_hash.clone())
        .await
        .unwrap_or(false)
    {
        return Err(password_invalid());
    }
    if payload.new_password == payload.current_password {
        return Err(AppError::Unprocessable(
            "newPassword must differ from currentPassword".into(),
        ));
    }

    let new_hash = hash_password_async(payload.new_password)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("hash: {e}")))?;

    let (user, access, refresh) = conn
        .transaction::<_, AppError, _>(async move |conn| {
            // Locked and compared with the hash we verified: of two concurrent
            // changes with the same old password only the first one wins. NO KEY
            // UPDATE, because a refresh inserting a token takes KEY SHARE on
            // this row (foreign key) while holding its family lock, which we
            // wait for below; FOR UPDATE would deadlock with it.
            let (user, disabled): ((i64, String, String, Option<String>, String), bool) =
                users::table
                    .filter(users::id.eq(user_id))
                    .select((
                        (
                            users::id,
                            users::name,
                            users::email,
                            users::profile_picture,
                            users::password_hash,
                        ),
                        users::disabled_at.is_not_null(),
                    ))
                    .for_no_key_update()
                    .first(conn)
                    .await?;
            if user.4 != verified_hash {
                return Err(password_invalid());
            }
            // Disabled after the middleware let this request through.
            if disabled {
                return Err(AppError::account_disabled());
            }

            diesel::update(users::table.filter(users::id.eq(user_id)))
                .set(users::password_hash.eq(new_hash))
                .execute(conn)
                .await?;

            revoke_all_sessions(conn, user_id).await?;

            let access = create_access_token(user_id, jwt_secret(), jwt_expiry_minutes())?;
            let refresh = issue_refresh_token(conn, user_id, None).await?;
            Ok((user, access, refresh))
        })
        .await?;

    Ok(Json(UserWithTokens {
        user: crate::models::user::User {
            id: user.0,
            name: user.1,
            email: user.2,
            profile_picture: user.3,
        },
        access_token: access,
        refresh_token: refresh,
    }))
}
