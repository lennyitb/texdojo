#!/bin/sh
# TeX dojo self-updater: if origin's `deploy` branch (moved by CI after the
# checks pass on main) has new commits, fast-forward this checkout and rebuild.
# Run by texdojo-autodeploy.timer as root (docker needs it); git runs as the
# checkout's owner. Settings come from the environment (see the .service file).
set -eu

REPO_DIR=${TEXDOJO_REPO_DIR:?set TEXDOJO_REPO_DIR to the texdojo checkout}
BRANCH=${TEXDOJO_DEPLOY_BRANCH:-deploy}
OWNER=$(stat -c %U "$REPO_DIR")
OWNER_HOME=$(getent passwd "$OWNER" | cut -d: -f6)

# git runs as the checkout's owner, with their HOME, so it uses their git
# credentials or SSH key (which must work without a passphrase prompt).
as_owner() { runuser -u "$OWNER" -- env HOME="$OWNER_HOME" "$@"; }
log() { echo "texdojo-autodeploy: $*"; }

cd "$REPO_DIR"
exec 9>/run/texdojo-autodeploy.lock
flock -n 9 || { log "another update is running"; exit 0; }

as_owner git fetch --quiet origin "$BRANCH"
current=$(as_owner git rev-parse HEAD)
target=$(as_owner git rev-parse FETCH_HEAD)
[ "$current" = "$target" ] && exit 0
# Don't retry a commit that already failed to start; wait for the next one.
failed_file=/var/lib/texdojo-autodeploy.failed
[ "$(cat "$failed_file" 2>/dev/null)" = "$target" ] && exit 0

if ! as_owner git merge-base --is-ancestor HEAD FETCH_HEAD; then
    log "local checkout has commits that $BRANCH doesn't; not updating (fix by hand)"
    exit 1
fi
if [ -n "$(as_owner git status --porcelain --untracked-files=no)" ]; then
    log "local checkout has uncommitted changes to tracked files; not updating"
    exit 1
fi

log "updating $(echo "$current" | cut -c1-10) -> $(echo "$target" | cut -c1-10)"
as_owner git merge --quiet --ff-only FETCH_HEAD
if docker compose up -d --build --remove-orphans; then
    log "running $(echo "$target" | cut -c1-10)"
else
    log "docker compose failed at $(echo "$target" | cut -c1-10); rolling the checkout back"
    as_owner git reset --quiet --hard "$current"
    echo "$target" > "$failed_file"
    docker compose up -d --build
    exit 1
fi
# Drop the untagged server images that rebuilds leave behind.
docker image prune -f >/dev/null 2>&1 || true
