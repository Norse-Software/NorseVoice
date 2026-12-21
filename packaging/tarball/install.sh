#!/bin/sh
# Installs the files next to this script into the system, or into the folder given as $1.
# For distributions without a package of their own; run it with sudo.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
dest="${1:-}"
cd "$here"
find usr etc -type f | while IFS= read -r f; do
  if [ -x "$f" ]; then mode=0755; else mode=0644; fi
  install -D -m "$mode" "$f" "${dest%/}/$f"
done
if [ -z "${dest%/}" ] && command -v udevadm >/dev/null 2>&1; then
  udevadm control --reload || true
  udevadm trigger --subsystem-match=usb || true
fi
echo "Norse Voice is installed. Start it from the menu, or with: norse-voice"
