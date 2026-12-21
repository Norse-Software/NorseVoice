#!/usr/bin/env bash
# Single source of truth for the Norse Voice install layout (PREFIX=/usr).
# Usage: stage.sh <destdir> [--only main|enhance|all] [--bin-dir <dir>] [--worker-dir <dir>] [--license-dir <abs path inside destdir>]
#   --only         which part to stage: main, enhance, or all (default: all)
#   --bin-dir      where the built binaries are (default: ${CARGO_TARGET_DIR:-<repo>/target}/release)
#   --worker-dir   where the helper programs go: norse-voice-engine and norse-voice-update-helper
#                  (main) and norse-voice-enhance (enhance); norse-voiced looks next to itself, then
#                  in /usr/libexec/norse-voice and /usr/lib/norse-voice (default:
#                  /usr/libexec/norse-voice; Arch: /usr/lib/norse-voice)
#   --license-dir  where LICENSE goes (default: /usr/share/licenses/norse-voice, or .../norse-voice-enhance for --only enhance)
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/.." && pwd)"
files="$here/files"

destdir=""
only="all"
bindir="${CARGO_TARGET_DIR:-$root/target}/release"
workerdir="/usr/libexec/norse-voice"
licdir=""
while [ $# -gt 0 ]; do
  case "$1" in
    --only) only="${2:?--only needs main|enhance|all}"; shift 2 ;;
    --bin-dir) bindir="${2:?--bin-dir needs a value}"; shift 2 ;;
    --worker-dir) workerdir="${2:?--worker-dir needs a value}"; shift 2 ;;
    --license-dir) licdir="${2:?--license-dir needs a value}"; shift 2 ;;
    -h|--help) sed -n '2,10p' "${BASH_SOURCE[0]}"; exit 0 ;;
    -*) echo "stage.sh: unknown option $1" >&2; exit 2 ;;
    *) destdir="$1"; shift ;;
  esac
done
[ -n "$destdir" ] || { echo "usage: stage.sh <destdir> [--only main|enhance|all] [--bin-dir <dir>] [--worker-dir <dir>]" >&2; exit 2; }
case "$only" in
  main|enhance|all) ;;
  *) echo "stage.sh: --only must be main, enhance, or all (got $only)" >&2; exit 2 ;;
esac

if [ -z "$licdir" ]; then
  if [ "$only" = "enhance" ]; then
    licdir="/usr/share/licenses/norse-voice-enhance"
  else
    licdir="/usr/share/licenses/norse-voice"
  fi
fi

missing=0
need() { [ -f "$1" ] || { echo "stage.sh: missing file: $1" >&2; missing=1; }; }

# Every [[bin]] in the workspace is in exactly one of these lists (tools/check-packaging.sh checks it).
bins=(norse-voice norse-voiced norse-voice-ctl norse-voice-mcp norse-voice-re)
# Started by norse-voiced (the engine) or by pkexec (the update helper), never by a person: not on
# PATH.
helpers=(norse-voice-engine norse-voice-update-helper)
policy=no.norsesoftware.norse-voice.policy
if [ "$only" = "main" ] || [ "$only" = "all" ]; then
  for b in "${bins[@]}" "${helpers[@]}"; do need "$bindir/$b"; done
  need "$files/70-norse-voice.rules"
  need "$files/norse-voice.desktop"
  need "$files/norse-voice-tray.desktop"
  need "$files/norse-voiced.service"
  need "$files/norse-voice-tray.service"
  need "$files/norse-voice.metainfo.xml"
  need "$files/$policy"
  [ -d "$files/icons/hicolor" ] || { echo "stage.sh: missing directory: $files/icons/hicolor" >&2; missing=1; }
fi
if [ "$only" = "enhance" ] || [ "$only" = "all" ]; then
  need "$bindir/norse-voice-enhance"
fi
need "$root/LICENSE"
[ "$missing" -eq 0 ] || exit 1

d="${destdir%/}"
inst() { # inst <mode> <src> <dest-in-tree>
  install -D -m "$1" "$2" "$d$3"
}

if [ "$only" = "main" ] || [ "$only" = "all" ]; then
  for b in "${bins[@]}"; do inst 0755 "$bindir/$b" "/usr/bin/$b"; done
  for b in "${helpers[@]}"; do inst 0755 "$bindir/$b" "${workerdir%/}/$b"; done
  inst 0644 "$files/70-norse-voice.rules"      /usr/lib/udev/rules.d/70-norse-voice.rules
  inst 0644 "$files/norse-voice.desktop"       /usr/share/applications/norse-voice.desktop
  inst 0644 "$files/norse-voice-tray.desktop"  /etc/xdg/autostart/norse-voice-tray.desktop
  inst 0644 "$files/norse-voiced.service"      /usr/lib/systemd/user/norse-voiced.service
  inst 0644 "$files/norse-voice-tray.service" /usr/lib/systemd/user/norse-voice-tray.service
  inst 0644 "$files/norse-voice.metainfo.xml"  /usr/share/metainfo/norse-voice.metainfo.xml
  # The policy names the update helper by its full path, which differs on Arch.
  inst 0644 "$files/$policy" "/usr/share/polkit-1/actions/$policy"
  sed -i "s|@HELPER_DIR@|${workerdir%/}|" "$d/usr/share/polkit-1/actions/$policy"
  while IFS= read -r -d '' f; do
    rel="${f#"$files/icons/hicolor/"}"
    inst 0644 "$f" "/usr/share/icons/hicolor/$rel"
  done < <(find "$files/icons/hicolor" -type f -print0 | sort -z)
fi

if [ "$only" = "enhance" ] || [ "$only" = "all" ]; then
  inst 0755 "$bindir/norse-voice-enhance" "${workerdir%/}/norse-voice-enhance"
fi

inst 0644 "$root/LICENSE" "$licdir/LICENSE"

echo "stage.sh: staged ($only) into $d"
