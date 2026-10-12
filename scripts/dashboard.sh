#!/bin/sh
set -eu
cd "$(dirname "$0")/../dashboard"
# Optional: NODE_HOME=/path/to/node ./scripts/dashboard.sh to use a specific Node install.
if [ -n "${NODE_HOME:-}" ]; then
  export PATH="$NODE_HOME/bin:$PATH"
fi
if command -v pnpm >/dev/null 2>&1; then
  CI=true pnpm install --frozen-lockfile
  pnpm run build
elif command -v corepack >/dev/null 2>&1; then
  CI=true corepack pnpm install --frozen-lockfile
  corepack pnpm run build
else
  npm install
  npm run build
fi
