#!/bin/sh
# Deploy committed main to Fly from a clean temporary worktree, so local build output (desktop/, target/,
# worktrees) never enters the build context. Run after the close: scripts/deploy.sh
set -e
APP="${FLY_APP:-paper-lab-jl}"
cd "$(dirname "$0")/.."
WT="$(mktemp -d)/deploy"
git worktree add -q --detach "$WT" main
trap 'git worktree remove --force "$WT"' EXIT
cd "$WT"
echo "deploying $(git log --oneline -1) to $APP"
fly deploy -a "$APP" --remote-only
