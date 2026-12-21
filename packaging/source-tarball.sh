#!/usr/bin/env bash
# Makes NorseVoice-<version>.tar.gz from this source tree, laid out like the archive GitHub makes
# for a release. The Fedora, openSUSE and Slackware recipes start from it.
# usage: source-tarball.sh <output folder> [--vendor]
#   --vendor  puts every crate in the archive, so the build needs no network
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="${1:?usage: source-tarball.sh <output folder> [--vendor]}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
top="NorseVoice-$("$root/packaging/version.sh")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/$top"
if [ -e "$root/.git" ] && command -v git >/dev/null; then
  (cd "$root" && git ls-files -z | tar --null -T - -cf -) | tar -C "$work/$top" -xf -
else
  tar -C "$root" --exclude=./target --exclude=./dist --exclude=./vendor-crates -cf - . \
    | tar -C "$work/$top" -xf -
fi
if [ "${2:-}" = --vendor ]; then
  (cd "$work/$top" && cargo vendor --locked vendor-crates > vendor-config.toml)
fi
tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner -czf "$out/$top.tar.gz" "$top"
echo "$out/$top.tar.gz"
