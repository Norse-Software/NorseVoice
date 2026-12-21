#!/usr/bin/env bash
# Stops a commit that would leak personal data or machine paths (CONTRIBUTING.md).
# Checks the files git tracks or has staged; vendor/ is a verbatim copy and is skipped for paths.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
fail=0
files=$(git ls-files --cached --others --exclude-standard | grep -v '^vendor/' || true)
[ -z "$files" ] && exit 0

# Home folders and mount points of a real machine (placeholders like /home/<name> are fine).
if echo "$files" | xargs -d '\n' grep -nE '/(home|Users)/[a-z][a-z0-9_-]+/' 2>/dev/null \
    | grep -vE '/(home|Users)/(exampleuser|user|name)/' | grep -v 'tools/check-hygiene.sh'; then
  echo "error: a real home folder path is in the files above" >&2; fail=1
fi
# E-mail addresses (allowed: noreply and example domains).
if echo "$files" | xargs -d '\n' grep -nE '[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[a-z]{2,}' 2>/dev/null \
    | grep -vE '(lore|patchwork)\.kernel\.org|noreply@|@example\.(com|org)|\.invalid|@anthropic\.com' | grep -v 'tools/check-hygiene.sh'; then
  echo "error: an e-mail address is in the files above" >&2; fail=1
fi
# Captures and firmware.
if echo "$files" | grep -E '\.(pcap|pcapng|bin|dfu)$'; then
  echo "error: captures or firmware images must stay out of git" >&2; fail=1
fi
# Windows PowerShell 5.1 reads a script without a byte order mark as ANSI: keep scripts ASCII.
for f in $(echo "$files" | grep -E '\.ps1$' || true); do
  if LC_ALL=C grep -n '[^[:print:][:space:]]' "$f"; then
    echo "error: $f has non-ASCII characters (PowerShell 5.1 would misread them)" >&2; fail=1
  fi
done
# Every program the workspace builds must be in a package.
tools/check-packaging.sh || fail=1
[ "$fail" -eq 0 ] && echo "hygiene: ok"
exit "$fail"
