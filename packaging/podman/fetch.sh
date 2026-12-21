#!/bin/sh
# Fetches one commit of a git repository, without its history. git checks the content against
# the commit id, so the result cannot differ from what was pinned.
# usage: fetch.sh <url> <commit> <dir>
set -eu
git init -q "$3"
git -C "$3" fetch -q --depth 1 "$1" "$2"
git -C "$3" -c advice.detachedHead=false checkout -q FETCH_HEAD
[ "$(git -C "$3" rev-parse HEAD)" = "$2" ] || { echo "fetch.sh: $1 is not at $2" >&2; exit 1; }
