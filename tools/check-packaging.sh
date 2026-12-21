#!/usr/bin/env bash
# Checks that every program the workspace builds ([[bin]] in crates/*/Cargo.toml) is installed by
# packaging/stage.sh and listed in both rpm file lists. A program that the tests run from the
# build folder but no package installs (the audio engine was missing this way) fails here.
# The version in the recipes must be the one in Cargo.toml (packaging/version.sh --check).
# Developer tools in dev_only are the other way round: no package may install them.
# Stages into a temporary folder from empty stand-in binaries; builds nothing.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

# Developer tools that are never packaged.
dev_only=()

mapfile -t all < <(awk '/^\[\[bin\]\]/{b=1; next} b && /^name *=/{gsub(/.*= *"|".*/, ""); print; b=0}' crates/*/Cargo.toml | sort -u)
bins=()
for b in "${all[@]}"; do
  [[ " ${dev_only[*]} " == *" $b "* ]] || bins+=("$b")
done
[ "${#bins[@]}" -gt 0 ] || { echo "check-packaging: no [[bin]] found" >&2; exit 1; }

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"
for b in "${all[@]}"; do : > "$tmp/bin/$b"; done
bash packaging/stage.sh "$tmp/stage" --only all --bin-dir "$tmp/bin" > /dev/null

fail=0
# The version is written once, in Cargo.toml; the files that must repeat it have to agree.
packaging/version.sh --check || fail=1
for b in "${bins[@]}"; do
  if [ -z "$(find "$tmp/stage" -type f -name "$b" -print -quit)" ]; then
    echo "check-packaging: $b is built but packaging/stage.sh does not install it" >&2; fail=1
  fi
  for f in packaging/fedora/norse-voice.spec packaging/podman/in-container.sh; do
    grep -qE "/$b\$" "$f" || { echo "check-packaging: $b is missing from the rpm file list in $f" >&2; fail=1; }
  done
done
# The polkit policy is in both rpm file lists, and names the update helper where it is staged.
policy=no.norsesoftware.norse-voice.policy
for f in packaging/fedora/norse-voice.spec packaging/podman/in-container.sh; do
  grep -q "/$policy\$" "$f" || { echo "check-packaging: $policy is missing from the rpm file list in $f" >&2; fail=1; }
done
for dir in /usr/libexec/norse-voice /usr/lib/norse-voice; do
  bash packaging/stage.sh "$tmp/policy$dir" --only main --bin-dir "$tmp/bin" --worker-dir "$dir" > /dev/null
  named="$(sed -n 's/.*exec\.path">\([^<]*\)<.*/\1/p' "$tmp/policy$dir/usr/share/polkit-1/actions/$policy")"
  if [ "$named" != "$dir/norse-voice-update-helper" ] || [ ! -f "$tmp/policy$dir$named" ]; then
    echo "check-packaging: the policy names $named, but the helper is staged in $dir" >&2; fail=1
  fi
done
for b in "${dev_only[@]}"; do
  [[ " ${all[*]} " == *" $b "* ]] || { echo "check-packaging: dev_only lists $b, which no crate builds" >&2; fail=1; }
  if [ -n "$(find "$tmp/stage" -name "$b" -print -quit)" ]; then
    echo "check-packaging: $b is a developer tool, but packaging/stage.sh installs it" >&2; fail=1
  fi
  for f in packaging/fedora/norse-voice.spec packaging/podman/in-container.sh packaging/arch/PKGBUILD \
           packaging/slackware/norse-voice.SlackBuild; do
    [ -f "$f" ] || continue
    if grep -q -- "$b" "$f"; then
      echo "check-packaging: $b is a developer tool, but $f names it" >&2; fail=1
    fi
  done
done
[ "$fail" -eq 0 ] && echo "packaging: ok (${#bins[@]} programs, ${#dev_only[@]} developer tool(s) left out)"
exit "$fail"
