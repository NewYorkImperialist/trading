#!/bin/sh
# Read-only checkup of the live bots: scores vs random, live trading costs, crypto fees, market-making data, promotion verdicts.
# Uses an existing dashboard tunnel on 8080 if one is up, otherwise opens a temporary one on 18080.
set -eu
cd "$(dirname "$0")/.."
URL=http://127.0.0.1:8080
PROXY=
if ! curl -s -m 5 -o /dev/null "$URL/api/status"; then
  URL=http://127.0.0.1:18080
  fly proxy 18080:8080 -a paper-lab-jl >/dev/null 2>&1 &
  PROXY=$!
  trap 'kill $PROXY 2>/dev/null' EXIT INT TERM
  for _ in $(seq 30); do curl -s -m 2 -o /dev/null "$URL/api/status" && break; sleep 1; done
fi
.venv/bin/python python/checkup.py --url "$URL" "$@"
