#!/usr/bin/env bash
# Regenerate the committed `.sqlx/` query data (used when building without a database,
# e.g. in CI and Docker). Needs the dev database running and migrated.
# Run from site/ after changing any `sqlx::query!` call or migration.
set -euo pipefail
cd "$(dirname "$0")/.."
set -a; [ -f .env ] && . ./.env; set +a
rm -rf .sqlx
mkdir .sqlx
touch src/lib.rs   # force the macros to re-run so every query is recorded
SQLX_OFFLINE=false SQLX_OFFLINE_DIR="$PWD/.sqlx" cargo check --all-targets
echo "wrote $(ls .sqlx | wc -l | tr -d ' ') query files to .sqlx/"
