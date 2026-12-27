#!/usr/bin/env bash
# Check every committed lockfile for known advisories: each Cargo.lock, with the
# exceptions in .cargo/audit.toml, and what the npm packages ship. All are
# checked before failing, so one run names them all.
set -euo pipefail
cd "$(dirname "$0")/.."

failed=()
while IFS= read -r lock; do
  echo "== $lock"
  cargo audit --file "$lock" || failed+=("$lock")
done < <(git ls-files '*Cargo.lock')
while IFS= read -r lock; do
  echo "== $lock"
  (cd "$(dirname "$lock")" && npm audit --omit=dev --audit-level=high) || failed+=("$lock")
done < <(git ls-files '*package-lock.json')

if ((${#failed[@]})); then
  echo "Advisories found in: ${failed[*]}" >&2
  exit 1
fi
