#!/bin/sh
# Makes the PipeWire the release build uses: the headers of one version and the client library of
# an older one, with the pkg-config files that name them. Runs while the image is built.
# usage: pipewire.sh <commit of the headers> <commit of the library> <prefix>
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
url=https://github.com/PipeWire/pipewire
prefix=$3
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

sh "$here/fetch.sh" "$url" "$2" "$tmp/lib"
# Only the client library is wanted: every optional part is off.
meson setup "$tmp/build" "$tmp/lib" --prefix=/usr --libdir=lib --buildtype=release \
  -Dauto_features=disabled -Dsession-managers='[]' -Dspa-plugins=disabled \
  -Dexamples=disabled -Dtests=disabled >/dev/null
lib="$(ninja -C "$tmp/build" -t targets all | sed -n 's|^\(src/pipewire/libpipewire-0.3.so[0-9.]*\): .*LINKER.*|\1|p')"
ninja -C "$tmp/build" -j4 "$lib" >/dev/null
so="$tmp/build/$lib"
install -D -m 0755 "$so" "$prefix/lib/libpipewire-0.3.so.0"
ln -s libpipewire-0.3.so.0 "$prefix/lib/libpipewire-0.3.so"

sh "$here/fetch.sh" "$url" "$1" "$tmp/headers"
h="$tmp/headers"
version="$(sed -n "s/^ *version : '\([0-9.]*\)',.*/\1/p" "$h/meson.build" | head -n1)"
inc="$prefix/include/pipewire-0.3/pipewire"
mkdir -p "$inc" "$prefix/include/spa-0.2" "$prefix/lib/pkgconfig"
cp -R "$h/src/pipewire/." "$inc/"
find "$inc" -type f ! -name '*.h' -delete
cp -R "$h/spa/include/spa" "$prefix/include/spa-0.2/"
IFS=. read -r major minor micro <<V
$version
V
sed -e "s/@PIPEWIRE_VERSION_MAJOR@/$major/" -e "s/@PIPEWIRE_VERSION_MINOR@/$minor/" \
    -e "s/@PIPEWIRE_VERSION_MICRO@/$micro/" -e "s/@PIPEWIRE_API_VERSION@/\"0.3\"/" \
    "$h/src/pipewire/version.h.in" > "$inc/version.h"
cat > "$prefix/lib/pkgconfig/libspa-0.2.pc" <<PC
Name: libspa
Description: Simple Plugin API (headers)
Version: 0.2
Cflags: -I$prefix/include/spa-0.2 -D_REENTRANT
PC
cat > "$prefix/lib/pkgconfig/libpipewire-0.3.pc" <<PC
Name: libpipewire
Description: PipeWire client library (headers of $version, an older library to link against)
Version: $version
Requires: libspa-0.2
Libs: -L$prefix/lib -lpipewire-0.3
Cflags: -I$prefix/include/pipewire-0.3 -D_REENTRANT
PC
