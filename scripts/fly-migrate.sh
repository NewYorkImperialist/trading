#!/bin/sh
# One-time move of the paper experiment from this machine to Fly. Run after market close.
set -eu
cd "$(dirname "$0")/.."
APP="${FLY_APP:-paper-lab-jl}"
if [ -f data/paper.pid ] && ps -p "$(cat data/paper.pid)" >/dev/null 2>&1; then
  echo "Local paper service is still running. Stop it first: ./scripts/stop.sh paper" >&2
  exit 1
fi
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FILES="$(cd . && ls data/paper.sqlite data/paper.sqlite-wal data/paper.sqlite-shm data/history.json \
  data/backtest.json data/control-token data/corporate-actions-sample.json 2>/dev/null) models"
COPYFILE_DISABLE=1 tar -czf "$TMP/state.tgz" $FILES
echo "Uploading: $FILES"
fly ssh sftp put -a "$APP" "$TMP/state.tgz" /app/var/state.tgz
fly ssh console -a "$APP" -C "sh -c 'cd /app/var && tar -xzf state.tgz && rm state.tgz && touch READY && ls -la data models'"
fly apps restart "$APP"
echo "Migrated. Do not start the paper service on this machine again."
