#!/bin/sh
set -eu
mkdir -p /app/var/data /app/var/models
# Refuse to trade until the experiment state has been migrated and explicitly marked ready.
# Starting without it would create a fresh database against an account another host may be using.
if [ ! -f /app/var/READY ]; then
  echo "Waiting for migration: upload data/ and models/, then create /app/var/READY and restart."
  exec sleep infinity
fi
exec paper-lab "$@"
