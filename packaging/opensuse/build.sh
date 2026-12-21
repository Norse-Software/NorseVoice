#!/usr/bin/env bash
# Builds Norse Voice from source on openSUSE with rpmbuild. The spec file is shared with Fedora
# (packaging/fedora/norse-voice.spec); see README.md next to this file for the packages it needs.
set -euo pipefail
exec bash "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../fedora/build.sh" "$@"
