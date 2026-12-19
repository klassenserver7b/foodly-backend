#!/usr/bin/env bash
# Pulls the fork's `production` branch onto this VM and redeploys the backend when it moved.
# Run by deploy/systemd/foodly-update.timer every 5 minutes (output → journal: journalctl -u foodly-update).
#
#   deploy/auto-update.sh            # deploy if origin/production changed
#   DRY_RUN=1 deploy/auto-update.sh  # only fetch and say what would happen
#
# A failed build leaves the running container alone and keeps .deployed-commit at the old SHA, so the next run tries
# again. Every deploy starts with a full backup; if it fails, nothing is deployed. A deploy only counts once /api/v1/health reports the new commit with status ok. No automatic rollback.
set -euo pipefail

DEPLOY_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEPLOYED_FILE="$DEPLOY_DIR/.deployed-commit"
LOCK_FILE="$DEPLOY_DIR/.auto-update.lock"
HEALTH_TIMEOUT_SECONDS="${HEALTH_TIMEOUT_SECONDS:-180}"
DRY_RUN="${DRY_RUN:-0}"

log() { printf '%s\n' "$*"; }

compose() {
  docker compose -f "$DEPLOY_DIR/docker-compose.prod.yml" --env-file "$DEPLOY_DIR/.env.prod" "$@"
}

# The health body of the running backend, empty while it isn't answering (yet).
health_body() {
  compose exec -T backend curl -sS -m 5 http://127.0.0.1:8080/api/v1/health 2>/dev/null || true
}

# A full backup (database dump, images, .env.prod → R2) right before a deploy, the same one-shot the nightly
# foodly-backup.timer runs: a release may carry migrations, and the last nightly snapshot can be almost a day old.
# SKIP_PRE_DEPLOY_BACKUP=1 skips it (e.g. a manual redeploy right after a manual backup).
pre_deploy_backup() {
  if [[ "${SKIP_PRE_DEPLOY_BACKUP:-0}" == "1" ]]; then
    log "pre-deploy backup skipped (SKIP_PRE_DEPLOY_BACKUP=1)"
    return 0
  fi
  log "pre-deploy backup"
  compose --profile backup run --rm --build backup
}

# Keeps the VM's disk from filling up with every release (old Rust base layers ~1.7 GB each, Foodly-FE #779): build cache
# down to 1500 MB, dangling images gone. Never -a, no volume or system prune: the restic cache volume stays. Only runs
# after a successful deploy; a failure here is logged and never fails the deploy.
cleanup_docker() {
  local cmd out
  for cmd in "builder prune -f --keep-storage 1500MB" "image prune -f"; do
    if [[ "$DRY_RUN" == "1" ]]; then
      log "dry run: docker $cmd"
      continue
    fi
    # shellcheck disable=SC2086 # $cmd is a fixed list of words
    if out="$(docker $cmd 2>&1)"; then
      log "cleanup: docker $cmd: $(grep -i 'reclaimed' <<<"$out" || printf 'done')"
    else
      log "cleanup: docker $cmd failed: ${out:-no output}"
    fi
  done
  return 0
}

wait_for_health() {
  local sha="$1" deadline body
  deadline=$((SECONDS + HEALTH_TIMEOUT_SECONDS))
  while ((SECONDS < deadline)); do
    body="$(health_body)"
    if [[ "$body" == *"\"commit\":\"$sha\""* && "$body" == *'"status":"ok"'* ]]; then
      return 0
    fi
    sleep 5
  done
  log "health check did not report commit $sha with status ok within ${HEALTH_TIMEOUT_SECONDS}s (last answer: ${body:-none})"
  compose ps backend || true
  compose logs --tail 30 backend || true
  return 1
}

main() {
  # systemd never starts the oneshot twice; the lock is for a manual run next to the timer's.
  exec 9>"$LOCK_FILE"
  if ! flock -n 9; then
    log "another update is still running, skipping"
    return 0
  fi

  cd "$DEPLOY_DIR"
  git fetch --quiet origin production
  local target deployed
  target="$(git rev-parse origin/production)"
  deployed="$(cat "$DEPLOYED_FILE" 2>/dev/null || true)"
  if [[ "$target" == "$deployed" ]]; then
    # Nothing to do: stay silent, the timer runs every 5 minutes.
    [[ "$DRY_RUN" == "1" ]] && log "dry run: up to date at $target"
    return 0
  fi

  # Local edits to tracked files would survive the checkout and end up in the image under a clean SHA.
  local dirty
  dirty="$(git status --porcelain --untracked-files=no)"
  if [[ -n "$dirty" ]]; then
    log "local changes in tracked files, not deploying $target:"
    log "$dirty"
    return 1
  fi

  if [[ "$DRY_RUN" == "1" ]]; then
    log "dry run: would deploy $target (running: ${deployed:-none})"
    log "dry run: pre-deploy backup (docker compose ... --profile backup run --rm --build backup)"
    log "dry run: git checkout --detach $target"
    log "dry run: FOODLY_COMMIT=$target docker compose -f docker-compose.prod.yml --env-file .env.prod build backend"
    log "dry run: docker compose ... up -d, then wait up to ${HEALTH_TIMEOUT_SECONDS}s for /api/v1/health"
    log "dry run: after a successful deploy:"
    cleanup_docker
    return 0
  fi

  log "deploying $target (running: ${deployed:-none})"
  # Before the checkout, so the backup runs with the compose file and backup image of the running deploy.
  if ! pre_deploy_backup; then
    log "pre-deploy backup failed; not deploying $target, the running backend stays as it is, next run retries"
    return 1
  fi
  git checkout --quiet --detach "$target"
  if ! FOODLY_COMMIT="$target" compose build backend; then
    log "build of $target failed; the running backend stays as it is, next run retries"
    return 1
  fi
  FOODLY_COMMIT="$target" compose up -d
  wait_for_health "$target"
  printf '%s\n' "$target" >"$DEPLOYED_FILE"
  log "deployed $target"
  cleanup_docker
}

# Everything runs from main: the checkout above can replace this file, and bash reads a script while it runs.
main "$@"
exit $?
