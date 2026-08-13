#!/usr/bin/env bash
#
# deploy.sh - update the share-me deployment.
#
# Pulls the latest images that CI built (ghcr.io/onokashino/share-me-{web,api})
# and recreates the containers on the server. Run it after a push to master has
# finished building the new :latest images on GitHub.
#
# Usage:
#   ./deploy.sh            # or: bash deploy.sh
#
# Override the target with env vars if anything changes:
#   SHARE_ME_SSH=white-share-me \
#   SHARE_ME_DIR=/opt/share-me \
#   SHARE_ME_URL=https://share-me.onokami.space \
#   ./deploy.sh
#
set -euo pipefail

SSH_HOST="${SHARE_ME_SSH:-white-share-me}"
REMOTE_DIR="${SHARE_ME_DIR:-/opt/share-me}"
PUBLIC_URL="${SHARE_ME_URL:-https://share-me.onokami.space}"

echo "==> Updating share-me on ${SSH_HOST}:${REMOTE_DIR}"

ssh "${SSH_HOST}" bash -s <<REMOTE
set -euo pipefail
cd "${REMOTE_DIR}"
echo "--> pulling latest images"
docker compose pull web api
echo "--> recreating containers"
docker compose up -d
echo "--> pruning old images"
docker image prune -f >/dev/null
echo "--> status"
docker compose ps
REMOTE

echo "==> Checking the public site"
curl -fsS -o /dev/null -w "    %{http_code}  ${PUBLIC_URL}\n" "${PUBLIC_URL}/"

echo "==> Done."
