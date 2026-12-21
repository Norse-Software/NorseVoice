#!/usr/bin/env bash
# Runs INSIDE the build container (started by packaging/release.sh): checks a finished release.
# usage: check-release.sh <folder> <version>      PRIVATE_WORDS: one per line, must not be found
set -euo pipefail
export LC_ALL=C
dir="${1:?}"; version="${2:?}"
# The oldest base the packages promise (docs/PACKAGING.md): glibc 2.31, libstdc++ of GCC 10.
max_glibc=2.31
max_glibcxx=3.4.28
v() { bash /src/packaging/version.sh "$1"; }
fail=0
bad() { echo "FAIL: $*" >&2; fail=1; }
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
shopt -s dotglob nullglob
cd "$dir"

# --- the files --------------------------------------------------------------------------------
want=()
for p in norse-voice norse-voice-enhance; do
  for ext in deb rpm pkg.tar.zst; do want+=("$p-$version-x86_64.$ext"); done
  want+=("$p-$(v slackware)-x86_64-1_nv.txz")
done
want+=("norse-voice-$version-x86_64.tar.xz")
for f in "${want[@]}" SHA256SUMS; do [ -s "$f" ] || bad "missing: $f"; done
for f in *; do
  [[ " ${want[*]} SHA256SUMS SHA256SUMS.sig " == *" $f "* ]] || bad "does not belong here: $f"
done
[ "$fail" -eq 0 ] || exit 1
sha256sum -c --quiet SHA256SUMS || bad "SHA256SUMS does not match"
[ "$(sed 's/^[0-9a-f]*  //' SHA256SUMS | sort)" = "$(printf '%s\n' "${want[@]}" | sort)" ] \
  || bad "SHA256SUMS does not list exactly the release files"
echo "files: ${#want[@]} packages, checksums match"

# --- versions, and what is inside -------------------------------------------------------------
same() { [ "$2" = "$3" ] || bad "$1: '$2', expected '$3'"; }
mkdir "$work/meta"
for p in norse-voice norse-voice-enhance; do
  deb="$p-$version-x86_64.deb"; rpm="$p-$version-x86_64.rpm"; arch="$p-$version-x86_64.pkg.tar.zst"
  same "$deb" "$(dpkg-deb -f "$deb" Package Version Architecture | tr '\n' ' ')" \
    "Package: $p Version: $(v deb) Architecture: amd64 "
  same "$rpm" "$(rpm -qp --qf '%{NAME} %{VERSION}-%{RELEASE} %{ARCH}' "$rpm")" "$p $(v rpm)-1 x86_64"
  mkdir -p "$work"/{deb,rpm,arch,slackware}/"$p"
  dpkg-deb -x "$deb" "$work/deb/$p"
  dpkg-deb -e "$deb" "$work/meta/$p.deb"
  rpm -qp --xml "$rpm" > "$work/meta/$p.rpm.xml"
  (cd "$work/rpm/$p" && rpm2cpio "$dir/$rpm" | cpio -id --quiet)
  tar -C "$work/arch/$p" --zstd -xf "$arch"
  same "$arch" "$(sed -n 's/^\(pkgname\|pkgver\|arch\) = //p' "$work/arch/$p/.PKGINFO" | tr '\n' ' ')" \
    "$p $(v arch)-1 x86_64 "
  # .MTREE is compressed; everything the scan reads must be readable.
  gzip -dc "$work/arch/$p/.MTREE" > "$work/meta/$p.mtree"
  tar -C "$work/slackware/$p" -xJf "$p-$(v slackware)-x86_64-1_nv.txz"
done
mkdir "$work/tar"
tar -C "$work/tar" -xJf "norse-voice-$version-x86_64.tar.xz"
same "tar.xz" "$(ls "$work/tar")" "norse-voice-$version-x86_64"
for f in *.txz *.tar.xz *.pkg.tar.zst; do
  owners="$(tar -tvf "$f" | awk '{print $2}' | sort -u | tr '\n' ' ')"
  case "$owners" in "0/0 "|"root/root ") ;; *) bad "$f: files owned by $owners" ;; esac
done
dpkg --compare-versions "$(v deb)" gt 0.0.1 || bad "deb: $(v deb) is not newer than 0.0.1"
[ "$(rpm --eval "%{lua: print(rpm.vercmp('$(v rpm)', '0.0.1'))}")" = 1 ] || bad "rpm: $(v rpm) is not newer than 0.0.1"
if [ "$version" != "${version%%-*}" ]; then
  dpkg --compare-versions "$(v deb)" lt "${version%%-*}" || bad "deb: $(v deb) is not older than ${version%%-*}"
  [ "$(rpm --eval "%{lua: print(rpm.vercmp('$(v rpm)', '${version%%-*}'))}")" = -1 ] \
    || bad "rpm: $(v rpm) is not older than ${version%%-*}"
fi
# The updater reads the version out of the program itself, and refuses a package it does not match.
said="$("$work/tar/norse-voice-$version-x86_64/usr/bin/norse-voice-ctl" --version)"
same "norse-voice-ctl --version" "$said" "norse-voice-ctl $version"
echo "versions: deb $(v deb), rpm $(v rpm), arch $(v arch), slackware $(v slackware)"

# --- the updater ------------------------------------------------------------------------------
policy=usr/share/polkit-1/actions/no.norsesoftware.norse-voice.policy
for kind in deb rpm arch slackware; do
  tree="$work/$kind/norse-voice"
  if [ ! -f "$tree/$policy" ]; then bad "the $kind package has no polkit policy"; continue; fi
  asked="$(sed -n 's/.*exec\.path">\([^<]*\)<.*/\1/p' "$tree/$policy")"
  [ -n "$asked" ] && [ -f "$tree$asked" ] || bad "$kind: the policy names $asked, which is not in the package"
  if [ -n "$(find "$work/$kind" -perm /6022 -type f)" ]; then bad "$kind: a file is setuid or writable for others"; fi
