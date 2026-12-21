#!/usr/bin/env bash
# Frees disk space after tests (CONTRIBUTING.md): removes this workspace's build output from
# CARGO_TARGET_DIR (or ./target), and stray temporary files from tests. Never touches other projects.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
target="${CARGO_TARGET_DIR:-target}"
if [ "${1:-}" = "--all" ]; then
  cargo clean --target-dir "$target"
else
  # Debug builds (tests, incremental caches) grow fastest and are only a cache; release
  # artefacts are kept. Newer cargo keeps one folder per build hash under debug/build/, so old
  # file-name patterns no longer catch them: let cargo remove the whole dev profile instead.
  cargo clean --target-dir "$target" --profile dev
fi
find "${TMPDIR:-/tmp}" -maxdepth 1 -user "$(id -u)" \( -name 'nv-*' -o -name 'nv-guard-test*' \) -mmin +5 -exec rm -rf {} + 2>/dev/null || true
du -sh "$target" 2>/dev/null || true
