#!/usr/bin/env bash
# Prints the newest glibc the given programs need, for example 2.31: the oldest distribution they
# run on. With --per-file, one line per program with its libstdc++ need too.
# usage: glibc-floor.sh [--per-file] <program>...
set -euo pipefail
export LC_ALL=C
need() { # need <symbol prefix> <file>...
  local prefix=$1; shift
  objdump -T "$@" 2>/dev/null | grep -oE "\(?${prefix}_[0-9][0-9.]*" | sed "s/.*_//" | sort -uV | tail -n1 || true
}
if [ "${1:-}" = --per-file ]; then
  shift
  for f in "$@"; do
    cxx="$(need GLIBCXX "$f")"
    printf '%-24s glibc %-6s libstdc++ %s\n' "$(basename "$f")" "$(need GLIBC "$f")" "${cxx:-(not used)}"
  done
else
  floor="$(need GLIBC "$@")"
  [ -n "$floor" ] || { echo "glibc-floor.sh: no glibc symbols found in: $*" >&2; exit 1; }
  echo "$floor"
fi
