#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
python3 -m venv .venv
.venv/bin/pip install -r python/requirements.lock.txt
cargo build --locked
./scripts/dashboard.sh
