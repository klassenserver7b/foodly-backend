# Foodly Backend

This is the backend server for **Foodly**, a collaborative recipe management application.
The backend handles real-time live editing, offline synchronization, and shared recipes using WebSockets and a custom
change backlog strategy.

> **Frontend**: The companion mobile and web frontend for Foodly can be found
> here: [Foodly-FE](https://github.com/P1umPudding/Foodly-FE)

## Features

- **Real-Time Live Editing**: Edit recipes collaboratively with other users in real-time via WebSockets.
- **Offline Sync**: Client changes are cached offline as a change backlog and synchronized when the connection is
  restored, automatically resolving conflicts.
- **Shared Recipes**: Full support for sharing recipes with specific permissions (owners, editors, and viewers).
- **Structured Data**: Supports complex recipe elements including sections, ingredients, tags, images, and user ratings.

## Tech Stack

The backend is built in Rust to ensure high performance, memory safety, and robust concurrency handling.

- **Language**: Rust
- **Web Framework**: [Axum](https://github.com/tokio-rs/axum) (HTTP & WebSockets)
- **Database**: PostgreSQL
- **Database Driver**: [diesel](https://diesel.rs) + [diesel-async](https://github.com/weiznich/diesel_async) (type-safe query builder, async on tokio)
- **Authentication**: JWT via REST endpoint
- **Async Runtime**: Tokio

See the [implementation plan](resources/md/IMPLEMENTATION_PLAN.md) for more details on the architecture and design
decisions.

## Architecture

- **WebSocket API**: Primary communication layer for syncing recipe changes and broadcasting updates to subscribed
  clients.
- **REST API**: Handles initial connection bootstrapping, such as authentication (`/api/v1/auth/login`).
- **Sync Strategy**: Custom backlog processing. The server applies offline changes sequentially and drops incoming
  conflicting changes to maintain a consistent state.

## Installation & Setup

To get a local development environment running with mock data, follow these steps:

1. **Start the database:**
   We use Docker Compose to spin up a local PostgreSQL instance.
   ```bash
   docker compose up -d
   ```
2. **Setup Tables:**
   Migrations are applied automatically at server startup — each `.sql` file in `src/db/migrations/` is embedded into the binary and executed idempotently on the database. No manual table setup is required.

3. **Seed the database (Optional):**
   Run the seed binary to populate the database with mock recipes and users.
   It generates pepper-bound argon2id password hashes at seed time, so the
   seeded users can actually log in (password: `password123`):
   ```bash
   cargo run --bin seed
   ```

4. **Run the server:**
   `JWT_SECRET` and `PASSWORD_PEPPER` are auto-generated on first run and
   persisted to `.env` (see `src/main.rs` `bootstrap_secrets`). Ensure
   `.env` exists (copy from `.env.example`), then run:
   ```bash
   cargo run
   ```

## Production

The production stack (Caddy with HTTPS for `api.<domain>`, backend, Postgres) lives in [`deploy/`](deploy/):

```bash
cp deploy/.env.prod.example deploy/.env.prod   # fill in domain, DB password, secrets
docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod up -d --build
```

Registration is invite-only by default (`REGISTRATION_MODE=invite`). Create single-use codes and check who used them:

```bash
docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod exec backend invite create --count 3 --note "Familie"
docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod exec backend invite list
```

Locally: `cargo run --bin invite -- create`. The FE accepts links like `https://<domain>/register?code=K7M2QX9PAB`.

Nightly encrypted backups to Cloudflare R2 and the restore procedure: [`deploy/BACKUP.md`](deploy/BACKUP.md).

`GET /api/v1/health` reports whether the API can reach its database. The full VM setup guide is
`docs/deployment.md` in the frontend repo (P1umPudding/Foodly-FE).

## License

See the [LICENSE](LICENSE) file for more information.
