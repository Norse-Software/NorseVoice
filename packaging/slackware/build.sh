#!/bin/bash
# Builds both Slackware packages from this source tree: makes the source archive and runs the two
# SlackBuilds. Run it as root, like any SlackBuild; the packages land in OUTPUT (default /tmp).
# Rust 1.95 or newer must be on root's PATH. See README.md next to this file.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cp "$here"/*.SlackBuild "$here"/slack-desc* "$here"/doinst.sh "$work/"
bash "$here/../source-tarball.sh" "$work"
bash "$work/norse-voice.SlackBuild"
bash "$work/norse-voice-enhance.SlackBuild"
