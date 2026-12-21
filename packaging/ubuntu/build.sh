#!/usr/bin/env bash
# Builds Norse Voice from source on Ubuntu, Linux Mint and Pop!_OS and makes .deb packages. The
# recipe is the same as Debian's; see README.md next to it.
# Ubuntu 22.04 is too old to build on (PipeWire 0.3.48, no glslc): use the release packages there.
set -euo pipefail
exec bash "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../debian/build.sh" "$@"
