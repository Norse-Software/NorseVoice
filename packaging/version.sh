#!/usr/bin/env bash
# The one version of Norse Voice, in the form each package format wants. Read from
# [workspace.package] in Cargo.toml (YEAR.MONTH.N, with -alpha or -beta before a finished one).
#
#   version.sh            26.12.1-alpha    the version itself, tags (v...) and file names
#   version.sh deb        26.12.1~alpha    "~" sorts before the finished 26.12.1
#   version.sh rpm        26.12.1~alpha
#   version.sh arch       26.12.1alpha     pacman sorts letters right after digits first
#   version.sh slackware  26.12.1_alpha    "-" separates the fields of a Slackware file name
#   version.sh --check    fails when a file that has to repeat the version has another one
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
v="$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version *= *"\(.*\)"/\1/p}' "$root/Cargo.toml" | head -n1)"
[[ "$v" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-(alpha|beta)[0-9]*)?$ ]] \
  || { echo "version.sh: no usable version in Cargo.toml (got '$v')" >&2; exit 1; }

case "${1:-}" in
  "") echo "$v" ;;
  deb|rpm) echo "${v/-/\~}" ;;
  arch) echo "${v/-/}" ;;
  slackware) echo "${v/-/_}" ;;
  --check)
    fail=0
    has() { # has <file> <line that must be there>
      grep -qxF -- "$2" "$root/$1" || { echo "version.sh: $1 should have the line: $2" >&2; fail=1; }
    }
    has packaging/arch/PKGBUILD "pkgver=${v/-/}"
    has packaging/fedora/norse-voice.spec "%global upstream $v"
    for p in norse-voice norse-voice-enhance; do
      has "packaging/slackware/$p.SlackBuild" "VERSION=\${VERSION:-$v}"
      has "packaging/slackware/$p.info" "VERSION=\"${v/-/_}\""
      has "packaging/slackware/$p.info" \
        "DOWNLOAD_x86_64=\"https://github.com/Norse-Software/NorseVoice/archive/v$v/NorseVoice-$v.tar.gz\""
    done
    first="$(grep -o '<release version="[^"]*"' "$root/packaging/files/norse-voice.metainfo.xml" | head -n1)"
    [ "$first" = "<release version=\"$v\"" ] \
      || { echo "version.sh: the newest release in norse-voice.metainfo.xml is not $v" >&2; fail=1; }
    awk -v v="$v" '/^name = "nv-core"$/{getline; ok = ($0 == "version = \"" v "\"")} END{exit !ok}' \
      "$root/Cargo.lock" || { echo "version.sh: Cargo.lock is not at $v" >&2; fail=1; }
    [ "$fail" -eq 0 ] && echo "version: ok ($v)"
    exit "$fail" ;;
  *) sed -n '2,10p' "${BASH_SOURCE[0]}" >&2; exit 2 ;;
esac
