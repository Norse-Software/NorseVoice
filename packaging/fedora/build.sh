#!/usr/bin/env bash
# Builds Norse Voice from source with rpmbuild and norse-voice.spec, on Fedora, RHEL's relatives and
# openSUSE. Run it as yourself, from any folder; it never uses sudo. See README.md next to it.
#   packaging/fedora/build.sh [output folder]      (default: dist/ in the source tree)
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
out="${1:-$root/dist}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
command -v rpmbuild >/dev/null || { echo "rpmbuild is missing; see README.md in $here" >&2; exit 1; }
nodeps=()
# Rust from rustup is not a package, so rpmbuild cannot see it.
if ! rpm -q --whatprovides 'cargo >= 1.95' >/dev/null 2>&1 && command -v cargo >/dev/null; then
  echo "Using $(cargo --version) from $(command -v cargo); rpmbuild's own check of the build packages is off." >&2
  nodeps=(--nodeps)
fi
top="$(mktemp -d "${TMPDIR:-/var/tmp}/norse-voice-rpm.XXXXXX")"
trap 'chmod -R u+w "$top"; rm -rf "$top"' EXIT
mkdir -p "$top/SOURCES"
bash "$root/packaging/source-tarball.sh" "$top/SOURCES"
rpmbuild -bb "${nodeps[@]}" --define "_topdir $top" "$here/norse-voice.spec"
find "$top/RPMS" -name '*.rpm' -exec cp {} "$out/" \;
echo
echo "Done. The packages are in $out:"
find "$out" -maxdepth 1 -name 'norse-voice*.rpm' -printf '  %f\n' | sort
