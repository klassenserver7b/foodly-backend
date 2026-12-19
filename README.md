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
FOODLY_COMMIT=$(git rev-parse HEAD) docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod up -d --build
```

Registration is invite-only by default (`REGISTRATION_MODE=invite`). Create single-use codes and check who used them:

```bash
docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod exec backend invite create --count 3 --note "Familie"
docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod exec backend invite list
```

Locally: `cargo run --bin invite -- create`. The FE accepts links like `https://<domain>/register?code=K7M2QX9PAB`.

Tag icons are global and therefore not editable over the API. Set or remove them with the `tag-icon` CLI (the SVG is
read from stdin with `-`):

```bash
docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod exec -T backend tag-icon set Hauptgericht - < hauptgericht.svg
docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod exec backend tag-icon clear Hauptgericht
```

Locally: `cargo run --bin tag-icon -- set Hauptgericht path/to/icon.svg`.

Nightly encrypted backups to Cloudflare R2 and the restore procedure: [`deploy/BACKUP.md`](deploy/BACKUP.md).

`GET /api/v1/health` reports whether the API can reach its database, which commit is running (`commit`) and which
release (`version`, from `Cargo.toml`; history in `CHANGELOG.md`). The full VM setup guide is `docs/deployment.md` in the
frontend repo (P1umPudding/Foodly-FE).

### Releases: the `production` branch

The branch `production` is what runs on the VM. **Release = merge a PR `main` → `production`.** Every 5 minutes a
systemd timer runs [`deploy/auto-update.sh`](deploy/auto-update.sh): if `origin/production` moved, it first runs a full
backup (the same one-shot as the nightly `foodly-backup.timer`; if it fails, nothing is deployed and the next run
retries), then checks it out, builds the backend with that commit, restarts the stack and waits until `/api/v1/health` reports the new commit. A
failed build leaves the old container running and is retried on the next run; there is no automatic rollback.
Setup on the VM, once the `production` branch exists (units assume the repo at `/home/ubuntu/foodly-backend`, user
`ubuntu`; run the script as `ubuntu`, never with sudo, or later runs can't write its files):

```bash
sudo cp deploy/systemd/foodly-update.service deploy/systemd/foodly-update.timer /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now foodly-update.timer
journalctl -u foodly-update -n 50   # log of the last runs
```

`DRY_RUN=1 deploy/auto-update.sh` only fetches and prints what it would do. `SKIP_PRE_DEPLOY_BACKUP=1` skips the backup
(only for a manual redeploy right after a manual backup). The deployed SHA is kept in
`deploy/.deployed-commit` (not in git); delete it to force a redeploy. The first run always rebuilds once.

- The clone stays on a detached `production` commit. It refuses to deploy while tracked files have local edits.
- A manual rebuild needs `FOODLY_COMMIT=$(git rev-parse HEAD)` (see the compose command above), otherwise
  `/api/v1/health` shows `unknown` until the next release.
- `up -d` doesn't restart Caddy for a changed `deploy/Caddyfile`; run
  `docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod restart caddy` after such a release.

### Speicherplatz / Wartung

Each release builds a new image, and Docker's build cache keeps the old layers (a Rust base image is ~1.7 GB per Rust
version). After every **successful** deploy (build, `up -d` and health check passed) `auto-update.sh` therefore runs:

```bash
docker builder prune -f --keep-storage 1500MB   # build cache down to 1.5 GB
docker image prune -f                           # dangling images only, no -a: tagged and running images stay
```

A failed build or health check skips this. A failing prune is only logged (`journalctl -u foodly-update`) and does not
fail the deploy. Deliberately **not** cleaned up: volumes (no `docker volume prune`, no `docker system prune`), so the
backup cache `foodly_restic_cache` and the database stay, and the 4 GB swap file.

Check the usage with `docker system df` (images, build cache, volumes) and `df -h /`. To clean up by hand, run the two
commands above.

Optional, not set up automatically: a builder GC limit in `/etc/docker/daemon.json`,
`{"builder": {"gc": {"enabled": true, "defaultKeepStorage": "2GB"}}}`. It needs `sudo systemctl restart docker`, which
stops the stack for a moment.

## License

See the [LICENSE](LICENSE) file for more information.
