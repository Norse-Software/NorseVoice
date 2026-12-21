#!/usr/bin/env bash
# Installs the packages of a release in clean containers, one per distribution, and writes a table
# of what worked. Each container is thrown away; nothing on this computer is touched.
#
# usage: test-install.sh <folder with the release files> [distribution...]
#   NORSE_VOICE_OLD  a folder with packages of an older version, to test the upgrade from
#   NORSE_VOICE_LOGS where the logs and results.md go (default: a new folder under /tmp)
#
# What each container does is in test-in-container.sh.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dir="$(cd "${1:?usage: test-install.sh <folder with the release files> [distribution...]}" && pwd)"
shift
version="$("$here/../version.sh")"
logs="${NORSE_VOICE_LOGS:-$(mktemp -d "${TMPDIR:-/tmp}/norse-voice-install.XXXXXX")}"
mkdir -p "$logs"

# name | how packages are installed there | image
all=(
  "Ubuntu 22.04|apt|docker.io/library/ubuntu:22.04"
  "Ubuntu 24.04|apt|docker.io/library/ubuntu:24.04"
  "Debian 12|apt|docker.io/library/debian:12"
  "Debian 13|apt|docker.io/library/debian:13"
  "Fedora 44|dnf|docker.io/library/fedora:44"
  "Fedora 45|dnf|docker.io/library/fedora:45"
  "AlmaLinux 9|dnf|docker.io/library/almalinux:9"
  "openSUSE Tumbleweed|zypper|registry.opensuse.org/opensuse/tumbleweed:latest"
  "Arch Linux|pacman|docker.io/library/archlinux:base-devel"
  # Not an official image: Slackware has none. Made by a Slackware contributor from the
  # distribution's own signed packages; it only ever sees the files of the release.
  "Slackware 15.0|slackware|docker.io/aclemons/slackware:15.0"
)
steps=(install libraries service engine worker updater window remove upgrade)

mounts=(-v "$dir:/release:ro" -v "$here:/test:ro")
[ -z "${NORSE_VOICE_OLD:-}" ] || mounts+=(-v "$(cd "$NORSE_VOICE_OLD" && pwd):/old:ro")

table="$logs/results.md"
{
  echo "| Distribution | glibc | PipeWire | ${steps[*]} |" | sed 's/ \([a-z]*\)\b/ \1/g; s/\([a-z]\) \([a-z]\)/\1 | \2/g'
  printf '|---|---|---'; printf '|---%.0s' "${steps[@]}"; echo '|'
} > "$table"
failed=0
for entry in "${all[@]}"; do
  IFS='|' read -r name how image <<<"$entry"
  if [ $# -gt 0 ]; then
    chosen=0
    for want in "$@"; do [[ "${name,,}" == *"${want,,}"* ]] && chosen=1; done
    [ "$chosen" = 1 ] || continue
  fi
  log="$logs/$(tr 'A-Z ' 'a-z-' <<<"$name").log"
  echo "== $name (log: $log)"
  podman run --rm --security-opt label=disable --hostname test "${mounts[@]}" \
    -e VERSION="$version" -e HOW="$how" "$image" bash /test/test-in-container.sh > "$log" 2>&1 || true
  row="| $name | $(sed -n 's/^INFO glibc //p' "$log" | tail -n1) | $(sed -n 's/^INFO pipewire //p' "$log" | tail -n1) |"
  for s in "${steps[@]}"; do
    r="$(sed -n "s/^RESULT $s //p" "$log" | tail -n1)"
    row+=" ${r:-not run} |"
    case "$r" in pass|skipped*) ;; *) failed=1; echo "   $s: ${r:-not run}" ;; esac
  done
  echo "$row" >> "$table"
done
echo
cat "$table"
exit "$failed"
