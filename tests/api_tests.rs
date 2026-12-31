//! Integration tests for the REST API.
//!
//! Each test gets a fresh, isolated database. The harness connects to the
//! admin database, creates a uniquely-named test database, applies the
//! embedded migrations, and hands back a diesel-async pool for it. The database
//! is dropped with that pool, see [`test_db`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use diesel_async::{AsyncPgConnection, SimpleAsyncConnection};
use foodly_backend::db::DbPool;
use foodly_backend::services::invites::{RegistrationMode, create_codes, list_codes};
use foodly_backend::{AppState, app};
use http_body_util::BodyExt; // for `collect`
use serde_json::Value;
use tower::ServiceExt; // for `oneshot`

static DB_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Guards the one-time process-wide env mutation so parallel `#[tokio::test]`
/// cases can't race each other while writing the environment.
static ENV_SETUP: std::sync::Once = std::sync::Once::new();

/// Create an isolated test database (with migrations applied) and return a
/// pool connected to it. Requires a reachable PostgreSQL at the base URL.
async fn test_pool() -> DbPool {
    ENV_SETUP.call_once(|| {
        // Disable rate limiting for tests — oneshot() requests lack the
        // ConnectInfo<SocketAddr> extension the governor key extractor needs.
        // SAFETY: this runs exactly once before any test body uses the env,
        // guarded by `ENV_SETUP`.
        unsafe {
            std::env::set_var("RATE_LIMIT_MODE", "disabled");
        }
        // Ensure a JWT secret is set for auth endpoint tests. This is a
        // deterministic test secret, not a production secret.
        if std::env::var("JWT_SECRET").is_err() {
            unsafe {
                std::env::set_var("JWT_SECRET", "foodly-test-jwt-secret-0123456789abcdef");
            }
        }
        // Ensure a pepper is set for auth endpoint tests. This is a
        // deterministic test pepper, not a production pepper.
        if std::env::var("PASSWORD_PEPPER").is_err() {
            unsafe {
                std::env::set_var("PASSWORD_PEPPER", "foodly-test-pepper-0123456789abcdef");
            }
        }
        let _ = dotenvy::dotenv();
    });
    let pool = test_db::TestDb::create(&admin_url()).await.into_pool();

    foodly_backend::db::run_migrations(&pool).await.unwrap();
    pool
}

/// The admin database, used only to create and drop the per-test databases.
fn admin_url() -> String {
    let base = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        let user = std::env::var("POSTGRES_USER").unwrap_or_else(|_| "postgres".to_string());
        let password =
            std::env::var("POSTGRES_PASSWORD").unwrap_or_else(|_| "password".to_string());
        let host = std::env::var("POSTGRES_HOST").unwrap_or_else(|_| "localhost".to_string());
        let port = std::env::var("POSTGRES_PORT").unwrap_or_else(|_| "5432".to_string());
        format!("postgres://{user}:{password}@{host}:{port}/foodly")
    });

    match base.rsplit_once('/') {
        Some((prefix, _db)) => format!("{prefix}/postgres"),
        None => base,
    }
}

/// Lifecycle of the per-test databases `foodly_test_<run>_<n>` (Foodly-FE #928).
///
/// A database is dropped together with the last clone of its pool, so also when the test panics.
/// What a killed run leaves behind is swept by the next one.
///
/// `<run>` is a random number per test process. The process holds a Postgres advisory lock on it
/// until it exits; the server releases the lock when the connection ends, however the process
/// died. A free lock therefore proves that the run is over, which a process id (reusable, and
/// meaningless across machines or containers) does not.
mod test_db {
    use std::collections::BTreeSet;
    use std::sync::OnceLock;
    use std::sync::atomic::Ordering;

    use diesel::sql_types::{BigInt, Bool, Text};
    use diesel_async::pooled_connection::deadpool::Pool;
    use diesel_async::pooled_connection::{AsyncDieselConnectionManager, ManagerConfig};
    use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};
    use foodly_backend::db::DbPool;

    use super::DB_COUNTER;

    const PREFIX: &str = "foodly_test_";

    #[derive(diesel::QueryableByName)]
    struct Name {
        #[diesel(sql_type = Text)]
        name: String,
    }

    #[derive(diesel::QueryableByName)]
    struct Flag {
        #[diesel(sql_type = Bool)]
        value: bool,
    }

    /// Owns one test database and drops it on `Drop`.
    pub struct TestDb {
        admin_url: String,
        name: String,
    }

    impl TestDb {
        pub async fn create(admin_url: &str) -> Self {
            Self::create_for_run(admin_url, current_run(admin_url)).await
        }

        async fn create_for_run(admin_url: &str, run: u64) -> Self {
            let n = DB_COUNTER.fetch_add(1, Ordering::SeqCst);
            // Built before CREATE, so a failure from here on is cleaned up as well.
            let db = Self {
                admin_url: admin_url.to_string(),
                name: format!("{PREFIX}{run:016x}_{n}"),
            };
            let mut admin = AsyncPgConnection::establish(admin_url).await.unwrap();
            admin
                .batch_execute(&format!("CREATE DATABASE {}", db.name))
                .await
                .unwrap();
            db
        }

        /// A pool on this database that keeps it alive: the connection manager owns `self`
        /// through its setup callback and goes away with the pool's last clone.
        pub fn into_pool(self) -> DbPool {
            let url = match self.admin_url.rsplit_once('/') {
                Some((prefix, _db)) => format!("{prefix}/{}", self.name),
                None => self.admin_url.clone(),
            };
            let mut config = ManagerConfig::<AsyncPgConnection>::default();
            let connect = config.custom_setup;
            config.custom_setup = Box::new(move |url| {
                let _keep_alive = &self;
                connect(url)
            });
            let manager = AsyncDieselConnectionManager::new_with_config(url, config);
            Pool::builder(manager).build().unwrap()
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            let (admin_url, name) = (self.admin_url.clone(), self.name.clone());
            // Drop runs inside the test's runtime, which cannot block on a future itself.
            let result = std::thread::spawn(move || {
                block_on(async {
                    let mut admin = AsyncPgConnection::establish(&admin_url).await?;
                    drop_database(&mut admin, &name).await?;
                    anyhow::Ok(())
                })
            })
            .join();
            // No panic: during a failing test's unwinding it would abort the whole run.
            if !matches!(result, Ok(Ok(()))) {
                eprintln!("could not drop test database {}: {result:?}", self.name);
            }
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// `FORCE` ends connections that are still open, e.g. those of the pool being dropped.
    async fn drop_database(admin: &mut AsyncPgConnection, name: &str) -> diesel::QueryResult<()> {
        assert!(name.starts_with(PREFIX), "not a test database: {name}");
        admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
            .await
    }

    /// This process's run number. The first call locks it and sweeps the leftovers of dead runs.
    fn current_run(admin_url: &str) -> u64 {
        static RUN: OnceLock<u64> = OnceLock::new();
        *RUN.get_or_init(|| {
            let run = rand::random();
            let admin_url = admin_url.to_string();
            let (ready, wait) = std::sync::mpsc::channel();
            // A thread of its own, because the connection has to outlive the first test's runtime.
            std::thread::spawn(move || {
                block_on(async {
                    let mut admin = AsyncPgConnection::establish(&admin_url).await.unwrap();
                    assert!(try_lock(&mut admin, run).await, "run number {run} is taken");
                    sweep(&mut admin).await;
                    ready.send(()).unwrap();
                    std::future::pending::<()>().await;
                });
            });
            wait.recv().expect("test database setup failed");
            run
        })
    }

    /// The lock key is the run number's bit pattern. Advisory locks are per database, so these
    /// (in the admin database) never meet the app's own.
    async fn try_lock(admin: &mut AsyncPgConnection, run: u64) -> bool {
        diesel::sql_query("SELECT pg_try_advisory_lock($1) AS value")
            .bind::<BigInt, _>(run.cast_signed())
            .get_result::<Flag>(admin)
            .await
            .unwrap()
            .value
    }

    /// The run a database belongs to; `None` for names this harness does not produce. That
    /// includes the older `foodly_test_<pid>_<n>`, whose runs hold no lock and so might be alive.
    fn run_of(name: &str) -> Option<u64> {
        let (run, n) = name.strip_prefix(PREFIX)?.split_once('_')?;
        n.parse::<u32>().ok()?;
        let run_number = u64::from_str_radix(run, 16).ok()?;
        (format!("{run_number:016x}") == run).then_some(run_number)
    }

    /// Drops the databases of all runs whose lock is free. Holding that lock meanwhile keeps
    /// other sweepers off the same run.
    async fn sweep(admin: &mut AsyncPgConnection) {
        let names: Vec<String> =
            diesel::sql_query("SELECT datname::text AS name FROM pg_database ORDER BY datname")
                .load::<Name>(admin)
                .await
                .unwrap()
                .into_iter()
                .map(|row| row.name)
                .collect();
        let runs: BTreeSet<u64> = names.iter().filter_map(|name| run_of(name)).collect();
        for run in runs {
            if !try_lock(admin, run).await {
                continue;
            }
            for name in names.iter().filter(|name| run_of(name) == Some(run)) {
                if let Err(error) = drop_database(admin, name).await {
                    eprintln!("could not drop leftover test database {name}: {error}");
                }
            }
            diesel::sql_query("SELECT pg_advisory_unlock($1)")
                .bind::<BigInt, _>(run.cast_signed())
                .execute(admin)
                .await
                .unwrap();
        }
    }

    mod tests {
        use super::*;

        /// Goes through `test_pool` for its environment setup; returns the admin URL it used.
        async fn admin_url() -> String {
            drop(crate::test_pool().await);
            crate::admin_url()
        }

        async fn exists(admin: &mut AsyncPgConnection, name: &str) -> bool {
            diesel::sql_query("SELECT EXISTS (SELECT FROM pg_database WHERE datname = $1) AS value")
                .bind::<Text, _>(name)
                .get_result::<Flag>(admin)
                .await
                .unwrap()
                .value
        }

        #[tokio::test]
        async fn database_is_dropped_with_its_pool_despite_open_connections() {
            let url = admin_url().await;
            let mut admin = AsyncPgConnection::establish(&url).await.unwrap();
            let db = TestDb::create(&url).await;
            let name = db.name.clone();
            let pool = db.into_pool();
            let clone = pool.clone();
            let _open = pool.get().await.unwrap();

            drop(pool);
            assert!(exists(&mut admin, &name).await, "a clone is still in use");
            drop(clone);
            assert!(!exists(&mut admin, &name).await);
        }

        #[tokio::test]
        async fn database_is_dropped_when_the_test_panics() {
            let url = admin_url().await;
            let mut admin = AsyncPgConnection::establish(&url).await.unwrap();
            let db = TestDb::create(&url).await;
            let name = db.name.clone();
            let failing = tokio::spawn(async move {
                let pool = db.into_pool();
                let _open = pool.get().await.unwrap();
                panic!("expected by this test");
            });
            assert!(failing.await.unwrap_err().is_panic());
            assert!(!exists(&mut admin, &name).await);
        }

        #[tokio::test]
        async fn sweep_drops_dead_runs_and_spares_live_ones() {
            let url = admin_url().await;
            let mut admin = AsyncPgConnection::establish(&url).await.unwrap();
            let mut other_run = AsyncPgConnection::establish(&url).await.unwrap();
            let live = rand::random();
            assert!(try_lock(&mut other_run, live).await);
            let live_db = TestDb::create_for_run(&url, live).await;
            let dead_db = TestDb::create_for_run(&url, rand::random()).await;

            sweep(&mut admin).await;
            assert!(!exists(&mut admin, &dead_db.name).await);
            assert!(exists(&mut admin, &live_db.name).await);
        }

        #[test]
        fn only_names_of_this_harness_belong_to_a_run() {
            assert_eq!(run_of("foodly_test_00000000000000ff_7"), Some(255));
            for name in [
                "foodly",
                "postgres",
                "foodly_test_1234_7",
                "foodly_test_00000000000000ff",
                "foodly_test_00000000000000ff_x",
                "foodly_test_00000000000000FF_7",
                "other_00000000000000ff_7",
            ] {
                assert_eq!(run_of(name), None, "{name}");
            }
        }
    }
}

async fn test_state() -> AppState {
    test_state_with_mode(RegistrationMode::Open).await
}

async fn test_state_with_mode(registration_mode: RegistrationMode) -> AppState {
    AppState {
        pool: test_pool().await,
        image_storage_path: PathBuf::from("/tmp"),
        registration_mode,
        fetch_policy: foodly_backend::services::fetch::FetchPolicy::default(),
        upload_quota_bytes: 200 * 1024 * 1024,
        admin_emails: foodly_backend::services::admin::parse_admin_emails(""),
    }
}

/// What `/health` reports as `commit`: the build's `FOODLY_COMMIT`, `unknown`
/// without one (the normal case for `cargo test`).
fn expected_commit() -> String {
    std::env::var("FOODLY_COMMIT")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

#[tokio::test]
async fn test_health_ok_with_database() {
    let app = app(test_state().await);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert_eq!(json["commit"], expected_commit());
    assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
}

#[tokio::test]
async fn test_health_503_without_database() {
    // Run the shared env setup (rate limit off, secrets) without needing the pool.
    let _ = test_pool().await;
    // Port 1 on loopback is closed, so every connection attempt is refused.
    let config = AsyncDieselConnectionManager::<AsyncPgConnection>::new(
        "postgres://postgres:password@127.0.0.1:1/foodly",
    );
    let pool = diesel_async::pooled_connection::deadpool::Pool::builder(config)
        .build()
        .unwrap();
    let app = app(AppState {
        pool,
        image_storage_path: PathBuf::from("/tmp"),
        registration_mode: RegistrationMode::Open,
        fetch_policy: foodly_backend::services::fetch::FetchPolicy::default(),
        upload_quota_bytes: 200 * 1024 * 1024,
        admin_emails: foodly_backend::services::admin::parse_admin_emails(""),
    });

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "db_unavailable");
    assert_eq!(json["commit"], expected_commit());
    assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
}

#[tokio::test]
async fn test_unauthorized_access() {
    let app = app(test_state().await);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/tags")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_authorized_get_tags() {
    let app = app(test_state().await);

    // Register a user to get a valid JWT
    let (access_token, _refresh) =
        register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/tags")
                .header(header::AUTHORIZATION, format!("Bearer {}", access_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();

    assert!(json.get("data").is_some());
    assert!(json["data"].is_array());
}

#[tokio::test]
async fn test_create_recipe_http() {
    let state = test_state().await;
    let app = app(state.clone());

    // Register a user to get a valid JWT
    let (access_token, _refresh_token) =
        register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let payload = serde_json::json!({
        "name": "Integration Recipe",
        "tags": [],
        "source": null,
        "time": null,
        "workMinutes": 25,
        "overallMinutes": 50,
        "sizeNumber": 4,
        "sizeText": "portions",
        "notes": [],
        "mainImage": null,
        "images": [],
        "sections": []
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/recipes")
                .header(header::AUTHORIZATION, format!("Bearer {access_token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["name"].as_str().unwrap(), "Integration Recipe");
}

/// Ingredient lists are capped so a single recipe body cannot trigger a
/// huge multi-row insert (previously one round-trip per ingredient).
#[tokio::test]
async fn test_create_recipe_rejects_too_many_ingredients() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Bulk User", "bulk@example.com", "password123").await;

    // 201 ingredients — one more than MAX_RECIPE_INGREDIENTS.
    let ingredients: Vec<Value> = (0..=200)
        .map(|i| serde_json::json!({ "text": format!("ingredient {i}") }))
        .collect();

    let payload = serde_json::json!({
        "name": "Huge Recipe",
        "sections": [{ "name": null, "ingredients": ingredients, "steps": [] }]
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/recipes")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["error"]["message"], "sections accept at most 200 ingredients in total",
        "over-cap ingredient list must be rejected with a clear message"
    );
}

// ─── Auth tests ─────────────────────────────────────────────────────────

/// Helper: register a user and return (access_token, refresh_token).
async fn register_test_user(
    app: &axum::Router,
    name: &str,
    email: &str,
    password: &str,
) -> (String, String) {
    let payload = serde_json::json!({
        "name": name,
        "email": email,
        "password": password,
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/register")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED, "register failed");

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();

    let access = json["accessToken"].as_str().unwrap().to_string();
    let refresh = json["refreshToken"].as_str().unwrap().to_string();
    (access, refresh)
}

/// Helper: login and return (access_token, refresh_token).
async fn login_test_user(app: &axum::Router, email: &str, password: &str) -> (String, String) {
    let payload = serde_json::json!({
        "email": email,
        "password": password,
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK, "login failed");

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    let access = json["accessToken"].as_str().unwrap().to_string();
    let refresh = json["refreshToken"].as_str().unwrap().to_string();
    (access, refresh)
}

#[tokio::test]
async fn test_register_user() {
    let app = app(test_state().await);

    let (access, refresh) =
        register_test_user(&app, "Test User", "test@example.com", "password123").await;

    assert!(!access.is_empty());
    assert!(!refresh.is_empty());
}

#[tokio::test]
async fn test_login_user() {
    let app = app(test_state().await);
    register_test_user(&app, "Test User", "test@example.com", "password123").await;
    let (access2, refresh2) = login_test_user(&app, "test@example.com", "password123").await;

    assert!(!access2.is_empty());
    assert!(!refresh2.is_empty());
}

#[tokio::test]
async fn test_login_wrong_password() {
    let app = app(test_state().await);
    register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let payload = serde_json::json!({
        "email": "test@example.com",
        "password": "wrong",
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_refresh_token() {
    let app = app(test_state().await);
    let (_access, refresh) =
        register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let payload = serde_json::json!({ "refreshToken": refresh });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/refresh")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert!(!json["accessToken"].as_str().unwrap().is_empty());
    assert!(!json["refreshToken"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn test_refresh_invalid_token() {
    let app = app(test_state().await);

    let payload = serde_json::json!({ "refreshToken": "invalid" });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/refresh")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// ─── Refresh-token families (Foodly-FE #501) ───────────────────────────

/// POSTs `/auth/refresh` and returns the status and, on success, the new refresh token.
async fn post_refresh(app: &axum::Router, refresh: &str) -> (StatusCode, Option<String>) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/refresh")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({ "refreshToken": refresh })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let token = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|json| json["refreshToken"].as_str().map(str::to_string));
    (status, token)
}

async fn exec_sql(state: &AppState, sql: &str) {
    let mut conn = state.pool.get().await.unwrap();
    conn.batch_execute(sql).await.unwrap();
}

#[tokio::test]
async fn test_refresh_reuse_after_grace_revokes_family() {
    let state = test_state().await;
    let app = app(state.clone());
    let (_, first) = register_test_user(&app, "Test User", "test@example.com", "password123").await;
    let (_, other_session) = login_test_user(&app, "test@example.com", "password123").await;

    let (status, second) = post_refresh(&app, &first).await;
    assert_eq!(status, StatusCode::OK);
    let (status, newest) = post_refresh(&app, &second.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let newest = newest.unwrap();

    // The first token was used more than 10 s ago.
    exec_sql(
        &state,
        "UPDATE refresh_tokens SET used_at = now() - interval '11 seconds' WHERE used_at IS NOT NULL",
    )
    .await;

    assert_eq!(post_refresh(&app, &first).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        post_refresh(&app, &newest).await.0,
        StatusCode::UNAUTHORIZED,
        "the replay revokes the whole family, including its newest token"
    );
    assert_eq!(
        post_refresh(&app, &other_session).await.0,
        StatusCode::OK,
        "other logins (families) are not affected"
    );
}

#[tokio::test]
async fn test_refresh_reuse_within_grace_keeps_family() {
    let app = app(test_state().await);
    let (_, first) = register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let (status, second) = post_refresh(&app, &first).await;
    assert_eq!(status, StatusCode::OK);

    // A second tab refreshing with the same token right away: 401, no revocation.
    assert_eq!(post_refresh(&app, &first).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(post_refresh(&app, &second.unwrap()).await.0, StatusCode::OK);
}

#[tokio::test]
async fn test_refresh_family_has_absolute_lifetime() {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Bool)]
        capped: bool,
    }

    let state = test_state().await;
    let app = app(state.clone());
    let (_, token) = register_test_user(&app, "Test User", "test@example.com", "password123").await;

    // The family started long ago and ends in one day: a rotated token must not outlive it.
    exec_sql(
        &state,
        "UPDATE refresh_tokens SET family_expires_at = now() + interval '1 day'",
    )
    .await;
    let (status, token) = post_refresh(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    let mut conn = state.pool.get().await.unwrap();
    let row: Row = diesel_async::RunQueryDsl::get_result(
        diesel::sql_query(
            "SELECT bool_and(expires_at <= family_expires_at) AS capped FROM refresh_tokens WHERE used_at IS NULL",
        ),
        &mut conn,
    )
    .await
    .unwrap();
    assert!(row.capped);

    // After 90 days (family expired) a new login is required.
    exec_sql(
        &state,
        "UPDATE refresh_tokens SET family_expires_at = now() - interval '1 second'",
    )
    .await;
    assert_eq!(
        post_refresh(&app, &token.unwrap()).await.0,
        StatusCode::UNAUTHORIZED
    );
    login_test_user(&app, "test@example.com", "password123").await;
}

#[tokio::test]
async fn test_logout_revokes_family() {
    let app = app(test_state().await);
    let (_, first) = register_test_user(&app, "Test User", "test@example.com", "password123").await;
    let (access, second) = post_refresh(&app, &first).await;
    assert_eq!(access, StatusCode::OK);
    let second = second.unwrap();
    let (access, _) = login_test_user(&app, "test@example.com", "password123").await;

    // Logging out with the first (already used) token still ends its session.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/logout")
                .header(header::AUTHORIZATION, format!("Bearer {access}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({ "refreshToken": first })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        post_refresh(&app, &second).await.0,
        StatusCode::UNAUTHORIZED
    );
}

/// Two tabs refreshing with the same token at the same moment: one rotates,
/// the other gets 401, and the session survives.
#[tokio::test]
async fn test_concurrent_refresh_with_same_token() {
    let state = test_state().await;
    let app = app(state.clone());
    let (_, token) = register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let (a, b) = tokio::join!(post_refresh(&app, &token), post_refresh(&app, &token));
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::UNAUTHORIZED]);
    let newest = a.1.or(b.1).unwrap();
    assert_eq!(post_refresh(&app, &newest).await.0, StatusCode::OK);
}

/// A login starts a family that ends 90 days later.
#[tokio::test]
async fn test_login_family_lasts_90_days() {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Bool)]
        ok: bool,
    }

    let state = test_state().await;
    let app = app(state.clone());
    register_test_user(&app, "Test User", "test@example.com", "password123").await;
    let mut conn = state.pool.get().await.unwrap();
    let row: Row = diesel_async::RunQueryDsl::get_result(
        diesel::sql_query(
            "SELECT bool_and(family_expires_at BETWEEN now() + interval '89 days 23 hours'
                                               AND now() + interval '90 days 1 hour') AS ok
             FROM refresh_tokens",
        ),
        &mut conn,
    )
    .await
    .unwrap();
    assert!(row.ok);
}

/// Tokens issued before migration 013 get their own family and keep working;
/// re-running the migrations changes nothing.
#[tokio::test]
async fn test_refresh_family_migration_backfills_and_is_idempotent() {
    let state = test_state().await;
    let app = app(state.clone());
    let (_, token) = register_test_user(&app, "Test User", "test@example.com", "password123").await;

    exec_sql(
        &state,
        "DROP INDEX idx_refresh_tokens_family;
         ALTER TABLE refresh_tokens DROP COLUMN family_id, DROP COLUMN family_expires_at, DROP COLUMN used_at;",
    )
    .await;
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();

    assert_eq!(post_refresh(&app, &token).await.0, StatusCode::OK);
}

/// AC-002: registering with an email that already exists must return 409
/// (CITEXT makes the uniqueness case-insensitive).
#[tokio::test]
async fn test_register_duplicate_email() {
    let app = app(test_state().await);
    register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let payload = serde_json::json!({
        "name": "Other User",
        "email": "TEST@EXAMPLE.COM",
        "password": "password123",
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/register")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "duplicate email (case-insensitive) must 409"
    );
}

/// Logging in with different casing must match the registered email
/// (CITEXT compares case-insensitively) and return the stored email.
#[tokio::test]
async fn test_login_email_case_insensitive() {
    let app = app(test_state().await);
    let (access, _refresh) =
        register_test_user(&app, "Test User", "Mixed.Case@Example.com", "password123").await;
    assert!(!access.is_empty());

    let payload = serde_json::json!({
        "email": "mixed.case@EXAMPLE.COM",
        "password": "password123",
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "login must succeed regardless of email casing"
    );

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["user"]["email"].as_str().unwrap(),
        "Mixed.Case@Example.com",
        "login must return the same stored email, not the input casing"
    );
}

/// AC-005 partial: a rotated (used) refresh token must 401 when replayed.
#[tokio::test]
async fn test_refresh_reuse_rotated_token() {
    let app = app(test_state().await);
    let (_access, refresh) =
        register_test_user(&app, "Test User", "test@example.com", "password123").await;

    // First refresh succeeds and rotates the token
    let payload = serde_json::json!({ "refreshToken": refresh });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/refresh")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Replay the SAME (now consumed) refresh token — must be rejected
    let response2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/refresh")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response2.status(),
        StatusCode::UNAUTHORIZED,
        "reused rotated refresh token must 401"
    );
}

// ─── Profile changes and field limits (Foodly-FE #500) ──────────────────

/// Sends a JSON request (`body = None` sends none) and returns status + JSON body
/// (`Value::Null` when the body is empty or not JSON).
async fn send_json(
    app: &axum::Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let req = match body {
        Some(body) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn refresh_status(app: &axum::Router, refresh: &str) -> StatusCode {
    send_json(
        app,
        "POST",
        "/api/v1/auth/refresh",
        None,
        Some(serde_json::json!({ "refreshToken": refresh })),
    )
    .await
    .0
}

#[tokio::test]
async fn test_email_change_requires_current_password() {
    let app = app(test_state().await);
    let (access, _) =
        register_test_user(&app, "Mail User", "mail@example.com", "password123").await;

    for (method, body) in [
        ("PATCH", serde_json::json!({ "email": "new@example.com" })),
        (
            "PUT",
            serde_json::json!({ "name": "Mail User", "email": "new@example.com" }),
        ),
    ] {
        let (status, json) =
            send_json(&app, method, "/api/v1/users/me", Some(&access), Some(body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} without password");
        assert_eq!(json["error"]["code"], "PASSWORD_REQUIRED");
    }

    let (status, json) = send_json(
        &app,
        "PATCH",
        "/api/v1/users/me",
        Some(&access),
        Some(
            serde_json::json!({ "email": "new@example.com", "currentPassword": "wrong-password" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json["error"]["code"], "PASSWORD_INVALID");

    // Neither attempt changed anything.
    let (_, me) = send_json(&app, "GET", "/api/v1/users/me", Some(&access), None).await;
    assert_eq!(me["email"], "mail@example.com");

    // Without an email change no password is needed, also for PUT.
    let (status, me) = send_json(
        &app,
        "PUT",
        "/api/v1/users/me",
        Some(&access),
        Some(serde_json::json!({ "name": "Renamed", "email": "mail@example.com" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["name"], "Renamed");
}

#[tokio::test]
async fn test_email_change_revokes_other_sessions() {
    let app = app(test_state().await);
    let (access, current) =
        register_test_user(&app, "Mail User", "mail@example.com", "password123").await;
    let (_, other) = login_test_user(&app, "mail@example.com", "password123").await;

    let (status, me) = send_json(
        &app,
        "PATCH",
        "/api/v1/users/me",
        Some(&access),
        Some(serde_json::json!({
            "email": "  new@example.com ",
            "currentPassword": "password123",
            "refreshToken": current,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["email"], "new@example.com", "email is stored trimmed");

    assert_eq!(refresh_status(&app, &other).await, StatusCode::UNAUTHORIZED);
    assert_eq!(refresh_status(&app, &current).await, StatusCode::OK);

    login_test_user(&app, "new@example.com", "password123").await;
}

/// The email change keeps the caller's whole token family, so a replay of
/// one of its rotated tokens is still detected afterwards (#500 + #501).
#[tokio::test]
async fn test_email_change_keeps_reuse_detection_of_current_family() {
    let state = test_state().await;
    let app = app(state.clone());
    let (access, first) =
        register_test_user(&app, "Mail User", "mail@example.com", "password123").await;
    let (status, current) = post_refresh(&app, &first).await;
    assert_eq!(status, StatusCode::OK);
    let current = current.unwrap();

    let (status, _) = send_json(
        &app,
        "PATCH",
        "/api/v1/users/me",
        Some(&access),
        Some(serde_json::json!({
            "email": "new@example.com",
            "currentPassword": "password123",
            "refreshToken": current,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    exec_sql(
        &state,
        "UPDATE refresh_tokens SET used_at = now() - interval '11 seconds' WHERE used_at IS NOT NULL",
    )
    .await;
    assert_eq!(post_refresh(&app, &first).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        post_refresh(&app, &current).await.0,
        StatusCode::UNAUTHORIZED,
        "the replay of the rotated token still revokes the kept family"
    );
}

#[tokio::test]
async fn test_email_change_without_refresh_token_revokes_all_sessions() {
    let app = app(test_state().await);
    let (access, current) =
        register_test_user(&app, "Mail User", "mail@example.com", "password123").await;

    let (status, _) = send_json(
        &app,
        "PUT",
        "/api/v1/users/me",
        Some(&access),
        Some(serde_json::json!({
            "name": "Mail User",
            "email": "new@example.com",
            "currentPassword": "password123",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        refresh_status(&app, &current).await,
        StatusCode::UNAUTHORIZED
    );
}

// ─── Password change (Foodly-FE #577) ──────────────────────────────────

async fn change_password(
    app: &axum::Router,
    token: Option<&str>,
    current: &str,
    new: &str,
) -> (StatusCode, Value) {
    send_json(
        app,
        "POST",
        "/api/v1/auth/password",
        token,
        Some(serde_json::json!({ "currentPassword": current, "newPassword": new })),
    )
    .await
}

async fn login_status(app: &axum::Router, email: &str, password: &str) -> StatusCode {
    send_json(
        app,
        "POST",
        "/api/v1/auth/login",
        None,
        Some(serde_json::json!({ "email": email, "password": password })),
    )
    .await
    .0
}

#[tokio::test]
async fn test_change_password_ends_all_sessions_and_starts_a_new_one() {
    let app = app(test_state().await);
    let (access, current) =
        register_test_user(&app, "Pw User", "pw@example.com", "password123").await;
    let (_, other_device) = login_test_user(&app, "pw@example.com", "password123").await;

    let (status, json) = change_password(&app, Some(&access), "password123", "new-password").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["user"]["email"], "pw@example.com");
    let new_access = json["accessToken"].as_str().unwrap();
    let new_refresh = json["refreshToken"].as_str().unwrap();

    assert_eq!(
        refresh_status(&app, &other_device).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        refresh_status(&app, &current).await,
        StatusCode::UNAUTHORIZED,
        "the caller's old session ends too"
    );
    assert_eq!(refresh_status(&app, new_refresh).await, StatusCode::OK);
    let (status, _) = send_json(&app, "GET", "/api/v1/users/me", Some(new_access), None).await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(
        login_status(&app, "pw@example.com", "password123").await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        login_status(&app, "pw@example.com", "new-password").await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn test_change_password_wrong_current_changes_nothing() {
    let app = app(test_state().await);
    let (access, current) =
        register_test_user(&app, "Pw User", "pw@example.com", "password123").await;

    let (status, json) = change_password(&app, Some(&access), "wrong-pass", "new-password").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json["error"]["code"], "PASSWORD_INVALID");

    assert_eq!(refresh_status(&app, &current).await, StatusCode::OK);
    assert_eq!(
        login_status(&app, "pw@example.com", "password123").await,
        StatusCode::OK
    );
    assert_eq!(
        login_status(&app, "pw@example.com", "new-password").await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn test_change_password_validation_and_auth() {
    let app = app(test_state().await);
    let (access, current) =
        register_test_user(&app, "Pw User", "pw@example.com", "password123").await;

    for new in ["short", "password123"] {
        let (status, json) = change_password(&app, Some(&access), "password123", new).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{new}: {json}");
        assert_eq!(json["error"]["code"], "UNPROCESSABLE");
    }
    assert_eq!(refresh_status(&app, &current).await, StatusCode::OK);

    let (status, json) = change_password(&app, None, "password123", "new-password").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json["error"]["code"], "UNAUTHORIZED");
    assert_eq!(
        login_status(&app, "pw@example.com", "password123").await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn test_change_password_is_rate_limited_per_user() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) = register_test_user(&app, "U", "rate577@example.com", "password123").await;
    let user_id = me_id(&app, &token).await;

    // The full app runs with rate limiting disabled; mount the router with an
    // active limit and the user id the auth middleware would set.
    let auth = foodly_backend::api::rest::auth::protected_router_with_rate_limit(
        foodly_backend::RateLimitMode::Direct,
    )
    .with_state(state);
    let body =
        serde_json::json!({ "currentPassword": "guess-1234", "newPassword": "new-password" });
    let mut statuses = Vec::new();
    for _ in 0..6 {
        let mut request = Request::builder()
            .method("POST")
            .uri("/password")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        request.extensions_mut().insert(user_id);
        statuses.push(auth.clone().oneshot(request).await.unwrap().status());
    }
    assert!(
        statuses[..5].iter().all(|s| *s == StatusCode::FORBIDDEN),
        "burst of 5 allowed: {statuses:?}"
    );
    assert_eq!(statuses[5], StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn test_profile_field_limits() {
    let app = app(test_state().await);
    let (access, _) =
        register_test_user(&app, "Limit User", "limit@example.com", "password123").await;

    let long_email = format!("a@{}.de", "b".repeat(260));
    let bad_bodies = [
        serde_json::json!({ "name": "x".repeat(61) }),
        serde_json::json!({ "email": "not-an-email", "currentPassword": "password123" }),
        serde_json::json!({ "email": long_email, "currentPassword": "password123" }),
    ];
    for body in bad_bodies {
        let (status, _) = send_json(
            &app,
            "PATCH",
            "/api/v1/users/me",
            Some(&access),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    let (status, me) = send_json(
        &app,
        "PATCH",
        "/api/v1/users/me",
        Some(&access),
        Some(serde_json::json!({ "name": "ä".repeat(60) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "60 characters are allowed");
    assert_eq!(me["name"], "ä".repeat(60));

    for (name, email) in [
        ("x".repeat(61), "ok@example.com".to_string()),
        ("Ok".to_string(), "missing-at.example.com".to_string()),
        ("Ok".to_string(), long_email.clone()),
    ] {
        let (status, _) = send_json(
            &app,
            "POST",
            "/api/v1/auth/register",
            None,
            Some(serde_json::json!({ "name": name, "email": email, "password": "password123" })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "register {name} / {email}"
        );
    }
}

#[tokio::test]
async fn test_recipe_field_limits() {
    let app = app(test_state().await);
    let (access, _) =
        register_test_user(&app, "Recipe User", "recipe@example.com", "password123").await;

    let section = |steps: Vec<String>| serde_json::json!([{ "name": null, "ingredients": [], "steps": steps }]);
    let cases = [
        (
            serde_json::json!({ "name": "x".repeat(201) }),
            "name must be at most 200 characters",
        ),
        (
            serde_json::json!({ "name": "Ok", "source": "x".repeat(10_001) }),
            "source must be at most 10000 characters",
        ),
        (
            serde_json::json!({ "name": "Ok", "notes": ["x".repeat(10_001)] }),
            "notes must be at most 10000 characters",
        ),
        (
            serde_json::json!({ "name": "Ok", "sections": section(vec!["x".repeat(10_001)]) }),
            "sections.steps must be at most 10000 characters",
        ),
        (
            serde_json::json!({ "name": "Ok", "sections": section(vec!["step".to_string(); 101]) }),
            "sections accept at most 100 steps in total",
        ),
        (
            serde_json::json!({ "name": "Ok", "tags": ["x".repeat(201)] }),
            "tags must be at most 200 characters",
        ),
        (
            serde_json::json!({ "name": "Ok", "sections": vec![serde_json::json!({ "name": null, "ingredients": [], "steps": [] }); 101] }),
            "sections accepts at most 100 entries",
        ),
        (
            serde_json::json!({ "name": "Ok", "sections": [{
                "name": null,
                "ingredients": [{ "text": "x".repeat(10_001) }],
                "steps": [],
            }] }),
            "ingredients.text must be at most 10000 characters",
        ),
    ];
    for (body, message) in cases {
        let (status, json) =
            send_json(&app, "POST", "/api/v1/recipes", Some(&access), Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message}");
        assert_eq!(json["error"]["message"], message);
    }

    // Exactly at the limits is fine.
    let (status, _) = send_json(
        &app,
        "POST",
        "/api/v1/recipes",
        Some(&access),
        Some(serde_json::json!({
            "name": "x".repeat(200),
            "notes": ["x".repeat(10_000)],
            "sections": section(vec!["step".to_string(); 100]),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn test_category_field_limits() {
    let app = app(test_state().await);
    let (access, _) = register_test_user(&app, "Cat User", "cat@example.com", "password123").await;
    let (status, json) = send_json(
        &app,
        "POST",
        "/api/v1/categories",
        Some(&access),
        Some(serde_json::json!({ "name": "x".repeat(201), "color": "#fff" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        json["error"]["message"],
        "name must be at most 200 characters"
    );
}

#[tokio::test]
async fn test_profile_update_is_rate_limited() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) = register_test_user(&app, "U", "rate500@example.com", "password123").await;
    let user_id = me_id(&app, &token).await;

    // As in test_profile_picture_upload_is_rate_limited: the full app runs
    // with rate limiting disabled, so mount the users router directly.
    let users = foodly_backend::api::rest::users::router_with_rate_limit(
        foodly_backend::RateLimitMode::Direct,
    )
    .with_state(state);
    let body = serde_json::json!({ "email": "x@example.com", "currentPassword": "guess" });
    let mut statuses = Vec::new();
    for _ in 0..6 {
        let mut request = Request::builder()
            .method("PATCH")
            .uri("/me")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        request.extensions_mut().insert(user_id);
        statuses.push(users.clone().oneshot(request).await.unwrap().status());
    }
    assert!(
        statuses[..5].iter().all(|s| *s == StatusCode::FORBIDDEN),
        "burst of 5 allowed: {statuses:?}"
    );
    assert_eq!(statuses[5], StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn test_negative_limit_is_clamped() {
    let app = app(test_state().await);
    let (access, _) =
        register_test_user(&app, "Page User", "page@example.com", "password123").await;
    create_test_recipe(&app, &access, "Only").await;

    for uri in [
        "/api/v1/recipes?limit=-1",
        "/api/v1/categories?limit=-1",
        "/api/v1/recipes?limit=0",
    ] {
        let (status, json) = send_json(&app, "GET", uri, Some(&access), None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(json["data"].is_array(), "{uri}");
    }
    let (status, json) = send_json(
        &app,
        "POST",
        "/api/v1/recipes/search?limit=-5",
        Some(&access),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["data"].as_array().unwrap().len(), 1);
}

// ─── Image tests ────────────────────────────────────────────────────────

/// Minimal PNG-shaped payload: the 8 magic bytes `infer_content_type`
/// sniffs, followed by arbitrary data. Not a decodable PNG — the API only
/// validates magic bytes, it does not decode the image.
fn test_png(payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend_from_slice(payload);
    bytes
}

/// Upload `bytes` as user `token` and return the content hash.
async fn upload_test_image(app: &axum::Router, token: &str, bytes: &[u8]) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/images")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(bytes.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "image upload failed"
    );

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    json["hash"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn test_image_upload_get_public_delete_owner_only() {
    let app = app(test_state().await);
    let (token, _refresh) =
        register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let bytes = test_png(b"full lifecycle image payload");

    // Upload
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/images")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(bytes.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    let hash = json["hash"].as_str().unwrap().to_string();
    assert!(json.get("id").is_some());
    assert_eq!(hash.len(), 64, "hash must be a SHA-256 hex digest");

    // Public GET — no Authorization header
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/images/{hash}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "public image GET must 200"
    );

    let headers = response.headers().clone();
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(
        headers.get(header::ETAG).unwrap(),
        &format!("\"{hash}\""),
        "ETag must be the quoted hash"
    );
    assert_eq!(
        headers.get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=31536000, immutable"
    );

    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), bytes.as_slice(), "body must match upload");

    // Owner DELETE
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/images/{hash}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // Second DELETE — already gone
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/images/{hash}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_image_delete_non_owner_404() {
    let app = app(test_state().await);
    let (token_a, _) = register_test_user(&app, "User A", "a@example.com", "password123").await;
    let (token_b, _) = register_test_user(&app, "User B", "b@example.com", "password123").await;

    let bytes = test_png(b"non-owner delete image payload");
    let hash = upload_test_image(&app, &token_a, &bytes).await;

    // Non-owner DELETE must 404 — no existence leak.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/images/{hash}"))
                .header(header::AUTHORIZATION, format!("Bearer {token_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "non-owner must not be able to delete"
    );

    // Owner can still delete it.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/images/{hash}"))
                .header(header::AUTHORIZATION, format!("Bearer {token_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn test_image_upload_requires_auth() {
    let app = app(test_state().await);
    let bytes = test_png(b"unauthenticated upload payload");

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/images")
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(bytes))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_cors_preflight_options() {
    let app = app(test_state().await);

    let response = app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/api/v1/auth/register")
                .header(header::ORIGIN, "http://localhost:5173")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .header(
                    header::ACCESS_CONTROL_REQUEST_HEADERS,
                    "authorization, content-type",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let headers = response.headers();
    assert_eq!(
        headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
        "http://localhost:5173"
    );

    let allow_methods = headers
        .get(header::ACCESS_CONTROL_ALLOW_METHODS)
        .unwrap()
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        allow_methods.contains("post"),
        "preflight must allow POST, got {allow_methods:?}"
    );

    let allow_headers = headers
        .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
        .unwrap()
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        allow_headers.contains("authorization") && allow_headers.contains("content-type"),
        "preflight must allow authorization + content-type, got {allow_headers:?}"
    );
}

#[tokio::test]
async fn test_register_weak_password_422() {
    let app = app(test_state().await);

    let payload = serde_json::json!({
        "name": "T",
        "email": "t@t.com",
        "password": "short",
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/register")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "password shorter than 8 characters must 422"
    );
}

// ─── Bulk user lookup (issue #10) ───────────────────────────────────────

/// Helper: GET `/users/me` and return the caller's user id.
async fn me_id(app: &axum::Router, token: &str) -> i64 {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/users/me")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK, "GET /users/me failed");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    json["id"].as_i64().unwrap()
}

/// Helper: GET `/users?ids=...` and return the parsed body.
async fn bulk_users(app: &axum::Router, token: &str, ids: &str) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/users?ids={ids}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK, "bulk lookup failed");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn test_bulk_get_users_rejects_too_many_ids() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;

    // One more than MAX_IDS (100).
    let ids: Vec<String> = (1..=101).map(|i| i.to_string()).collect();
    let query = ids.join(",");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/users?ids={query}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["message"], "ids accepts at most 100 entries");
}

#[tokio::test]
async fn test_bulk_get_users() {
    let app = app(test_state().await);

    let (token_a, _) = register_test_user(&app, "User A", "a@example.com", "password123").await;
    let (token_b, _) = register_test_user(&app, "User B", "b@example.com", "password123").await;
    let (_token_c, _) = register_test_user(&app, "User C", "c@example.com", "password123").await;

    let id_a = me_id(&app, &token_a).await;
    let id_b = me_id(&app, &token_b).await;

    let json = bulk_users(&app, &token_a, &format!("{id_a},{id_b}")).await;
    let data = json["data"].as_array().expect("data must be an array");
    assert_eq!(data.len(), 2, "only the requested users must be returned");

    let mut ids: Vec<i64> = data.iter().map(|u| u["id"].as_i64().unwrap()).collect();
    ids.sort_unstable();
    let mut expected = vec![id_a, id_b];
    expected.sort_unstable();
    assert_eq!(ids, expected);

    for user in data {
        assert!(user["name"].is_string(), "name must be present");
        assert!(
            user.get("profilePicture").is_some(),
            "profilePicture (camelCase) must be present"
        );
        assert!(
            user.get("email").is_none(),
            "bulk lookup must not leak email addresses"
        );
    }
}

#[tokio::test]
async fn test_bulk_get_users_drops_malformed_ids() {
    let app = app(test_state().await);

    let (token_a, _) = register_test_user(&app, "User A", "a@example.com", "password123").await;
    let (token_b, _) = register_test_user(&app, "User B", "b@example.com", "password123").await;

    let id_a = me_id(&app, &token_a).await;
    let id_b = me_id(&app, &token_b).await;

    let json = bulk_users(&app, &token_a, &format!("{id_a},abc,{id_b}")).await;
    let data = json["data"].as_array().unwrap();
    assert_eq!(data.len(), 2, "malformed segment must be dropped silently");

    let mut ids: Vec<i64> = data.iter().map(|u| u["id"].as_i64().unwrap()).collect();
    ids.sort_unstable();
    let mut expected = vec![id_a, id_b];
    expected.sort_unstable();
    assert_eq!(ids, expected);
}

#[tokio::test]
async fn test_bulk_get_users_empty_ids() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "User A", "a@example.com", "password123").await;

    let json = bulk_users(&app, &token, "").await;
    assert_eq!(json["data"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn test_bulk_get_users_rejects_oversized_ids() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "User A", "a@example.com", "password123").await;

    // All-malformed segments used to bypass the entry cap and force a full
    // split/parse of the raw string; the byte cap must reject it up front.
    let ids = vec!["abc"; 2000].join(",");
    assert!(ids.len() > 2048);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/users?ids={ids}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

// ─── Recipe access-since (issue #14) ────────────────────────────────────

/// Helper: create a minimal recipe as `token` and return the full response.
async fn create_test_recipe(app: &axum::Router, token: &str, name: &str) -> Value {
    create_test_recipe_with_work_minutes(app, token, name, None).await
}

/// Helper: like [`create_test_recipe`], but with an explicit `workMinutes`.
async fn create_test_recipe_with_work_minutes(
    app: &axum::Router,
    token: &str,
    name: &str,
    work_minutes: Option<i32>,
) -> Value {
    let payload = serde_json::json!({
        "name": name,
        "tags": [],
        "source": null,
        "time": null,
        "workMinutes": work_minutes,
        "overallMinutes": null,
        "sizeNumber": null,
        "sizeText": null,
        "notes": [],
        "mainImage": null,
        "images": [],
        "sections": []
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/recipes")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK, "recipe creation failed");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

/// Helper: GET `/recipes/:id` as `token` and return the body.
async fn get_recipe_json(app: &axum::Router, token: &str, id: i64) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/recipes/{id}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK, "GET recipe failed");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

/// Helper: add a (recipe, user) membership row to `recipe_editors` or
/// `recipe_viewers` using the table's default `added_at`.
async fn add_recipe_member(state: &AppState, table: &str, recipe_id: i64, user_id: i64) {
    let mut conn = state.pool.get().await.unwrap();
    conn.batch_execute(&format!(
        "INSERT INTO {table} (recipe_id, user_id) VALUES ({recipe_id}, {user_id})"
    ))
    .await
    .unwrap();
}

/// The owner's access starts when the recipe was created — `myAccessSince`
/// must equal `createdAt`, both on the full object and the list preview.
#[tokio::test]
async fn test_recipe_my_access_since_owner() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;

    let recipe = create_test_recipe(&app, &token, "Owner Recipe").await;
    let recipe_id = recipe["id"].as_i64().unwrap();
    assert_eq!(
        recipe["myAccessSince"], recipe["createdAt"],
        "owner's myAccessSince must be createdAt"
    );

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/recipes")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let list: Value = serde_json::from_slice(&body).unwrap();

    let preview = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"].as_i64() == Some(recipe_id))
        .expect("recipe must be in the owner's list");
    assert_eq!(
        preview["myAccessSince"], preview["createdAt"],
        "owner's preview myAccessSince must be createdAt"
    );
}

/// Editors and viewers get the join-table `added_at`; the full fetch and the
/// list preview must both expose it.
#[tokio::test]
async fn test_recipe_my_access_since_shared() {
    let state = test_state().await;
    let app = app(state.clone());

    let (owner_token, _) =
        register_test_user(&app, "Owner", "owner@example.com", "password123").await;
    let (editor_token, _) =
        register_test_user(&app, "Editor", "editor@example.com", "password123").await;
    let (viewer_token, _) =
        register_test_user(&app, "Viewer", "viewer@example.com", "password123").await;

    let recipe = create_test_recipe(&app, &owner_token, "Shared Recipe").await;
    let recipe_id = recipe["id"].as_i64().unwrap();

    let editor_id = me_id(&app, &editor_token).await;
    let viewer_id = me_id(&app, &viewer_token).await;
    add_recipe_member(&state, "recipe_editors", recipe_id, editor_id).await;
    add_recipe_member(&state, "recipe_viewers", recipe_id, viewer_id).await;

    for token in [&editor_token, &viewer_token] {
        let json = get_recipe_json(&app, token, recipe_id).await;
        let since = json["myAccessSince"]
            .as_str()
            .expect("myAccessSince must be set for shared users");
        assert!(!since.is_empty());

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/recipes")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let list: Value = serde_json::from_slice(&body).unwrap();

        let preview = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"].as_i64() == Some(recipe_id))
            .expect("shared recipe must appear in the user's list");
        assert_eq!(
            preview["myAccessSince"].as_str(),
            Some(since),
            "list preview must expose the same myAccessSince as the full fetch"
        );
    }
}

/// `sort.field = "accessSince"` is accepted and preserves the usual
/// visibility-scoped result set.
#[tokio::test]
async fn test_recipe_search_sort_by_access_since() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;

    let first = create_test_recipe(&app, &token, "First Recipe").await;
    let second = create_test_recipe(&app, &token, "Second Recipe").await;

    let payload = serde_json::json!({
        "sort": { "field": "accessSince", "order": "desc" }
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/recipes/search")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();

    let ids: Vec<i64> = json["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_i64().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            second["id"].as_i64().unwrap(),
            first["id"].as_i64().unwrap(),
        ],
        "descending access_since must list the most recently created recipe first"
    );
}

/// Misspelled / unknown `sort.field` values must be rejected with 422 instead
/// of silently falling back to id ordering (the old behaviour).
#[tokio::test]
async fn test_recipe_search_rejects_unknown_sort_field() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;
    create_test_recipe(&app, &token, "First Recipe").await;

    for field in ["worktime", "totaltime", "access_since", "bogus"] {
        let payload = serde_json::json!({
            "sort": { "field": field, "order": "asc" }
        });

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/recipes/search")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "sort.field = {field:?} must be rejected rather than falling back to id order"
        );

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"]["code"], "UNPROCESSABLE");
        let message = json["error"]["message"].as_str().unwrap();
        assert!(
            message.contains(field),
            "error message must name the offending field, got: {message}"
        );
        assert!(
            message.contains("workTime"),
            "error message must list the accepted fields, got: {message}"
        );
    }
}

/// Ties on the primary sort field fall back to id ordering, while rows with
/// distinct values still sort by the requested field: three recipes share
/// `workMinutes = 10`, a faster one is created last and a slower one after it.
#[tokio::test]
async fn test_recipe_search_sort_ties_break_by_id() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;

    let mut ties = Vec::new();
    for name in ["Tie A", "Tie B", "Tie C"] {
        let recipe = create_test_recipe_with_work_minutes(&app, &token, name, Some(10)).await;
        ties.push(recipe["id"].as_i64().unwrap());
    }
    ties.sort_unstable();

    // The id-highest recipe is the fastest: it must lead a `workTime asc` sort,
    // otherwise the tie-breaker replaced the primary ordering.
    let quick = create_test_recipe_with_work_minutes(&app, &token, "Quick", Some(1)).await;
    let quick_id = quick["id"].as_i64().unwrap();
    let slow = create_test_recipe_with_work_minutes(&app, &token, "Slow", Some(20)).await;
    let slow_id = slow["id"].as_i64().unwrap();
    assert!(quick_id > *ties.last().unwrap());

    // Same request twice: the total order (primary field, then id) must be
    // stable across pages so offset paging neither repeats nor skips rows.
    let page1 = sorted_recipe_ids(&app, &token, "workTime", 1, 2).await;
    let page2 = sorted_recipe_ids(&app, &token, "workTime", 2, 2).await;
    let page3 = sorted_recipe_ids(&app, &token, "workTime", 3, 2).await;

    assert_eq!(
        page1,
        vec![quick_id, ties[0]],
        "fastest recipe first, then the lowest id among the tied ones"
    );
    assert_eq!(
        page2,
        vec![ties[1], ties[2]],
        "tied rows keep ascending id order without repeating page 1"
    );
    assert_eq!(page3, vec![slow_id], "slowest recipe sorts last");

    // Re-running page 1 must yield the identical order.
    assert_eq!(
        sorted_recipe_ids(&app, &token, "workTime", 1, 2).await,
        page1
    );
}

/// Helper: `POST /recipes/search` sorted by `field`, returning just the page's ids.
async fn sorted_recipe_ids(
    app: &axum::Router,
    token: &str,
    field: &str,
    page: i64,
    limit: i64,
) -> Vec<i64> {
    let payload = serde_json::json!({ "sort": { "field": field, "order": "asc" } });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/recipes/search?page={page}&limit={limit}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    json["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_i64().unwrap())
        .collect()
}

// ─── Categories: PUT /categories/order ────────────────────────────────────

/// Helper: create a category via `POST /api/v1/categories` and return the
/// created category JSON (including its `id`).
async fn create_test_category(app: &axum::Router, token: &str, name: &str) -> Value {
    let payload = serde_json::json!({ "name": name, "color": "#ff0000" });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/categories")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "category creation failed"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn test_categories_order_reorders_categories() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let cat1 = create_test_category(&app, &token, "Breakfast").await;
    let cat2 = create_test_category(&app, &token, "Dinner").await;

    // Reorder: Dinner first, Breakfast second
    let payload = serde_json::json!({ "categoryIds": [cat2["id"], cat1["id"]] });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/categories/order")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();

    let ids: Vec<i64> = json["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_i64().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![cat2["id"].as_i64().unwrap(), cat1["id"].as_i64().unwrap(),],
        "reorder response must reflect the requested order"
    );
}

#[tokio::test]
async fn test_categories_order_rejects_too_many_ids() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Test User", "test@example.com", "password123").await;

    // 101 distinct ids — one more than MAX_REORDER_IDS
    let too_many: Vec<i64> = (1..=101).collect();
    let payload = serde_json::json!({ "categoryIds": too_many });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/categories/order")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["error"]["message"], "categoryIds accepts at most 100 entries",
        "over-cap payload must be rejected with a clear message"
    );
}

#[tokio::test]
async fn test_update_category_recipes_rejects_too_many_ids() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let cat = create_test_category(&app, &token, "Breakfast").await;
    let cat_id = cat["id"].as_i64().unwrap();

    // 501 distinct ids — one more than MAX_RECIPE_IDS
    let too_many: Vec<i64> = (1..=501).collect();
    let payload = serde_json::json!({ "recipeIds": too_many });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/categories/{}/recipes", cat_id))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["error"]["message"], "recipeIds accepts at most 500 entries",
        "over-cap payload must be rejected with a clear message"
    );
}

/// `page` is clamped server-side: an absurd page must not overflow the offset
/// computation or trigger an unbounded deep OFFSET scan.
#[tokio::test]
async fn test_listing_clamps_absurd_page() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Test User", "test@example.com", "password123").await;
    create_test_category(&app, &token, "Breakfast").await;

    for uri in [
        "/api/v1/categories?page=9223372036854775807&limit=100",
        "/api/v1/recipes?page=9223372036854775807&limit=100",
        "/api/v1/categories?page=1000000000&limit=100",
        "/api/v1/recipes?page=1000000000&limit=100",
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK, "{uri} must not error");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["data"].as_array().map(Vec::len),
            Some(0),
            "{uri} is past the end of the data and must return an empty page"
        );
    }
}

/// Listing categories must hydrate each category's recipes in one batched
/// query — and keep the per-category position ordering intact.
#[tokio::test]
async fn test_list_categories_hydrates_recipes_per_category() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Test User", "test@example.com", "password123").await;

    let breakfast = create_test_category(&app, &token, "Breakfast").await;
    let dinner = create_test_category(&app, &token, "Dinner").await;
    let breakfast_id = breakfast["id"].as_i64().unwrap();
    let dinner_id = dinner["id"].as_i64().unwrap();

    let r1 = create_test_recipe(&app, &token, "Porridge").await["id"]
        .as_i64()
        .unwrap();
    let r2 = create_test_recipe(&app, &token, "Pancakes").await["id"]
        .as_i64()
        .unwrap();
    let r3 = create_test_recipe(&app, &token, "Stew").await["id"]
        .as_i64()
        .unwrap();

    // Assign in reverse order so the position column (not the id) decides.
    for (category_id, recipe_ids) in [
        (breakfast_id, serde_json::json!([r2, r1])),
        (dinner_id, serde_json::json!([r3])),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/categories/{category_id}/recipes"))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({ "recipeIds": recipe_ids }))
                            .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "recipe assignment failed"
        );
    }

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/categories")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();

    let recipes_of = |id: i64| -> Vec<i64> {
        json["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"].as_i64() == Some(id))
            .unwrap_or_else(|| panic!("category {id} missing from listing"))["recipes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_i64().unwrap())
            .collect()
    };

    assert_eq!(
        recipes_of(breakfast_id),
        vec![r2, r1],
        "recipes must be grouped per category and sorted by position"
    );
    assert_eq!(recipes_of(dinner_id), vec![r3]);
}

/// Filter arrays build one `EXISTS` sub-select (and bind parameter) per value,
/// so they must be capped to keep the statement inside Postgres' limits.
#[tokio::test]
async fn test_recipe_search_rejects_too_many_filter_values() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;

    // 101 values — one more than MAX_FILTER_VALUES.
    let too_many: Vec<i64> = (1..=101).collect();
    let payload = serde_json::json!({ "filters": { "categories": too_many } });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/recipes/search")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["error"]["message"], "categories accepts at most 100 entries",
        "over-cap filter array must be rejected with a clear message"
    );
}

/// Enum filter arrays left-nest one OR per entry; diesel walks that tree
/// recursively, so a huge `accessRights` array would overflow the stack.
#[tokio::test]
async fn test_recipe_search_rejects_too_many_access_rights() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;

    // 101 entries — one more than MAX_FILTER_VALUES and far above the enum cap.
    let too_many: Vec<&str> = (0..101).map(|_| "owner").collect();
    let payload = serde_json::json!({ "filters": { "accessRights": too_many } });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/recipes/search")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["error"]["message"], "accessRights accepts at most 10 entries",
        "over-cap enum filter array must be rejected with a clear message"
    );
}

// ─── Invite-only registration (REGISTRATION_MODE) ──────────────────────

async fn post_register(
    app: &axum::Router,
    email: &str,
    invite_code: Option<&str>,
) -> (StatusCode, Value) {
    let mut payload = serde_json::json!({
        "name": "Invitee",
        "email": email,
        "password": "password123",
    });
    if let Some(code) = invite_code {
        payload["inviteCode"] = Value::from(code);
    }
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/register")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn test_register_invite_mode_requires_valid_unused_code() {
    let state = test_state_with_mode(RegistrationMode::Invite).await;
    let code = {
        let mut conn = state.pool.get().await.unwrap();
        create_codes(&mut conn, 1, None).await.unwrap().remove(0)
    };
    let app = app(state);

    let (status, body) = post_register(&app, "a@example.com", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "INVITE_INVALID");

    let (status, body) = post_register(&app, "a@example.com", Some("ZZZZZZZZZZ")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "INVITE_INVALID");

    // Lower case and whitespace are accepted
    let typed = format!(" {} ", code.to_lowercase());
    let (status, _) = post_register(&app, "a@example.com", Some(&typed)).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = post_register(&app, "b@example.com", Some(&code)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "INVITE_INVALID");
}

// Multi-threaded and spawned, so both requests (argon2 hash included) really
// run in parallel and their transactions overlap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_register_invite_code_concurrent_use_exactly_one_wins() {
    let state = test_state_with_mode(RegistrationMode::Invite).await;
    let code = {
        let mut conn = state.pool.get().await.unwrap();
        create_codes(&mut conn, 1, None).await.unwrap().remove(0)
    };
    let app = app(state);

    let spawn_register = |email: &'static str| {
        let app = app.clone();
        let code = code.clone();
        tokio::spawn(async move { post_register(&app, email, Some(&code)).await.0 })
    };
    let first = spawn_register("one@example.com");
    let second = spawn_register("two@example.com");
    let mut statuses = [first.await.unwrap(), second.await.unwrap()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::FORBIDDEN]);
}

#[tokio::test]
async fn test_register_open_ignores_code_and_closed_rejects() {
    let open = app(test_state_with_mode(RegistrationMode::Open).await);
    let (status, _) = post_register(&open, "open@example.com", Some("WHATEVER")).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = post_register(&open, "open2@example.com", None).await;
    assert_eq!(status, StatusCode::CREATED);

    let closed = app(test_state_with_mode(RegistrationMode::Closed).await);
    let (status, body) = post_register(&closed, "closed@example.com", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "REGISTRATION_CLOSED");
}

#[tokio::test]
async fn test_invite_create_and_list_show_usage() {
    let state = test_state_with_mode(RegistrationMode::Invite).await;
    let codes = {
        let mut conn = state.pool.get().await.unwrap();
        create_codes(&mut conn, 3, Some("Familie")).await.unwrap()
    };
    assert_eq!(codes.len(), 3);
    {
        let mut conn = state.pool.get().await.unwrap();
        let listed = list_codes(&mut conn).await.unwrap();
        assert_eq!(listed.len(), 3);
        assert!(
            listed
                .iter()
                .all(|i| i.used_at.is_none() && i.used_by.is_none())
        );
        assert!(listed.iter().all(|i| i.note.as_deref() == Some("Familie")));
    }

    let pool = state.pool.clone();
    let app = app(state);
    let (status, _) = post_register(&app, "used@example.com", Some(&codes[1])).await;
    assert_eq!(status, StatusCode::CREATED);

    let mut conn = pool.get().await.unwrap();
    let listed = list_codes(&mut conn).await.unwrap();
    let used: Vec<_> = listed.iter().filter(|i| i.used_at.is_some()).collect();
    assert_eq!(used.len(), 1);
    assert_eq!(used[0].code, codes[1]);
    assert_eq!(
        used[0].used_by,
        Some(("Invitee".to_string(), "used@example.com".to_string()))
    );
}

// ─── Search dates, total, ratings, Favoriten (Foodly-FE #475) ──

mod search_ratings {
    use super::*;

    async fn send(
        app: &axum::Router,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let body = body.map_or_else(Body::empty, |json| {
            Body::from(serde_json::to_vec(&json).unwrap())
        });
        let response = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            // Axum's own rejections (e.g. a wrongly typed field) answer in plain
            // text; keep it instead of failing the decode.
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (status, json)
    }

    async fn user_id(state: &AppState, email: &str) -> i64 {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            id: i64,
        }
        let mut conn = state.pool.get().await.unwrap();
        diesel_async::RunQueryDsl::get_result::<Row>(
            diesel::sql_query("SELECT id FROM users WHERE email = $1")
                .bind::<diesel::sql_types::Text, _>(email),
            &mut conn,
        )
        .await
        .unwrap()
        .id
    }

    async fn ids_in_order(state: &AppState, sql: &str) -> Vec<i64> {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            id: i64,
        }
        let mut conn = state.pool.get().await.unwrap();
        diesel_async::RunQueryDsl::load::<Row>(diesel::sql_query(sql), &mut conn)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect()
    }

    async fn exec(state: &AppState, sql: &str) {
        let mut conn = state.pool.get().await.unwrap();
        conn.batch_execute(sql).await.unwrap();
    }

    /// Follows every cursor of a search and returns all ids in order.
    async fn search_all(app: &axum::Router, token: &str, limit: i64, body: Value) -> Vec<i64> {
        let mut ids = vec![];
        let mut page = 1;
        loop {
            let (status, json) = send(
                app,
                "POST",
                &format!("/api/v1/recipes/search?page={page}&limit={limit}"),
                token,
                Some(body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{json}");
            ids.extend(
                json["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["id"].as_i64().unwrap()),
            );
            match json["cursor"].as_str() {
                Some(c) => page = c.parse().unwrap(),
                None => return ids,
            }
        }
    }

    #[tokio::test]
    async fn date_sorts_page_through_every_recipe_once() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let uid = user_id(&state, "a@example.com").await;
        // 150 recipes with many equal timestamps, so the id tie-breaker matters.
        exec(
            &state,
            &format!(
                "INSERT INTO recipes (owner_id, name, created_at, updated_at) \
                 SELECT {uid}, 'R' || g, \
                        timestamptz '2026-01-01' + (g % 37) * interval '1 minute', \
                        timestamptz '2026-06-01' - (g % 23) * interval '1 minute' \
                 FROM generate_series(1, 150) g"
            ),
        )
        .await;

        for (field, column) in [
            ("createdAt", "created_at"),
            ("created_at", "created_at"),
            ("updatedAt", "updated_at"),
            ("updated_at", "updated_at"),
        ] {
            for order in ["desc", "asc"] {
                let got = search_all(
                    &app,
                    &token,
                    100,
                    serde_json::json!({ "sort": { "field": field, "order": order } }),
                )
                .await;
                let expected = ids_in_order(
                    &state,
                    &format!("SELECT id FROM recipes ORDER BY {column} {order}, id ASC"),
                )
                .await;
                assert_eq!(got.len(), 150);
                assert_eq!(got, expected, "{field} {order}");
            }
        }

        let (status, json) = send(
            &app,
            "POST",
            "/api/v1/recipes/search",
            &token,
            Some(serde_json::json!({ "sort": { "field": "modified", "order": "desc" } })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let message = json.to_string();
        assert!(
            message.contains("createdAt") && message.contains("updatedAt"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn total_counts_all_matches_with_the_same_filters() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token_a, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let (token_b, _) = register_test_user(&app, "B", "b@example.com", "password123").await;
        let uid_a = user_id(&state, "a@example.com").await;

        let mut own = vec![];
        for name in ["One", "Two", "Three"] {
            own.push(
                create_test_recipe(&app, &token_a, name).await["id"]
                    .as_i64()
                    .unwrap(),
            );
        }
        let shared = create_test_recipe(&app, &token_b, "Shared").await["id"]
            .as_i64()
            .unwrap();
        create_test_recipe(&app, &token_b, "Hidden").await;
        add_recipe_member(&state, "recipe_viewers", shared, uid_a).await;
        exec(
            &state,
            &format!(
                "INSERT INTO tags (id) VALUES ('Suppe') ON CONFLICT DO NOTHING; \
                 INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES \
                 ({}, 'Suppe', 0), ({shared}, 'Suppe', 0)",
                own[0]
            ),
        )
        .await;

        let total = |body: Value| {
            let app = app.clone();
            let token = token_a.clone();
            async move {
                let (status, json) = send(
                    &app,
                    "POST",
                    "/api/v1/recipes/search?limit=1",
                    &token,
                    Some(body),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{json}");
                assert_eq!(json["data"].as_array().unwrap().len(), 1);
                json["total"].as_i64().unwrap()
            }
        };
        assert_eq!(total(serde_json::json!({})).await, 4);
        assert_eq!(
            total(serde_json::json!({ "filters": { "accessRights": ["owner"] } })).await,
            3
        );
        assert_eq!(
            total(serde_json::json!({ "filters": { "tags": ["Suppe"] } })).await,
            2
        );
        assert_eq!(
            total(
                serde_json::json!({ "filters": { "tags": ["Suppe"], "accessRights": ["owner"] } })
            )
            .await,
            1
        );

        // A page past the end still reports the total.
        let (_, json) = send(
            &app,
            "POST",
            "/api/v1/recipes/search?page=9&limit=1",
            &token_a,
            None,
        )
        .await;
        assert_eq!(json["data"].as_array().unwrap().len(), 0);
        assert_eq!(json["total"], 4);
    }

    #[tokio::test]
    async fn ratings_set_change_delete_and_access() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = register_test_user(&app, "O", "o@example.com", "password123").await;
        let (viewer, _) = register_test_user(&app, "V", "v@example.com", "password123").await;
        let (stranger, _) = register_test_user(&app, "S", "s@example.com", "password123").await;
        let owner_id = user_id(&state, "o@example.com").await;
        let viewer_id = user_id(&state, "v@example.com").await;

        let recipe = create_test_recipe(&app, &owner, "Rated").await;
        let id = recipe["id"].as_i64().unwrap();
        add_recipe_member(&state, "recipe_viewers", id, viewer_id).await;
        let uri = format!("/api/v1/recipes/{id}/ratings/me");

        let (status, json) = send(
            &app,
            "PUT",
            &uri,
            &owner,
            Some(serde_json::json!({ "rating": 4 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json, serde_json::json!({ "user": owner_id, "rating": 4.0 }));
        let (status, json) = send(
            &app,
            "PUT",
            &uri,
            &owner,
            Some(serde_json::json!({ "rating": 4.25 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json,
            serde_json::json!({ "user": owner_id, "rating": 4.25 })
        );
        let detail = get_recipe_json(&app, &owner, id).await;
        assert_eq!(
            detail["rating"],
            serde_json::json!([{ "user": owner_id, "rating": 4.25 }])
        );
        let (status, _) = send(
            &app,
            "PUT",
            &uri,
            &owner,
            Some(serde_json::json!({ "rating": 5 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            &app,
            "PUT",
            &uri,
            &viewer,
            Some(serde_json::json!({ "rating": 2 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "viewers may rate");

        let expected = serde_json::json!([
            { "user": owner_id, "rating": 5.0 },
            { "user": viewer_id, "rating": 2.0 },
        ]);
        let detail = get_recipe_json(&app, &owner, id).await;
        assert_eq!(detail["rating"], expected);
        assert_eq!(
            detail["updatedAt"], recipe["updatedAt"],
            "rating must not touch updatedAt"
        );
        let (_, list) = send(&app, "POST", "/api/v1/recipes/search", &viewer, None).await;
        assert_eq!(list["data"][0]["rating"], expected);
        let (status, _) = send(
            &app,
            "PUT",
            &uri,
            &owner,
            Some(serde_json::json!({ "rating": 1 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "lower bound");
        let (status, _) = send(
            &app,
            "PUT",
            &uri,
            &owner,
            Some(serde_json::json!({ "rating": 1.75 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, list) = send(&app, "POST", "/api/v1/recipes/search", &viewer, None).await;
        assert_eq!(
            list["data"][0]["rating"],
            serde_json::json!([
                { "user": owner_id, "rating": 1.75 },
                { "user": viewer_id, "rating": 2.0 },
            ]),
            "previews carry quarter ratings too"
        );

        let (status, json) = send(&app, "DELETE", &uri, &owner, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(json, Value::Null);
        let (status, _) = send(&app, "DELETE", &uri, &owner, None).await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "deleting a missing rating is fine"
        );
        let detail = get_recipe_json(&app, &viewer, id).await;
        assert_eq!(
            detail["rating"],
            serde_json::json!([{ "user": viewer_id, "rating": 2.0 }])
        );

        for rating in [
            serde_json::json!(0),
            serde_json::json!(6),
            serde_json::json!(-1),
            serde_json::json!(70000),
            serde_json::json!(4.3),
            serde_json::json!(0.75),
            serde_json::json!(5.25),
            serde_json::json!(4.125),
            serde_json::json!("4,25"),
            serde_json::json!("4.25"),
            Value::Null,
        ] {
            let (status, _) = send(
                &app,
                "PUT",
                &uri,
                &owner,
                Some(serde_json::json!({ "rating": rating })),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "rating {rating}");
        }
        let detail = get_recipe_json(&app, &viewer, id).await;
        assert_eq!(
            detail["rating"],
            serde_json::json!([{ "user": viewer_id, "rating": 2.0 }]),
            "rejected ratings change nothing"
        );
        let (status, _) = send(
            &app,
            "PUT",
            &uri,
            &stranger,
            Some(serde_json::json!({ "rating": 3 })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(&app, "DELETE", &uri, &stranger, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(
            &app,
            "PUT",
            "/api/v1/recipes/999999/ratings/me",
            &owner,
            Some(serde_json::json!({ "rating": 3 })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            &app,
            "DELETE",
            "/api/v1/recipes/999999/ratings/me",
            &owner,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Access is checked before the value: 404 / 403 win over 422.
        let (status, _) = send(
            &app,
            "PUT",
            "/api/v1/recipes/999999/ratings/me",
            &owner,
            Some(serde_json::json!({ "rating": 0 })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            &app,
            "PUT",
            &uri,
            &stranger,
            Some(serde_json::json!({ "rating": 0 })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn rating_sort_keeps_unrated_last_in_both_directions() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        register_test_user(&app, "B", "b@example.com", "password123").await;
        let a = user_id(&state, "a@example.com").await;
        let b = user_id(&state, "b@example.com").await;

        let mut r = vec![];
        for name in ["r0", "r1", "r2", "r3", "r4"] {
            r.push(
                create_test_recipe(&app, &token, name).await["id"]
                    .as_i64()
                    .unwrap(),
            );
        }
        // Averages: r0 = 4.25, r1 = 4 (5, 3), r2 = 2, r3 and r4 unrated.
        // r0 and r1 differ by one quarter only.
        exec(
            &state,
            &format!(
                "INSERT INTO user_ratings (recipe_id, user_id, rating_quarters) VALUES \
                 ({r0}, {a}, 17), ({r1}, {a}, 20), ({r1}, {b}, 12), ({r2}, {b}, 8)",
                r0 = r[0],
                r1 = r[1],
                r2 = r[2]
            ),
        )
        .await;

        let desc = search_all(
            &app,
            &token,
            2,
            serde_json::json!({ "sort": { "field": "rating", "order": "desc" } }),
        )
        .await;
        assert_eq!(desc, vec![r[0], r[1], r[2], r[3], r[4]]);
        let asc = search_all(
            &app,
            &token,
            2,
            serde_json::json!({ "sort": { "field": "rating", "order": "asc" } }),
        )
        .await;
        assert_eq!(asc, vec![r[2], r[1], r[0], r[3], r[4]]);
    }

    /// Migration 016 on a database still in the pre-016 shape (whole-star
    /// `rating` column, 1–5 check): values survive exactly and a further
    /// startup leaves them alone.
    #[tokio::test]
    async fn rating_quarters_migration_keeps_existing_ratings() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        register_test_user(&app, "B", "b@example.com", "password123").await;
        let a = user_id(&state, "a@example.com").await;
        let b = user_id(&state, "b@example.com").await;
        let id = create_test_recipe(&app, &token, "Old").await["id"]
            .as_i64()
            .unwrap();

        // The rollback documented in 016 turns the schema back into the pre-016 one.
        exec(
            &state,
            &format!(
                "ALTER TABLE user_ratings DROP CONSTRAINT user_ratings_rating_quarters_check; \
                 ALTER TABLE user_ratings RENAME COLUMN rating_quarters TO rating; \
                 ALTER TABLE user_ratings ADD CONSTRAINT user_ratings_rating_check \
                     CHECK (rating >= 1 AND rating <= 5); \
                 INSERT INTO user_ratings (recipe_id, user_id, rating) VALUES ({id}, {a}, 1), ({id}, {b}, 5);"
            ),
        )
        .await;

        let expected = serde_json::json!([
            { "user": a, "rating": 1.0 },
            { "user": b, "rating": 5.0 },
        ]);
        for _ in 0..2 {
            foodly_backend::db::run_migrations(&state.pool)
                .await
                .unwrap();
            let detail = get_recipe_json(&app, &token, id).await;
            assert_eq!(detail["rating"], expected);
        }

        let mut conn = state.pool.get().await.unwrap();
        let out_of_range = conn
            .batch_execute(&format!(
                "UPDATE user_ratings SET rating_quarters = 21 WHERE recipe_id = {id}"
            ))
            .await;
        assert!(out_of_range.is_err(), "check constraint 4–20 is in place");
    }

    #[tokio::test]
    async fn register_creates_favoriten() {
        let app = app(test_state().await);
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let (status, json) = send(&app, "GET", "/api/v1/categories", &token, None).await;
        assert_eq!(status, StatusCode::OK);
        let cats = json["data"].as_array().unwrap();
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0]["name"], "Favoriten");
        assert_eq!(cats[0]["color"], "#e11d48");
        assert_eq!(cats[0]["order"], 0);
        assert_eq!(cats[0]["recipes"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn favoriten_migration_runs_once_for_users_without_categories() {
        let state = test_state().await;
        exec(
            &state,
            "INSERT INTO users (name, email, password_hash) VALUES \
             ('Empty', 'empty@example.com', 'x'), ('Has', 'has@example.com', 'x'); \
             INSERT INTO user_categories (user_id, name, sort_order, color) \
             SELECT id, 'Eigene', 0, '#000000' FROM users WHERE email = 'has@example.com'; \
             DELETE FROM data_migrations WHERE name = '008_default_favorites';",
        )
        .await;
        let categories = |email: &'static str| {
            let state = state.clone();
            async move {
                #[derive(diesel::QueryableByName)]
                struct Row {
                    #[diesel(sql_type = diesel::sql_types::Text)]
                    name: String,
                }
                let mut conn = state.pool.get().await.unwrap();
                diesel_async::RunQueryDsl::load::<Row>(
                    diesel::sql_query(
                        "SELECT c.name FROM user_categories c JOIN users u ON u.id = c.user_id \
                         WHERE u.email = $1 ORDER BY c.id",
                    )
                    .bind::<diesel::sql_types::Text, _>(email),
                    &mut conn,
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.name)
                .collect::<Vec<_>>()
            }
        };

        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        assert_eq!(categories("empty@example.com").await, ["Favoriten"]);
        assert_eq!(categories("has@example.com").await, ["Eigene"]);

        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        assert_eq!(categories("empty@example.com").await, ["Favoriten"]);
        assert_eq!(categories("has@example.com").await, ["Eigene"]);

        // A deleted Favoriten does not come back on the next startup.
        exec(
            &state,
            "DELETE FROM user_categories WHERE name = 'Favoriten'",
        )
        .await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        assert!(categories("empty@example.com").await.is_empty());
    }
}

/// Foodly-FE #477: private notes, comments and the user's own units.
mod notes_comments_units {
    use super::*;

    async fn send(
        app: &axum::Router,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let body = body.map_or_else(Body::empty, |json| {
            Body::from(serde_json::to_vec(&json).unwrap())
        });
        let response = app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, json)
    }

    /// Owner, a viewer, a second viewer and an outsider on one recipe.
    struct Fixture {
        state: AppState,
        app: axum::Router,
        owner: String,
        viewer: String,
        viewer2: String,
        outsider: String,
        recipe_id: i64,
    }

    async fn fixture() -> Fixture {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) =
            register_test_user(&app, "Owner", "owner@example.com", "password123").await;
        let (viewer, _) =
            register_test_user(&app, "Viewer", "viewer@example.com", "password123").await;
        let (viewer2, _) =
            register_test_user(&app, "Viewer2", "viewer2@example.com", "password123").await;
        let (outsider, _) =
            register_test_user(&app, "Outsider", "outsider@example.com", "password123").await;
        let recipe_id = create_test_recipe(&app, &owner, "Shared")
            .await
            .get("id")
            .and_then(Value::as_i64)
            .unwrap();
        for token in [&viewer, &viewer2] {
            let id = me_id(&app, token).await;
            add_recipe_member(&state, "recipe_viewers", recipe_id, id).await;
        }
        Fixture {
            state,
            app,
            owner,
            viewer,
            viewer2,
            outsider,
            recipe_id,
        }
    }

    #[tokio::test]
    async fn test_note_lifecycle_and_privacy() {
        let f = fixture().await;
        let uri = format!("/api/v1/recipes/{}/notes/me", f.recipe_id);
        let updated_before =
            get_recipe_json(&f.app, &f.owner, f.recipe_id).await["updatedAt"].clone();

        let (status, empty) = send(&f.app, "GET", &uri, &f.owner, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(empty, serde_json::json!({ "text": "", "updatedAt": null }));

        let (status, note) = send(
            &f.app,
            "PUT",
            &uri,
            &f.owner,
            Some(serde_json::json!({ "text": "  mehr Salz  " })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(note["text"], "mehr Salz");
        assert!(note["updatedAt"].is_string());

        let (_, note) = send(
            &f.app,
            "PUT",
            &uri,
            &f.owner,
            Some(serde_json::json!({ "text": "weniger Salz" })),
        )
        .await;
        assert_eq!(note["text"], "weniger Salz");
        let (_, note) = send(&f.app, "GET", &uri, &f.owner, None).await;
        assert_eq!(note["text"], "weniger Salz");

        // A note is private: the viewer sees (and writes) only their own.
        let (status, other) = send(&f.app, "GET", &uri, &f.viewer, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(other["text"], "");
        send(
            &f.app,
            "PUT",
            &uri,
            &f.viewer,
            Some(serde_json::json!({ "text": "meins" })),
        )
        .await;
        let (_, note) = send(&f.app, "GET", &uri, &f.owner, None).await;
        assert_eq!(note["text"], "weniger Salz");

        // Notes do not touch the recipe's updatedAt.
        assert_eq!(
            get_recipe_json(&f.app, &f.owner, f.recipe_id).await["updatedAt"],
            updated_before
        );

        let (status, cleared) = send(
            &f.app,
            "PUT",
            &uri,
            &f.owner,
            Some(serde_json::json!({ "text": "   " })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            cleared,
            serde_json::json!({ "text": "", "updatedAt": null })
        );
        let (_, note) = send(&f.app, "GET", &uri, &f.owner, None).await;
        assert_eq!(note["updatedAt"], Value::Null);

        let (status, _) = send(&f.app, "GET", &uri, &f.outsider, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(
            &f.app,
            "PUT",
            &uri,
            &f.outsider,
            Some(serde_json::json!({ "text": "x" })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(
            &f.app,
            "GET",
            "/api/v1/recipes/999999/notes/me",
            &f.owner,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = send(
            &f.app,
            "PUT",
            &uri,
            &f.owner,
            Some(serde_json::json!({ "text": "ä".repeat(5001) })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = send(
            &f.app,
            "PUT",
            &uri,
            &f.owner,
            Some(serde_json::json!({ "text": "ä".repeat(5000) })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_comments_pagination_permissions_and_cascade() {
        let f = fixture().await;
        let uri = format!("/api/v1/recipes/{}/comments", f.recipe_id);

        // A viewer may write; 25 comments span two pages of 20.
        let mut ids = Vec::new();
        for i in 0..25 {
            let token = if i % 2 == 0 { &f.viewer } else { &f.owner };
            let (status, c) = send(
                &f.app,
                "POST",
                &uri,
                token,
                Some(serde_json::json!({ "text": format!(" c{i} ") })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(c["text"], format!("c{i}"));
            assert!(c["createdAt"].is_string());
            ids.push(c["id"].as_i64().unwrap());
        }
        let viewer_id = me_id(&f.app, &f.viewer).await;

        let (status, first) = send(&f.app, "GET", &uri, &f.viewer2, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first["data"].as_array().unwrap().len(), 20);
        assert_eq!(first["data"][0]["text"], "c0");
        assert_eq!(first["data"][0]["user"], viewer_id);
        assert_eq!(first["cursor"], "2");
        let (_, second) = send(&f.app, "GET", &format!("{uri}?page=2"), &f.viewer2, None).await;
        let texts: Vec<&str> = second["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, ["c20", "c21", "c22", "c23", "c24"]);
        assert_eq!(second["cursor"], Value::Null);
        let (_, small) = send(
            &f.app,
            "GET",
            &format!("{uri}?limit=5&page=5"),
            &f.owner,
            None,
        )
        .await;
        assert_eq!(small["data"].as_array().unwrap().len(), 5);
        assert_eq!(small["cursor"], Value::Null);

        for text in [String::new(), "   ".to_string(), "x".repeat(2001)] {
            let (status, _) = send(
                &f.app,
                "POST",
                &uri,
                &f.viewer,
                Some(serde_json::json!({ "text": text })),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let (status, _) = send(
            &f.app,
            "POST",
            &uri,
            &f.viewer,
            Some(serde_json::json!({ "text": "x".repeat(2000) })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, _) = send(&f.app, "GET", &uri, &f.outsider, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(
            &f.app,
            "POST",
            &uri,
            &f.outsider,
            Some(serde_json::json!({ "text": "hi" })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // ids[0] is the viewer's: another viewer may not delete it, the author and the owner may.
        let (status, _) = send(
            &f.app,
            "DELETE",
            &format!("{uri}/{}", ids[0]),
            &f.viewer2,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(
            &f.app,
            "DELETE",
            &format!("{uri}/{}", ids[0]),
            &f.viewer,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = send(
            &f.app,
            "DELETE",
            &format!("{uri}/{}", ids[2]),
            &f.owner,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = send(
            &f.app,
            "DELETE",
            &format!("{uri}/{}", ids[0]),
            &f.owner,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A comment id from another recipe is a 404 on this one.
        let other = create_test_recipe(&f.app, &f.owner, "Other").await["id"]
            .as_i64()
            .unwrap();
        let (status, _) = send(
            &f.app,
            "DELETE",
            &format!("/api/v1/recipes/{other}/comments/{}", ids[1]),
            &f.owner,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Deleting the recipe removes its comments and notes.
        send(
            &f.app,
            "PUT",
            &format!("/api/v1/recipes/{}/notes/me", f.recipe_id),
            &f.viewer,
            Some(serde_json::json!({ "text": "n" })),
        )
        .await;
        let (status, _) = send(
            &f.app,
            "DELETE",
            &format!("/api/v1/recipes/{}", f.recipe_id),
            &f.owner,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let mut conn = f.state.pool.get().await.unwrap();
        let counts: Vec<(i64, i64)> = diesel_async::RunQueryDsl::load(
            diesel::sql_query(format!(
                "SELECT (SELECT count(*) FROM recipe_comments WHERE recipe_id = {0}) AS c, \
                 (SELECT count(*) FROM recipe_notes WHERE recipe_id = {0}) AS n",
                f.recipe_id
            ))
            .into_boxed::<diesel::pg::Pg>(),
            &mut conn,
        )
        .await
        .map(|rows: Vec<CountRow>| rows.into_iter().map(|r| (r.c, r.n)).collect())
        .unwrap();
        assert_eq!(counts, [(0, 0)]);
    }

    #[derive(diesel::QueryableByName)]
    struct CountRow {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        c: i64,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        n: i64,
    }

    async fn create_recipe_with_units(
        app: &axum::Router,
        token: &str,
        units: &[Option<&str>],
    ) -> i64 {
        let ingredients: Vec<Value> = units
            .iter()
            .map(|u| serde_json::json!({ "ingredient": null, "text": "x", "amount": "1", "amountPrefix": null, "unit": u }))
            .collect();
        let payload = serde_json::json!({
            "name": "Units", "tags": [], "source": null, "time": null, "workMinutes": null,
            "overallMinutes": null, "sizeNumber": null, "sizeText": null, "notes": [],
            "mainImage": null, "images": [],
            "sections": [{ "name": null, "ingredients": ingredients, "steps": [] }]
        });
        let (status, recipe) = send(app, "POST", "/api/v1/recipes", token, Some(payload)).await;
        assert_eq!(status, StatusCode::OK);
        recipe["id"].as_i64().unwrap()
    }

    #[tokio::test]
    async fn test_my_units_only_own_recipes_distinct_sorted() {
        let f = fixture().await;
        create_recipe_with_units(
            &f.app,
            &f.owner,
            &[Some("g"), Some("EL"), None, Some(""), Some("  ")],
        )
        .await;
        create_recipe_with_units(&f.app, &f.owner, &[Some("g "), Some("Prise"), Some("el")]).await;
        // A recipe shared *with* the owner must not contribute.
        let foreign = create_recipe_with_units(&f.app, &f.viewer, &[Some("Bund")]).await;
        let owner_id = me_id(&f.app, &f.owner).await;
        add_recipe_member(&f.state, "recipe_editors", foreign, owner_id).await;

        let (status, units) = send(&f.app, "GET", "/api/v1/users/me/units", &f.owner, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            units,
            serde_json::json!({ "data": ["EL", "el", "g", "Prise"] })
        );

        let (_, units) = send(&f.app, "GET", "/api/v1/users/me/units", &f.outsider, None).await;
        assert_eq!(units, serde_json::json!({ "data": [] }));
    }
}

/// Foodly-FE #477: page and image fetch for the URL import, against a local
/// test server (allowed via the policy's allowlist; every other private
/// address stays blocked).
mod url_import {
    use super::*;
    use axum::response::{IntoResponse, Redirect};
    use axum::routing::get;
    use foodly_backend::services::fetch::FetchPolicy;

    const PAGE: &str = "<html><head><script type=\"application/ld+json\">{}</script></head></html>";

    async fn start_target() -> String {
        let big = "x".repeat(5 * 1024 * 1024 + 1);
        let target = axum::Router::new()
            .route(
                "/recipe",
                get(|| async { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], PAGE) }),
            )
            .route("/hop", get(|| async { Redirect::temporary("/recipe") }))
            .route("/loop", get(|| async { Redirect::temporary("/loop") }))
            .route(
                "/chain/{n}",
                get(
                    |axum::extract::Path(n): axum::extract::Path<u32>| async move {
                        if n == 0 {
                            Redirect::temporary("/recipe")
                        } else {
                            Redirect::temporary(&format!("/chain/{}", n - 1))
                        }
                    },
                ),
            )
            .route(
                "/to-ftp",
                get(|| async { Redirect::temporary("ftp://example.com/x") }),
            )
            .route(
                "/huge.png",
                get(|| async {
                    let mut bytes = test_png(b"");
                    bytes.resize(8 * 1024 * 1024 + 1, 0);
                    ([(header::CONTENT_TYPE, "image/png")], bytes)
                }),
            )
            .route(
                "/to-metadata",
                get(|| async { Redirect::temporary("http://169.254.169.254/latest/meta-data") }),
            )
            .route(
                "/to-private",
                get(|| async { Redirect::temporary("http://10.0.0.1/") }),
            )
            .route(
                "/big",
                get(move || async move { ([(header::CONTENT_TYPE, "text/html")], big) }),
            )
            .route(
                "/text",
                get(|| async { ([(header::CONTENT_TYPE, "text/plain")], "hi") }),
            )
            .route(
                "/missing",
                get(|| async { StatusCode::NOT_FOUND.into_response() }),
            )
            .route(
                "/image.png",
                get(|| async { ([(header::CONTENT_TYPE, "image/png")], test_png(b"import")) }),
            )
            .route(
                "/fake.png",
                get(|| async { ([(header::CONTENT_TYPE, "image/png")], "<html></html>") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, target).await.unwrap() });
        format!("http://{addr}")
    }

    async fn setup(allow_local: bool) -> (axum::Router, String) {
        let mut state = test_state().await;
        if allow_local {
            state.fetch_policy = FetchPolicy {
                allowed_private: vec!["127.0.0.1".parse().unwrap()].into(),
            };
        }
        let app = app(state);
        let (token, _) =
            register_test_user(&app, "Importer", "import@example.com", "password123").await;
        (app, token)
    }

    async fn post_import(
        app: &axum::Router,
        token: &str,
        kind: &str,
        url: &str,
    ) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/import/{kind}"))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::json!({ "url": url }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn code(body: &Value) -> &str {
        body["error"]["code"].as_str().unwrap_or("")
    }

    #[tokio::test]
    async fn test_import_page_fetches_html_and_follows_redirects() {
        let base = start_target().await;
        let (app, token) = setup(true).await;

        let (status, body) = post_import(&app, &token, "page", &format!("{base}/recipe")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["html"], PAGE);
        assert_eq!(body["url"], format!("{base}/recipe"));

        let (status, body) = post_import(&app, &token, "page", &format!("{base}/hop")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["url"], format!("{base}/recipe"));

        // /chain/4 → … → /chain/0 → /recipe: exactly 5 redirects still pass, 6 fail.
        let (status, _) = post_import(&app, &token, "page", &format!("{base}/chain/4")).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = post_import(&app, &token, "page", &format!("{base}/chain/5")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(code(&body), "IMPORT_FETCH_FAILED");
    }

    #[tokio::test]
    async fn test_import_page_blocks_private_addresses_and_redirects_to_them() {
        let base = start_target().await;
        let (app, token) = setup(true).await;
        for url in [
            "http://10.0.0.1/".to_string(),
            "http://169.254.169.254/latest/meta-data".to_string(),
            "http://[::1]/".to_string(),
            format!("{base}/to-metadata"),
            format!("{base}/to-private"),
        ] {
            let (status, body) = post_import(&app, &token, "page", &url).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}");
            assert_eq!(code(&body), "IMPORT_BLOCKED", "{url}");
        }

        // Without the allowlist, loopback is blocked as well (the default), also
        // behind a host name that resolves to it.
        let (app, token) = setup(false).await;
        let port = base.rsplit(':').next().unwrap();
        for url in [
            "http://127.0.0.1/".to_string(),
            format!("{base}/recipe"),
            format!("http://localhost:{port}/recipe"),
        ] {
            let (status, body) = post_import(&app, &token, "page", &url).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}");
            assert_eq!(code(&body), "IMPORT_BLOCKED", "{url}");
        }
    }

    #[tokio::test]
    async fn test_import_page_errors() {
        let base = start_target().await;
        let (app, token) = setup(true).await;

        for url in ["ftp://example.com/x", "not a url", "file:///etc/passwd"] {
            let (status, body) = post_import(&app, &token, "page", url).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}");
            assert_eq!(code(&body), "IMPORT_URL_INVALID", "{url}");
        }

        let (status, body) = post_import(&app, &token, "page", &format!("{base}/to-ftp")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(code(&body), "IMPORT_URL_INVALID");

        let (status, body) = post_import(&app, &token, "page", &format!("{base}/big")).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(code(&body), "IMPORT_TOO_LARGE");

        for path in ["/missing", "/loop"] {
            let (status, body) = post_import(&app, &token, "page", &format!("{base}{path}")).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
            assert_eq!(code(&body), "IMPORT_FETCH_FAILED", "{path}");
        }

        let (status, body) = post_import(&app, &token, "page", &format!("{base}/text")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(code(&body), "IMPORT_WRONG_TYPE");
    }

    #[tokio::test]
    async fn test_import_image_stores_image_like_upload() {
        let base = start_target().await;
        let (app, token) = setup(true).await;

        let (status, body) = post_import(&app, &token, "image", &format!("{base}/image.png")).await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(body["id"].as_i64().is_some());
        assert_eq!(body["hash"].as_str().unwrap().len(), 64);
        assert_eq!(body["name"], Value::Null);
        // Same bytes again: the existing image, like a repeated upload.
        let (status, again) =
            post_import(&app, &token, "image", &format!("{base}/image.png")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["hash"], body["hash"]);

        let (status, body) = post_import(&app, &token, "image", &format!("{base}/huge.png")).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(code(&body), "IMPORT_TOO_LARGE");

        let (status, _) = post_import(&app, &token, "image", &format!("{base}/fake.png")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, body) = post_import(&app, &token, "image", &format!("{base}/recipe")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(code(&body), "IMPORT_WRONG_TYPE");
        let (status, body) = post_import(&app, &token, "image", "http://10.0.0.1/a.png").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(code(&body), "IMPORT_BLOCKED");
    }

    #[tokio::test]
    async fn test_import_requires_auth() {
        let (app, _) = setup(true).await;
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/import/page")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"url":"https://example.com"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}

// ─── Sharing and groups (Foodly-FE #479) ──────────────────────────────────

mod sharing_groups {
    use super::*;

    /// Sends `method uri` with an optional JSON body as `token`; returns the
    /// status and the parsed body (`Value::Null` when empty).
    async fn send(
        app: &axum::Router,
        token: &str,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(serde_json::to_vec(&b).unwrap()));
        let response = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, json)
    }

    async fn user(app: &axum::Router, name: &str) -> (String, i64) {
        let email = format!("{}@example.com", name.to_lowercase());
        let (token, _) = register_test_user(app, name, &email, "password123").await;
        let id = me_id(app, &token).await;
        (token, id)
    }

    async fn share(
        app: &axum::Router,
        token: &str,
        recipe: i64,
        list: &str,
        ids: &[i64],
    ) -> (StatusCode, Value) {
        send(
            app,
            token,
            "PUT",
            &format!("/api/v1/recipes/{recipe}/{list}"),
            Some(serde_json::json!({ "userIds": ids })),
        )
        .await
    }

    async fn search(app: &axum::Router, token: &str, filters: Value) -> (StatusCode, Vec<Value>) {
        let (status, json) = send(
            app,
            token,
            "POST",
            "/api/v1/recipes/search",
            Some(serde_json::json!({ "filters": filters })),
        )
        .await;
        let data = json["data"].as_array().cloned().unwrap_or_default();
        (status, data)
    }

    fn ids(v: &Value) -> Vec<i64> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_i64().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn owner_sets_editors_and_viewers_exclusively() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, owner_id) = user(&app, "Owner").await;
        let (bob, bob_id) = user(&app, "Bob").await;
        let (_carol, carol_id) = user(&app, "Carol").await;
        let recipe = create_test_recipe(&app, &owner, "Suppe").await["id"]
            .as_i64()
            .unwrap();
        let updated_before = get_recipe_json(&app, &owner, recipe).await["updatedAt"].clone();

        // Duplicates collapse.
        let (status, body) =
            share(&app, &owner, recipe, "viewers", &[bob_id, carol_id, bob_id]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(ids(&body["viewers"]), vec![bob_id, carol_id]);
        assert!(ids(&body["editors"]).is_empty());

        let since = get_recipe_json(&app, &bob, recipe).await["myAccessSince"].clone();
        assert!(since.is_string());

        // Promoting Bob moves him out of viewers and keeps his access date.
        let (status, body) = share(&app, &owner, recipe, "editors", &[bob_id]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids(&body["editors"]), vec![bob_id]);
        assert_eq!(ids(&body["viewers"]), vec![carol_id]);
        let bob_view = get_recipe_json(&app, &bob, recipe).await;
        assert_eq!(bob_view["myAccessSince"], since);
        assert_eq!(ids(&bob_view["editors"]), vec![bob_id]);

        // Re-sending the same list keeps Bob's date; a newcomer gets a fresh one.
        let (dave, dave_id) = user(&app, "Dave").await;
        let (status, body) = share(&app, &owner, recipe, "editors", &[bob_id, dave_id]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids(&body["editors"]), vec![bob_id, dave_id]);
        assert_eq!(
            get_recipe_json(&app, &bob, recipe).await["myAccessSince"],
            since
        );
        let dave_since = get_recipe_json(&app, &dave, recipe).await["myAccessSince"].clone();
        assert!(dave_since.is_string());
        assert_ne!(dave_since, since);

        // Demoting Dave back to viewer keeps his date too.
        let (status, body) = share(&app, &owner, recipe, "viewers", &[carol_id, dave_id]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids(&body["editors"]), vec![bob_id]);
        assert_eq!(ids(&body["viewers"]), vec![carol_id, dave_id]);
        assert_eq!(
            get_recipe_json(&app, &dave, recipe).await["myAccessSince"],
            dave_since
        );

        // Setting viewers without Carol and Dave drops them, Bob stays editor.
        let (status, body) = share(&app, &owner, recipe, "viewers", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids(&body["editors"]), vec![bob_id]);
        assert!(ids(&body["viewers"]).is_empty());

        // Sharing is not a content change.
        let after = get_recipe_json(&app, &owner, recipe).await;
        assert_eq!(after["updatedAt"], updated_before);
        assert_eq!(after["owner"].as_i64(), Some(owner_id));
    }

    #[tokio::test]
    async fn stranger_cannot_share() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (stranger, _) = user(&app, "Stranger").await;
        let recipe = create_test_recipe(&app, &owner, "Kuchen").await["id"]
            .as_i64()
            .unwrap();

        for list in ["editors", "viewers"] {
            let (status, _) = share(&app, &stranger, recipe, list, &[]).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        let (status, _) = share_groups(&app, &stranger, recipe, &[], &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = share(&app, &owner, 999_999, "viewers", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = share(&app, &stranger, 999_999, "viewers", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// The four share lists of a recipe as the owner sees them.
    async fn members(app: &axum::Router, owner: &str, recipe: i64) -> [Vec<i64>; 4] {
        let r = get_recipe_json(app, owner, recipe).await;
        ["editors", "viewers", "editorGroups", "viewerGroups"].map(|k| {
            let mut v = ids(&r[k]);
            v.sort_unstable();
            v
        })
    }

    async fn delete_status(app: &axum::Router, token: &str, recipe: i64) -> StatusCode {
        send(
            app,
            token,
            "DELETE",
            &format!("/api/v1/recipes/{recipe}"),
            None,
        )
        .await
        .0
    }

    /// Foodly-FE #599: editors, directly or through a group, maintain the
    /// share lists fully; deleting and transferring stay with the owner.
    #[tokio::test]
    async fn editors_maintain_share_lists_fully() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (direct, direct_id) = user(&app, "Direct").await;
        let (via_group, via_group_id) = user(&app, "ViaGroup").await;
        let (_x, x_id) = user(&app, "Xaver").await;
        let (_y, y_id) = user(&app, "Yvonne").await;
        let editor_group = create_group(&app, &owner, "Bearbeiter", &[via_group_id]).await;

        for (token, who) in [(&direct, "direct"), (&via_group, "group")] {
            let recipe = create_test_recipe(&app, &owner, "Eintopf").await["id"]
                .as_i64()
                .unwrap();
            share(&app, &owner, recipe, "editors", &[direct_id]).await;
            share_groups(&app, &owner, recipe, &[editor_group], &[]).await;
            let own_group = create_group(&app, token, &format!("Gruppe {who}"), &[x_id]).await;

            // Add people, promote one to editor, demote again, remove.
            let (status, body) = share(&app, token, recipe, "viewers", &[x_id, y_id]).await;
            assert_eq!(status, StatusCode::OK, "{who}: {body}");
            let (status, body) = share(&app, token, recipe, "editors", &[direct_id, y_id]).await;
            assert_eq!(status, StatusCode::OK, "{who}: {body}");
            assert_eq!(ids(&body["editors"]), vec![direct_id, y_id]);
            assert_eq!(ids(&body["viewers"]), vec![x_id]);
            let (status, body) = share(&app, token, recipe, "viewers", &[y_id]).await;
            assert_eq!(status, StatusCode::OK, "{who}: {body}");
            assert_eq!(ids(&body["editors"]), vec![direct_id]);
            assert_eq!(ids(&body["viewers"]), vec![y_id]);

            // Groups: add, change role, remove.
            let (status, body) =
                share_groups(&app, token, recipe, &[editor_group], &[own_group]).await;
            assert_eq!(status, StatusCode::OK, "{who}: {body}");
            let (status, body) =
                share_groups(&app, token, recipe, &[editor_group, own_group], &[]).await;
            assert_eq!(status, StatusCode::OK, "{who}: {body}");
            assert_eq!(ids(&body["editorGroups"]), vec![editor_group, own_group]);
            let (status, body) = share_groups(&app, token, recipe, &[editor_group], &[]).await;
            assert_eq!(status, StatusCode::OK, "{who}: {body}");
            assert!(ids(&body["viewerGroups"]).is_empty());

            // Owner-only actions.
            assert_eq!(
                delete_status(&app, token, recipe).await,
                StatusCode::FORBIDDEN,
                "{who}"
            );
            let (status, _) = transfer(&app, token, recipe, direct_id).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}");
            assert_eq!(
                members(&app, &owner, recipe).await,
                [vec![direct_id], vec![y_id], vec![editor_group], vec![]]
            );
        }
    }

    /// The effective role counts: a direct viewer who is editor through a
    /// group has full editor rights on the share lists.
    #[tokio::test]
    async fn viewer_in_editor_group_shares_as_editor() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (both, both_id) = user(&app, "Both").await;
        let (_x, x_id) = user(&app, "Xaver").await;
        let editor_group = create_group(&app, &owner, "Bearbeiter", &[both_id]).await;
        let recipe = create_test_recipe(&app, &owner, "Pizza").await["id"]
            .as_i64()
            .unwrap();
        share(&app, &owner, recipe, "viewers", &[both_id, x_id]).await;
        share_groups(&app, &owner, recipe, &[editor_group], &[]).await;

        let (status, body) = share(&app, &both, recipe, "viewers", &[both_id]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = share(&app, &both, recipe, "editors", &[x_id]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            members(&app, &owner, recipe).await,
            [vec![x_id], vec![both_id], vec![editor_group], vec![]]
        );
        assert_eq!(
            delete_status(&app, &both, recipe).await,
            StatusCode::FORBIDDEN
        );
    }

    /// Foodly-FE #599: viewers, directly or through a group, may only add
    /// viewers (people or groups); anything else is 403 and changes nothing.
    #[tokio::test]
    async fn viewers_only_add_viewers() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (_editor, editor_id) = user(&app, "Editor").await;
        let (direct, direct_id) = user(&app, "Direct").await;
        let (via_group, via_group_id) = user(&app, "ViaGroup").await;
        let (_x, x_id) = user(&app, "Xaver").await;
        let (_y, y_id) = user(&app, "Yvonne").await;
        let editor_group = create_group(&app, &owner, "Bearbeiter", &[editor_id]).await;
        let viewer_group = create_group(&app, &owner, "Betrachter", &[via_group_id]).await;

        for (token, who) in [(&direct, "direct"), (&via_group, "group")] {
            let recipe = create_test_recipe(&app, &owner, "Salat").await["id"]
                .as_i64()
                .unwrap();
            share(&app, &owner, recipe, "editors", &[editor_id]).await;
            share(&app, &owner, recipe, "viewers", &[direct_id]).await;
            share_groups(&app, &owner, recipe, &[editor_group], &[viewer_group]).await;
            let own_group = create_group(&app, token, &format!("Gruppe {who}"), &[]).await;

            // Adding a viewer and a viewer group works.
            let (status, body) = share(&app, token, recipe, "viewers", &[direct_id, x_id]).await;
            assert_eq!(status, StatusCode::OK, "{who}: {body}");
            assert_eq!(ids(&body["viewers"]), vec![direct_id, x_id]);
            let (status, body) = share_groups(
                &app,
                token,
                recipe,
                &[editor_group],
                &[viewer_group, own_group],
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{who}: {body}");
            // Sending the editors back unchanged is allowed.
            let (status, body) = share(&app, token, recipe, "editors", &[editor_id]).await;
            assert_eq!(status, StatusCode::OK, "{who}: {body}");

            let mut expected_groups = vec![viewer_group, own_group];
            expected_groups.sort_unstable();
            let before = members(&app, &owner, recipe).await;
            assert_eq!(
                before,
                [
                    vec![editor_id],
                    vec![direct_id, x_id],
                    vec![editor_group],
                    expected_groups
                ]
            );

            for (list, ids, what) in [
                ("viewers", vec![direct_id], "remove a viewer"),
                (
                    "viewers",
                    vec![direct_id, x_id, editor_id],
                    "demote an editor",
                ),
                ("editors", vec![editor_id, y_id], "add an editor"),
                ("editors", vec![editor_id, x_id], "promote a viewer"),
                ("editors", vec![], "remove an editor"),
                ("viewers", vec![x_id], "remove the direct viewer"),
                ("editors", vec![editor_id, 999_999], "add an unknown editor"),
            ] {
                let (status, _) = share(&app, token, recipe, list, &ids).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{who}: {what}");
            }
            for (editors, viewers, what) in [
                (
                    vec![editor_group],
                    vec![viewer_group],
                    "remove a viewer group",
                ),
                (
                    vec![],
                    vec![viewer_group, own_group],
                    "remove an editor group",
                ),
                (
                    vec![editor_group, own_group],
                    vec![viewer_group],
                    "promote a viewer group",
                ),
                (
                    vec![viewer_group],
                    vec![editor_group, own_group],
                    "swap group roles",
                ),
            ] {
                let (status, _) = share_groups(&app, token, recipe, &editors, &viewers).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{who}: {what}");
            }
            assert_eq!(
                delete_status(&app, token, recipe).await,
                StatusCode::FORBIDDEN,
                "{who}"
            );
            let (status, _) = transfer(&app, token, recipe, editor_id).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}");
            assert_eq!(members(&app, &owner, recipe).await, before, "{who}");
        }
    }

    #[tokio::test]
    async fn share_rejects_owner_unknown_and_too_many_ids() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, owner_id) = user(&app, "Owner").await;
        let (_bob, bob_id) = user(&app, "Bob").await;
        let recipe = create_test_recipe(&app, &owner, "Brot").await["id"]
            .as_i64()
            .unwrap();

        let (status, _) = share(&app, &owner, recipe, "editors", &[owner_id]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = share(&app, &owner, recipe, "viewers", &[bob_id, 999_999]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let many: Vec<i64> = (1_000..1_101).collect();
        let (status, body) = share(&app, &owner, recipe, "viewers", &many).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body["error"]["message"].as_str().unwrap().contains("100"));

        // Nothing was written by the rejected requests.
        let r = get_recipe_json(&app, &owner, recipe).await;
        assert!(ids(&r["viewers"]).is_empty());
        assert!(ids(&r["editors"]).is_empty());
    }

    #[tokio::test]
    async fn shared_recipe_appears_in_recipient_search() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (bob, bob_id) = user(&app, "Bob").await;
        let recipe = create_test_recipe(&app, &owner, "Salat").await["id"]
            .as_i64()
            .unwrap();

        let found = |data: &[Value]| data.iter().any(|r| r["id"].as_i64() == Some(recipe));

        share(&app, &owner, recipe, "viewers", &[bob_id]).await;
        let (_, data) = search(
            &app,
            &bob,
            serde_json::json!({ "accessRights": ["viewer"] }),
        )
        .await;
        assert!(found(&data));
        let (_, data) = search(
            &app,
            &bob,
            serde_json::json!({ "accessRights": ["editor"] }),
        )
        .await;
        assert!(!found(&data));

        share(&app, &owner, recipe, "editors", &[bob_id]).await;
        let (_, data) = search(
            &app,
            &bob,
            serde_json::json!({ "accessRights": ["editor"] }),
        )
        .await;
        assert!(found(&data));
        let (_, data) = search(
            &app,
            &bob,
            serde_json::json!({ "accessRights": ["viewer"] }),
        )
        .await;
        assert!(!found(&data));

        share(&app, &owner, recipe, "editors", &[]).await;
        let (_, data) = search(&app, &bob, serde_json::json!({})).await;
        assert!(!found(&data));
    }

    #[tokio::test]
    async fn group_lifecycle_and_permissions() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, owner_id) = user(&app, "Owner").await;
        let (member, member_id) = user(&app, "Member").await;
        let (_other, other_id) = user(&app, "Other").await;
        let (stranger, _) = user(&app, "Stranger").await;

        let (status, group) = send(
            &app,
            &owner,
            "POST",
            "/api/v1/groups",
            Some(serde_json::json!({ "name": "  Familie ", "members": [member_id, member_id] })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{group}");
        assert_eq!(group["name"], "Familie");
        assert_eq!(group["owner"].as_i64(), Some(owner_id));
        assert_eq!(ids(&group["members"]), vec![member_id]);
        let g = group["id"].as_i64().unwrap();
        let uri = format!("/api/v1/groups/{g}");

        // A second group to check the name order.
        send(
            &app,
            &owner,
            "POST",
            "/api/v1/groups",
            Some(serde_json::json!({ "name": "Arbeit", "members": [] })),
        )
        .await;

        // Member sees it in the list and by id, the stranger doesn't.
        let (_, list) = send(&app, &member, "GET", "/api/v1/groups", None).await;
        let names: Vec<&str> = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Familie"]);
        let (_, list) = send(&app, &owner, "GET", "/api/v1/groups", None).await;
        let names: Vec<&str> = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Arbeit", "Familie"]);
        let (status, _) = send(&app, &member, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(&app, &stranger, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, list) = send(&app, &stranger, "GET", "/api/v1/groups", None).await;
        assert!(list["data"].as_array().unwrap().is_empty());

        // Member may not change or delete; stranger gets 404.
        let rename = Some(serde_json::json!({ "name": "Meins" }));
        let (status, _) = send(&app, &member, "PUT", &uri, rename.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(&app, &member, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(&app, &stranger, "PUT", &uri, rename).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(&app, &stranger, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Permission beats validation: an invalid body still gets 403/404.
        let bad = Some(serde_json::json!({ "name": "" }));
        let (status, _) = send(&app, &member, "PUT", &uri, bad.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(&app, &stranger, "PUT", &uri, bad.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // The owner's invalid updates are rejected and change nothing.
        let many: Vec<i64> = (1_000..1_051).collect();
        for body in [
            serde_json::json!({ "name": "" }),
            serde_json::json!({ "name": "y".repeat(61) }),
            serde_json::json!({ "members": [owner_id] }),
            serde_json::json!({ "members": [999_999] }),
            serde_json::json!({ "members": many }),
        ] {
            let (status, _) = send(&app, &owner, "PUT", &uri, Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let (_, body) = send(&app, &owner, "GET", &uri, None).await;
        assert_eq!(body["name"], "Familie");
        assert_eq!(ids(&body["members"]), vec![member_id]);

        // Owner renames, then swaps the members (name stays).
        let (status, body) = send(
            &app,
            &owner,
            "PUT",
            &uri,
            Some(serde_json::json!({ "name": "Familie & Freunde" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["name"], "Familie & Freunde");
        assert_eq!(ids(&body["members"]), vec![member_id]);
        let (status, body) = send(
            &app,
            &owner,
            "PUT",
            &uri,
            Some(serde_json::json!({ "members": [other_id] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["name"], "Familie & Freunde");
        assert_eq!(ids(&body["members"]), vec![other_id]);
        let (status, _) = send(&app, &member, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Deleting the group leaves recipe access alone.
        let recipe = create_test_recipe(&app, &owner, "Eintopf").await["id"]
            .as_i64()
            .unwrap();
        share(&app, &owner, recipe, "viewers", &[other_id]).await;
        let (status, _) = send(&app, &owner, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = send(&app, &owner, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let r = get_recipe_json(&app, &owner, recipe).await;
        assert_eq!(ids(&r["viewers"]), vec![other_id]);
    }

    #[tokio::test]
    async fn group_validation() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, owner_id) = user(&app, "Owner").await;
        let post = |body: Value| {
            let app = app.clone();
            let owner = owner.clone();
            async move {
                send(&app, &owner, "POST", "/api/v1/groups", Some(body))
                    .await
                    .0
            }
        };

        assert_eq!(
            post(serde_json::json!({ "name": "   ", "members": [] })).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post(serde_json::json!({ "name": "x".repeat(61), "members": [] })).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post(serde_json::json!({ "name": "ä".repeat(60), "members": [] })).await,
            StatusCode::CREATED
        );
        assert_eq!(
            post(serde_json::json!({ "name": "G", "members": [owner_id] })).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post(serde_json::json!({ "name": "G", "members": [999_999] })).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let many: Vec<i64> = (1_000..1_051).collect();
        assert_eq!(
            post(serde_json::json!({ "name": "G", "members": many })).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    // ─── Sharing recipes with groups (Foodly-FE #598) ─────────────────────

    async fn create_group(app: &axum::Router, token: &str, name: &str, members: &[i64]) -> i64 {
        let (status, group) = send(
            app,
            token,
            "POST",
            "/api/v1/groups",
            Some(serde_json::json!({ "name": name, "members": members })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{group}");
        group["id"].as_i64().unwrap()
    }

    async fn share_groups(
        app: &axum::Router,
        token: &str,
        recipe: i64,
        editors: &[i64],
        viewers: &[i64],
    ) -> (StatusCode, Value) {
        send(
            app,
            token,
            "PUT",
            &format!("/api/v1/recipes/{recipe}/groups"),
            Some(serde_json::json!({ "editors": editors, "viewers": viewers })),
        )
        .await
    }

    async fn recipe_status(app: &axum::Router, token: &str, recipe: i64) -> StatusCode {
        send(
            app,
            token,
            "GET",
            &format!("/api/v1/recipes/{recipe}"),
            None,
        )
        .await
        .0
    }

    async fn edit_status(app: &axum::Router, token: &str, recipe: i64) -> StatusCode {
        let body = serde_json::json!({
            "name": "Bearbeitet", "tags": [], "notes": [], "images": [], "sections": []
        });
        send(
            app,
            token,
            "PUT",
            &format!("/api/v1/recipes/{recipe}"),
            Some(body),
        )
        .await
        .0
    }

    /// Recipe ids in `GET /recipes` and in `POST /recipes/search` with `filters`.
    async fn listed(app: &axum::Router, token: &str, filters: Value) -> (Vec<i64>, Vec<i64>) {
        let (_, list) = send(app, token, "GET", "/api/v1/recipes", None).await;
        let (status, found) = search(app, token, filters).await;
        assert_eq!(status, StatusCode::OK);
        let to_ids = |v: &[Value]| -> Vec<i64> {
            let mut ids: Vec<i64> = v.iter().map(|r| r["id"].as_i64().unwrap()).collect();
            ids.sort_unstable();
            ids
        };
        (to_ids(list["data"].as_array().unwrap()), to_ids(&found))
    }

    #[tokio::test]
    async fn group_share_follows_current_members_and_highest_role() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, owner_id) = user(&app, "Owner").await;
        let (anna, _) = user(&app, "Anna").await;
        let (member, member_id) = user(&app, "Member").await;
        let (direct, direct_id) = user(&app, "Direct").await;
        let (newbie, newbie_id) = user(&app, "Newbie").await;
        let (stranger, _) = user(&app, "Stranger").await;

        // Anna owns the group; the recipe owner may share with it as a member.
        let g = create_group(&app, &anna, "WG", &[owner_id, member_id, direct_id]).await;
        let recipe = create_test_recipe(&app, &owner, "Curry").await["id"]
            .as_i64()
            .unwrap();
        share(&app, &owner, recipe, "viewers", &[direct_id]).await;
        let updated_before = get_recipe_json(&app, &owner, recipe).await["updatedAt"].clone();

        let (status, body) = share_groups(&app, &owner, recipe, &[], &[g]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(ids(&body["viewerGroups"]), vec![g]);
        assert!(ids(&body["editorGroups"]).is_empty());
        assert_eq!(ids(&body["viewers"]), vec![direct_id]);

        // Viewer through the group: detail, list and search, but no editing.
        for token in [&anna, &member] {
            let r = get_recipe_json(&app, token, recipe).await;
            assert_eq!(r["myRole"], "viewer");
            assert_eq!(ids(&r["viewerGroups"]), vec![g]);
            assert!(r["myAccessSince"].is_string());
            let (list, found) = listed(&app, token, serde_json::json!({})).await;
            assert_eq!(list, vec![recipe]);
            assert_eq!(found, vec![recipe]);
            let (_, found) = listed(
                &app,
                token,
                serde_json::json!({ "accessRights": ["viewer"] }),
            )
            .await;
            assert_eq!(found, vec![recipe]);
            let (_, found) = listed(
                &app,
                token,
                serde_json::json!({ "accessRights": ["editor"] }),
            )
            .await;
            assert!(found.is_empty());
            assert_eq!(
                edit_status(&app, token, recipe).await,
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            recipe_status(&app, &stranger, recipe).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            recipe_status(&app, &newbie, recipe).await,
            StatusCode::FORBIDDEN
        );
        let (_, list) = send(&app, &member, "GET", "/api/v1/recipes", None).await;
        assert_eq!(list["data"][0]["myRole"], "viewer");
        let member_since = get_recipe_json(&app, &member, recipe).await["myAccessSince"].clone();
        assert_eq!(
            get_recipe_json(&app, &owner, recipe).await["myRole"],
            "owner"
        );
        // Sharing is not a content change.
        assert_eq!(
            get_recipe_json(&app, &owner, recipe).await["updatedAt"],
            updated_before
        );

        // The group becomes editor: members may edit, the move keeps the date.
        let (status, body) = share_groups(&app, &owner, recipe, &[g], &[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(ids(&body["editorGroups"]), vec![g]);
        assert!(ids(&body["viewerGroups"]).is_empty());
        assert_eq!(edit_status(&app, &member, recipe).await, StatusCode::OK);
        let r = get_recipe_json(&app, &member, recipe).await;
        assert_eq!(r["myRole"], "editor");
        assert_eq!(r["myAccessSince"], member_since);

        // Direct viewer plus group editor: the higher role wins everywhere.
        let r = get_recipe_json(&app, &direct, recipe).await;
        assert_eq!(r["myRole"], "editor");
        let (_, found) = listed(
            &app,
            &direct,
            serde_json::json!({ "accessRights": ["editor"] }),
        )
        .await;
        assert_eq!(found, vec![recipe]);
        let (_, found) = listed(
            &app,
            &direct,
            serde_json::json!({ "accessRights": ["viewer"] }),
        )
        .await;
        assert!(found.is_empty());

        // A new member gets access at once, dated from joining; the others
        // keep their date.
        let (status, _) = send(
            &app,
            &anna,
            "PUT",
            &format!("/api/v1/groups/{g}"),
            Some(serde_json::json!({ "members": [owner_id, member_id, direct_id, newbie_id] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let r = get_recipe_json(&app, &newbie, recipe).await;
        assert_eq!(r["myRole"], "editor");
        assert!(r["myAccessSince"].as_str().unwrap() > member_since.as_str().unwrap());
        assert_eq!(
            get_recipe_json(&app, &member, recipe).await["myAccessSince"],
            member_since
        );

        // Group access cannot be left on the recipe, only by leaving the group.
        let leave_recipe = format!("/api/v1/recipes/{recipe}/members/me");
        let (status, _) = send(&app, &member, "DELETE", &leave_recipe, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = send(
            &app,
            &member,
            "DELETE",
            &format!("/api/v1/groups/{g}/members/me"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            recipe_status(&app, &member, recipe).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            edit_status(&app, &member, recipe).await,
            StatusCode::FORBIDDEN
        );
        let (list, found) = listed(&app, &member, serde_json::json!({})).await;
        assert!(list.is_empty() && found.is_empty());

        // Deleting the group drops only its shares; the direct share stays.
        let (status, _) = send(&app, &anna, "DELETE", &format!("/api/v1/groups/{g}"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            recipe_status(&app, &newbie, recipe).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            recipe_status(&app, &anna, recipe).await,
            StatusCode::FORBIDDEN
        );
        let r = get_recipe_json(&app, &direct, recipe).await;
        assert_eq!(r["myRole"], "viewer");
        assert_eq!(
            edit_status(&app, &direct, recipe).await,
            StatusCode::FORBIDDEN
        );
        let r = get_recipe_json(&app, &owner, recipe).await;
        assert!(ids(&r["editorGroups"]).is_empty());
        assert_eq!(ids(&r["viewers"]), vec![direct_id]);
    }

    #[tokio::test]
    async fn group_share_checks_permission_and_groups() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, owner_id) = user(&app, "Owner").await;
        let (_editor, editor_id) = user(&app, "Editor").await;
        let (anna, _) = user(&app, "Anna").await;
        let (stranger, _) = user(&app, "Stranger").await;
        let own = create_group(&app, &owner, "Eigene", &[]).await;
        let member_of = create_group(&app, &anna, "Annas", &[owner_id]).await;
        let foreign = create_group(&app, &stranger, "Fremde", &[]).await;
        let recipe = create_test_recipe(&app, &owner, "Brot").await["id"]
            .as_i64()
            .unwrap();
        share(&app, &owner, recipe, "editors", &[editor_id]).await;

        let (status, body) = share_groups(&app, &owner, recipe, &[own, own], &[member_of]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(ids(&body["editorGroups"]), vec![own]);
        assert_eq!(ids(&body["viewerGroups"]), vec![member_of]);
        assert_eq!(ids(&body["editors"]), vec![editor_id]);

        // Roles other than the owner: see `editors_maintain_share_lists_fully`
        // and `viewers_only_add_viewers` (Foodly-FE #599).
        let (status, _) = share_groups(&app, &stranger, recipe, &[], &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = share_groups(&app, &owner, 999_999, &[], &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Foreign, unknown, doubled and too many groups: 422, nothing written.
        let many_ids = || -> Vec<i64> { (1_000..1_101).collect() };
        let many = many_ids();
        for (editors, viewers) in [
            (vec![foreign], vec![]),
            (vec![], vec![999_999]),
            (vec![own], vec![own]),
            (many, vec![]),
        ] {
            let (status, body) = share_groups(&app, &owner, recipe, &editors, &viewers).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        let (_, body) = share_groups(&app, &owner, recipe, &many_ids(), &[]).await;
        assert!(body["error"]["message"].as_str().unwrap().contains("100"));
        let r = get_recipe_json(&app, &owner, recipe).await;
        assert_eq!(ids(&r["editorGroups"]), vec![own]);
        assert_eq!(ids(&r["viewerGroups"]), vec![member_of]);

        // After leaving Anna's group the owner can still send the list back,
        // but not change the group's role or add it again.
        let (status, _) = send(
            &app,
            &owner,
            "DELETE",
            &format!("/api/v1/groups/{member_of}/members/me"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, body) = share_groups(&app, &owner, recipe, &[], &[own, member_of]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(ids(&body["viewerGroups"]), vec![own, member_of]);
        let (status, _) = share_groups(&app, &owner, recipe, &[member_of], &[own]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, body) = share_groups(&app, &owner, recipe, &[], &[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(ids(&body["editorGroups"]).is_empty());
        let (status, _) = share_groups(&app, &owner, recipe, &[member_of], &[]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn group_access_covers_every_route_and_several_groups() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (mia, mia_id) = user(&app, "Mia").await;
        let (editor, editor_id) = user(&app, "Editor").await;
        let viewers = create_group(&app, &owner, "Lesen", &[mia_id]).await;
        let editors = create_group(&app, &owner, "Schreiben", &[mia_id, editor_id]).await;
        let recipe = create_test_recipe(&app, &owner, "Suppe").await["id"]
            .as_i64()
            .unwrap();
        share(&app, &owner, recipe, "editors", &[editor_id]).await;
        share_groups(&app, &owner, recipe, &[editors], &[viewers]).await;

        // Two groups: the editor group wins; previews carry the group lists.
        assert_eq!(
            get_recipe_json(&app, &mia, recipe).await["myRole"],
            "editor"
        );
        let (_, list) = send(&app, &mia, "GET", "/api/v1/recipes", None).await;
        assert_eq!(ids(&list["data"][0]["editorGroups"]), vec![editors]);
        assert_eq!(ids(&list["data"][0]["viewerGroups"]), vec![viewers]);

        // Notes, ratings, comments, copy and categories accept group access.
        let base = format!("/api/v1/recipes/{recipe}");
        for (method, uri, body) in [
            (
                "PUT",
                format!("{base}/notes/me"),
                serde_json::json!({ "text": "mehr Salz" }),
            ),
            (
                "PUT",
                format!("{base}/ratings/me"),
                serde_json::json!({ "rating": 4 }),
            ),
            (
                "POST",
                format!("{base}/comments"),
                serde_json::json!({ "text": "gut" }),
            ),
        ] {
            let (status, body) = send(&app, &mia, method, &uri, Some(body)).await;
            assert!(status.is_success(), "{uri}: {status} {body}");
        }
        let (status, _) = send(&app, &mia, "GET", &format!("{base}/comments"), None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(&app, &mia, "POST", &format!("{base}/copy"), None).await;
        assert_eq!(status, StatusCode::OK);
        let category = create_test_category(&app, &mia, "Favs").await["id"]
            .as_i64()
            .unwrap();
        let (status, body) = send(
            &app,
            &mia,
            "PUT",
            &format!("/api/v1/categories/{category}/recipes"),
            Some(serde_json::json!({ "recipeIds": [recipe] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // An editor (direct and through a group) may share since Foodly-FE
        // #599; sending the current lists back changes nothing.
        let current = get_recipe_json(&app, &owner, recipe).await;
        let (status, body) = share_groups(
            &app,
            &editor,
            recipe,
            &ids(&current["editorGroups"]),
            &ids(&current["viewerGroups"]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // The owner removes Mia from the editor group: the viewer group remains.
        let (status, _) = send(
            &app,
            &owner,
            "PUT",
            &format!("/api/v1/groups/{editors}"),
            Some(serde_json::json!({ "members": [editor_id] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            get_recipe_json(&app, &mia, recipe).await["myRole"],
            "viewer"
        );
        assert_eq!(edit_status(&app, &mia, recipe).await, StatusCode::FORBIDDEN);
        let (status, _) = send(&app, &mia, "GET", &format!("{base}/notes/me"), None).await;
        assert_eq!(status, StatusCode::OK);

        // Without the viewer group's share she has no access at all.
        share_groups(&app, &owner, recipe, &[editors], &[]).await;
        assert_eq!(
            recipe_status(&app, &mia, recipe).await,
            StatusCode::FORBIDDEN
        );
        let (status, _) = send(&app, &mia, "GET", &format!("{base}/notes/me"), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(
            &app,
            &mia,
            "PUT",
            &format!("{base}/ratings/me"),
            Some(serde_json::json!({ "rating": 3 })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn search_filter_group_means_shared_with_the_group() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let (stranger, _) = user(&app, "Stranger").await;

        let id_of = |v: Value| v["id"].as_i64().unwrap();
        let alone = create_group(&app, &owner, "Nur ich", &[]).await;
        let g = create_group(&app, &owner, "WG", &[anna_id]).await;
        let in_g = id_of(create_test_recipe(&app, &owner, "Alle").await);
        let also_in_g = id_of(create_test_recipe(&app, &owner, "Brot").await);
        let direct = id_of(create_test_recipe(&app, &owner, "Direkt").await);
        let _private = id_of(create_test_recipe(&app, &owner, "Privat").await);
        share_groups(&app, &owner, in_g, &[g], &[]).await;
        share_groups(&app, &owner, also_in_g, &[], &[g]).await;
        // Shared with every person of the group, but not with the group.
        share(&app, &owner, direct, "viewers", &[anna_id]).await;

        // A group of just the owner no longer yields all of their recipes.
        let (_, found) = listed(&app, &owner, serde_json::json!({ "group": alone })).await;
        assert!(found.is_empty());
        share_groups(&app, &owner, direct, &[], &[alone]).await;
        let (_, found) = listed(&app, &owner, serde_json::json!({ "group": alone })).await;
        assert_eq!(found, vec![direct]);

        let mut expected = vec![in_g, also_in_g];
        expected.sort_unstable();
        for token in [&owner, &anna] {
            let (_, found) = listed(&app, token, serde_json::json!({ "group": g })).await;
            assert_eq!(found, expected);
        }
        let (_, found) = listed(
            &app,
            &anna,
            serde_json::json!({ "group": g, "accessRights": ["editor"] }),
        )
        .await;
        assert_eq!(found, vec![in_g]);
        let (status, json) = send(
            &app,
            &owner,
            "POST",
            "/api/v1/recipes/search?limit=1",
            Some(serde_json::json!({
                "filters": { "group": g },
                "sort": { "field": "name", "order": "desc" }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["total"], 2);
        assert_eq!(json["data"][0]["name"], "Brot");

        // Share states count group shares.
        let (_, found) = listed(
            &app,
            &owner,
            serde_json::json!({ "shareStates": ["collaborative"] }),
        )
        .await;
        assert_eq!(found, vec![in_g]);
        let (_, found) = listed(
            &app,
            &owner,
            serde_json::json!({ "shareStates": ["private"] }),
        )
        .await;
        assert_eq!(found, vec![_private]);

        let (status, _) = search(&app, &stranger, serde_json::json!({ "group": g })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = search(&app, &owner, serde_json::json!({ "group": 999_999 })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn access_since_sort_takes_the_earliest_path() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let g = create_group(&app, &owner, "WG", &[anna_id]).await;
        let id_of = |v: Value| v["id"].as_i64().unwrap();
        let first = id_of(create_test_recipe(&app, &owner, "Erst").await);
        let second = id_of(create_test_recipe(&app, &owner, "Zweit").await);

        share_groups(&app, &owner, second, &[], &[g]).await;
        share(&app, &owner, first, "viewers", &[anna_id]).await;
        // A later direct share does not move the earlier group access.
        let since = get_recipe_json(&app, &anna, second).await["myAccessSince"].clone();
        share(&app, &owner, second, "editors", &[anna_id]).await;
        let r = get_recipe_json(&app, &anna, second).await;
        assert_eq!(r["myAccessSince"], since);
        assert_eq!(r["myRole"], "editor");

        let order = |dir: &'static str| {
            let app = app.clone();
            let anna = anna.clone();
            async move {
                let (_, json) = send(
                    &app,
                    &anna,
                    "POST",
                    "/api/v1/recipes/search",
                    Some(serde_json::json!({ "sort": { "field": "accessSince", "order": dir } })),
                )
                .await;
                json["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| (r["id"].as_i64().unwrap(), r["myAccessSince"].clone()))
                    .collect::<Vec<_>>()
            }
        };
        let asc = order("asc").await;
        assert_eq!(
            asc.iter().map(|r| r.0).collect::<Vec<_>>(),
            vec![second, first]
        );
        assert_eq!(asc[0].1, since);
        let desc = order("desc").await;
        assert_eq!(
            desc.iter().map(|r| r.0).collect::<Vec<_>>(),
            vec![first, second]
        );
    }

    #[tokio::test]
    async fn migration_019_keeps_existing_shares() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (bob, bob_id) = user(&app, "Bob").await;
        let (_carol, carol_id) = user(&app, "Carol").await;
        let g = create_group(&app, &owner, "WG", &[bob_id, carol_id]).await;
        let recipe = create_test_recipe(&app, &owner, "Alt").await["id"]
            .as_i64()
            .unwrap();
        share(&app, &owner, recipe, "editors", &[bob_id]).await;
        share(&app, &owner, recipe, "viewers", &[carol_id]).await;
        let bob_since = get_recipe_json(&app, &bob, recipe).await["myAccessSince"].clone();

        // Back to the schema before 019, then migrate (twice: idempotent).
        exec_sql(
            &state,
            "DROP VIEW recipe_base_access CASCADE; DROP TABLE recipe_groups; \
             ALTER TABLE group_members DROP COLUMN added_at;",
        )
        .await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();

        let r = get_recipe_json(&app, &owner, recipe).await;
        assert_eq!(ids(&r["editors"]), vec![bob_id]);
        assert_eq!(ids(&r["viewers"]), vec![carol_id]);
        assert!(ids(&r["editorGroups"]).is_empty());
        assert!(ids(&r["viewerGroups"]).is_empty());
        let r = get_recipe_json(&app, &bob, recipe).await;
        assert_eq!(r["myRole"], "editor");
        assert_eq!(r["myAccessSince"], bob_since);
        let (_, group) = send(&app, &owner, "GET", &format!("/api/v1/groups/{g}"), None).await;
        let mut members = ids(&group["members"]);
        members.sort_unstable();
        let mut expected = vec![bob_id, carol_id];
        expected.sort_unstable();
        assert_eq!(members, expected);
        // No group share was derived from the old data.
        let (_, found) = listed(&app, &owner, serde_json::json!({ "group": g })).await;
        assert!(found.is_empty());
    }

    // ─── Leaving a group or a recipe share (Foodly-FE #543) ───────────────

    #[tokio::test]
    async fn member_leaves_group_owner_cannot() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (member, member_id) = user(&app, "Member").await;
        let (other, other_id) = user(&app, "Other").await;
        let (stranger, _) = user(&app, "Stranger").await;

        let (_, group) = send(
            &app,
            &owner,
            "POST",
            "/api/v1/groups",
            Some(serde_json::json!({ "name": "Familie", "members": [member_id, other_id] })),
        )
        .await;
        let g = group["id"].as_i64().unwrap();
        let uri = format!("/api/v1/groups/{g}");
        let leave = format!("/api/v1/groups/{g}/members/me");

        // A recipe shared with the group, and one shared with the member directly.
        let recipe = create_test_recipe(&app, &owner, "Gulasch").await["id"]
            .as_i64()
            .unwrap();
        share_groups(&app, &owner, recipe, &[], &[g]).await;
        let direct = create_test_recipe(&app, &owner, "Linsen").await["id"]
            .as_i64()
            .unwrap();
        share(&app, &owner, direct, "editors", &[member_id]).await;
        let (_, data) = search(&app, &member, serde_json::json!({ "group": g })).await;
        assert_eq!(data.len(), 1);

        let (status, _) = send(&app, &owner, "DELETE", &leave, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = send(&app, &stranger, "DELETE", &leave, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            &app,
            &member,
            "DELETE",
            "/api/v1/groups/999999/members/me",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = send(&app, &member, "DELETE", &leave, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

        // The member no longer sees the group anywhere.
        let (status, _) = send(&app, &member, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, list) = send(&app, &member, "GET", "/api/v1/groups", None).await;
        assert!(list["data"].as_array().unwrap().is_empty());
        let (status, _) = search(&app, &member, serde_json::json!({ "group": g })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(&app, &member, "DELETE", &leave, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // The others keep the group without them.
        let (_, body) = send(&app, &owner, "GET", &uri, None).await;
        assert_eq!(ids(&body["members"]), vec![other_id]);
        let (status, _) = send(&app, &other, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK);

        // Leaving ends the group's access; the direct share stays.
        let (status, _) = send(
            &app,
            &member,
            "GET",
            &format!("/api/v1/recipes/{recipe}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            get_recipe_json(&app, &member, direct).await["myRole"],
            "editor"
        );
        let (_, data) = search(&app, &other, serde_json::json!({ "group": g })).await;
        assert_eq!(data.len(), 1);
    }

    #[tokio::test]
    async fn editor_and_viewer_leave_recipe_owner_cannot() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (editor, editor_id) = user(&app, "Editor").await;
        let (viewer, viewer_id) = user(&app, "Viewer").await;
        let (stranger, _) = user(&app, "Stranger").await;
        let recipe = create_test_recipe(&app, &owner, "Pfannkuchen").await["id"]
            .as_i64()
            .unwrap();
        share(&app, &owner, recipe, "editors", &[editor_id]).await;
        share(&app, &owner, recipe, "viewers", &[viewer_id]).await;
        let leave = format!("/api/v1/recipes/{recipe}/members/me");
        let updated_before = get_recipe_json(&app, &owner, recipe).await["updatedAt"].clone();
        let found = |data: &[Value]| data.iter().any(|r| r["id"].as_i64() == Some(recipe));

        // The viewer leaves traces that must survive leaving.
        let (status, _) = send(
            &app,
            &viewer,
            "PUT",
            &format!("/api/v1/recipes/{recipe}/notes/me"),
            Some(serde_json::json!({ "text": "mehr Zucker" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            &app,
            &viewer,
            "PUT",
            &format!("/api/v1/recipes/{recipe}/ratings/me"),
            Some(serde_json::json!({ "rating": 4 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            &app,
            &viewer,
            "POST",
            &format!("/api/v1/recipes/{recipe}/comments"),
            Some(serde_json::json!({ "text": "lecker" })),
        )
        .await;
        assert!(status.is_success(), "{status}");

        let (status, _) = send(&app, &owner, "DELETE", &leave, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = send(&app, &stranger, "DELETE", &leave, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            &app,
            &viewer,
            "DELETE",
            "/api/v1/recipes/999999/members/me",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        for (token, list) in [(&editor, "editor"), (&viewer, "viewer")] {
            let (_, data) = search(&app, token, serde_json::json!({})).await;
            assert!(found(&data), "{list} sees the recipe before leaving");

            let (status, body) = send(&app, token, "DELETE", &leave, None).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{list}: {body}");

            let (status, _) = send(
                &app,
                token,
                "GET",
                &format!("/api/v1/recipes/{recipe}"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{list}");
            let (_, data) = search(&app, token, serde_json::json!({})).await;
            assert!(!found(&data), "{list} still finds the recipe");
            let (_, list_json) = send(&app, token, "GET", "/api/v1/recipes", None).await;
            assert!(!found(list_json["data"].as_array().unwrap()));
            let (status, _) = send(&app, token, "DELETE", &leave, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{list} leaves twice");
        }

        let r = get_recipe_json(&app, &owner, recipe).await;
        assert!(ids(&r["editors"]).is_empty());
        assert!(ids(&r["viewers"]).is_empty());
        assert_eq!(r["updatedAt"], updated_before);

        // Rating and comment stay; the note comes back when shared again.
        assert_eq!(
            r["rating"],
            serde_json::json!([{ "user": viewer_id, "rating": 4.0 }])
        );
        let (_, comments) = send(
            &app,
            &owner,
            "GET",
            &format!("/api/v1/recipes/{recipe}/comments"),
            None,
        )
        .await;
        assert_eq!(comments["data"][0]["text"], "lecker");
        share(&app, &owner, recipe, "viewers", &[viewer_id]).await;
        let (_, note) = send(
            &app,
            &viewer,
            "GET",
            &format!("/api/v1/recipes/{recipe}/notes/me"),
            None,
        )
        .await;
        assert_eq!(note["text"], "mehr Zucker");
    }

    // ─── Transferring ownership to an editor (Foodly-FE #552) ─────────────

    async fn transfer(
        app: &axum::Router,
        token: &str,
        recipe: i64,
        to: i64,
    ) -> (StatusCode, Value) {
        send(
            app,
            token,
            "PUT",
            &format!("/api/v1/recipes/{recipe}/owner"),
            Some(serde_json::json!({ "userId": to })),
        )
        .await
    }

    /// Whether search with `accessRights: ["owner"]` finds `recipe` for `token`.
    async fn owns(app: &axum::Router, token: &str, recipe: i64) -> bool {
        let (_, data) = search(app, token, serde_json::json!({ "accessRights": ["owner"] })).await;
        data.iter().any(|r| r["id"].as_i64() == Some(recipe))
    }

    /// Category ids of `token`'s categories that contain `recipe`.
    async fn categories_with(app: &axum::Router, token: &str, recipe: i64) -> Vec<i64> {
        let (_, json) = send(app, token, "GET", "/api/v1/categories", None).await;
        json["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| {
                c["recipes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r.as_i64() == Some(recipe))
            })
            .map(|c| c["id"].as_i64().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn owner_transfers_recipe_to_editor() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, owner_id) = user(&app, "Owner").await;
        let (editor, editor_id) = user(&app, "Editor").await;
        let (other, other_id) = user(&app, "Other").await;
        let (viewer, viewer_id) = user(&app, "Viewer").await;
        let recipe = create_test_recipe(&app, &owner, "Lasagne").await["id"]
            .as_i64()
            .unwrap();
        share(&app, &owner, recipe, "editors", &[editor_id, other_id]).await;
        share(&app, &owner, recipe, "viewers", &[viewer_id]).await;
        let before = get_recipe_json(&app, &owner, recipe).await;
        let other_since = get_recipe_json(&app, &other, recipe).await["myAccessSince"].clone();
        let viewer_since = get_recipe_json(&app, &viewer, recipe).await["myAccessSince"].clone();

        let (status, _) = send(
            &app,
            &viewer,
            "PUT",
            &format!("/api/v1/recipes/{recipe}/ratings/me"),
            Some(serde_json::json!({ "rating": 4 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            &app,
            &viewer,
            "POST",
            &format!("/api/v1/recipes/{recipe}/comments"),
            Some(serde_json::json!({ "text": "lecker" })),
        )
        .await;
        assert!(status.is_success(), "{status}");
        let (status, _) = send(
            &app,
            &editor,
            "PUT",
            &format!("/api/v1/recipes/{recipe}/notes/me"),
            Some(serde_json::json!({ "text": "weniger Salz" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let category = create_test_category(&app, &owner, "Pasta").await["id"]
            .as_i64()
            .unwrap();
        let (status, _) = send(
            &app,
            &owner,
            "PUT",
            &format!("/api/v1/categories/{category}/recipes"),
            Some(serde_json::json!({ "recipeIds": [recipe] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send(
            &app,
            &owner,
            "PUT",
            &format!("/api/v1/recipes/{recipe}/notes/me"),
            Some(serde_json::json!({ "text": "Ofen vorheizen" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let started = chrono::Utc::now();
        let (status, body) = transfer(&app, &owner, recipe, editor_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // The response is the recipe as the caller (now an editor) sees it,
        // with a fresh editor access date.
        assert_eq!(body["id"].as_i64(), Some(recipe));
        assert_eq!(body["owner"].as_i64(), Some(editor_id));
        let old_owner_since =
            chrono::DateTime::parse_from_rfc3339(body["myAccessSince"].as_str().unwrap()).unwrap();
        assert!(old_owner_since >= started, "{old_owner_since} < {started}");
        // The other members keep their access dates.
        assert_eq!(
            get_recipe_json(&app, &other, recipe).await["myAccessSince"],
            other_since
        );
        assert_eq!(
            get_recipe_json(&app, &viewer, recipe).await["myAccessSince"],
            viewer_since
        );
        assert!(
            owns(&app, &editor, recipe).await,
            "the new owner finds it as owner"
        );
        assert!(
            !owns(&app, &owner, recipe).await,
            "the old owner no longer does"
        );

        let r = get_recipe_json(&app, &editor, recipe).await;
        assert_eq!(r["owner"].as_i64(), Some(editor_id));
        let mut editors = ids(&r["editors"]);
        editors.sort_unstable();
        assert_eq!(editors, vec![owner_id, other_id]);
        assert_eq!(ids(&r["viewers"]), vec![viewer_id]);
        // Owner semantics for `myAccessSince`: the new owner gets `createdAt`.
        assert_eq!(r["myAccessSince"], r["createdAt"]);
        assert_eq!(r["updatedAt"], before["updatedAt"]);
        assert_eq!(
            r["rating"],
            serde_json::json!([{ "user": viewer_id, "rating": 4.0 }])
        );
        let (_, comments) = send(
            &app,
            &editor,
            "GET",
            &format!("/api/v1/recipes/{recipe}/comments"),
            None,
        )
        .await;
        assert_eq!(comments["data"][0]["text"], "lecker");
        let (_, note) = send(
            &app,
            &editor,
            "GET",
            &format!("/api/v1/recipes/{recipe}/notes/me"),
            None,
        )
        .await;
        assert_eq!(note["text"], "weniger Salz");
        let (_, note) = send(
            &app,
            &owner,
            "GET",
            &format!("/api/v1/recipes/{recipe}/notes/me"),
            None,
        )
        .await;
        assert_eq!(note["text"], "Ofen vorheizen");

        // Categories are per user: the old owner keeps theirs, the new owner gets none.
        assert_eq!(categories_with(&app, &owner, recipe).await, vec![category]);
        assert!(categories_with(&app, &editor, recipe).await.is_empty());

        // Rights follow the swap: the old owner is an editor now and may
        // share (Foodly-FE #599) but no longer transfer; the new owner can
        // hand the recipe back.
        let (status, _) = transfer(&app, &owner, recipe, other_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = share(&app, &editor, recipe, "viewers", &[viewer_id]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _) = send(
            &app,
            &owner,
            "DELETE",
            &format!("/api/v1/recipes/{recipe}/members/me"),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "the old owner can now leave"
        );
        let (status, _) = transfer(&app, &editor, recipe, owner_id).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn transfer_rejects_non_owner_and_invalid_targets() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, owner_id) = user(&app, "Owner").await;
        let (editor, editor_id) = user(&app, "Editor").await;
        let (viewer, viewer_id) = user(&app, "Viewer").await;
        let (stranger, stranger_id) = user(&app, "Stranger").await;
        let recipe = create_test_recipe(&app, &owner, "Risotto").await["id"]
            .as_i64()
            .unwrap();
        share(&app, &owner, recipe, "editors", &[editor_id]).await;
        share(&app, &owner, recipe, "viewers", &[viewer_id]).await;
        let before = get_recipe_json(&app, &owner, recipe).await;

        for (token, who) in [
            (&editor, "editor"),
            (&viewer, "viewer"),
            (&stranger, "stranger"),
        ] {
            let (status, _) = transfer(&app, token, recipe, editor_id).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}");
        }
        let (status, _) = transfer(&app, &owner, 999_999, editor_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // axum rejects the body with a plain-text 422, hence `send_json`.
        let (status, _) = send_json(
            &app,
            "PUT",
            &format!("/api/v1/recipes/{recipe}/owner"),
            Some(&owner),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "missing userId");

        for (target, who) in [
            (viewer_id, "viewer"),
            (stranger_id, "stranger"),
            (owner_id, "owner"),
            (999_999, "unknown user"),
        ] {
            let (status, _) = transfer(&app, &owner, recipe, target).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{who}");
        }

        let after = get_recipe_json(&app, &owner, recipe).await;
        assert_eq!(after["owner"].as_i64(), Some(owner_id));
        assert_eq!(after["editors"], before["editors"]);
        assert_eq!(after["viewers"], before["viewers"]);
    }

    #[tokio::test]
    async fn new_owner_saves_recipe_with_existing_images() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (editor, editor_id) = user(&app, "Editor").await;
        let (helper, helper_id) = user(&app, "Helper").await;
        let main = upload_image_id(&app, &owner, &test_png(b"552 owner main")).await;
        let gallery = upload_image_id(&app, &owner, &test_png(b"552 owner gallery")).await;
        let (status, body) =
            send_recipe_with_images(&app, &owner, None, Some(main), &[gallery]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let recipe = body["id"].as_i64().unwrap();
        share(&app, &owner, recipe, "editors", &[editor_id, helper_id]).await;
        // A third person's upload attached to the recipe.
        let foreign = upload_image_id(&app, &helper, &test_png(b"552 helper upload")).await;
        let (status, body) =
            send_recipe_with_images(&app, &helper, Some(recipe), Some(main), &[gallery, foreign])
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = transfer(&app, &owner, recipe, editor_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) =
            send_recipe_with_images(&app, &editor, Some(recipe), Some(main), &[gallery, foreign])
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let image_ids: Vec<i64> = body["images"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_i64().unwrap())
            .collect();
        assert_eq!(image_ids, vec![gallery, foreign]);
        assert_eq!(body["mainImage"]["id"].as_i64(), Some(main));
    }
}

// ─── Recipe image references (Foodly-FE #496) ──────────────────────────

/// Upload `bytes` as `token` and return the image id (any 2xx).
async fn upload_image_id(app: &axum::Router, token: &str, bytes: &[u8]) -> i64 {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/images")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(bytes.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success(), "image upload failed");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    json["id"].as_i64().unwrap()
}

/// `POST /recipes` (no `id`) or `PUT /recipes/{id}` with the given images.
async fn send_recipe_with_images(
    app: &axum::Router,
    token: &str,
    id: Option<i64>,
    main_image: Option<i64>,
    images: &[i64],
) -> (StatusCode, Value) {
    let payload = serde_json::json!({
        "name": "Bilder", "tags": [], "source": null, "time": null,
        "workMinutes": null, "overallMinutes": null, "sizeNumber": null,
        "sizeText": null, "notes": [], "mainImage": main_image,
        "images": images, "sections": []
    });
    let (method, uri) = id.map_or_else(
        || ("POST", "/api/v1/recipes".to_string()),
        |id| ("PUT", format!("/api/v1/recipes/{id}")),
    );
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn test_recipe_rejects_foreign_and_unknown_image_ids() {
    let app = app(test_state().await);
    let (token_a, _) = register_test_user(&app, "A", "img496a@example.com", "Password123!").await;
    let (token_b, _) = register_test_user(&app, "B", "img496b@example.com", "Password123!").await;
    let foreign = upload_image_id(&app, &token_a, &test_png(b"496 private of A")).await;
    let own = upload_image_id(&app, &token_b, &test_png(b"496 own of B")).await;

    let (status, body) = send_recipe_with_images(&app, &token_b, None, None, &[own, foreign]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("images[1]:"),
        "field error must name the offending entry: {body}"
    );
    let (status, body) = send_recipe_with_images(&app, &token_b, None, Some(foreign), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("mainImage:")
    );
    let (status, _) = send_recipe_with_images(&app, &token_b, None, None, &[i64::MAX]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "unknown id");

    let (status, recipe) = send_recipe_with_images(&app, &token_b, None, Some(own), &[own]).await;
    assert_eq!(status, StatusCode::OK, "own images are fine");
    let r_id = recipe["id"].as_i64().unwrap();

    let (status, _) = send_recipe_with_images(&app, &token_b, Some(r_id), None, &[foreign]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "PUT gallery");
    let (status, _) =
        send_recipe_with_images(&app, &token_b, Some(r_id), Some(foreign), &[own]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "PUT mainImage");

    // The rejected PUTs changed nothing.
    let stored = get_recipe_json(&app, &token_b, r_id).await;
    assert_eq!(stored["mainImage"]["id"], own);
    assert_eq!(stored["images"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn test_recipe_editor_keeps_owner_images_but_adds_only_own() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token_o, _) = register_test_user(&app, "O", "img496o@example.com", "Password123!").await;
    let (token_e, _) = register_test_user(&app, "E", "img496e@example.com", "Password123!").await;
    let editor_id = me_id(&app, &token_e).await;
    let gallery = upload_image_id(&app, &token_o, &test_png(b"496 owner gallery")).await;
    let main = upload_image_id(&app, &token_o, &test_png(b"496 owner main")).await;
    let unattached = upload_image_id(&app, &token_o, &test_png(b"496 owner other")).await;
    let editors_own = upload_image_id(&app, &token_e, &test_png(b"496 editor own")).await;

    let (status, recipe) =
        send_recipe_with_images(&app, &token_o, None, Some(main), &[gallery]).await;
    assert_eq!(status, StatusCode::OK);
    let r_id = recipe["id"].as_i64().unwrap();
    add_recipe_member(&state, "recipe_editors", r_id, editor_id).await;

    let (status, _) =
        send_recipe_with_images(&app, &token_e, Some(r_id), Some(main), &[gallery]).await;
    assert_eq!(status, StatusCode::OK, "editor saves the owner's images");
    let (status, _) =
        send_recipe_with_images(&app, &token_e, Some(r_id), Some(gallery), &[main]).await;
    assert_eq!(status, StatusCode::OK, "attached images may switch roles");
    let (status, _) = send_recipe_with_images(
        &app,
        &token_e,
        Some(r_id),
        Some(gallery),
        &[main, unattached],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "owner's image that is not on this recipe"
    );
    let (status, _) = send_recipe_with_images(
        &app,
        &token_e,
        Some(r_id),
        Some(gallery),
        &[main, editors_own],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "editor adds an own image");
}

#[tokio::test]
async fn test_recipe_image_reuploaded_by_second_user_is_usable() {
    let app = app(test_state().await);
    let (token_a, _) = register_test_user(&app, "A", "img496r1@example.com", "Password123!").await;
    let (token_b, _) = register_test_user(&app, "B", "img496r2@example.com", "Password123!").await;
    let bytes = test_png(b"496 same photo from the same recipe page");
    let first = upload_image_id(&app, &token_a, &bytes).await;
    let second = upload_image_id(&app, &token_b, &bytes).await;
    assert_eq!(first, second, "content-addressed: same row");

    let (status, _) = send_recipe_with_images(&app, &token_b, None, Some(second), &[second]).await;
    assert_eq!(status, StatusCode::OK, "B uploaded the bytes too");
}

#[tokio::test]
async fn test_recipe_copy_keeps_source_images() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token_o, _) = register_test_user(&app, "O", "img496c1@example.com", "Password123!").await;
    let (token_v, _) = register_test_user(&app, "V", "img496c2@example.com", "Password123!").await;
    let viewer_id = me_id(&app, &token_v).await;
    let img = upload_image_id(&app, &token_o, &test_png(b"496 copy source")).await;
    let (status, recipe) = send_recipe_with_images(&app, &token_o, None, Some(img), &[img]).await;
    assert_eq!(status, StatusCode::OK);
    let r_id = recipe["id"].as_i64().unwrap();
    add_recipe_member(&state, "recipe_viewers", r_id, viewer_id).await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/recipes/{r_id}/copy"))
                .header(header::AUTHORIZATION, format!("Bearer {token_v}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let copy: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(copy["mainImage"]["id"], img);
    assert_eq!(copy["images"][0]["id"], img);
}

// ─── Copy with edited content (Foodly-FE #541) ──────────────────────────

/// Payload for `POST /recipes/{id}/copy` with a body: an edited draft of the source.
fn edited_copy_payload(name: &str, main_image: Option<i64>, images: &[i64]) -> Value {
    serde_json::json!({
        "name": name, "tags": [], "source": null, "time": null,
        "workMinutes": null, "overallMinutes": null, "sizeNumber": null,
        "sizeText": null, "notes": [], "mainImage": main_image, "images": images,
        "sections": [{
            "name": "Teig",
            "ingredients": [
                { "ingredient": null, "text": "Mehl", "amount": "500", "amountPrefix": null, "unit": "g" },
                { "ingredient": null, "text": "Hefe", "amount": "1", "amountPrefix": null, "unit": "Würfel" }
            ],
            "steps": ["Kneten"]
        }]
    })
}

/// Source recipe of `owner` with an image, shared read-only with a new viewer.
/// Returns `(source id, image id, viewer token)`.
async fn shared_copy_source(
    state: &AppState,
    app: &axum::Router,
    token_owner: &str,
    viewer_email: &str,
) -> (i64, i64, String) {
    let (token_v, _) = register_test_user(app, "V", viewer_email, "Password123!").await;
    let viewer_id = me_id(app, &token_v).await;
    let img = upload_image_id(app, token_owner, &test_png(viewer_email.as_bytes())).await;
    let (status, recipe) = send_recipe_with_images(app, token_owner, None, Some(img), &[img]).await;
    assert_eq!(status, StatusCode::OK);
    let r_id = recipe["id"].as_i64().unwrap();
    add_recipe_member(state, "recipe_viewers", r_id, viewer_id).await;
    (r_id, img, token_v)
}

#[tokio::test]
async fn test_recipe_copy_with_body_creates_edited_copy() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token_o, _) = register_test_user(&app, "O", "copy541a@example.com", "Password123!").await;
    let (r_id, img, token_v) =
        shared_copy_source(&state, &app, &token_o, "copy541b@example.com").await;
    let viewer_id = me_id(&app, &token_v).await;

    let (status, copy) = send_json(
        &app,
        "POST",
        &format!("/api/v1/recipes/{r_id}/copy"),
        Some(&token_v),
        Some(edited_copy_payload("Mein Hefeteig", Some(img), &[img])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    assert_ne!(copy["id"].as_i64().unwrap(), r_id);
    assert_eq!(copy["name"], "Mein Hefeteig", "no copy suffix with a body");
    assert_eq!(copy["owner"], viewer_id);
    assert_eq!(copy["editors"], serde_json::json!([]));
    assert_eq!(copy["viewers"], serde_json::json!([]));
    let ingredients = &copy["sections"][0]["ingredients"];
    assert_eq!(ingredients.as_array().unwrap().len(), 2);
    // "Hefe" is a catalog alias: saving links it (Foodly-FE #607).
    assert_eq!(ingredients[1]["ingredient"]["name"], "Frischhefe");
    assert_eq!(ingredients[1]["displayName"], "Hefe");
    assert!(ingredients[1]["text"].is_null());
    assert_eq!(copy["mainImage"]["id"], img, "source image may be reused");
    assert_eq!(copy["images"][0]["id"], img);

    let source = get_recipe_json(&app, &token_o, r_id).await;
    assert_eq!(source["name"], "Bilder", "source stays untouched");
}

#[tokio::test]
async fn test_recipe_copy_with_body_rejects_foreign_image_of_other_recipe() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token_o, _) = register_test_user(&app, "O", "copy541c@example.com", "Password123!").await;
    let (r_id, _, token_v) =
        shared_copy_source(&state, &app, &token_o, "copy541d@example.com").await;
    // Another recipe of the owner, also visible to the viewer, but not the copy source.
    let (other_id, other_img, _) =
        shared_copy_source(&state, &app, &token_o, "copy541e@example.com").await;
    add_recipe_member(
        &state,
        "recipe_viewers",
        other_id,
        me_id(&app, &token_v).await,
    )
    .await;

    for (main, gallery) in [(Some(other_img), vec![]), (None, vec![other_img])] {
        let (status, _) = send_json(
            &app,
            "POST",
            &format!("/api/v1/recipes/{r_id}/copy"),
            Some(&token_v),
            Some(edited_copy_payload("Fremd", main, &gallery)),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
}

#[tokio::test]
async fn test_recipe_copy_with_body_requires_read_access() {
    let app = app(test_state().await);
    let (token_o, _) = register_test_user(&app, "O", "copy541f@example.com", "Password123!").await;
    let (token_x, _) = register_test_user(&app, "X", "copy541g@example.com", "Password123!").await;
    let r_id = create_test_recipe(&app, &token_o, "Privat").await["id"]
        .as_i64()
        .unwrap();

    let (status, _) = send_json(
        &app,
        "POST",
        &format!("/api/v1/recipes/{r_id}/copy"),
        Some(&token_x),
        Some(edited_copy_payload("Geklaut", None, &[])),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = send_json(
        &app,
        "POST",
        "/api/v1/recipes/999999/copy",
        Some(&token_x),
        Some(edited_copy_payload("Nichts", None, &[])),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send_json(
        &app,
        "POST",
        &format!("/api/v1/recipes/{r_id}/copy"),
        Some(&token_x),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "same without a body");
}

#[tokio::test]
async fn test_recipe_copy_without_body_is_unchanged() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token_o, _) = register_test_user(&app, "O", "copy541h@example.com", "Password123!").await;
    let (r_id, img, token_v) =
        shared_copy_source(&state, &app, &token_o, "copy541i@example.com").await;

    let (status, copy) = send_json(
        &app,
        "POST",
        &format!("/api/v1/recipes/{r_id}/copy"),
        Some(&token_v),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(copy["name"], "Bilder (Copy)");
    assert_eq!(copy["owner"], me_id(&app, &token_v).await);
    assert_eq!(copy["viewers"], serde_json::json!([]));
    assert_eq!(copy["mainImage"]["id"], img);
}

#[tokio::test]
async fn test_recipe_copy_empty_json_body_is_plain_copy_and_bad_json_is_400() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "O", "copy541j@example.com", "Password123!").await;
    let r_id = create_test_recipe(&app, &token, "Suppe").await["id"]
        .as_i64()
        .unwrap();

    let copy_with_body = |body: &'static str| {
        let app = app.clone();
        let token = token.clone();
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/api/v1/recipes/{r_id}/copy"))
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };

    let (status, copy) = copy_with_body("").await;
    assert_eq!(status, StatusCode::OK, "JSON header without body: 1:1 copy");
    assert_eq!(copy["name"], "Suppe (Copy)");

    let (status, _) = copy_with_body("{not json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = copy_with_body(r#"{"tags": []}"#).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "missing name");
}

#[tokio::test]
async fn test_recipe_may_use_own_profile_picture_bytes() {
    let app = app(test_state().await);
    let (token_a, _) = register_test_user(&app, "A", "img496p1@example.com", "Password123!").await;
    let (token_b, _) = register_test_user(&app, "B", "img496p2@example.com", "Password123!").await;
    let bytes = test_png(b"496 photo that B also uses as profile picture");
    let id = upload_image_id(&app, &token_a, &bytes).await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/users/me/profile-picture")
                .header(header::AUTHORIZATION, format!("Bearer {token_b}"))
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let (status, _) = send_recipe_with_images(&app, &token_b, None, Some(id), &[]).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "B uploaded the bytes as profile picture"
    );
}

// ─── Upload types, tag icons, script-blocking headers (Foodly-FE #497) ──

fn assert_no_script_headers(headers: &axum::http::HeaderMap) {
    assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(
        headers.get("content-security-policy").unwrap(),
        "sandbox; default-src 'none'"
    );
}

/// SVG and HTML disguised as PNG via the request header.
fn script_payloads() -> [&'static [u8]; 3] {
    [
        b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
        b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"alert(1)\"/>",
        b"<!DOCTYPE html><html><body><script>alert(1)</script>GIF89a</body></html>",
    ]
}

#[tokio::test]
async fn test_uploads_reject_svg_and_html_despite_content_type() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "U", "up497@example.com", "Password123!").await;
    for payload in script_payloads() {
        for uri in ["/api/v1/images", "/api/v1/users/me/profile-picture"] {
            let method = if uri.ends_with("profile-picture") {
                "PUT"
            } else {
                "POST"
            };
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(header::CONTENT_TYPE, "image/png")
                        .body(Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{method} {uri} must refuse {}",
                String::from_utf8_lossy(payload)
            );
        }
    }
}

#[tokio::test]
async fn test_image_response_has_no_script_headers() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "U", "hdr497@example.com", "Password123!").await;
    let hash = upload_test_image(&app, &token, &test_png(b"497 header check")).await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/images/{hash}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_no_script_headers(response.headers());
}

/// PNG magic followed by HTML passes the magic-byte check by design; it is
/// served as `image/png` with nosniff and a sandbox, so it never runs as HTML.
#[tokio::test]
async fn test_png_prefixed_html_is_served_as_inert_png() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "U", "poly497@example.com", "Password123!").await;
    let hash = upload_test_image(
        &app,
        &token,
        &test_png(b"<html><script>alert(document.cookie)</script></html>"),
    )
    .await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/images/{hash}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_no_script_headers(response.headers());

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/images/{hash}"))
                .header(header::IF_NONE_MATCH, format!("\"{hash}\""))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_no_script_headers(response.headers());
}

// ─── Upload rate limit, storage quota, profile-picture cleanup (#499) ──

/// `PUT /users/me/profile-picture` as `token` with `bytes`.
async fn put_profile_picture(app: &axum::Router, token: &str, bytes: Vec<u8>) -> StatusCode {
    app.clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/users/me/profile-picture")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(bytes))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

async fn image_status(app: &axum::Router, hash: &str) -> StatusCode {
    app.clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/images/{hash}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

fn image_file_exists(state: &AppState, hash: &str) -> bool {
    foodly_backend::services::storage::get_image_path(&state.image_storage_path, hash)
        .unwrap()
        .exists()
}

fn sha256_hex(bytes: &[u8]) -> String {
    foodly_backend::services::storage::hash_bytes(bytes)
}

#[tokio::test]
async fn test_profile_picture_upload_is_rate_limited() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) = register_test_user(&app, "U", "rate499@example.com", "Password123!").await;
    let user_id = me_id(&app, &token).await;

    // The full app runs with RATE_LIMIT_MODE=disabled in tests (oneshot has
    // no peer address), so mount the users router with the direct mode and
    // supply peer address and user id like the server and auth middleware do.
    let users = foodly_backend::api::rest::users::router_with_rate_limit(
        foodly_backend::RateLimitMode::Direct,
    )
    .with_state(state);
    let peer: std::net::SocketAddr = "203.0.113.7:4000".parse().unwrap();
    let mut statuses = Vec::new();
    for i in 0..11 {
        let mut request = Request::builder()
            .method("PUT")
            .uri("/me/profile-picture")
            .header(header::CONTENT_TYPE, "image/png")
            .body(Body::from(test_png(format!("499 rate {i}").as_bytes())))
            .unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        request.extensions_mut().insert(user_id);
        statuses.push(users.clone().oneshot(request).await.unwrap().status());
    }
    assert!(
        statuses[..10].iter().all(|s| *s == StatusCode::OK),
        "burst of 10 allowed: {statuses:?}"
    );
    assert_eq!(statuses[10], StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn test_upload_quota_returns_413() {
    let mut state = test_state().await;
    state.upload_quota_bytes = 100;
    let app = app(state);
    let (token, _) = register_test_user(&app, "U", "quota499@example.com", "Password123!").await;
    let first = test_png(&[b'a'; 60]);
    upload_test_image(&app, &token, &first).await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/images")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(test_png(&[b'b'; 60])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "QUOTA_EXCEEDED");

    assert_eq!(
        put_profile_picture(&app, &token, test_png(&[b'c'; 60])).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // Known bytes take no new space.
    assert_eq!(
        put_profile_picture(&app, &token, first).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn test_replaced_profile_picture_is_deleted_unless_used() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) = register_test_user(&app, "U", "pp499@example.com", "Password123!").await;

    let old = test_png(b"499 old profile picture");
    let old_hash = sha256_hex(&old);
    assert_eq!(put_profile_picture(&app, &token, old).await, StatusCode::OK);
    assert!(image_file_exists(&state, &old_hash));
    assert_eq!(
        put_profile_picture(&app, &token, test_png(b"499 new profile picture")).await,
        StatusCode::OK
    );
    assert!(!image_file_exists(&state, &old_hash), "old file removed");
    assert_eq!(image_status(&app, &old_hash).await, StatusCode::NOT_FOUND);

    // A picture that is also a recipe's main image stays.
    let shared = test_png(b"499 profile picture also used in a recipe");
    let shared_hash = sha256_hex(&shared);
    let shared_id = upload_image_id(&app, &token, &shared).await;
    let (status, _) = send_recipe_with_images(&app, &token, None, Some(shared_id), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        put_profile_picture(&app, &token, shared).await,
        StatusCode::OK
    );
    assert_eq!(
        put_profile_picture(&app, &token, test_png(b"499 newest profile picture")).await,
        StatusCode::OK
    );
    assert!(image_file_exists(&state, &shared_hash), "shared file kept");
    assert_eq!(image_status(&app, &shared_hash).await, StatusCode::OK);

    // Deleting the picture cleans up too.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/users/me/profile-picture")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(!image_file_exists(
        &state,
        &sha256_hex(&test_png(b"499 newest profile picture"))
    ));
}

#[tokio::test]
async fn test_profile_picture_shared_with_other_user_is_kept() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token_a, _) = register_test_user(&app, "A", "pp499a@example.com", "Password123!").await;
    let (token_b, _) = register_test_user(&app, "B", "pp499b@example.com", "Password123!").await;
    let bytes = test_png(b"499 same picture for two users");
    let hash = sha256_hex(&bytes);
    assert_eq!(
        put_profile_picture(&app, &token_a, bytes.clone()).await,
        StatusCode::OK
    );
    assert_eq!(
        put_profile_picture(&app, &token_b, bytes).await,
        StatusCode::OK
    );
    assert_eq!(
        put_profile_picture(&app, &token_a, test_png(b"499 A moves on")).await,
        StatusCode::OK
    );
    assert!(image_file_exists(&state, &hash), "B still uses it");
    assert_eq!(image_status(&app, &hash).await, StatusCode::OK);
}

/// Foodly-FE #970: without its `images` row the picture is still removed or replaced; the file stays.
#[tokio::test]
async fn test_profile_picture_without_images_row() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) = register_test_user(&app, "U", "pp970@example.com", "Password123!").await;
    let picture = async |token: &str| {
        let (_, me) = send_json(&app, "GET", "/api/v1/users/me", Some(token), None).await;
        me["profilePicture"].clone()
    };

    let replaced = test_png(b"970 replaced without a row");
    let deleted = test_png(b"970 deleted without a row");
    assert_eq!(
        put_profile_picture(&app, &token, replaced.clone()).await,
        StatusCode::OK
    );
    exec_sql(&state, "DELETE FROM images").await;
    assert_eq!(
        put_profile_picture(&app, &token, deleted.clone()).await,
        StatusCode::OK
    );
    assert_eq!(picture(&token).await, sha256_hex(&deleted));
    assert!(image_file_exists(&state, &sha256_hex(&replaced)));

    exec_sql(&state, "DELETE FROM images").await;
    let uri = "/api/v1/users/me/profile-picture";
    let (status, _) = send_json(&app, "DELETE", uri, Some(&token), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(picture(&token).await, Value::Null);
    assert!(image_file_exists(&state, &sha256_hex(&deleted)));
}

#[tokio::test]
async fn test_old_profile_picture_kept_when_in_gallery_or_uploaded_by_others() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token_a, _) = register_test_user(&app, "A", "pp499g1@example.com", "Password123!").await;
    let (token_b, _) = register_test_user(&app, "B", "pp499g2@example.com", "Password123!").await;

    let gallery = test_png(b"499 picture also in a recipe gallery");
    let gallery_id = upload_image_id(&app, &token_a, &gallery).await;
    let (status, _) = send_recipe_with_images(&app, &token_a, None, None, &[gallery_id]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        put_profile_picture(&app, &token_a, gallery.clone()).await,
        StatusCode::OK
    );

    let co_uploaded = test_png(b"499 picture B uploaded as well");
    assert_eq!(
        put_profile_picture(&app, &token_a, co_uploaded.clone()).await,
        StatusCode::OK
    );
    assert!(
        image_file_exists(&state, &sha256_hex(&gallery)),
        "gallery image kept"
    );
    upload_image_id(&app, &token_b, &co_uploaded).await;

    assert_eq!(
        put_profile_picture(&app, &token_a, test_png(b"499 A final picture")).await,
        StatusCode::OK
    );
    let hash = sha256_hex(&co_uploaded);
    assert!(image_file_exists(&state, &hash), "B uploaded it too");
    assert_eq!(image_status(&app, &hash).await, StatusCode::OK);
}

#[tokio::test]
async fn test_profile_picture_swap_works_at_quota() {
    let mut state = test_state().await;
    state.upload_quota_bytes = 100;
    let app = app(state);
    let (token, _) = register_test_user(&app, "U", "swap499@example.com", "Password123!").await;
    assert_eq!(
        put_profile_picture(&app, &token, test_png(&[b'a'; 80])).await,
        StatusCode::OK
    );
    assert_eq!(
        put_profile_picture(&app, &token, test_png(&[b'b'; 80])).await,
        StatusCode::OK,
        "the old picture's bytes are freed by the swap"
    );
}

// --- Ingredient catalog (Foodly-FE #530) ---

async fn get_ingredients(
    app: &axum::Router,
    token: &str,
    if_none_match: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, axum::body::Bytes) {
    let mut request = Request::builder()
        .uri("/api/v1/ingredients")
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    if let Some(tag) = if_none_match {
        request = request.header(header::IF_NONE_MATCH, tag);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body)
}

/// Removes the starter list (migration 015) for tests that build their own catalog.
async fn empty_ingredient_catalog(state: &AppState) {
    exec_sql(state, "DELETE FROM ingredients;").await;
}

async fn try_exec_sql(state: &AppState, sql: &str) -> Result<(), String> {
    let mut conn = state.pool.get().await.unwrap();
    conn.batch_execute(sql).await.map_err(|e| e.to_string())
}

#[tokio::test]
async fn test_ingredient_catalog_fields_and_nulls() {
    let state = test_state().await;
    empty_ingredient_catalog(&state).await;
    let app = app(state.clone());
    let (token, _) =
        register_test_user(&app, "Catalog", "catalog530@example.com", "password123").await;

    exec_sql(
        &state,
        "INSERT INTO ingredients (id, name, name_plural, weight_plural, category,
             density_g_per_ml, piece_weight_g, kcal_100g, fat_100g, carbs_100g, sugar_100g,
             protein_100g, fiber_100g, salt_100g, nutrition_source, saturated_fat_100g)
         OVERRIDING SYSTEM VALUE VALUES
             (12, 'Zwiebel', 'Zwiebeln', true, 'gemuese', 1.035, 80, 40, 0.1, 9.3, 4.2,
              1.1, 1.7, 0.01, 'USDA FDC 170000', 0.04),
             (13, 'Salz', NULL, NULL, 'gewuerze', NULL, NULL, NULL, NULL, NULL, NULL,
              NULL, NULL, NULL, NULL, NULL),
             (14, 'Hähnchenbrust', 'Hähnchenbrüste', false, 'fleisch', NULL, NULL, 110, NULL,
              NULL, NULL, 23.1, NULL, NULL, NULL, NULL);
         INSERT INTO ingredients (id, name) OVERRIDING SYSTEM VALUE VALUES (15, 'Altbestand');
         INSERT INTO ingredient_aliases (ingredient_id, alias) VALUES (12, 'Gemüsezwiebel'), (12, 'Speisezwiebel');
         INSERT INTO ingredient_unit_weights (ingredient_id, unit, grams) VALUES (12, '  Stück. ', 80), (12, 'EL', 10);",
    )
    .await;

    let (status, _, body) = get_ingredients(&app, &token, None).await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        json.get("nextCursor").is_none(),
        "the catalog is unpaginated"
    );
    let data = json["data"].as_array().unwrap();
    assert_eq!(data.len(), 4);

    assert_eq!(
        data[0],
        serde_json::json!({
            "id": 12, "name": "Zwiebel", "plural": "Zwiebeln", "weightPlural": true,
            "category": "gemuese", "aliases": ["Gemüsezwiebel", "Speisezwiebel"],
            "densityGPerMl": 1.035, "pieceWeightG": 80.0,
            "unitWeights": [{ "unit": "el", "grams": 10.0 }, { "unit": "stück", "grams": 80.0 }],
            "nutritionPer100g": { "kcal": 40.0, "fat": 0.1, "saturatedFat": 0.0, "carbs": 9.3,
                                  "sugar": 4.2, "protein": 1.1, "fiber": 1.7, "salt": 0.01 },
            "nutritionSource": "USDA FDC 170000"
        })
    );
    // Everything unknown: null, never 0, and no nutrition object.
    assert_eq!(
        data[1],
        serde_json::json!({
            "id": 13, "name": "Salz", "plural": null, "weightPlural": null,
            "category": "gewuerze", "aliases": [], "densityGPerMl": null, "pieceWeightG": null,
            "unitWeights": [], "nutritionPer100g": null, "nutritionSource": null
        })
    );
    // Partly known nutrition: the object is there, the unknown values are null.
    assert_eq!(data[2]["weightPlural"], false);
    assert_eq!(
        data[2]["nutritionPer100g"],
        serde_json::json!({ "kcal": 110.0, "fat": null, "saturatedFat": null, "carbs": null,
                            "sugar": null, "protein": 23.1, "fiber": null, "salt": null })
    );
    // Rows that predate the new columns default to "sonstiges".
    assert_eq!(data[3]["name"], "Altbestand");
    assert_eq!(data[3]["category"], "sonstiges");
}

#[tokio::test]
async fn test_ingredient_catalog_etag() {
    let state = test_state().await;
    empty_ingredient_catalog(&state).await;
    let app = app(state.clone());
    let (token, _) =
        register_test_user(&app, "Catalog", "etag530@example.com", "password123").await;
    exec_sql(&state, "INSERT INTO ingredients (name) VALUES ('Zwiebel');").await;

    let (status, headers, _) = get_ingredients(&app, &token, None).await;
    assert_eq!(status, StatusCode::OK);
    let etag = headers[header::ETAG].to_str().unwrap().to_string();
    assert!(etag.starts_with('"') && etag.ends_with('"'));
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");

    for tag in [
        etag.clone(),
        format!("W/{etag}"),
        format!("\"other\", {etag}"),
        "*".into(),
    ] {
        let (status, headers, body) = get_ingredients(&app, &token, Some(&tag)).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "If-None-Match: {tag}");
        assert!(body.is_empty());
        assert_eq!(headers[header::ETAG].to_str().unwrap(), etag);
    }
    let (status, _, _) = get_ingredients(&app, &token, Some("\"other\"")).await;
    assert_eq!(status, StatusCode::OK);

    // Any change, also in a side table, gives a new ETag.
    exec_sql(
        &state,
        "INSERT INTO ingredient_aliases (ingredient_id, alias) SELECT id, 'Zwiebeln' FROM ingredients;",
    )
    .await;
    let (status, headers, _) = get_ingredients(&app, &token, Some(&etag)).await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(headers[header::ETAG].to_str().unwrap(), etag);
}

#[tokio::test]
async fn test_ingredient_catalog_constraints() {
    let state = test_state().await;
    empty_ingredient_catalog(&state).await;
    exec_sql(
        &state,
        "INSERT INTO ingredients (id, name) OVERRIDING SYSTEM VALUE VALUES (1, 'Zwiebel'), (2, 'Lauch');
         INSERT INTO ingredient_aliases (ingredient_id, alias) VALUES (1, 'Gemüsezwiebel');
         INSERT INTO ingredient_unit_weights (ingredient_id, unit, grams) VALUES (1, 'Stück', 80);",
    )
    .await;

    let rejected = [
        // An alias must not be any ingredient's name, in any case.
        "INSERT INTO ingredient_aliases (ingredient_id, alias) VALUES (2, 'zwiebel')",
        "UPDATE ingredient_aliases SET alias = 'LAUCH'",
        // ... and a name must not be an existing alias.
        "INSERT INTO ingredients (name) VALUES ('gemüsezwiebel')",
        "UPDATE ingredients SET name = 'Gemüsezwiebel' WHERE id = 2",
        // Unique case-insensitively.
        "INSERT INTO ingredients (name) VALUES ('ZWIEBEL')",
        "INSERT INTO ingredient_aliases (ingredient_id, alias) VALUES (2, 'GEMÜSEZWIEBEL')",
        // The unit is normalized before the primary key is checked.
        "INSERT INTO ingredient_unit_weights (ingredient_id, unit, grams) VALUES (1, ' stück.', 90)",
        "INSERT INTO ingredient_unit_weights (ingredient_id, unit, grams) VALUES (1, 'g', 0)",
        "INSERT INTO ingredients (name, category) VALUES ('Apfel', 'milchprodukte')",
        "INSERT INTO ingredients (name, weight_plural) VALUES ('Apfel', true)",
        "INSERT INTO ingredients (name, piece_weight_g) VALUES ('Apfel', 0)",
        "INSERT INTO ingredients (name, kcal_100g) VALUES ('Apfel', -1)",
        // Saturated fat is part of fat (024).
        "INSERT INTO ingredients (name, saturated_fat_100g) VALUES ('Apfel', -1)",
        "INSERT INTO ingredients (name, fat_100g, saturated_fat_100g) VALUES ('Apfel', 1, 1.1)",
        "INSERT INTO ingredients (name) VALUES ('  ')",
    ];
    for sql in rejected {
        assert!(
            try_exec_sql(&state, sql).await.is_err(),
            "must be rejected: {sql}"
        );
    }
    let err = try_exec_sql(
        &state,
        "INSERT INTO ingredient_aliases (ingredient_id, alias) VALUES (2, 'Zwiebel')",
    )
    .await
    .unwrap_err();
    assert!(err.contains("already an ingredient name"), "{err}");

    // Zero nutrition values are real values, and an alias may differ from names.
    try_exec_sql(
        &state,
        "INSERT INTO ingredients (name, name_plural, weight_plural, category, fat_100g, saturated_fat_100g)
             VALUES ('Apfel', 'Äpfel', true, 'obst', 0, 0);
         INSERT INTO ingredients (name, saturated_fat_100g) VALUES ('Unbekanntfett', 3);
         INSERT INTO ingredient_aliases (ingredient_id, alias) VALUES (2, 'Porree');",
    )
    .await
    .unwrap();

    // Deleting an ingredient removes its aliases and unit weights.
    exec_sql(&state, "DELETE FROM ingredients WHERE id = 1;").await;
    let mut conn = state.pool.get().await.unwrap();
    #[derive(diesel::QueryableByName)]
    struct Count {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        n: i64,
    }
    let left = diesel_async::RunQueryDsl::get_result::<Count>(
        diesel::sql_query(
            "SELECT (SELECT count(*) FROM ingredient_aliases WHERE ingredient_id = 1)
                  + (SELECT count(*) FROM ingredient_unit_weights WHERE ingredient_id = 1) AS n",
        ),
        &mut conn,
    )
    .await
    .unwrap();
    assert_eq!(left.n, 0);
    drop(conn);

    // The migration re-runs on every start without touching the data.
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    assert!(
        try_exec_sql(&state, "INSERT INTO ingredients (name) VALUES ('porree')")
            .await
            .is_err()
    );
}

/// Counts rows of the catalog tables; `name` narrows `ingredients` to one
/// name, case-insensitively.
async fn catalog_counts(state: &AppState, name: Option<&str>) -> (i64, i64, i64) {
    #[derive(diesel::QueryableByName)]
    struct Counts {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        ingredients: i64,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        aliases: i64,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        unit_weights: i64,
    }
    let mut conn = state.pool.get().await.unwrap();
    let counts = diesel_async::RunQueryDsl::get_result::<Counts>(
        diesel::sql_query(
            "SELECT (SELECT count(*) FROM ingredients WHERE $1::text IS NULL OR lower(name) = lower($1)) AS ingredients,
                    (SELECT count(*) FROM ingredient_aliases) AS aliases,
                    (SELECT count(*) FROM ingredient_unit_weights) AS unit_weights",
        )
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(name),
        &mut conn,
    )
    .await
    .unwrap();
    (counts.ingredients, counts.aliases, counts.unit_weights)
}

fn starter_list() -> Vec<Value> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/resources/data/ingredients.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Same rule as the trigger in 014 and `normalizeUnit` in the FE.
fn normalize_unit(unit: &str) -> String {
    let unit = unit.trim().to_lowercase();
    unit.strip_suffix('.').map(str::to_string).unwrap_or(unit)
}

/// Numbers are stored rounded to the column's scale (see 014), so compare
/// within half a unit of the last stored place.
fn assert_stored(name: &str, field: &str, api: &Value, json: &Value, places: i32) {
    match (api.as_f64(), json.as_f64()) {
        (None, None) => assert!(api.is_null() && json.is_null(), "{name}.{field}"),
        (Some(a), Some(j)) => assert!(
            (a - j).abs() <= 10f64.powi(-places).mul_add(0.5, 1e-9),
            "{name}.{field}: stored {a}, JSON {j}"
        ),
        _ => panic!("{name}.{field}: stored {api}, JSON {json}"),
    }
}

#[tokio::test]
async fn test_ingredient_starter_list_on_empty_database() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) =
        register_test_user(&app, "Catalog", "starter531@example.com", "password123").await;

    let list = starter_list();
    let (status, _, body) = get_ingredients(&app, &token, None).await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    let data = json["data"].as_array().unwrap();
    assert_eq!(data.len(), list.len());

    let by_name: std::collections::HashMap<&str, &Value> = data
        .iter()
        .map(|i| (i["name"].as_str().unwrap(), i))
        .collect();
    for expected in &list {
        let name = expected["name"].as_str().unwrap();
        let got = by_name
            .get(name)
            .unwrap_or_else(|| panic!("{name} missing"));
        for field in [
            "plural",
            "weightPlural",
            "category",
            "aliases",
            "nutritionSource",
        ] {
            assert_eq!(got[field], expected[field], "{name}.{field}");
        }
        assert_stored(
            name,
            "densityGPerMl",
            &got["densityGPerMl"],
            &expected["densityGPerMl"],
            3,
        );
        assert_stored(
            name,
            "pieceWeightG",
            &got["pieceWeightG"],
            &expected["pieceWeightG"],
            1,
        );
        match expected["nutritionPer100g"].as_object() {
            None => assert!(got["nutritionPer100g"].is_null(), "{name}"),
            Some(nutrition) => {
                for (key, value) in nutrition {
                    let places = if key == "salt" { 2 } else { 1 };
                    assert_stored(name, key, &got["nutritionPer100g"][key], value, places);
                }
            }
        }
        let mut expected_units: Vec<(String, f64)> = expected["unitWeights"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| {
                (
                    normalize_unit(w["unit"].as_str().unwrap()),
                    w["grams"].as_f64().unwrap(),
                )
            })
            .collect();
        expected_units.sort_by(|a, b| a.0.cmp(&b.0));
        let got_units = got["unitWeights"].as_array().unwrap();
        assert_eq!(got_units.len(), expected_units.len(), "{name}.unitWeights");
        for (got_unit, (unit, grams)) in got_units.iter().zip(&expected_units) {
            assert_eq!(got_unit["unit"], unit.as_str(), "{name}.unitWeights");
            assert_stored(name, unit, &got_unit["grams"], &Value::from(*grams), 1);
        }
    }

    // Samples from the issue.
    assert_eq!(by_name["Zwiebel"]["plural"], "Zwiebeln");
    assert_eq!(by_name["Zwiebel"]["weightPlural"], true);
    assert!(
        by_name["Knoblauch"]["unitWeights"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!({ "unit": "zehe", "grams": 4.0 }))
    );
    assert!(
        by_name["Knoblauch"]["aliases"]
            .as_array()
            .unwrap()
            .contains(&Value::from("Knoblauchzehe"))
    );
    assert!(by_name["Weizenmehl Type 405"]["plural"].is_null());

    // A second start, and a second run of the inserts themselves (claim
    // removed), add nothing.
    let counts = catalog_counts(&state, None).await;
    assert_eq!(counts.0, list.len() as i64);
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    assert_eq!(catalog_counts(&state, None).await, counts);
    exec_sql(
        &state,
        "DELETE FROM data_migrations WHERE name = '015_ingredient_starter_list';",
    )
    .await;
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    assert_eq!(catalog_counts(&state, None).await, counts);
}

/// Prod already has the 014 schema and possibly live ingredients when 015
/// first runs.
#[tokio::test]
async fn test_ingredient_starter_list_keeps_existing_entries() {
    let state = test_state().await;
    empty_ingredient_catalog(&state).await;
    exec_sql(
        &state,
        "DELETE FROM data_migrations WHERE name = '015_ingredient_starter_list';
         ALTER TABLE ingredients ALTER COLUMN id RESTART WITH 1;
         ALTER TABLE ingredient_aliases ALTER COLUMN id RESTART WITH 1;
         INSERT INTO ingredients (id, name) OVERRIDING SYSTEM VALUE
             VALUES (1, 'zwiebel'), (2, 'Altbestand'), (3, 'Salatgurke');
         INSERT INTO ingredient_aliases (id, ingredient_id, alias) OVERRIDING SYSTEM VALUE
             VALUES (1, 2, 'knoblauch'), (2, 2, 'Rinderhack');",
    )
    .await;
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();

    let list = starter_list();
    // "Zwiebel" exists, "Knoblauch" is a live alias: both are skipped. The
    // explicit ids above did not advance the identity sequences.
    let (ingredients, _, _) = catalog_counts(&state, None).await;
    assert_eq!(ingredients, list.len() as i64 + 1);
    assert_eq!(catalog_counts(&state, Some("Zwiebel")).await.0, 1);
    assert_eq!(catalog_counts(&state, Some("Knoblauch")).await.0, 0);
    assert_eq!(catalog_counts(&state, Some("Rinderhackfleisch")).await.0, 1);
    // "Gurke" is new, but its alias "Salatgurke" is a live name and stays one.
    assert_eq!(catalog_counts(&state, Some("Gurke")).await.0, 1);
    assert_eq!(catalog_counts(&state, Some("Salatgurke")).await.0, 1);

    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Text)]
        v: String,
    }
    let mut conn = state.pool.get().await.unwrap();
    let rows = diesel_async::RunQueryDsl::load::<Row>(
        diesel::sql_query(
            "SELECT name || '|' || coalesce(name_plural, '-') || '|' || category AS v FROM ingredients WHERE id = 1
             UNION ALL
             SELECT string_agg(alias, ',' ORDER BY lower(alias)) FROM ingredient_aliases WHERE ingredient_id = 2
             UNION ALL
             SELECT count(*)::text FROM ingredient_aliases a JOIN ingredients i ON i.id = a.ingredient_id
              WHERE i.name = 'Zwiebel' OR lower(a.alias) IN ('gemüsezwiebel', 'salatgurke')",
        ),
        &mut conn,
    )
    .await
    .unwrap();
    let rows: Vec<&str> = rows.iter().map(|r| r.v.as_str()).collect();
    // The live row is untouched, it keeps its aliases, and the skipped
    // entry's aliases are not attached anywhere.
    assert_eq!(rows, ["zwiebel|-|sonstiges", "knoblauch,Rinderhack", "0"]);
    drop(conn);

    // The collision triggers the migration switched off are active again.
    assert!(
        try_exec_sql(
            &state,
            "INSERT INTO ingredient_aliases (ingredient_id, alias) SELECT id, 'Gurke' FROM ingredients WHERE name = 'Altbestand'",
        )
        .await
        .is_err()
    );
    assert!(
        try_exec_sql(
            &state,
            "INSERT INTO ingredients (name) VALUES ('rinderhack')"
        )
        .await
        .is_err()
    );
}

/// The checked-in migration matches the JSON, and the JSON passes
/// check_ingredients.py (the generator runs it first).
#[test]
fn test_ingredient_starter_list_migration_is_generated_from_json() {
    let output = std::process::Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/resources/data/gen_ingredients_migration.py"
        ))
        .arg("--check")
        .output()
        .expect("python3 is needed to check the ingredient migration");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The unit tests of `apply_catalog_changes.py` (#704) run with `cargo test`,
/// including the check that the committed fixture SQL is what the script makes.
#[test]
fn test_apply_catalog_changes_unittests_704() {
    let output = std::process::Command::new("python3")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "-B",
            "-m",
            "unittest",
            "resources/data/test_apply_catalog_changes.py",
        ])
        .output()
        .expect("python3 is needed for the catalog change list tests");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// ─── Catalog aliases and "Stange" (Foodly-FE #612) ──────────────────────

/// The aliases and the unit weight 022 adds, as (ingredient, alias).
const ALIASES_612: &[(&str, &str)] = &[
    ("Magerquark", "Quark"),
    ("Magerquark", "Speisequark"),
    ("Blattgelatine", "Gelatine"),
    ("Vanillepuddingpulver", "Puddingpulver"),
    ("Vanillepuddingpulver", "Vanillepudding"),
    ("Vanillepuddingpulver", "Sahnepuddingpulver"),
    ("Vanillepuddingpulver", "Puddingpulver Sahne"),
    ("Paprikapulver edelsüß", "Paprikagewürz"),
    ("Frühlingszwiebel", "Lauchzwiebeln"),
    ("Knoblauch", "Knoblauchzehen"),
    ("Karotte", "Möhren"),
    ("Paprika", "Paprikaschoten"),
    ("Brötchen", "Semmeln"),
    ("Weizentortilla", "Wraps"),
    ("Gewürznelke", "Nelken"),
    ("Chilischote", "Chilli"),
    ("Crème fraîche", "Creme fraiche"),
    ("Crème fraîche", "Crème fraiche"),
    ("Gelierzucker 1:1", "Gelierzucker"),
    ("Kichererbsen aus der Dose", "Kichererbsen"),
];

/// Turns the database back into one where 015 ran before #612: the new
/// aliases, "Stange" and the 022 claim are gone.
async fn undo_612(state: &AppState) {
    let aliases = ALIASES_612
        .iter()
        .map(|(_, alias)| format!("'{}'", alias.to_lowercase()))
        .collect::<Vec<_>>()
        .join(", ");
    exec_sql(
        state,
        &format!(
            "DELETE FROM ingredient_aliases WHERE lower(alias) IN ({aliases});
             DELETE FROM ingredient_unit_weights w USING ingredients i
              WHERE i.id = w.ingredient_id AND i.name = 'Frühlingszwiebel' AND w.unit = 'stange';
             DELETE FROM data_migrations WHERE name = '022_ingredient_aliases';"
        ),
    )
    .await;
}

/// name → (aliases, unitWeights) as `GET /ingredients` returns them.
async fn catalog_aliases_and_units(
    app: &axum::Router,
    token: &str,
) -> std::collections::HashMap<String, (Value, Value)> {
    let (status, _, body) = get_ingredients(app, token, None).await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    json["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["name"].as_str().unwrap().to_string(),
                (i["aliases"].clone(), i["unitWeights"].clone()),
            )
        })
        .collect()
}

#[tokio::test]
async fn test_ingredient_aliases_612_on_database_from_before() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) =
        register_test_user(&app, "Catalog", "aliases612@example.com", "password123").await;

    // A fresh database got everything from the regenerated 015 already, and
    // 022 found nothing to add.
    let fresh = catalog_aliases_and_units(&app, &token).await;
    for (name, alias) in ALIASES_612 {
        assert!(
            fresh[*name]
                .0
                .as_array()
                .unwrap()
                .contains(&Value::from(*alias)),
            "{name} lacks {alias}"
        );
    }
    let spring_onion = &fresh["Frühlingszwiebel"].1;
    assert_eq!(
        spring_onion,
        &serde_json::json!([{ "unit": "bd", "grams": 120.0 }, { "unit": "stange", "grams": 15.0 }])
    );
    // The backend does not convert units; the FE maps "Stangen" to "stange",
    // so "4 Stangen Lauchzwiebeln" becomes 4 × 15 g there.
    assert_eq!(4.0 * spring_onion[1]["grams"].as_f64().unwrap(), 60.0);

    // On a database from before #612, 022 brings the catalog to the same
    // state, aliases in JSON order included.
    undo_612(&state).await;
    let before = catalog_counts(&state, None).await;
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    assert_eq!(catalog_aliases_and_units(&app, &token).await, fresh);
    let after = catalog_counts(&state, None).await;
    assert_eq!(
        after,
        (before.0, before.1 + ALIASES_612.len() as i64, before.2 + 1)
    );

    // A second start, and a second run of the inserts (claim removed), add
    // nothing.
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    exec_sql(
        &state,
        "DELETE FROM data_migrations WHERE name = '022_ingredient_aliases';",
    )
    .await;
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    assert_eq!(catalog_counts(&state, None).await, after);
    assert_eq!(catalog_aliases_and_units(&app, &token).await, fresh);
}

/// Live data may already use some of the forms: they are skipped without an
/// error, and existing rows stay as they are.
#[tokio::test]
async fn test_ingredient_aliases_612_skips_taken_forms() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) =
        register_test_user(&app, "Catalog", "aliases612b@example.com", "password123").await;

    undo_612(&state).await;
    exec_sql(
        &state,
        "INSERT INTO ingredients (name) VALUES ('quark');
         INSERT INTO ingredients (name, name_plural, weight_plural) VALUES ('Bundmöhre', 'Möhren', true);
         INSERT INTO ingredient_aliases (ingredient_id, alias)
             SELECT id, 'WRAPS' FROM ingredients WHERE name = 'Paprika';
         INSERT INTO ingredient_unit_weights (ingredient_id, unit, grams)
             SELECT id, 'Stange.', 20 FROM ingredients WHERE name = 'Frühlingszwiebel';",
    )
    .await;
    let before = catalog_aliases_and_units(&app, &token).await;
    let counts = catalog_counts(&state, None).await;

    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();

    let after = catalog_aliases_and_units(&app, &token).await;
    let skipped = ["Quark", "Möhren", "Wraps"];
    for (name, alias) in ALIASES_612 {
        let has = after[*name]
            .0
            .as_array()
            .unwrap()
            .contains(&Value::from(*alias));
        assert_eq!(has, !skipped.contains(alias), "{name} / {alias}");
    }
    // Existing entries keep their aliases (only additions at the end) and
    // units; the live "Stange." (stored as "stange") keeps its 20 g.
    for (name, (aliases, units)) in &before {
        let (new_aliases, new_units) = &after[name];
        let old = aliases.as_array().unwrap();
        assert_eq!(
            &new_aliases.as_array().unwrap()[..old.len()],
            &old[..],
            "{name}"
        );
        assert_eq!(new_units, units, "{name}");
    }
    assert!(
        after["Paprika"]
            .0
            .as_array()
            .unwrap()
            .contains(&Value::from("WRAPS"))
    );
    assert_eq!(
        after["quark"],
        (serde_json::json!([]), serde_json::json!([]))
    );
    assert_eq!(
        after["Frühlingszwiebel"].1,
        serde_json::json!([{ "unit": "bd", "grams": 120.0 }, { "unit": "stange", "grams": 20.0 }])
    );
    assert_eq!(
        catalog_counts(&state, None).await,
        (counts.0, counts.1 + ALIASES_612.len() as i64 - 3, counts.2)
    );
}

/// A migration generated by `apply_catalog_changes.py` (Foodly-FE #704), here
/// from the fixture list, applied to a database with live recipes.
#[tokio::test]
async fn test_catalog_change_list_migration_704() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) =
        register_test_user(&app, "Catalog", "changes704@example.com", "password123").await;
    let line = |text: &str| serde_json::json!({ "text": text, "amount": "1" });
    let (status, created) = send_json(
        &app,
        "POST",
        "/api/v1/recipes",
        Some(&token),
        Some(serde_json::json!({
            "name": "Fixture", "notes": [], "images": [],
            "sections": [{ "name": null, "steps": [], "ingredients": [
                line("Fixwurz, gehackt"),
                line("  Fixturezwiebeln "),
                line("Möhrenzwiebel"),
                line("FIXTUREZWIEBELN"),
                line("Anderes"),
            ] }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = created["id"].as_i64().unwrap();
    // A line that matches a key but is linked already must stay as it is.
    exec_sql(
        &state,
        "UPDATE recipe_ingredients SET ingredient_id = \
             (SELECT id FROM ingredients WHERE name = 'Knoblauch') WHERE text = 'FIXTUREZWIEBELN'",
    )
    .await;

    let sql = include_str!("fixtures/catalog_changes_example.sql");
    exec_sql(&state, sql).await;

    let lines = |recipe: &Value| -> Vec<(Value, Value, Value)> {
        recipe["sections"][0]["ingredients"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                (
                    l["ingredient"]["name"].clone(),
                    l["text"].clone(),
                    l["displayName"].clone(),
                )
            })
            .collect()
    };
    let expected = vec![
        // Suffix kept as text, the alias as entered as display name (set after 023's trigger).
        ("Fixturewurzel".into(), "gehackt".into(), "Fixwurz".into()),
        ("Zwiebel".into(), Value::Null, "Fixturezwiebel".into()),
        // "Möhren" is Karotte's alias: skipped, so no display name.
        ("Zwiebel".into(), Value::Null, Value::Null),
        ("Knoblauch".into(), "FIXTUREZWIEBELN".into(), Value::Null),
        (Value::Null, "Anderes".into(), Value::Null),
    ];
    assert_eq!(lines(&get_recipe_json(&app, &token, id).await), expected);

    let catalog = catalog_aliases_and_units(&app, &token).await;
    assert_eq!(
        catalog["Fixturewurzel"],
        (
            serde_json::json!(["Fixwurz"]),
            serde_json::json!([{ "unit": "stück", "grams": 50.0 }])
        )
    );
    assert!(
        catalog["Zwiebel"]
            .0
            .as_array()
            .unwrap()
            .contains(&Value::from("Fixturezwiebel"))
    );
    assert!(
        !catalog["Zwiebel"]
            .0
            .as_array()
            .unwrap()
            .contains(&Value::from("Möhren"))
    );
    assert!(
        catalog["Karotte"]
            .0
            .as_array()
            .unwrap()
            .contains(&Value::from("Möhren"))
    );
    let (_, ingredients) = send_json(&app, "GET", "/api/v1/ingredients", Some(&token), None).await;
    let new = ingredients["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "Fixturewurzel")
        .unwrap();
    assert_eq!(new["plural"], "Fixturewurzeln");
    assert_eq!(new["nutritionPer100g"]["saturatedFat"], 0.1);

    // The claim: a second run changes nothing, even with a matching unlinked line.
    exec_sql(
        &state,
        "UPDATE recipe_ingredients SET text = 'Möhrenzwiebel' WHERE text = 'Anderes'",
    )
    .await;
    exec_sql(&state, sql).await;
    let after = lines(&get_recipe_json(&app, &token, id).await);
    assert_eq!(after[4], (Value::Null, "Möhrenzwiebel".into(), Value::Null));
    assert_eq!(after[..4], expected[..4]);
}

// ─── Saturated fat (Foodly-FE #618) ─────────────────────────────────────

/// `saturatedFat` per ingredient name as `GET /ingredients` returns it.
async fn saturated_fat_by_name(
    app: &axum::Router,
    token: &str,
) -> std::collections::HashMap<String, Value> {
    let (status, _, body) = get_ingredients(app, token, None).await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    json["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["name"].as_str().unwrap().to_string(),
                i["nutritionPer100g"]["saturatedFat"].clone(),
            )
        })
        .collect()
}

#[tokio::test]
async fn test_saturated_fat_618_filled_from_json() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) =
        register_test_user(&app, "Catalog", "satfat618@example.com", "password123").await;

    // Fresh database: every JSON value arrives, at the scale of fat_100g.
    let fresh = saturated_fat_by_name(&app, &token).await;
    let mut with_value = 0;
    for entry in starter_list() {
        let name = entry["name"].as_str().unwrap();
        let json = &entry["nutritionPer100g"]["saturatedFat"];
        assert_stored(name, "saturatedFat", &fresh[name], json, 1);
        with_value += usize::from(!json.is_null());
    }
    assert_eq!(with_value, 660);
    assert_eq!(fresh["Butter"], 50.5, "50.49 at the scale of fat_100g");

    // A database from before 024 with data: no column, no claim; one value
    // set by hand later, one entry whose live fat is lower than the JSON
    // value (its row must not break the start) and one without fat (no
    // saturated fat without fat).
    exec_sql(
        &state,
        "ALTER TABLE ingredients DROP COLUMN saturated_fat_100g;
         DELETE FROM data_migrations WHERE name = '024_ingredient_saturated_fat';
         UPDATE ingredients SET fat_100g = 1 WHERE name = 'Kakaopulver';
         UPDATE ingredients SET fat_100g = NULL WHERE name = 'Erdnussbutter';",
    )
    .await;
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    let mut expected = fresh.clone();
    expected.insert("Kakaopulver".into(), Value::Null);
    expected.insert("Erdnussbutter".into(), Value::Null);
    assert_eq!(saturated_fat_by_name(&app, &token).await, expected);

    // An existing value is never overwritten, and a second run (claim
    // removed) changes nothing else.
    exec_sql(
        &state,
        "UPDATE ingredients SET saturated_fat_100g = 1 WHERE name = 'Butter';
         DELETE FROM data_migrations WHERE name = '024_ingredient_saturated_fat';",
    )
    .await;
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    expected.insert("Butter".into(), Value::from(1.0));
    assert_eq!(saturated_fat_by_name(&app, &token).await, expected);
}

// ─── Spelling of linked ingredients, auto-linking (Foodly-FE #607) ──────

mod display_name {
    use super::*;
    use serde_json::json;

    fn recipe(lines: Value) -> Value {
        json!({
            "name": "Brot",
            "notes": [],
            "images": [],
            "sections": [{ "name": null, "steps": [], "ingredients": lines }]
        })
    }

    fn line(ingredient: Option<i64>, text: Option<&str>, display_name: Option<&str>) -> Value {
        let mut line = json!({
            "ingredient": ingredient,
            "text": text,
            "amount": "500",
            "amountPrefix": null,
            "unit": "g"
        });
        if let Some(display_name) = display_name {
            line["displayName"] = Value::from(display_name);
        }
        line
    }

    /// `(ingredient id, ingredient name, text, displayName)` of each line.
    fn lines(recipe: &Value) -> Vec<(Value, Value, Value, Value)> {
        recipe["sections"][0]["ingredients"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                (
                    l["ingredient"]["id"].clone(),
                    l["ingredient"]["name"].clone(),
                    l["text"].clone(),
                    l["displayName"].clone(),
                )
            })
            .collect()
    }

    async fn setup() -> (AppState, axum::Router, String, i64, i64) {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) =
            register_test_user(&app, "Cook", "display607@example.com", "password123").await;
        let (_, _, body) = get_ingredients(&app, &token, None).await;
        let catalog: Value = serde_json::from_slice(&body).unwrap();
        let id = |name: &str| {
            catalog["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["name"] == name)
                .unwrap()["id"]
                .as_i64()
                .unwrap()
        };
        let (flour, onion) = (id("Weizenmehl Type 405"), id("Zwiebel"));
        (state, app, token, flour, onion)
    }

    async fn post(app: &axum::Router, token: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        send_json(app, "POST", uri, Some(token), Some(body)).await
    }

    #[tokio::test]
    async fn test_display_name_is_an_alias_in_catalog_spelling() {
        let (_, app, token, flour, onion) = setup().await;
        let (status, created) = post(
            &app,
            &token,
            "/api/v1/recipes",
            recipe(json!([
                line(Some(flour), None, Some("  mEHL ")),
                line(Some(flour), Some("gesiebt"), Some("weizenmehl type 405")),
                line(Some(onion), None, Some("ZWIEBELN")),
                line(Some(onion), None, None),
                line(Some(onion), None, Some("  ")),
            ])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let expected = vec![
            (
                json!(flour),
                json!("Weizenmehl Type 405"),
                Value::Null,
                json!("Mehl"),
            ),
            (
                json!(flour),
                json!("Weizenmehl Type 405"),
                json!("gesiebt"),
                Value::Null,
            ),
            (json!(onion), json!("Zwiebel"), Value::Null, Value::Null),
            (json!(onion), json!("Zwiebel"), Value::Null, Value::Null),
            (json!(onion), json!("Zwiebel"), Value::Null, Value::Null),
        ];
        assert_eq!(lines(&created), expected);
        let id = created["id"].as_i64().unwrap();
        assert_eq!(lines(&get_recipe_json(&app, &token, id).await), expected);

        // An old client sends no displayName: the spelling goes, as any
        // other field it does not send.
        let mut old = recipe(json!([line(Some(flour), None, None)]));
        old["sections"][0]["ingredients"][0]
            .as_object_mut()
            .unwrap()
            .remove("displayName");
        let (status, updated) = send_json(
            &app,
            "PUT",
            &format!("/api/v1/recipes/{id}"),
            Some(&token),
            Some(old),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_eq!(lines(&updated)[0].3, Value::Null);
    }

    #[tokio::test]
    async fn test_invalid_display_name_is_422() {
        let (_, app, token, flour, onion) = setup().await;
        let (_, existing) = post(&app, &token, "/api/v1/recipes", recipe(json!([]))).await;
        let id = existing["id"].as_i64().unwrap();
        for bad in [
            line(Some(flour), None, Some("Zwiebel")),
            line(Some(flour), None, Some("Gemüsezwiebel")),
            line(Some(onion), None, Some("Mehl")),
            line(Some(flour), None, Some("irgendwas")),
            line(None, Some("Mehl"), Some("Mehl")),
        ] {
            for (method, uri) in [
                ("POST", "/api/v1/recipes".to_string()),
                ("PUT", format!("/api/v1/recipes/{id}")),
                ("POST", format!("/api/v1/recipes/{id}/copy")),
            ] {
                let (status, body) = send_json(
                    &app,
                    method,
                    &uri,
                    Some(&token),
                    Some(recipe(json!([bad.clone()]))),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{method} {uri} {bad}"
                );
                assert_eq!(body["error"]["code"], "INVALID_DISPLAY_NAME", "{body}");
            }
        }
        // Nothing was written by the PUTs.
        assert_eq!(lines(&get_recipe_json(&app, &token, id).await), vec![]);
    }

    #[tokio::test]
    async fn test_free_text_is_linked_on_save() {
        let (state, app, token, flour, onion) = setup().await;
        // Forms shared by two entries: "Testbohnen" is the plural of one and
        // the name of another, "Testerbsen" a plural and another's alias.
        exec_sql(
            &state,
            "INSERT INTO ingredients (name, name_plural, weight_plural)
                 VALUES ('Testbohne', 'Testbohnen', true);
             INSERT INTO ingredients (name) VALUES ('Testbohnen');
             INSERT INTO ingredients (name, name_plural, weight_plural)
                 VALUES ('Testerbse', 'Testerbsen', true);
             INSERT INTO ingredient_aliases (ingredient_id, alias)
                 SELECT id, 'Testerbsen' FROM ingredients WHERE name = 'Testbohnen';",
        )
        .await;
        let free = json!([
            line(None, Some(" mehl "), None),
            line(None, Some("Zwiebeln"), None),
            line(None, Some("testbohnen"), None),
            line(None, Some("TESTERBSEN"), None),
            line(None, Some("Mehl, gesiebt"), None),
            line(Some(onion), Some("rot"), None),
        ]);
        let expected = vec![
            (
                json!(flour),
                json!("Weizenmehl Type 405"),
                Value::Null,
                json!("Mehl"),
            ),
            (json!(onion), json!("Zwiebel"), Value::Null, Value::Null),
            (Value::Null, Value::Null, json!("testbohnen"), Value::Null),
            (Value::Null, Value::Null, json!("TESTERBSEN"), Value::Null),
            (
                Value::Null,
                Value::Null,
                json!("Mehl, gesiebt"),
                Value::Null,
            ),
            (json!(onion), json!("Zwiebel"), json!("rot"), Value::Null),
        ];

        let (status, created) = post(&app, &token, "/api/v1/recipes", recipe(free.clone())).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        assert_eq!(lines(&created), expected);
        let line0 = &created["sections"][0]["ingredients"][0];
        assert_eq!(
            (&line0["amount"], &line0["unit"]),
            (&json!("500"), &json!("g"))
        );
        let id = created["id"].as_i64().unwrap();

        let (status, updated) = send_json(
            &app,
            "PUT",
            &format!("/api/v1/recipes/{id}"),
            Some(&token),
            Some(recipe(free.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_eq!(lines(&updated), expected);

        let (status, copied) = post(
            &app,
            &token,
            &format!("/api/v1/recipes/{id}/copy"),
            recipe(free),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{copied}");
        assert_eq!(lines(&copied), expected);
    }

    #[tokio::test]
    async fn test_copy_keeps_display_name() {
        let (state, app, token, flour, _) = setup().await;
        let (_, created) = post(
            &app,
            &token,
            "/api/v1/recipes",
            recipe(json!([line(Some(flour), None, Some("Mehl"))])),
        )
        .await;
        let id = created["id"].as_i64().unwrap();
        // A free-text line stored before auto-linking stays as it is in a
        // copy without body (1:1).
        exec_sql(
            &state,
            &format!(
                "INSERT INTO recipe_ingredients (section_id, text, position)
                 SELECT id, 'Zwiebeln', 1 FROM sections WHERE recipe_id = {id};"
            ),
        )
        .await;

        let (status, copied) = send_json(
            &app,
            "POST",
            &format!("/api/v1/recipes/{id}/copy"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{copied}");
        assert_eq!(
            lines(&copied),
            vec![
                (
                    json!(flour),
                    json!("Weizenmehl Type 405"),
                    Value::Null,
                    json!("Mehl")
                ),
                (Value::Null, Value::Null, json!("Zwiebeln"), Value::Null),
            ]
        );

        let source = get_recipe_json(&app, &token, id).await;
        let (status, copied) = post(&app, &token, &format!("/api/v1/recipes/{id}/copy"), {
            let mut body = source.clone();
            body["sections"][0]["ingredients"][0]["ingredient"] = json!(flour);
            body["sections"][0]["ingredients"][1]["ingredient"] = Value::Null;
            body
        })
        .await;
        assert_eq!(status, StatusCode::OK, "{copied}");
        assert_eq!(lines(&copied)[0].3, json!("Mehl"));
        assert_eq!(lines(&copied)[1].3, Value::Null);
    }

    #[tokio::test]
    async fn test_catalog_changes_clear_display_name() {
        let (state, app, token, flour, _) = setup().await;
        exec_sql(
            &state,
            "INSERT INTO ingredients (name) VALUES ('Testmehl');
             INSERT INTO ingredient_aliases (ingredient_id, alias)
                 SELECT id, 'Probemehl' FROM ingredients WHERE name = 'Testmehl';",
        )
        .await;
        let (_, created) = post(
            &app,
            &token,
            "/api/v1/recipes",
            recipe(json!([
                line(Some(flour), None, Some("Mehl")),
                line(Some(flour), None, Some("Weißmehl")),
                line(None, Some("probemehl"), None),
            ])),
        )
        .await;
        let id = created["id"].as_i64().unwrap();
        let spellings = |r: &Value| lines(r).into_iter().map(|l| l.3).collect::<Vec<_>>();
        assert_eq!(
            spellings(&created),
            vec![json!("Mehl"), json!("Weißmehl"), json!("Probemehl")]
        );

        // A change of case keeps the spelling, now in the new case; a removed
        // alias takes it away; a removed entry takes link and spelling.
        exec_sql(
            &state,
            "UPDATE ingredient_aliases SET alias = 'MEHL' WHERE alias = 'Mehl';
             DELETE FROM ingredient_aliases WHERE alias = 'Weißmehl';
             DELETE FROM ingredients WHERE name = 'Testmehl';",
        )
        .await;
        let after = get_recipe_json(&app, &token, id).await;
        assert_eq!(
            spellings(&after),
            vec![json!("MEHL"), Value::Null, Value::Null]
        );
        assert_eq!(lines(&after)[2].0, Value::Null);

        // The database refuses a spelling without a link.
        assert!(
            try_exec_sql(
                &state,
                "UPDATE recipe_ingredients SET display_name = 'x' WHERE ingredient_id IS NULL",
            )
            .await
            .is_err()
        );
    }

    /// Prod has recipes when 023 first runs; later starts run it again.
    #[tokio::test]
    async fn test_migration_with_existing_lines() {
        let (state, app, token, flour, _) = setup().await;
        exec_sql(
            &state,
            "DROP TRIGGER recipe_ingredients_clear_display_name ON recipe_ingredients;
             DROP TRIGGER ingredient_aliases_clear_display_names ON ingredient_aliases;
             ALTER TABLE recipe_ingredients DROP COLUMN display_name;",
        )
        .await;
        let mut conn = state.pool.get().await.unwrap();
        // The recipe API needs the column, so write the pre-023 rows directly.
        conn.batch_execute(&format!(
            "WITH r AS (INSERT INTO recipes (owner_id, name)
                        SELECT id, 'Alt' FROM users LIMIT 1 RETURNING id),
                  s AS (INSERT INTO sections (recipe_id, position) SELECT id, 0 FROM r RETURNING id)
             INSERT INTO recipe_ingredients (section_id, ingredient_id, text, position)
             SELECT s.id, v.ingredient_id, v.text, v.position FROM s,
                 (VALUES ({flour}::bigint, NULL::text, 0), (NULL, 'Zwiebeln', 1)) AS v (ingredient_id, text, position);"
        ))
        .await
        .unwrap();
        drop(conn);

        for _ in 0..2 {
            foodly_backend::db::run_migrations(&state.pool)
                .await
                .unwrap();
        }
        #[derive(diesel::QueryableByName)]
        struct Id {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            id: i64,
        }
        let mut conn = state.pool.get().await.unwrap();
        let id = diesel_async::RunQueryDsl::get_result::<Id>(
            diesel::sql_query("SELECT id FROM recipes WHERE name = 'Alt'"),
            &mut conn,
        )
        .await
        .unwrap()
        .id;
        drop(conn);
        // Existing lines stay as they were: no spelling, no auto-linking.
        assert_eq!(
            lines(&get_recipe_json(&app, &token, id).await),
            vec![
                (
                    json!(flour),
                    json!("Weizenmehl Type 405"),
                    Value::Null,
                    Value::Null
                ),
                (Value::Null, Value::Null, json!("Zwiebeln"), Value::Null),
            ]
        );
        // The check and both triggers are back.
        assert!(
            try_exec_sql(
                &state,
                "UPDATE recipe_ingredients SET display_name = 'x' WHERE ingredient_id IS NULL",
            )
            .await
            .is_err()
        );
        let (_, created) = post(
            &app,
            &token,
            "/api/v1/recipes",
            recipe(json!([
                line(Some(flour), None, Some("Weizenmehl")),
                line(Some(flour), None, Some("Mehl")),
            ])),
        )
        .await;
        let id = created["id"].as_i64().unwrap();
        let spellings = |r: &Value| lines(r).into_iter().map(|l| l.3).collect::<Vec<_>>();
        assert_eq!(
            spellings(&created),
            vec![json!("Weizenmehl"), json!("Mehl")]
        );
        exec_sql(
            &state,
            &format!(
                "DELETE FROM ingredient_aliases WHERE alias = 'Weizenmehl';
             UPDATE recipe_ingredients SET ingredient_id = NULL
              WHERE ingredient_id = {flour} AND display_name = 'Mehl';"
            ),
        )
        .await;
        let after = get_recipe_json(&app, &token, id).await;
        assert_eq!(spellings(&after), vec![Value::Null, Value::Null]);
        assert_eq!(lines(&after)[1].0, Value::Null);
    }
}

// ─── Orphaned image cleanup (Foodly-FE #554) ───────────────────────────

mod image_cleanup {
    use super::*;
    use foodly_backend::services::image_cleanup::{CleanupReport, cleanup_orphan_images};
    use foodly_backend::services::storage;

    /// State with its own storage directory, so file assertions cannot race
    /// other tests writing to `/tmp`.
    async fn cleanup_state(test: &str) -> AppState {
        let dir = std::env::temp_dir().join(format!(
            "foodly-cleanup-{}-{test}-{}",
            std::process::id(),
            DB_COUNTER.load(Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        AppState {
            image_storage_path: dir,
            ..test_state().await
        }
    }

    /// Moves the image's upload and releases `hours` into the past.
    async fn backdate(state: &AppState, image_id: i64, hours: i32) {
        let mut conn = state.pool.get().await.unwrap();
        conn.batch_execute(&format!(
            "UPDATE images SET uploaded_at = now() - interval '{hours} hours' WHERE id = {image_id};
             UPDATE image_releases SET released_at = now() - interval '{hours} hours'
             WHERE image_id = {image_id}"
        ))
        .await
        .unwrap();
    }

    async fn hash_of(state: &AppState, image_id: i64) -> String {
        use diesel::prelude::*;
        use diesel_async::RunQueryDsl;
        use foodly_backend::schema::images;
        let mut conn = state.pool.get().await.unwrap();
        images::table
            .find(image_id)
            .select(images::hash)
            .first(&mut conn)
            .await
            .unwrap()
    }

    async fn row_exists(state: &AppState, image_id: i64) -> bool {
        use diesel::prelude::*;
        use diesel_async::RunQueryDsl;
        use foodly_backend::schema::images;
        let mut conn = state.pool.get().await.unwrap();
        diesel::select(diesel::dsl::exists(images::table.find(image_id)))
            .get_result(&mut conn)
            .await
            .unwrap()
    }

    fn file_exists(state: &AppState, hash: &str) -> bool {
        storage::get_image_path(&state.image_storage_path, hash)
            .unwrap()
            .exists()
    }

    async fn run(state: &AppState) -> CleanupReport {
        cleanup_orphan_images(&state.pool, &state.image_storage_path, 24)
            .await
            .unwrap()
    }

    async fn user(app: &axum::Router, name: &str) -> String {
        register_test_user(app, name, &format!("{name}@cleanup.test"), "password123")
            .await
            .0
    }

    #[tokio::test]
    async fn old_orphan_is_deleted_with_its_file_and_young_one_stays() {
        let state = cleanup_state("orphan").await;
        let app = app(state.clone());
        let token = user(&app, "orphan").await;
        let bytes = test_png(b"old orphan");
        let old = upload_image_id(&app, &token, &bytes).await;
        let young = upload_image_id(&app, &token, &test_png(b"young orphan")).await;
        let old_hash = hash_of(&state, old).await;
        let young_hash = hash_of(&state, young).await;
        backdate(&state, old, 25).await;
        backdate(&state, young, 23).await;

        let report = run(&state).await;

        assert_eq!(report.images, 1);
        assert_eq!(report.files, 1);
        assert_eq!(report.bytes, bytes.len() as u64);
        assert_eq!(report.failed, 0);
        assert!(!row_exists(&state, old).await);
        assert!(!file_exists(&state, &old_hash));
        assert!(row_exists(&state, young).await);
        assert!(file_exists(&state, &young_hash));
    }

    #[tokio::test]
    async fn recipe_images_and_profile_picture_stay() {
        let state = cleanup_state("referenced").await;
        let app = app(state.clone());
        let token = user(&app, "referenced").await;
        let main = upload_image_id(&app, &token, &test_png(b"main")).await;
        let gallery = upload_image_id(&app, &token, &test_png(b"gallery")).await;
        let (status, _) = send_recipe_with_images(&app, &token, None, Some(main), &[gallery]).await;
        assert!(status.is_success());

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/users/me/profile-picture")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "image/png")
                    .body(Body::from(test_png(b"avatar")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let avatar_hash = storage::hash_bytes(&test_png(b"avatar"));
        let avatar = {
            use diesel::prelude::*;
            use diesel_async::RunQueryDsl;
            use foodly_backend::schema::images;
            let mut conn = state.pool.get().await.unwrap();
            images::table
                .filter(images::hash.eq(&avatar_hash))
                .select(images::id)
                .first::<i64>(&mut conn)
                .await
                .unwrap()
        };
        for id in [main, gallery, avatar] {
            backdate(&state, id, 100).await;
        }

        assert_eq!(run(&state).await, CleanupReport::default());
        for id in [main, gallery, avatar] {
            assert!(row_exists(&state, id).await);
            assert!(file_exists(&state, &hash_of(&state, id).await));
        }
    }

    #[tokio::test]
    async fn deleted_recipe_releases_its_images_with_grace() {
        let state = cleanup_state("deleted-recipe").await;
        let app = app(state.clone());
        let token = user(&app, "deletedrecipe").await;
        let main = upload_image_id(&app, &token, &test_png(b"recipe gone main")).await;
        let gallery = upload_image_id(&app, &token, &test_png(b"recipe gone gallery")).await;
        let (status, recipe) =
            send_recipe_with_images(&app, &token, None, Some(main), &[gallery]).await;
        assert!(status.is_success());
        backdate(&state, main, 48).await;
        backdate(&state, gallery, 48).await;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!(
                        "/api/v1/recipes/{}",
                        recipe["id"].as_i64().unwrap()
                    ))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        assert_eq!(run(&state).await.images, 0, "just released");
        backdate(&state, main, 25).await;
        backdate(&state, gallery, 25).await;
        assert_eq!(run(&state).await.images, 2);
        assert!(!row_exists(&state, main).await);
        assert!(!row_exists(&state, gallery).await);
    }

    #[tokio::test]
    async fn main_image_alone_stays_and_removal_restarts_the_grace_period() {
        let state = cleanup_state("removed").await;
        let app = app(state.clone());
        let token = user(&app, "removed").await;
        let image = upload_image_id(&app, &token, &test_png(b"main only")).await;
        let (status, recipe) = send_recipe_with_images(&app, &token, None, Some(image), &[]).await;
        assert!(status.is_success());
        let recipe_id = recipe["id"].as_i64().unwrap();
        backdate(&state, image, 48).await;
        assert_eq!(run(&state).await.images, 0, "main image is referenced");

        // Removed elsewhere, while another device may still save it again.
        let (status, _) = send_recipe_with_images(&app, &token, Some(recipe_id), None, &[]).await;
        assert!(status.is_success());
        assert_eq!(run(&state).await.images, 0, "grace restarts on removal");
        let (status, _) =
            send_recipe_with_images(&app, &token, Some(recipe_id), Some(image), &[]).await;
        assert!(status.is_success(), "re-attaching within the grace period");

        let (status, _) = send_recipe_with_images(&app, &token, Some(recipe_id), None, &[]).await;
        assert!(status.is_success());
        backdate(&state, image, 25).await;
        assert_eq!(run(&state).await.images, 1);
    }

    #[tokio::test]
    async fn gallery_removal_restarts_the_grace_period() {
        let state = cleanup_state("gallery-removed").await;
        let app = app(state.clone());
        let token = user(&app, "galleryremoved").await;
        let image = upload_image_id(&app, &token, &test_png(b"gallery only")).await;
        let (status, recipe) = send_recipe_with_images(&app, &token, None, None, &[image]).await;
        assert!(status.is_success());
        backdate(&state, image, 48).await;

        let recipe_id = recipe["id"].as_i64().unwrap();
        let (status, _) = send_recipe_with_images(&app, &token, Some(recipe_id), None, &[]).await;
        assert!(status.is_success());

        assert_eq!(run(&state).await.images, 0);
        assert!(row_exists(&state, image).await);
    }

    #[tokio::test]
    async fn image_locked_by_a_running_save_is_skipped() {
        let state = cleanup_state("locked").await;
        let app = app(state.clone());
        let token = user(&app, "locked").await;
        let image = upload_image_id(&app, &token, &test_png(b"being attached")).await;
        backdate(&state, image, 25).await;

        // What a recipe insert's foreign-key check holds until it commits.
        let mut saving = state.pool.get().await.unwrap();
        saving
            .batch_execute(&format!(
                "BEGIN; SELECT 1 FROM images WHERE id = {image} FOR KEY SHARE"
            ))
            .await
            .unwrap();
        assert_eq!(run(&state).await, CleanupReport::default());
        saving.batch_execute("ROLLBACK").await.unwrap();

        assert_eq!(run(&state).await.images, 1);
    }

    #[tokio::test]
    async fn main_image_swap_releases_only_the_old_one() {
        let state = cleanup_state("main-swap").await;
        let app = app(state.clone());
        let token = user(&app, "mainswap").await;
        let old = upload_image_id(&app, &token, &test_png(b"old main")).await;
        let new = upload_image_id(&app, &token, &test_png(b"new main")).await;
        let (status, recipe) = send_recipe_with_images(&app, &token, None, Some(old), &[]).await;
        assert!(status.is_success());
        backdate(&state, old, 48).await;
        backdate(&state, new, 48).await;

        let recipe_id = recipe["id"].as_i64().unwrap();
        let (status, _) =
            send_recipe_with_images(&app, &token, Some(recipe_id), Some(new), &[]).await;
        assert!(status.is_success());

        assert_eq!(run(&state).await.images, 0, "old main just released");
        backdate(&state, old, 25).await;
        assert_eq!(run(&state).await.images, 1);
        assert!(!row_exists(&state, old).await);
        assert!(row_exists(&state, new).await);
    }

    async fn put_profile_picture(app: &axum::Router, token: &str, bytes: Vec<u8>) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/users/me/profile-picture")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "image/png")
                    .body(Body::from(bytes))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn replaced_profile_picture_kept_for_another_uploader_gets_grace() {
        let state = cleanup_state("avatar-swap").await;
        let app = app(state.clone());
        let alice = user(&app, "aliceavatar").await;
        let bob = user(&app, "bobavatar").await;
        let shared = test_png(b"shared avatar");
        put_profile_picture(&app, &alice, shared.clone()).await;
        // Bob uploaded the same bytes, so Alice's swap keeps the row.
        let image = upload_image_id(&app, &bob, &shared).await;
        backdate(&state, image, 48).await;

        put_profile_picture(&app, &alice, test_png(b"new avatar")).await;

        assert!(row_exists(&state, image).await);
        assert_eq!(run(&state).await.images, 0, "picture just released");
        backdate(&state, image, 25).await;
        assert_eq!(run(&state).await.images, 1);
    }

    #[tokio::test]
    async fn reupload_restarts_the_grace_period() {
        let state = cleanup_state("reupload").await;
        let app = app(state.clone());
        let token = user(&app, "reupload").await;
        let bytes = test_png(b"picked again");
        let image = upload_image_id(&app, &token, &bytes).await;
        backdate(&state, image, 48).await;

        assert_eq!(upload_image_id(&app, &token, &bytes).await, image);

        assert_eq!(run(&state).await.images, 0);
        assert!(row_exists(&state, image).await);
    }
}

// ─── Free tags (Foodly-FE #567) ────────────────────────────────────────

mod free_tags {
    use super::*;

    fn recipe_body(name: &str, tags: &[&str]) -> Value {
        serde_json::json!({
            "name": name, "tags": tags, "source": null, "time": null,
            "workMinutes": null, "overallMinutes": null, "sizeNumber": null,
            "sizeText": null, "notes": [], "mainImage": null, "images": [], "sections": []
        })
    }

    async fn save(app: &axum::Router, token: &str, id: i64, tags: &[&str]) -> (StatusCode, Value) {
        send_json(
            app,
            "PUT",
            &format!("/api/v1/recipes/{id}"),
            Some(token),
            Some(recipe_body("R", tags)),
        )
        .await
    }

    async fn tag_ids(state: &AppState) -> Vec<String> {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = diesel::sql_types::Text)]
            id: String,
        }
        let mut conn = state.pool.get().await.unwrap();
        diesel_async::RunQueryDsl::load::<Row>(
            diesel::sql_query("SELECT id FROM tags ORDER BY id"),
            &mut conn,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect()
    }

    async fn user_id(state: &AppState, email: &str) -> i64 {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            id: i64,
        }
        let mut conn = state.pool.get().await.unwrap();
        diesel_async::RunQueryDsl::get_result::<Row>(
            diesel::sql_query("SELECT id FROM users WHERE email = $1")
                .bind::<diesel::sql_types::Text, _>(email),
            &mut conn,
        )
        .await
        .unwrap()
        .id
    }

    /// `GET /tags` as `(id, recipeCount, ownCount)` in response order.
    async fn list(app: &axum::Router, token: &str, query: &str) -> Vec<(String, i64, i64)> {
        let (status, json) = send_json(
            app,
            "GET",
            &format!("/api/v1/tags{query}"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        json["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["id"].as_str().unwrap().to_string(),
                    t["recipeCount"].as_i64().unwrap(),
                    t["ownCount"].as_i64().unwrap(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn save_creates_and_normalizes_tags() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let id = create_test_recipe(&app, &token, "R").await["id"]
            .as_i64()
            .unwrap();

        // New tags get the canonical spelling (#714).
        let (status, json) = save(&app, &token, id, &["Meal Prep"]).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["tags"], serde_json::json!(["Meal prep"]));
        assert_eq!(tag_ids(&state).await, ["Meal prep"]);

        for variant in [" meal  prep", "#Meal Prep", "MEAL PREP"] {
            let (status, json) = save(&app, &token, id, &[variant]).await;
            assert_eq!(status, StatusCode::OK, "{variant}: {json}");
            assert_eq!(json["tags"], serde_json::json!(["Meal prep"]), "{variant}");
        }
        // Spellings of the same tag in one payload collapse to one entry.
        let (status, json) = save(&app, &token, id, &["vegan", "Meal Prep", "Vegan "]).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["tags"], serde_json::json!(["Vegan", "Meal prep"]));
        assert_eq!(tag_ids(&state).await, ["Meal prep", "Vegan"]);

        // POST and copy resolve the same way.
        let (status, json) = send_json(
            &app,
            "POST",
            "/api/v1/recipes",
            Some(&token),
            Some(recipe_body("New", &["#VEGAN", "Neu"])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["tags"], serde_json::json!(["Vegan", "Neu"]));
        assert_eq!(tag_ids(&state).await, ["Meal prep", "Neu", "Vegan"]);
    }

    #[tokio::test]
    async fn invalid_tags_are_rejected() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let id = create_test_recipe(&app, &token, "R").await["id"]
            .as_i64()
            .unwrap();

        let forty = "x".repeat(40);
        let forty_one = "x".repeat(41);
        for bad in ["", "   ", "#", forty_one.as_str()] {
            let (status, json) = save(&app, &token, id, &["Keep", bad]).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad:?}: {json}");
        }
        // Nothing of a rejected save is kept.
        assert!(tag_ids(&state).await.is_empty());

        let (status, json) = save(&app, &token, id, &[&forty]).await;
        assert_eq!(status, StatusCode::OK, "{json}");

        // Existing tags over the limit (curated before #567) stay usable.
        exec_sql(
            &state,
            &format!("INSERT INTO tags (id) VALUES ('{}')", "L".repeat(50)),
        )
        .await;
        let (status, json) = save(&app, &token, id, &[&"l".repeat(50)]).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["tags"], serde_json::json!(["L".repeat(50)]));

        // So do existing tags that are not in normalized form.
        exec_sql(
            &state,
            "INSERT INTO tags (id) VALUES ('Low  Carb'), ('Low Carb')",
        )
        .await;
        let (status, json) = save(&app, &token, id, &["Low  Carb", "low carb"]).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["tags"], serde_json::json!(["Low  Carb", "Low Carb"]));
    }

    /// #694, option A: the plain list shows visible tags only, the
    /// numbers in it are global; `?q=` searches all tags of all users.
    #[tokio::test]
    async fn list_is_visible_tags_with_global_counts() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token_a, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let (token_b, _) = register_test_user(&app, "B", "b@example.com", "password123").await;
        let uid_b = user_id(&state, "b@example.com").await;
        exec_sql(&state, "INSERT INTO tags (id) VALUES ('Unused')").await;

        let private = create_test_recipe(&app, &token_a, "Private").await["id"]
            .as_i64()
            .unwrap();
        assert_eq!(
            save(&app, &token_a, private, &["Geheim"]).await.0,
            StatusCode::OK
        );

        // A6: B's list has no tag that only sits on someone else's private recipe.
        assert!(list(&app, &token_b, "").await.is_empty());
        assert_eq!(list(&app, &token_a, "").await, [("Geheim".into(), 1, 1)]);
        // A7: the search finds it, with its global count; only names and numbers.
        assert_eq!(
            list(&app, &token_b, "?q=geh").await,
            [("Geheim".into(), 1, 0)]
        );
        let (_, json) = send_json(&app, "GET", "/api/v1/tags?q=geh", Some(&token_b), None).await;
        let keys: Vec<&String> = json["data"][0].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["icon", "id", "name", "ownCount", "recipeCount", "svg"]
        );

        // Shared with B: now in B's list. B's own recipe counts as own, for A too globally.
        add_recipe_member(&state, "recipe_viewers", private, uid_b).await;
        assert_eq!(list(&app, &token_b, "").await, [("Geheim".into(), 1, 0)]);
        let own_b = create_test_recipe(&app, &token_b, "Own").await["id"]
            .as_i64()
            .unwrap();
        assert_eq!(
            save(&app, &token_b, own_b, &["geheim"]).await.0,
            StatusCode::OK
        );
        assert_eq!(list(&app, &token_b, "").await, [("Geheim".into(), 2, 1)]);
        assert_eq!(list(&app, &token_a, "").await, [("Geheim".into(), 2, 1)]);

        // Deleting lowers the count; a tag without recipes disappears, also from the search.
        for (token, id) in [(&token_b, own_b), (&token_a, private)] {
            let (status, _) = send_json(
                &app,
                "DELETE",
                &format!("/api/v1/recipes/{id}"),
                Some(token),
                None,
            )
            .await;
            assert!(status.is_success());
        }
        assert!(list(&app, &token_a, "").await.is_empty());
        assert!(list(&app, &token_b, "?q=geh").await.is_empty());
    }

    #[tokio::test]
    async fn search_orders_and_limits() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token_a, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let (token_b, _) = register_test_user(&app, "B", "b@example.com", "password123").await;
        exec_sql(
            &state,
            "INSERT INTO tags (id) VALUES ('Vegetarisch'), ('Low  Carb')",
        )
        .await;
        // B's private recipes: "Vegan" twice, "Kaum vegan" once, "Low  Carb" (legacy spelling) once.
        for tags in [
            vec!["Vegan", "Kaum vegan"],
            vec!["Vegan"],
            vec!["Low  Carb"],
        ] {
            let id = create_test_recipe(&app, &token_b, "R").await["id"]
                .as_i64()
                .unwrap();
            assert_eq!(save(&app, &token_b, id, &tags).await.0, StatusCode::OK);
        }

        // Prefix matches first (by count, then id), then the rest. An unused tag is not found.
        assert_eq!(
            list(&app, &token_a, "?q=%20%23VEG").await,
            [("Vegan".into(), 2, 0), ("Kaum vegan".into(), 1, 0),]
        );
        assert_eq!(
            list(&app, &token_a, "?q=veg&limit=1").await,
            [("Vegan".into(), 2, 0)]
        );
        assert_eq!(
            list(&app, &token_a, "?q=low%20c").await,
            [("Low  Carb".into(), 1, 0)]
        );
        // An empty search is the plain list.
        assert!(list(&app, &token_a, "?q=%20").await.is_empty());
        // Umlauts match case-insensitively; `limit` only counts for the search,
        // an unknown `sort` only for the plain list.
        exec_sql(&state, "INSERT INTO tags (id) VALUES ('Äpfel')").await;
        let id = create_test_recipe(&app, &token_b, "R").await["id"]
            .as_i64()
            .unwrap();
        assert_eq!(save(&app, &token_b, id, &["äpfel"]).await.0, StatusCode::OK);
        assert_eq!(
            list(&app, &token_a, "?q=%C3%A4p").await,
            [("Äpfel".into(), 1, 0)]
        );
        assert_eq!(list(&app, &token_a, "?q=veg&sort=x&limit=1").await.len(), 1);
        assert!(list(&app, &token_a, "?limit=100").await.is_empty());
        for query in ["?q=veg&limit=0", "?q=veg&limit=51", "?sort=x"] {
            let (status, _) = send_json(
                &app,
                "GET",
                &format!("/api/v1/tags{query}"),
                Some(&token_a),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        }
        // The default limit is 10.
        let id = create_test_recipe(&app, &token_b, "Many").await["id"]
            .as_i64()
            .unwrap();
        let many: Vec<String> = (0..12).map(|i| format!("Zz{i:02}")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(save(&app, &token_b, id, &refs).await.0, StatusCode::OK);
        assert_eq!(list(&app, &token_a, "?q=zz").await.len(), 10);
        assert_eq!(list(&app, &token_a, "?q=zz&limit=50").await.len(), 12);
    }

    /// A8: another spelling of an existing tag maps to it on every save, the
    /// existing spelling wins and no second tag appears (e.g. after offline).
    #[tokio::test]
    async fn other_spellings_merge_into_the_existing_tag() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token_a, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let (token_b, _) = register_test_user(&app, "B", "b@example.com", "password123").await;
        let first = create_test_recipe(&app, &token_a, "R").await["id"]
            .as_i64()
            .unwrap();
        assert_eq!(
            save(&app, &token_a, first, &["Vegan"]).await.0,
            StatusCode::OK
        );

        // PUT by another user, POST and copy with a body.
        let other = create_test_recipe(&app, &token_b, "S").await["id"]
            .as_i64()
            .unwrap();
        let (status, json) = save(&app, &token_b, other, &["vegan"]).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["tags"], serde_json::json!(["Vegan"]));
        let (status, json) = send_json(
            &app,
            "POST",
            "/api/v1/recipes",
            Some(&token_b),
            Some(recipe_body("New", &[" Vegan "])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["tags"], serde_json::json!(["Vegan"]));
        let (status, json) = send_json(
            &app,
            "POST",
            &format!("/api/v1/recipes/{first}/copy"),
            Some(&token_a),
            Some(recipe_body("Copy", &["VEGAN", "#vegan"])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["tags"], serde_json::json!(["Vegan"]));

        assert_eq!(tag_ids(&state).await, ["Vegan"]);
        assert_eq!(
            list(&app, &token_b, "?q=vegan").await,
            [("Vegan".into(), 4, 2)]
        );
    }

    #[tokio::test]
    async fn list_sorts_by_usage() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token_a, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let (token_b, _) = register_test_user(&app, "B", "b@example.com", "password123").await;
        let uid_a = user_id(&state, "a@example.com").await;

        // A: "Mine" on one own recipe; B shares two recipes tagged "Shared"
        // and one tagged "Both", which A also uses once.
        for (token, tags, share) in [
            (&token_a, vec!["Mine", "Both"], false),
            (&token_b, vec!["Shared", "Both"], true),
            (&token_b, vec!["Shared"], true),
            // Not shared with A: not in A's list, but in the counts of "Both" (#694).
            (&token_b, vec!["Both", "Hidden"], false),
        ] {
            let id = create_test_recipe(&app, token, "R").await["id"]
                .as_i64()
                .unwrap();
            assert_eq!(save(&app, token, id, &tags).await.0, StatusCode::OK);
            if share {
                add_recipe_member(&state, "recipe_editors", id, uid_a).await;
            }
        }

        assert_eq!(
            list(&app, &token_a, "?sort=usage").await,
            [
                ("Both".into(), 3, 1),
                ("Mine".into(), 1, 1),
                ("Shared".into(), 2, 0),
            ]
        );
        assert_eq!(
            list(&app, &token_a, "")
                .await
                .into_iter()
                .map(|t| t.0)
                .collect::<Vec<_>>(),
            ["Both", "Mine", "Shared"]
        );
        let (status, _) = send_json(&app, "GET", "/api/v1/tags?sort=x", Some(&token_a), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// Migration 018 on data from before it: colliding spellings merge into
    /// the curated (else smallest) id, recipes keep their tag.
    #[tokio::test]
    async fn migration_merges_colliding_tags() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let r1 = create_test_recipe(&app, &token, "R1").await["id"]
            .as_i64()
            .unwrap();
        let r2 = create_test_recipe(&app, &token, "R2").await["id"]
            .as_i64()
            .unwrap();
        exec_sql(
            &state,
            &format!(
                "ALTER TABLE tags ADD COLUMN svg TEXT; DROP INDEX tags_lower_id_key; \
                 INSERT INTO tags (id, svg) VALUES ('vegan', NULL), ('Vegan', 'abc'), ('VEGAN', NULL), \
                     ('suppe', NULL), ('Suppe', NULL), ('Other', NULL); \
                 INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES \
                     ({r1}, 'vegan', 0), ({r1}, 'VEGAN', 1), ({r1}, 'suppe', 2), \
                     ({r2}, 'Vegan', 1), ({r2}, 'Other', 0)"
            ),
        )
        .await;

        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();

        assert_eq!(tag_ids(&state).await, ["Other", "Suppe", "Vegan"]);
        assert_eq!(
            get_recipe_json(&app, &token, r1).await["tags"],
            serde_json::json!(["Vegan", "Suppe"])
        );
        assert_eq!(
            get_recipe_json(&app, &token, r2).await["tags"],
            serde_json::json!(["Other", "Vegan"])
        );
        // The index is back.
        assert_eq!(
            save(&app, &token, r2, &["suppe"]).await.1["tags"],
            serde_json::json!(["Suppe"])
        );
    }

    async fn sync_version(app: &axum::Router, token: &str, id: i64) -> i64 {
        let (_, json) =
            send_json(app, "GET", "/api/v1/recipes/sync-state", Some(token), None).await;
        json["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()["syncVersion"]
            .as_i64()
            .unwrap()
    }

    /// Rerun of 029's one-off on the current data (its claim is taken by the fresh database).
    async fn rerun_029(state: &AppState) {
        exec_sql(
            state,
            "DELETE FROM data_migrations WHERE name = '029_canonical_tags'",
        )
        .await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
    }

    /// Foodly-FE #714: new tags are written canonically, existing ones (also
    /// curated) are matched and keep their spelling.
    #[tokio::test]
    async fn save_writes_canonical_names() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let id = create_test_recipe(&app, &token, "R").await["id"]
            .as_i64()
            .unwrap();
        exec_sql(&state, "INSERT INTO tags (id) VALUES ('BBQ & Grill')").await;

        let (status, json) = save(
            &app,
            &token,
            id,
            &["VEGAN", "LOW CARB", "BBQ sauce", "ÄPFEL"],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(
            json["tags"],
            serde_json::json!(["Vegan", "Low carb", "Bbq sauce", "Äpfel"])
        );
        let (status, json) = save(&app, &token, id, &["bbq & grill", "vegan", "äpfel"]).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(
            json["tags"],
            serde_json::json!(["BBQ & Grill", "Vegan", "Äpfel"])
        );
        assert_eq!(
            tag_ids(&state).await,
            ["BBQ & Grill", "Bbq sauce", "Low carb", "Vegan", "Äpfel"]
        );
    }

    /// No exception for abbreviations (#714, owner decision): `BBQ` and `bbq`
    /// are one tag `Bbq` in either order of saves, an existing tag is never
    /// renamed by a save, so one with capitals keeps them.
    #[tokio::test]
    async fn abbreviations_get_no_exception() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let (other, _) = register_test_user(&app, "B", "b@example.com", "password123").await;
        let first = create_test_recipe(&app, &token, "R").await["id"]
            .as_i64()
            .unwrap();
        let second = create_test_recipe(&app, &other, "S").await["id"]
            .as_i64()
            .unwrap();
        exec_sql(&state, "INSERT INTO tags (id) VALUES ('XXL Grill')").await;

        let (_, json) = save(&app, &token, first, &["BBQ", "REIS"]).await;
        assert_eq!(json["tags"], serde_json::json!(["Bbq", "Reis"]));
        let before = sync_version(&app, &token, first).await;
        let (status, json) = save(&app, &other, second, &["bbq", "Reis", "xxl grill"]).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(
            json["tags"],
            serde_json::json!(["Bbq", "Reis", "XXL Grill"])
        );
        assert_eq!(sync_version(&app, &token, first).await, before);
        // Both spellings in one payload: one tag.
        let (_, json) = save(&app, &token, first, &["grill gut", "GRILL gut", "Ok"]).await;
        assert_eq!(json["tags"], serde_json::json!(["Grill gut", "Ok"]));
        let mut ids = tag_ids(&state).await;
        ids.sort();
        assert_eq!(ids, ["Bbq", "Grill gut", "Ok", "Reis", "XXL Grill"]);
    }

    /// 029 on data from before it: tags without an icon are renamed to the
    /// canonical spelling, spellings that become one tag merge (positions
    /// kept), curated tags keep their name, the recipes' sync version moves,
    /// `updatedAt` does not, and a second run changes nothing.
    #[tokio::test]
    async fn migration_029_canonicalizes_existing_tags() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let mut recipes = Vec::new();
        for name in ["R1", "R2", "R3"] {
            recipes.push(
                create_test_recipe(&app, &token, name).await["id"]
                    .as_i64()
                    .unwrap(),
            );
        }
        let [r1, r2, r3] = recipes[..] else {
            unreachable!()
        };
        // Legacy spellings: "low Carb" and "LOW  CARB" coexist (other whitespace), "vegan"
        // in lowercase, a curated tag with a whitespace variant, "äpfel" next to "ÄPFEL"
        // (apart under a C locale; here without the index, as before 018, which re-creates it).
        exec_sql(
            &state,
            &format!(
                "ALTER TABLE tags ADD COLUMN svg TEXT; DROP INDEX tags_lower_id_key; \
                 INSERT INTO tags (id, svg) VALUES ('low Carb', NULL), ('LOW  CARB', NULL), \
                     ('vegan', NULL), ('BBQ & Grill', 'abc'), ('bbq  &  grill', NULL), \
                     ('Suppe', NULL), ('äpfel', NULL), ('ÄPFEL', NULL), \
                     ('bbq  sauce', NULL), ('BBQ sauce', NULL); \
                 INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES \
                     ({r1}, 'Suppe', 0), ({r1}, 'low Carb', 1), ({r1}, 'vegan', 2), \
                     ({r2}, 'LOW  CARB', 0), ({r2}, 'bbq  &  grill', 1), ({r2}, 'low Carb', 3), \
                     ({r2}, 'bbq  sauce', 2), ({r2}, 'BBQ sauce', 4), \
                     ({r3}, 'äpfel', 0), ({r3}, 'ÄPFEL', 1)"
            ),
        )
        .await;
        let before: Vec<(i64, Value)> = {
            let mut v = Vec::new();
            for r in [r1, r2, r3] {
                v.push((
                    sync_version(&app, &token, r).await,
                    get_recipe_json(&app, &token, r).await["updatedAt"].clone(),
                ));
            }
            v
        };

        rerun_029(&state).await;

        assert_eq!(
            tag_ids(&state).await,
            [
                "BBQ & Grill",
                "Bbq sauce",
                "Low carb",
                "Suppe",
                "Vegan",
                "Äpfel"
            ]
        );
        for (r, tags) in [
            (r1, serde_json::json!(["Suppe", "Low carb", "Vegan"])),
            // "low Carb" (winner, 3) and "LOW  CARB" (0) on one recipe: the smaller position.
            (
                r2,
                serde_json::json!(["Low carb", "BBQ & Grill", "Bbq sauce"]),
            ),
            (r3, serde_json::json!(["Äpfel"])),
        ] {
            assert_eq!(get_recipe_json(&app, &token, r).await["tags"], tags, "{r}");
        }
        for (r, (version, updated_at)) in [r1, r2, r3].into_iter().zip(&before) {
            assert!(
                sync_version(&app, &token, r).await > *version,
                "{r}: sync version"
            );
            assert_eq!(
                &get_recipe_json(&app, &token, r).await["updatedAt"],
                updated_at,
                "{r}: updatedAt stays"
            );
        }

        // A second run (claim taken) and a forced rerun change nothing.
        let versions: Vec<i64> = {
            let mut v = Vec::new();
            for r in [r1, r2, r3] {
                v.push(sync_version(&app, &token, r).await);
            }
            v
        };
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        rerun_029(&state).await;
        assert_eq!(
            tag_ids(&state).await,
            [
                "BBQ & Grill",
                "Bbq sauce",
                "Low carb",
                "Suppe",
                "Vegan",
                "Äpfel"
            ]
        );
        for (r, version) in [r1, r2, r3].into_iter().zip(versions) {
            assert_eq!(sync_version(&app, &token, r).await, version, "{r}");
        }
        // The index is back and saving keeps the merged tag.
        assert_eq!(
            save(&app, &token, r1, &["LOW CARB", "vegan"]).await.1["tags"],
            serde_json::json!(["Low carb", "Vegan"])
        );
    }
}

// ─── Stale recipe updates (Foodly-FE #557) ──────────────────────────────

fn recipe_update_body(name: &str, base_updated_at: Option<&Value>) -> Value {
    let mut body = serde_json::json!({ "name": name });
    if let Some(base) = base_updated_at {
        body["baseUpdatedAt"] = base.clone();
    }
    body
}

/// A PUT with the current `updatedAt` passes and bumps it; replaying the old
/// value afterwards is rejected with 409 `STALE_RECIPE` and changes nothing.
#[tokio::test]
async fn test_update_recipe_rejects_stale_base_updated_at() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;
    let recipe = create_test_recipe(&app, &token, "Original").await;
    let id = recipe["id"].as_i64().unwrap();
    let uri = format!("/api/v1/recipes/{id}");
    let old = recipe["updatedAt"].clone();

    let (status, first) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(recipe_update_body("First", Some(&old))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["name"], "First");
    assert_ne!(first["updatedAt"], old, "updatedAt must move on");

    let (status, err) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(recipe_update_body("Second", Some(&old))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err["error"]["code"], "STALE_RECIPE");

    let current = get_recipe_json(&app, &token, id).await;
    assert_eq!(current["name"], "First");
    assert_eq!(current["updatedAt"], first["updatedAt"]);
}

/// Without `baseUpdatedAt` the last write wins, as before.
#[tokio::test]
async fn test_update_recipe_without_base_updated_at_last_write_wins() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;
    let recipe = create_test_recipe(&app, &token, "Original").await;
    let uri = format!("/api/v1/recipes/{}", recipe["id"]);

    for name in ["First", "Second"] {
        let (status, body) = send_json(
            &app,
            "PUT",
            &uri,
            Some(&token),
            Some(recipe_update_body(name, None)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["name"], name);
    }
}

/// An unparsable `baseUpdatedAt` is a 400; a valid but different offset
/// spelling of the same instant counts as equal (compared as timestamps).
#[tokio::test]
async fn test_update_recipe_base_updated_at_parsing() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;
    let recipe = create_test_recipe(&app, &token, "Original").await;
    let id = recipe["id"].as_i64().unwrap();
    let uri = format!("/api/v1/recipes/{id}");

    let (status, err) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(recipe_update_body("Broken", Some(&Value::from("kaputt")))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "BAD_REQUEST");
    assert_eq!(get_recipe_json(&app, &token, id).await["name"], "Original");
    for wrong_type in [Value::from(123), serde_json::json!({})] {
        let (status, err) = send_json(
            &app,
            "PUT",
            &uri,
            Some(&token),
            Some(recipe_update_body("Broken", Some(&wrong_type))),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{wrong_type}");
        assert_eq!(err["error"]["code"], "BAD_REQUEST");
    }
    let (status, _) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(recipe_update_body("Null base", Some(&Value::Null))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "null counts as absent");

    let mut conn = state.pool.get().await.unwrap();
    conn.batch_execute(&format!(
        "UPDATE recipes SET updated_at = '2026-01-02 03:04:05.123456+00' WHERE id = {id}"
    ))
    .await
    .unwrap();
    drop(conn);
    let (status, _) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(recipe_update_body(
            "Offset",
            Some(&Value::from("2026-01-02T05:04:05.123456+02:00")),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// `updatedAt` from a GET, sent back unchanged, matches exactly, including
/// microseconds.
#[tokio::test]
async fn test_update_recipe_base_updated_at_round_trip_keeps_microseconds() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;
    let recipe = create_test_recipe(&app, &token, "Original").await;
    let id = recipe["id"].as_i64().unwrap();
    let uri = format!("/api/v1/recipes/{id}");

    let mut conn = state.pool.get().await.unwrap();
    conn.batch_execute(&format!(
        "UPDATE recipes SET updated_at = '2026-01-02 03:04:05.000001+00' WHERE id = {id}"
    ))
    .await
    .unwrap();
    drop(conn);

    let fetched = get_recipe_json(&app, &token, id).await;
    let base = fetched["updatedAt"].clone();
    assert!(base.as_str().unwrap().contains(".000001"), "got {base}");
    let (status, body) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(recipe_update_body("Round trip", Some(&base))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "Round trip");

    // One microsecond off is stale.
    let (status, _) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(recipe_update_body(
            "Off by one",
            Some(&Value::from("2026-01-02T03:04:05.000002+00:00")),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

/// 404/403 come before the stale check: a viewer with an outdated base still
/// gets 403, an unknown recipe 404.
#[tokio::test]
async fn test_update_recipe_access_checks_precede_stale_check() {
    let state = test_state().await;
    let app = app(state.clone());
    let (owner, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;
    let (viewer, _) = register_test_user(&app, "Viewer", "viewer@example.com", "password123").await;
    let viewer_id = me_id(&app, &viewer).await;
    let recipe = create_test_recipe(&app, &owner, "Original").await;
    let id = recipe["id"].as_i64().unwrap();
    add_recipe_member(&state, "recipe_viewers", id, viewer_id).await;
    let stale = Value::from("2000-01-01T00:00:00Z");

    let (status, _) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/recipes/{id}"),
        Some(&viewer),
        Some(recipe_update_body("Hijack", Some(&stale))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/recipes/{}", id + 1000),
        Some(&owner),
        Some(recipe_update_body("Missing", Some(&stale))),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// `POST /recipes` and `copy` ignore `baseUpdatedAt`, even a garbage one.
#[tokio::test]
async fn test_create_and_copy_ignore_base_updated_at() {
    let app = app(test_state().await);
    let (token, _) = register_test_user(&app, "Owner", "owner@example.com", "password123").await;
    let body = recipe_update_body("Created", Some(&Value::from("kaputt")));

    let (status, created) = send_json(
        &app,
        "POST",
        "/api/v1/recipes",
        Some(&token),
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(
        &app,
        "POST",
        &format!("/api/v1/recipes/{}/copy", created["id"]),
        Some(&token),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

// ─── Public recipe links (Foodly-FE #515) ───────────────────────────────

mod public_links {
    use super::*;

    async fn user(app: &axum::Router, name: &str) -> (String, i64) {
        let email = format!("{}@example.com", name.to_lowercase());
        let (token, _) = register_test_user(app, name, &email, "password123").await;
        let id = me_id(app, &token).await;
        (token, id)
    }

    fn links_uri(recipe: i64) -> String {
        format!("/api/v1/recipes/{recipe}/public-links")
    }

    async fn create_link(
        app: &axum::Router,
        token: &str,
        recipe: i64,
        expires_at: Value,
    ) -> (StatusCode, Value) {
        send_json(
            app,
            "POST",
            &links_uri(recipe),
            Some(token),
            Some(serde_json::json!({ "expiresAt": expires_at })),
        )
        .await
    }

    async fn list_links(app: &axum::Router, token: &str, recipe: i64) -> (StatusCode, Value) {
        send_json(app, "GET", &links_uri(recipe), Some(token), None).await
    }

    async fn revoke(app: &axum::Router, token: &str, recipe: i64, link: i64) -> StatusCode {
        send_json(
            app,
            "DELETE",
            &format!("{}/{link}", links_uri(recipe)),
            Some(token),
            None,
        )
        .await
        .0
    }

    /// Unauthenticated public read: status, headers and JSON body.
    async fn public_get(
        app: &axum::Router,
        link_token: &str,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        let req = Request::builder()
            .uri(format!("/api/v1/public/recipes/{link_token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn future(hours: i64) -> Value {
        Value::String((chrono::Utc::now() + chrono::Duration::hours(hours)).to_rfc3339())
    }

    #[tokio::test]
    async fn owner_creates_lists_and_revokes_links() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, owner_id) = user(&app, "Owner").await;
        let recipe = create_test_recipe(&app, &owner, "Linsensuppe").await["id"]
            .as_i64()
            .unwrap();

        let (status, first) = create_link(&app, &owner, recipe, Value::Null).await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        let token = first["token"].as_str().unwrap();
        assert_eq!(token.len(), 43);
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_eq!(first["createdBy"].as_i64(), Some(owner_id));
        assert!(first["expiresAt"].is_null());
        assert!(first["createdAt"].is_string());

        let expires = future(24);
        let (status, second) = create_link(&app, &owner, recipe, expires).await;
        assert_eq!(status, StatusCode::CREATED, "{second}");
        assert!(second["expiresAt"].is_string());
        assert_ne!(second["token"], first["token"]);

        // An absent expiresAt means never, like null.
        let (status, third) = send_json(
            &app,
            "POST",
            &links_uri(recipe),
            Some(&owner),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{third}");

        // Newest first.
        let (status, list) = list_links(&app, &owner, recipe).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let ids: Vec<i64> = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["id"].as_i64().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                third["id"].as_i64().unwrap(),
                second["id"].as_i64().unwrap(),
                first["id"].as_i64().unwrap()
            ]
        );

        // Revoke: gone from the list, idempotent, 404 for unknown or foreign ids.
        let first_id = first["id"].as_i64().unwrap();
        assert_eq!(
            revoke(&app, &owner, recipe, first_id).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            revoke(&app, &owner, recipe, first_id).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            revoke(&app, &owner, recipe, 999_999).await,
            StatusCode::NOT_FOUND
        );
        let other = create_test_recipe(&app, &owner, "Andere").await["id"]
            .as_i64()
            .unwrap();
        let second_id = second["id"].as_i64().unwrap();
        assert_eq!(
            revoke(&app, &owner, other, second_id).await,
            StatusCode::NOT_FOUND
        );
        let (_, list) = list_links(&app, &owner, recipe).await;
        assert_eq!(list["data"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn create_validates_expiry_and_caps_active_links() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let recipe = create_test_recipe(&app, &owner, "Brot").await["id"]
            .as_i64()
            .unwrap();

        for bad in [
            Value::String((chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339()),
            Value::String("morgen".into()),
            Value::String("2030-01-01".into()),
            serde_json::json!(1_900_000_000),
        ] {
            let (status, body) = create_link(&app, &owner, recipe, bad.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        }

        let mut ids = Vec::new();
        for _ in 0..20 {
            let (status, link) = create_link(&app, &owner, recipe, Value::Null).await;
            assert_eq!(status, StatusCode::CREATED, "{link}");
            ids.push(link["id"].as_i64().unwrap());
        }
        let (status, _) = create_link(&app, &owner, recipe, Value::Null).await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Revoked and expired links do not count.
        revoke(&app, &owner, recipe, ids[0]).await;
        exec_sql(
            &state,
            &format!(
                "UPDATE recipe_public_links SET expires_at = now() - interval '1 minute' WHERE id = {}",
                ids[1]
            ),
        )
        .await;
        for _ in 0..2 {
            let (status, link) = create_link(&app, &owner, recipe, Value::Null).await;
            assert_eq!(status, StatusCode::CREATED, "{link}");
        }
        let (status, _) = create_link(&app, &owner, recipe, Value::Null).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    /// Owner and editors (also through a group) manage links; viewers and
    /// strangers get 403, an unknown recipe 404. Links belong to the recipe:
    /// they stay valid when their creator loses access.
    #[tokio::test]
    async fn editors_manage_links_viewers_do_not() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (editor, editor_id) = user(&app, "Editor").await;
        let (group_editor, group_editor_id) = user(&app, "GroupEditor").await;
        let (viewer, viewer_id) = user(&app, "Viewer").await;
        let (stranger, _) = user(&app, "Stranger").await;
        let recipe = create_test_recipe(&app, &owner, "Kuchen").await["id"]
            .as_i64()
            .unwrap();
        let uri = format!("/api/v1/recipes/{recipe}");
        send_json(
            &app,
            "PUT",
            &format!("{uri}/editors"),
            Some(&owner),
            Some(serde_json::json!({ "userIds": [editor_id] })),
        )
        .await;
        send_json(
            &app,
            "PUT",
            &format!("{uri}/viewers"),
            Some(&owner),
            Some(serde_json::json!({ "userIds": [viewer_id] })),
        )
        .await;
        let (_, group) = send_json(
            &app,
            "POST",
            "/api/v1/groups",
            Some(&owner),
            Some(serde_json::json!({ "name": "Team", "members": [group_editor_id] })),
        )
        .await;
        let (status, _) = send_json(
            &app,
            "PUT",
            &format!("{uri}/groups"),
            Some(&owner),
            Some(serde_json::json!({ "editors": [group["id"]], "viewers": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, by_owner) = create_link(&app, &owner, recipe, Value::Null).await;
        assert_eq!(status, StatusCode::CREATED);
        let mut editor_link = Value::Null;
        for (token, who) in [(&editor, "editor"), (&group_editor, "group editor")] {
            let (status, link) = create_link(&app, token, recipe, Value::Null).await;
            assert_eq!(status, StatusCode::CREATED, "{who}: {link}");
            let (status, list) = list_links(&app, token, recipe).await;
            assert_eq!(status, StatusCode::OK, "{who}");
            // Everyone allowed sees every active link with its creator.
            assert!(
                list["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|l| l["id"] == by_owner["id"] && l["createdBy"] == by_owner["createdBy"]),
                "{who}: {list}"
            );
            if who == "editor" {
                editor_link = link;
            }
        }
        // An editor revokes the owner's link.
        let (status, _) = send_json(
            &app,
            "DELETE",
            &format!("{uri}/public-links/{}", by_owner["id"]),
            Some(&group_editor),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        for (token, who) in [(&viewer, "viewer"), (&stranger, "stranger")] {
            let (status, _) = create_link(&app, token, recipe, Value::Null).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}");
            let (status, _) = list_links(&app, token, recipe).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}");
            let link_id = editor_link["id"].as_i64().unwrap();
            assert_eq!(
                revoke(&app, token, recipe, link_id).await,
                StatusCode::FORBIDDEN,
                "{who}"
            );
        }
        let (status, _) = create_link(&app, &owner, 999_999, Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // The editor loses access; their link keeps working.
        let (status, _) = send_json(
            &app,
            "PUT",
            &format!("{uri}/editors"),
            Some(&owner),
            Some(serde_json::json!({ "userIds": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send_json(&app, "GET", &uri, Some(&editor), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, _) = public_get(&app, editor_link["token"].as_str().unwrap()).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// The catalog needs a login, so the public view brings the plural along
    /// (Foodly-FE #896); the signed-in recipe stays as it was.
    #[tokio::test]
    async fn public_read_includes_the_plural_of_ingredients() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        exec_sql(
            &state,
            "INSERT INTO ingredients (name, name_plural, weight_plural) VALUES
                 ('Testrübe', 'Testrüben', true),
                 ('Testbrust', 'Testbrüste', false),
                 ('Testkeule', 'Testkeulen', NULL),
                 ('Testsalz', NULL, NULL)",
        )
        .await;
        let lines: Vec<Value> = [
            "Testrübe",
            "Testbrust",
            "Testkeule",
            "Testsalz",
            "nach Belieben",
            "Testrübe",
        ]
        .iter()
        .map(|text| serde_json::json!({ "text": text, "amount": "3", "unit": null }))
        .collect();
        let body = serde_json::json!({
            "name": "Eintopf", "tags": [], "notes": [], "images": [],
            "sections": [
                { "name": null, "ingredients": lines[..3], "steps": [] },
                { "name": "Dazu", "ingredients": lines[3..], "steps": ["Kochen"] }
            ]
        });
        let (status, recipe) =
            send_json(&app, "POST", "/api/v1/recipes", Some(&owner), Some(body)).await;
        assert!(status.is_success(), "{recipe}");
        let id = recipe["id"].as_i64().unwrap();
        let (_, link) = create_link(&app, &owner, id, Value::Null).await;

        let (status, _, public) = public_get(&app, link["token"].as_str().unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{public}");
        let refs: Vec<&Value> = public["sections"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|s| s["ingredients"].as_array().unwrap())
            .map(|i| &i["ingredient"])
            .collect();
        let expected = [
            Some((
                "Testrübe",
                serde_json::json!("Testrüben"),
                Value::Bool(true),
            )),
            Some((
                "Testbrust",
                serde_json::json!("Testbrüste"),
                Value::Bool(false),
            )),
            Some(("Testkeule", serde_json::json!("Testkeulen"), Value::Null)),
            Some(("Testsalz", Value::Null, Value::Null)),
            None,
            Some((
                "Testrübe",
                serde_json::json!("Testrüben"),
                Value::Bool(true),
            )),
        ];
        assert_eq!(refs.len(), expected.len());
        for (actual, expected) in refs.iter().zip(expected) {
            let Some((name, plural, weight_plural)) = expected else {
                assert!(actual.is_null(), "{actual}");
                continue;
            };
            // Compared as a whole: the keys are there even when `null`, and
            // nothing else of the catalog is public.
            assert_eq!(
                **actual,
                serde_json::json!({
                    "id": actual["id"], "name": name,
                    "plural": plural, "weightPlural": weight_plural
                })
            );
        }

        let first = &recipe["sections"][0]["ingredients"][0]["ingredient"];
        assert_eq!(first["name"], "Testrübe");
        assert!(first.get("plural").is_none(), "{first}");
    }

    #[tokio::test]
    async fn public_read_shows_content_only_and_ends_with_the_link() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (viewer, viewer_id) = user(&app, "Viewer").await;
        let body = serde_json::json!({
            "name": "Ofengemüse",
            "tags": ["vegan"],
            "source": "https://example.com/ofengemuese",
            "time": null,
            "workMinutes": 15,
            "overallMinutes": 45,
            "sizeNumber": 2.5,
            "sizeText": "Portionen",
            "sizeNote": "1 {Blech}",
            "notes": ["Schmeckt auch kalt"],
            "mainImage": null,
            "images": [],
            "sections": [{
                "name": "Gemüse",
                "ingredients": [{ "text": "Karotten", "amount": "3", "unit": null }],
                "steps": ["Schneiden", "Backen"]
            }]
        });
        let (status, recipe) =
            send_json(&app, "POST", "/api/v1/recipes", Some(&owner), Some(body)).await;
        assert!(status.is_success(), "{recipe}");
        let recipe = recipe["id"].as_i64().unwrap();
        let uri = format!("/api/v1/recipes/{recipe}");
        send_json(
            &app,
            "PUT",
            &format!("{uri}/viewers"),
            Some(&owner),
            Some(serde_json::json!({ "userIds": [viewer_id] })),
        )
        .await;
        for (path, payload) in [
            ("notes/me", serde_json::json!({ "text": "Geheime Notiz" })),
            ("ratings/me", serde_json::json!({ "rating": 4.5 })),
        ] {
            let (status, body) = send_json(
                &app,
                "PUT",
                &format!("{uri}/{path}"),
                Some(&viewer),
                Some(payload),
            )
            .await;
            assert!(status.is_success(), "{path}: {body}");
        }
        let (status, body) = send_json(
            &app,
            "POST",
            &format!("{uri}/comments"),
            Some(&viewer),
            Some(serde_json::json!({ "text": "Geheimer Kommentar" })),
        )
        .await;
        assert!(status.is_success(), "{body}");

        let (_, link) = create_link(&app, &owner, recipe, future(1)).await;
        let token = link["token"].as_str().unwrap().to_string();

        let (status, headers, public) = public_get(&app, &token).await;
        assert_eq!(status, StatusCode::OK, "{public}");
        assert_eq!(headers["x-robots-tag"], "noindex");
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(public["name"], "Ofengemüse");
        assert_eq!(
            public["author"],
            serde_json::json!({ "displayName": "Owner" })
        );
        assert_eq!(public["tags"], serde_json::json!(["Vegan"]));
        assert_eq!(public["notes"], serde_json::json!(["Schmeckt auch kalt"]));
        assert_eq!(public["sizeNumber"], 2.5);
        assert_eq!(public["sizeNote"], "1 {Blech}");
        assert_eq!(public["sections"][0]["steps"][1], "Backen");
        // "Karotten" is the plural of a catalog entry: linked on save (#607).
        let line = &public["sections"][0]["ingredients"][0];
        assert_eq!(line["ingredient"]["name"], "Karotte");
        assert_eq!(
            (&line["text"], &line["displayName"]),
            (&Value::Null, &Value::Null)
        );
        for hidden in [
            "id",
            "owner",
            "editors",
            "viewers",
            "editorGroups",
            "viewerGroups",
            "rating",
            "comments",
            "myRole",
            "myAccessSince",
        ] {
            assert!(public.get(hidden).is_none(), "{hidden} must not be public");
        }
        let text = public.to_string();
        assert!(!text.contains("Geheim"), "{text}");

        // Always the current state, not a snapshot.
        let (status, _) = send_json(
            &app,
            "PUT",
            &uri,
            Some(&owner),
            Some(serde_json::json!({
                "name": "Ofengemüse neu", "tags": [], "notes": [], "images": [], "sections": []
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, _, public) = public_get(&app, &token).await;
        assert_eq!(public["name"], "Ofengemüse neu");

        // Unknown 404 (with the same headers), expired 410, revoked 410.
        let (status, headers, _) = public_get(&app, "unbekannt").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(headers["x-robots-tag"], "noindex");
        for path in ["/api/v1/public/recipes/", "/api/v1/public/unbekannt"] {
            let req = Request::builder().uri(path).body(Body::empty()).unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(response.headers()["x-robots-tag"], "noindex", "{path}");
        }
        exec_sql(
            &state,
            &format!(
                "UPDATE recipe_public_links SET expires_at = now() - interval '1 second' WHERE id = {}",
                link["id"]
            ),
        )
        .await;
        let (status, _, body) = public_get(&app, &token).await;
        assert_eq!(status, StatusCode::GONE, "{body}");
        assert_eq!(body["error"]["code"], "LINK_GONE");
        let (_, revoked) = create_link(&app, &owner, recipe, Value::Null).await;
        revoke(&app, &owner, recipe, revoked["id"].as_i64().unwrap()).await;
        let (status, _, _) = public_get(&app, revoked["token"].as_str().unwrap()).await;
        assert_eq!(status, StatusCode::GONE);

        // Deleting the recipe deletes its links: 404.
        let (_, live) = create_link(&app, &owner, recipe, Value::Null).await;
        let (status, _) = send_json(&app, "DELETE", &uri, Some(&owner), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _, _) = public_get(&app, live["token"].as_str().unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    async fn save_copy(
        app: &axum::Router,
        token: Option<&str>,
        link_token: &Value,
    ) -> (StatusCode, Value) {
        send_json(
            app,
            "POST",
            "/api/v1/recipes/from-public-link",
            token,
            Some(serde_json::json!({ "recipeToken": link_token })),
        )
        .await
    }

    /// Everything of a recipe that belongs to its content; section and line ids
    /// are the copy's own.
    fn content(recipe: &Value) -> Value {
        let mut content = serde_json::Map::new();
        for key in [
            "name",
            "tags",
            "source",
            "time",
            "workMinutes",
            "overallMinutes",
            "sizeNumber",
            "sizeText",
            "sizeNote",
            "notes",
            "mainImage",
            "images",
            "sections",
        ] {
            assert!(recipe.get(key).is_some(), "{key} is missing: {recipe}");
            content.insert(key.into(), recipe[key].clone());
        }
        for section in content["sections"].as_array_mut().unwrap() {
            section.as_object_mut().unwrap().remove("id");
            for line in section["ingredients"].as_array_mut().unwrap() {
                line.as_object_mut().unwrap().remove("id");
            }
        }
        Value::Object(content)
    }

    #[tokio::test]
    async fn saving_a_public_recipe_copies_its_content_only() {
        use foodly_backend::services::image_cleanup::cleanup_orphan_images;

        // Own storage directory: the image cleanup below deletes files.
        let dir = std::env::temp_dir().join(format!("foodly-869-{}", std::process::id()));
        let state = AppState {
            image_storage_path: dir.clone(),
            ..test_state().await
        };
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (viewer, viewer_id) = user(&app, "Viewer").await;
        let (guest, guest_id) = user(&app, "Guest").await;
        exec_sql(
            &state,
            "INSERT INTO ingredients (id, name) OVERRIDING SYSTEM VALUE VALUES (900001, 'Testmehl Type 1'); \
             INSERT INTO ingredient_aliases (ingredient_id, alias) VALUES (900001, 'Testmehl')",
        )
        .await;
        let main = upload_image_id(&app, &owner, &test_png(b"869 main")).await;
        let gallery = upload_image_id(&app, &owner, &test_png(b"869 gallery")).await;
        let body = serde_json::json!({
            "name": "Ofengemüse",
            "tags": ["vegan", "Schnell"],
            "source": "https://example.com/ofengemuese",
            "workMinutes": 15,
            "overallMinutes": 45,
            "sizeNumber": 2.5,
            "sizeText": "Portionen",
            "sizeNote": "1 Blech",
            "notes": ["Schmeckt auch kalt"],
            "mainImage": main,
            "images": [main, gallery],
            "sections": [
                {
                    "name": "Teig",
                    "ingredients": [
                        { "ingredient": 900_001, "displayName": "Testmehl", "amount": "500", "unit": "g" },
                        { "text": "Karotten", "amount": "3", "amountPrefix": "ca." }
                    ],
                    "steps": ["Schneiden", "Backen"]
                },
                { "name": null, "ingredients": [], "steps": ["Servieren"] }
            ]
        });
        let (status, original) =
            send_json(&app, "POST", "/api/v1/recipes", Some(&owner), Some(body)).await;
        assert!(status.is_success(), "{original}");
        let recipe = original["id"].as_i64().unwrap();
        let uri = format!("/api/v1/recipes/{recipe}");
        for (method, path, who, payload) in [
            (
                "PUT",
                "viewers",
                &owner,
                serde_json::json!({ "userIds": [viewer_id] }),
            ),
            (
                "PUT",
                "notes/me",
                &owner,
                serde_json::json!({ "text": "Geheime Notiz" }),
            ),
            (
                "PUT",
                "ratings/me",
                &viewer,
                serde_json::json!({ "rating": 4.5 }),
            ),
            (
                "POST",
                "comments",
                &viewer,
                serde_json::json!({ "text": "Geheimer Kommentar" }),
            ),
        ] {
            let path = format!("{uri}/{path}");
            let (status, body) = send_json(&app, method, &path, Some(who), Some(payload)).await;
            assert!(status.is_success(), "{path}: {body}");
        }
        let (_, before) = send_json(&app, "GET", &uri, Some(&owner), None).await;

        let (_, link) = create_link(&app, &owner, recipe, Value::Null).await;
        let (status, copy) = save_copy(&app, Some(&guest), &link["token"]).await;
        assert_eq!(status, StatusCode::OK, "{copy}");

        let (_, _, public) = public_get(&app, link["token"].as_str().unwrap()).await;
        // Only the public view brings the plural along (#896).
        let mut public = content(&public);
        for section in public["sections"].as_array_mut().unwrap() {
            for line in section["ingredients"].as_array_mut().unwrap() {
                let ingredient = line["ingredient"].as_object_mut().unwrap();
                assert!(ingredient.remove("plural").is_some());
                assert!(ingredient.remove("weightPlural").is_some());
            }
        }
        assert_eq!(content(&copy), public);
        assert_eq!(copy["name"], "Ofengemüse");
        let line = &copy["sections"][0]["ingredients"][0];
        assert_eq!(line["ingredient"]["id"], 900_001);
        assert_eq!(line["displayName"], "Testmehl");

        // The caller's own recipe, without anything personal of the original.
        assert_ne!(copy["id"], original["id"]);
        assert_eq!(copy["owner"], guest_id);
        assert_eq!(copy["myRole"], "owner");
        for key in [
            "editors",
            "viewers",
            "editorGroups",
            "viewerGroups",
            "rating",
        ] {
            assert_eq!(copy[key], serde_json::json!([]), "{key}");
        }
        let copy_uri = format!("/api/v1/recipes/{}", copy["id"]);
        let (_, comments) = send_json(
            &app,
            "GET",
            &format!("{copy_uri}/comments"),
            Some(&guest),
            None,
        )
        .await;
        assert_eq!(comments["data"], serde_json::json!([]));
        let (_, note) = send_json(
            &app,
            "GET",
            &format!("{copy_uri}/notes/me"),
            Some(&guest),
            None,
        )
        .await;
        assert!(!note.to_string().contains("Geheim"), "{note}");

        // The original is untouched and still closed to the caller.
        let (_, after) = send_json(&app, "GET", &uri, Some(&owner), None).await;
        assert_eq!(after, before);
        let (status, _) = send_json(&app, "GET", &uri, Some(&guest), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Its images survive the original.
        let (status, _) = send_json(&app, "DELETE", &uri, Some(&owner), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        exec_sql(
            &state,
            "UPDATE images SET uploaded_at = now() - interval '48 hours'; \
             UPDATE image_releases SET released_at = now() - interval '48 hours'",
        )
        .await;
        let report = cleanup_orphan_images(&state.pool, &state.image_storage_path, 24)
            .await
            .unwrap();
        assert_eq!(report.images, 0);
        let (_, kept) = send_json(&app, "GET", &copy_uri, Some(&guest), None).await;
        assert_eq!(content(&kept), content(&copy));
        assert_eq!(kept["mainImage"]["id"], main);
        assert_eq!(kept["images"].as_array().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn saving_needs_an_account_and_a_live_link() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (guest, _) = user(&app, "Guest").await;
        let recipe = create_test_recipe(&app, &owner, "Brot").await["id"]
            .as_i64()
            .unwrap();
        let (_, live) = create_link(&app, &owner, recipe, Value::Null).await;
        let (_, revoked) = create_link(&app, &owner, recipe, Value::Null).await;
        revoke(&app, &owner, recipe, revoked["id"].as_i64().unwrap()).await;
        let (_, expired) = create_link(&app, &owner, recipe, Value::Null).await;
        exec_sql(
            &state,
            &format!(
                "UPDATE recipe_public_links SET expires_at = now() - interval '1 second' WHERE id = {}",
                expired["id"]
            ),
        )
        .await;

        let (status, _) = save_copy(&app, None, &live["token"]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        for link in [&revoked, &expired] {
            let (status, body) = save_copy(&app, Some(&guest), &link["token"]).await;
            assert_eq!(status, StatusCode::GONE, "{body}");
            assert_eq!(body["error"]["code"], "LINK_GONE");
        }
        let (status, _) = save_copy(&app, Some(&guest), &"unbekannt".into()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = save_copy(&app, Some(&guest), &Value::Null).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (_, list) = send_json(&app, "GET", "/api/v1/recipes", Some(&guest), None).await;
        assert_eq!(list["data"], serde_json::json!([]), "nothing was created");
        send_json(
            &app,
            "DELETE",
            &format!("/api/v1/recipes/{recipe}"),
            Some(&owner),
            None,
        )
        .await;
        let (status, _) = save_copy(&app, Some(&guest), &live["token"]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn public_read_is_rate_limited_per_ip() {
        let state = test_state().await;
        // The full app runs with rate limiting disabled in tests (oneshot has
        // no ConnectInfo), so mount the public router directly.
        let router = foodly_backend::api::rest::recipes::public_router(
            foodly_backend::RateLimitMode::Direct,
        )
        .with_state(state);
        let request = |ip: [u8; 4]| {
            let mut req = Request::builder()
                .uri("/recipes/unbekannt")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    ip, 4000,
                ))));
            req
        };
        let burst = foodly_backend::api::rest::recipes::PUBLIC_RATE_LIMIT_BURST as usize;
        // A few extra requests, so one refilled slot on a slow runner does
        // not make the test flaky.
        let mut statuses = Vec::new();
        for _ in 0..burst + 5 {
            statuses.push(
                router
                    .clone()
                    .oneshot(request([10, 0, 0, 1]))
                    .await
                    .unwrap(),
            );
        }
        assert!(
            statuses[..burst]
                .iter()
                .all(|r| r.status() == StatusCode::NOT_FOUND)
        );
        let limited = statuses[burst..]
            .iter()
            .find(|r| r.status() == StatusCode::TOO_MANY_REQUESTS)
            .expect("rate limit must apply after the burst");
        assert_eq!(limited.headers()["x-robots-tag"], "noindex");
        assert_eq!(limited.headers()["cache-control"], "no-store");
        // Another client is not affected.
        let other = router
            .clone()
            .oneshot(request([10, 0, 0, 2]))
            .await
            .unwrap();
        assert_eq!(other.status(), StatusCode::NOT_FOUND);
    }
}

// ─── Invite links to recipes (Foodly-FE #868) ───────────────────────────

mod share_invites {
    use super::*;
    use serde_json::json;

    async fn user(app: &axum::Router, name: &str) -> (String, i64) {
        let email = format!("{}@example.com", name.to_lowercase());
        let (token, _) = register_test_user(app, name, &email, "password123").await;
        let id = me_id(app, &token).await;
        (token, id)
    }

    struct Fixture {
        state: AppState,
        app: axum::Router,
        owner: String,
        owner_id: i64,
        recipe: i64,
    }

    impl Fixture {
        async fn new() -> Self {
            let state = test_state().await;
            let app = app(state.clone());
            let (owner, owner_id) = user(&app, "Owner").await;
            let recipe = create_test_recipe(&app, &owner, "Linsensuppe").await["id"]
                .as_i64()
                .unwrap();
            Self {
                state,
                app,
                owner,
                owner_id,
                recipe,
            }
        }

        fn uri(&self, rest: &str) -> String {
            format!("/api/v1/recipes/{}{rest}", self.recipe)
        }

        async fn create(&self, token: &str, body: Value) -> (StatusCode, Value) {
            send_json(
                &self.app,
                "POST",
                &self.uri("/invites"),
                Some(token),
                Some(body),
            )
            .await
        }

        /// An invite by the owner that has to work.
        async fn invite(&self, body: Value) -> Value {
            let (status, invite) = self.create(&self.owner, body).await;
            assert_eq!(status, StatusCode::CREATED, "{invite}");
            invite
        }

        async fn revoke(&self, token: &str, invite: &Value) -> StatusCode {
            let uri = self.uri(&format!("/invites/{}", invite["id"]));
            send_json(&self.app, "DELETE", &uri, Some(token), None)
                .await
                .0
        }

        async fn list(&self, token: &str) -> (StatusCode, Value) {
            send_json(&self.app, "GET", &self.uri("/invites"), Some(token), None).await
        }

        /// `uses` as the owner's list shows it.
        async fn uses(&self, invite: &Value) -> i64 {
            let (_, list) = self.list(&self.owner).await;
            list["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["id"] == invite["id"])
                .expect("invite is listed")["uses"]
                .as_i64()
                .unwrap()
        }

        async fn accept(&self, token: &str, invite: &Value) -> (StatusCode, Value) {
            accept_token(&self.app, token, invite["token"].as_str().unwrap()).await
        }

        async fn preview(&self, invite: &Value) -> (StatusCode, Value) {
            let uri = format!(
                "/api/v1/public/invites/{}",
                invite["token"].as_str().unwrap()
            );
            send_json(&self.app, "GET", &uri, None, None).await
        }

        /// `(editors, viewers)` as the owner sees them.
        async fn members(&self) -> (Value, Value) {
            let (_, recipe) =
                send_json(&self.app, "GET", &self.uri(""), Some(&self.owner), None).await;
            (recipe["editors"].clone(), recipe["viewers"].clone())
        }

        async fn set(&self, list: &str, ids: &[i64]) {
            let (status, body) = send_json(
                &self.app,
                "PUT",
                &self.uri(&format!("/{list}")),
                Some(&self.owner),
                Some(json!({ "userIds": ids })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }

        /// Shares the recipe with a new group of the owner.
        async fn share_with_group(&self, role: &str, members: &[i64]) {
            let (status, group) = send_json(
                &self.app,
                "POST",
                "/api/v1/groups",
                Some(&self.owner),
                Some(json!({ "name": "Gruppe", "members": members })),
            )
            .await;
            assert!(status.is_success(), "{group}");
            let (editors, viewers) = match role {
                "editor" => (vec![group["id"].clone()], vec![]),
                _ => (vec![], vec![group["id"].clone()]),
            };
            let (status, body) = send_json(
                &self.app,
                "PUT",
                &self.uri("/groups"),
                Some(&self.owner),
                Some(json!({ "editors": editors, "viewers": viewers })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }

    async fn accept_token(app: &axum::Router, token: &str, invite: &str) -> (StatusCode, Value) {
        let uri = format!("/api/v1/invites/{invite}/accept");
        send_json(app, "POST", &uri, Some(token), None).await
    }

    fn code(body: &Value) -> &str {
        body["error"]["code"].as_str().unwrap_or_default()
    }

    #[tokio::test]
    async fn accept_gives_the_role_and_counts_once() {
        let f = Fixture::new().await;
        let (anna, anna_id) = user(&f.app, "Anna").await;
        let (ben, ben_id) = user(&f.app, "Ben").await;

        let editor = f.invite(json!({ "role": "editor" })).await;
        assert_eq!(editor["token"].as_str().unwrap().len(), 43);
        assert_eq!(editor["role"], "editor");
        assert_eq!(editor["createdBy"], f.owner_id);
        assert!(editor["expiresAt"].is_null());
        assert!(editor["maxUses"].is_null());
        assert_eq!(editor["uses"], 0);
        let viewer = f.invite(json!({ "role": "viewer", "maxUses": 100 })).await;
        assert_eq!(viewer["maxUses"], 100);

        // Opening the preview counts nothing.
        for _ in 0..3 {
            assert_eq!(f.preview(&editor).await.0, StatusCode::OK);
        }
        assert_eq!(f.uses(&editor).await, 0);

        let (status, body) = f.accept(&anna, &editor).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({ "kind": "recipe", "id": f.recipe, "role": "editor", "changed": true })
        );
        let (status, body) = f.accept(&ben, &viewer).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["role"], "viewer");
        assert_eq!(body["changed"], true);
        assert_eq!(f.members().await, (json!([anna_id]), json!([ben_id])));

        // The roles work: Anna edits (and so lists invites), Ben only reads.
        assert_eq!(f.list(&anna).await.0, StatusCode::OK);
        let (status, seen) = send_json(&f.app, "GET", &f.uri(""), Some(&ben), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(seen["myRole"], "viewer");

        // Again: nothing changes, nothing counts.
        let (status, body) = f.accept(&anna, &editor).await;
        assert_eq!(
            (status, &body["changed"]),
            (StatusCode::OK, &Value::Bool(false))
        );
        assert_eq!(f.uses(&editor).await, 1);
        assert_eq!(f.uses(&viewer).await, 1);

        // Newest first.
        let (_, list) = f.list(&f.owner).await;
        assert_eq!(list["data"][0]["id"], viewer["id"]);
        assert_eq!(list["data"][1]["id"], editor["id"]);

        // Accepting needs an account.
        let uri = format!(
            "/api/v1/invites/{}/accept",
            editor["token"].as_str().unwrap()
        );
        let (status, _) = send_json(&f.app, "POST", &uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn same_or_higher_role_changes_nothing() {
        let f = Fixture::new().await;
        let (editor, editor_id) = user(&f.app, "Editor").await;
        let (viewer, viewer_id) = user(&f.app, "Viewer").await;
        let (group_editor, group_editor_id) = user(&f.app, "GroupEditor").await;
        f.set("editors", &[editor_id]).await;
        f.set("viewers", &[viewer_id]).await;
        f.share_with_group("editor", &[group_editor_id]).await;
        let before = f.members().await;

        let as_editor = f.invite(json!({ "role": "editor" })).await;
        let as_viewer = f.invite(json!({ "role": "viewer" })).await;
        for (who, invite, role) in [
            (&f.owner, &as_editor, "owner"),
            (&f.owner, &as_viewer, "owner"),
            (&editor, &as_editor, "editor"),
            (&editor, &as_viewer, "editor"),
            (&viewer, &as_viewer, "viewer"),
            (&group_editor, &as_editor, "editor"),
            (&group_editor, &as_viewer, "editor"),
        ] {
            let (status, body) = f.accept(who, invite).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["changed"], false, "{role}");
            assert_eq!(body["role"], role);
        }
        assert_eq!(f.members().await, before);
        assert_eq!(f.uses(&as_editor).await, 0);
        assert_eq!(f.uses(&as_viewer).await, 0);
    }

    /// A direct viewer moves to the editors with their `added_at`; a viewer
    /// through a group becomes a direct editor.
    #[tokio::test]
    async fn editor_invite_promotes_viewers() {
        let f = Fixture::new().await;
        let (viewer, viewer_id) = user(&f.app, "Viewer").await;
        let (group_viewer, group_viewer_id) = user(&f.app, "GroupViewer").await;
        f.set("viewers", &[viewer_id]).await;
        f.share_with_group("viewer", &[group_viewer_id]).await;
        exec_sql(
            &f.state,
            "UPDATE recipe_viewers SET added_at = '2020-01-02T03:04:05Z'",
        )
        .await;

        let invite = f.invite(json!({ "role": "editor" })).await;
        for who in [&viewer, &group_viewer] {
            let (status, body) = f.accept(who, &invite).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["role"], "editor");
            assert_eq!(body["changed"], true);
        }
        assert_eq!(
            f.members().await,
            (json!([viewer_id, group_viewer_id]), json!([]))
        );
        assert_eq!(f.uses(&invite).await, 2);
        let (_, seen) = send_json(&f.app, "GET", &f.uri(""), Some(&viewer), None).await;
        assert_eq!(seen["myRole"], "editor");
        assert!(
            seen["myAccessSince"]
                .as_str()
                .unwrap()
                .starts_with("2020-01-02T03:04:05"),
            "{}",
            seen["myAccessSince"]
        );
    }

    #[tokio::test]
    async fn last_use_goes_to_exactly_one_of_two_concurrent_accepts() {
        let f = Fixture::new().await;
        let (anna, _) = user(&f.app, "Anna").await;
        let (ben, _) = user(&f.app, "Ben").await;

        // Several rounds, so a missing lock has more than one chance to show.
        for round in 0..10 {
            let invite = f.invite(json!({ "role": "viewer", "maxUses": 1 })).await;
            let link = invite["token"].as_str().unwrap().to_string();
            let start = |who: &str| {
                let (app, who, link) = (f.app.clone(), who.to_string(), link.clone());
                tokio::spawn(async move { accept_token(&app, &who, &link).await })
            };
            let (a, b) = (start(&anna), start(&ben));
            let (a, b) = (a.await.unwrap(), b.await.unwrap());
            let (winner, loser) = if a.0 == StatusCode::OK {
                (&anna, &b)
            } else {
                (&ben, &a)
            };
            assert_eq!(loser.0, StatusCode::GONE, "round {round}: {a:?} {b:?}");
            assert_eq!(code(&loser.1), "INVITE_USED_UP");
            assert_eq!(f.uses(&invite).await, 1);

            // The one who is in may open the used-up link again.
            let (status, body) = f.accept(winner, &invite).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["changed"], false);
            assert_eq!(f.preview(&invite).await.0, StatusCode::OK);

            f.set("viewers", &[]).await;
            assert_eq!(f.revoke(&f.owner, &invite).await, StatusCode::NO_CONTENT);
        }
    }

    #[tokio::test]
    async fn gone_and_unknown_invites() {
        let f = Fixture::new().await;
        let (anna, anna_id) = user(&f.app, "Anna").await;
        let (ben, _) = user(&f.app, "Ben").await;

        let revoked = f.invite(json!({ "role": "viewer" })).await;
        assert_eq!(f.accept(&anna, &revoked).await.0, StatusCode::OK);
        for _ in 0..2 {
            assert_eq!(f.revoke(&f.owner, &revoked).await, StatusCode::NO_CONTENT);
        }
        let expired = f.invite(json!({ "role": "viewer" })).await;
        exec_sql(
            &f.state,
            &format!(
                "UPDATE share_invites SET expires_at = now() - interval '1 second' WHERE id = {}",
                expired["id"]
            ),
        )
        .await;
        for invite in [&revoked, &expired] {
            for who in [&anna, &ben, &f.owner] {
                let (status, body) = f.accept(who, invite).await;
                assert_eq!((status, code(&body)), (StatusCode::GONE, "LINK_GONE"));
            }
            let (status, body) = f.preview(invite).await;
            assert_eq!((status, code(&body)), (StatusCode::GONE, "LINK_GONE"));
        }
        // Whoever accepted before stays in.
        assert_eq!(f.members().await.1, json!([anna_id]));
        assert_eq!(f.list(&f.owner).await.1["data"], json!([]));

        let unknown = json!({ "id": 999_999, "token": "unbekannt" });
        assert_eq!(f.accept(&anna, &unknown).await.0, StatusCode::NOT_FOUND);
        assert_eq!(f.preview(&unknown).await.0, StatusCode::NOT_FOUND);
        assert_eq!(f.revoke(&f.owner, &unknown).await, StatusCode::NOT_FOUND);

        // An invite of another recipe cannot be revoked through this one.
        let live = f.invite(json!({ "role": "viewer" })).await;
        let other = create_test_recipe(&f.app, &f.owner, "Andere").await["id"].clone();
        let uri = format!("/api/v1/recipes/{other}/invites/{}", live["id"]);
        let (status, _) = send_json(&f.app, "DELETE", &uri, Some(&f.owner), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Deleting the recipe deletes its invites.
        let (status, _) = send_json(&f.app, "DELETE", &f.uri(""), Some(&f.owner), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(f.accept(&ben, &live).await.0, StatusCode::NOT_FOUND);
        assert_eq!(f.preview(&live).await.0, StatusCode::NOT_FOUND);
    }

    /// Removed, left or lowered to a lower role: the same link does not undo it,
    /// a new one does.
    #[tokio::test]
    async fn redeemed_invite_does_not_let_anyone_back_in() {
        let f = Fixture::new().await;
        let (removed, _) = user(&f.app, "Removed").await;
        let (left, _) = user(&f.app, "Left").await;
        let (lowered, lowered_id) = user(&f.app, "Lowered").await;
        let invite = f.invite(json!({ "role": "editor", "maxUses": 3 })).await;
        for who in [&removed, &left, &lowered] {
            assert_eq!(f.accept(who, &invite).await.0, StatusCode::OK);
        }
        let (status, _) =
            send_json(&f.app, "DELETE", &f.uri("/members/me"), Some(&left), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        f.set("editors", &[]).await;
        f.set("viewers", &[lowered_id]).await;

        for who in [&removed, &left, &lowered] {
            let (status, body) = f.accept(who, &invite).await;
            assert_eq!(
                (status, code(&body)),
                (StatusCode::CONFLICT, "INVITE_ALREADY_USED")
            );
        }
        assert_eq!(f.members().await, (json!([]), json!([lowered_id])));
        assert_eq!(f.uses(&invite).await, 3);

        let fresh = f.invite(json!({ "role": "editor" })).await;
        let (status, body) = f.accept(&removed, &fresh).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["changed"], true);
    }

    #[tokio::test]
    async fn create_validates_and_caps_active_invites() {
        let f = Fixture::new().await;
        for bad in [
            json!({}),
            json!({ "role": "owner" }),
            json!({ "role": null }),
            json!({ "role": 1 }),
            json!({ "role": "viewer", "maxUses": 0 }),
            json!({ "role": "viewer", "maxUses": -1 }),
            json!({ "role": "viewer", "maxUses": 101 }),
            json!({ "role": "viewer", "maxUses": 1.5 }),
            json!({ "role": "viewer", "maxUses": "2" }),
            json!({ "role": "viewer", "maxUses": 4_294_967_297_i64 }),
        ] {
            let (status, body) = f.create(&f.owner, bad.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
            assert_eq!(code(&body), "UNPROCESSABLE");
        }
        let past = (chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339();
        for expires_at in [json!(past), json!("morgen"), json!(1_900_000_000)] {
            let body = json!({ "role": "viewer", "expiresAt": expires_at });
            let (status, body) = f.create(&f.owner, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{expires_at}: {body}");
        }
        assert_eq!(f.list(&f.owner).await.1["data"], json!([]));

        let later = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let mut invites = vec![
            f.invite(json!({ "role": "viewer", "expiresAt": later }))
                .await,
        ];
        assert!(invites[0]["expiresAt"].is_string());
        while invites.len() < 20 {
            invites.push(f.invite(json!({ "role": "viewer" })).await);
        }
        let one_more = json!({ "role": "viewer" });
        let (status, _) = f.create(&f.owner, one_more.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Revoked and expired invites do not count.
        f.revoke(&f.owner, &invites[1]).await;
        exec_sql(
            &f.state,
            &format!(
                "UPDATE share_invites SET expires_at = now() - interval '1 minute' WHERE id = {}",
                invites[2]["id"]
            ),
        )
        .await;
        f.invite(one_more.clone()).await;
        f.invite(one_more.clone()).await;
        let (status, _) = f.create(&f.owner, one_more).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn only_owner_and_editors_manage_invites() {
        let f = Fixture::new().await;
        let (editor, editor_id) = user(&f.app, "Editor").await;
        let (group_editor, group_editor_id) = user(&f.app, "GroupEditor").await;
        let (viewer, viewer_id) = user(&f.app, "Viewer").await;
        let (stranger, _) = user(&f.app, "Stranger").await;
        f.set("editors", &[editor_id]).await;
        f.set("viewers", &[viewer_id]).await;
        f.share_with_group("editor", &[group_editor_id]).await;
        let by_owner = f.invite(json!({ "role": "viewer" })).await;

        for who in [&viewer, &stranger] {
            let (status, _) = f.create(who, json!({ "role": "viewer" })).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(f.list(who).await.0, StatusCode::FORBIDDEN);
            assert_eq!(f.revoke(who, &by_owner).await, StatusCode::FORBIDDEN);
        }
        for (who, id) in [(&editor, editor_id), (&group_editor, group_editor_id)] {
            let (status, invite) = f.create(who, json!({ "role": "editor" })).await;
            assert_eq!(status, StatusCode::CREATED, "{invite}");
            assert_eq!(invite["createdBy"], id);
            assert_eq!(f.list(who).await.0, StatusCode::OK);
        }
        // Editors revoke invites of others, and invites outlive their creator's access.
        assert_eq!(f.revoke(&editor, &by_owner).await, StatusCode::NO_CONTENT);
        f.set("editors", &[]).await;
        let (_, list) = f.list(&f.owner).await;
        let by_editor = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["createdBy"] == editor_id)
            .unwrap();
        assert_eq!(f.accept(&stranger, by_editor).await.0, StatusCode::OK);

        let uri = "/api/v1/recipes/999999/invites";
        let (status, _) = send_json(&f.app, "GET", uri, Some(&f.owner), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn full_share_list_refuses_without_counting() {
        let f = Fixture::new().await;
        let (anna, _) = user(&f.app, "Anna").await;
        exec_sql(
            &f.state,
            "INSERT INTO users (name, email, password_hash) \
             SELECT 'Fill ' || n, 'fill' || n || '@example.com', 'x' FROM generate_series(1, 100) n",
        )
        .await;
        for (role, table) in [("editor", "recipe_editors"), ("viewer", "recipe_viewers")] {
            let fill = format!(
                "INSERT INTO {table} (recipe_id, user_id) \
                 SELECT {}, id FROM users WHERE email LIKE 'fill%'",
                f.recipe
            );
            exec_sql(&f.state, &fill).await;
            let invite = f.invite(json!({ "role": role, "maxUses": 1 })).await;
            let (status, body) = f.accept(&anna, &invite).await;
            assert_eq!(
                (status, code(&body)),
                (StatusCode::CONFLICT, "CONFLICT"),
                "{role}: {body}"
            );
            assert_eq!(f.uses(&invite).await, 0);

            // With room again the same link works.
            exec_sql(
                &f.state,
                &format!("DELETE FROM {table} WHERE user_id = (SELECT max(user_id) FROM {table})"),
            )
            .await;
            assert_eq!(f.accept(&anna, &invite).await.0, StatusCode::OK, "{role}");
            exec_sql(&f.state, &format!("DELETE FROM {table}")).await;
        }
    }

    #[tokio::test]
    async fn preview_shows_only_what_is_needed() {
        let f = Fixture::new().await;
        let (editor, editor_id) = user(&f.app, "Editor").await;
        f.set("editors", &[editor_id]).await;
        let hash = upload_test_image(&f.app, &f.owner, &test_png(b"invite")).await;
        exec_sql(
            &f.state,
            &format!(
                "UPDATE recipes SET notes = '{{Geheimnotiz}}', source = 'geheim', \
                 main_image_id = (SELECT id FROM images WHERE hash = '{hash}') WHERE id = {}",
                f.recipe
            ),
        )
        .await;
        let (_, invite) = f.create(&editor, json!({ "role": "viewer" })).await;

        let uri = format!(
            "/api/v1/public/invites/{}",
            invite["token"].as_str().unwrap()
        );
        let request = Request::builder().uri(&uri).body(Body::empty()).unwrap();
        let response = f.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-robots-tag"], "noindex");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");

        let (_, preview) = f.preview(&invite).await;
        assert_eq!(preview["image"]["hash"], hash.as_str());
        // The whole body, so a field added later has to be looked at here.
        assert_eq!(
            preview,
            json!({
                "kind": "recipe",
                "title": "Linsensuppe",
                "image": preview["image"],
                "recipeCount": null,
                "color": null,
                "colorLight": null,
                "colorDark": null,
                "role": "viewer",
                "inviter": { "displayName": "Editor" },
                "expiresAt": null,
            })
        );

        // Creator's account gone: the owner's name, and the invite stays.
        exec_sql(
            &f.state,
            &format!("DELETE FROM users WHERE id = {editor_id}"),
        )
        .await;
        let (status, preview) = f.preview(&invite).await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["inviter"], json!({ "displayName": "Owner" }));
        let (_, list) = f.list(&f.owner).await;
        assert!(list["data"][0]["createdBy"].is_null());
    }

    #[tokio::test]
    async fn preview_shares_the_public_rate_limit() {
        let state = test_state().await;
        let router = foodly_backend::api::rest::recipes::public_router(
            foodly_backend::RateLimitMode::Direct,
        )
        .with_state(state);
        let burst = foodly_backend::api::rest::recipes::PUBLIC_RATE_LIMIT_BURST as usize;
        let mut limited = 0;
        for _ in 0..burst + 5 {
            let mut request = Request::builder()
                .uri("/invites/unbekannt")
                .body(Body::empty())
                .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([10, 0, 0, 1], 4000)),
            ));
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.headers()["x-robots-tag"], "noindex");
            if response.status() == StatusCode::TOO_MANY_REQUESTS {
                limited += 1;
            }
        }
        assert!(limited > 0);
    }

    #[tokio::test]
    async fn migration_runs_twice_without_changes() {
        let f = Fixture::new().await;
        let (anna, anna_id) = user(&f.app, "Anna").await;
        let invite = f.invite(json!({ "role": "editor", "maxUses": 2 })).await;
        assert_eq!(f.accept(&anna, &invite).await.0, StatusCode::OK);
        let before = f.list(&f.owner).await.1;

        foodly_backend::db::run_migrations(&f.state.pool)
            .await
            .unwrap();

        assert_eq!(f.list(&f.owner).await.1, before);
        assert_eq!(before["data"][0]["uses"], 1);
        assert_eq!(f.members().await.0, json!([anna_id]));
    }
}

// ─── Admin API (Foodly-FE #602) ─────────────────────────────────────────

mod admin {
    use super::*;

    const ADMIN_EMAIL: &str = "admin@example.com";

    /// App whose `ADMIN_EMAILS` holds [`ADMIN_EMAIL`] (in another case, to
    /// show matching ignores it).
    async fn admin_app() -> (AppState, axum::Router) {
        let state = AppState {
            admin_emails: foodly_backend::services::admin::parse_admin_emails(
                " ADMIN@Example.com , other-admin@example.com",
            ),
            ..test_state().await
        };
        let app = app(state.clone());
        (state, app)
    }

    /// `(access, refresh, id)` of the admin. Admin addresses cannot be
    /// registered (`EMAIL_RESERVED`), so it gets its address afterwards.
    async fn admin_user(state: &AppState, app: &axum::Router) -> (String, String, i64) {
        let (access, refresh, id) = user(app, "Admin", "admin-to-be@example.com").await;
        exec_sql(
            state,
            &format!("UPDATE users SET email = '{ADMIN_EMAIL}' WHERE id = {id}"),
        )
        .await;
        (access, refresh, id)
    }

    /// `(access, refresh, id)` of a new user.
    async fn user(app: &axum::Router, name: &str, email: &str) -> (String, String, i64) {
        let (access, refresh) = register_test_user(app, name, email, "password123").await;
        let id = me_id(app, &access).await;
        (access, refresh, id)
    }

    async fn call(
        app: &axum::Router,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        send_json(
            app,
            method,
            &format!("/api/v1/admin{path}"),
            Some(token),
            body,
        )
        .await
    }

    fn all_routes(user: i64, group: i64) -> Vec<(&'static str, String, Option<Value>)> {
        vec![
            ("GET", "/users".into(), None),
            (
                "PATCH",
                format!("/users/{user}"),
                Some(serde_json::json!({ "name": "X" })),
            ),
            ("POST", format!("/users/{user}/reset-password"), None),
            ("POST", format!("/users/{user}/disable"), None),
            ("POST", format!("/users/{user}/enable"), None),
            ("GET", "/groups".into(), None),
            (
                "PUT",
                format!("/groups/{group}"),
                Some(serde_json::json!({ "name": "X" })),
            ),
            ("DELETE", format!("/groups/{group}"), None),
            (
                "PUT",
                format!("/groups/{group}/members"),
                Some(serde_json::json!({ "userIds": [] })),
            ),
            (
                "PUT",
                format!("/groups/{group}/owner"),
                Some(serde_json::json!({ "userId": user })),
            ),
            ("GET", "/invites".into(), None),
            (
                "POST",
                "/invites".into(),
                Some(serde_json::json!({ "count": 1 })),
            ),
            ("DELETE", "/invites/ABCDEFGHJK".into(), None),
        ]
    }

    #[tokio::test]
    async fn only_admins_reach_admin_routes_and_is_admin_is_reported() {
        let (state, app) = admin_app().await;
        let (admin, _, _) = admin_user(&state, &app).await;
        let (plain, _, plain_id) = user(&app, "Plain", "plain@example.com").await;
        let (_, group) = send_json(
            &app,
            "POST",
            "/api/v1/groups",
            Some(&plain),
            Some(serde_json::json!({ "name": "G", "members": [] })),
        )
        .await;
        let group = group["id"].as_i64().unwrap();

        for (method, path, body) in all_routes(plain_id, group) {
            let (status, json) = call(&app, &plain, method, &path, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
            assert_eq!(json["error"]["code"], "ADMIN_ONLY", "{method} {path}");
        }
        // Without a token: 401 as everywhere.
        let (status, _) = send_json(&app, "GET", "/api/v1/admin/users", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (_, me) = send_json(&app, "GET", "/api/v1/users/me", Some(&admin), None).await;
        assert_eq!(me["isAdmin"], true);
        assert_eq!(me["email"], ADMIN_EMAIL);
        let (_, me) = send_json(&app, "GET", "/api/v1/users/me", Some(&plain), None).await;
        assert_eq!(me["isAdmin"], false);
        let (status, _) = call(&app, &admin, "GET", "/users", None).await;
        assert_eq!(status, StatusCode::OK);

        // Nobody claims an admin address themselves (register or own change)...
        for email in ["other-admin@example.com", "OTHER-ADMIN@example.com "] {
            let (status, json) = send_json(
                &app,
                "PATCH",
                "/api/v1/users/me",
                Some(&plain),
                Some(serde_json::json!({ "email": email, "currentPassword": "password123" })),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{email}");
            assert_eq!(json["error"]["code"], "EMAIL_RESERVED");
        }
        let (status, json) = send_json(
            &app,
            "POST",
            "/api/v1/auth/register",
            None,
            Some(serde_json::json!({
                "name": "Fake", "email": "Other-Admin@example.com", "password": "password123"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(json["error"]["code"], "EMAIL_RESERVED");
        // ...but an admin can assign it, and the role follows the email at once.
        let (status, _) = call(
            &app,
            &admin,
            "PATCH",
            &format!("/users/{plain_id}"),
            Some(serde_json::json!({ "email": "other-admin@example.com" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(&app, &plain, "GET", "/groups", None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(
            &app,
            &admin,
            "PATCH",
            &format!("/users/{plain_id}"),
            Some(serde_json::json!({ "email": "plain@example.com" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(&app, &plain, "GET", "/groups", None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn empty_admin_emails_means_no_admin() {
        // `test_state` has an empty list.
        let app = app(test_state().await);
        let (token, _, _) = user(&app, "Admin", ADMIN_EMAIL).await;
        let (_, me) = send_json(&app, "GET", "/api/v1/users/me", Some(&token), None).await;
        assert_eq!(me["isAdmin"], false);
        let (status, _) = call(&app, &token, "GET", "/users", None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn admin_lists_searches_and_edits_users() {
        let (state, app) = admin_app().await;
        let (admin, _, admin_id) = admin_user(&state, &app).await;
        let (anna, anna_refresh, anna_id) = user(&app, "Anna Beispiel", "anna@example.com").await;
        let (_, _, _bert_id) = user(&app, "Bert", "bert_x@example.com").await;
        create_test_recipe(&app, &anna, "Annas Suppe").await;
        send_json(
            &app,
            "POST",
            "/api/v1/groups",
            Some(&anna),
            Some(serde_json::json!({ "name": "Annas", "members": [admin_id] })),
        )
        .await;

        let (status, list) = call(&app, &admin, "GET", "/users?q=anna&limit=10", None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let data = list["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        let a = &data[0];
        assert_eq!(a["id"].as_i64(), Some(anna_id));
        assert_eq!(a["email"], "anna@example.com");
        assert_eq!(a["recipeCount"], 1);
        assert_eq!(a["groupCount"], 1);
        assert_eq!(a["isAdmin"], false);
        assert!(a["disabledAt"].is_null());
        assert!(a["createdAt"].is_string());
        // Search covers the email; `_` is literal, not a wildcard.
        let (_, list) = call(&app, &admin, "GET", "/users?q=bert_x", None).await;
        assert_eq!(list["data"].as_array().unwrap().len(), 1);
        let (_, list) = call(&app, &admin, "GET", "/users?q=t_x%40", None).await;
        assert_eq!(list["data"].as_array().unwrap().len(), 1);
        let (_, list) = call(&app, &admin, "GET", "/users?q=a_n", None).await;
        assert!(list["data"].as_array().unwrap().is_empty());
        // Paging.
        let (_, page1) = call(&app, &admin, "GET", "/users?limit=2", None).await;
        assert_eq!(page1["data"].as_array().unwrap().len(), 2);
        assert_eq!(page1["cursor"], "2");
        let (_, page2) = call(&app, &admin, "GET", "/users?limit=2&page=2", None).await;
        assert_eq!(page2["data"].as_array().unwrap().len(), 1);
        assert!(page2["cursor"].is_null());
        let (_, me_row) = call(&app, &admin, "GET", "/users?q=admin@", None).await;
        assert_eq!(me_row["data"][0]["isAdmin"], true);

        // Edit: validation as PATCH /users/me, taken email 409, sessions stay.
        let uri = format!("/users/{anna_id}");
        let (status, body) = call(
            &app,
            &admin,
            "PATCH",
            &uri,
            Some(serde_json::json!({ "name": "  Anna B.  ", "email": "anna.b@example.com" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "Anna B.");
        assert_eq!(body["email"], "anna.b@example.com");
        assert_eq!(refresh_status(&app, &anna_refresh).await, StatusCode::OK);
        for bad in [
            serde_json::json!({ "name": "   " }),
            serde_json::json!({ "email": "kein-mail" }),
        ] {
            let (status, _) = call(&app, &admin, "PATCH", &uri, Some(bad.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        }
        let (status, _) = call(
            &app,
            &admin,
            "PATCH",
            &uri,
            Some(serde_json::json!({ "email": "BERT_X@example.com" })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = call(
            &app,
            &admin,
            "PATCH",
            "/users/999999",
            Some(serde_json::json!({ "name": "X" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            login_status(&app, "anna.b@example.com", "password123").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn reset_password_replaces_it_and_ends_sessions() {
        let (state, app) = admin_app().await;
        let (admin, _, _) = admin_user(&state, &app).await;
        let (_, refresh, id) = user(&app, "Anna", "anna@example.com").await;

        let (status, body) = call(
            &app,
            &admin,
            "POST",
            &format!("/users/{id}/reset-password"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let temporary = body["temporaryPassword"].as_str().unwrap();
        assert!(temporary.len() >= 16);

        assert_eq!(
            login_status(&app, "anna@example.com", "password123").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            login_status(&app, "anna@example.com", temporary).await,
            StatusCode::OK
        );
        assert_eq!(
            refresh_status(&app, &refresh).await,
            StatusCode::UNAUTHORIZED
        );
        let (status, _) = call(&app, &admin, "POST", "/users/999999/reset-password", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn disabled_users_are_locked_out_until_enabled() {
        let (state, app) = admin_app().await;
        let (admin, _, admin_id) = admin_user(&state, &app).await;
        let (anna, refresh, id) = user(&app, "Anna", "anna@example.com").await;
        let recipe = create_test_recipe(&app, &anna, "Bleibt").await["id"]
            .as_i64()
            .unwrap();

        let (status, body) =
            call(&app, &admin, "POST", &format!("/users/{id}/disable"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let disabled_at = body["disabledAt"].clone();
        assert!(disabled_at.is_string());
        // Disabling again keeps the first date.
        let (_, body) = call(&app, &admin, "POST", &format!("/users/{id}/disable"), None).await;
        assert_eq!(body["disabledAt"], disabled_at);

        // Running access token rejected, refresh fails, login 401 ACCOUNT_DISABLED.
        let (status, body) = send_json(&app, "GET", "/api/v1/users/me", Some(&anna), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "ACCOUNT_DISABLED");
        assert_eq!(
            refresh_status(&app, &refresh).await,
            StatusCode::UNAUTHORIZED
        );
        let (status, body) = send_json(
            &app,
            "POST",
            "/api/v1/auth/login",
            None,
            Some(serde_json::json!({ "email": "anna@example.com", "password": "password123" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "ACCOUNT_DISABLED");
        // A wrong password does not reveal that the account is disabled.
        let (_, body) = send_json(
            &app,
            "POST",
            "/api/v1/auth/login",
            None,
            Some(serde_json::json!({ "email": "anna@example.com", "password": "falsch123" })),
        )
        .await;
        assert_ne!(body["error"]["code"], "ACCOUNT_DISABLED");

        // Other route groups reject the old token too.
        for (method, uri) in [
            ("POST", "/api/v1/auth/logout"),
            ("GET", "/api/v1/recipes"),
            ("GET", "/api/v1/groups"),
        ] {
            let (status, body) = send_json(
                &app,
                method,
                uri,
                Some(&anna),
                Some(serde_json::json!({ "refreshToken": "x" })),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(body["error"]["code"], "ACCOUNT_DISABLED", "{uri}");
        }

        // Self-disable 422, unknown user 404.
        let (status, _) = call(
            &app,
            &admin,
            "POST",
            &format!("/users/{admin_id}/disable"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = call(&app, &admin, "POST", "/users/999999/disable", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Enable: login works again and the data is still there.
        let (status, body) = call(&app, &admin, "POST", &format!("/users/{id}/enable"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["disabledAt"].is_null());
        let (status, login) = send_json(
            &app,
            "POST",
            "/api/v1/auth/login",
            None,
            Some(serde_json::json!({ "email": "anna@example.com", "password": "password123" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let token = login["accessToken"].as_str().unwrap();
        assert_eq!(get_recipe_json(&app, token, recipe).await["name"], "Bleibt");
    }

    #[tokio::test]
    async fn admin_manages_groups() {
        let (state, app) = admin_app().await;
        let (admin, _, _) = admin_user(&state, &app).await;
        let (owner, _, owner_id) = user(&app, "Owner", "owner@example.com").await;
        let (_, _, bob_id) = user(&app, "Bob", "bob@example.com").await;
        let (_, _, carol_id) = user(&app, "Carol", "carol@example.com").await;
        let (_, group) = send_json(
            &app,
            "POST",
            "/api/v1/groups",
            Some(&owner),
            Some(serde_json::json!({ "name": "Kochclub", "members": [bob_id] })),
        )
        .await;
        let g = group["id"].as_i64().unwrap();
        let recipe = create_test_recipe(&app, &owner, "Geteilt").await["id"]
            .as_i64()
            .unwrap();
        let (status, _) = send_json(
            &app,
            "PUT",
            &format!("/api/v1/recipes/{recipe}/groups"),
            Some(&owner),
            Some(serde_json::json!({ "editors": [], "viewers": [g] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, list) = call(&app, &admin, "GET", "/groups?q=koch", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            list["data"],
            serde_json::json!([{
                "id": g, "name": "Kochclub", "ownerId": owner_id,
                "memberIds": [bob_id], "recipeCount": 1
            }])
        );

        let path = format!("/groups/{g}");
        let (status, body) = call(
            &app,
            &admin,
            "PUT",
            &path,
            Some(serde_json::json!({ "name": "  Kochrunde " })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "Kochrunde");
        let (status, _) = call(
            &app,
            &admin,
            "PUT",
            &path,
            Some(serde_json::json!({ "name": "" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Members: replaced; the owner, unknown users or too many: 422.
        let members = format!("{path}/members");
        let (status, body) = call(
            &app,
            &admin,
            "PUT",
            &members,
            Some(serde_json::json!({ "userIds": [carol_id] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["memberIds"], serde_json::json!([carol_id]));
        for bad in [
            serde_json::json!([owner_id]),
            serde_json::json!([999_999]),
            serde_json::json!((1_000..1_051).collect::<Vec<i64>>()),
        ] {
            let (status, _) = call(
                &app,
                &admin,
                "PUT",
                &members,
                Some(serde_json::json!({ "userIds": bad })),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        }

        // A recipe of someone else shared with the group a day ago: the
        // group owner's access date on it is the share's.
        let other_recipe = create_test_recipe(&app, &admin, "Fremd").await["id"]
            .as_i64()
            .unwrap();
        exec_sql(
            &state,
            &format!(
                "INSERT INTO recipe_groups (recipe_id, group_id, role, added_at) \
                 VALUES ({other_recipe}, {g}, 'viewer', now() - interval '1 day')"
            ),
        )
        .await;
        let owner_since =
            get_recipe_json(&app, &owner, other_recipe).await["myAccessSince"].clone();

        // Owner: only a member; the old owner becomes a member.
        let owner_path = format!("{path}/owner");
        let (status, _) = call(
            &app,
            &admin,
            "PUT",
            &owner_path,
            Some(serde_json::json!({ "userId": bob_id })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, body) = call(
            &app,
            &admin,
            "PUT",
            &owner_path,
            Some(serde_json::json!({ "userId": carol_id })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ownerId"].as_i64(), Some(carol_id));
        assert_eq!(body["memberIds"], serde_json::json!([owner_id]));
        // The old owner keeps their access date on the shared recipe.
        let since = get_recipe_json(&app, &owner, other_recipe).await["myAccessSince"].clone();
        assert_eq!(since, owner_since);
        let (status, _) = call(
            &app,
            &admin,
            "PUT",
            &owner_path,
            Some(serde_json::json!({ "userId": carol_id })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "already the owner"
        );
        for (method, path, body) in [
            (
                "PUT",
                "/groups/999999",
                Some(serde_json::json!({ "name": "X" })),
            ),
            (
                "PUT",
                "/groups/999999/owner",
                Some(serde_json::json!({ "userId": bob_id })),
            ),
        ] {
            let (status, _) = call(&app, &admin, method, path, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }

        // Delete: the recipe share goes with it.
        let (status, _) = call(&app, &admin, "DELETE", &path, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let r = get_recipe_json(&app, &owner, recipe).await;
        assert!(r["viewerGroups"].as_array().unwrap().is_empty());
        let (status, _) = call(&app, &admin, "DELETE", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &app,
            &admin,
            "PUT",
            "/groups/999999/members",
            Some(serde_json::json!({ "userIds": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn admin_manages_invites() {
        let (state, app) = admin_app().await;
        let (admin, _, _) = admin_user(&state, &app).await;

        for count in [0, 21, -1] {
            let (status, _) = call(
                &app,
                &admin,
                "POST",
                "/invites",
                Some(serde_json::json!({ "count": count })),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "count {count}");
        }
        let (status, created) = call(
            &app,
            &admin,
            "POST",
            "/invites",
            Some(serde_json::json!({ "count": 3, "note": "Familie" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let codes: Vec<String> = created["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["code"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(codes.len(), 3);
        assert_eq!(created["data"][0]["note"], "Familie");

        // Redeem one by registering with it (invite mode).
        let invite_app = foodly_backend::app(AppState {
            registration_mode: RegistrationMode::Invite,
            ..state.clone()
        });
        let (status, _) = send_json(
            &invite_app,
            "POST",
            "/api/v1/auth/register",
            None,
            Some(serde_json::json!({
                "name": "Neu", "email": "neu@example.com", "password": "password123",
                "inviteCode": codes[0]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, list) = call(&app, &admin, "GET", "/invites", None).await;
        assert_eq!(status, StatusCode::OK);
        let used = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["code"] == codes[0].as_str())
            .unwrap()
            .clone();
        assert!(used["usedBy"].is_i64());
        assert!(used["usedAt"].is_string());

        let (status, _) = call(
            &app,
            &admin,
            "DELETE",
            &format!("/invites/{}", codes[0]),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let lower = codes[1].to_lowercase();
        let (status, _) = call(&app, &admin, "DELETE", &format!("/invites/{lower}"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(
            &app,
            &admin,
            "DELETE",
            &format!("/invites/{}", codes[1]),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, list) = call(&app, &admin, "GET", "/invites", None).await;
        assert_eq!(list["data"].as_array().unwrap().len(), 2);
    }

    /// Refresh checks the account itself, not only the revocation: a token
    /// that survived (e.g. issued by a login racing the disable) is refused.
    #[tokio::test]
    async fn refresh_is_refused_while_disabled_and_deleted_users_get_401() {
        let (state, app) = admin_app().await;
        let (anna, refresh, id) = user(&app, "Anna", "anna@example.com").await;
        exec_sql(
            &state,
            &format!("UPDATE users SET disabled_at = now() WHERE id = {id}"),
        )
        .await;
        assert_eq!(
            refresh_status(&app, &refresh).await,
            StatusCode::UNAUTHORIZED
        );
        exec_sql(
            &state,
            &format!("UPDATE users SET disabled_at = NULL WHERE id = {id}"),
        )
        .await;
        // Rejected without being consumed, so it still works once enabled.
        assert_eq!(refresh_status(&app, &refresh).await, StatusCode::OK);

        // A token of a deleted account is no longer accepted.
        exec_sql(&state, &format!("DELETE FROM users WHERE id = {id}")).await;
        let (status, body) = send_json(&app, "GET", "/api/v1/users/me", Some(&anna), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "UNAUTHORIZED");
    }

    /// Migration 021 on a database with users: everyone stays active, and
    /// re-running it is harmless.
    #[tokio::test]
    async fn migration_021_keeps_existing_users_active() {
        let (state, app) = admin_app().await;
        let (_, _, _) = user(&app, "Anna", "anna@example.com").await;
        exec_sql(&state, "ALTER TABLE users DROP COLUMN disabled_at").await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            login_status(&app, "anna@example.com", "password123").await,
            StatusCode::OK
        );
        let (admin, _, _) = admin_user(&state, &app).await;
        let (_, list) = call(&app, &admin, "GET", "/users?q=anna", None).await;
        assert!(list["data"][0]["disabledAt"].is_null());
    }

    // ─── Ingredient analysis (Foodly-FE #703) ───────────────────────────

    async fn recipe_with_lines(app: &axum::Router, token: &str, lines: Value) -> i64 {
        let (status, body) = send_json(
            app,
            "POST",
            "/api/v1/recipes",
            Some(token),
            Some(serde_json::json!({
                "name": "R", "notes": [], "images": [],
                "sections": [{ "name": null, "ingredients": lines, "steps": [] }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["id"].as_i64().unwrap()
    }

    #[tokio::test]
    async fn ingredient_texts_and_usage_are_aggregates() {
        let (state, app) = admin_app().await;
        let (admin, _, _) = admin_user(&state, &app).await;
        let (anna, _, _) = user(&app, "Anna", "anna703@example.com").await;
        let (ben, _, _) = user(&app, "Ben", "ben703@example.com").await;
        let line = |text: &str, unit: Option<&str>| serde_json::json!({ "text": text, "amount": "1", "unit": unit });
        // Anna: one recipe with the same text twice (other case, double space), and a catalog line.
        recipe_with_lines(
            &app,
            &anna,
            serde_json::json!([
                line("Zauber  Pulver", Some("EL")),
                line(" zauber pulver ", Some("el.")),
                line("Butter", Some("g")),
            ]),
        )
        .await;
        // Ben (private recipes, still counted): the most frequent spelling wins.
        recipe_with_lines(
            &app,
            &ben,
            serde_json::json!([line("zauber pulver", Some("TL")), line("Feenstaub", None)]),
        )
        .await;
        recipe_with_lines(
            &app,
            &ben,
            serde_json::json!([line("zauber pulver", Some("")), line("Butter", Some("kg"))]),
        )
        .await;

        let (status, texts) = call(&app, &admin, "GET", "/ingredient-texts", None).await;
        assert_eq!(status, StatusCode::OK, "{texts}");
        assert_eq!(
            texts,
            serde_json::json!({ "data": [
                {
                    "key": "zauber pulver", "text": "zauber pulver", "lines": 4, "recipes": 3,
                    "units": [
                        { "unit": "el", "lines": 2 },
                        { "unit": "tl", "lines": 1 },
                        { "unit": null, "lines": 1 }
                    ]
                },
                {
                    "key": "feenstaub", "text": "Feenstaub", "lines": 1, "recipes": 1,
                    "units": [{ "unit": null, "lines": 1 }]
                }
            ] })
        );

        // Linked lines only count in the usage, per catalog entry.
        let (status, usage) = call(&app, &admin, "GET", "/ingredient-usage", None).await;
        assert_eq!(status, StatusCode::OK, "{usage}");
        let data = usage["data"].as_array().unwrap();
        assert_eq!(data.len(), 1, "{usage}");
        assert!(data[0]["ingredientId"].is_i64());
        assert_eq!(data[0]["lines"], 2);
        assert_eq!(data[0]["recipes"], 2);
        assert_eq!(data[0].as_object().unwrap().len(), 3);

        for path in ["/ingredient-texts", "/ingredient-usage"] {
            let (status, body) = call(&app, &anna, "GET", path, None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            assert_eq!(body["error"]["code"], "ADMIN_ONLY");
        }
    }

    #[tokio::test]
    async fn most_frequent_spelling_ties_alphabetically() {
        let (state, app) = admin_app().await;
        let (admin, _, _) = admin_user(&state, &app).await;
        let (anna, _, _) = user(&app, "Anna", "anna703@example.com").await;
        let line = |text: &str| serde_json::json!({ "text": text });
        recipe_with_lines(
            &app,
            &anna,
            serde_json::json!([line("Feenstaub"), line("feenstaub")]),
        )
        .await;
        // Older data may hold untrimmed text: SQL trims and collapses it for spelling and key.
        exec_sql(
            &state,
            "UPDATE recipe_ingredients SET text = '  feenstaub ' WHERE text = 'feenstaub'",
        )
        .await;
        let (_, texts) = call(&app, &admin, "GET", "/ingredient-texts", None).await;
        assert_eq!(texts["data"][0]["text"], "Feenstaub");
        assert_eq!(texts["data"][0]["recipes"], 1);
        assert_eq!(texts["data"][0]["lines"], 2);
    }
}

// ─── Recipe size: decimal servings and sizeNote (Foodly-FE #634) ─────────

fn sized_recipe(size_number: Value, size_note: Option<&str>) -> Value {
    let mut body = serde_json::json!({
        "name": "Lasagne", "notes": [], "images": [], "sections": [],
        "sizeNumber": size_number, "sizeText": "{Portionen}"
    });
    if let Some(note) = size_note {
        body["sizeNote"] = Value::from(note);
    }
    body
}

#[tokio::test]
async fn test_recipe_size_number_decimal_634() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) = register_test_user(&app, "Cook", "size634@example.com", "password123").await;

    let (status, created) = send_json(
        &app,
        "POST",
        "/api/v1/recipes",
        Some(&token),
        Some(sized_recipe(Value::from(2.5), None)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["sizeNumber"], 2.5);
    let id = created["id"].as_i64().unwrap();
    let uri = format!("/api/v1/recipes/{id}");
    assert_eq!(get_recipe_json(&app, &token, id).await["sizeNumber"], 2.5);

    // Rounded half away from zero to two decimals; whole numbers stay JSON integers.
    for (sent, stored) in [
        (2.555, Value::from(2.56)),
        (0.005, Value::from(0.01)),
        (4.0, Value::from(4)),
    ] {
        let (status, updated) = send_json(
            &app,
            "PUT",
            &uri,
            Some(&token),
            Some(sized_recipe(Value::from(sent), None)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_eq!(updated["sizeNumber"], stored, "sent {sent}");
    }
    assert_eq!(get_recipe_json(&app, &token, id).await["sizeNumber"], 4);
    assert!(get_recipe_json(&app, &token, id).await["sizeNumber"].is_i64());

    // The list preview carries the same value.
    let (_, list) = send_json(&app, "GET", "/api/v1/recipes", Some(&token), None).await;
    assert_eq!(list["data"][0]["sizeNumber"], 4);
    assert!(list["data"][0]["sizeNote"].is_null());

    for bad in [0.0, -1.0, 0.004, 10000.0, 9999.994999999996] {
        let (status, body) = send_json(
            &app,
            "PUT",
            &uri,
            Some(&token),
            Some(sized_recipe(Value::from(bad), None)),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }
    let (status, _) = send_json(
        &app,
        "POST",
        "/api/v1/recipes",
        Some(&token),
        Some(sized_recipe(Value::from(0), None)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(get_recipe_json(&app, &token, id).await["sizeNumber"], 4);

    // The largest value the column holds.
    let (status, updated) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(sized_recipe(Value::from(9999.99), None)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["sizeNumber"], 9999.99);
}

#[tokio::test]
async fn test_recipe_size_note_634() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) = register_test_user(&app, "Cook", "note634@example.com", "password123").await;
    let note = "1 {Auflaufform} (30×20 cm)";

    let (status, created) = send_json(
        &app,
        "POST",
        "/api/v1/recipes",
        Some(&token),
        Some(sized_recipe(Value::from(4), Some(note))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["sizeNote"], note);
    let id = created["id"].as_i64().unwrap();
    let uri = format!("/api/v1/recipes/{id}");
    assert_eq!(get_recipe_json(&app, &token, id).await["sizeNote"], note);

    // Copy without a body takes it over 1:1, copy with a body takes what the body says.
    let (status, copy) = send_json(&app, "POST", &format!("{uri}/copy"), Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    assert_eq!(copy["sizeNote"], note);
    assert_eq!(copy["sizeNumber"], 4);
    let (status, copy) = send_json(
        &app,
        "POST",
        &format!("{uri}/copy"),
        Some(&token),
        Some(sized_recipe(Value::from(2.5), Some("1 {Springform}"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    assert_eq!(copy["sizeNote"], "1 {Springform}");
    assert_eq!(copy["sizeNumber"], 2.5);

    // Change it, then a write without the field clears it (missing = null).
    let (status, updated) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(sized_recipe(Value::from(4), Some("2 {Bleche}"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["sizeNote"], "2 {Bleche}");
    let (status, updated) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(sized_recipe(Value::from(4), None)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert!(updated["sizeNote"].is_null());

    // Allowed without a number (old clients must not break), and length-checked like sizeText.
    let (status, body) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(sized_recipe(Value::Null, Some(note))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["sizeNumber"].is_null());
    assert_eq!(body["sizeNote"], note);
    let too_long = "x".repeat(foodly_backend::services::validation::MAX_TEXT_CHARS + 1);
    let (status, _) = send_json(
        &app,
        "PUT",
        &uri,
        Some(&token),
        Some(sized_recipe(Value::Null, Some(&too_long))),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn test_recipe_size_migration_keeps_integers_634() {
    let state = test_state().await;
    let app = app(state.clone());
    let (token, _) = register_test_user(&app, "Cook", "mig634@example.com", "password123").await;
    let mut ids = Vec::new();
    for size in [4, 3, 7] {
        let (status, created) = send_json(
            &app,
            "POST",
            "/api/v1/recipes",
            Some(&token),
            Some(sized_recipe(Value::from(size), None)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        ids.push(created["id"].as_i64().unwrap());
    }

    // Back to the schema before 026, with values the old INT column accepted.
    exec_sql(
        &state,
        &format!(
            "ALTER TABLE recipes DROP CONSTRAINT recipes_size_number_check, DROP COLUMN size_note;
             ALTER TABLE recipes ALTER COLUMN size_number TYPE INT USING size_number::int;
             UPDATE recipes SET size_number = 0 WHERE id = {};
             UPDATE recipes SET size_number = 12000 WHERE id = {};",
            ids[1], ids[2]
        ),
    )
    .await;
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();
    foodly_backend::db::run_migrations(&state.pool)
        .await
        .unwrap();

    let first = get_recipe_json(&app, &token, ids[0]).await;
    assert_eq!(first["sizeNumber"], 4);
    assert_eq!(first["sizeText"], "{Portionen}");
    assert!(first["sizeNote"].is_null());
    // Values the new column cannot hold become "no scaling"; the size text stays.
    for id in &ids[1..] {
        let recipe = get_recipe_json(&app, &token, *id).await;
        assert!(recipe["sizeNumber"].is_null(), "{recipe}");
        assert_eq!(recipe["sizeText"], "{Portionen}");
    }
}

// ─── Delta sync: syncVersion, sync-state, ETag (Foodly-FE #624) ─────────

/// Shared categories in the access model (Foodly-FE #870). No route shares a
/// category yet, so the tests write the shares with SQL.
mod shared_categories {
    use super::*;
    use serde_json::json;

    async fn user(app: &axum::Router, name: &str) -> (String, i64) {
        let email = format!("{}@example.com", name.to_lowercase());
        let (token, _) = register_test_user(app, name, &email, "password123").await;
        let id = me_id(app, &token).await;
        (token, id)
    }

    async fn call(
        app: &axum::Router,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        send_json(app, method, &format!("/api/v1{path}"), Some(token), body).await
    }

    async fn ok(
        app: &axum::Router,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Value {
        let (status, body) = call(app, token, method, path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {body}");
        body
    }

    async fn recipe(app: &axum::Router, token: &str, name: &str) -> i64 {
        create_test_recipe(app, token, name).await["id"]
            .as_i64()
            .unwrap()
    }

    async fn group(app: &axum::Router, owner: &str, members: &[i64]) -> i64 {
        let body = json!({ "name": "WG", "members": members });
        ok(app, owner, "POST", "/groups", Some(body)).await["id"]
            .as_i64()
            .unwrap()
    }

    async fn set_members(app: &axum::Router, owner: &str, group: i64, members: &[i64]) {
        let body = json!({ "members": members });
        ok(app, owner, "PUT", &format!("/groups/{group}"), Some(body)).await;
    }

    async fn category(app: &axum::Router, token: &str, recipes: &[i64]) -> i64 {
        let body = json!({ "name": "Backen", "color": "#fff" });
        let id = ok(app, token, "POST", "/categories", Some(body)).await["id"]
            .as_i64()
            .unwrap();
        set_recipes(app, token, id, recipes).await;
        id
    }

    async fn set_recipes(app: &axum::Router, token: &str, category: i64, recipes: &[i64]) {
        let path = format!("/categories/{category}/recipes");
        ok(
            app,
            token,
            "PUT",
            &path,
            Some(json!({ "recipeIds": recipes })),
        )
        .await;
    }

    /// Shares the category with a person, `None` ends the share.
    async fn member(state: &AppState, category: i64, user: i64, role: Option<&str>) {
        let sql = role.map_or_else(
            || {
                format!(
                    "DELETE FROM user_category_members WHERE category_id = {category} AND user_id = {user}"
                )
            },
            |role| {
                format!(
                    "INSERT INTO user_category_members (category_id, user_id, role)
                     VALUES ({category}, {user}, '{role}')
                     ON CONFLICT (category_id, user_id) DO UPDATE SET role = EXCLUDED.role"
                )
            },
        );
        exec_sql(state, &sql).await;
    }

    async fn group_share(state: &AppState, category: i64, group: i64, role: &str) {
        exec_sql(
            state,
            &format!(
                "INSERT INTO user_category_groups (category_id, group_id, role)
                 VALUES ({category}, {group}, '{role}')
                 ON CONFLICT (category_id, group_id) DO UPDATE SET role = EXCLUDED.role"
            ),
        )
        .await;
    }

    /// `recipe` is in `category`, added by `user`.
    async fn added(state: &AppState, category: i64, recipe: i64, user: i64) {
        exec_sql(
            state,
            &format!(
                "INSERT INTO user_category_recipes (category_id, recipe_id, position, added_by)
                 VALUES ({category}, {recipe}, 99, {user})"
            ),
        )
        .await;
    }

    /// The caller's role and `myAccessSince`, checked to be the same in
    /// `sync-state`, detail and list; `None` without access.
    async fn access(app: &axum::Router, token: &str, recipe: i64) -> Option<(String, String)> {
        let find = |list: &Value| {
            list["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == recipe)
                .cloned()
        };
        let read = |r: &Value| {
            (
                r["myRole"].as_str().unwrap().to_string(),
                r["myAccessSince"].as_str().unwrap().to_string(),
            )
        };
        let synced = find(&ok(app, token, "GET", "/recipes/sync-state", None).await);
        let listed = find(&ok(app, token, "GET", "/recipes?limit=100", None).await);
        let (status, detail) = call(app, token, "GET", &format!("/recipes/{recipe}"), None).await;
        let synced = synced.as_ref().map(read);
        assert_eq!(synced, listed.as_ref().map(read), "list");
        if synced.is_some() {
            assert_eq!(synced, Some(read(&detail)), "detail");
            assert_eq!(
                detail["categoryShare"],
                listed.unwrap()["categoryShare"],
                "categoryShare"
            );
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{detail}");
        }
        synced
    }

    async fn role(app: &axum::Router, token: &str, recipe: i64) -> Option<String> {
        access(app, token, recipe).await.map(|(role, _)| role)
    }

    /// `(syncVersion, categoryShare)`
    async fn version(app: &axum::Router, token: &str, recipe: i64) -> (i64, Value) {
        let r = ok(app, token, "GET", &format!("/recipes/{recipe}"), None).await;
        (
            r["syncVersion"].as_i64().unwrap(),
            r["categoryShare"].clone(),
        )
    }

    async fn found(app: &axum::Router, token: &str, filters: Value) -> Vec<i64> {
        let body = json!({ "filters": filters });
        let list = ok(app, token, "POST", "/recipes/search", Some(body)).await;
        let ids: Vec<i64> = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();
        assert_eq!(list["total"], ids.len());
        ids
    }

    /// Role in the category × base role of the person who added the recipe,
    /// for a person and for owner and member of a group: the weaker one wins,
    /// nobody becomes the owner.
    #[tokio::test]
    async fn weaker_of_category_role_and_base_role() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let (person, person_id) = user(&app, "Person").await;
        let (lead, _) = user(&app, "Lead").await;
        let (mate, mate_id) = user(&app, "Mate").await;
        let wg = group(&app, &lead, &[mate_id]).await;
        let via = group(&app, &cook, &[anna_id]).await;

        // Anna's base roles, directly and through a group.
        let own = recipe(&app, &anna, "own").await;
        let mut recipes = vec![(own, Some("editor"), "owner")];
        for (list, base) in [("editors", "editor"), ("viewers", "viewer")] {
            let direct = recipe(&app, &cook, base).await;
            let body = json!({ "userIds": [anna_id] });
            let path = format!("/recipes/{direct}/{list}");
            ok(&app, &cook, "PUT", &path, Some(body)).await;
            recipes.push((direct, Some(base), base));
            let grouped = recipe(&app, &cook, base).await;
            let mut body = json!({ "editors": [], "viewers": [] });
            body[list] = json!([via]);
            let path = format!("/recipes/{grouped}/groups");
            ok(&app, &cook, "PUT", &path, Some(body)).await;
            recipes.push((grouped, Some(base), base));
        }
        let none = recipe(&app, &cook, "none").await;
        recipes.push((none, None, "none"));

        let c = category(&app, &anna, &[]).await;
        for (id, _, _) in &recipes {
            added(&state, c, *id, anna_id).await;
        }
        for category_role in ["editor", "viewer"] {
            member(&state, c, person_id, Some(category_role)).await;
            group_share(&state, c, wg, category_role).await;
            for (id, base, name) in &recipes {
                let expected = base.map(|b| {
                    if b == "viewer" {
                        "viewer"
                    } else {
                        category_role
                    }
                });
                for (who, token) in [("person", &person), ("lead", &lead), ("mate", &mate)] {
                    assert_eq!(
                        role(&app, token, *id).await.as_deref(),
                        expected,
                        "{who}: category {category_role}, base {name}"
                    );
                }
            }
            let share = version(&app, &anna, own).await.1;
            assert_eq!(share, category_role);
            assert_eq!(version(&app, &cook, none).await.1, Value::Null);
        }
        // Anna's own access is what it was.
        assert_eq!(role(&app, &anna, own).await.as_deref(), Some("owner"));
        assert_eq!(role(&app, &anna, none).await, None);
    }

    #[tokio::test]
    async fn strongest_path_wins_and_since_is_the_earliest() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let c = category(&app, &anna, &[soup]).await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let since = |day: u32| format!("2026-01-{day:02}T00:00:00+00:00");

        // Only through the category: the latest of share and adding the recipe.
        member(&state, c, ben_id, Some("editor")).await;
        exec_sql(
            &state,
            "UPDATE user_category_recipes SET added_at = '2026-01-10Z';
             UPDATE user_category_members SET added_at = '2026-01-05Z'",
        )
        .await;
        let expected = Some(("editor".into(), since(10)));
        assert_eq!(access(&app, &ben, soup).await, expected);
        exec_sql(
            &state,
            "UPDATE user_category_members SET added_at = '2026-01-20Z'",
        )
        .await;
        let expected = Some(("editor".into(), since(20)));
        assert_eq!(access(&app, &ben, soup).await, expected);

        // Shared with his group too: joining the group counts there.
        group_share(&state, c, wg, "viewer").await;
        exec_sql(
            &state,
            "UPDATE user_category_groups SET added_at = '2026-01-12Z';
             UPDATE group_members SET added_at = '2026-01-15Z'",
        )
        .await;
        let expected = Some(("editor".into(), since(15)));
        assert_eq!(access(&app, &ben, soup).await, expected);

        // Weaker, but older direct and group shares only move the date.
        let path = format!("/recipes/{soup}");
        let body = json!({ "userIds": [ben_id] });
        ok(
            &app,
            &anna,
            "PUT",
            &format!("{path}/viewers"),
            Some(body.clone()),
        )
        .await;
        exec_sql(&state, "UPDATE recipe_viewers SET added_at = '2026-01-03Z'").await;
        let expected = Some(("editor".into(), since(3)));
        assert_eq!(access(&app, &ben, soup).await, expected);

        // A stronger direct share beats a viewer role in the category.
        member(&state, c, ben_id, Some("viewer")).await;
        assert_eq!(role(&app, &ben, soup).await.as_deref(), Some("viewer"));
        ok(&app, &anna, "PUT", &format!("{path}/editors"), Some(body)).await;
        assert_eq!(role(&app, &ben, soup).await.as_deref(), Some("editor"));
        assert_eq!(role(&app, &anna, soup).await.as_deref(), Some("owner"));
    }

    /// Two requests that swap the same recipes in two shared categories, and
    /// a share racing with an added recipe.
    #[tokio::test]
    async fn concurrent_changes_neither_deadlock_nor_miss_a_version() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let first = recipe(&app, &anna, "Eins").await;
        let second = recipe(&app, &anna, "Zwei").await;
        let one = category(&app, &anna, &[first]).await;
        let two = category(&app, &anna, &[second]).await;
        for c in [one, two] {
            member(&state, c, ben_id, Some("viewer")).await;
        }
        for round in 0..10 {
            let (a, b) = if round % 2 == 0 {
                ([second], [first])
            } else {
                ([first], [second])
            };
            tokio::join!(
                set_recipes(&app, &anna, one, &a),
                set_recipes(&app, &anna, two, &b)
            );
        }
        assert_eq!(role(&app, &ben, first).await.as_deref(), Some("viewer"));

        // The share waits for the transaction that adds the recipe, then
        // bumps it.
        let c = category(&app, &anna, &[]).await;
        let mut adding = state.pool.get().await.unwrap();
        adding
            .batch_execute(&format!(
                "BEGIN; INSERT INTO user_category_recipes (category_id, recipe_id, added_by)
                 VALUES ({c}, {first}, {anna_id})"
            ))
            .await
            .unwrap();
        let before = version(&app, &anna, first).await.0;
        let sharing = tokio::spawn({
            let state = state.clone();
            async move { member(&state, c, ben_id, Some("editor")).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!sharing.is_finished());
        adding.batch_execute("COMMIT").await.unwrap();
        sharing.await.unwrap();
        assert_eq!(
            version(&app, &anna, first).await,
            (before + 1, json!("editor"))
        );
    }

    /// An admin hands the group to a member: the old owner keeps the date
    /// their access through the group's category share counts from.
    #[tokio::test]
    async fn new_group_owner_keeps_the_dates() {
        let mut state = test_state().await;
        state.admin_emails =
            foodly_backend::services::admin::parse_admin_emails("admin@example.com");
        let app = app(state.clone());
        // Admin addresses cannot be registered.
        let (admin, admin_id) = user(&app, "Boss").await;
        exec_sql(
            &state,
            &format!("UPDATE users SET email = 'admin@example.com' WHERE id = {admin_id}"),
        )
        .await;
        let (anna, _) = user(&app, "Anna").await;
        let (ben, _) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let c = category(&app, &anna, &[soup]).await;
        let wg = group(&app, &ben, &[carl_id]).await;
        group_share(&state, c, wg, "editor").await;
        exec_sql(
            &state,
            "UPDATE user_category_recipes SET added_at = '2026-01-01Z';
             UPDATE user_category_groups SET added_at = '2026-01-02Z';
             UPDATE group_members SET added_at = '2026-01-05Z'",
        )
        .await;
        let since = |day: u32| Some(("editor".into(), format!("2026-01-{day:02}T00:00:00+00:00")));
        assert_eq!(access(&app, &ben, soup).await, since(2));
        assert_eq!(access(&app, &carl, soup).await, since(5));
        let body = json!({ "userId": carl_id });
        let path = format!("/admin/groups/{wg}/owner");
        ok(&app, &admin, "PUT", &path, Some(body)).await;
        assert_eq!(access(&app, &ben, soup).await, since(2));
    }

    /// What an editor adds is visible to the owner and everyone else in the
    /// category, for as long as the editor is part of it.
    #[tokio::test]
    async fn recipes_added_by_an_editor() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let (cook, cook_id) = user(&app, "Cook").await;
        let cake = recipe(&app, &ben, "Kuchen").await;
        let seen = recipe(&app, &cook, "Nur ansehen").await;
        let body = json!({ "userIds": [ben_id] });
        let path = format!("/recipes/{seen}/viewers");
        ok(&app, &cook, "PUT", &path, Some(body)).await;
        let c = category(&app, &anna, &[]).await;
        member(&state, c, ben_id, Some("editor")).await;
        member(&state, c, carl_id, Some("editor")).await;
        added(&state, c, cake, ben_id).await;
        added(&state, c, seen, ben_id).await;

        for (who, token) in [("owner", &anna), ("participant", &carl)] {
            let cake_role = role(&app, token, cake).await;
            assert_eq!(cake_role.as_deref(), Some("editor"), "{who}");
            let seen_role = role(&app, token, seen).await;
            assert_eq!(seen_role.as_deref(), Some("viewer"), "{who}");
        }
        assert_eq!(version(&app, &ben, seen).await.1, "viewer");
        assert_eq!(role(&app, &cook, cake).await, None);

        // As a viewer his recipes stay.
        member(&state, c, ben_id, Some("viewer")).await;
        assert_eq!(role(&app, &anna, cake).await.as_deref(), Some("editor"));
        assert_eq!(role(&app, &carl, cake).await.as_deref(), Some("editor"));

        // Gone from the category: gone for all who have no other access.
        let body = json!({ "userIds": [carl_id] });
        let path = format!("/recipes/{cake}/viewers");
        ok(&app, &ben, "PUT", &path, Some(body)).await;
        let (before, _) = version(&app, &ben, cake).await;
        member(&state, c, ben_id, None).await;
        assert_eq!(role(&app, &anna, cake).await, None);
        assert_eq!(role(&app, &anna, seen).await, None);
        assert_eq!(role(&app, &carl, cake).await.as_deref(), Some("viewer"));
        assert_eq!(role(&app, &ben, cake).await.as_deref(), Some("owner"));
        let (after, share) = version(&app, &ben, cake).await;
        assert!(after > before);
        assert_eq!(share, Value::Null);

        // The same when he takes part only through a group and leaves it. The
        // group's owner takes part as well.
        let wg = group(&app, &cook, &[ben_id]).await;
        group_share(&state, c, wg, "editor").await;
        assert_eq!(role(&app, &anna, cake).await.as_deref(), Some("editor"));
        assert_eq!(role(&app, &cook, cake).await.as_deref(), Some("editor"));
        let (before, share) = version(&app, &ben, cake).await;
        assert_eq!(share, "editor");
        let path = format!("/groups/{wg}/members/me");
        ok(&app, &ben, "DELETE", &path, None).await;
        assert_eq!(role(&app, &anna, cake).await, None);
        assert_eq!(role(&app, &cook, cake).await, None);
        let (after, share) = version(&app, &ben, cake).await;
        assert!(after > before, "leaving the group changes categoryShare");
        assert_eq!(share, Value::Null);

        // What the group's owner adds counts too.
        let stew = recipe(&app, &cook, "Eintopf").await;
        added(&state, c, stew, cook_id).await;
        assert_eq!(role(&app, &anna, stew).await.as_deref(), Some("editor"));
    }

    /// Access through a category is not passed on through a second one, and
    /// two people cannot keep each other's access alive.
    #[tokio::test]
    async fn no_chains_and_no_circles() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let soup = recipe(&app, &cook, "Suppe").await;
        let viewers = format!("/recipes/{soup}/viewers");
        let body = json!({ "userIds": [anna_id] });
        ok(&app, &cook, "PUT", &viewers, Some(body)).await;

        let annas = category(&app, &anna, &[soup]).await;
        member(&state, annas, ben_id, Some("editor")).await;
        assert_eq!(role(&app, &ben, soup).await.as_deref(), Some("viewer"));
        // Ben may sort it into his own category, which he shares.
        let bens = category(&app, &ben, &[soup]).await;
        member(&state, bens, anna_id, Some("editor")).await;
        member(&state, bens, carl_id, Some("editor")).await;
        assert_eq!(role(&app, &carl, soup).await, None);
        // It is in his list and his filter, for nobody else.
        let filter = json!({ "categories": [bens] });
        assert_eq!(found(&app, &ben, filter.clone()).await, [soup]);
        assert!(found(&app, &anna, filter).await.is_empty());

        let body = json!({ "userIds": [] });
        ok(&app, &cook, "PUT", &viewers, Some(body)).await;
        for token in [&anna, &ben, &carl] {
            assert_eq!(role(&app, token, soup).await, None);
        }
        assert_eq!(version(&app, &cook, soup).await.1, Value::Null);
    }

    #[tokio::test]
    async fn access_ends_with_every_part_of_the_path() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let soup = recipe(&app, &cook, "Suppe").await;
        let editors = format!("/recipes/{soup}/editors");
        let base = |ids: &[i64]| Some(json!({ "userIds": ids }));
        ok(&app, &cook, "PUT", &editors, base(&[anna_id])).await;
        let c = category(&app, &anna, &[soup]).await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let editor = Some("editor");

        member(&state, c, ben_id, editor).await;
        assert_eq!(role(&app, &ben, soup).await.as_deref(), editor);
        // Editors through a category edit, but do not delete.
        let path = format!("/recipes/{soup}");
        let body = json!({ "name": "Suppe neu", "sections": [] });
        ok(&app, &ben, "PUT", &path, Some(body)).await;
        let (status, _) = call(&app, &ben, "DELETE", &path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Taken out of the category.
        set_recipes(&app, &anna, c, &[]).await;
        assert_eq!(role(&app, &ben, soup).await, None);
        set_recipes(&app, &anna, c, &[soup]).await;
        assert_eq!(role(&app, &ben, soup).await.as_deref(), editor);
        // Share ended.
        member(&state, c, ben_id, None).await;
        assert_eq!(role(&app, &ben, soup).await, None);
        // Left the group.
        group_share(&state, c, wg, "editor").await;
        assert_eq!(role(&app, &ben, soup).await.as_deref(), editor);
        set_members(&app, &anna, wg, &[]).await;
        assert_eq!(role(&app, &ben, soup).await, None);
        set_members(&app, &anna, wg, &[ben_id]).await;
        // Base role lowered, then taken away.
        let viewers = format!("/recipes/{soup}/viewers");
        ok(&app, &cook, "PUT", &viewers, base(&[anna_id])).await;
        assert_eq!(role(&app, &ben, soup).await.as_deref(), Some("viewer"));
        ok(&app, &cook, "PUT", &viewers, base(&[])).await;
        assert_eq!(role(&app, &ben, soup).await, None);
        ok(&app, &cook, "PUT", &editors, base(&[anna_id])).await;
        assert_eq!(role(&app, &ben, soup).await.as_deref(), editor);
        // Category deleted.
        ok(&app, &anna, "DELETE", &format!("/categories/{c}"), None).await;
        assert_eq!(role(&app, &ben, soup).await, None);
        assert_eq!(role(&app, &anna, soup).await.as_deref(), editor);
    }

    /// Meal plans and shopping lists follow the same view; entries survive
    /// the end of the access without name and image.
    #[tokio::test]
    async fn plans_and_shopping_list() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (_carl, carl_id) = user(&app, "Carl").await;
        let image = upload_image_id(&app, &anna, &test_png(b"870 main")).await;
        let body = json!({ "name": "Suppe", "sections": [], "mainImage": image });
        let soup = ok(&app, &anna, "POST", "/recipes", Some(body)).await["id"]
            .as_i64()
            .unwrap();
        let c = category(&app, &anna, &[soup]).await;
        let wg = group(&app, &ben, &[carl_id]).await;
        let entry = |group: Value| {
            Some(
                json!({ "date": "2026-12-28", "meal": "dinner", "recipeId": soup,
                         "servings": 2, "groupId": group }),
            )
        };
        let entries = "/meal-plan/entries";

        let (status, _) = call(&app, &ben, "POST", entries, entry(Value::Null)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        // Shared with Ben alone: his plan, not the group's.
        member(&state, c, ben_id, Some("viewer")).await;
        ok(&app, &ben, "POST", entries, entry(Value::Null)).await;
        let (status, _) = call(&app, &ben, "POST", entries, entry(json!(wg))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        group_share(&state, c, wg, "viewer").await;
        ok(&app, &ben, "POST", entries, entry(json!(wg))).await;

        let body = json!({ "name": "Einkauf" });
        let list = ok(&app, &ben, "POST", "/shopping-lists", Some(body)).await["id"].clone();
        let list = format!("/shopping-lists/{list}");
        let body = json!({ "items": [{ "name": "Salz", "recipeId": soup }] });
        ok(&app, &ben, "POST", &format!("{list}/items"), Some(body)).await;

        let plan = "/meal-plan?from=2026-12-28&to=2026-12-28";
        for shared in [true, false] {
            if !shared {
                exec_sql(
                    &state,
                    "DELETE FROM user_category_members; DELETE FROM user_category_groups",
                )
                .await;
            }
            let planned = ok(&app, &ben, "GET", plan, None).await;
            let planned = planned["data"].as_array().unwrap();
            assert_eq!(planned.len(), 2);
            for e in planned {
                let recipe = &e["recipe"];
                assert_eq!(recipe["id"], soup);
                assert_eq!(recipe["name"].is_string(), shared, "{e}");
                assert_eq!(recipe["mainImage"].is_object(), shared, "{e}");
            }
            let items = ok(&app, &ben, "GET", &list, None).await;
            let source = &items["items"][0]["sources"][0];
            assert_eq!(source["recipeId"], soup);
            assert_eq!(source["recipeName"].is_string(), shared, "{source}");
        }
    }

    #[tokio::test]
    async fn filters_count_category_shares() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let alone = recipe(&app, &anna, "Allein").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let c = category(&app, &anna, &[soup]).await;
        let own = category(&app, &anna, &[alone, soup]).await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let state_filter = |s: &str| json!({ "shareStates": [s] });

        assert_eq!(
            found(&app, &anna, state_filter("private")).await,
            [alone, soup]
        );
        group_share(&state, c, wg, "viewer").await;
        assert_eq!(found(&app, &anna, state_filter("private")).await, [alone]);
        assert_eq!(found(&app, &anna, state_filter("shared")).await, [soup]);
        let collaborative = found(&app, &anna, state_filter("collaborative")).await;
        assert!(collaborative.is_empty());
        group_share(&state, c, wg, "editor").await;
        let collaborative = found(&app, &ben, state_filter("collaborative")).await;
        assert_eq!(collaborative, [soup]);
        assert_eq!(found(&app, &ben, json!({ "group": wg })).await, [soup]);
        assert_eq!(
            found(&app, &ben, json!({ "accessRights": ["editor"] })).await,
            [soup]
        );

        // Own and shared categories work, an unknown or foreign id finds
        // nothing, even if the caller sees the recipe in it.
        assert_eq!(
            found(&app, &ben, json!({ "categories": [c] })).await,
            [soup]
        );
        let both = json!({ "categories": [c, own] });
        assert_eq!(found(&app, &anna, both.clone()).await, [soup]);
        assert!(found(&app, &ben, both).await.is_empty());
        for id in [own, 999_999] {
            assert!(
                found(&app, &ben, json!({ "categories": [id] }))
                    .await
                    .is_empty()
            );
        }
        assert!(
            found(&app, &carl, json!({ "categories": [c] }))
                .await
                .is_empty()
        );
    }

    /// `syncVersion` moves with `categoryShare`; private categories and pure
    /// reordering count nothing.
    #[tokio::test]
    async fn sync_version_follows_category_shares() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (_ben, ben_id) = user(&app, "Ben").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let cake = recipe(&app, &anna, "Kuchen").await;
        let updated = get_recipe_json(&app, &anna, soup).await["updatedAt"].clone();

        let v = version(&app, &anna, soup).await;
        let c = category(&app, &anna, &[soup]).await;
        set_recipes(&app, &anna, c, &[]).await;
        set_recipes(&app, &anna, c, &[soup, cake]).await;
        assert_eq!(version(&app, &anna, soup).await, v, "private category");

        // Every step that changes the share moves the version, once each.
        let steps = [
            (
                format!("INSERT INTO user_category_members VALUES ({c}, {ben_id}, 'viewer')"),
                json!("viewer"),
            ),
            (
                "UPDATE user_category_members SET role = 'editor'".into(),
                json!("editor"),
            ),
            (
                format!("DELETE FROM user_category_recipes WHERE recipe_id = {soup}"),
                Value::Null,
            ),
            (
                format!(
                    "INSERT INTO user_category_recipes (category_id, recipe_id, added_by)
                     VALUES ({c}, {soup}, {anna_id})"
                ),
                json!("editor"),
            ),
            ("DELETE FROM user_category_members".into(), Value::Null),
        ];
        for (expected, (sql, share)) in (v.0 + 1..).zip(steps) {
            exec_sql(&state, &sql).await;
            assert_eq!(version(&app, &anna, soup).await, (expected, share), "{sql}");
        }

        member(&state, c, ben_id, Some("viewer")).await;
        set_recipes(&app, &anna, c, &[cake, soup]).await;
        let v = version(&app, &anna, soup).await;
        set_recipes(&app, &anna, c, &[soup, cake]).await;
        assert_eq!(version(&app, &anna, soup).await, v, "reordered");

        // Groups share too, and deleting the group or the category ends it.
        member(&state, c, ben_id, None).await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let before = version(&app, &anna, soup).await.0;
        group_share(&state, c, wg, "viewer").await;
        let v = version(&app, &anna, soup).await;
        assert_eq!(v, (before + 1, json!("viewer")));
        ok(&app, &anna, "DELETE", &format!("/groups/{wg}"), None).await;
        let after = version(&app, &anna, soup).await;
        assert!(after.0 > v.0 && after.1.is_null(), "{after:?}");
        member(&state, c, ben_id, Some("viewer")).await;
        let v = version(&app, &anna, soup).await;
        ok(&app, &anna, "DELETE", &format!("/categories/{c}"), None).await;
        let after = version(&app, &anna, soup).await;
        assert!(after.0 > v.0 && after.1.is_null(), "{after:?}");

        // So does deleting the account of the only other participant, who
        // had added the recipe.
        let c = category(&app, &anna, &[]).await;
        member(&state, c, ben_id, Some("editor")).await;
        let body = json!({ "userIds": [ben_id] });
        let path = format!("/recipes/{cake}/viewers");
        ok(&app, &anna, "PUT", &path, Some(body)).await;
        added(&state, c, cake, ben_id).await;
        let v = version(&app, &anna, cake).await;
        assert_eq!(v.1, "viewer");
        exec_sql(&state, &format!("DELETE FROM users WHERE id = {ben_id}")).await;
        let after = version(&app, &anna, cake).await;
        assert!(after.0 > v.0 && after.1.is_null(), "{after:?}");

        let now = get_recipe_json(&app, &anna, soup).await["updatedAt"].clone();
        assert_eq!(now, updated, "shares are no content");
    }

    /// Setting the list writes only the differences, and running the
    /// migrations again changes nothing and never drops the category path.
    #[tokio::test]
    async fn rows_and_access_survive_edits_and_migrations() {
        #[derive(diesel::QueryableByName)]
        struct Text {
            #[diesel(sql_type = diesel::sql_types::Text)]
            v: String,
        }
        async fn rows(state: &AppState) -> String {
            use diesel_async::RunQueryDsl;
            let mut conn = state.pool.get().await.unwrap();
            diesel::sql_query(
                "SELECT concat_ws(E'\n',
                     (SELECT string_agg(r::text, ',' ORDER BY category_id, position) FROM user_category_recipes r),
                     (SELECT string_agg(id || ':' || sync_version, ',' ORDER BY id) FROM recipes)) AS v",
            )
            .get_result::<Text>(&mut conn)
            .await
            .unwrap()
            .v
        }

        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let cake = recipe(&app, &anna, "Kuchen").await;
        let c = category(&app, &anna, &[soup]).await;
        member(&state, c, ben_id, Some("editor")).await;
        exec_sql(
            &state,
            "UPDATE user_category_recipes SET added_at = '2026-01-01Z';
             UPDATE user_category_members SET added_at = '2026-01-01Z'",
        )
        .await;
        let expected = Some(("editor".into(), "2026-01-01T00:00:00+00:00".into()));
        set_recipes(&app, &anna, c, &[cake, soup]).await;
        assert_eq!(access(&app, &ben, soup).await, expected);

        let before = rows(&state).await;
        for _ in 0..2 {
            foodly_backend::db::run_migrations(&state.pool)
                .await
                .unwrap();
        }
        assert_eq!(rows(&state).await, before);
        // A backend rolled back to before 036 does not send `added_by`.
        exec_sql(
            &state,
            &format!(
                "DELETE FROM user_category_recipes WHERE recipe_id = {soup};
                 INSERT INTO user_category_recipes (category_id, recipe_id, position)
                 VALUES ({c}, {soup}, 1);
                 UPDATE user_category_recipes SET added_at = '2026-01-01Z'"
            ),
        )
        .await;
        assert_eq!(access(&app, &ben, soup).await, expected);
        let before = rows(&state).await;
        // 019 alone, as between two migrations of a start.
        exec_sql(
            &state,
            include_str!("../src/db/migrations/019_recipe_groups.sql"),
        )
        .await;
        assert_eq!(access(&app, &ben, soup).await, expected);

        // Rows from before the migration belong to the category's owner.
        exec_sql(
            &state,
            "ALTER TABLE user_category_recipes ALTER COLUMN added_by DROP NOT NULL;
             UPDATE user_category_recipes SET added_by = NULL",
        )
        .await;
        assert_eq!(role(&app, &ben, soup).await, None);
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        assert_eq!(access(&app, &ben, soup).await, expected);
        assert_eq!(rows(&state).await, before);
    }

    // ─── Endpoints (Foodly-FE #871) ─────────────────────────────────────

    /// Shares over the API; answers the members.
    async fn share(
        app: &axum::Router,
        owner: &str,
        category: i64,
        who: (&str, i64),
        role: &str,
    ) -> Value {
        let path = format!("/categories/{category}/{}/{}", who.0, who.1);
        ok(app, owner, "PUT", &path, Some(json!({ "role": role }))).await
    }

    /// The caller's categories including shared ones, by id.
    async fn categories(app: &axum::Router, token: &str) -> Vec<Value> {
        let list = ok(app, token, "GET", "/categories?include=shared", None).await;
        list["data"].as_array().unwrap().clone()
    }

    async fn seen_category(app: &axum::Router, token: &str, category: i64) -> Option<Value> {
        categories(app, token)
            .await
            .into_iter()
            .find(|c| c["id"] == category)
    }

    #[tokio::test]
    async fn list_shows_shared_categories_only_on_request() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let c = category(&app, &anna, &[soup]).await;
        let own_only = ok(&app, &ben, "GET", "/categories", None).await;
        let category_before = seen_category(&app, &anna, c).await.unwrap();
        assert_eq!(category_before["shared"], false);
        assert_eq!(category_before["myRole"], "owner");
        assert_eq!(category_before["hasPublicLink"], false);
        assert_eq!(category_before["myRecipes"], json!([soup]));
        assert_eq!(category_before["privateRecipes"], json!([]));

        share(&app, &anna, c, ("members", ben_id), "editor").await;
        let wg = group(&app, &anna, &[carl_id]).await;
        share(&app, &anna, c, ("groups", wg), "viewer").await;

        // Without the parameter: exactly what it was, for participants.
        assert_eq!(ok(&app, &ben, "GET", "/categories", None).await, own_only);
        let (status, _) = call(&app, &ben, "GET", "/categories?include=all", None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        for (token, role) in [(&ben, "editor"), (&carl, "viewer")] {
            let shared = seen_category(&app, token, c).await.unwrap();
            assert_eq!(shared["myRole"], role);
            assert_eq!(shared["user"], anna_id);
            assert_eq!(shared["shared"], true);
            assert_eq!(shared["recipes"], json!([soup]));
            assert_eq!(shared["myRecipes"], json!([]));
            // Not sorted yet: at the end.
            assert_eq!(categories(&app, token).await.last().unwrap()["id"], c);
        }
        let paged = "/categories?include=shared&limit=1";
        let first = ok(&app, &ben, "GET", paged, None).await;
        assert_eq!(first["cursor"], "2");
        let second = ok(&app, &ben, "GET", &format!("{paged}&page=2"), None).await;
        assert_eq!(second["data"][0]["id"], c);
        assert_eq!(second["cursor"], Value::Null);

        // Added later: everyone sees it at once.
        let cake = recipe(&app, &anna, "Kuchen").await;
        set_recipes(&app, &anna, c, &[cake, soup]).await;
        for token in [&ben, &carl] {
            let shared = seen_category(&app, token, c).await.unwrap();
            assert_eq!(shared["recipes"], json!([cake, soup]));
            assert!(role(&app, token, cake).await.is_some());
        }
    }

    /// `myRecipes`, `privateRecipes`, and rows that stopped counting.
    #[tokio::test]
    async fn lists_of_a_category_depend_on_who_asks() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let cake = recipe(&app, &ben, "Kuchen").await;
        let theirs = category(&app, &anna, &[soup]).await;
        share(&app, &anna, theirs, ("members", ben_id), "viewer").await;

        // Ben sees the soup only through Anna's category, so in his own one
        // it stays private.
        let c = category(&app, &ben, &[soup, cake]).await;
        share(&app, &ben, c, ("members", carl_id), "editor").await;
        let tea = recipe(&app, &carl, "Tee").await;
        added(&state, c, tea, carl_id).await;

        let owner_view = seen_category(&app, &ben, c).await.unwrap();
        assert_eq!(owner_view["recipes"], json!([soup, cake, tea]));
        assert_eq!(owner_view["myRecipes"], json!([soup, cake]));
        assert_eq!(owner_view["privateRecipes"], json!([soup]));
        let carls_view = seen_category(&app, &carl, c).await.unwrap();
        assert_eq!(carls_view["recipes"], json!([cake, tea]));
        assert_eq!(carls_view["myRecipes"], json!([tea]));
        assert_eq!(carls_view["privateRecipes"], json!([]));
        assert_eq!(role(&app, &carl, soup).await, None);

        // Carl leaves: his recipe is gone for the owner too, and is back when
        // he takes part again.
        let leave = format!("/categories/{c}/members/me");
        ok(&app, &carl, "DELETE", &leave, None).await;
        assert!(seen_category(&app, &carl, c).await.is_none());
        let owner_view = seen_category(&app, &ben, c).await.unwrap();
        assert_eq!(owner_view["recipes"], json!([soup, cake]));
        share(&app, &ben, c, ("members", carl_id), "viewer").await;
        let owner_view = seen_category(&app, &ben, c).await.unwrap();
        assert_eq!(owner_view["recipes"], json!([soup, cake, tea]));
    }

    #[tokio::test]
    async fn only_the_owner_changes_shares_and_deletes() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let (dora, dora_id) = user(&app, "Dora").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let c = category(&app, &anna, &[soup]).await;
        let wg = group(&app, &anna, &[ben_id, carl_id]).await;
        share(&app, &anna, c, ("members", ben_id), "editor").await;
        share(&app, &anna, c, ("groups", wg), "viewer").await;
        let before = seen_category(&app, &anna, c).await;

        let meta = json!({ "name": "Neu", "color": "#000" });
        let role_body = json!({ "role": "editor" });
        let requests = [
            ("PUT", format!("/categories/{c}"), Some(meta)),
            ("DELETE", format!("/categories/{c}"), None),
            (
                "PUT",
                format!("/categories/{c}/owner"),
                Some(json!({ "userId": ben_id })),
            ),
            (
                "PUT",
                format!("/categories/{c}/members/{dora_id}"),
                Some(role_body.clone()),
            ),
            ("DELETE", format!("/categories/{c}/members/{ben_id}"), None),
            (
                "PUT",
                format!("/categories/{c}/groups/{wg}"),
                Some(role_body),
            ),
            ("DELETE", format!("/categories/{c}/groups/{wg}"), None),
        ];
        for (method, path, body) in &requests {
            for (token, expected) in [
                (&ben, StatusCode::FORBIDDEN),
                (&carl, StatusCode::FORBIDDEN),
                (&dora, StatusCode::NOT_FOUND),
            ] {
                let (status, _) = call(&app, token, method, path, body.clone()).await;
                assert_eq!(status, expected, "{method} {path}");
            }
        }
        for path in ["members", "members/me"] {
            let method = if path == "members" { "GET" } else { "DELETE" };
            let path = format!("/categories/{c}/{path}");
            let (status, _) = call(&app, &dora, method, &path, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        }
        assert_eq!(seen_category(&app, &anna, c).await, before);

        // Everyone in the category sees who else is.
        let members = format!("/categories/{c}/members");
        let expected = ok(&app, &anna, "GET", &members, None).await;
        assert_eq!(expected["members"][0]["userId"], ben_id);
        assert_eq!(expected["members"][0]["role"], "editor");
        assert_eq!(expected["groups"][0]["groupId"], wg);
        assert_eq!(expected["groups"][0]["name"], "WG");
        for token in [&ben, &carl] {
            assert_eq!(ok(&app, token, "GET", &members, None).await, expected);
        }

        // Deleting ends the share, the recipes stay.
        assert!(role(&app, &ben, soup).await.is_some());
        ok(&app, &anna, "DELETE", &format!("/categories/{c}"), None).await;
        assert!(seen_category(&app, &ben, c).await.is_none());
        assert_eq!(role(&app, &ben, soup).await, None);
        assert_eq!(role(&app, &anna, soup).await.as_deref(), Some("owner"));
    }

    #[tokio::test]
    async fn transfer_keeps_recipes_access_and_positions() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let (dora, dora_id) = user(&app, "Dora").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let c = category(&app, &anna, &[soup]).await;
        let last = category(&app, &anna, &[]).await;
        let cake = recipe(&app, &ben, "Kuchen").await;
        let wg = group(&app, &anna, &[dora_id]).await;
        share(&app, &anna, c, ("members", ben_id), "editor").await;
        share(&app, &anna, c, ("members", carl_id), "viewer").await;
        share(&app, &anna, c, ("groups", wg), "editor").await;
        added(&state, c, cake, ben_id).await;
        // Added before anyone joined, as after a long time of use.
        exec_sql(
            &state,
            "UPDATE user_category_recipes SET added_at = '2026-01-01Z';
             UPDATE user_category_members SET added_at = '2026-01-02Z';
             UPDATE user_category_groups SET added_at = '2026-01-02Z'",
        )
        .await;
        // Ben sorted it first, Anna has it between two others.
        let bens_first = categories(&app, &ben).await[0]["id"].clone();
        let body = json!({ "categoryIds": [c, bens_first] });
        ok(&app, &ben, "PUT", "/categories/order", Some(body)).await;
        let order = |list: Vec<Value>| -> Vec<Value> {
            list.into_iter().map(|c| c["id"].clone()).collect()
        };
        let orders = (
            order(categories(&app, &anna).await),
            order(categories(&app, &ben).await),
        );
        assert_eq!(orders.0.last().unwrap(), &json!(last));

        let path = format!("/categories/{c}/owner");
        for target in [anna_id, carl_id, dora_id, 999_999] {
            let body = json!({ "userId": target });
            let (status, body) = call(&app, &anna, "PUT", &path, Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{target} {body}");
        }
        let mut before = Vec::new();
        for token in [&anna, &ben, &carl, &dora] {
            for r in [soup, cake] {
                before.push(role(&app, token, r).await);
            }
        }
        let since = access(&app, &anna, cake).await;

        let body = json!({ "userId": ben_id });
        let answer = ok(&app, &anna, "PUT", &path, Some(body)).await;
        assert_eq!(answer["user"], ben_id);
        assert_eq!(answer["myRole"], "editor");
        assert_eq!(answer["recipes"], json!([soup, cake]));
        assert_eq!(answer["myRecipes"], json!([soup]));

        let mut after = Vec::new();
        for token in [&anna, &ben, &carl, &dora] {
            for r in [soup, cake] {
                after.push(role(&app, token, r).await);
            }
        }
        assert_eq!(after, before);
        assert!(after.iter().all(Option::is_some));
        assert_eq!(access(&app, &anna, cake).await, since);
        assert_eq!(order(categories(&app, &anna).await), orders.0);
        assert_eq!(order(categories(&app, &ben).await), orders.1);
        // Ben is the owner now, also for older apps.
        let own = ok(&app, &ben, "GET", "/categories", None).await;
        assert_eq!(own["data"][0]["id"], c);
        let own = seen_category(&app, &ben, c).await.unwrap();
        assert_eq!(own["myRole"], "owner");
        assert_eq!(own["recipes"], json!([soup, cake]));
        let members = ok(&app, &ben, "GET", &format!("/categories/{c}/members"), None).await;
        assert_eq!(members["owner"], ben_id);
        assert_eq!(members["members"].as_array().unwrap().len(), 2);
        let (status, _) = call(
            &app,
            &anna,
            "PUT",
            &path,
            Some(json!({ "userId": carl_id })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn sharing_checks_people_groups_and_limits() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let c = category(&app, &anna, &[]).await;
        let hidden = group(&app, &ben, &[]).await;
        let joined = group(&app, &ben, &[anna_id]).await;
        let editor = json!({ "role": "editor" });
        for (path, body) in [
            (format!("members/{anna_id}"), editor.clone()),
            ("members/999999".into(), editor.clone()),
            (format!("members/{ben_id}"), json!({ "role": "owner" })),
            (format!("groups/{hidden}"), editor.clone()),
            ("groups/999999".into(), editor.clone()),
        ] {
            let path = format!("/categories/{c}/{path}");
            let (status, answer) = call(&app, &anna, "PUT", &path, Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path} {answer}");
        }
        share(&app, &anna, c, ("groups", joined), "editor").await;

        // Anna leaves the group: it stays and can be removed, not changed.
        set_members(&app, &ben, joined, &[]).await;
        share(&app, &anna, c, ("groups", joined), "editor").await;
        let path = format!("/categories/{c}/groups/{joined}");
        let (status, _) = call(&app, &anna, "PUT", &path, Some(json!({ "role": "viewer" }))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        for _ in 0..2 {
            let (status, _) = call(&app, &anna, "DELETE", &path, None).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }

        exec_sql(
            &state,
            &format!(
                "INSERT INTO users (name, email, password_hash)
                 SELECT 'U' || g, 'u' || g || '@example.com', 'x' FROM generate_series(1, 100) g;
                 INSERT INTO user_category_members (category_id, user_id, role)
                 SELECT {c}, id, 'viewer' FROM users WHERE email LIKE 'u%@example.com';
                 INSERT INTO groups (name, owner_id)
                 SELECT 'Voll', {anna_id} FROM generate_series(1, 101);
                 INSERT INTO user_category_groups (category_id, group_id, role)
                 SELECT {c}, id, 'viewer' FROM groups WHERE name = 'Voll' ORDER BY id LIMIT 100"
            ),
        )
        .await;
        let groups = ok(&app, &anna, "GET", "/groups", None).await;
        let max = groups["data"].as_array().unwrap().iter();
        let max = max.map(|g| g["id"].as_i64().unwrap()).max().unwrap();
        for path in [format!("members/{ben_id}"), format!("groups/{max}")] {
            let path = format!("/categories/{c}/{path}");
            let (status, answer) = call(&app, &anna, "PUT", &path, Some(editor.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(message.contains("at most 100"), "{message}");
        }
        // A full list still allows changing a role.
        let members = ok(
            &app,
            &anna,
            "GET",
            &format!("/categories/{c}/members"),
            None,
        )
        .await;
        let one = members["members"][0]["userId"].as_i64().unwrap();
        share(&app, &anna, c, ("members", one), "editor").await;
    }

    #[tokio::test]
    async fn changing_a_role_keeps_the_date_and_parallel_changes_all_count() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (_, ben_id) = user(&app, "Ben").await;
        let (_, carl_id) = user(&app, "Carl").await;
        let (_, dora_id) = user(&app, "Dora").await;
        let c = category(&app, &anna, &[]).await;
        let wg = group(&app, &anna, &[]).await;
        let first = share(&app, &anna, c, ("members", ben_id), "viewer").await;
        let first = share(&app, &anna, c, ("groups", wg), "viewer").await["groups"][0]
            .as_object()
            .map(|g| (first["members"][0]["addedAt"].clone(), g["addedAt"].clone()))
            .unwrap();
        share(&app, &anna, c, ("members", ben_id), "editor").await;
        let now = share(&app, &anna, c, ("groups", wg), "editor").await;
        assert_eq!(now["members"][0]["role"], "editor");
        assert_eq!(now["groups"][0]["role"], "editor");
        assert_eq!(now["members"][0]["addedAt"], first.0);
        assert_eq!(now["groups"][0]["addedAt"], first.1);

        let bens = format!("/categories/{c}/members/{ben_id}");
        tokio::join!(
            share(&app, &anna, c, ("members", carl_id), "editor"),
            share(&app, &anna, c, ("members", dora_id), "viewer"),
            ok(&app, &anna, "DELETE", &bens, None),
        );
        let members = ok(
            &app,
            &anna,
            "GET",
            &format!("/categories/{c}/members"),
            None,
        )
        .await;
        let members: Vec<_> = members["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["userId"].as_i64().unwrap(),
                    m["role"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let expected = vec![(carl_id, "editor".into()), (dora_id, "viewer".into())];
        assert_eq!(members, expected);
    }

    #[tokio::test]
    async fn leaving_a_category_and_its_recipes() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let c = category(&app, &anna, &[soup]).await;
        let wg = group(&app, &anna, &[ben_id]).await;
        share(&app, &anna, c, ("members", ben_id), "editor").await;
        share(&app, &anna, c, ("groups", wg), "viewer").await;
        let leave = format!("/categories/{c}/members/me");
        let (status, _) = call(&app, &anna, "DELETE", &leave, None).await;
        assert_eq!(status, StatusCode::CONFLICT);

        // The recipe itself cannot be left, only the category.
        let leave_recipe = format!("/recipes/{soup}/members/me");
        let (status, body) = call(&app, &ben, "DELETE", &leave_recipe, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "ACCESS_VIA_CATEGORY");

        // His own share goes, the group still has him in.
        let (status, _) = call(&app, &ben, "DELETE", &leave, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(role(&app, &ben, soup).await.as_deref(), Some("viewer"));
        let (status, body) = call(&app, &ben, "DELETE", &leave, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "ACCESS_VIA_GROUP");

        // Through a group of the recipe: the answer is the one from before.
        let path = format!("/recipes/{soup}/groups");
        let body = json!({ "editors": [], "viewers": [wg] });
        ok(&app, &anna, "PUT", &path, Some(body)).await;
        let (status, body) = call(&app, &ben, "DELETE", &leave_recipe, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_ne!(body["error"]["code"], "ACCESS_VIA_CATEGORY");
    }

    #[tokio::test]
    async fn sorting_shared_categories_is_personal() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let c = category(&app, &anna, &[]).await;
        share(&app, &anna, c, ("members", ben_id), "viewer").await;
        let own = category(&app, &ben, &[]).await;
        let annas = categories(&app, &anna).await;
        let favorites = categories(&app, &ben).await[0]["id"].as_i64().unwrap();
        let foreign = category(&app, &carl, &[]).await;
        let carls = categories(&app, &carl).await;

        let sort = async |ids: &[i64]| {
            let body = json!({ "categoryIds": ids });
            let answer = ok(&app, &ben, "PUT", "/categories/order", Some(body)).await;
            let sorted = |list: &Value| -> Vec<i64> {
                let list = list.as_array().unwrap().iter();
                list.map(|c| c["id"].as_i64().unwrap()).collect()
            };
            let listed = sorted(&json!(categories(&app, &ben).await));
            (sorted(&answer["data"]), listed)
        };
        let all = vec![own, c, favorites];
        assert_eq!(sort(&all).await, (all.clone(), all.clone()));
        // Someone else's category is ignored.
        let (answered, listed) = sort(&[foreign, c, favorites, own]).await;
        assert_eq!(answered, [c, favorites, own]);
        assert_eq!(listed, [c, favorites, own]);
        // An older app only knows its own.
        let (answered, _) = sort(&[own, favorites]).await;
        assert_eq!(answered, [own, favorites]);
        let list = ok(&app, &ben, "GET", "/categories", None).await;
        assert_eq!(list["data"][0]["id"], own);
        assert_eq!(list["data"][1]["id"], favorites);

        assert_eq!(categories(&app, &anna).await, annas);
        assert_eq!(categories(&app, &carl).await, carls);
    }

    /// The owner of a recipe sees which categories pass it on, and through
    /// whom, but not what they are called.
    #[tokio::test]
    async fn recipe_access_names_people_not_categories() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let (dora, _) = user(&app, "Dora").await;
        let soup = recipe(&app, &cook, "Suppe").await;
        let body = json!({ "userIds": [ben_id] });
        let editors = format!("/recipes/{soup}/editors");
        ok(&app, &cook, "PUT", &editors, Some(body)).await;
        let path = format!("/recipes/{soup}/access");
        let none = json!({ "categories": [] });
        assert_eq!(ok(&app, &cook, "GET", &path, None).await, none);

        let c = category(&app, &anna, &[]).await;
        share(&app, &anna, c, ("members", ben_id), "editor").await;
        share(&app, &anna, c, ("members", carl_id), "viewer").await;
        // Carl is in both ways and counts once.
        let wg = group(&app, &anna, &[carl_id]).await;
        share(&app, &anna, c, ("groups", wg), "viewer").await;
        added(&state, c, soup, ben_id).await;
        // A category that is not shared passes nothing on.
        category(&app, &ben, &[soup]).await;

        let expected = json!({ "categories": [
            { "ownerId": anna_id, "addedBy": ben_id, "role": "editor", "personCount": 3 }
        ] });
        for token in [&cook, &ben, &anna] {
            assert_eq!(ok(&app, token, "GET", &path, None).await, expected);
        }
        for token in [&carl, &dora] {
            let (status, _) = call(&app, token, "GET", &path, None).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        // Taking Ben's access ends it.
        let body = json!({ "userIds": [] });
        ok(&app, &cook, "PUT", &editors, Some(body)).await;
        assert_eq!(ok(&app, &cook, "GET", &path, None).await, none);
        assert_eq!(role(&app, &anna, soup).await, None);
    }

    /// Categories the new owner never sorted come last, in a fixed order; a
    /// transfer does not move one of them.
    #[tokio::test]
    async fn transfer_of_an_unsorted_category_keeps_its_place() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let mut shared = Vec::new();
        for _ in 0..3 {
            let c = category(&app, &anna, &[]).await;
            share(&app, &anna, c, ("members", ben_id), "editor").await;
            shared.push(c);
        }
        let ids = |list: Vec<Value>| -> Vec<Value> {
            list.into_iter().map(|c| c["id"].clone()).collect()
        };
        let before = ids(categories(&app, &ben).await);
        let path = format!("/categories/{}/owner", shared[1]);
        let body = json!({ "userId": ben_id });
        ok(&app, &anna, "PUT", &path, Some(body)).await;
        assert_eq!(ids(categories(&app, &ben).await), before);
    }

    /// Runs `sql` in a transaction that `request` finds open, i.e. it has to
    /// wait for it wherever they meet; then `rest`, and commits.
    async fn overtaken_by<T: Send + 'static>(
        state: &AppState,
        sql: &str,
        rest: &str,
        request: impl std::future::Future<Output = T> + Send + 'static,
    ) -> T {
        use diesel_async::SimpleAsyncConnection;
        let mut conn = state.pool.get().await.unwrap();
        conn.batch_execute(&format!("BEGIN; {sql}")).await.unwrap();
        let request = tokio::spawn(request);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!request.is_finished(), "did not wait");
        conn.batch_execute(&format!("{rest}; COMMIT"))
            .await
            .unwrap();
        request.await.unwrap()
    }

    #[tokio::test]
    async fn sorting_during_a_transfer_leaves_the_new_owner_alone() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let c = category(&app, &anna, &[]).await;
        let other = category(&app, &anna, &[]).await;
        let transfer = format!(
            "UPDATE user_categories SET user_id = {ben_id}, sort_order = 7 WHERE id = {c};
             INSERT INTO user_category_members (category_id, user_id, role)
             VALUES ({c}, {anna_id}, 'editor')"
        );
        let request = {
            let (app, anna) = (app.clone(), anna.clone());
            async move {
                let body = json!({ "categoryIds": [other, c] });
                ok(&app, &anna, "PUT", "/categories/order", Some(body)).await
            }
        };
        let answer = overtaken_by(&state, &transfer, "SELECT 1", request).await;
        assert_eq!(answer["data"], json!([{ "id": other, "order": 0 }]));
        let bens = seen_category(&app, &ben, c).await.unwrap();
        assert_eq!(bens["order"], 7);
    }

    /// Two additions at once cannot both take the last place.
    #[tokio::test]
    async fn the_limit_holds_for_parallel_additions() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (_, ben_id) = user(&app, "Ben").await;
        let (_, carl_id) = user(&app, "Carl").await;
        let c = category(&app, &anna, &[]).await;
        exec_sql(
            &state,
            &format!(
                "INSERT INTO users (name, email, password_hash)
                 SELECT 'U' || g, 'u' || g || '@example.com', 'x' FROM generate_series(1, 99) g;
                 INSERT INTO user_category_members (category_id, user_id, role)
                 SELECT {c}, id, 'viewer' FROM users WHERE email LIKE 'u%@example.com'"
            ),
        )
        .await;
        // The first one is inserted but not committed when the second counts.
        let first = format!(
            "SELECT id FROM user_categories WHERE id = {c} FOR NO KEY UPDATE;
             INSERT INTO user_category_members (category_id, user_id, role)
             VALUES ({c}, {ben_id}, 'viewer')"
        );
        let request = {
            let app = app.clone();
            async move {
                let path = format!("/categories/{c}/members/{carl_id}");
                let body = json!({ "role": "viewer" });
                call(&app, &anna, "PUT", &path, Some(body)).await.0
            }
        };
        let status = overtaken_by(&state, &first, "SELECT 1", request).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// Sharing locks the category and then its recipes. Deleting a recipe or a
    /// group cascades into the category, but must not hold the recipe while it
    /// waits for the category.
    #[tokio::test]
    async fn deleting_does_not_deadlock_with_sharing() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (_, ben_id) = user(&app, "Ben").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let cake = recipe(&app, &anna, "Kuchen").await;
        let c = category(&app, &anna, &[soup, cake]).await;
        let wg = group(&app, &anna, &[]).await;
        share(&app, &anna, c, ("groups", wg), "viewer").await;
        let body = json!({ "editors": [], "viewers": [wg] });
        let path = format!("/recipes/{soup}/groups");
        ok(&app, &anna, "PUT", &path, Some(body)).await;

        let lock = format!("SELECT id FROM user_categories WHERE id = {c} FOR NO KEY UPDATE");
        for (path, role) in [
            (format!("/recipes/{cake}"), "viewer"),
            (format!("/groups/{wg}"), "editor"),
        ] {
            let share = format!(
                "INSERT INTO user_category_members (category_id, user_id, role)
                 VALUES ({c}, {ben_id}, '{role}')
                 ON CONFLICT (category_id, user_id) DO UPDATE SET role = EXCLUDED.role"
            );
            let request = {
                let (app, anna) = (app.clone(), anna.clone());
                async move { call(&app, &anna, "DELETE", &path, None).await.0 }
            };
            let status = overtaken_by(&state, &lock, &share, request).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{role}");
        }
        assert_eq!(rows_in(&app, &anna, c).await, json!([soup]));
    }

    async fn rows_in(app: &axum::Router, token: &str, category: i64) -> Value {
        seen_category(app, token, category).await.unwrap()["recipes"].clone()
    }

    // ─── Single recipes (Foodly-FE #884) ────────────────────────────────

    async fn put_recipe(app: &axum::Router, token: &str, c: i64, r: i64) -> (StatusCode, Value) {
        call(
            app,
            token,
            "PUT",
            &format!("/categories/{c}/recipes/{r}"),
            None,
        )
        .await
    }

    async fn delete_recipe(app: &axum::Router, token: &str, c: i64, r: i64) -> StatusCode {
        let path = format!("/categories/{c}/recipes/{r}");
        call(app, token, "DELETE", &path, None).await.0
    }

    /// `(recipe, added_by)` in order, also rows that do not count.
    async fn rows(state: &AppState, category: i64) -> Vec<(i64, i64)> {
        use diesel::prelude::*;
        use diesel_async::RunQueryDsl;
        use foodly_backend::schema::user_category_recipes::dsl;
        let mut conn = state.pool.get().await.unwrap();
        dsl::user_category_recipes
            .filter(dsl::category_id.eq(category))
            .order(dsl::position.asc())
            .select((dsl::recipe_id, dsl::added_by))
            .load(&mut conn)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn owner_and_editors_add_single_recipes() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let (dora, _) = user(&app, "Dora").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let cake = recipe(&app, &ben, "Kuchen").await;
        let tea = recipe(&app, &carl, "Tee").await;
        let c = category(&app, &anna, &[soup]).await;
        member(&state, c, ben_id, Some("editor")).await;
        member(&state, c, carl_id, Some("viewer")).await;

        let (status, body) = put_recipe(&app, &ben, c, cake).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["recipes"], json!([soup, cake]));
        assert_eq!(body["myRecipes"], json!([cake]));
        assert_eq!(role(&app, &anna, cake).await.as_deref(), Some("editor"));
        let expected = [(carl, StatusCode::FORBIDDEN), (dora, StatusCode::NOT_FOUND)];
        for (token, status) in &expected {
            assert_eq!(put_recipe(&app, token, c, tea).await.0, *status);
            assert_eq!(delete_recipe(&app, token, c, cake).await, *status);
        }

        // Already there: nothing changes, not even who added it.
        let before = (rows(&state, c).await, version(&app, &ben, cake).await);
        for token in [&anna, &ben] {
            for r in [soup, cake] {
                let (status, body) = put_recipe(&app, token, c, r).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
        }
        let after = (rows(&state, c).await, version(&app, &ben, cake).await);
        assert_eq!(after, before);
        assert_eq!(after.0, [(soup, anna_id), (cake, ben_id)]);
    }

    /// Into someone else's category only with a base role, into the own one
    /// everything visible.
    #[tokio::test]
    async fn editors_add_only_what_they_may_pass_on() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let via_category = recipe(&app, &cook, "Nur Kategorie").await;
        let viewed = recipe(&app, &cook, "Direkt").await;
        let grouped = recipe(&app, &cook, "Gruppe").await;
        let hidden = recipe(&app, &cook, "Fremd").await;
        let cooks = category(&app, &cook, &[via_category]).await;
        member(&state, cooks, ben_id, Some("editor")).await;
        let body = json!({ "userIds": [ben_id] });
        let path = format!("/recipes/{viewed}/viewers");
        ok(&app, &cook, "PUT", &path, Some(body)).await;
        let wg = group(&app, &cook, &[ben_id]).await;
        let path = format!("/recipes/{grouped}/groups");
        let body = json!({ "editors": [], "viewers": [wg] });
        ok(&app, &cook, "PUT", &path, Some(body)).await;

        let c = category(&app, &anna, &[]).await;
        member(&state, c, ben_id, Some("editor")).await;
        for r in [viewed, grouped] {
            assert_eq!(put_recipe(&app, &ben, c, r).await.0, StatusCode::OK);
        }
        for r in [via_category, hidden, 999_999] {
            let (status, body) = put_recipe(&app, &ben, c, r).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["error"]["code"], "RECIPE_NOT_SHAREABLE");
        }
        let own = category(&app, &ben, &[]).await;
        let (status, body) = put_recipe(&app, &ben, own, via_category).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["privateRecipes"], json!([via_category]));
        for r in [hidden, 999_999] {
            let (status, body) = put_recipe(&app, &ben, own, r).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_ne!(body["error"]["code"], "RECIPE_NOT_SHAREABLE");
        }
    }

    #[tokio::test]
    async fn a_row_that_stopped_counting_is_taken_over() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let soup = recipe(&app, &cook, "Suppe").await;
        let pie = recipe(&app, &cook, "Pastete").await;
        let editors = format!("/recipes/{soup}/editors");
        let body = json!({ "userIds": [anna_id, ben_id, carl_id] });
        ok(&app, &cook, "PUT", &editors, Some(body)).await;
        let last = recipe(&app, &anna, "Nachtisch").await;
        let c = category(&app, &anna, &[]).await;
        for id in [ben_id, carl_id] {
            member(&state, c, id, Some("editor")).await;
        }
        assert_eq!(put_recipe(&app, &ben, c, soup).await.0, StatusCode::OK);
        assert_eq!(put_recipe(&app, &anna, c, last).await.0, StatusCode::OK);

        // Ben lost his access to the recipe: Carl adds it again, at the end.
        let body = json!({ "userIds": [anna_id, carl_id] });
        ok(&app, &cook, "PUT", &editors, Some(body)).await;
        let category = seen_category(&app, &carl, c).await.unwrap();
        assert_eq!(category["recipes"], json!([last]));
        exec_sql(
            &state,
            "UPDATE user_category_recipes SET added_at = '2026-01-01Z';
             UPDATE user_category_members SET added_at = '2026-01-01Z'",
        )
        .await;
        let before = version(&app, &cook, soup).await.0;
        let (_, body) = put_recipe(&app, &carl, c, soup).await;
        assert_eq!(body["recipes"], json!([last, soup]));
        assert!(version(&app, &cook, soup).await.0 > before);
        // Access through the category starts now, not when Ben added it.
        member(&state, c, ben_id, Some("viewer")).await;
        let (_, since) = access(&app, &ben, soup).await.unwrap();
        assert!(!since.starts_with("2026-01-01"), "{since}");
        assert_eq!(rows(&state, c).await, [(last, anna_id), (soup, carl_id)]);

        // Carl left: the owner's list with it makes it hers. What she cannot
        // read stays as it is and is no error.
        let body = json!({ "userIds": [carl_id] });
        let path = format!("/recipes/{pie}/viewers");
        ok(&app, &cook, "PUT", &path, Some(body)).await;
        assert_eq!(put_recipe(&app, &carl, c, pie).await.0, StatusCode::OK);
        member(&state, c, carl_id, None).await;
        set_recipes(&app, &anna, c, &[pie, soup, last]).await;
        let expected = [(pie, carl_id), (soup, anna_id), (last, anna_id)];
        assert_eq!(rows(&state, c).await, expected);
        let category = seen_category(&app, &anna, c).await.unwrap();
        assert_eq!(category["recipes"], json!([soup, last]));
        assert_eq!(role(&app, &anna, pie).await, None);
    }

    #[tokio::test]
    async fn editors_remove_only_their_own() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let cake = recipe(&app, &ben, "Kuchen").await;
        let bread = recipe(&app, &ben, "Brot").await;
        let tea = recipe(&app, &carl, "Tee").await;
        // Anna has it only through a category, so nobody else sees it in hers.
        let private = recipe(&app, &cook, "Privat").await;
        let cooks = category(&app, &cook, &[private]).await;
        member(&state, cooks, anna_id, Some("viewer")).await;
        let c = category(&app, &anna, &[soup, private]).await;
        for id in [ben_id, carl_id] {
            member(&state, c, id, Some("editor")).await;
        }
        for (token, r) in [(&ben, cake), (&ben, bread), (&carl, tea)] {
            assert_eq!(put_recipe(&app, token, c, r).await.0, StatusCode::OK);
        }

        for r in [soup, tea] {
            assert_eq!(delete_recipe(&app, &ben, c, r).await, StatusCode::FORBIDDEN);
        }
        // Not there, or not visible there, look the same.
        for r in [private, 999_999] {
            assert_eq!(
                delete_recipe(&app, &ben, c, r).await,
                StatusCode::NO_CONTENT
            );
        }
        assert_eq!(rows(&state, c).await.len(), 5);
        for _ in 0..2 {
            let status = delete_recipe(&app, &ben, c, cake).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        assert_eq!(role(&app, &anna, cake).await, None);

        // As a viewer not even his own.
        member(&state, c, ben_id, Some("viewer")).await;
        assert_eq!(
            delete_recipe(&app, &ben, c, bread).await,
            StatusCode::FORBIDDEN
        );
        for r in [bread, tea, private, soup, 999_999] {
            assert_eq!(
                delete_recipe(&app, &anna, c, r).await,
                StatusCode::NO_CONTENT
            );
        }
        assert_eq!(rows(&state, c).await, []);
        assert_eq!(role(&app, &ben, bread).await.as_deref(), Some("owner"));
    }

    /// An older app sends the list it knows.
    #[tokio::test]
    async fn the_whole_list_never_removes_what_others_added() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let mut own = Vec::new();
        for name in ["Eins", "Zwei", "Drei"] {
            own.push(recipe(&app, &anna, name).await);
        }
        let cake = recipe(&app, &ben, "Kuchen").await;
        let bread = recipe(&app, &ben, "Brot").await;
        let c = category(&app, &anna, &own[..2]).await;
        member(&state, c, ben_id, Some("editor")).await;
        for r in [cake, bread] {
            assert_eq!(put_recipe(&app, &ben, c, r).await.0, StatusCode::OK);
        }
        let path = format!("/categories/{c}/recipes");
        let list = json!({ "recipeIds": [own[1]] });
        let (status, _) = call(&app, &ben, "PUT", &path, Some(list)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // One of her own out, one in, the editor's two unknown to the app.
        let versions = (
            version(&app, &anna, own[1]).await.0,
            version(&app, &ben, cake).await.0,
        );
        set_recipes(&app, &anna, c, &[own[2], own[1]]).await;
        let expected = [
            (own[2], anna_id),
            (own[1], anna_id),
            (cake, ben_id),
            (bread, ben_id),
        ];
        assert_eq!(rows(&state, c).await, expected);
        // Sorting among her own and his, nothing else changes.
        set_recipes(&app, &anna, c, &[bread, own[1], cake, own[2]]).await;
        let expected = [
            (bread, ben_id),
            (own[1], anna_id),
            (cake, ben_id),
            (own[2], anna_id),
        ];
        assert_eq!(rows(&state, c).await, expected);
        let after = (
            version(&app, &anna, own[1]).await.0,
            version(&app, &ben, cake).await.0,
        );
        assert_eq!(after, versions);

        // A new one without access is refused as a whole.
        let hidden = recipe(&app, &ben, "Geheim").await;
        for list in [vec![own[1], hidden], vec![own[1], own[1]]] {
            let list = json!({ "recipeIds": list });
            let (status, _) = call(&app, &anna, "PUT", &path, Some(list)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        assert_eq!(rows(&state, c).await, expected);
    }

    /// A recipe the owner added and can no longer read stays sortable.
    #[tokio::test]
    async fn the_list_may_keep_recipes_without_access() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let soup = recipe(&app, &cook, "Suppe").await;
        let own = recipe(&app, &anna, "Eigenes").await;
        let viewers = format!("/recipes/{soup}/viewers");
        let body = json!({ "userIds": [anna_id] });
        ok(&app, &cook, "PUT", &viewers, Some(body)).await;
        let c = category(&app, &anna, &[soup, own]).await;
        let body = json!({ "userIds": [] });
        ok(&app, &cook, "PUT", &viewers, Some(body)).await;
        set_recipes(&app, &anna, c, &[own, soup]).await;
        assert_eq!(rows(&state, c).await, [(own, anna_id), (soup, anna_id)]);
    }

    /// What only the owner sees there does not keep an editor from adding it.
    #[tokio::test]
    async fn an_editor_makes_a_private_recipe_visible() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let private = recipe(&app, &cook, "Privat").await;
        let own = recipe(&app, &anna, "Eigenes").await;
        let cooks = category(&app, &cook, &[private]).await;
        member(&state, cooks, anna_id, Some("viewer")).await;
        let body = json!({ "userIds": [ben_id] });
        let path = format!("/recipes/{private}/viewers");
        ok(&app, &cook, "PUT", &path, Some(body)).await;
        let c = category(&app, &anna, &[private, own]).await;
        share(&app, &anna, c, ("members", ben_id), "editor").await;
        share(&app, &anna, c, ("members", carl_id), "viewer").await;
        let link = public_link(&app, &anna, c).await;
        for token in [&ben, &carl] {
            assert_eq!(rows_in(&app, token, c).await, json!([own]));
        }

        let (status, body) = put_recipe(&app, &ben, c, private).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["recipes"], json!([private, own]));
        assert_eq!(rows(&state, c).await, [(private, ben_id), (own, anna_id)]);
        let annas = seen_category(&app, &anna, c).await.unwrap();
        assert_eq!(annas["privateRecipes"], json!([]));
        assert_eq!(rows_in(&app, &carl, c).await, json!([private, own]));
        assert_eq!(role(&app, &carl, private).await.as_deref(), Some("viewer"));
        // Ben may only view it, so it stays out of public links.
        assert_eq!(shown(&app, &link).await, [own]);

        // Now it is his: it goes when he removes it, and when he leaves.
        for leaves in [false, true] {
            if leaves {
                // Anna's again, for her only, until Ben adds it once more.
                let (_, body) = put_recipe(&app, &anna, c, private).await;
                assert_eq!(body["privateRecipes"], json!([private]));
                assert_eq!(rows_in(&app, &carl, c).await, json!([own]));
                let (status, _) = put_recipe(&app, &ben, c, private).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(rows_in(&app, &carl, c).await, json!([own, private]));
                let path = format!("/categories/{c}/members/me");
                ok(&app, &ben, "DELETE", &path, None).await;
            } else {
                let status = delete_recipe(&app, &ben, c, private).await;
                assert_eq!(status, StatusCode::NO_CONTENT);
            }
            let annas = seen_category(&app, &anna, c).await.unwrap();
            assert_eq!(annas["recipes"], json!([own]));
            assert_eq!(annas["privateRecipes"], json!([]));
            assert_eq!(rows_in(&app, &carl, c).await, json!([own]));
            assert_eq!(role(&app, &carl, private).await, None);
            // The recipe itself stays, also Anna's other way to it.
            assert_eq!(role(&app, &cook, private).await.as_deref(), Some("owner"));
            assert_eq!(role(&app, &anna, private).await.as_deref(), Some("viewer"));
        }
    }

    /// The last place, taken by someone whose request has not finished yet.
    #[tokio::test]
    async fn the_recipe_limit_holds_for_parallel_additions() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let c = category(&app, &anna, &[]).await;
        let last = recipe(&app, &anna, "Letztes").await;
        let more = recipe(&app, &anna, "Zu viel").await;
        exec_sql(
            &state,
            &format!(
                "INSERT INTO recipes (name, owner_id) SELECT 'R', {anna_id} FROM generate_series(1, 499);
                 INSERT INTO user_category_recipes (category_id, recipe_id, position, added_by)
                 SELECT {c}, id, id, {anna_id} FROM recipes WHERE name = 'R'"
            ),
        )
        .await;
        let first = format!(
            "SELECT id FROM user_categories WHERE id = {c} FOR NO KEY UPDATE;
             INSERT INTO user_category_recipes (category_id, recipe_id, position, added_by)
             VALUES ({c}, {last}, 9999, {anna_id})"
        );
        let request = {
            let app = app.clone();
            async move { put_recipe(&app, &anna, c, more).await.0 }
        };
        let status = overtaken_by(&state, &first, "SELECT 1", request).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn parallel_adds_all_count_up_to_the_limit() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let first = recipe(&app, &anna, "Eins").await;
        let second = recipe(&app, &ben, "Zwei").await;
        let third = recipe(&app, &anna, "Drei").await;
        let c = category(&app, &anna, &[third]).await;
        member(&state, c, ben_id, Some("editor")).await;
        let (a, b, d) = tokio::join!(
            put_recipe(&app, &anna, c, first),
            put_recipe(&app, &ben, c, second),
            delete_recipe(&app, &anna, c, third),
        );
        assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK));
        assert_eq!(d, StatusCode::NO_CONTENT);
        let mut now = rows(&state, c).await;
        now.sort_unstable();
        assert_eq!(now, [(first, anna_id), (second, ben_id)]);

        exec_sql(
            &state,
            &format!(
                "INSERT INTO recipes (name, owner_id) SELECT 'R', {anna_id} FROM generate_series(1, 498);
                 INSERT INTO user_category_recipes (category_id, recipe_id, position, added_by)
                 SELECT {c}, id, 100 + id, {anna_id} FROM recipes WHERE name = 'R'"
            ),
        )
        .await;
        for (token, r) in [(&anna, third), (&ben, recipe(&app, &ben, "Vier").await)] {
            let (status, body) = put_recipe(&app, token, c, r).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        // With the editor's recipe the owner's 500 are one too many.
        let mine: Vec<i64> = rows(&state, c)
            .await
            .into_iter()
            .filter(|(_, by)| *by == anna_id)
            .map(|(r, _)| r)
            .collect();
        let path = format!("/categories/{c}/recipes");
        let full = [&mine[..], &[third]].concat();
        let full = json!({ "recipeIds": full });
        let (status, _) = call(&app, &anna, "PUT", &path, Some(full)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        // One out, one in still works.
        let swapped = [&mine[1..], &[third]].concat();
        set_recipes(&app, &anna, c, &swapped).await;
        assert_eq!(rows(&state, c).await.len(), 500);
    }

    // ─── Invite links and public links (Foodly-FE #872) ─────────────────

    async fn create(
        app: &axum::Router,
        token: &str,
        c: i64,
        kind: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        call(
            app,
            token,
            "POST",
            &format!("/categories/{c}/{kind}"),
            Some(body),
        )
        .await
    }

    async fn invite(app: &axum::Router, owner: &str, c: i64, body: Value) -> Value {
        let (status, link) = create(app, owner, c, "invites", body).await;
        assert_eq!(status, StatusCode::CREATED, "{link}");
        link
    }

    async fn public_link(app: &axum::Router, owner: &str, c: i64) -> Value {
        let (status, link) = create(app, owner, c, "public-links", json!({})).await;
        assert_eq!(status, StatusCode::CREATED, "{link}");
        link
    }

    async fn accept(app: &axum::Router, token: &str, link: &Value) -> (StatusCode, Value) {
        let path = format!("/invites/{}/accept", link["token"].as_str().unwrap());
        call(app, token, "POST", &path, None).await
    }

    /// Without authentication.
    async fn public(app: &axum::Router, link: &Value, rest: &str) -> (StatusCode, Value) {
        let token = link["token"].as_str().unwrap();
        let path = format!("/api/v1/public/categories/{token}{rest}");
        send_json(app, "GET", &path, None, None).await
    }

    async fn shown(app: &axum::Router, link: &Value) -> Vec<i64> {
        let (status, body) = public(app, link, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = body["recipes"].as_array().unwrap().iter();
        list.map(|r| r["id"].as_i64().unwrap()).collect()
    }

    #[tokio::test]
    async fn only_the_owner_manages_links() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let c = category(&app, &anna, &[]).await;
        let other = category(&app, &anna, &[]).await;
        share(&app, &anna, c, ("members", ben_id), "editor").await;

        for (kind, body) in [
            ("invites", json!({ "role": "viewer" })),
            ("public-links", json!({})),
        ] {
            let mut created = Vec::new();
            for _ in 0..20 {
                let (status, link) = create(&app, &anna, c, kind, body.clone()).await;
                assert_eq!(status, StatusCode::CREATED, "{link}");
                assert_eq!(link["createdBy"], anna_id);
                created.insert(0, link);
            }
            let (status, answer) = create(&app, &anna, c, kind, body.clone()).await;
            assert_eq!(status, StatusCode::CONFLICT);
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(message.starts_with("a category has"), "{message}");
            let (status, _) = create(&app, &anna, other, kind, body.clone()).await;
            assert_eq!(status, StatusCode::CREATED);

            let path = format!("/categories/{c}/{kind}");
            let list = ok(&app, &anna, "GET", &path, None).await;
            assert_eq!(list["data"], json!(created));
            let first = format!("{path}/{}", created[0]["id"]);
            for (token, expected) in [
                (&ben, StatusCode::FORBIDDEN),
                (&carl, StatusCode::NOT_FOUND),
            ] {
                let statuses = [
                    call(&app, token, "GET", &path, None).await.0,
                    create(&app, token, c, kind, body.clone()).await.0,
                    call(&app, token, "DELETE", &first, None).await.0,
                ];
                assert_eq!(statuses, [expected; 3], "{kind}");
            }
            // Only through its own category; twice is fine.
            let foreign = format!("/categories/{other}/{kind}/{}", created[0]["id"]);
            let (status, _) = call(&app, &anna, "DELETE", &foreign, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            for _ in 0..2 {
                ok(&app, &anna, "DELETE", &first, None).await;
            }
            let list = ok(&app, &anna, "GET", &path, None).await;
            assert_eq!(list["data"], json!(created[1..]));
        }
        let past = json!({ "role": "viewer", "expiresAt": "2020-01-01T00:00:00Z" });
        for (kind, body, expected) in [
            ("invites", past.clone(), StatusCode::BAD_REQUEST),
            ("public-links", past, StatusCode::BAD_REQUEST),
            (
                "invites",
                json!({ "role": "owner" }),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "invites",
                json!({ "role": "viewer", "maxUses": 0 }),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let (status, _) = create(&app, &anna, other, kind, body).await;
            assert_eq!(status, expected);
        }
    }

    #[tokio::test]
    async fn accepting_an_invite_to_a_category() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let (dora, _) = user(&app, "Dora").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let c = category(&app, &anna, &[soup]).await;
        let viewer = invite(&app, &anna, c, json!({ "role": "viewer", "maxUses": 1 })).await;
        let editor = invite(&app, &anna, c, json!({ "role": "editor" })).await;
        let answer = |role: &str, changed: bool| json!({ "kind": "category", "id": c, "role": role, "changed": changed });

        let own = accept(&app, &anna, &editor).await;
        assert_eq!(own, (StatusCode::OK, answer("owner", false)));
        let first = accept(&app, &ben, &viewer).await;
        assert_eq!(first, (StatusCode::OK, answer("viewer", true)));
        assert_eq!(role(&app, &ben, soup).await.as_deref(), Some("viewer"));
        // Again, also though it is used up.
        let again = accept(&app, &ben, &viewer).await;
        assert_eq!(again, (StatusCode::OK, answer("viewer", false)));
        let (status, body) = accept(&app, &dora, &viewer).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body["error"]["code"], "INVITE_USED_UP");

        // Up to editor, with the date from before; never down again.
        let members = format!("/categories/{c}/members");
        let before = ok(&app, &anna, "GET", &members, None).await;
        let up = accept(&app, &ben, &editor).await;
        assert_eq!(up, (StatusCode::OK, answer("editor", true)));
        let after = ok(&app, &anna, "GET", &members, None).await;
        assert_eq!(after["members"][0]["role"], "editor");
        assert_eq!(
            after["members"][0]["addedAt"],
            before["members"][0]["addedAt"]
        );
        let down = accept(&app, &ben, &viewer).await;
        assert_eq!(down, (StatusCode::OK, answer("editor", false)));

        // Through a group: the same or a higher role changes nothing.
        let wg = group(&app, &anna, &[carl_id]).await;
        share(&app, &anna, c, ("groups", wg), "editor").await;
        let via_group = accept(&app, &carl, &editor).await;
        assert_eq!(via_group, (StatusCode::OK, answer("editor", false)));
        share(&app, &anna, c, ("groups", wg), "viewer").await;
        let direct = accept(&app, &carl, &editor).await;
        assert_eq!(direct, (StatusCode::OK, answer("editor", true)));

        let list = ok(
            &app,
            &anna,
            "GET",
            &format!("/categories/{c}/invites"),
            None,
        )
        .await;
        let uses: Vec<_> = list["data"].as_array().unwrap().iter().collect();
        assert_eq!((&uses[0]["uses"], &uses[1]["uses"]), (&json!(2), &json!(1)));

        // Removed: the same link does not let him back in.
        share(&app, &anna, c, ("members", ben_id), "viewer").await;
        let path = format!("{members}/{ben_id}");
        ok(&app, &anna, "DELETE", &path, None).await;
        let (status, body) = accept(&app, &ben, &editor).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "INVITE_ALREADY_USED");

        // Expired and revoked, also for participants; roles stay.
        let path = format!("/categories/{c}/invites/{}", editor["id"]);
        ok(&app, &anna, "DELETE", &path, None).await;
        exec_sql(
            &state,
            &format!(
                "UPDATE share_invites SET expires_at = now() - interval '1 s' WHERE id = {}",
                viewer["id"]
            ),
        )
        .await;
        for link in [&editor, &viewer] {
            let (status, body) = accept(&app, &carl, link).await;
            assert_eq!(status, StatusCode::GONE);
            assert_eq!(body["error"]["code"], "LINK_GONE");
        }
        assert_eq!(role(&app, &carl, soup).await.as_deref(), Some("editor"));
        let unknown = json!({ "token": "nope" });
        assert_eq!(accept(&app, &carl, &unknown).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_full_category_refuses_an_invite_without_counting() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, _) = user(&app, "Ben").await;
        let c = category(&app, &anna, &[]).await;
        let link = invite(&app, &anna, c, json!({ "role": "viewer" })).await;
        exec_sql(
            &state,
            &format!(
                "INSERT INTO users (name, email, password_hash)
                 SELECT 'U' || g, 'u' || g || '@example.com', 'x' FROM generate_series(1, 100) g;
                 INSERT INTO user_category_members (category_id, user_id, role)
                 SELECT {c}, id, 'viewer' FROM users WHERE email LIKE 'u%@example.com'"
            ),
        )
        .await;
        let (status, body) = accept(&app, &ben, &link).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "CONFLICT");
        let list = ok(
            &app,
            &anna,
            "GET",
            &format!("/categories/{c}/invites"),
            None,
        )
        .await;
        assert_eq!(list["data"][0]["uses"], 0);
    }

    /// Anna's category with a recipe only she sees there, one of an editor who
    /// may only view it, and one of hers.
    #[tokio::test]
    async fn links_show_what_the_people_behind_them_may_pass_on() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (dora, _) = user(&app, "Dora").await;
        let private = recipe(&app, &cook, "Privat").await;
        let cooks = category(&app, &cook, &[private]).await;
        share(&app, &cook, cooks, ("members", anna_id), "viewer").await;
        let viewed = recipe(&app, &cook, "Nur ansehen").await;
        let edited = recipe(&app, &cook, "Bearbeiten").await;
        let ben_only = json!({ "userIds": [ben_id] });
        for (r, list) in [(viewed, "viewers"), (edited, "editors")] {
            let path = format!("/recipes/{r}/{list}");
            ok(&app, &cook, "PUT", &path, Some(ben_only.clone())).await;
        }
        let soup = recipe(&app, &anna, "Suppe").await;
        exec_sql(
            &state,
            &format!(
                "INSERT INTO tags (id) VALUES ('Zuerst'), ('Danach') ON CONFLICT DO NOTHING;
                 INSERT INTO recipe_tags (recipe_id, tag_id, position)
                 VALUES ({soup}, 'Zuerst', 0), ({soup}, 'Danach', 1);
                 INSERT INTO images (hash, name, owner_id) VALUES ('abc', 'Bild', {anna_id});
                 UPDATE recipes SET work_minutes = 10, overall_minutes = 30,
                        main_image_id = (SELECT id FROM images WHERE hash = 'abc')
                 WHERE id = {soup}"
            ),
        )
        .await;
        let c = category(&app, &anna, &[soup, private]).await;
        share(&app, &anna, c, ("members", ben_id), "editor").await;
        for r in [viewed, edited] {
            added(&state, c, r, ben_id).await;
        }

        // The preview counts what a new participant sees.
        let link = invite(&app, &anna, c, json!({ "role": "editor" })).await;
        let path = format!("/api/v1/public/invites/{}", link["token"].as_str().unwrap());
        let (_, preview) = send_json(&app, "GET", &path, None, None).await;
        let expected = json!({
            "kind": "category", "title": "Backen", "image": null, "recipeCount": 3,
            "color": "#fff", "colorLight": null, "colorDark": null,
            "role": "editor", "inviter": { "displayName": "Anna" }, "expiresAt": null
        });
        assert_eq!(preview, expected);
        // With its own colours for light and dark (Foodly-FE #949), as the category has them.
        let colors = json!({ "color": "#e11d48", "colorLight": "#fecaca", "colorDark": "#7f1d1d" });
        let mut body = colors.clone();
        body["name"] = json!("Backen");
        ok(&app, &anna, "PUT", &format!("/categories/{c}"), Some(body)).await;
        let (_, preview) = send_json(&app, "GET", &path, None, None).await;
        for key in ["color", "colorLight", "colorDark"] {
            assert_eq!(preview[key], colors[key], "{key}");
        }
        accept(&app, &dora, &link).await;
        let doras = seen_category(&app, &dora, c).await.unwrap();
        assert_eq!(doras["recipes"].as_array().unwrap().len(), 3);

        // Public: only what the person who added it may edit.
        let link = public_link(&app, &anna, c).await;
        let (status, body) = public(&app, &link, "").await;
        assert_eq!(status, StatusCode::OK);
        let detail = ok(&app, &anna, "GET", &format!("/recipes/{soup}"), None).await;
        let mut keys: Vec<_> = body.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        let expected = [
            "color",
            "colorDark",
            "colorLight",
            "name",
            "owner",
            "recipes",
        ];
        assert_eq!(keys, expected);
        assert_eq!(body["owner"], json!({ "displayName": "Anna" }));
        assert_eq!(detail["tags"], json!(["Zuerst", "Danach"]));
        assert_eq!(detail["mainImage"]["hash"], "abc");
        let expected = json!({
            "id": soup, "name": "Suppe", "tags": detail["tags"], "time": null,
            "workMinutes": 10, "overallMinutes": 30, "mainImage": detail["mainImage"]
        });
        assert_eq!(body["recipes"][0], expected);
        assert_eq!(shown(&app, &link).await, [soup, edited]);

        // A recipe opens like through its own link, the others are not there.
        let own_link = ok(
            &app,
            &anna,
            "POST",
            &format!("/recipes/{soup}/public-links"),
            Some(json!({})),
        )
        .await;
        let path = format!(
            "/api/v1/public/recipes/{}",
            own_link["token"].as_str().unwrap()
        );
        let direct = send_json(&app, "GET", &path, None, None).await;
        assert_eq!(
            public(&app, &link, &format!("/recipes/{soup}")).await,
            direct
        );
        for r in [private, viewed, 999_999] {
            let (status, _) = public(&app, &link, &format!("/recipes/{r}")).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            let body = json!({ "categoryToken": link["token"], "recipeId": r });
            let (status, _) =
                call(&app, &dora, "POST", "/recipes/from-public-link", Some(body)).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }

        // Ben may only view it from now on, then again edit it, then leaves.
        let path = format!("/recipes/{edited}/viewers");
        ok(&app, &cook, "PUT", &path, Some(ben_only.clone())).await;
        assert_eq!(shown(&app, &link).await, [soup]);
        let path = format!("/recipes/{edited}/editors");
        ok(&app, &cook, "PUT", &path, Some(ben_only)).await;
        assert_eq!(shown(&app, &link).await, [soup, edited]);
        let path = format!("/categories/{c}/members/me");
        ok(&app, &ben, "DELETE", &path, None).await;
        assert_eq!(shown(&app, &link).await, [soup]);
    }

    /// Editor of the recipe and part of the category only through groups.
    #[tokio::test]
    async fn public_link_counts_roles_through_groups() {
        let state = test_state().await;
        let app = app(state.clone());
        let (cook, _) = user(&app, "Cook").await;
        let (anna, _) = user(&app, "Anna").await;
        let (_, ben_id) = user(&app, "Ben").await;
        let r = recipe(&app, &cook, "Gruppe").await;
        let kitchen = group(&app, &cook, &[ben_id]).await;
        let family = group(&app, &anna, &[ben_id]).await;
        let groups = format!("/recipes/{r}/groups");
        let body = json!({ "editors": [kitchen], "viewers": [] });
        ok(&app, &cook, "PUT", &groups, Some(body)).await;
        let c = category(&app, &anna, &[]).await;
        share(&app, &anna, c, ("groups", family), "editor").await;
        added(&state, c, r, ben_id).await;
        let link = public_link(&app, &anna, c).await;
        assert_eq!(shown(&app, &link).await, [r]);

        let body = json!({ "editors": [], "viewers": [kitchen] });
        ok(&app, &cook, "PUT", &groups, Some(body)).await;
        assert_eq!(shown(&app, &link).await, [0; 0]);
        let body = json!({ "editors": [kitchen], "viewers": [] });
        ok(&app, &cook, "PUT", &groups, Some(body)).await;
        assert_eq!(shown(&app, &link).await, [r]);
        set_members(&app, &anna, family, &[]).await;
        assert_eq!(shown(&app, &link).await, [0; 0]);
    }

    #[tokio::test]
    async fn the_limit_holds_for_an_invite_accepted_meanwhile() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (_, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let c = category(&app, &anna, &[]).await;
        let link = invite(&app, &anna, c, json!({ "role": "viewer" })).await;
        exec_sql(
            &state,
            &format!(
                "INSERT INTO users (name, email, password_hash)
                 SELECT 'U' || g, 'u' || g || '@example.com', 'x' FROM generate_series(1, 99) g;
                 INSERT INTO user_category_members (category_id, user_id, role)
                 SELECT {c}, id, 'viewer' FROM users WHERE email LIKE 'u%@example.com'"
            ),
        )
        .await;
        let first = format!(
            "SELECT id FROM user_categories WHERE id = {c} FOR NO KEY UPDATE;
             INSERT INTO user_category_members (category_id, user_id, role)
             VALUES ({c}, {ben_id}, 'viewer')"
        );
        let request = {
            let app = app.clone();
            async move { accept(&app, &carl, &link).await.0 }
        };
        let status = overtaken_by(&state, &first, "SELECT 1", request).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn saving_a_recipe_from_a_public_category() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let c = category(&app, &anna, &[soup]).await;
        let link = public_link(&app, &anna, c).await;
        let save = async |body: Value| {
            call(&app, &ben, "POST", "/recipes/from-public-link", Some(body)).await
        };
        let body = json!({ "categoryToken": link["token"], "recipeId": soup });
        let (status, copy) = save(body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{copy}");
        assert_eq!(copy["owner"], ben_id);
        assert_eq!(copy["name"], "Suppe");
        assert_eq!(role(&app, &ben, soup).await, None);

        let recipe_token = json!("abc");
        for wrong in [
            json!({}),
            json!({ "categoryToken": link["token"] }),
            json!({ "recipeId": soup }),
            json!({ "recipeToken": recipe_token, "recipeId": soup }),
            json!({ "recipeToken": recipe_token, "categoryToken": link["token"], "recipeId": soup }),
        ] {
            let (status, answer) = save(wrong).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        }
        let path = format!("/categories/{c}/public-links/{}", link["id"]);
        ok(&app, &anna, "DELETE", &path, None).await;
        let (status, answer) = save(body).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(answer["error"]["code"], "LINK_GONE");
    }

    #[tokio::test]
    async fn everyone_in_the_category_learns_of_a_public_link() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let c = category(&app, &anna, &[]).await;
        let own = category(&app, &anna, &[]).await;
        share(&app, &anna, c, ("members", ben_id), "viewer").await;
        let has = async |category: i64| {
            let mut has = Vec::new();
            for token in [&anna, &ben] {
                if let Some(c) = seen_category(&app, token, category).await {
                    has.push(c["hasPublicLink"].as_bool().unwrap());
                }
            }
            has
        };
        assert_eq!(has(c).await, [false, false]);
        // An invite is not public.
        invite(&app, &anna, c, json!({ "role": "viewer" })).await;
        assert_eq!(has(c).await, [false, false]);
        let first = public_link(&app, &anna, c).await;
        let second = public_link(&app, &anna, c).await;
        assert_eq!(has(c).await, [true, true]);
        assert_eq!(has(own).await, [false]);

        let path = format!("/categories/{c}/public-links/{}", first["id"]);
        ok(&app, &anna, "DELETE", &path, None).await;
        assert_eq!(has(c).await, [true, true]);
        let expire = format!(
            "UPDATE category_public_links SET expires_at = now() WHERE id = {}",
            second["id"]
        );
        exec_sql(&state, &expire).await;
        assert_eq!(has(c).await, [false, false]);
        for link in [&first, &second] {
            for rest in ["", "/recipes/1"] {
                let (status, body) = public(&app, link, rest).await;
                assert_eq!(status, StatusCode::GONE);
                assert_eq!(body["error"]["code"], "LINK_GONE");
            }
        }
    }

    #[tokio::test]
    async fn links_stay_with_the_category() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let soup = recipe(&app, &anna, "Suppe").await;
        let c = category(&app, &anna, &[soup]).await;
        share(&app, &anna, c, ("members", ben_id), "editor").await;
        let invited = invite(&app, &anna, c, json!({ "role": "viewer" })).await;
        let link = public_link(&app, &anna, c).await;
        let path = format!("/categories/{c}/owner");
        let body = json!({ "userId": ben_id });
        ok(&app, &anna, "PUT", &path, Some(body)).await;

        let (_, body) = public(&app, &link, "").await;
        assert_eq!(body["owner"]["displayName"], "Ben");
        assert_eq!(shown(&app, &link).await, [soup]);
        assert_eq!(accept(&app, &carl, &invited).await.0, StatusCode::OK);
        for (kind, link) in [("invites", &invited), ("public-links", &link)] {
            let path = format!("/categories/{c}/{kind}");
            let (status, _) = call(&app, &anna, "GET", &path, None).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            let list = ok(&app, &ben, "GET", &path, None).await;
            assert_eq!(list["data"][0]["id"], link["id"]);
            ok(
                &app,
                &ben,
                "DELETE",
                &format!("{path}/{}", link["id"]),
                None,
            )
            .await;
        }
        assert_eq!(public(&app, &link, "").await.0, StatusCode::GONE);

        let link = public_link(&app, &ben, c).await;
        ok(&app, &ben, "DELETE", &format!("/categories/{c}"), None).await;
        assert_eq!(public(&app, &link, "").await.0, StatusCode::NOT_FOUND);
    }
}

mod delta_sync {
    use super::*;
    use serde_json::json;

    async fn user(app: &axum::Router, name: &str) -> (String, i64) {
        let email = format!("{}624@example.com", name.to_lowercase());
        let (token, _) = register_test_user(app, name, &email, "password123").await;
        let id = me_id(app, &token).await;
        (token, id)
    }

    async fn ok(
        app: &axum::Router,
        token: &str,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> Value {
        let (status, json) = send_json(app, method, uri, Some(token), body).await;
        assert!(status.is_success(), "{method} {uri}: {status} {json}");
        json
    }

    fn body(name: &str, tags: &[&str], images: &[i64], main: Option<i64>) -> Value {
        json!({
            "name": name, "tags": tags, "notes": [], "mainImage": main, "images": images,
            "sections": [{ "name": null, "steps": ["Rühren"],
                           "ingredients": [{ "text": "Butter", "amount": "10", "unit": "g" }] }]
        })
    }

    async fn new_recipe(app: &axum::Router, token: &str, name: &str) -> i64 {
        ok(
            app,
            token,
            "POST",
            "/api/v1/recipes",
            Some(body(name, &[], &[], None)),
        )
        .await["id"]
            .as_i64()
            .unwrap()
    }

    /// `(syncVersion, updatedAt)` as `token` sees them.
    async fn version(app: &axum::Router, token: &str, id: i64) -> (i64, Value) {
        let recipe = get_recipe_json(app, token, id).await;
        (
            recipe["syncVersion"].as_i64().unwrap(),
            recipe["updatedAt"].clone(),
        )
    }

    /// Asserts that the change since `before` raised `syncVersion` and moved
    /// `updatedAt` exactly when it was a content change; returns the new state.
    async fn bumped(
        app: &axum::Router,
        token: &str,
        id: i64,
        before: &(i64, Value),
        content: bool,
        what: &str,
    ) -> (i64, Value) {
        let after = version(app, token, id).await;
        assert!(
            after.0 > before.0,
            "{what}: syncVersion {} -> {}",
            before.0,
            after.0
        );
        assert_eq!(
            after.1 != before.1,
            content,
            "{what}: updatedAt {} -> {}",
            before.1,
            after.1
        );
        after
    }

    async fn upload(app: &axum::Router, token: &str, payload: &[u8]) -> i64 {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/images")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "image/png")
                    .body(Body::from(test_png(payload)))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&bytes).unwrap()["id"]
            .as_i64()
            .unwrap()
    }

    #[tokio::test]
    async fn content_tags_and_images_bump() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let id = new_recipe(&app, &owner, "Suppe").await;
        let uri = format!("/api/v1/recipes/{id}");

        // A GET changes nothing, and the preview carries the same version.
        let v = version(&app, &owner, id).await;
        assert_eq!(version(&app, &owner, id).await, v);
        let list = ok(&app, &owner, "GET", "/api/v1/recipes", None).await;
        assert_eq!(list["data"][0]["syncVersion"], v.0);

        let put = |b: Value| ok(&app, &owner, "PUT", &uri, Some(b));
        put(body("Suppe neu", &[], &[], None)).await;
        let v = bumped(&app, &owner, id, &v, true, "content").await;
        put(body("Suppe neu", &["Suppe624"], &[], None)).await;
        let v = bumped(&app, &owner, id, &v, true, "tags").await;

        // Images are attached through the recipe body, so they are content.
        let img = upload(&app, &owner, b"sync624").await;
        put(body("Suppe neu", &["Suppe624"], &[img], None)).await;
        let v = bumped(&app, &owner, id, &v, true, "image added").await;
        put(body("Suppe neu", &["Suppe624"], &[img], Some(img))).await;
        let v = bumped(&app, &owner, id, &v, true, "main image").await;
        put(body("Suppe neu", &["Suppe624"], &[], None)).await;
        bumped(&app, &owner, id, &v, true, "image removed").await;

        // Shown by reference, edited by no route yet: image name and the
        // catalog name of a linked ingredient. Writing the same name (the
        // catalog migrations re-run on every start) counts nothing.
        put(body("Suppe neu", &["Suppe624"], &[img], Some(img))).await;
        let v = version(&app, &owner, id).await;
        exec_sql(
            &state,
            &format!("UPDATE images SET name = 'Teller' WHERE id = {img}"),
        )
        .await;
        let v = bumped(&app, &owner, id, &v, false, "image name").await;
        exec_sql(
            &state,
            "UPDATE ingredients SET name = name WHERE name = 'Butter'",
        )
        .await;
        assert_eq!(version(&app, &owner, id).await, v);
        exec_sql(
            &state,
            "UPDATE ingredients SET name = 'Butter624' WHERE name = 'Butter'",
        )
        .await;
        let v = bumped(&app, &owner, id, &v, false, "ingredient renamed").await;

        // Deleting the main image's row (image cleanup) clears main_image_id.
        exec_sql(
            &state,
            &format!("DELETE FROM recipe_images WHERE image_id = {img}; DELETE FROM images WHERE id = {img}"),
        )
        .await;
        bumped(&app, &owner, id, &v, false, "image row deleted").await;
    }

    #[tokio::test]
    async fn ratings_shares_groups_and_owner_bump_without_updated_at() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (bob, bob_id) = user(&app, "Bob").await;
        let (_carol, carol_id) = user(&app, "Carol").await;
        let id = new_recipe(&app, &owner, "Kuchen").await;
        let r = |path: &str| format!("/api/v1/recipes/{id}{path}");

        let v = version(&app, &owner, id).await;
        ok(
            &app,
            &owner,
            "PUT",
            &r("/viewers"),
            Some(json!({ "userIds": [bob_id] })),
        )
        .await;
        let v = bumped(&app, &owner, id, &v, false, "viewer set").await;

        // Another user's rating shows in the owner's detail.
        ok(
            &app,
            &bob,
            "PUT",
            &r("/ratings/me"),
            Some(json!({ "rating": 4 })),
        )
        .await;
        let v = bumped(&app, &owner, id, &v, false, "rating set").await;
        ok(&app, &bob, "DELETE", &r("/ratings/me"), None).await;
        let v = bumped(&app, &owner, id, &v, false, "rating deleted").await;

        ok(&app, &bob, "DELETE", &r("/members/me"), None).await;
        let v = bumped(&app, &owner, id, &v, false, "share left").await;
        ok(
            &app,
            &owner,
            "PUT",
            &r("/editors"),
            Some(json!({ "userIds": [bob_id] })),
        )
        .await;
        let v = bumped(&app, &owner, id, &v, false, "editor set").await;

        let group = ok(
            &app,
            &owner,
            "POST",
            "/api/v1/groups",
            Some(json!({ "name": "Familie", "members": [carol_id] })),
        )
        .await["id"]
            .as_i64()
            .unwrap();
        ok(
            &app,
            &owner,
            "PUT",
            &r("/groups"),
            Some(json!({ "editors": [group], "viewers": [] })),
        )
        .await;
        let v = bumped(&app, &owner, id, &v, false, "group share set").await;
        ok(
            &app,
            &owner,
            "PUT",
            &r("/groups"),
            Some(json!({ "editors": [], "viewers": [] })),
        )
        .await;
        let v = bumped(&app, &owner, id, &v, false, "group share removed").await;

        // Bob is an editor, so the transfer may target him; he reads on.
        ok(
            &app,
            &owner,
            "PUT",
            &r("/owner"),
            Some(json!({ "userId": bob_id })),
        )
        .await;
        bumped(&app, &bob, id, &v, false, "owner transfer").await;
    }

    #[tokio::test]
    async fn copy_gets_its_own_version_and_leaves_the_original() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let id = new_recipe(&app, &owner, "Brot").await;
        let before = version(&app, &owner, id).await;

        let copy = ok(
            &app,
            &owner,
            "POST",
            &format!("/api/v1/recipes/{id}/copy"),
            None,
        )
        .await;
        let copy_id = copy["id"].as_i64().unwrap();
        assert_ne!(copy_id, id);
        assert!(copy["syncVersion"].as_i64().unwrap() >= 1);
        assert_eq!(version(&app, &owner, id).await, before);

        // Changing the copy leaves the original alone, and vice versa.
        let copy_before = version(&app, &owner, copy_id).await;
        ok(
            &app,
            &owner,
            "PUT",
            &format!("/api/v1/recipes/{copy_id}"),
            Some(body("Brot 2", &[], &[], None)),
        )
        .await;
        bumped(&app, &owner, copy_id, &copy_before, true, "copy edited").await;
        assert_eq!(version(&app, &owner, id).await, before);
    }

    #[tokio::test]
    async fn conflict_check_still_uses_updated_at() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (bob, bob_id) = user(&app, "Bob").await;
        let id = new_recipe(&app, &owner, "Salat").await;
        let uri = format!("/api/v1/recipes/{id}");
        ok(
            &app,
            &owner,
            "PUT",
            &format!("{uri}/viewers"),
            Some(json!({ "userIds": [bob_id] })),
        )
        .await;
        let base = get_recipe_json(&app, &owner, id).await["updatedAt"].clone();

        // A rating in between raises syncVersion but is no conflict.
        ok(
            &app,
            &bob,
            "PUT",
            &format!("{uri}/ratings/me"),
            Some(json!({ "rating": 5 })),
        )
        .await;
        let mut edit = body("Salat neu", &[], &[], None);
        edit["baseUpdatedAt"] = base.clone();
        let (status, json) = send_json(&app, "PUT", &uri, Some(&owner), Some(edit.clone())).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        // The same base again is stale now: content did change.
        let (status, _) = send_json(&app, "PUT", &uri, Some(&owner), Some(edit)).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    async fn sync_state(app: &axum::Router, token: &str) -> Vec<Value> {
        ok(app, token, "GET", "/api/v1/recipes/sync-state", None).await["data"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn entry(state: &[Value], id: i64) -> &Value {
        state.iter().find(|e| e["id"] == id).unwrap()
    }

    #[tokio::test]
    async fn sync_state_lists_exactly_the_accessible_recipes() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, _) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;

        let own = new_recipe(&app, &anna, "Eigenes").await;
        let direct = new_recipe(&app, &ben, "Direkt").await;
        let via_group = new_recipe(&app, &carl, "Gruppe").await;
        let _hidden = new_recipe(&app, &carl, "Fremd").await;
        ok(
            &app,
            &ben,
            "PUT",
            &format!("/api/v1/recipes/{direct}/viewers"),
            Some(json!({ "userIds": [anna_id] })),
        )
        .await;

        // Carl's group (without Anna yet) shares both recipes as editor.
        let group = ok(
            &app,
            &carl,
            "POST",
            "/api/v1/groups",
            Some(json!({ "name": "Kochen", "members": [] })),
        )
        .await["id"]
            .as_i64()
            .unwrap();
        ok(
            &app,
            &carl,
            "PUT",
            &format!("/api/v1/recipes/{via_group}/groups"),
            Some(json!({ "editors": [group], "viewers": [] })),
        )
        .await;

        let before = sync_state(&app, &anna).await;
        let ids: Vec<i64> = before.iter().map(|e| e["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![own, direct]);
        let detail = get_recipe_json(&app, &anna, direct).await;
        assert_eq!(
            before[1],
            json!({
                "id": direct,
                "syncVersion": detail["syncVersion"],
                "myRole": "viewer",
                "myAccessSince": detail["myAccessSince"],
            }),
            "exactly these four fields"
        );
        assert_eq!(before[0]["myRole"], "owner");

        // Anna joins the group: `via_group` appears with the group's role,
        // the other entries stay as they were.
        ok(
            &app,
            &carl,
            "PUT",
            &format!("/api/v1/groups/{group}"),
            Some(json!({ "members": [anna_id] })),
        )
        .await;
        let joined = sync_state(&app, &anna).await;
        let ids: Vec<i64> = joined.iter().map(|e| e["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![own, direct, via_group]);
        assert_eq!(entry(&joined, via_group)["myRole"], "editor");
        assert_eq!(
            entry(&joined, via_group)["syncVersion"],
            get_recipe_json(&app, &carl, via_group).await["syncVersion"]
        );
        assert_eq!(entry(&joined, direct), entry(&before, direct));

        // Revoked access and a deleted recipe disappear.
        ok(
            &app,
            &ben,
            "PUT",
            &format!("/api/v1/recipes/{direct}/viewers"),
            Some(json!({ "userIds": [] })),
        )
        .await;
        ok(
            &app,
            &anna,
            "DELETE",
            &format!("/api/v1/recipes/{own}"),
            None,
        )
        .await;
        let after = sync_state(&app, &anna).await;
        let ids: Vec<i64> = after.iter().map(|e| e["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![via_group]);
    }

    #[tokio::test]
    async fn group_join_changes_role_and_since_but_not_version() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, _) = user(&app, "Ben").await;
        let id = new_recipe(&app, &ben, "Geteilt").await;
        let r = |path: &str| format!("/api/v1/recipes/{id}{path}");

        // Anna joins Ben's group first, the group share comes later; then a
        // second group with an editor share already in place.
        let viewers = ok(
            &app,
            &ben,
            "POST",
            "/api/v1/groups",
            Some(json!({ "name": "Lesen", "members": [anna_id] })),
        )
        .await["id"]
            .as_i64()
            .unwrap();
        let editors = ok(
            &app,
            &ben,
            "POST",
            "/api/v1/groups",
            Some(json!({ "name": "Schreiben", "members": [] })),
        )
        .await["id"]
            .as_i64()
            .unwrap();
        ok(
            &app,
            &ben,
            "PUT",
            &r("/groups"),
            Some(json!({ "editors": [editors], "viewers": [viewers] })),
        )
        .await;
        let before = sync_state(&app, &anna).await;
        assert_eq!(before.len(), 1);
        assert_eq!(before[0]["myRole"], "viewer");

        ok(
            &app,
            &ben,
            "PUT",
            &format!("/api/v1/groups/{editors}"),
            Some(json!({ "members": [anna_id] })),
        )
        .await;
        let after = sync_state(&app, &anna).await;
        assert_eq!(after[0]["myRole"], "editor");
        assert_eq!(after[0]["syncVersion"], before[0]["syncVersion"]);
        assert_eq!(after[0]["myAccessSince"], before[0]["myAccessSince"]);

        // Leaving the viewer group moves `myAccessSince` to the later join.
        ok(
            &app,
            &anna,
            "DELETE",
            &format!("/api/v1/groups/{viewers}/members/me"),
            None,
        )
        .await;
        let left = sync_state(&app, &anna).await;
        assert_eq!(left[0]["syncVersion"], before[0]["syncVersion"]);
        assert_ne!(left[0]["myAccessSince"], before[0]["myAccessSince"]);
    }

    #[tokio::test]
    async fn migration_keeps_existing_recipes_and_reruns_without_bumps() {
        let state = test_state().await;
        let app = app(state.clone());
        let (owner, _) = user(&app, "Owner").await;
        let (bob, bob_id) = user(&app, "Bob").await;
        let id = new_recipe(&app, &owner, "Alt").await;
        ok(
            &app,
            &owner,
            "PUT",
            &format!("/api/v1/recipes/{id}/viewers"),
            Some(json!({ "userIds": [bob_id] })),
        )
        .await;

        // A database from before 025: no column, no triggers.
        exec_sql(
            &state,
            "ALTER TABLE recipes DROP COLUMN sync_version CASCADE;
             DROP FUNCTION recipes_bump_sync_version() CASCADE;
             DROP FUNCTION recipe_children_bump_sync_version() CASCADE;
             DROP FUNCTION section_children_bump_sync_version() CASCADE;
             DROP FUNCTION ingredients_bump_sync_version() CASCADE;
             DROP FUNCTION images_bump_sync_version() CASCADE;",
        )
        .await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        let v = version(&app, &owner, id).await;
        assert_eq!(v.0, 1, "existing recipes start at 1");

        // Every start re-runs all migrations (catalog upserts included).
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        assert_eq!(version(&app, &owner, id).await, v);

        ok(
            &app,
            &bob,
            "PUT",
            &format!("/api/v1/recipes/{id}/ratings/me"),
            Some(json!({ "rating": 3 })),
        )
        .await;
        bumped(&app, &owner, id, &v, false, "rating after migration").await;
    }

    async fn get(
        app: &axum::Router,
        token: &str,
        uri: &str,
        if_none_match: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, axum::body::Bytes) {
        let mut req = Request::builder()
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(tag) = if_none_match {
            req = req.header(header::IF_NONE_MATCH, tag);
        }
        let response = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, bytes)
    }

    /// Asserts 200 with an ETag and 304 with an empty body on revalidation;
    /// returns the tag.
    async fn etag_roundtrip(app: &axum::Router, token: &str, uri: &str) -> String {
        let (status, headers, _) = get(app, token, uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        let tag = headers[header::ETAG].to_str().unwrap().to_string();
        assert!(tag.starts_with('"') && tag.ends_with('"'), "{uri}: {tag}");
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache", "{uri}");

        let (status, headers, bytes) = get(app, token, uri, Some(&tag)).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{uri}");
        assert!(bytes.is_empty(), "{uri}: 304 without body");
        assert_eq!(headers[header::ETAG].to_str().unwrap(), tag, "{uri}");
        tag
    }

    #[tokio::test]
    async fn catalogs_answer_304_until_they_change() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, _) = user(&app, "Ben").await;

        let tags = etag_roundtrip(&app, &anna, "/api/v1/tags").await;
        let categories = etag_roundtrip(&app, &anna, "/api/v1/categories").await;
        let me = etag_roundtrip(&app, &anna, "/api/v1/users/me").await;
        let units = etag_roundtrip(&app, &anna, "/api/v1/users/me/units").await;
        etag_roundtrip(&app, &anna, "/api/v1/ingredients").await;

        // A stale tag gets the full response.
        let (status, _, bytes) = get(&app, &anna, "/api/v1/tags", Some("W/\"stale\"")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!bytes.is_empty());

        ok(&app, &anna, "POST", "/api/v1/recipes", Some(json!({
            "name": "Neu", "tags": ["Neu624"], "notes": [], "images": [],
            "sections": [{ "name": null, "steps": [],
                           "ingredients": [{ "text": "Mehl", "amount": "1", "unit": "Tasse624" }] }]
        }))).await;
        ok(
            &app,
            &anna,
            "POST",
            "/api/v1/categories",
            Some(json!({ "name": "Neu", "color": "#fff" })),
        )
        .await;
        ok(
            &app,
            &anna,
            "PATCH",
            "/api/v1/users/me",
            Some(json!({ "name": "Anna B." })),
        )
        .await;
        for (uri, old) in [
            ("/api/v1/tags", &tags),
            ("/api/v1/categories", &categories),
            ("/api/v1/users/me", &me),
            ("/api/v1/users/me/units", &units),
        ] {
            let (status, headers, _) = get(&app, &anna, uri, Some(old)).await;
            assert_eq!(status, StatusCode::OK, "{uri} changed");
            assert_ne!(headers[header::ETAG].to_str().unwrap(), old, "{uri}");
        }

        // Different answers, different tags.
        let (_, headers, _) = get(&app, &ben, "/api/v1/users/me", None).await;
        let ben_me = headers[header::ETAG].to_str().unwrap().to_string();
        let (_, headers, _) = get(&app, &anna, "/api/v1/users/me", None).await;
        assert_ne!(headers[header::ETAG].to_str().unwrap(), ben_me);
        let (status, _, _) = get(&app, &anna, "/api/v1/users/me", Some(&ben_me)).await;
        assert_eq!(status, StatusCode::OK);

        // Errors carry no tag.
        let (status, headers, _) = get(&app, &anna, "/api/v1/tags?sort=bogus", None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(headers.get(header::ETAG).is_none());
    }

    #[tokio::test]
    async fn cors_allows_if_none_match_and_exposes_etag() {
        let app = app(test_state().await);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/api/v1/tags")
                    .header(header::ORIGIN, "http://localhost:5173")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .header(
                        header::ACCESS_CONTROL_REQUEST_HEADERS,
                        "authorization, if-none-match",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let allowed = response.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(allowed.contains("if-none-match"), "{allowed}");

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .header(header::ORIGIN, "http://localhost:5173")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let exposed = response.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS]
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(exposed.contains("etag"), "{exposed}");
    }
}

// ─── Meal planner (Foodly-FE #658) ──────────────────────────────────────

mod meal_plan {
    use super::*;
    use serde_json::json;

    async fn user(app: &axum::Router, name: &str) -> (String, i64) {
        let email = format!("{}658@example.com", name.to_lowercase());
        let (token, _) = register_test_user(app, name, &email, "password123").await;
        let id = me_id(app, &token).await;
        (token, id)
    }

    async fn call(
        app: &axum::Router,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        send_json(app, method, &format!("/api/v1{path}"), Some(token), body).await
    }

    async fn recipe(app: &axum::Router, token: &str, name: &str, main_image: Option<i64>) -> i64 {
        let (status, body) = call(
            app,
            token,
            "POST",
            "/recipes",
            Some(json!({
                "name": name, "notes": [], "images": [], "sections": [], "mainImage": main_image
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["id"].as_i64().unwrap()
    }

    async fn group(app: &axum::Router, owner: &str, members: &[i64]) -> i64 {
        let (status, body) = call(
            app,
            owner,
            "POST",
            "/groups",
            Some(json!({ "name": "WG", "members": members })),
        )
        .await;
        assert!(status.is_success(), "{body}");
        body["id"].as_i64().unwrap()
    }

    async fn add(app: &axum::Router, token: &str, body: Value) -> (StatusCode, Value) {
        call(app, token, "POST", "/meal-plan/entries", Some(body)).await
    }

    async fn list(app: &axum::Router, token: &str, query: &str) -> (StatusCode, Value) {
        call(app, token, "GET", &format!("/meal-plan?{query}"), None).await
    }

    fn ids(list: &Value) -> Vec<i64> {
        list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_i64().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn entries_list_filter_and_order() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let wg = group(&app, &ben, &[anna_id]).await;
        let image = upload_image_id(&app, &anna, &test_png(b"658 main")).await;
        let soup = recipe(&app, &anna, "Suppe", Some(image)).await;

        // Several entries per meal, each appended; order by date, meal of the day, position.
        let (status, dinner) = add(
            &app,
            &anna,
            json!({ "date": "2026-12-21", "meal": "dinner", "recipeId": soup, "servings": 2.5 }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{dinner}");
        assert_eq!(dinner["position"], 0);
        assert_eq!(dinner["servings"], 2.5);
        assert!(dinner["groupId"].is_null());
        assert_eq!(dinner["createdBy"], anna_id);
        assert_eq!(dinner["recipe"]["name"], "Suppe");
        assert_eq!(dinner["recipe"]["mainImage"]["id"], image);
        assert!(dinner["recipe"]["mainImage"]["hash"].is_string());
        let (_, second) = add(
            &app,
            &anna,
            json!({ "date": "2026-12-21", "meal": "dinner", "text": "  Salat  " }),
        )
        .await;
        assert_eq!(second["position"], 1);
        assert_eq!(second["text"], "Salat");
        assert!(second["recipe"].is_null());
        assert!(second["servings"].is_null());
        let (_, breakfast) = add(
            &app,
            &anna,
            json!({ "date": "2026-12-21", "meal": "breakfast", "text": "Müsli" }),
        )
        .await;
        // Added after dinner, listed before it: lunch comes first in the day, not by name.
        let (_, lunch) = add(
            &app,
            &anna,
            json!({ "date": "2026-12-21", "meal": "lunch", "text": "Brot" }),
        )
        .await;
        let (status, group_entry) = add(
            &app,
            &ben,
            json!({ "groupId": wg, "date": "2026-12-20", "meal": "lunch", "text": "Pizza" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{group_entry}");
        assert_eq!(group_entry["groupId"], wg);
        assert_eq!(group_entry["position"], 0);
        let (_, outside) = add(
            &app,
            &anna,
            json!({ "date": "2026-12-28", "meal": "lunch", "text": "Später" }),
        )
        .await;

        let (status, all) = list(&app, &anna, "from=2026-12-20&to=2026-12-27").await;
        assert_eq!(status, StatusCode::OK, "{all}");
        let expected = vec![
            group_entry["id"].as_i64().unwrap(),
            breakfast["id"].as_i64().unwrap(),
            lunch["id"].as_i64().unwrap(),
            dinner["id"].as_i64().unwrap(),
            second["id"].as_i64().unwrap(),
        ];
        assert_eq!(ids(&all), expected);
        assert!(!ids(&all).contains(&outside["id"].as_i64().unwrap()));

        let (_, personal) = list(&app, &anna, "from=2026-12-20&to=2026-12-27&personal=true").await;
        assert_eq!(ids(&personal), expected[1..].to_vec());
        let (_, only_group) = list(
            &app,
            &anna,
            &format!("from=2026-12-20&to=2026-12-27&groupId={wg}"),
        )
        .await;
        assert_eq!(ids(&only_group), vec![expected[0]]);

        // Ben sees the group's plan, not Anna's personal one; Carl sees nothing of it.
        let (_, bens) = list(&app, &ben, "from=2026-12-20&to=2026-12-27").await;
        assert_eq!(ids(&bens), vec![expected[0]]);
        let (_, carls) = list(&app, &carl, "from=2026-12-20&to=2026-12-27").await;
        assert!(ids(&carls).is_empty());
        let (status, _) = list(
            &app,
            &carl,
            &format!("from=2026-12-20&to=2026-12-27&groupId={wg}"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = add(
            &app,
            &carl,
            json!({ "groupId": wg, "date": "2026-12-20", "meal": "lunch", "text": "X" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Range limits: 62 days are fine, 63 are not; backwards and both filters are 422.
        let (status, _) = list(&app, &anna, "from=2026-12-01&to=2027-01-31").await;
        assert_eq!(status, StatusCode::OK);
        for query in [
            "from=2026-12-01&to=2027-02-01",
            "from=2026-12-02&to=2026-12-01",
            &format!("from=2026-12-01&to=2026-12-02&personal=true&groupId={wg}"),
        ] {
            let (status, _) = list(&app, &anna, query).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        }
        let _ = ben_id;
    }

    #[tokio::test]
    async fn create_validation() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let soup = recipe(&app, &anna, "Suppe", None).await;
        let day = |extra: Value| {
            let mut body = json!({ "date": "2026-12-21", "meal": "lunch" });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            body
        };
        for bad in [
            json!({}),
            json!({ "recipeId": soup, "text": "Beides" }),
            json!({ "text": "   " }),
            json!({ "text": "x".repeat(121) }),
            json!({ "text": "Salat", "servings": 2 }),
            json!({ "recipeId": soup, "servings": 0 }),
            json!({ "recipeId": soup, "servings": -1 }),
        ] {
            let (status, body) = add(&app, &anna, day(bad.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        }
        for (date, meal) in [("2026-12-21", "brunch"), ("-5000-01-01", "lunch")] {
            let (status, _) = add(
                &app,
                &anna,
                json!({ "date": date, "meal": meal, "text": "X" }),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{date} {meal}");
        }
        let (status, body) = add(&app, &anna, day(json!({ "text": "x".repeat(120) }))).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = add(
            &app,
            &anna,
            day(json!({ "recipeId": soup, "servings": 2.555 })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["servings"], 2.56);
    }

    #[tokio::test]
    async fn recipe_visibility_rule() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, carl_id) = user(&app, "Carl").await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let mine = recipe(&app, &anna, "Nur meins", None).await;
        let shared = recipe(&app, &anna, "Für die WG", None).await;
        let carls = recipe(&app, &carl, "Carls", None).await;
        let (status, _) = call(
            &app,
            &anna,
            "PUT",
            &format!("/recipes/{shared}/groups"),
            Some(json!({ "editors": [], "viewers": [wg] })),
        )
        .await;
        assert!(status.is_success());

        // Ben cannot see "Nur meins": not plannable in the group, and not shared on the way.
        let (status, body) = add(
            &app,
            &anna,
            json!({ "groupId": wg, "date": "2026-12-21", "meal": "dinner", "recipeId": mine }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "RECIPE_NOT_VISIBLE_TO_GROUP");
        let (status, _) = call(&app, &ben, "GET", &format!("/recipes/{mine}"), None).await;
        assert_ne!(status, StatusCode::OK);
        let (status, body) = add(
            &app,
            &ben,
            json!({ "groupId": wg, "date": "2026-12-21", "meal": "dinner", "recipeId": shared }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let shared_entry = body["id"].as_i64().unwrap();

        // Personal plan: only recipes the caller sees; an unknown id gets the same answer.
        for recipe_id in [carls, 999_999] {
            let (status, body) = add(
                &app,
                &anna,
                json!({ "date": "2026-12-21", "meal": "dinner", "recipeId": recipe_id }),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["error"]["code"], "RECIPE_NOT_VISIBLE");
        }

        // Losing access later keeps the entry; the reader sees only the id.
        let (status, _) = add(
            &app,
            &anna,
            json!({ "date": "2026-12-22", "meal": "dinner", "recipeId": shared }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = call(
            &app,
            &anna,
            "PUT",
            &format!("/recipes/{shared}/groups"),
            Some(json!({ "editors": [], "viewers": [] })),
        )
        .await;
        assert!(status.is_success());
        let (_, bens) = list(&app, &ben, "from=2026-12-21&to=2026-12-21").await;
        let entry = &bens["data"][0];
        assert_eq!(entry["id"], shared_entry);
        assert_eq!(
            entry["recipe"],
            json!({ "id": shared, "name": null, "mainImage": null })
        );
        let (_, annas) = list(&app, &anna, "from=2026-12-21&to=2026-12-21").await;
        assert_eq!(annas["data"][0]["recipe"]["name"], "Für die WG");
        let _ = (anna_id, carl_id);
    }

    #[tokio::test]
    async fn update_move_and_delete() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, _) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let wg = group(&app, &ben, &[anna_id]).await;
        let soup = recipe(&app, &anna, "Suppe", None).await;

        let (_, recipe_entry) = add(
            &app,
            &anna,
            json!({ "date": "2026-12-21", "meal": "lunch", "recipeId": soup, "servings": 4 }),
        )
        .await;
        let recipe_entry = recipe_entry["id"].as_i64().unwrap();
        for text in ["A", "B"] {
            add(
                &app,
                &anna,
                json!({ "date": "2026-12-22", "meal": "dinner", "text": text }),
            )
            .await;
        }
        let path = format!("/meal-plan/entries/{recipe_entry}");

        // Moving changes day and meal and appends at the end of the target meal.
        let (status, moved) = call(
            &app,
            &anna,
            "PATCH",
            &path,
            Some(json!({ "date": "2026-12-22", "meal": "dinner" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{moved}");
        assert_eq!(moved["date"], "2026-12-22");
        assert_eq!(moved["meal"], "dinner");
        assert_eq!(moved["position"], 2);
        assert_eq!(moved["servings"], 4);
        let (_, day) = list(&app, &anna, "from=2026-12-22&to=2026-12-22").await;
        assert_eq!(*ids(&day).last().unwrap(), recipe_entry);

        // Servings change and clear; text is only for free-text entries.
        let (_, changed) = call(
            &app,
            &anna,
            "PATCH",
            &path,
            Some(json!({ "servings": 1.5 })),
        )
        .await;
        assert_eq!(changed["servings"], 1.5);
        assert_eq!(changed["position"], 2, "unchanged slot keeps its place");
        let (_, cleared) = call(
            &app,
            &anna,
            "PATCH",
            &path,
            Some(json!({ "servings": null })),
        )
        .await;
        assert!(cleared["servings"].is_null());
        let (status, _) = call(&app, &anna, "PATCH", &path, Some(json!({ "text": "Nein" }))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Plan, recipe and kind cannot change.
        for body in [
            json!({ "groupId": wg }),
            json!({ "groupId": null }),
            json!({ "personal": true }),
            json!({ "recipeId": soup }),
        ] {
            let (status, _) = call(&app, &anna, "PATCH", &path, Some(body.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        // A group entry: every person of the group may change it, a stranger gets 404.
        let (_, group_entry) = add(
            &app,
            &ben,
            json!({ "groupId": wg, "date": "2026-12-23", "meal": "lunch", "text": "Pizza" }),
        )
        .await;
        let group_path = format!("/meal-plan/entries/{}", group_entry["id"]);
        let (status, renamed) = call(
            &app,
            &anna,
            "PATCH",
            &group_path,
            Some(json!({ "text": "Pizza Margherita" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{renamed}");
        assert_eq!(renamed["text"], "Pizza Margherita");
        let (status, _) = call(
            &app,
            &anna,
            "PATCH",
            &group_path,
            Some(json!({ "servings": 2 })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        for (method, body) in [("PATCH", Some(json!({ "text": "X" }))), ("DELETE", None)] {
            let (status, _) = call(&app, &carl, method, &group_path, body.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
            let (status, _) = call(&app, &ben, method, &path, body).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{method} personal of another"
            );
        }

        let (status, _) = call(&app, &ben, "DELETE", &group_path, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(&app, &ben, "DELETE", &group_path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn copy_week() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let shared = recipe(&app, &anna, "Geteilt", None).await;
        let later_private = recipe(&app, &anna, "Später privat", None).await;
        for r in [shared, later_private] {
            call(
                &app,
                &anna,
                "PUT",
                &format!("/recipes/{r}/groups"),
                Some(json!({ "editors": [], "viewers": [wg] })),
            )
            .await;
        }
        let entry = |date: &str, meal: &str, content: Value| {
            let mut body = json!({ "groupId": wg, "date": date, "meal": meal });
            body.as_object_mut()
                .unwrap()
                .extend(content.as_object().unwrap().clone());
            body
        };
        // Week 21.–27.12., with entries on both edges, one before and one after.
        for body in [
            entry("2026-12-20", "lunch", json!({ "text": "Davor" })),
            entry(
                "2026-12-21",
                "dinner",
                json!({ "recipeId": shared, "servings": 3 }),
            ),
            entry("2026-12-21", "breakfast", json!({ "text": "Montag früh" })),
            entry("2026-12-24", "dinner", json!({ "recipeId": later_private })),
            entry("2026-12-27", "lunch", json!({ "text": "Sonntag" })),
            entry("2026-12-28", "lunch", json!({ "text": "Danach" })),
            // Already in the target week: copies go after it.
            entry("2026-12-28", "breakfast", json!({ "text": "Schon da" })),
        ] {
            let (status, body) = add(&app, &anna, body).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }
        // Ben loses access to one recipe: the group may no longer plan it.
        call(
            &app,
            &anna,
            "PUT",
            &format!("/recipes/{later_private}/groups"),
            Some(json!({ "editors": [], "viewers": [] })),
        )
        .await;
        let (_, before) = list(&app, &anna, "from=2026-12-21&to=2026-12-27").await;

        let (status, copied) = call(
            &app,
            &ben,
            "POST",
            "/meal-plan/copy",
            Some(json!({ "groupId": wg, "from": "2026-12-21", "to": "2026-12-27", "targetFrom": "2026-12-28" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{copied}");
        assert_eq!(copied["skipped"], 1);
        let summary: Vec<(String, String, Value, i64)> = copied["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["date"].as_str().unwrap().to_owned(),
                    e["meal"].as_str().unwrap().to_owned(),
                    e["text"].clone(),
                    e["position"].as_i64().unwrap(),
                )
            })
            .collect();
        let expected: Vec<(String, String, Value, i64)> = vec![
            (
                "2026-12-28".into(),
                "breakfast".into(),
                json!("Montag früh"),
                1,
            ),
            ("2026-12-28".into(), "dinner".into(), Value::Null, 0),
            ("2027-01-03".into(), "lunch".into(), json!("Sonntag"), 0),
        ];
        assert_eq!(summary, expected);
        let dinner = &copied["data"][1];
        assert_eq!(dinner["recipe"]["id"], shared);
        assert_eq!(dinner["servings"], 3);
        assert_eq!(dinner["createdBy"], ben_id);
        assert!(
            copied["data"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["groupId"] == wg)
        );

        // The original week is unchanged.
        let (_, after) = list(&app, &anna, "from=2026-12-21&to=2026-12-27").await;
        assert_eq!(before, after);

        // Exactly 31 days are fine; more, dates Postgres cannot hold and a stranger's group are not.
        let (status, body) = call(
            &app,
            &anna,
            "POST",
            "/meal-plan/copy",
            Some(json!({ "from": "2026-12-01", "to": "2026-12-31", "targetFrom": "2027-03-01" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _) = call(
            &app,
            &anna,
            "POST",
            "/meal-plan/copy",
            Some(json!({ "from": "2026-12-01", "to": "2026-12-07", "targetFrom": "9999-12-30" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = call(
            &app,
            &anna,
            "POST",
            "/meal-plan/copy",
            Some(json!({ "from": "2026-12-01", "to": "2027-01-01", "targetFrom": "2027-02-01" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (carl, _) = user(&app, "Carl").await;
        let (status, _) = call(
            &app,
            &carl,
            "POST",
            "/meal-plan/copy",
            Some(json!({ "groupId": wg, "from": "2026-12-21", "to": "2026-12-27", "targetFrom": "2026-12-28" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn entries_go_with_group_and_recipe() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (_, ben_id) = user(&app, "Ben").await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let soup = recipe(&app, &anna, "Suppe", None).await;
        let keep = recipe(&app, &anna, "Bleibt", None).await;
        add(
            &app,
            &anna,
            json!({ "groupId": wg, "date": "2026-12-21", "meal": "lunch", "text": "WG" }),
        )
        .await;
        add(
            &app,
            &anna,
            json!({ "date": "2026-12-21", "meal": "lunch", "recipeId": soup }),
        )
        .await;
        add(
            &app,
            &anna,
            json!({ "date": "2026-12-21", "meal": "lunch", "recipeId": keep }),
        )
        .await;

        let (status, _) = call(&app, &anna, "DELETE", &format!("/groups/{wg}"), None).await;
        assert!(status.is_success());
        let (status, _) = call(&app, &anna, "DELETE", &format!("/recipes/{soup}"), None).await;
        assert!(status.is_success());
        let (_, left) = list(&app, &anna, "from=2026-12-21&to=2026-12-21").await;
        let data = left["data"].as_array().unwrap();
        assert_eq!(data.len(), 1, "{left}");
        assert_eq!(data[0]["recipe"]["id"], keep);
    }

    #[tokio::test]
    async fn migration_constraints_and_rerun() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let soup = recipe(&app, &anna, "Suppe", None).await;
        let (status, _) = add(
            &app,
            &anna,
            json!({ "date": "2026-12-21", "meal": "lunch", "recipeId": soup, "servings": 2 }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        // Existing data survives a re-run of all migrations.
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        let (_, left) = list(&app, &anna, "from=2026-12-21&to=2026-12-21").await;
        assert_eq!(left["data"][0]["servings"], 2);

        let mut conn = state.pool.get().await.unwrap();
        let base = "INSERT INTO meal_plan_entries \
                    (user_id, group_id, date, meal, position, recipe_id, text) VALUES";
        for values in [
            "(NULL, NULL, '2026-12-21', 'lunch', 0, NULL, 'x')".to_string(),
            format!("({anna_id}, NULL, '2026-12-21', 'lunch', 0, {soup}, 'x')"),
            format!("({anna_id}, NULL, '2026-12-21', 'lunch', 0, NULL, NULL)"),
            format!("({anna_id}, NULL, '2026-12-21', 'snack', 0, NULL, 'x')"),
            format!("({anna_id}, NULL, '2026-12-21', 'lunch', 0, NULL, '')"),
            format!(
                "({anna_id}, NULL, '2026-12-21', 'lunch', 0, NULL, '{}')",
                "x".repeat(121)
            ),
        ] {
            let result = conn.batch_execute(&format!("{base} {values}")).await;
            assert!(result.is_err(), "accepted {values}");
        }
        conn.batch_execute(&format!(
            "{base} ({anna_id}, NULL, '2026-12-21', 'lunch', 5, NULL, '{}')",
            "x".repeat(120)
        ))
        .await
        .unwrap();
    }

    async fn slots(app: &axum::Router, token: &str, group: Option<i64>) -> Vec<Value> {
        let (status, body) = call(app, token, "GET", "/meal-plan/slots", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let all = body["data"].as_array().unwrap().iter();
        all.filter(|s| s["groupId"] == json!(group))
            .cloned()
            .collect()
    }

    fn names(slots: &[Value]) -> Vec<&str> {
        slots.iter().map(|s| s["name"].as_str().unwrap()).collect()
    }

    /// A slot of its own at `position`, moving the later ones back.
    async fn insert_slot(state: &AppState, u_id: i64, name: &str, position: i32) -> i64 {
        exec_sql(
            state,
            &format!(
                "UPDATE meal_slots SET position = position + 1
                 WHERE user_id = {u_id} AND position >= {position};
                 INSERT INTO meal_slots (user_id, name, icon, color, position)
                 VALUES ({u_id}, '{name}', 'lucide:cookie', '#112233', {position})"
            ),
        )
        .await;
        meal_slot_id(state, u_id, name).await
    }

    async fn meal_slot_id(state: &AppState, u_id: i64, name: &str) -> i64 {
        use diesel::prelude::*;
        use diesel_async::RunQueryDsl;
        use foodly_backend::schema::meal_slots;
        let mut conn = state.pool.get().await.unwrap();
        meal_slots::table
            .filter(meal_slots::user_id.eq(u_id))
            .filter(meal_slots::name.eq(name))
            .select(meal_slots::id)
            .first(&mut conn)
            .await
            .unwrap()
    }

    // AC 7 (#841)
    #[tokio::test]
    async fn new_users_and_groups_start_with_three_slots() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let wg = group(&app, &anna, &[ben_id]).await;

        let own = slots(&app, &anna, None).await;
        assert_eq!(names(&own), ["Frühstück", "Mittag", "Abend"]);
        let mut first = own[0].clone();
        first.as_object_mut().unwrap().remove("id");
        assert_eq!(
            first,
            json!({
                "groupId": null, "name": "Frühstück", "icon": "lucide:coffee", "color": "#f59e0b",
                "position": 0, "time": null, "defaultServings": null, "entryCount": 0
            })
        );
        for token in [&anna, &ben] {
            let of_group = slots(&app, token, Some(wg)).await;
            assert_eq!(names(&of_group), ["Frühstück", "Mittag", "Abend"]);
        }
        assert!(slots(&app, &carl, Some(wg)).await.is_empty());
        // The personal plan comes first.
        let (_, all) = call(&app, &anna, "GET", "/meal-plan/slots", None).await;
        assert_eq!(all["data"].as_array().unwrap().len(), 6);
        assert!(all["data"][2]["groupId"].is_null());
        assert_eq!(all["data"][3]["groupId"], wg);

        for date in ["2020-01-01", "2026-12-21"] {
            add(
                &app,
                &anna,
                json!({ "date": date, "meal": "lunch", "text": "X" }),
            )
            .await;
        }
        assert_eq!(slots(&app, &anna, None).await[1]["entryCount"], 2);
    }

    // AC 1 (#841)
    #[tokio::test]
    async fn migration_gives_old_plans_their_slots_once() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let wg = group(&app, &anna, &[]).await;
        for (group_id, meal, text) in [
            (None, "dinner", "a1"),
            (None, "breakfast", "f1"),
            (Some(wg), "lunch", "wg"),
            (None, "dinner", "a2"),
            (None, "lunch", "m1"),
        ] {
            let (status, _) = add(
                &app,
                &anna,
                json!({ "groupId": group_id, "date": "2026-12-21", "meal": meal, "text": text }),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let texts = |list: &Value| -> Vec<String> {
            let data = list["data"].as_array().unwrap().iter();
            data.map(|e| e["text"].as_str().unwrap().to_owned())
                .collect()
        };
        let query = "from=2026-12-21&to=2026-12-21";
        let (_, before) = list(&app, &anna, query).await;
        assert_eq!(texts(&before), ["f1", "wg", "m1", "a1", "a2"]);

        // As it was before the slots.
        exec_sql(&state, "DELETE FROM meal_slots").await;
        let (_, old) = list(&app, &anna, query).await;
        assert!(
            old["data"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["slotId"].is_null())
        );
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        let (_, after) = list(&app, &anna, query).await;
        assert_eq!(texts(&after), texts(&before));
        let own = slots(&app, &anna, None).await;
        let of_group = slots(&app, &anna, Some(wg)).await;
        assert_eq!(names(&own), ["Frühstück", "Mittag", "Abend"]);
        assert_eq!(names(&of_group), ["Frühstück", "Mittag", "Abend"]);
        let slot_ids = after["data"].as_array().unwrap().iter();
        let slot_ids: Vec<_> = slot_ids.map(|e| e["slotId"].clone()).collect();
        let expected = [&own[0], &of_group[1], &own[1], &own[2], &own[2]].map(|s| s["id"].clone());
        assert_eq!(slot_ids, expected);

        // A second start keeps a renamed and a deleted slot and an entry without one.
        exec_sql(
            &state,
            &format!(
                "UPDATE meal_slots SET name = 'Brunch' WHERE id = {};
                 DELETE FROM meal_slots WHERE id = {}",
                own[1]["id"], own[2]["id"]
            ),
        )
        .await;
        let (_, before) = list(&app, &anna, query).await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        let (_, after) = list(&app, &anna, query).await;
        assert_eq!(before, after);
        assert_eq!(
            names(&slots(&app, &anna, None).await),
            ["Frühstück", "Brunch"]
        );
    }

    // AC 3, 4, 5 (#841)
    #[tokio::test]
    async fn meal_and_slot_id_place_an_entry() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let coffee = insert_slot(&state, anna_id, "Kaffee", 2).await;
        let own = slots(&app, &anna, None).await;
        assert_eq!(names(&own), ["Frühstück", "Mittag", "Kaffee", "Abend"]);
        let (lunch, dinner) = (own[1]["id"].clone(), own[3]["id"].clone());
        exec_sql(
            &state,
            &format!("UPDATE meal_slots SET name = 'Brunch' WHERE id = {lunch}"),
        )
        .await;
        let new = |extra: Value| {
            let mut body = json!({ "date": "2026-12-21", "text": "X" });
            let fields = extra.as_object().unwrap().clone();
            body.as_object_mut().unwrap().extend(fields);
            add(&app, &anna, body)
        };
        let placed = |e: &Value| {
            (
                e["slotId"].clone(),
                e["meal"].clone(),
                e["position"].clone(),
            )
        };

        // The renamed standard slot is still what an old app calls lunch.
        let (status, old_app) = new(json!({ "meal": "lunch" })).await;
        assert_eq!(status, StatusCode::CREATED, "{old_app}");
        assert_eq!(placed(&old_app), (lunch.clone(), json!("lunch"), json!(0)));
        // An own slot shows as the standard one before it, and counts its own positions.
        let (_, own_slot) = new(json!({ "slotId": coffee })).await;
        assert_eq!(placed(&own_slot), (json!(coffee), json!("lunch"), json!(0)));
        let (_, idea) = new(json!({ "slotId": null })).await;
        assert_eq!(placed(&idea), (Value::Null, json!("dinner"), json!(0)));
        let (_, evening) = new(json!({ "slotId": dinner })).await;
        assert_eq!(
            placed(&evening),
            (dinner.clone(), json!("dinner"), json!(0))
        );
        // Entries without a slot come last in the day.
        let query = "from=2026-12-20&to=2026-12-31";
        let (_, day) = list(&app, &anna, query).await;
        let expected = [&old_app, &own_slot, &evening, &idea].map(|e| e["id"].as_i64().unwrap());
        assert_eq!(ids(&day), expected);

        let patch = async |entry: &Value, body: Value| {
            let path = format!("/meal-plan/entries/{}", entry["id"]);
            let (status, body) = call(&app, &anna, "PATCH", &path, Some(body)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            placed(&body)
        };
        // Only the date: the slot stays.
        assert_eq!(
            patch(&own_slot, json!({ "date": "2026-12-22" })).await,
            (json!(coffee), json!("lunch"), json!(0))
        );
        // Out of its slot, with the meal it had; back by meal; again by slot.
        assert_eq!(
            patch(&old_app, json!({ "slotId": null })).await,
            (Value::Null, json!("lunch"), json!(1))
        );
        assert_eq!(
            patch(&old_app, json!({ "meal": "dinner" })).await,
            (dinner.clone(), json!("dinner"), json!(1))
        );
        assert_eq!(
            patch(&old_app, json!({ "slotId": coffee })).await,
            (json!(coffee), json!("lunch"), json!(0))
        );
        // The slot it is in already: it keeps its place.
        assert_eq!(
            patch(&evening, json!({ "slotId": dinner })).await,
            (dinner.clone(), json!("dinner"), json!(0))
        );

        // The standard slot is gone: nothing an old app sends gets lost.
        exec_sql(
            &state,
            &format!("DELETE FROM meal_slots WHERE id = {lunch}"),
        )
        .await;
        let (status, homeless) = new(json!({ "meal": "lunch" })).await;
        assert_eq!(status, StatusCode::CREATED, "{homeless}");
        assert_eq!(placed(&homeless), (Value::Null, json!("lunch"), json!(1)));
        assert_eq!(
            patch(&evening, json!({ "meal": "lunch" })).await,
            (Value::Null, json!("lunch"), json!(2))
        );
    }

    // AC 6 (#841)
    #[tokio::test]
    async fn slot_id_errors() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, _) = user(&app, "Ben").await;
        let wg = group(&app, &anna, &[]).await;
        let own = slots(&app, &anna, None).await[0]["id"].clone();
        let of_group = slots(&app, &anna, Some(wg)).await[0]["id"].clone();
        let bens = slots(&app, &ben, None).await[0]["id"].clone();
        let (_, entry) = add(
            &app,
            &anna,
            json!({ "date": "2026-12-21", "slotId": own, "text": "X" }),
        )
        .await;
        let path = format!("/meal-plan/entries/{}", entry["id"]);
        for (group_id, slot) in [
            (None, of_group.clone()),
            (Some(wg), own.clone()),
            (None, bens),
            (None, json!(999_999)),
        ] {
            let (status, body) = add(
                &app,
                &anna,
                json!({ "groupId": group_id, "date": "2026-12-21", "slotId": slot, "text": "X" }),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(body["error"]["code"], "SLOT_NOT_IN_PLAN");
        }
        let body = json!({ "slotId": of_group });
        let (status, body) = call(&app, &anna, "PATCH", &path, Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "SLOT_NOT_IN_PLAN");

        for slot in [own, Value::Null] {
            let both =
                json!({ "date": "2026-12-21", "slotId": slot, "meal": "lunch", "text": "X" });
            let (status, _) = add(&app, &anna, both).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            let both = json!({ "slotId": slot, "meal": "lunch" });
            let (status, _) = call(&app, &anna, "PATCH", &path, Some(both)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let neither = json!({ "date": "2026-12-21", "text": "X" });
        let (status, _) = add(&app, &anna, neither).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn copy_keeps_the_slots() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let snack = insert_slot(&state, anna_id, "Snack", 0).await;
        for (slot, text) in [
            (Value::Null, "Idee"),
            (json!(snack), "Apfel"),
            (json!(snack), "Nüsse"),
        ] {
            let body = json!({ "date": "2026-12-21", "slotId": slot, "text": text });
            assert_eq!(add(&app, &anna, body).await.0, StatusCode::CREATED);
        }
        // Now behind the evening: the copies show that to apps from before the slots.
        exec_sql(
            &state,
            &format!("UPDATE meal_slots SET position = 9 WHERE id = {snack}"),
        )
        .await;
        let body = json!({ "from": "2026-12-21", "to": "2026-12-27", "targetFrom": "2026-12-28" });
        let (status, copied) = call(&app, &anna, "POST", "/meal-plan/copy", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{copied}");
        assert_eq!(copied["data"][0]["meal"], "dinner");
        let copies: Vec<_> = copied["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["text"].clone(),
                    e["slotId"].clone(),
                    e["position"].clone(),
                )
            })
            .collect();
        assert_eq!(
            copies,
            [
                (json!("Apfel"), json!(snack), json!(0)),
                (json!("Nüsse"), json!(snack), json!(1)),
                (json!("Idee"), Value::Null, json!(0)),
            ]
        );
    }

    fn new_slot(name: &str) -> Value {
        json!({ "name": name, "icon": "lucide:cookie", "color": "#112233" })
    }

    async fn add_slot(app: &axum::Router, token: &str, body: Value) -> (StatusCode, Value) {
        call(app, token, "POST", "/meal-plan/slots", Some(body)).await
    }

    fn assert_code(answer: &(StatusCode, Value), status: StatusCode, code: &str) {
        assert_eq!(answer.0, status, "{}", answer.1);
        assert_eq!(answer.1["error"]["code"], code);
    }

    // AC 1, 2, 5 (#842)
    #[tokio::test]
    async fn slots_are_created_and_changed_within_the_rules() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let wg = group(&app, &anna, &[]).await;

        let full = json!({
            "name": "  Kaffee  ", "icon": "fluent:hot-beverage", "color": "#AABBCC",
            "time": "15:30", "defaultServings": 2.555
        });
        let (status, slot) = add_slot(&app, &anna, full).await;
        assert_eq!(status, StatusCode::CREATED, "{slot}");
        assert_eq!(
            slot,
            json!({
                "id": slot["id"], "groupId": null, "name": "Kaffee", "icon": "fluent:hot-beverage",
                "color": "#aabbcc", "position": 3, "time": "15:30", "defaultServings": 2.56,
                "entryCount": 0
            })
        );
        let path = format!("/meal-plan/slots/{}", slot["id"]);
        for (field, value) in [
            ("name", json!("  ")),
            ("name", json!("x".repeat(31))),
            ("icon", json!("coffee")),
            ("icon", json!("svg:abc")),
            ("color", json!("red")),
            ("color", json!("#12345")),
            ("time", json!("24:00")),
            ("time", json!("7:30")),
            ("defaultServings", json!(0)),
            ("defaultServings", json!(10_000)),
        ] {
            let mut body = new_slot("Neu");
            body[field] = value.clone();
            let (status, answer) = add_slot(&app, &anna, body).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{field}: {answer}"
            );
            let body = json!({ field: value });
            let (status, _) = call(&app, &anna, "PATCH", &path, Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
        }
        let body = json!({ "groupId": wg });
        let (status, _) = call(&app, &anna, "PATCH", &path, Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Taken in this plan, whatever the case; free in another one.
        let taken = add_slot(&app, &anna, new_slot("FRÜHSTÜCK")).await;
        assert_code(&taken, StatusCode::CONFLICT, "SLOT_NAME_TAKEN");
        let body = json!({ "name": "mittag" });
        let taken = call(&app, &anna, "PATCH", &path, Some(body)).await;
        assert_code(&taken, StatusCode::CONFLICT, "SLOT_NAME_TAKEN");
        let mut in_group = new_slot("Kaffee");
        in_group["groupId"] = json!(wg);
        let (status, _) = add_slot(&app, &anna, in_group).await;
        assert_eq!(status, StatusCode::CREATED);
        // Its own name in another spelling is no clash; null clears.
        let body = json!({ "name": "KAFFEE", "color": "#000000", "icon": "tabler:cup",
                           "time": null, "defaultServings": null });
        let (status, changed) = call(&app, &anna, "PATCH", &path, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        assert_eq!(changed["name"], "KAFFEE");
        assert_eq!(changed["color"], "#000000");
        assert_eq!(changed["icon"], "tabler:cup");
        assert!(changed["time"].is_null());
        assert!(changed["defaultServings"].is_null());

        for n in 5..=12 {
            let (status, _) = add_slot(&app, &anna, new_slot(&format!("Slot {n}"))).await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let full = add_slot(&app, &anna, new_slot("Slot 13")).await;
        assert_code(&full, StatusCode::CONFLICT, "TOO_MANY_SLOTS");
    }

    // Q2 and AC 3 (#842)
    #[tokio::test]
    async fn a_time_places_a_slot_once_and_the_order_can_be_set() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let wg = group(&app, &anna, &[]).await;
        let own = slots(&app, &anna, None).await;
        let order = async || {
            let all = slots(&app, &anna, None).await;
            let positions: Vec<_> = all
                .iter()
                .map(|s| s["position"].as_i64().unwrap())
                .collect();
            assert_eq!(positions, (0..).take(all.len()).collect::<Vec<i64>>());
            names(&all).join(" ")
        };
        let patch = async |slot: &Value, body: Value| {
            let path = format!("/meal-plan/slots/{}", slot["id"]);
            let (status, body) = call(&app, &anna, "PATCH", &path, Some(body)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        };
        patch(&own[2], json!({ "time": "18:00" })).await;
        let mut coffee = new_slot("Kaffee");
        coffee["time"] = json!("15:00");
        let (_, coffee) = add_slot(&app, &anna, coffee).await;
        assert_eq!(order().await, "Frühstück Mittag Kaffee Abend");
        patch(&coffee, json!({ "time": "20:00" })).await;
        assert_eq!(order().await, "Frühstück Mittag Abend Kaffee");

        // By hand; then neither a change without a time nor the same time moves it.
        let ids = |slots: &[&Value]| slots.iter().map(|s| s["id"].clone()).collect::<Vec<_>>();
        let put = async |ids: Vec<Value>| {
            let body = json!({ "ids": ids });
            call(&app, &anna, "PUT", "/meal-plan/slots/order", Some(body)).await
        };
        let (status, body) = put(ids(&[&coffee, &own[2], &own[1], &own[0]])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            names(body["data"].as_array().unwrap()),
            ["Kaffee", "Abend", "Mittag", "Frühstück"]
        );
        patch(&coffee, json!({ "name": "Tee", "time": "20:00" })).await;
        patch(&coffee, json!({ "time": null })).await;
        assert_eq!(order().await, "Tee Abend Mittag Frühstück");

        let foreign = slots(&app, &anna, Some(wg)).await[0].clone();
        for wrong in [
            vec![],
            ids(&[&own[0], &own[1], &own[2]]),
            ids(&[&own[0], &own[1], &own[2], &own[2]]),
            ids(&[&own[0], &own[1], &own[2], &foreign]),
            ids(&[&own[0], &own[1], &own[2], &coffee, &foreign]),
        ] {
            assert_code(&put(wrong).await, StatusCode::CONFLICT, "SLOTS_CHANGED");
        }
        assert_eq!(order().await, "Tee Abend Mittag Frühstück");
    }

    // AC 4, 5 (#842)
    #[tokio::test]
    async fn deleting_a_slot_moves_or_deletes_its_entries() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let wg = group(&app, &anna, &[]).await;
        let own = slots(&app, &anna, None).await;
        let of_group = slots(&app, &anna, Some(wg)).await;
        for (date, meal, text) in [
            ("2026-12-21", "dinner", "a"),
            ("2026-12-21", "lunch", "m1"),
            ("2026-12-21", "lunch", "m2"),
            ("2026-12-22", "lunch", "m3"),
            ("2026-12-22", "breakfast", "f"),
        ] {
            let body = json!({ "date": date, "meal": meal, "text": text });
            let (status, entry) = add(&app, &anna, body).await;
            assert_eq!(status, StatusCode::CREATED);
            // Out and back in: m1 comes after m2, against the order of the ids.
            if text == "m2" {
                let m1 = entry["id"].as_i64().unwrap() - 1;
                for body in [json!({ "slotId": null }), json!({ "meal": "lunch" })] {
                    let path = format!("/meal-plan/entries/{m1}");
                    let (status, _) = call(&app, &anna, "PATCH", &path, Some(body)).await;
                    assert_eq!(status, StatusCode::OK);
                }
            }
        }
        let week = async || {
            let (_, week) = list(&app, &anna, "from=2026-12-21&to=2026-12-27").await;
            let entries = week["data"].as_array().unwrap().iter();
            let entries = entries.map(|e| {
                let text = e["text"].as_str().unwrap();
                format!("{text} {} {}", e["meal"].as_str().unwrap(), e["position"])
            });
            entries.collect::<Vec<_>>()
        };
        let delete = async |slot: &Value, query: &str| {
            let path = format!("/meal-plan/slots/{}{query}", slot["id"]);
            call(&app, &anna, "DELETE", &path, None).await
        };
        let before = week().await;
        let answer = delete(&own[1], "").await;
        assert_code(&answer, StatusCode::CONFLICT, "SLOT_NOT_EMPTY");
        let answer = delete(&own[1], &format!("?moveTo={}", of_group[0]["id"])).await;
        assert_code(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "SLOT_NOT_IN_PLAN",
        );
        for query in [
            format!("?moveTo={}", own[1]["id"]),
            format!("?moveTo={}&entries=delete", own[2]["id"]),
        ] {
            let (status, _) = delete(&own[1], &query).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        assert_eq!(week().await, before);

        let (status, _) = delete(&own[1], &format!("?moveTo={}", own[2]["id"])).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            week().await,
            [
                "a dinner 0",
                "m2 dinner 1",
                "m1 dinner 2",
                "f breakfast 0",
                "m3 dinner 0"
            ]
        );
        let (status, _) = delete(&own[1], "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = delete(&own[2], "?entries=delete").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(week().await, ["f breakfast 0"]);
        let answer = delete(&own[0], "?entries=delete").await;
        assert_code(&answer, StatusCode::CONFLICT, "LAST_SLOT");
        assert_eq!(week().await, ["f breakfast 0"]);

        // An empty one goes without a word on its entries.
        let (status, _) = delete(&of_group[1], "").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(slots(&app, &anna, Some(wg)).await.len(), 2);
    }

    // AC 6 (#842)
    #[tokio::test]
    async fn every_person_of_a_group_manages_its_slots() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let personal = slots(&app, &anna, None).await[0]["id"].clone();
        for (token, name, allowed) in [
            (&anna, "Snack", true),
            (&ben, "Kaffee", true),
            (&carl, "Tee", false),
        ] {
            let expect = |status| {
                if allowed {
                    status
                } else {
                    StatusCode::NOT_FOUND
                }
            };
            let of_group = slots(&app, &anna, Some(wg)).await;
            let mut body = new_slot(name);
            body["groupId"] = json!(wg);
            let (status, _) = add_slot(&app, token, body).await;
            assert_eq!(status, expect(StatusCode::CREATED));
            let mut ids: Vec<_> = slots(&app, &anna, Some(wg)).await;
            ids.reverse();
            let ids: Vec<_> = ids.iter().map(|s| s["id"].clone()).collect();
            let body = json!({ "groupId": wg, "ids": ids });
            let (status, _) = call(&app, token, "PUT", "/meal-plan/slots/order", Some(body)).await;
            assert_eq!(status, expect(StatusCode::OK));
            let path = format!("/meal-plan/slots/{}", of_group[0]["id"]);
            let body = json!({ "color": "#000000" });
            let (status, _) = call(&app, token, "PATCH", &path, Some(body)).await;
            assert_eq!(status, expect(StatusCode::OK));
            let (status, _) = call(&app, token, "DELETE", &path, None).await;
            assert_eq!(status, expect(StatusCode::NO_CONTENT));
        }
        // A personal plan is nobody else's.
        let path = format!("/meal-plan/slots/{personal}");
        for (method, body) in [("PATCH", Some(json!({ "name": "X" }))), ("DELETE", None)] {
            let (status, _) = call(&app, &ben, method, &path, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
    }

    #[tokio::test]
    async fn deleting_planned_entries_while_shopping_for_them_works() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let soup = recipe(&app, &anna, "Suppe", None).await;
        let body = json!({ "name": "Einkauf" });
        let (_, list) = call(&app, &anna, "POST", "/shopping-lists", Some(body)).await;
        let items = format!("/shopping-lists/{}/items", list["id"]);
        for round in 0..10 {
            let (_, slot) = add_slot(&app, &anna, new_slot(&format!("Neu {round}"))).await;
            let mut wanted = Vec::new();
            for n in 0..8 {
                let entry = json!({ "date": "2026-12-21", "slotId": slot["id"], "recipeId": soup });
                let (status, entry) = add(&app, &anna, entry).await;
                assert_eq!(status, StatusCode::CREATED, "{entry}");
                wanted.push(json!({
                    "name": format!("Zutat {n}"), "recipeId": soup, "mealPlanEntryId": entry["id"]
                }));
            }
            let first = Some(json!({ "items": wanted }));
            let (status, body) = call(&app, &anna, "POST", &items, first).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            wanted.reverse();
            let whole_slot = format!("/meal-plan/slots/{}?entries=delete", slot["id"]);
            let path = if round % 2 == 0 {
                whole_slot.clone()
            } else {
                format!("/meal-plan/entries/{}", wanted[0]["mealPlanEntryId"])
            };
            let again = Some(json!({ "items": wanted }));
            let (added, deleted) = tokio::join!(
                call(&app, &anna, "POST", &items, again),
                call(&app, &anna, "DELETE", &path, None),
            );
            assert_eq!(deleted.0, StatusCode::NO_CONTENT, "{}", deleted.1);
            // Too late, the entries are gone: said so, no server error.
            assert!(
                matches!(added.0, StatusCode::OK | StatusCode::UNPROCESSABLE_ENTITY),
                "{}",
                added.1
            );
            // A plan has at most 12 slots.
            if round % 2 == 1 {
                let (status, _) = call(&app, &anna, "DELETE", &whole_slot, None).await;
                assert_eq!(status, StatusCode::NO_CONTENT);
            }
        }
    }

    #[tokio::test]
    async fn parallel_slot_changes_keep_the_rules() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let same = add_two_slots(&app, &anna, "Kaffee", "kaffee").await;
        assert_eq!(
            same.iter().filter(|s| **s == StatusCode::CREATED).count(),
            1
        );
        assert_eq!(
            same.iter().filter(|s| **s == StatusCode::CONFLICT).count(),
            1
        );

        // An entry on its way into a slot that is being emptied is moved along or refused.
        // It never ends up without a slot.
        let mut target = slots(&app, &anna, None).await[2]["id"].clone();
        for round in 0..5 {
            let (_, next) = add_slot(&app, &anna, new_slot(&format!("Neu {round}"))).await;
            let new = json!({ "date": "2026-12-21", "slotId": target, "text": "X" });
            let path = format!("/meal-plan/slots/{target}?moveTo={}", next["id"]);
            let (one, two, deleted) = tokio::join!(
                add(&app, &anna, new.clone()),
                add(&app, &anna, new),
                call(&app, &anna, "DELETE", &path, None),
            );
            assert_eq!(deleted.0, StatusCode::NO_CONTENT, "{}", deleted.1);
            for answer in [one, two] {
                if answer.0 != StatusCode::CREATED {
                    assert_code(
                        &answer,
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "SLOT_NOT_IN_PLAN",
                    );
                }
            }
            let (_, day) = list(&app, &anna, "from=2026-12-21&to=2026-12-21").await;
            for entry in day["data"].as_array().unwrap() {
                assert_eq!(entry["slotId"], next["id"], "{entry}");
            }
            target = next["id"].clone();
        }
    }

    async fn add_two_slots(app: &axum::Router, token: &str, a: &str, b: &str) -> [StatusCode; 2] {
        let (a, b) = tokio::join!(
            add_slot(app, token, new_slot(a)),
            add_slot(app, token, new_slot(b))
        );
        [a.0, b.0]
    }

    async fn copy(app: &axum::Router, token: &str, extra: Value) -> (StatusCode, Value) {
        let mut body =
            json!({ "from": "2026-12-21", "to": "2026-12-27", "targetFrom": "2026-12-28" });
        let fields = extra.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(fields);
        call(app, token, "POST", "/meal-plan/copy", Some(body)).await
    }

    /// `text date slotId position meal` of each entry.
    fn places(answer: &Value) -> Vec<(Value, Value, Value, Value, Value)> {
        let data = answer["data"].as_array().unwrap().iter();
        let of = |e: &Value, field: &str| e[field].clone();
        data.map(|e| {
            (
                of(e, "text"),
                of(e, "date"),
                of(e, "slotId"),
                of(e, "position"),
                of(e, "meal"),
            )
        })
        .collect()
    }

    // AC 2 and the skipping (#843)
    #[tokio::test]
    async fn copy_into_another_plan_goes_by_slot_name() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let wg = group(&app, &ben, &[anna_id]).await;
        let own = slots(&app, &anna, None).await;
        let of_group = slots(&app, &anna, Some(wg)).await;
        let path = format!("/meal-plan/slots/{}", of_group[2]["id"]);
        let body = json!({ "name": "ABEND" });
        let (status, _) = call(&app, &ben, "PATCH", &path, Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        // The first slot of the day, so "breakfast" for apps without slots.
        let (_, snack) = add_slot(&app, &anna, new_slot("Snack")).await;
        let mut ids = vec![snack["id"].clone()];
        ids.extend(own.iter().map(|s| s["id"].clone()));
        let body = json!({ "ids": ids });
        let (status, _) = call(&app, &anna, "PUT", "/meal-plan/slots/order", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let secret = recipe(&app, &anna, "Nur meins", None).await;
        for (date, slot, content) in [
            ("2026-12-21", &own[2]["id"], json!({ "text": "a1" })),
            ("2026-12-21", &own[2]["id"], json!({ "text": "a2" })),
            ("2026-12-21", &own[2]["id"], json!({ "recipeId": secret })),
            ("2026-12-23", &snack["id"], json!({ "text": "Apfel" })),
            ("2026-12-24", &Value::Null, json!({ "text": "Idee" })),
        ] {
            let mut body = json!({ "date": date, "slotId": slot });
            let fields = content.as_object().unwrap().clone();
            body.as_object_mut().unwrap().extend(fields);
            assert_eq!(add(&app, &anna, body).await.0, StatusCode::CREATED);
        }
        // Already there: the copies come after it.
        let there = json!({
            "groupId": wg, "date": "2026-12-28", "slotId": of_group[2]["id"], "text": "da"
        });
        assert_eq!(add(&app, &ben, there).await.0, StatusCode::CREATED);
        let week = "from=2026-12-21&to=2026-12-27";
        let (_, before) = list(&app, &anna, week).await;

        let (status, copied) = copy(&app, &anna, json!({ "target": { "groupId": wg } })).await;
        assert_eq!(status, StatusCode::OK, "{copied}");
        assert_eq!(copied["skipped"], 1);
        let evening = of_group[2]["id"].clone();
        assert_eq!(
            places(&copied),
            [
                (
                    json!("a1"),
                    json!("2026-12-28"),
                    evening.clone(),
                    json!(1),
                    json!("dinner")
                ),
                (
                    json!("a2"),
                    json!("2026-12-28"),
                    evening,
                    json!(2),
                    json!("dinner")
                ),
                (
                    json!("Apfel"),
                    json!("2026-12-30"),
                    Value::Null,
                    json!(0),
                    json!("breakfast")
                ),
                (
                    json!("Idee"),
                    json!("2026-12-31"),
                    Value::Null,
                    json!(0),
                    json!("dinner")
                ),
            ]
        );
        for entry in copied["data"].as_array().unwrap() {
            assert_eq!(entry["groupId"], wg);
            assert_eq!(entry["createdBy"], anna_id);
        }
        assert_eq!(list(&app, &anna, week).await.1, before);

        // Back into the personal plan.
        let body = json!({
            "groupId": wg, "from": "2026-12-28", "to": "2026-12-28", "targetFrom": "2027-01-04",
            "target": { "groupId": null }
        });
        let (status, back) = copy(&app, &ben, body).await;
        assert_eq!(status, StatusCode::OK, "{back}");
        let bens = slots(&app, &ben, None).await[2]["id"].clone();
        assert_eq!(back["data"].as_array().unwrap().len(), 3);
        for entry in back["data"].as_array().unwrap() {
            assert!(entry["groupId"].is_null());
            assert_eq!(entry["slotId"], bens);
            assert_eq!(entry["createdBy"], ben_id);
        }
    }

    // AC 3, 4 (#843)
    #[tokio::test]
    async fn copy_assignments_come_first_or_nothing_is_copied() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, _) = user(&app, "Ben").await;
        let wg = group(&app, &anna, &[]).await;
        let bens_group = group(&app, &ben, &[]).await;
        let own = slots(&app, &anna, None).await;
        let of_group = slots(&app, &anna, Some(wg)).await;
        let mut entries = Vec::new();
        for (date, text) in [
            ("2026-12-21", "e1"),
            ("2026-12-21", "e2"),
            ("2026-12-22", "e3"),
            ("2026-12-28", "daneben"),
        ] {
            let body = json!({ "date": date, "meal": "dinner", "text": text });
            entries.push(add(&app, &anna, body).await.1["id"].clone());
        }
        let to_group =
            |assignments: Value| json!({ "target": { "groupId": wg }, "assignments": assignments });
        let at = |entry: &Value, date: &str, slot: &Value| json!({ "entryId": entry, "date": date, "slotId": slot });
        let lunch = &of_group[1]["id"];
        let fine = at(&entries[0], "2026-12-30", lunch);
        for (bad, code) in [
            (
                at(&entries[1], "2026-12-30", &own[1]["id"]),
                "SLOT_NOT_IN_PLAN",
            ),
            (at(&entries[3], "2026-12-30", lunch), "UNPROCESSABLE"),
            (at(&entries[0], "2026-12-29", lunch), "UNPROCESSABLE"),
            (at(&entries[1], "2027-01-04", lunch), "UNPROCESSABLE"),
            (at(&entries[1], "2026-12-27", lunch), "UNPROCESSABLE"),
        ] {
            let answer = copy(&app, &anna, to_group(json!([fine, bad]))).await;
            assert_code(&answer, StatusCode::UNPROCESSABLE_ENTITY, code);
        }
        // A forgotten slotId is no „ohne Slot“.
        let half = json!([{ "entryId": entries[0], "date": "2026-12-30" }]);
        let (status, _) = copy(&app, &anna, to_group(half)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        for body in [
            json!({ "target": { "groupId": bens_group } }),
            json!({ "groupId": bens_group, "target": { "groupId": null } }),
        ] {
            let (status, _) = copy(&app, &anna, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        let group_week = format!("from=2026-12-01&to=2027-01-31&groupId={wg}");
        let (_, nothing) = list(&app, &anna, &group_week).await;
        assert_eq!(nothing["data"], json!([]));

        let last_day = at(&entries[1], "2027-01-03", &Value::Null);
        let (status, copied) = copy(&app, &anna, to_group(json!([fine, last_day]))).await;
        assert_eq!(status, StatusCode::OK, "{copied}");
        let evening = of_group[2]["id"].clone();
        assert_eq!(
            places(&copied),
            [
                (
                    json!("e3"),
                    json!("2026-12-29"),
                    evening,
                    json!(0),
                    json!("dinner")
                ),
                (
                    json!("e1"),
                    json!("2026-12-30"),
                    lunch.clone(),
                    json!(0),
                    json!("lunch")
                ),
                (
                    json!("e2"),
                    json!("2027-01-03"),
                    Value::Null,
                    json!(0),
                    json!("dinner")
                ),
            ]
        );

        // Within one plan, too.
        let body = json!({ "assignments": [at(&entries[0], "2026-12-28", &own[0]["id"])] });
        let (status, copied) = copy(&app, &anna, body).await;
        assert_eq!(status, StatusCode::OK, "{copied}");
        assert_eq!(copied["data"][0]["text"], "e1");
        assert_eq!(copied["data"][0]["slotId"], own[0]["id"]);
        assert_eq!(copied["data"][1]["text"], "e2");
        assert_eq!(copied["data"][1]["slotId"], own[2]["id"]);
    }
}

// ─── Shopping lists (Foodly-FE #659) ────────────────────────────────────

mod shopping {
    use super::*;
    use serde_json::json;

    async fn user(app: &axum::Router, name: &str) -> (String, i64) {
        let email = format!("{}659@example.com", name.to_lowercase());
        let (token, _) = register_test_user(app, name, &email, "password123").await;
        let id = me_id(app, &token).await;
        (token, id)
    }

    async fn call(
        app: &axum::Router,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        send_json(app, method, &format!("/api/v1{path}"), Some(token), body).await
    }

    async fn group(app: &axum::Router, owner: &str, members: &[i64]) -> i64 {
        let (status, body) = call(
            app,
            owner,
            "POST",
            "/groups",
            Some(json!({ "name": "WG", "members": members })),
        )
        .await;
        assert!(status.is_success(), "{body}");
        body["id"].as_i64().unwrap()
    }

    async fn list(app: &axum::Router, token: &str, name: &str, group: Option<i64>) -> i64 {
        let (status, body) = call(
            app,
            token,
            "POST",
            "/shopping-lists",
            Some(json!({ "name": name, "groupId": group })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_i64().unwrap()
    }

    async fn add(app: &axum::Router, token: &str, list: i64, items: Value) -> (StatusCode, Value) {
        call(
            app,
            token,
            "POST",
            &format!("/shopping-lists/{list}/items"),
            Some(json!({ "items": items })),
        )
        .await
    }

    async fn recipe(app: &axum::Router, token: &str, name: &str) -> i64 {
        let (status, body) = call(
            app,
            token,
            "POST",
            "/recipes",
            Some(json!({ "name": name, "notes": [], "images": [], "sections": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["id"].as_i64().unwrap()
    }

    /// Catalog id and category of an ingredient by its name.
    async fn ingredient(app: &axum::Router, token: &str, name: &str) -> (i64, String) {
        let (_, body) = call(app, token, "GET", "/ingredients", None).await;
        let found = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == name)
            .unwrap_or_else(|| panic!("{name} not in the catalog"));
        (
            found["id"].as_i64().unwrap(),
            found["category"].as_str().unwrap().to_owned(),
        )
    }

    /// `(name, amount, unit, sources)` per item.
    fn items(list: &Value) -> Vec<(String, Value, Value, usize)> {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["name"].as_str().unwrap().to_owned(),
                    i["amount"].clone(),
                    i["unit"].clone(),
                    i["sources"].as_array().unwrap().len(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn lists_counts_and_permissions() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let mine = list(&app, &anna, "  Wocheneinkauf ", None).await;
        let shared = list(&app, &ben, "WG-Einkauf", Some(wg)).await;

        let (status, _) = add(
            &app,
            &anna,
            mine,
            json!([{ "name": "Brot" }, { "name": "Kaffee" }]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, body) = add(&app, &anna, shared, json!([{ "name": "Spülmittel" }])).await;
        let item = body["items"][0]["id"].as_i64().unwrap();
        let (status, _) = call(
            &app,
            &ben,
            "PATCH",
            &format!("/shopping-lists/{shared}/items/{item}"),
            Some(json!({ "checked": true })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a member may change the group's list"
        );

        let (_, lists) = call(&app, &anna, "GET", "/shopping-lists", None).await;
        let summary: Vec<(Value, Value, Value, Value)> = lists["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                (
                    l["name"].clone(),
                    l["groupId"].clone(),
                    l["openCount"].clone(),
                    l["totalCount"].clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (json!("WG-Einkauf"), json!(wg), json!(0), json!(1)),
                (json!("Wocheneinkauf"), Value::Null, json!(2), json!(2)),
            ]
        );
        assert!(lists["data"][0]["version"].is_i64());
        let (_, bens) = call(&app, &ben, "GET", "/shopping-lists", None).await;
        assert_eq!(bens["data"].as_array().unwrap().len(), 1);
        let (_, carls) = call(&app, &carl, "GET", "/shopping-lists", None).await;
        assert!(carls["data"].as_array().unwrap().is_empty());

        // Strangers get 404 everywhere; so does Ben for Anna's personal list.
        for (token, id) in [(&carl, shared), (&ben, mine)] {
            for (method, path, body) in [
                ("GET", format!("/shopping-lists/{id}"), None),
                (
                    "PUT",
                    format!("/shopping-lists/{id}"),
                    Some(json!({ "name": "X" })),
                ),
                (
                    "POST",
                    format!("/shopping-lists/{id}/items"),
                    Some(json!({ "items": [{ "name": "X" }] })),
                ),
                (
                    "PATCH",
                    format!("/shopping-lists/{id}/items/{item}"),
                    Some(json!({ "checked": false })),
                ),
                ("DELETE", format!("/shopping-lists/{id}/items/{item}"), None),
                ("POST", format!("/shopping-lists/{id}/clear-checked"), None),
                ("DELETE", format!("/shopping-lists/{id}"), None),
            ] {
                let (status, _) = call(&app, token, method, &path, body).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
            }
        }
        let (status, _) = call(
            &app,
            &carl,
            "POST",
            "/shopping-lists",
            Some(json!({ "name": "X", "groupId": wg })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // An item of another list is not found through this one.
        let (status, _) = call(
            &app,
            &anna,
            "PATCH",
            &format!("/shopping-lists/{mine}/items/{item}"),
            Some(json!({ "checked": false })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Names: 1–60 characters after trimming.
        for name in ["   ", &"x".repeat(61)] {
            let (status, _) = call(
                &app,
                &anna,
                "POST",
                "/shopping-lists",
                Some(json!({ "name": name })),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let (status, renamed) = call(
            &app,
            &ben,
            "PUT",
            &format!("/shopping-lists/{shared}"),
            Some(json!({ "name": "Großeinkauf" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(renamed["name"], "Großeinkauf");

        // Deleting the group takes its lists along.
        let (status, _) = call(&app, &anna, "DELETE", &format!("/groups/{wg}"), None).await;
        assert!(status.is_success());
        let (_, lists) = call(&app, &anna, "GET", "/shopping-lists", None).await;
        assert_eq!(lists["data"].as_array().unwrap().len(), 1);
        let (status, _) = call(
            &app,
            &anna,
            "DELETE",
            &format!("/shopping-lists/{mine}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn merging_items() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let id = list(&app, &anna, "Einkauf", None).await;
        let (butter, butter_category) = ingredient(&app, &anna, "Butter").await;
        let (milk, _) = ingredient(&app, &anna, "Milch").await;
        let (eggs, _) = ingredient(&app, &anna, "Ei").await;
        let cake = recipe(&app, &anna, "Kuchen").await;
        let bread = recipe(&app, &anna, "Brot").await;

        let (status, body) = add(
            &app,
            &anna,
            id,
            json!([
                { "name": "Butter", "ingredientId": butter, "amount": 200, "unit": "g", "recipeId": cake },
                { "name": "Milch", "ingredientId": milk, "amount": 0.5, "unit": "l", "recipeId": cake },
                { "name": "Eier", "ingredientId": eggs, "amount": 2, "recipeId": cake },
                { "name": "Kerzen", "amount": 2 }
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"][0]["category"], butter_category.as_str());
        assert_eq!(body["items"][3]["category"], "sonstiges");
        let (_, body) = add(
            &app,
            &anna,
            id,
            json!([
                { "name": "Butter", "ingredientId": butter, "amount": 0.3, "unit": "kg", "recipeId": bread },
                { "name": "Milch", "ingredientId": milk, "amount": 250, "unit": "ml", "recipeId": bread },
                { "name": "Eier", "ingredientId": eggs, "amount": 100, "unit": "g", "recipeId": bread },
                { "name": "Kerzen", "amount": 2 }
            ]),
        )
        .await;
        assert_eq!(
            items(&body),
            vec![
                ("Butter".into(), json!(500), json!("g"), 2),
                ("Milch".into(), json!(750), json!("ml"), 2),
                ("Eier".into(), json!(2), Value::Null, 1),
                ("Kerzen".into(), json!(2), Value::Null, 0),
                // Pieces and grams stay apart, free text is never merged.
                ("Eier".into(), json!(100), json!("g"), 1),
                ("Kerzen".into(), json!(2), Value::Null, 0),
            ]
        );
        let sources = &body["items"][0]["sources"];
        assert_eq!(sources[0]["recipeName"], "Kuchen");
        assert_eq!(sources[1]["recipeName"], "Brot");

        // A checked item gets no more: a new line instead.
        let butter_item = body["items"][0]["id"].as_i64().unwrap();
        call(
            &app,
            &anna,
            "PATCH",
            &format!("/shopping-lists/{id}/items/{butter_item}"),
            Some(json!({ "checked": true })),
        )
        .await;
        let (_, body) = add(
            &app,
            &anna,
            id,
            json!([{ "name": "Butter", "ingredientId": butter, "amount": 50, "unit": "g" }]),
        )
        .await;
        assert_eq!(body["items"].as_array().unwrap().len(), 7);
        assert_eq!(body["items"][6]["amount"], 50);

        // Validation: names, amounts, unknown ingredients and recipes the caller cannot see.
        let (carl, _) = user(&app, "Carl").await;
        let foreign = recipe(&app, &carl, "Fremd").await;
        for bad in [
            json!([]),
            json!([{ "name": " " }]),
            json!([{ "name": "X", "amount": 0 }]),
            json!([{ "name": "X", "amount": -1 }]),
            json!([{ "name": "X", "ingredientId": 999_999 }]),
            json!([{ "name": "X", "recipeId": foreign }]),
            json!([{ "name": "X", "mealPlanEntryId": 1 }]),
        ] {
            let (status, body) = add(&app, &anna, id, bad.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        }
        let (_, after) = call(&app, &anna, "GET", &format!("/shopping-lists/{id}"), None).await;
        assert_eq!(
            after["items"].as_array().unwrap().len(),
            7,
            "nothing of a rejected batch"
        );

        // A sum the column cannot hold becomes a second line, not an error.
        let big =
            json!([{ "name": "Milch", "ingredientId": milk, "amount": 600_000_000, "unit": "ml" }]);
        add(&app, &anna, id, big.clone()).await;
        let (status, body) = add(&app, &anna, id, big).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // The first merges into the open 750 ml, the second would overflow.
        assert_eq!(body["items"].as_array().unwrap().len(), 8);
        assert_eq!(body["items"][1]["amount"], 600_000_750);
    }

    #[tokio::test]
    async fn concurrent_batches_merge_into_one_item() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, _) = user(&app, "Ben").await;
        let wg = group(&app, &ben, &[anna_id]).await;
        let id = list(&app, &anna, "WG", Some(wg)).await;
        let (flour, _) = ingredient(&app, &anna, "Weizenmehl Type 405").await;
        let batch = json!([{ "name": "Mehl", "ingredientId": flour, "amount": 500, "unit": "g" }]);
        let (a, b) = tokio::join!(
            add(&app, &anna, id, batch.clone()),
            add(&app, &ben, id, batch.clone())
        );
        assert_eq!(a.0, StatusCode::OK, "{}", a.1);
        assert_eq!(b.0, StatusCode::OK, "{}", b.1);
        let (_, body) = call(&app, &anna, "GET", &format!("/shopping-lists/{id}"), None).await;
        assert_eq!(
            items(&body),
            vec![("Mehl".into(), json!(1000), json!("g"), 0)]
        );
    }

    #[tokio::test]
    async fn checking_editing_and_clearing() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let id = list(&app, &anna, "Einkauf", None).await;
        let (_, body) = add(
            &app,
            &anna,
            id,
            json!([{ "name": "Äpfel", "amount": 1, "unit": "kg" }, { "name": "Brot" }, { "name": "Käse" }]),
        )
        .await;
        let first = body["items"][0]["id"].as_i64().unwrap();
        let third = body["items"][2]["id"].as_i64().unwrap();
        let path = format!("/shopping-lists/{id}/items/{first}");

        // `checked: true` sets, twice is a no-op: same checkedBy/checkedAt, same version.
        let (status, once) = call(
            &app,
            &anna,
            "PATCH",
            &path,
            Some(json!({ "checked": true })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{once}");
        let item = &once["items"][0];
        assert_eq!(item["checked"], true);
        assert_eq!(item["checkedBy"], anna_id);
        assert!(item["checkedAt"].is_string());
        let (_, twice) = call(
            &app,
            &anna,
            "PATCH",
            &path,
            Some(json!({ "checked": true })),
        )
        .await;
        assert_eq!(twice["items"][0]["checkedAt"], item["checkedAt"]);
        assert_eq!(twice["version"], once["version"]);
        let (_, unchecked) = call(
            &app,
            &anna,
            "PATCH",
            &path,
            Some(json!({ "checked": false })),
        )
        .await;
        assert!(unchecked["items"][0]["checkedBy"].is_null());
        assert!(unchecked["items"][0]["checkedAt"].is_null());

        // Name, amount, unit and note; null clears.
        let (_, edited) = call(
            &app,
            &anna,
            "PATCH",
            &path,
            Some(json!({ "name": "Äpfel (sauer)", "amount": 1.5, "unit": "kg", "note": "Boskop" })),
        )
        .await;
        let item = &edited["items"][0];
        assert_eq!(item["name"], "Äpfel (sauer)");
        assert_eq!(item["amount"], 1.5);
        assert_eq!(item["note"], "Boskop");
        let (_, cleared) = call(
            &app,
            &anna,
            "PATCH",
            &path,
            Some(json!({ "amount": null, "unit": null, "note": null })),
        )
        .await;
        let item = &cleared["items"][0];
        assert!(item["amount"].is_null() && item["unit"].is_null() && item["note"].is_null());
        let (status, _) = call(&app, &anna, "PATCH", &path, Some(json!({ "amount": 0 }))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Reordering: the third item first.
        let (_, moved) = call(
            &app,
            &anna,
            "PATCH",
            &format!("/shopping-lists/{id}/items/{third}"),
            Some(json!({ "position": 0 })),
        )
        .await;
        let order: Vec<(String, i64)> = moved["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["name"].as_str().unwrap().to_owned(),
                    i["position"].as_i64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            order,
            vec![
                ("Käse".into(), 0),
                ("Äpfel (sauer)".into(), 1),
                ("Brot".into(), 2)
            ]
        );

        // clear-checked removes only checked items.
        call(
            &app,
            &anna,
            "PATCH",
            &path,
            Some(json!({ "checked": true })),
        )
        .await;
        let (status, after) = call(
            &app,
            &anna,
            "POST",
            &format!("/shopping-lists/{id}/clear-checked"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let names: Vec<&str> = after["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Käse", "Brot"]);

        let (status, _) = call(
            &app,
            &anna,
            "DELETE",
            &format!("/shopping-lists/{id}/items/{third}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    async fn get_with_etag(
        app: &axum::Router,
        token: &str,
        id: i64,
        if_none_match: Option<&str>,
    ) -> (StatusCode, Option<String>, usize) {
        let mut req = Request::builder()
            .uri(format!("/api/v1/shopping-lists/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(tag) = if_none_match {
            req = req.header(header::IF_NONE_MATCH, tag);
        }
        let response = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let tag = response
            .headers()
            .get(header::ETAG)
            .map(|v| v.to_str().unwrap().to_owned());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, tag, body.len())
    }

    #[tokio::test]
    async fn etag_polling() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let id = list(&app, &anna, "Einkauf", None).await;
        let (status, tag, len) = get_with_etag(&app, &anna, id, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(len > 0);
        let tag = tag.unwrap();
        let (status, again, len) = get_with_etag(&app, &anna, id, Some(&tag)).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert_eq!(len, 0);
        assert_eq!(again.as_deref(), Some(tag.as_str()));

        // Every change moves the tag: an item, checking it, renaming the list.
        let (_, body) = add(&app, &anna, id, json!([{ "name": "Brot" }])).await;
        let item = body["items"][0]["id"].as_i64().unwrap();
        let changes = [
            (
                "PATCH",
                format!("/shopping-lists/{id}/items/{item}"),
                Some(json!({ "checked": true })),
            ),
            (
                "PUT",
                format!("/shopping-lists/{id}"),
                Some(json!({ "name": "Neu" })),
            ),
            ("POST", format!("/shopping-lists/{id}/clear-checked"), None),
        ];
        let mut previous = tag;
        let (status, current, _) = get_with_etag(&app, &anna, id, Some(&previous)).await;
        assert_eq!(status, StatusCode::OK, "adding an item");
        previous = current.unwrap();
        for (method, path, body) in changes {
            call(&app, &anna, method, &path, body).await;
            let (status, current, _) = get_with_etag(&app, &anna, id, Some(&previous)).await;
            assert_eq!(status, StatusCode::OK, "{method} {path}");
            previous = current.unwrap();
        }

        // CORS lets the browser read the tag.
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/shopping-lists/{id}"))
                    .header(header::AUTHORIZATION, format!("Bearer {anna}"))
                    .header(header::ORIGIN, "http://localhost:5173")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let exposed = response.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS]
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(exposed.contains("etag"), "{exposed}");
    }

    #[tokio::test]
    async fn sources_access_and_deletion() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let id = list(&app, &anna, "WG", Some(wg)).await;
        let private = recipe(&app, &anna, "Annas Geheimrezept").await;
        let (status, entry) = call(
            &app,
            &anna,
            "POST",
            "/meal-plan/entries",
            Some(json!({ "date": "2026-12-21", "meal": "dinner", "recipeId": private })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{entry}");
        let entry = entry["id"].as_i64().unwrap();
        let (status, body) = add(
            &app,
            &anna,
            id,
            json!([{ "name": "Safran", "recipeId": private, "mealPlanEntryId": entry }]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["items"][0]["sources"][0]["recipeName"],
            "Annas Geheimrezept"
        );
        assert_eq!(body["items"][0]["sources"][0]["mealPlanEntryId"], entry);

        // Ben cannot see the recipe: the source shows without its name.
        let (_, bens) = call(&app, &ben, "GET", &format!("/shopping-lists/{id}"), None).await;
        assert_eq!(
            bens["items"][0]["sources"],
            json!([{ "recipeId": private, "recipeName": null, "mealPlanEntryId": entry,
                     "amount": null, "unit": null }])
        );
        // Ben cannot reference Anna's personal plan entry either.
        let shared = recipe(&app, &ben, "Bens").await;
        let (status, _) = add(
            &app,
            &ben,
            id,
            json!([{ "name": "X", "recipeId": shared, "mealPlanEntryId": entry }]),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Entries can be deleted while sources point at them, also when clearing them
        // leaves equal sources behind: planned twice, added twice and merged into one
        // item with two entry sources, plus the same recipe without an entry.
        let (butter, _) = ingredient(&app, &anna, "Butter").await;
        let mut entries = Vec::new();
        for _ in 0..2 {
            let (_, e) = call(
                &app,
                &anna,
                "POST",
                "/meal-plan/entries",
                Some(json!({ "date": "2026-12-22", "meal": "lunch", "recipeId": private })),
            )
            .await;
            entries.push(e["id"].as_i64().unwrap());
        }
        let butter_line = |e: Option<i64>| {
            json!([{ "name": "Butter", "ingredientId": butter, "amount": 100, "unit": "g",
                     "recipeId": private, "mealPlanEntryId": e }])
        };
        for e in &entries {
            let (status, body) = add(&app, &anna, id, butter_line(Some(*e))).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (status, body) = add(&app, &anna, id, butter_line(None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let merged: Vec<&Value> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["name"] == "Butter")
            .collect();
        assert_eq!(merged.len(), 1, "{body}");
        assert_eq!(merged[0]["amount"], 300.0);
        assert_eq!(merged[0]["sources"].as_array().unwrap().len(), 3);
        for e in entries.iter().chain([&entry]) {
            let (status, body) = call(
                &app,
                &anna,
                "DELETE",
                &format!("/meal-plan/entries/{e}"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        }
        let (_, body) = call(&app, &anna, "GET", &format!("/shopping-lists/{id}"), None).await;
        let shares = [(Value::Null, Value::Null), (json!(300), json!("g"))];
        for (item, (amount, unit)) in body["items"].as_array().unwrap().iter().zip(shares) {
            assert_eq!(
                item["sources"],
                json!([{ "recipeId": private, "recipeName": "Annas Geheimrezept",
                         "mealPlanEntryId": null, "amount": amount, "unit": unit }]),
                "equal sources show once: {item}"
            );
        }

        // Deleting the recipe removes the source, the item stays.
        let (_, before) = call(&app, &anna, "GET", &format!("/shopping-lists/{id}"), None).await;
        let (status, _) = call(&app, &anna, "DELETE", &format!("/recipes/{private}"), None).await;
        assert!(status.is_success());
        let (_, after) = call(&app, &anna, "GET", &format!("/shopping-lists/{id}"), None).await;
        assert_eq!(after["items"][0]["name"], "Safran");
        assert_eq!(after["items"][0]["sources"], json!([]));
        assert_ne!(
            after["version"], before["version"],
            "the cascade bumps the version"
        );
        let _ = anna_id;
    }

    const CATALOG_ORDER: [&str; 18] = foodly_backend::models::shopping::CATEGORIES;

    async fn get(app: &axum::Router, token: &str, id: i64) -> Value {
        let (status, body) = call(app, token, "GET", &format!("/shopping-lists/{id}"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn patch_item(
        app: &axum::Router,
        token: &str,
        list: i64,
        item: &Value,
        body: Value,
    ) -> (StatusCode, Value) {
        let path = format!("/shopping-lists/{list}/items/{}", item["id"]);
        call(app, token, "PATCH", &path, Some(body)).await
    }

    async fn put_order(
        app: &axum::Router,
        token: &str,
        list: i64,
        body: Value,
    ) -> (StatusCode, Value) {
        let path = format!("/shopping-lists/{list}/category-order");
        call(app, token, "PUT", &path, Some(body)).await
    }

    /// `(name, category, defaultCategory)` per item.
    fn categories(list: &Value) -> Vec<(&str, &str, &str)> {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["name"].as_str().unwrap(),
                    i["category"].as_str().unwrap(),
                    i["defaultCategory"].as_str().unwrap(),
                )
            })
            .collect()
    }

    /// Foodly-FE #856.
    #[tokio::test]
    async fn category_order_per_list() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let id = list(&app, &anna, "Einkauf", None).await;
        let other = list(&app, &anna, "Drogerie", None).await;
        assert_eq!(
            get(&app, &anna, id).await["categoryOrder"],
            json!(CATALOG_ORDER)
        );

        let mut order = CATALOG_ORDER.to_vec();
        order.reverse();
        let (status, body) = put_order(&app, &anna, id, json!({ "order": order })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["categoryOrder"], json!(order));
        let version = body["version"].clone();
        let (_, body) = put_order(&app, &anna, id, json!({ "order": order })).await;
        assert_eq!(body["version"], version, "the same order again");

        // Every answer with the list carries it.
        let (_, body) = add(&app, &anna, id, json!([{ "name": "Brot" }])).await;
        assert_eq!(body["categoryOrder"], json!(order));
        let (_, body) = patch_item(
            &app,
            &anna,
            id,
            &body["items"][0],
            json!({ "checked": true }),
        )
        .await;
        assert_eq!(body["categoryOrder"], json!(order));
        for (method, path, body) in [
            ("POST", format!("/shopping-lists/{id}/clear-checked"), None),
            (
                "PUT",
                format!("/shopping-lists/{id}"),
                Some(json!({ "name": "Neu" })),
            ),
            ("GET", format!("/shopping-lists/{id}"), None),
        ] {
            let (_, body) = call(&app, &anna, method, &path, body).await;
            assert_eq!(body["categoryOrder"], json!(order), "{method} {path}");
        }
        assert_eq!(
            get(&app, &anna, other).await["categoryOrder"],
            json!(CATALOG_ORDER)
        );

        // Missing, doubled, unknown, no field at all: 422, nothing stored.
        let mut doubled = order.clone();
        doubled[1] = doubled[0];
        let mut unknown = order.clone();
        unknown[0] = "drogerie";
        let mut longer = order.clone();
        longer.push("obst");
        for bad in [
            json!({ "order": order[1..] }),
            json!({ "order": doubled }),
            json!({ "order": unknown }),
            json!({ "order": longer }),
            json!({ "order": [] }),
            json!({}),
        ] {
            let (status, body) = put_order(&app, &anna, id, bad.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        }
        assert_eq!(get(&app, &anna, id).await["categoryOrder"], json!(order));

        // An order from before a category was added gets it at the end; one the catalog dropped goes.
        exec_sql(
            &state,
            &format!(
                "UPDATE shopping_lists SET category_order = ARRAY['sonstiges', 'abgeschafft', 'obst'] WHERE id = {id}"
            ),
        )
        .await;
        let body = get(&app, &anna, id).await;
        let read = body["categoryOrder"].as_array().unwrap();
        assert_eq!(read.len(), 18);
        assert_eq!(
            read[..3],
            [json!("sonstiges"), json!("obst"), json!("gemuese")]
        );

        let (_, body) = put_order(&app, &anna, id, json!({ "order": null })).await;
        assert_eq!(body["categoryOrder"], json!(CATALOG_ORDER));
        // Already the default: neither resetting again nor sending it changes anything.
        for order in [Value::Null, json!(CATALOG_ORDER)] {
            let (_, again) = put_order(&app, &anna, id, json!({ "order": order })).await;
            assert_eq!(again["version"], body["version"]);
        }
    }

    #[tokio::test]
    async fn category_per_ingredient_and_list() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let id = list(&app, &anna, "Einkauf", None).await;
        let other = list(&app, &anna, "Andere", None).await;
        let (butter, dairy) = ingredient(&app, &anna, "Butter").await;
        let batch = json!([
            { "name": "Butter", "ingredientId": butter, "amount": 200, "unit": "g" },
            { "name": "Butter", "ingredientId": butter, "amount": 1 },
            { "name": "Sojadrink" },
            { "name": "sojadrink" },
            { "name": "Ökobrot" }
        ]);
        add(&app, &anna, other, batch.clone()).await;
        let (_, body) = add(&app, &anna, id, batch).await;
        // One of them checked: the choice reaches it, too.
        let (_, body) = patch_item(
            &app,
            &anna,
            id,
            &body["items"][1],
            json!({ "checked": true }),
        )
        .await;
        let list_items = body["items"].clone();

        let (status, body) = patch_item(
            &app,
            &anna,
            id,
            &list_items[0],
            json!({ "category": "backzutaten" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let version = body["version"].clone();
        let (_, body) = patch_item(
            &app,
            &anna,
            id,
            &list_items[3],
            json!({ "category": "getraenke" }),
        )
        .await;
        assert_ne!(body["version"], version);
        let chosen = vec![
            ("Butter", "backzutaten", dairy.as_str()),
            ("Butter", "backzutaten", dairy.as_str()),
            ("Sojadrink", "getraenke", "sonstiges"),
            ("sojadrink", "getraenke", "sonstiges"),
            ("Ökobrot", "sonstiges", "sonstiges"),
        ];
        assert_eq!(categories(&body), chosen);
        let version = body["version"].clone();
        let (_, body) = patch_item(
            &app,
            &anna,
            id,
            &list_items[2],
            json!({ "category": "getraenke" }),
        )
        .await;
        assert_eq!(body["version"], version, "the same choice again");
        assert_eq!(
            categories(&get(&app, &anna, other).await)[0],
            ("Butter", dairy.as_str(), dairy.as_str()),
            "another list keeps its category"
        );

        let (status, _) = patch_item(
            &app,
            &anna,
            id,
            &list_items[0],
            json!({ "category": "drogerie", "name": "Nein" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(categories(&get(&app, &anna, id).await), chosen);

        // Remembered after deleting and clearing, for any spelling and from a recipe.
        for item in list_items.as_array().unwrap() {
            patch_item(&app, &anna, id, item, json!({ "checked": true })).await;
        }
        let clear = format!("/shopping-lists/{id}/clear-checked");
        let (_, body) = call(&app, &anna, "POST", &clear, None).await;
        assert_eq!(body["items"], json!([]));
        let cake = recipe(&app, &anna, "Kuchen").await;
        let (_, body) = add(
            &app,
            &anna,
            id,
            json!([
                { "name": "Butter", "ingredientId": butter, "amount": 1, "recipeId": cake },
                { "name": "SOJADRINK" },
                { "name": "ökobrot" }
            ]),
        )
        .await;
        assert_eq!(
            categories(&body),
            vec![
                ("Butter", "backzutaten", dairy.as_str()),
                ("SOJADRINK", "getraenke", "sonstiges"),
                ("ökobrot", "sonstiges", "sonstiges"),
            ]
        );
        // Lower-casing covers umlauts, whatever the database's locale.
        patch_item(
            &app,
            &anna,
            id,
            &body["items"][2],
            json!({ "category": "brot_backwaren" }),
        )
        .await;
        let (_, body) = add(&app, &anna, id, json!([{ "name": "ÖKOBROT" }])).await;
        assert_eq!(categories(&body)[3].1, "brot_backwaren");
    }

    #[tokio::test]
    async fn resetting_and_renaming_categories() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let id = list(&app, &anna, "Einkauf", None).await;
        let (butter, dairy) = ingredient(&app, &anna, "Butter").await;
        let batch = json!([
            { "name": "Butter", "ingredientId": butter },
            { "name": "Kerzen" }
        ]);
        let (_, body) = add(&app, &anna, id, batch.clone()).await;
        let (butter_item, candles) = (body["items"][0].clone(), body["items"][1].clone());

        // `null` and the default itself both forget the choice.
        for reset in [json!(null), json!("default")] {
            for (item, default) in [(&butter_item, dairy.as_str()), (&candles, "sonstiges")] {
                patch_item(&app, &anna, id, item, json!({ "category": "obst" })).await;
                let reset = if reset.is_null() {
                    Value::Null
                } else {
                    json!(default)
                };
                let (status, _) =
                    patch_item(&app, &anna, id, item, json!({ "category": reset })).await;
                assert_eq!(status, StatusCode::OK);
            }
            let body = get(&app, &anna, id).await;
            assert_eq!(
                categories(&body),
                vec![
                    ("Butter", dairy.as_str(), dairy.as_str()),
                    ("Kerzen", "sonstiges", "sonstiges"),
                ]
            );
            let mut conn = state.pool.get().await.unwrap();
            conn.batch_execute(
                "DO $$ BEGIN ASSERT NOT EXISTS (SELECT 1 FROM shopping_list_item_categories); END $$",
            )
            .await
            .unwrap();
        }

        // Renaming alone keeps the category; the old name keeps its choice.
        patch_item(&app, &anna, id, &candles, json!({ "category": "obst" })).await;
        let (_, body) =
            patch_item(&app, &anna, id, &candles, json!({ "name": "Teelichter" })).await;
        assert_eq!(categories(&body)[1], ("Teelichter", "obst", "sonstiges"));
        let (_, body) = add(
            &app,
            &anna,
            id,
            json!([{ "name": "Teelichter" }, { "name": "Kerzen" }]),
        )
        .await;
        assert_eq!(categories(&body)[2].1, "sonstiges");
        assert_eq!(categories(&body)[3].1, "obst");

        // Both at once: remembered for the new name.
        let (_, body) = patch_item(
            &app,
            &anna,
            id,
            &candles,
            json!({ "name": "Servietten", "category": "gewuerze" }),
        )
        .await;
        assert_eq!(
            categories(&body)[1],
            ("Servietten", "gewuerze", "sonstiges")
        );
        assert_eq!(
            categories(&body)[2].1,
            "sonstiges",
            "the old name is untouched"
        );
        let (_, body) = add(&app, &anna, id, json!([{ "name": "servietten" }])).await;
        assert_eq!(categories(&body)[4].1, "gewuerze");

        // Resetting again changes nothing.
        patch_item(&app, &anna, id, &butter_item, json!({ "category": null })).await;
        assert_eq!(get(&app, &anna, id).await["version"], body["version"]);

        // A catalog change shows as the new default and moves the version.
        let version = body["version"].clone();
        exec_sql(
            &state,
            &format!("UPDATE ingredients SET category = 'fisch' WHERE id = {butter}"),
        )
        .await;
        let body = get(&app, &anna, id).await;
        assert_ne!(body["version"], version);
        assert_eq!(categories(&body)[0], ("Butter", dairy.as_str(), "fisch"));
        let (_, body) =
            patch_item(&app, &anna, id, &butter_item, json!({ "category": null })).await;
        assert_eq!(categories(&body)[0], ("Butter", "fisch", "fisch"));
    }

    /// A catalog ingredient and free text of the same name are two things.
    #[tokio::test]
    async fn categories_of_ingredient_and_free_text() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let id = list(&app, &anna, "Einkauf", None).await;
        let (butter, dairy) = ingredient(&app, &anna, "Butter").await;
        let batch = json!([{ "name": "Butter", "ingredientId": butter }, { "name": "Butter" }]);
        let (_, body) = add(&app, &anna, id, batch).await;
        let (_, body) = patch_item(
            &app,
            &anna,
            id,
            &body["items"][1],
            json!({ "category": "obst" }),
        )
        .await;
        assert_eq!(categories(&body)[0].1, dairy);
        let (_, body) = patch_item(
            &app,
            &anna,
            id,
            &body["items"][0],
            json!({ "category": "fisch" }),
        )
        .await;
        assert_eq!(categories(&body)[1].1, "obst");

        // Settings survive a restart unchanged.
        let mut order = CATALOG_ORDER.to_vec();
        order.reverse();
        let (_, before) = put_order(&app, &anna, id, json!({ "order": order })).await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        assert_eq!(get(&app, &anna, id).await, before);
        let (_, body) = add(
            &app,
            &anna,
            id,
            json!([{ "name": "Butter", "ingredientId": butter, "amount": 1 }]),
        )
        .await;
        assert_eq!(categories(&body)[2].1, "fisch");

        // The ingredient goes: its items stay as free text where they are.
        exec_sql(
            &state,
            &format!("DELETE FROM ingredients WHERE id = {butter}"),
        )
        .await;
        assert_eq!(
            categories(&get(&app, &anna, id).await),
            vec![
                ("Butter", "fisch", "sonstiges"),
                ("Butter", "obst", "sonstiges"),
                ("Butter", "fisch", "sonstiges"),
            ]
        );
    }

    #[tokio::test]
    async fn categories_permissions_and_etag() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let id = list(&app, &anna, "WG", Some(wg)).await;
        let (_, body) = add(&app, &anna, id, json!([{ "name": "Brot" }])).await;
        let item = body["items"][0].clone();
        let mut order = CATALOG_ORDER.to_vec();
        order.swap(0, 17);

        let category = json!({ "category": "brot_backwaren" });
        let (status, _) = put_order(&app, &carl, id, json!({ "order": order })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = patch_item(&app, &carl, id, &item, category.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (_, tag, _) = get_with_etag(&app, &anna, id, None).await;
        let (status, _) = put_order(&app, &ben, id, json!({ "order": order })).await;
        assert_eq!(status, StatusCode::OK);
        let (status, tag, _) = get_with_etag(&app, &anna, id, tag.as_deref()).await;
        assert_eq!(status, StatusCode::OK, "the order moved the tag");
        let (status, _) = patch_item(&app, &ben, id, &item, category).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = get_with_etag(&app, &anna, id, tag.as_deref()).await;
        assert_eq!(status, StatusCode::OK, "the category moved the tag");
        let body = get(&app, &anna, id).await;
        assert_eq!(body["categoryOrder"], json!(order));
        assert_eq!(categories(&body)[0].1, "brot_backwaren");
    }

    /// Lists from before migration 034, and the category lists that must be the same everywhere.
    #[tokio::test]
    async fn categories_migration() {
        use diesel_async::RunQueryDsl;

        #[derive(diesel::QueryableByName)]
        struct Check {
            #[diesel(sql_type = diesel::sql_types::Text)]
            def: String,
        }

        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let id = list(&app, &anna, "Einkauf", None).await;
        let (butter, _) = ingredient(&app, &anna, "Butter").await;
        add(
            &app,
            &anna,
            id,
            json!([{ "name": "Butter", "ingredientId": butter }, { "name": "Brot" }]),
        )
        .await;
        // Not the catalog's category any more: must survive.
        exec_sql(
            &state,
            "DROP TABLE shopping_list_item_categories;
             ALTER TABLE shopping_lists DROP COLUMN category_order;
             UPDATE shopping_list_items SET category = 'obst' WHERE name = 'Butter'",
        )
        .await;
        let mut seen = None;
        for _ in 0..2 {
            foodly_backend::db::run_migrations(&state.pool)
                .await
                .unwrap();
            let body = get(&app, &anna, id).await;
            assert_eq!(body["categoryOrder"], json!(CATALOG_ORDER));
            assert_eq!(categories(&body)[0].1, "obst");
            assert_eq!(categories(&body)[1].1, "sonstiges");
            assert_eq!(*seen.get_or_insert_with(|| body.clone()), body);
        }

        let mut conn = state.pool.get().await.unwrap();
        let checks: Vec<Check> = diesel::sql_query(
            "SELECT pg_get_constraintdef(oid) AS def FROM pg_constraint
             WHERE conname IN ('ingredients_category_check', 'shopping_list_items_category_check',
                               'shopping_list_item_categories_category_check')",
        )
        .load(&mut conn)
        .await
        .unwrap();
        assert_eq!(checks.len(), 3);
        for Check { def } in checks {
            let names: Vec<&str> = def.split('\'').skip(1).step_by(2).collect();
            assert_eq!(names, CATALOG_ORDER, "{def}");
        }
    }

    async fn remove_recipe(
        app: &axum::Router,
        token: &str,
        list: i64,
        recipe: i64,
    ) -> (StatusCode, Value) {
        let path = format!("/shopping-lists/{list}/recipes/{recipe}");
        call(app, token, "DELETE", &path, None).await
    }

    /// `(recipeId, amount, unit)` per source of an item.
    fn shares(item: &Value) -> Vec<(i64, Value, Value)> {
        item["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["recipeId"].as_i64().unwrap(),
                    s["amount"].clone(),
                    s["unit"].clone(),
                )
            })
            .collect()
    }

    /// A list of Anna's and the catalog id of butter.
    async fn butter_setup() -> (AppState, axum::Router, String, i64, i64) {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, _) = user(&app, "Anna").await;
        let id = list(&app, &anna, "Einkauf", None).await;
        let (butter, _) = ingredient(&app, &anna, "Butter").await;
        (state, app, anna, id, butter)
    }

    fn line(
        ingredient: i64,
        amount: Option<f64>,
        unit: Option<&str>,
        recipe: Option<i64>,
    ) -> Value {
        json!({ "name": "Butter", "ingredientId": ingredient, "amount": amount, "unit": unit,
                "recipeId": recipe })
    }

    /// Foodly-FE #886: each source keeps what it brought along.
    #[tokio::test]
    async fn removing_a_recipe_subtracts_its_share() {
        let (_, app, anna, id, butter) = butter_setup().await;
        let a = recipe(&app, &anna, "A").await;
        let b = recipe(&app, &anna, "B").await;
        let (flour, _) = ingredient(&app, &anna, "Weizenmehl Type 405").await;
        let g = |amount: f64, recipe| line(butter, Some(amount), Some("g"), recipe);

        let batch = json!([
            g(200.0, Some(a)),
            line(butter, Some(0.3), Some("kg"), Some(b)),
            { "name": "Kerzen", "amount": 2 }
        ]);
        let (_, body) = add(&app, &anna, id, batch).await;
        assert_eq!(
            items(&body)[0],
            ("Butter".into(), json!(500), json!("g"), 2)
        );
        assert_eq!(
            shares(&body["items"][0]),
            vec![(a, json!(200), json!("g")), (b, json!(0.3), json!("kg"))]
        );
        assert_eq!(body["items"][0]["manual"], false);
        assert_eq!(body["items"][1]["manual"], true);
        let (status, body) = remove_recipe(&app, &anna, id, a).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            items(&body)[0],
            ("Butter".into(), json!(300), json!("g"), 1)
        );
        assert_eq!(
            shares(&body["items"][0]),
            vec![(b, json!(0.3), json!("kg"))]
        );

        // Not on the list (any more): nothing changes.
        for unknown in [a, 999_999] {
            let (status, _) = remove_recipe(&app, &anna, id, unknown).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        assert_eq!(get(&app, &anna, id).await["version"], body["version"]);

        // Added twice: one source with the sum. Its only recipe takes the item along, also checked.
        let (_, body) = add(&app, &anna, id, json!([g(50.0, Some(b))])).await;
        assert_eq!(shares(&body["items"][0]), vec![(b, json!(350), json!("g"))]);
        patch_item(
            &app,
            &anna,
            id,
            &body["items"][0],
            json!({ "checked": true }),
        )
        .await;
        let (_, body) = add(&app, &anna, id, json!([g(10.0, Some(b))])).await;
        assert_eq!(body["items"].as_array().unwrap().len(), 3);
        let (_, body) = remove_recipe(&app, &anna, id, b).await;
        assert_eq!(
            items(&body),
            vec![("Kerzen".into(), json!(2), Value::Null, 0)]
        );

        // By hand first or last: that part stays.
        for order in [[None, Some(a)], [Some(a), None]] {
            let batch = order.map(|r| g(if r.is_some() { 200.0 } else { 100.0 }, r));
            let (_, body) = add(&app, &anna, id, json!(batch)).await;
            assert_eq!(body["items"][1]["amount"], 300);
            assert_eq!(body["items"][1]["manual"], true);
            let (_, body) = remove_recipe(&app, &anna, id, a).await;
            assert_eq!(
                items(&body)[1],
                ("Butter".into(), json!(100), json!("g"), 0)
            );
            let path = format!("/shopping-lists/{id}/items/{}", body["items"][1]["id"]);
            call(&app, &anna, "DELETE", &path, None).await;
        }
        let batch = json!([
            line(butter, None, None, None),
            line(butter, None, None, Some(a))
        ]);
        add(&app, &anna, id, batch).await;
        let (_, body) = remove_recipe(&app, &anna, id, a).await;
        assert_eq!(
            items(&body)[1],
            ("Butter".into(), Value::Null, Value::Null, 0)
        );

        // More decimals than an item stores: exactly what was added comes off again.
        let batch = json!([
            g(500.0, None),
            line(butter, Some(1.0 / 3.0), Some("kg"), Some(a))
        ]);
        let (_, body) = add(&app, &anna, id, batch).await;
        assert_eq!(body["items"][2]["amount"], 833.333);
        assert_eq!(
            shares(&body["items"][2]),
            vec![(a, json!(0.333), json!("kg"))]
        );
        let (_, body) = remove_recipe(&app, &anna, id, a).await;
        assert_eq!(body["items"][2]["amount"], 500);
        let batch = json!([
            { "name": "Mehl", "ingredientId": flour, "amount": 1, "unit": "kg" },
            { "name": "Mehl", "ingredientId": flour, "amount": 0.0625, "unit": "kg", "recipeId": a }
        ]);
        let (_, body) = add(&app, &anna, id, batch).await;
        assert_eq!(body["items"][3]["amount"], 1.063);
        let (_, body) = remove_recipe(&app, &anna, id, a).await;
        assert_eq!(body["items"][3]["amount"], 1);
    }

    /// The amount was edited by hand, so the shares no longer add up to it.
    #[tokio::test]
    async fn removing_a_recipe_after_editing() {
        let (_, app, anna, id, butter) = butter_setup().await;
        let a = recipe(&app, &anna, "A").await;
        let b = recipe(&app, &anna, "B").await;
        let g = |amount: f64, recipe| line(butter, Some(amount), Some("g"), recipe);
        let only_a = json!([g(200.0, Some(a))]);
        let both = json!([g(200.0, Some(a)), g(300.0, Some(b))]);
        let and_hand = json!([g(200.0, Some(a)), g(100.0, None)]);
        for (batch, edit, left) in [
            (&only_a, json!({ "amount": 900 }), None),
            (
                &both,
                json!({ "amount": 450 }),
                Some((json!(250), json!("g"))),
            ),
            // Less than A's share: what B needs.
            (
                &both,
                json!({ "amount": 150 }),
                Some((json!(300), json!("g"))),
            ),
            (
                &and_hand,
                json!({ "amount": 250 }),
                Some((json!(50), json!("g"))),
            ),
            (&and_hand, json!({ "amount": 200 }), None),
            (
                &both,
                json!({ "amount": 2, "unit": "Stück" }),
                Some((json!(2), json!("Stück"))),
            ),
            (
                &both,
                json!({ "amount": null }),
                Some((Value::Null, json!("g"))),
            ),
        ] {
            let (_, body) = add(&app, &anna, id, batch.clone()).await;
            let before = shares(&body["items"][0]);
            let (_, body) = patch_item(&app, &anna, id, &body["items"][0], edit.clone()).await;
            assert_eq!(
                shares(&body["items"][0]),
                before,
                "editing leaves the shares"
            );
            let version = body["version"].clone();
            let (status, body) = remove_recipe(&app, &anna, id, a).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_ne!(body["version"], version, "also if only the source goes");
            let now = body["items"].get(0);
            let now = now.map(|i| (i["amount"].clone(), i["unit"].clone()));
            assert_eq!(now, left, "{batch} {edit}");
            if let Some(item) = body["items"].get(0) {
                let path = format!("/shopping-lists/{id}/items/{}", item["id"]);
                call(&app, &anna, "DELETE", &path, None).await;
            }
        }
    }

    /// A recipe deleted in the app leaves nothing by hand behind: the last recipe takes the whole item along.
    #[tokio::test]
    async fn removing_the_last_recipe_after_another_was_deleted() {
        let (_, app, anna, id, butter) = butter_setup().await;
        let a = recipe(&app, &anna, "A").await;
        let b = recipe(&app, &anna, "B").await;
        let batch = json!([
            line(butter, Some(200.0), Some("g"), Some(a)),
            line(butter, Some(300.0), Some("g"), Some(b))
        ]);
        add(&app, &anna, id, batch).await;
        call(&app, &anna, "DELETE", &format!("/recipes/{a}"), None).await;
        let body = get(&app, &anna, id).await;
        assert_eq!(
            items(&body),
            vec![("Butter".into(), json!(500), json!("g"), 1)]
        );
        let (status, body) = remove_recipe(&app, &anna, id, b).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"], json!([]));
    }

    /// All plan entries go at once, a member needs no access to the recipe, outsiders get 404.
    #[tokio::test]
    async fn removing_a_planned_recipe_from_a_group_list() {
        let (_, app, anna, own, butter) = butter_setup().await;
        let (ben, ben_id) = user(&app, "Ben").await;
        let (carl, _) = user(&app, "Carl").await;
        let wg = group(&app, &anna, &[ben_id]).await;
        let id = list(&app, &anna, "WG", Some(wg)).await;
        let private = recipe(&app, &anna, "Geheim").await;
        let mut entries = Vec::new();
        for day in ["2026-12-21", "2026-12-22", "2026-12-23", "2026-12-24"] {
            let body = json!({ "date": day, "meal": "dinner", "recipeId": private });
            let (_, entry) = call(&app, &anna, "POST", "/meal-plan/entries", Some(body)).await;
            entries.push(entry["id"].clone());
            let mut item = line(butter, Some(100.0), Some("g"), Some(private));
            item["mealPlanEntryId"] = entry["id"].clone();
            add(&app, &anna, id, json!([item])).await;
        }
        let (_, body) = add(
            &app,
            &ben,
            id,
            json!([line(butter, Some(5.0), Some("g"), None)]),
        )
        .await;
        assert_eq!(
            items(&body),
            vec![("Butter".into(), json!(405), json!("g"), 4)]
        );
        // Two sources that lost their entry and one added without: a single one with the sum.
        for entry in &entries[..2] {
            let path = format!("/meal-plan/entries/{entry}");
            call(&app, &anna, "DELETE", &path, None).await;
        }
        let more = json!([line(butter, Some(100.0), Some("g"), Some(private))]);
        let (_, body) = add(&app, &anna, id, more).await;
        let g = |amount: i64| (private, json!(amount), json!("g"));
        assert_eq!(shares(&body["items"][0]), vec![g(300), g(100), g(100)]);
        // A checked item loses its share like an open one.
        patch_item(
            &app,
            &anna,
            id,
            &body["items"][0],
            json!({ "checked": true }),
        )
        .await;

        let (_, tag, _) = get_with_etag(&app, &ben, id, None).await;
        let (status, _) = remove_recipe(&app, &carl, id, private).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = remove_recipe(&app, &ben, own, private).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = get_with_etag(&app, &ben, id, tag.as_deref()).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        let (status, body) = remove_recipe(&app, &ben, id, private).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            items(&body),
            vec![("Butter".into(), json!(5), json!("g"), 0)]
        );
        let (status, _, _) = get_with_etag(&app, &ben, id, tag.as_deref()).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// Sources from before migration 035 have no share, items without sources count as added by hand.
    #[tokio::test]
    async fn shares_migration() {
        let (state, app, anna, id, butter) = butter_setup().await;
        let a = recipe(&app, &anna, "A").await;
        let b = recipe(&app, &anna, "B").await;
        let (milk, _) = ingredient(&app, &anna, "Milch").await;
        let batch = json!([
            line(butter, Some(200.0), Some("g"), Some(a)),
            line(butter, Some(300.0), Some("g"), Some(b)),
            line(milk, Some(1.0), Some("l"), Some(a)),
            { "name": "Kerzen" }
        ]);
        add(&app, &anna, id, batch).await;
        exec_sql(
            &state,
            "ALTER TABLE shopping_list_items DROP COLUMN manual;
             ALTER TABLE shopping_list_item_sources DROP COLUMN amount, DROP COLUMN unit",
        )
        .await;
        let mut seen = None;
        for _ in 0..2 {
            foodly_backend::db::run_migrations(&state.pool)
                .await
                .unwrap();
            let body = get(&app, &anna, id).await;
            let manual: Vec<&Value> = body["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| &i["manual"])
                .collect();
            assert_eq!(manual, [false, false, true]);
            assert_eq!(*seen.get_or_insert_with(|| body.clone()), body);
        }

        // An unknown share stays unknown when more is added; removing keeps the amount.
        let more = json!([line(butter, Some(50.0), Some("g"), Some(a))]);
        let (_, body) = add(&app, &anna, id, more).await;
        assert_eq!(
            shares(&body["items"][0]),
            vec![(a, Value::Null, Value::Null), (b, Value::Null, Value::Null)]
        );
        let (status, body) = remove_recipe(&app, &anna, id, a).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            items(&body),
            vec![
                ("Butter".into(), json!(550), json!("g"), 1),
                ("Kerzen".into(), Value::Null, Value::Null, 0),
            ]
        );

        // A deleted recipe leaves its items without sources; the next start does not make them manual.
        call(&app, &anna, "DELETE", &format!("/recipes/{b}"), None).await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        let body = get(&app, &anna, id).await;
        assert_eq!(body["items"][0]["sources"], json!([]));
        assert_eq!(body["items"][0]["manual"], false);
    }

    #[tokio::test]
    async fn migration_constraints_and_rerun() {
        let state = test_state().await;
        let app = app(state.clone());
        let (anna, anna_id) = user(&app, "Anna").await;
        let id = list(&app, &anna, "Einkauf", None).await;
        add(&app, &anna, id, json!([{ "name": "Brot", "amount": 2 }])).await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        let (_, body) = call(&app, &anna, "GET", &format!("/shopping-lists/{id}"), None).await;
        assert_eq!(
            items(&body),
            vec![("Brot".into(), json!(2), Value::Null, 0)]
        );

        let mut conn = state.pool.get().await.unwrap();
        for sql in [
            "INSERT INTO shopping_lists (name) VALUES ('Niemandes')".to_string(),
            format!("INSERT INTO shopping_lists (user_id, name) VALUES ({anna_id}, '')"),
            format!(
                "INSERT INTO shopping_lists (user_id, name) VALUES ({anna_id}, '{}')",
                "x".repeat(61)
            ),
            format!(
                "INSERT INTO shopping_list_items (list_id, position, name, category) \
                 VALUES ({id}, 9, 'X', 'unbekannt')"
            ),
        ] {
            assert!(conn.batch_execute(&sql).await.is_err(), "accepted {sql}");
        }
        conn.batch_execute(&format!(
            "INSERT INTO shopping_list_items (list_id, position, name, category) \
             VALUES ({id}, 9, 'X', 'gemuese')"
        ))
        .await
        .unwrap();
    }
}

/// Foodly-FE #762: tag tokens (`{Tag}`, `{!Tag}`) in recipe texts follow the stored tag ids, once
/// for existing texts (030) and on every save.
mod tag_tokens {
    use super::*;

    async fn sync_version(app: &axum::Router, token: &str, id: i64) -> i64 {
        let (_, json) =
            send_json(app, "GET", "/api/v1/recipes/sync-state", Some(token), None).await;
        json["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()["syncVersion"]
            .as_i64()
            .unwrap()
    }

    async fn rerun_030(state: &AppState) {
        exec_sql(
            state,
            "DELETE FROM data_migrations WHERE name = '030_tag_tokens'",
        )
        .await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
    }

    fn recipe_body(step: &str, tags: &[&str]) -> Value {
        serde_json::json!({
            "name": "R", "tags": tags, "source": null, "time": null,
            "workMinutes": null, "overallMinutes": null, "sizeNumber": null,
            "sizeText": null, "notes": [], "mainImage": null, "images": [],
            "sections": [{
                "name": null,
                "ingredients": [{"ingredient": null, "text": "Mehl", "amount": "200",
                                 "amountPrefix": null, "unit": "g"}],
                "steps": [step]
            }]
        })
    }

    async fn get_note(app: &axum::Router, token: &str, id: i64) -> Value {
        send_json(
            app,
            "GET",
            &format!("/api/v1/recipes/{id}/notes/me"),
            Some(token),
            None,
        )
        .await
        .1["text"]
            .clone()
    }

    /// 030 on texts written before it: old spellings in title, step, ingredient, `notes[]` and
    /// the personal note become the stored ids, the recipe's sync version moves (`updatedAt`
    /// does not), an untouched recipe keeps its version, and a second run changes nothing.
    #[tokio::test]
    async fn migration_030_rewrites_existing_tokens() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let mut ids = Vec::new();
        for _ in 0..3 {
            let (status, json) = send_json(
                &app,
                "POST",
                "/api/v1/recipes",
                Some(&token),
                Some(recipe_body("Rühren", &[])),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{json}");
            ids.push(json["id"].as_i64().unwrap());
        }
        let [old, clean, child] = ids[..] else {
            unreachable!()
        };
        exec_sql(
            &state,
            &format!(
                "INSERT INTO tags (id) VALUES ('Eigene kreation'), ('Wip'); \
                 UPDATE recipes SET name = 'Kuchen {{Eigene Kreation}}', \
                     notes = ARRAY['Siehe {{!WIP}}', 'ohne', '{{Gibtsnicht}}'], \
                     size_text = '{{WIP}}', \
                     size_note = '1 {{eigene kreation}}' WHERE id = {old}; \
                 UPDATE sections SET name = 'Teig {{wip}}' WHERE recipe_id = {old}; \
                 UPDATE steps SET text = 'Backen {{eigene  kreation}} und {{wip}}' \
                     WHERE section_id IN (SELECT id FROM sections WHERE recipe_id = {old}); \
                 UPDATE recipe_ingredients SET text = 'Mehl {{WIP}}', unit = '{{!eigene kreation}}', \
                     amount = '{{wip}}', amount_prefix = 'ca. {{WIP}}' \
                     WHERE section_id IN (SELECT id FROM sections WHERE recipe_id = {old}); \
                 UPDATE steps SET text = 'Nur {{wip}}' \
                     WHERE section_id IN (SELECT id FROM sections WHERE recipe_id = {child}); \
                 UPDATE recipes SET name = 'Schon richtig {{Wip}}', notes = ARRAY['{{x}}'] \
                     WHERE id = {clean};"
            ),
        )
        .await;
        let (status, _) = send_json(
            &app,
            "PUT",
            &format!("/api/v1/recipes/{old}/notes/me"),
            Some(&token),
            Some(serde_json::json!({"text": "Notiz"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        exec_sql(
            &state,
            &format!("UPDATE recipe_notes SET text = 'Mit {{wip}}' WHERE recipe_id = {old}"),
        )
        .await;
        let old_version = sync_version(&app, &token, old).await;
        let child_version = sync_version(&app, &token, child).await;
        let clean_version = sync_version(&app, &token, clean).await;
        let old_updated_at = get_recipe_json(&app, &token, old).await["updatedAt"].clone();

        rerun_030(&state).await;

        let json = get_recipe_json(&app, &token, old).await;
        assert_eq!(json["name"], "Kuchen {Eigene kreation}");
        assert_eq!(
            json["notes"],
            serde_json::json!(["Siehe {!Wip}", "ohne", "{Gibtsnicht}"])
        );
        assert_eq!(
            json["sections"][0]["steps"],
            serde_json::json!(["Backen {Eigene kreation} und {Wip}"])
        );
        assert_eq!(json["sizeText"], "{Wip}");
        assert_eq!(json["sizeNote"], "1 {Eigene kreation}");
        assert_eq!(json["sections"][0]["name"], "Teig {Wip}");
        let line = &json["sections"][0]["ingredients"][0];
        assert_eq!(line["text"], "Mehl {Wip}");
        assert_eq!(line["unit"], "{!Eigene kreation}");
        assert_eq!(line["amount"], "{Wip}");
        assert_eq!(line["amountPrefix"], "ca. {Wip}");
        // Only a step changed: the statement trigger bumps the recipe.
        let child_json = get_recipe_json(&app, &token, child).await;
        assert_eq!(
            child_json["sections"][0]["steps"],
            serde_json::json!(["Nur {Wip}"])
        );
        let child_bumped = sync_version(&app, &token, child).await;
        assert!(child_bumped > child_version);
        assert_eq!(json["updatedAt"], old_updated_at);
        assert_eq!(get_note(&app, &token, old).await, "Mit {Wip}");
        let bumped = sync_version(&app, &token, old).await;
        assert!(bumped > old_version);
        assert_eq!(sync_version(&app, &token, clean).await, clean_version);
        assert_eq!(
            get_recipe_json(&app, &token, clean).await["name"],
            "Schon richtig {Wip}"
        );

        // The claim holds on a normal start, and a forced rerun finds nothing left to change.
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        rerun_030(&state).await;
        assert_eq!(sync_version(&app, &token, old).await, bumped);
        assert_eq!(sync_version(&app, &token, clean).await, clean_version);
        assert_eq!(get_recipe_json(&app, &token, old).await, json);
        assert_eq!(sync_version(&app, &token, child).await, child_bumped);
    }

    /// Saves store tokens in the stored spelling, also for a tag the same save creates; the
    /// personal note too.
    #[tokio::test]
    async fn saves_rewrite_tokens() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        exec_sql(&state, "INSERT INTO tags (id) VALUES ('Eigene kreation')").await;

        let (status, json) = send_json(
            &app,
            "POST",
            "/api/v1/recipes",
            Some(&token),
            Some(recipe_body("{EIGENE kreation}", &[])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(
            json["sections"][0]["steps"],
            serde_json::json!(["{Eigene kreation}"])
        );
        let id = json["id"].as_i64().unwrap();

        let (status, json) = send_json(
            &app,
            "PUT",
            &format!("/api/v1/recipes/{id}"),
            Some(&token),
            Some(recipe_body(
                "{eigene kreation}, {!NEU  tag} und {Gibtsnicht}",
                &["neu TAG"],
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["tags"], serde_json::json!(["Neu tag"]));
        assert_eq!(
            json["sections"][0]["steps"],
            serde_json::json!(["{Eigene kreation}, {!Neu tag} und {Gibtsnicht}"])
        );

        // Every TagText field, through a copy with a body (same path as create).
        let mut body = recipe_body("{neu tag}", &[]);
        body["name"] = "{eigene kreation} Kuchen".into();
        body["sizeText"] = "{!neu tag}".into();
        body["sizeNote"] = "1 {neu tag}".into();
        body["notes"] = serde_json::json!(["{NEU TAG}", "{Gibtsnicht}"]);
        body["sections"][0]["name"] = "{neu tag}".into();
        body["sections"][0]["ingredients"][0]["text"] = "{neu tag}".into();
        body["sections"][0]["ingredients"][0]["amount"] = "{neu tag}".into();
        body["sections"][0]["ingredients"][0]["amountPrefix"] = "{neu tag}".into();
        body["sections"][0]["ingredients"][0]["unit"] = "{neu tag}".into();
        let (status, json) = send_json(
            &app,
            "POST",
            &format!("/api/v1/recipes/{id}/copy"),
            Some(&token),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["name"], "{Eigene kreation} Kuchen");
        assert_eq!(json["sizeText"], "{!Neu tag}");
        assert_eq!(json["sizeNote"], "1 {Neu tag}");
        assert_eq!(
            json["notes"],
            serde_json::json!(["{Neu tag}", "{Gibtsnicht}"])
        );
        let section = &json["sections"][0];
        assert_eq!(section["name"], "{Neu tag}");
        assert_eq!(section["steps"], serde_json::json!(["{Neu tag}"]));
        for field in ["text", "amount", "amountPrefix", "unit"] {
            assert_eq!(section["ingredients"][0][field], "{Neu tag}", "{field}");
        }

        let (status, json) = send_json(
            &app,
            "PUT",
            &format!("/api/v1/recipes/{id}/notes/me"),
            Some(&token),
            Some(serde_json::json!({"text": "Wie {eigene KREATION}"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["text"], "Wie {Eigene kreation}");
        assert_eq!(get_note(&app, &token, id).await, "Wie {Eigene kreation}");
    }
}

/// Foodly-FE #763: tag variants (name + icon, id `name~icon`), created by recipe saves.
mod tag_variants {
    use super::*;

    async fn save(app: &axum::Router, token: &str, id: i64, tags: &[&str]) -> (StatusCode, Value) {
        send_json(
            app,
            "PUT",
            &format!("/api/v1/recipes/{id}"),
            Some(token),
            Some(serde_json::json!({
                "name": "R", "tags": tags, "source": null, "time": null,
                "workMinutes": null, "overallMinutes": null, "sizeNumber": null,
                "sizeText": null, "notes": [], "mainImage": null, "images": [], "sections": []
            })),
        )
        .await
    }

    async fn setup() -> (AppState, axum::Router, String, i64) {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let id = create_test_recipe(&app, &token, "R").await["id"]
            .as_i64()
            .unwrap();
        (state, app, token, id)
    }

    async fn search(app: &axum::Router, token: &str, q: &str) -> Vec<Value> {
        let (status, json) = send_json(
            app,
            "GET",
            &format!("/api/v1/tags?q={q}&limit=50"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        json["data"].as_array().unwrap().clone()
    }

    #[tokio::test]
    async fn saves_create_variants() {
        let (state, app, token, id) = setup().await;
        exec_sql(
            &state,
            "INSERT INTO tags (id) VALUES ('A~b'), ('Vegan'); \
             INSERT INTO tags (id) VALUES ('BBQ & Grill')",
        )
        .await;
        let name40 = "a".repeat(40);
        let ref64 = format!("lucide:{}", "x".repeat(64));
        let long = format!("{name40}~{ref64}");
        let expected_long = format!("A{}~{ref64}", "a".repeat(39));
        for (input, expected) in [
            // An existing id is kept as is, even with a `~` (legacy).
            ("A~b", "A~b"),
            ("a~B", "A~b"),
            ("123~lucide:leaf", "123~lucide:leaf"),
            ("#vegan~fluent:1f331", "Vegan~fluent:1f331"),
            // The spelling of an existing variant with the same name wins.
            ("bbq  &  grill~tabler:flame", "BBQ & Grill~tabler:flame"),
            ("🌶~tabler:pepper", "🌶~tabler:pepper"),
            (long.as_str(), expected_long.as_str()),
        ] {
            let (status, json) = save(&app, &token, id, &[input]).await;
            assert_eq!(status, StatusCode::OK, "{input}: {json}");
            assert_eq!(json["tags"], serde_json::json!([expected]), "{input}");
        }
        // Spellings of one variant in one payload: one tag; an existing variant is matched by name and icon.
        let (status, json) = save(
            &app,
            &token,
            id,
            &[
                "vegan~fluent:1f331",
                "VEGAN~fluent:1f331",
                "Vegan",
                "veGAN~lucide:leaf",
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(
            json["tags"],
            serde_json::json!(["Vegan~fluent:1f331", "Vegan", "Vegan~lucide:leaf"])
        );

        let (_, json) = send_json(&app, "GET", "/api/v1/tags", Some(&token), None).await;
        let tags: Vec<(String, Value, Value)> = json["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["id"].as_str().unwrap().into(),
                    t["name"].clone(),
                    t["icon"].clone(),
                )
            })
            .collect();
        assert_eq!(
            tags,
            [
                ("Vegan".into(), "Vegan".into(), Value::Null),
                (
                    "Vegan~fluent:1f331".into(),
                    "Vegan".into(),
                    "fluent:1f331".into()
                ),
                (
                    "Vegan~lucide:leaf".into(),
                    "Vegan".into(),
                    "lucide:leaf".into()
                ),
            ]
        );
        let (_, json) = send_json(&app, "GET", "/api/v1/tags?q=a~b", Some(&token), None).await;
        assert!(json["data"].as_array().unwrap().is_empty());
        let (_, json) = send_json(&app, "GET", "/api/v1/tags?q=123", Some(&token), None).await;
        assert!(json["data"].as_array().unwrap().is_empty(), "unused since");
    }

    #[tokio::test]
    async fn invalid_variants_are_rejected() {
        let (_state, app, token, id) = setup().await;
        let long = format!("{}~lucide:leaf", "a".repeat(41));
        let long_ref = format!("Vegan~lucide:{}", "x".repeat(65));
        let svg = format!("Vegan~svg:{}", "A".repeat(64));
        for input in [
            "Vegan~lucide:Leaf",
            "Vegan~emoji:leaf",
            "Vegan~lucide:",
            "Vegan~",
            "Vegan~lucide:leaf ",
            long_ref.as_str(),
            "Vegan~svg:ab12",
            svg.as_str(),
            // `~` in the name.
            "Foo~bar",
            "a~b~lucide:leaf",
            long.as_str(),
            "~lucide:leaf",
        ] {
            let (status, json) = save(&app, &token, id, &[input]).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{input}: {json}");
        }
        let (_, json) = send_json(&app, "GET", "/api/v1/tags", Some(&token), None).await;
        assert!(json["data"].as_array().unwrap().is_empty(), "{json}");
    }

    /// The search runs over the name: every variant with its count, never over the ref.
    #[tokio::test]
    async fn search_finds_variants_by_name() {
        let (_state, app, token, id) = setup().await;
        let (other, _) = register_test_user(&app, "B", "b@example.com", "password123").await;
        let second = create_test_recipe(&app, &other, "S").await["id"]
            .as_i64()
            .unwrap();
        assert_eq!(
            save(&app, &token, id, &["Vegan", "Vegan~fluent:1f331"])
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            save(
                &app,
                &other,
                second,
                &["vegan~fluent:1f331", "Vegetarisch~lucide:leaf"]
            )
            .await
            .0,
            StatusCode::OK
        );
        let found: Vec<(Value, Value, Value, i64)> = search(&app, &other, "veg")
            .await
            .iter()
            .map(|t| {
                (
                    t["id"].clone(),
                    t["name"].clone(),
                    t["icon"].clone(),
                    t["recipeCount"].as_i64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                (
                    "Vegan~fluent:1f331".into(),
                    "Vegan".into(),
                    "fluent:1f331".into(),
                    2
                ),
                ("Vegan".into(), "Vegan".into(), Value::Null, 1),
                (
                    "Vegetarisch~lucide:leaf".into(),
                    "Vegetarisch".into(),
                    "lucide:leaf".into(),
                    1
                ),
            ]
        );
        for q in ["fluent", "leaf", "1f331", "~"] {
            assert!(search(&app, &token, q).await.is_empty(), "{q}");
        }
    }

    /// Existing tags keep their ids; name and icon are derived from the id, and the CHECK holds them together.
    #[tokio::test]
    async fn existing_tags_keep_their_ids() {
        let (state, app, token, id) = setup().await;
        exec_sql(
            &state,
            "INSERT INTO tags (id) VALUES ('A~b'), ('Low  carb'); \
             INSERT INTO tags (id) VALUES ('BBQ & Grill')",
        )
        .await;
        assert_eq!(
            save(&app, &token, id, &["A~b", "Low  carb", "BBQ & Grill"])
                .await
                .0,
            StatusCode::OK
        );
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        let (_, json) = send_json(&app, "GET", "/api/v1/tags", Some(&token), None).await;
        let tags: Vec<(Value, Value, Value)> = json["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t["id"].clone(), t["name"].clone(), t["icon"].clone()))
            .collect();
        assert_eq!(
            tags,
            [
                ("A~b".into(), "A~b".into(), Value::Null),
                ("BBQ & Grill".into(), "BBQ & Grill".into(), Value::Null),
                ("Low  carb".into(), "Low  carb".into(), Value::Null),
            ]
        );
        assert_eq!(
            get_recipe_json(&app, &token, id).await["tags"],
            serde_json::json!(["A~b", "Low  carb", "BBQ & Grill"])
        );
        assert!(
            try_exec_sql(&state, "INSERT INTO tags (id, name) VALUES ('X', 'Y')")
                .await
                .is_err()
        );
        // Renaming by id (as 029 does) carries name and icon along.
        exec_sql(
            &state,
            "UPDATE tags SET id = 'Low carb' WHERE id = 'Low  carb'; \
             INSERT INTO tags (id) VALUES ('Reis~lucide:wheat')",
        )
        .await;
        let (_, json) = send_json(&app, "GET", "/api/v1/tags?q=low", Some(&token), None).await;
        assert_eq!(json["data"][0]["name"], "Low carb");
    }

    /// A legacy id that looks like a variant (backfilled `name = id`, no icon) is reused, not a 500; spellings come
    /// from existing variants (also umlauts); tokens with a variant id follow its spelling (#762).
    #[tokio::test]
    async fn legacy_ids_spellings_and_tokens() {
        let (state, app, token, id) = setup().await;
        exec_sql(
            &state,
            "INSERT INTO tags (id, name) VALUES ('Foo~lucide:leaf', 'Foo~lucide:leaf'); \
             INSERT INTO tags (id) VALUES ('Äpfel~fluent:1f34e'), ('Reis~lucide:wheat')",
        )
        .await;
        let (status, json) = save(&app, &token, id, &["#foo ~lucide:leaf"]).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["tags"], serde_json::json!(["Foo~lucide:leaf"]));
        let (status, json) = save(
            &app,
            &token,
            id,
            &["#foo~lucide:leaf", "äpfel~lucide:apple", "REIS"],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(
            json["tags"],
            serde_json::json!(["Foo~lucide:leaf", "Äpfel~lucide:apple", "Reis"])
        );

        let body = serde_json::json!({
            "name": "{reis~lucide:wheat} {!äpfel~lucide:apple}", "tags": ["vegan~fluent:1f331"],
            "source": null, "time": null, "workMinutes": null, "overallMinutes": null,
            "sizeNumber": null, "sizeText": null, "notes": ["{VEGAN~fluent:1f331}"],
            "mainImage": null, "images": [], "sections": []
        });
        let (status, json) = send_json(
            &app,
            "PUT",
            &format!("/api/v1/recipes/{id}"),
            Some(&token),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["name"], "{Reis~lucide:wheat} {!Äpfel~lucide:apple}");
        assert_eq!(json["notes"], serde_json::json!(["{Vegan~fluent:1f331}"]));
    }
}

/// Foodly-FE #764: migration 032 turns legacy tags into variants (`Name~svg:<hash>`, `~` → `-`),
/// keeps the old ids as aliases and rewrites the tokens; saves map old ids through the aliases.
mod legacy_tags {
    use super::*;
    use diesel::sql_types::Text;
    use diesel_async::RunQueryDsl;

    const HASH: &str = "ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12";

    fn portionen() -> String {
        format!("Portionen~svg:{HASH}")
    }

    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        a: String,
        #[diesel(sql_type = Text)]
        b: String,
    }

    async fn rows(state: &AppState, sql: &str) -> Vec<(String, String)> {
        let mut conn = state.pool.get().await.unwrap();
        diesel::sql_query(sql)
            .load::<Row>(&mut conn)
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.a, r.b))
            .collect()
    }

    async fn sync_version(state: &AppState, id: i64) -> String {
        rows(
            state,
            &format!(
                "SELECT sync_version::text AS a, updated_at::text AS b FROM recipes WHERE id = {id}"
            ),
        )
        .await
        .remove(0)
        .0
    }

    fn recipe_body(step: &str, tags: &[&str]) -> Value {
        serde_json::json!({
            "name": "R", "tags": tags, "source": null, "time": null,
            "workMinutes": null, "overallMinutes": null, "sizeNumber": null,
            "sizeText": null, "notes": [], "mainImage": null, "images": [],
            "sections": [{"name": null, "ingredients": [], "steps": [step]}]
        })
    }

    async fn rerun_032(state: &AppState) {
        exec_sql(
            state,
            "DELETE FROM data_migrations WHERE name = '032_tag_aliases'",
        )
        .await;
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
    }

    /// Legacy tags as a database from before #764 holds them: operator SVGs without icon, ids with `~` (`name = id`
    /// as 031 left them), one whose new id is taken. Returns (token, recipe id, untouched recipe id).
    async fn legacy_setup(state: &AppState, app: &axum::Router) -> (String, i64, i64) {
        let (token, _) = register_test_user(app, "A", "a@example.com", "password123").await;
        let mut ids = Vec::new();
        for _ in 0..2 {
            let (status, json) = send_json(
                app,
                "POST",
                "/api/v1/recipes",
                Some(&token),
                Some(recipe_body("Rühren", &[])),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{json}");
            ids.push(json["id"].as_i64().unwrap());
        }
        let (id, clean) = (ids[0], ids[1]);
        exec_sql(
            state,
            &format!(
                "ALTER TABLE tags ADD COLUMN svg TEXT; \
                 INSERT INTO tags (id, svg) VALUES ('Portionen', '{HASH}'), ('BBQ  & Grill', '{HASH}'), \
                     ('Kaputt', 'keinhash'), ('E-f', '{HASH}'); \
                 INSERT INTO tags (id, name) VALUES ('A~b', 'A~b'), ('X~lucide:leaf', 'X~lucide:leaf'), \
                     ('C~d', 'C~d'), ('E~f', 'E~f'); \
                 INSERT INTO tags (id) VALUES ('Eigene kreation'), ('C-d'), ('Vegan~fluent:1f331'); \
                 INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES \
                     ({id}, 'Portionen', 0), ({id}, 'A~b', 1), ({id}, 'C~d', 2), ({id}, 'C-d', 3); \
                 UPDATE recipes SET name = '{{Eigene Kreation}} für {{portionen}}', \
                     notes = ARRAY['{{!PORTIONEN}}', 'ohne', '{{a~B}} {{x~lucide:leaf}}'] WHERE id = {id}; \
                 UPDATE steps SET text = '{{Portionen}} {{!Portionen}} {{bbq & grill}} {{Gibtsnicht}} {{c~d}}' \
                     WHERE section_id IN (SELECT id FROM sections WHERE recipe_id = {id}); \
                 UPDATE recipes SET name = '{{Vegan~fluent:1f331}} {{Kaputt}}' WHERE id = {clean};"
            ),
        )
        .await;
        let (status, _) = send_json(
            app,
            "PUT",
            &format!("/api/v1/recipes/{id}/notes/me"),
            Some(&token),
            Some(serde_json::json!({"text": "Notiz"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        exec_sql(
            state,
            &format!("UPDATE recipe_notes SET text = 'Für {{Portionen}}' WHERE recipe_id = {id}"),
        )
        .await;
        (token, id, clean)
    }

    /// The acceptance tests of #764 on the migration: variants, renames, a merge, aliases, all token columns, the
    /// `!`, unknown tokens, `notes[]` per element, the personal note, sync versions, and a second run changing nothing.
    #[tokio::test]
    async fn migration_032_turns_legacy_tags_into_variants() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, id, clean) = legacy_setup(&state, &app).await;
        let version = sync_version(&state, id).await;
        let clean_version = sync_version(&state, clean).await;
        let updated_at = get_recipe_json(&app, &token, id).await["updatedAt"].clone();

        rerun_032(&state).await;

        let mut tags = rows(
            &state,
            "SELECT id AS a, coalesce(icon, '-') AS b FROM tags ORDER BY id",
        )
        .await;
        tags.sort();
        let bbq = format!("BBQ & Grill~svg:{HASH}");
        let svg = format!("svg:{HASH}");
        let ef = format!("E-f~svg:{HASH}");
        let mut expected: Vec<(String, String)> = [
            ("A-b", "-"),
            (bbq.as_str(), svg.as_str()),
            ("C-d", "-"),
            (ef.as_str(), svg.as_str()),
            ("Eigene kreation", "-"),
            ("Kaputt", "-"),
            (portionen().as_str(), svg.as_str()),
            ("Vegan~fluent:1f331", "fluent:1f331"),
            // Looks like a variant already, so it becomes one under its id, without an alias.
            ("X~lucide:leaf", "lucide:leaf"),
        ]
        .iter()
        .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
        .collect();
        expected.sort();
        assert_eq!(tags, expected);
        assert_eq!(
            rows(
                &state,
                "SELECT name AS a, id AS b FROM tags WHERE id = 'X~lucide:leaf'"
            )
            .await,
            [("X".to_string(), "X~lucide:leaf".to_string())]
        );
        let aliases = rows(
            &state,
            "SELECT old_id_lower AS a, new_id AS b FROM tag_aliases ORDER BY 1",
        )
        .await;
        assert_eq!(
            aliases,
            [
                ("a~b", "A-b"),
                ("bbq & grill", bbq.as_str()),
                ("c~d", "C-d"),
                // `E-f` became the SVG variant first, so `E~f` → `E-f` follows that alias instead of
                // bringing `E-f` back.
                ("e-f", ef.as_str()),
                ("e~f", ef.as_str()),
                ("portionen", portionen().as_str()),
            ]
            .iter()
            .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
            .collect::<Vec<_>>()
        );

        let json = get_recipe_json(&app, &token, id).await;
        assert_eq!(json["tags"], serde_json::json!([portionen(), "A-b", "C-d"]));
        assert_eq!(
            json["name"],
            format!("{{Eigene kreation}} für {{{}}}", portionen())
        );
        assert_eq!(
            json["notes"],
            serde_json::json!([
                format!("{{!{}}}", portionen()),
                "ohne",
                "{A-b} {X~lucide:leaf}"
            ])
        );
        assert_eq!(
            json["sections"][0]["steps"],
            serde_json::json!([format!(
                "{{{p}}} {{!{p}}} {{{bbq}}} {{Gibtsnicht}} {{C-d}}",
                p = portionen()
            )])
        );
        let (_, note) = send_json(
            &app,
            "GET",
            &format!("/api/v1/recipes/{id}/notes/me"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(note["text"], format!("Für {{{}}}", portionen()));
        assert_eq!(json["updatedAt"], updated_at);
        let bumped = sync_version(&state, id).await;
        assert_ne!(bumped, version);
        assert_eq!(sync_version(&state, clean).await, clean_version);
        assert_eq!(
            get_recipe_json(&app, &token, clean).await["name"],
            "{Vegan~fluent:1f331} {Kaputt}"
        );

        // Second run: nothing left to rename or rewrite.
        rerun_032(&state).await;
        assert_eq!(get_recipe_json(&app, &token, id).await, json);
        assert_eq!(sync_version(&state, id).await, bumped);
        assert_eq!(
            rows(
                &state,
                "SELECT old_id_lower AS a, new_id AS b FROM tag_aliases ORDER BY 1"
            )
            .await,
            aliases
        );
    }

    /// A dry run logs and rolls back everything, the claim too, so the next start migrates.
    #[tokio::test]
    async fn dry_run_changes_nothing() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, id, _) = legacy_setup(&state, &app).await;
        let before = get_recipe_json(&app, &token, id).await;
        let version = sync_version(&state, id).await;
        exec_sql(
            &state,
            "DELETE FROM data_migrations WHERE name = '032_tag_aliases'",
        )
        .await;
        {
            let mut conn = state.pool.get().await.unwrap();
            foodly_backend::db::migrate_legacy_tags(&mut conn, true)
                .await
                .unwrap();
        }
        assert_eq!(get_recipe_json(&app, &token, id).await, before);
        assert_eq!(sync_version(&state, id).await, version);
        assert!(
            rows(
                &state,
                "SELECT old_id_lower AS a, new_id AS b FROM tag_aliases"
            )
            .await
            .is_empty()
        );
        assert!(
            rows(
                &state,
                "SELECT name AS a, name AS b FROM data_migrations WHERE name = '032_tag_aliases'"
            )
            .await
            .is_empty()
        );
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            get_recipe_json(&app, &token, id).await["tags"][0],
            portionen()
        );
    }

    /// Saves after 032: an old id in `tags` or in a token maps to the new id instead of creating the old tag again.
    #[tokio::test]
    async fn saves_map_old_ids_through_the_aliases() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, id, _) = legacy_setup(&state, &app).await;
        rerun_032(&state).await;

        let (status, json) = send_json(
            &app,
            "PUT",
            &format!("/api/v1/recipes/{id}"),
            Some(&token),
            Some(recipe_body(
                "{Portionen} {!a~b} {bbq  & GRILL} {Neu}",
                &["Portionen", "#a~B", "bbq & grill", "Portionen~lucide:users"],
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let bbq = format!("BBQ & Grill~svg:{HASH}");
        assert_eq!(
            json["tags"],
            serde_json::json!([portionen(), "A-b", bbq, "Portionen~lucide:users"])
        );
        assert_eq!(
            json["sections"][0]["steps"],
            serde_json::json!([format!("{{{}}} {{!A-b}} {{{bbq}}} {{Neu}}", portionen())])
        );
        let plain = rows(
            &state,
            "SELECT id AS a, id AS b FROM tags WHERE lower(id) IN ('portionen', 'a~b', 'bbq & grill')",
        )
        .await;
        assert!(plain.is_empty(), "{plain:?}");

        // Personal notes follow the aliases too.
        let (status, note) = send_json(
            &app,
            "PUT",
            &format!("/api/v1/recipes/{id}/notes/me"),
            Some(&token),
            Some(serde_json::json!({"text": "{portionen}"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(note["text"], format!("{{{}}}", portionen()));
    }

    const ALIASES: &str = "SELECT old_id_lower AS a, new_id AS b FROM tag_aliases ORDER BY 1";
    const TAGS: &str = "SELECT id AS a, name || coalesce('~' || icon, '') AS b FROM tags ORDER BY id COLLATE \"C\"";
    const SVG_COLUMN: &str = "SELECT column_name::text AS a, '' AS b FROM information_schema.columns \
                              WHERE table_name = 'tags' AND column_name = 'svg'";

    async fn migrate(state: &AppState) {
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
    }

    /// Everything a start could change: recipes (with `sync_version` and `updated_at`), their tags
    /// and texts, personal notes, tags, aliases and claims.
    async fn dump(state: &AppState) -> Vec<(String, String)> {
        let mut sql = String::new();
        for table in [
            "recipes",
            "recipe_tags",
            "sections",
            "steps",
            "recipe_notes",
            "tags",
            "tag_aliases",
            "data_migrations",
        ] {
            if !sql.is_empty() {
                sql.push_str(" UNION ALL ");
            }
            sql.push_str(&format!(
                "SELECT '{table}' AS a, to_jsonb(t)::text AS b FROM {table} t"
            ));
        }
        rows(state, &format!("SELECT * FROM ({sql}) x ORDER BY 1, 2")).await
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
            .collect()
    }

    /// The live state before #969: 032 is done, so `Portionen~svg:…` is a tag and `portionen` its
    /// alias. `Backzeit` also exists without an icon, in another case.
    async fn before_040(state: &AppState, app: &axum::Router) -> (String, i64, i64) {
        let (token, id, clean) = legacy_setup(state, app).await;
        rerun_032(state).await;
        exec_sql(
            state,
            &format!(
                "INSERT INTO tags (id, name, icon, svg) VALUES \
                     ('Backzeit~svg:{HASH}', 'Backzeit', 'svg:{HASH}', '{HASH}'); \
                 INSERT INTO tags (id) VALUES ('BACKZEIT'); \
                 INSERT INTO tag_aliases (old_id_lower, new_id) VALUES \
                     ('ofenzeit', 'Backzeit~svg:{HASH}'); \
                 INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES \
                     ({id}, 'Backzeit~svg:{HASH}', 4), ({id}, 'BACKZEIT', 5), \
                     ({clean}, 'Backzeit~svg:{HASH}', 0); \
                 UPDATE recipes SET size_text = '{{Backzeit~svg:{HASH}}} {{!ofenzeit}}' \
                     WHERE id = {id}; \
                 DELETE FROM data_migrations WHERE name = '040_remove_svg_tags'"
            ),
        )
        .await;
        (token, id, clean)
    }

    /// Foodly-FE #969: tags with an operator icon lose it but stay on their recipes, also when the
    /// new id is already an alias of the very same tag; texts and aliases follow.
    #[tokio::test]
    async fn migration_040_removes_the_operator_icons() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, id, clean) = before_040(&state, &app).await;
        let updated_at = get_recipe_json(&app, &token, id).await["updatedAt"].clone();
        let versions = [
            sync_version(&state, id).await,
            sync_version(&state, clean).await,
        ];

        migrate(&state).await;

        assert_eq!(
            rows(&state, TAGS).await,
            pairs(&[
                ("A-b", "A-b"),
                ("BACKZEIT", "BACKZEIT"),
                ("BBQ & Grill", "BBQ & Grill"),
                ("C-d", "C-d"),
                ("E-f", "E-f"),
                ("Eigene kreation", "Eigene kreation"),
                ("Kaputt", "Kaputt"),
                ("Portionen", "Portionen"),
                ("Vegan~fluent:1f331", "Vegan~fluent:1f331"),
                ("X~lucide:leaf", "X~lucide:leaf"),
            ])
        );
        let svg = |name: &str| format!("{name}~svg:{HASH}");
        let mut aliases = pairs(&[
            ("a~b", "A-b"),
            (&svg("backzeit"), "BACKZEIT"),
            ("bbq & grill", "BBQ & Grill"),
            (&svg("bbq & grill"), "BBQ & Grill"),
            ("c~d", "C-d"),
            ("e-f", "E-f"),
            (&svg("e-f"), "E-f"),
            ("e~f", "E-f"),
            ("ofenzeit", "BACKZEIT"),
            ("portionen", "Portionen"),
            (&svg("portionen"), "Portionen"),
        ]);
        aliases.sort();
        let mut stored = rows(&state, ALIASES).await;
        stored.sort();
        assert_eq!(stored, aliases);
        assert!(rows(&state, SVG_COLUMN).await.is_empty());

        let json = get_recipe_json(&app, &token, id).await;
        assert_eq!(
            json["tags"],
            serde_json::json!(["Portionen", "A-b", "C-d", "BACKZEIT"])
        );
        assert_eq!(json["name"], "{Eigene kreation} für {Portionen}");
        assert_eq!(
            json["notes"],
            serde_json::json!(["{!Portionen}", "ohne", "{A-b} {X~lucide:leaf}"])
        );
        assert_eq!(json["sizeText"], "{BACKZEIT} {!BACKZEIT}");
        assert_eq!(
            json["sections"][0]["steps"],
            serde_json::json!(["{Portionen} {!Portionen} {BBQ & Grill} {Gibtsnicht} {C-d}"])
        );
        assert_eq!(json["updatedAt"], updated_at);
        assert_eq!(
            rows(&state, "SELECT text AS a, '' AS b FROM recipe_notes").await,
            pairs(&[("Für {Portionen}", "")])
        );
        assert_eq!(
            get_recipe_json(&app, &token, clean).await["tags"],
            serde_json::json!(["BACKZEIT"])
        );
        assert_ne!(sync_version(&state, id).await, versions[0]);
        assert_ne!(sync_version(&state, clean).await, versions[1]);

        // The next starts change nothing.
        let migrated = dump(&state).await;
        migrate(&state).await;
        migrate(&state).await;
        assert_eq!(dump(&state).await, migrated);
    }

    /// From before 029 straight to 040 in one start, and again without the column when a claim was
    /// removed.
    #[tokio::test]
    async fn old_and_empty_databases_start_twice() {
        let state = test_state().await;
        let app = app(state.clone());
        assert!(rows(&state, SVG_COLUMN).await.is_empty());
        let empty = dump(&state).await;
        migrate(&state).await;
        assert_eq!(dump(&state).await, empty);

        let (token, id, _) = legacy_setup(&state, &app).await;
        let forget = "DELETE FROM data_migrations WHERE name IN \
                      ('029_canonical_tags', '030_tag_tokens', '032_tag_aliases', '040_remove_svg_tags')";
        exec_sql(&state, forget).await;
        migrate(&state).await;
        assert!(rows(&state, SVG_COLUMN).await.is_empty());
        let json = get_recipe_json(&app, &token, id).await;
        assert_eq!(json["tags"], serde_json::json!(["Portionen", "A-b", "C-d"]));
        let icons = rows(
            &state,
            "SELECT id AS a, icon AS b FROM tags WHERE icon LIKE 'svg%'",
        )
        .await;
        assert!(icons.is_empty(), "{icons:?}");
        let migrated = dump(&state).await;
        migrate(&state).await;
        assert_eq!(dump(&state).await, migrated);

        exec_sql(&state, forget).await;
        migrate(&state).await;
        assert_eq!(
            get_recipe_json(&app, &token, id).await["tags"],
            json["tags"]
        );
    }

    #[tokio::test]
    async fn dry_run_of_040_changes_nothing() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, id, _) = before_040(&state, &app).await;
        let before = dump(&state).await;
        {
            let mut conn = state.pool.get().await.unwrap();
            foodly_backend::db::remove_svg_tags(&mut conn, true)
                .await
                .unwrap();
        }
        assert_eq!(dump(&state).await, before);
        assert_eq!(rows(&state, SVG_COLUMN).await.len(), 1);

        migrate(&state).await;
        assert_eq!(
            get_recipe_json(&app, &token, id).await["tags"][0],
            "Portionen"
        );
        assert!(rows(&state, SVG_COLUMN).await.is_empty());
    }

    /// Two icons of one name, with and without the plain name in another case, become one tag that each recipe keeps
    /// once.
    #[tokio::test]
    async fn migration_040_merges_variants_of_one_name() {
        let (a, b) = ("aa".repeat(32), "bb".repeat(32));
        for (plain, expected) in [
            ("", "Suppe"),
            ("INSERT INTO tags (id) VALUES ('SUPPE');", "SUPPE"),
        ] {
            let state = test_state().await;
            let app = app(state.clone());
            let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
            let mut ids = Vec::new();
            for _ in 0..3 {
                let body = Some(recipe_body("Rühren", &[]));
                let (_, json) =
                    send_json(&app, "POST", "/api/v1/recipes", Some(&token), body).await;
                ids.push(json["id"].as_i64().unwrap());
            }
            exec_sql(
                &state,
                &format!(
                    "{plain} INSERT INTO tags (id, name, icon) VALUES \
                         ('Suppe~svg:{a}', 'Suppe', 'svg:{a}'), ('suppe~svg:{b}', 'suppe', 'svg:{b}'); \
                     INSERT INTO recipe_tags (recipe_id, tag_id, position) VALUES \
                         ({0}, 'Suppe~svg:{a}', 0), ({1}, 'suppe~svg:{b}', 0), \
                         ({2}, 'suppe~svg:{b}', 0), ({2}, 'Suppe~svg:{a}', 1); \
                     DELETE FROM data_migrations WHERE name = '040_remove_svg_tags'",
                    ids[0], ids[1], ids[2]
                ),
            )
            .await;

            migrate(&state).await;

            assert_eq!(rows(&state, TAGS).await, pairs(&[(expected, expected)]));
            for id in ids {
                let json = get_recipe_json(&app, &token, id).await;
                assert_eq!(json["tags"], serde_json::json!([expected]));
            }
            for old in [format!("suppe~svg:{a}"), format!("suppe~svg:{b}")] {
                assert!(
                    rows(&state, ALIASES)
                        .await
                        .contains(&(old, expected.to_string()))
                );
            }
        }
    }

    /// Old apps and offline queues still send ids with an operator icon.
    #[tokio::test]
    async fn saves_drop_operator_icons() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, id, _) = before_040(&state, &app).await;
        migrate(&state).await;
        let other = "cd34".repeat(16);
        let uri = format!("/api/v1/recipes/{id}");
        let put = async |tags: &[&str]| {
            let body = recipe_body("{Portionen}", tags);
            send_json(&app, "PUT", &uri, Some(&token), Some(body)).await
        };
        for (sent, stored) in [
            // An old id with an alias, whatever the tag is called now.
            (portionen(), "Portionen"),
            (format!("backzeit~svg:{HASH}"), "BACKZEIT"),
            // Without an alias the name counts, which may itself be an alias, exist or be new.
            (format!("Ofenzeit~svg:{other}"), "BACKZEIT"),
            (format!("eigene kreation~svg:{other}"), "Eigene kreation"),
            (format!("GANZ neu~svg:{other}"), "Ganz neu"),
        ] {
            let (status, json) = put(&[&sent]).await;
            assert_eq!(status, StatusCode::OK, "{sent}: {json}");
            assert_eq!(json["tags"], serde_json::json!([stored]), "{sent}");
        }
        for invalid in [
            "Portionen~svg:ab12".to_string(),
            format!("Portionen~svg:{}", "CD34".repeat(16)),
            format!("a~b~svg:{other}"),
            format!("~svg:{other}"),
        ] {
            let (status, json) = put(&[&invalid]).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{invalid}: {json}"
            );
        }
    }

    #[tokio::test]
    async fn answers_have_no_icon_file() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, id, _) = before_040(&state, &app).await;
        migrate(&state).await;
        for query in ["", "?q=portionen"] {
            let uri = format!("/api/v1/tags{query}");
            let (_, json) = send_json(&app, "GET", &uri, Some(&token), None).await;
            let tags = json["data"].as_array().unwrap();
            assert!(!tags.is_empty());
            for tag in tags {
                assert_eq!(tag.get("svg"), Some(&Value::Null), "{tag}");
            }
        }
        // Only tags on visible recipes, no longer every former operator icon.
        let (_, json) = send_json(&app, "GET", "/api/v1/tags", Some(&token), None).await;
        let ids: Vec<&Value> = json["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| &t["id"])
            .collect();
        let json = get_recipe_json(&app, &token, id).await;
        assert_eq!(ids.len(), json["tags"].as_array().unwrap().len(), "{ids:?}");
        for method in ["GET", "PUT"] {
            let uri = "/api/v1/tags/Portionen/icon";
            let (status, _) = send_json(&app, method, uri, Some(&token), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
    }
}

/// Foodly-FE #968: the free-text time and the stored nutrition values of a recipe are gone.
mod recipe_time_nutrition_removed {
    use super::*;
    use serde_json::json;

    /// The columns as they were up to migration 038, to be migrated again.
    const OLD_COLUMNS: &str = "ALTER TABLE recipes ADD COLUMN time_display TEXT; \
                               ALTER TABLE recipes ADD COLUMN nutrition JSONB;";

    #[derive(diesel::QueryableByName)]
    struct Dump {
        #[diesel(sql_type = diesel::sql_types::Text)]
        value: String,
    }

    async fn dump(state: &AppState, sql: &str) -> String {
        use diesel_async::RunQueryDsl;
        let mut conn = state.pool.get().await.unwrap();
        diesel::sql_query(sql)
            .get_result::<Dump>(&mut conn)
            .await
            .unwrap()
            .value
    }

    /// Every recipe row with all its columns, also `sync_version` and `updated_at`.
    async fn recipe_rows(state: &AppState) -> String {
        let sql = "SELECT coalesce(jsonb_agg(to_jsonb(r) ORDER BY id), '[]')::text AS value \
                   FROM recipes r";
        dump(state, sql).await
    }

    async fn columns(state: &AppState) -> String {
        let sql = "SELECT string_agg(table_name || '.' || column_name || ' ' || data_type, ', ' \
                                     ORDER BY table_name, column_name) AS value \
                   FROM information_schema.columns WHERE table_schema = 'public'";
        dump(state, sql).await
    }

    async fn migrate(state: &AppState) {
        foodly_backend::db::run_migrations(&state.pool)
            .await
            .unwrap();
    }

    async fn create(app: &axum::Router, token: &str, extra: Value) -> Value {
        let mut body = json!({ "name": "R", "sections": [] });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, json) =
            send_json(app, "POST", "/api/v1/recipes", Some(token), Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        json
    }

    #[tokio::test]
    async fn migration_keeps_the_time_as_first_note() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        exec_sql(&state, "INSERT INTO tags (id) VALUES ('Kochzeit')").await;
        exec_sql(&state, OLD_COLUMNS).await;
        // (stored time, notes before, notes after)
        let cases = [
            (
                Some("20 min + {kochzeit} 1 h"),
                json!(["Erste {!KOCHZEIT}", "Zweite"]),
                json!([
                    "Zeit: 20 min + {Kochzeit} 1 h",
                    "Erste {!Kochzeit}",
                    "Zweite"
                ]),
            ),
            (Some(" \n45 min\t"), json!([]), json!(["Zeit: 45 min"])),
            (Some(""), json!(["Bleibt"]), json!(["Bleibt"])),
            (Some(" \t\n "), json!(["Bleibt"]), json!(["Bleibt"])),
            (None, json!(["Bleibt"]), json!(["Bleibt"])),
        ];
        let mut ids = Vec::new();
        for (time, notes, _) in &cases {
            let recipe = create(&app, &token, json!({ "notes": notes })).await;
            let id = recipe["id"].as_i64().unwrap();
            let time = time.map_or("NULL".to_string(), |t| format!("'{t}'"));
            // The save above already rewrote the tokens; an old row may still have the old spelling.
            let notes = notes.to_string();
            exec_sql(
                &state,
                &format!(
                    "UPDATE recipes SET time_display = {time}, nutrition = '{{\"kcal\": 1}}', \
                         notes = ARRAY(SELECT jsonb_array_elements_text('{notes}')) \
                     WHERE id = {id}"
                ),
            )
            .await;
            ids.push(id);
        }
        exec_sql(
            &state,
            "DELETE FROM data_migrations WHERE name = '030_tag_tokens'",
        )
        .await;
        let rows = "SELECT jsonb_object_agg(id, jsonb_build_array(sync_version, updated_at))::text \
                    AS value FROM recipes";
        let before: Value = serde_json::from_str(&dump(&state, rows).await).unwrap();

        migrate(&state).await;

        let after: Value = serde_json::from_str(&dump(&state, rows).await).unwrap();
        for (id, (time, notes, expected)) in ids.iter().zip(&cases) {
            let recipe = get_recipe_json(&app, &token, *id).await;
            assert_eq!(&recipe["notes"], expected, "{time:?}");
            let key = id.to_string();
            let changed = notes != expected;
            let bumped = after[&key][0].as_i64() > before[&key][0].as_i64();
            assert_eq!(bumped, changed, "sync_version of {time:?}");
            let touched = after[&key][1] != before[&key][1];
            assert_eq!(touched, changed, "updated_at of {time:?}");
        }
        let columns_after = columns(&state).await;
        assert!(!columns_after.contains("recipes.time_display"));
        assert!(!columns_after.contains("recipes.nutrition "));
        assert!(columns_after.contains("ingredients.nutrition_source"));

        // The next starts change nothing, not even a sync_version.
        let migrated = recipe_rows(&state).await;
        migrate(&state).await;
        migrate(&state).await;
        assert_eq!(recipe_rows(&state).await, migrated);
        assert_eq!(columns(&state).await, columns_after);
    }

    /// An edit begun before the migration holds the old notes, so it must not overwrite the new one.
    #[tokio::test]
    async fn edits_from_before_the_migration_are_stale() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let timed = create(&app, &token, json!({ "notes": ["Notiz"] })).await;
        let plain = create(&app, &token, json!({ "notes": ["Notiz"] })).await;
        exec_sql(&state, OLD_COLUMNS).await;
        exec_sql(
            &state,
            &format!(
                "UPDATE recipes SET time_display = '45 min' WHERE id = {}",
                timed["id"]
            ),
        )
        .await;

        migrate(&state).await;

        let id = plain["id"].as_i64().unwrap();
        let untouched = get_recipe_json(&app, &token, id).await;
        assert_eq!(untouched["updatedAt"], plain["updatedAt"]);
        for (recipe, expected) in [(&timed, StatusCode::CONFLICT), (&plain, StatusCode::OK)] {
            let body = json!({
                "name": "R", "notes": ["Notiz neu"], "sections": [], "time": "45 min",
                "baseUpdatedAt": recipe["updatedAt"]
            });
            let uri = format!("/api/v1/recipes/{}", recipe["id"]);
            let (status, json) = send_json(&app, "PUT", &uri, Some(&token), Some(body)).await;
            assert_eq!(status, expected, "{json}");
            if status == StatusCode::CONFLICT {
                assert_eq!(json["error"]["code"], "STALE_RECIPE");
            }
        }
        let id = timed["id"].as_i64().unwrap();
        assert_eq!(
            get_recipe_json(&app, &token, id).await["notes"],
            json!(["Zeit: 45 min", "Notiz"])
        );
    }

    /// With all one-off steps done long ago, as on the live database.
    #[tokio::test]
    async fn migration_with_the_token_steps_already_done() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let recipe = create(&app, &token, json!({ "notes": ["Notiz"] })).await;
        exec_sql(&state, OLD_COLUMNS).await;
        exec_sql(&state, "UPDATE recipes SET time_display = 'abends {Wip}'").await;
        migrate(&state).await;
        let id = recipe["id"].as_i64().unwrap();
        assert_eq!(
            get_recipe_json(&app, &token, id).await["notes"],
            json!(["Zeit: abends {Wip}", "Notiz"])
        );
    }

    #[tokio::test]
    async fn empty_database_starts_again() {
        let state = test_state().await;
        let first = columns(&state).await;
        assert!(!first.contains("recipes.time_display") && !first.contains("recipes.nutrition "));
        migrate(&state).await;
        assert_eq!(columns(&state).await, first);
        assert_eq!(recipe_rows(&state).await, "[]");
    }

    #[tokio::test]
    async fn writes_ignore_and_answers_leave_out() {
        let state = test_state().await;
        let app = app(state.clone());
        let (token, _) = register_test_user(&app, "A", "a@example.com", "password123").await;
        let values = json!({ "kcal": 520.0, "fat": 21.5, "carbs": 60.0, "protein": 18.0 });
        let check = |json: &Value| {
            assert_eq!(json.get("time"), Some(&Value::Null), "{json}");
            assert!(json.get("nutrition").is_none(), "{json}");
        };
        for extra in [
            json!({}),
            json!({ "time": null, "nutrition": null }),
            json!({ "time": "45 min", "nutrition": values }),
            json!({ "time": "x".repeat(20_000), "nutrition": { "kcal": -1.0 } }),
            json!({ "time": 45, "nutrition": "viel" }),
            json!({ "time": ["45"], "nutrition": [1] }),
        ] {
            let mut body = json!({ "name": "R", "notes": ["Notiz"], "sections": [] });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let created = create(&app, &token, body.clone()).await;
            let uri = format!("/api/v1/recipes/{}", created["id"]);
            let copy = format!("{uri}/copy");
            for (method, path, body) in [
                ("PUT", &uri, Some(body.clone())),
                ("POST", &copy, Some(body)),
                ("POST", &copy, None),
                ("GET", &uri, None),
            ] {
                let (status, json) = send_json(&app, method, path, Some(&token), body).await;
                assert_eq!(status, StatusCode::OK, "{method} {path} {extra}: {json}");
                check(&json);
                assert_eq!(json["notes"], json!(["Notiz"]));
            }
            check(&created);
        }
        let (_, search) =
            send_json(&app, "POST", "/api/v1/recipes/search", Some(&token), None).await;
        let previews = search["data"].as_array().unwrap();
        assert!(!previews.is_empty());
        previews.iter().for_each(check);

        let uri = format!("/api/v1/recipes/{}/public-links", previews[0]["id"]);
        let (_, link) = send_json(&app, "POST", &uri, Some(&token), Some(json!({}))).await;
        let uri = format!("/api/v1/public/recipes/{}", link["token"].as_str().unwrap());
        let (status, public) = send_json(&app, "GET", &uri, None, None).await;
        assert_eq!(status, StatusCode::OK);
        check(&public);
    }
}
