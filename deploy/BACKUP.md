# Backups

Every night a systemd timer on the VM runs the `backup` compose service:

1. `pg_dump --format=custom` of the `postgres` service,
2. `restic backup` of that dump, the `images` volume and `deploy/.env.prod`,
3. `restic forget --keep-daily 7 --keep-weekly 4 --keep-monthly 6 --prune`.

The restic repository lives in Cloudflare R2 (S3-compatible, 10 GB free) and is encrypted with `RESTIC_PASSWORD`.
A failed run exits non-zero (visible in `journalctl`). If `BACKUP_NOTIFY_URL` is set, `foodly-backup-notify.service`
(`OnFailure=`) POSTs the last log lines there (e.g. an [ntfy](https://ntfy.sh) topic) — also when the run fails before
the backup script starts (image build, Postgres, Docker daemon).

> **Keep `RESTIC_PASSWORD` outside the VM too** (password manager of both owners). Without it the backup cannot be
> decrypted, and if the VM is gone, `.env.prod` with the password is only inside the backup.

All commands below run in `deploy/` on the VM. `dc` is short for:

```bash
alias dc='docker compose -f docker-compose.prod.yml --env-file .env.prod'
```

## Setup (once)

1. **R2 bucket:** Cloudflare dashboard → R2 → *Create bucket*, e.g. `foodly-backup` (location: automatic or EU).
2. **API token:** R2 → *Manage R2 API Tokens* → *Create API token*, permission *Object Read & Write*, limited to
   this bucket. Note the *Access Key ID*, the *Secret Access Key* and the S3 endpoint
   `https://<account-id>.r2.cloudflarestorage.com`.
3. **`.env.prod`:** fill in the backup block (see `.env.prod.example`):
   ```
   RESTIC_REPOSITORY=s3:https://<account-id>.r2.cloudflarestorage.com/foodly-backup
   RESTIC_PASSWORD=<openssl rand -hex 32>
   AWS_ACCESS_KEY_ID=<access key id>
   AWS_SECRET_ACCESS_KEY=<secret access key>
   BACKUP_NOTIFY_URL=            # optional, e.g. https://ntfy.sh/<secret-topic>
   ```
4. **Initialise the repository:**
   ```bash
   dc --profile backup run --rm --build --entrypoint restic backup init
   ```
5. **Install the timer** (the units assume the repo is cloned to `/home/ubuntu/foodly-backend` and the backup runs as
   `ubuntu`, who must be in the `docker` group; adjust `User=`/`WorkingDirectory=` in both services otherwise):
   ```bash
   sudo cp systemd/foodly-backup.service systemd/foodly-backup-notify.service systemd/foodly-backup.timer \
     /etc/systemd/system/
   sudo systemctl daemon-reload
   sudo systemctl enable --now foodly-backup.timer
   systemctl list-timers foodly-backup.timer      # next run: 03:30 plus up to 20 min random delay
   sudo systemctl start foodly-backup-notify.service   # optional: test notification
   ```
   `Persistent=true` catches up a missed run after the VM was off.

## Manual run and checks

```bash
sudo systemctl start foodly-backup.service      # same as the timer
journalctl -u foodly-backup.service -n 50       # log of the last runs
dc --profile backup run --rm backup             # or directly, without systemd
dc --profile backup run --rm --entrypoint restic backup snapshots
```

A missing `RESTIC_PASSWORD` (or any other required variable) aborts before anything is dumped or uploaded.

## Restore on an empty machine

Inside a snapshot the files are stored under the paths of the backup container:
`/backup/dump/foodly.dump`, `/data/images/…` and `/backup/env/.env.prod`.

1. Set up the new machine (FE repo `docs/deployment.md`, steps 2–3) and clone this repo. Do **not** start the stack yet.
2. Fetch the latest snapshot with the official restic image (credentials from the password manager):
   ```bash
   cd foodly-backend/deploy
   export RESTIC_REPOSITORY=s3:https://<account-id>.r2.cloudflarestorage.com/foodly-backup
   export RESTIC_PASSWORD=… AWS_ACCESS_KEY_ID=… AWS_SECRET_ACCESS_KEY=…
   docker run --rm -e RESTIC_REPOSITORY -e RESTIC_PASSWORD -e AWS_ACCESS_KEY_ID -e AWS_SECRET_ACCESS_KEY \
     -v "$PWD/restore:/restore" restic/restic restore latest --target /restore
   sudo cp restore/backup/env/.env.prod .env.prod && sudo chown "$USER": .env.prod && chmod 600 .env.prod
   ```
   The restored files belong to root (the restic container runs as root), hence `sudo`. `restore/` is gitignored.
   Adjust `API_DOMAIN` in `.env.prod` if the domain changes.
3. Start only Postgres (empty volume), wait until it is healthy (first-time init takes a moment), then load the dump.
   `--single-transaction --exit-on-error` makes a broken restore fail loudly instead of leaving half the data:
   ```bash
   dc up -d --wait postgres
   sudo cat restore/backup/dump/foodly.dump | dc exec -T postgres sh -c \
     'pg_restore -U "$POSTGRES_USER" -d "$POSTGRES_DB" --no-owner --single-transaction --exit-on-error'
   ```
4. Copy the images into the (empty) `images` volume:
   ```bash
   dc run --rm --no-deps -v "$PWD/restore/data/images:/restore:ro" --entrypoint sh backend \
     -c 'cp -r /restore/. /data/images/'
   ```
5. Start everything and check:
   ```bash
   dc up -d --build
   curl https://<api-domain>/api/v1/health        # {"status":"ok"}
   ```
   Log in with an existing account in the app, open a recipe with a picture.
6. Delete `restore/` (it contains `.env.prod` in plain text and belongs to root): `sudo rm -rf restore`.

Then point DNS (`api.<domain>`) at the new machine and reinstall the timer (setup step 5).

## Restore probe

A backup only counts once a restore has worked. Do the probe after setup and then every few months, on a machine
**other than the production VM** (a laptop with Docker is fine; the compose network uses a fixed subnet, so a
second stack on the VM would collide):

1. Clone the repo, copy the production `.env.prod`, then follow "Restore on an empty machine" steps 2–5 with
   `API_DOMAIN=localhost`.
2. `curl -k https://localhost/api/v1/health` returns 200, a known user can log in, a recipe and a picture
   (`GET /api/v1/images/<hash>`) load.
3. Clean up on that machine: `dc down -v` and `sudo rm -rf restore` (**never run `down -v` on the production VM**).

### Probe without R2

`backup/compose.s3-test.yml` adds a throwaway local S3 server, so backup and restore can be tried without cloud
credentials:

```bash
alias dct='docker compose -f docker-compose.prod.yml -f backup/compose.s3-test.yml --env-file .env.prod'
dct --profile backup run --rm --build --entrypoint restic backup init
dct --profile backup run --rm backup
dct --profile backup run --rm --entrypoint restic backup ls latest   # dump, images, .env.prod
```

The test repository lives in the `s3_test_data` volume. Remove only that (never `down -v` on the VM, it would also
delete the database and image volumes):

```bash
dct --profile backup rm -sf s3
docker volume rm foodly_s3_test_data
```