done
for p in norse-voice norse-voice-enhance; do
  dpkg-deb -c "$p-$version-x86_64.deb" | awk '$2 != "root/root" {bad = 1} END {exit bad}' || bad "$p.deb: files not owned by root"
  owners="$(rpm -qp --qf '[%{FILEUSERNAME}/%{FILEGROUPNAME}\n]' "$p-$version-x86_64.rpm" | sort -u)"
  [ "$owners" = root/root ] || bad "$p.rpm: files owned by $owners"
done
# Test hooks that point the updater somewhere else exist only in debug builds.
if found="$(grep -rlaF NORSE_VOICE_TEST_ "$work"/{tar,deb,rpm,arch,slackware})"; then bad "test hooks in: $found"; fi

# --- the programs -----------------------------------------------------------------------------
mapfile -t names < <(find "$work/tar" -path '*/bin/*' -type f -printf '%f\n' -o -path '*/libexec/*' -type f -printf '%f\n' | sort)
for n in "${names[@]}"; do
  ref="$(find "$work/tar" -name "$n" -type f \( -path '*/bin/*' -o -path '*/libexec/*' \))"
  sum="$(sha256sum < "$ref")"
  for kind in deb rpm arch slackware; do
    f="$(find "$work/$kind" -name "$n" -type f \( -path '*/bin/*' -o -path '*/libexec/*' -o -path '*/lib/norse-voice/*' \))"
    if [ -z "$f" ] || [ "$(wc -l <<<"$f")" != 1 ]; then bad "$n is not once in the $kind packages"; continue; fi
    [ "$(sha256sum < "$f")" = "$sum" ] || bad "$n in the $kind package is another build"
    [ -x "$f" ] || bad "$n in the $kind package cannot be run"
  done
  bash /src/packaging/glibc-floor.sh --per-file "$ref"
  # A program that needs no libstdc++ (or no glibc) gives an empty value, which passes.
  for pair in "GLIBC $max_glibc" "GLIBCXX $max_glibcxx"; do
    read -r prefix max <<<"$pair"
    top="$(objdump -T "$ref" | grep -oE "${prefix}_[0-9][0-9.]*" | sed 's/.*_//' | sort -uV | tail -n1 || true)"
    [ -z "$top" ] || [ "$(printf '%s\n%s\n' "$top" "$max" | sort -V | tail -n1)" = "$max" ] \
      || bad "$n needs $prefix $top; the packages promise $max"
  done
  case "$(file -b "$ref")" in ELF*) ;; *) continue ;; esac
  got="$(objdump -p "$ref" | awk '/R(UN)?PATH/')"
  [ -z "$got" ] || bad "$n looks for libraries in a fixed folder: $got"
done
# The build leaves the graphics card out where it cannot be built; a release must have it.
objdump -p "$(find "$work/tar" -name norse-voice-enhance -type f)" | grep -F libvulkan.so.1 >/dev/null \
  || bad "norse-voice-enhance was built without Vulkan"
for n in norse-voice norse-voiced norse-voice-ctl norse-voice-mcp norse-voice-engine norse-voice-update-helper \
         norse-voice-enhance; do
  [[ " ${names[*]} " == *" $n "* ]] || bad "$n is not in the packages"
done

# --- privacy ----------------------------------------------------------------------------------
# Home folders and mount points of a real computer. The words in brackets are placeholders that
# help texts and examples use.
paths='/(home|Users)/[A-Za-z0-9_][A-Za-z0-9._-]*/|/run/[m]edia/[A-Za-z0-9_]'
allow='/(home|Users)/(user|name|exampleuser|you)/'
scan() { # scan <label> <grep options and pattern...>: every hit, with the file it is in
  local label=$1 hits; shift
  hits="$(cd "$work" && grep -raoE "$@" . | grep -avE "$allow" | sort -u | head -n 20 || true)"
  if [ -n "$hits" ]; then bad "$label:"; echo "$hits" >&2; fi
}
scan "a real folder of a computer" ".{0,40}($paths).{0,40}"
scan "an e-mail address that is not a no-reply one" \
  '[A-Za-z0-9._%+-]+@(gmail|hotmail|outlook|proton|protonmail|icloud|yahoo)\.[a-z]{2,}'
words=0
while IFS= read -r w; do
  # Names that every computer can have say nothing about a person.
  case "${w,,}" in ""|root|user|users|home|linux|localhost|arch|archlinux|fedora|ubuntu|debian|\
    norse|"norse software"|norse-voice-build|noreply@*) continue ;; esac
  words=$((words + 1))
  re="$(sed 's/[][\.*^$+?(){}|/]/\\&/g' <<<"$w")"
  # The word itself is not printed: the log of a check may be shared.
  hit="$(cd "$work" && grep -raliE "(^|[^A-Za-z0-9])$re([^A-Za-z0-9]|\$)" . | head -n 20 || true)"
  [ -z "$hit" ] || { bad "a name from this computer or its user is in:"; echo "$hit" >&2; }
done <<<"${PRIVATE_WORDS:-}"
echo "privacy: scanned $(find "$work" -type f | wc -l) files for folders, addresses and $words name(s)"

[ "$fail" -eq 0 ] || { echo "check-release: FAILED" >&2; exit 1; }
echo "check-release: ok"
