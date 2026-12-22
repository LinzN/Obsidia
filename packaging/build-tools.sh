#!/usr/bin/env bash
# Builds the libimobiledevice tools for the Linux and macOS packages, from the
# versions in tools.txt. Ubuntu 24.04 and Debian 12 install an idevicerestore
# from 2020 that can't restore iOS 16 and newer, Homebrew has none at all.
#   packaging/build-tools.sh dist/tools
#
# Needs git, autoconf, automake, libtool, pkg-config, cmake and a C compiler.
# On Linux also the development files of OpenSSL, libcurl, libusb and zlib,
# which are part of every system. Everything else is linked in.
set -euo pipefail

out="${1:?usage: packaging/build-tools.sh <output folder>}"
sources="$(cd "$(dirname "$0")" && pwd)/tools.txt"
mkdir -p "$out/licenses"
out="$(cd "$out" && pwd)"
: > "$out/VERSIONS.txt"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
prefix="$work/prefix"
jobs="$(getconf _NPROCESSORS_ONLN)"
export PKG_CONFIG_PATH="$prefix/lib/pkgconfig"

# fetch <url> <commit>
fetch() {
  echo "=== $(basename "$1")"
  git clone --quiet --filter=blob:none --no-checkout "$1" "$work/$(basename "$1")"
  cd "$work/$(basename "$1")"
  git checkout --quiet "$2"
}

if [ "$(uname)" = Darwin ]; then
  # as in Info.plist
  export MACOSX_DEPLOYMENT_TARGET=11.0
  # OpenSSL is not part of macOS. 3.5.10, supported until 2030.
  fetch https://github.com/openssl/openssl 938b2b47eb2a7c2d12fd0f23aa14b560249883ca
  ./Configure --prefix="$prefix" --libdir=lib --openssldir=/private/etc/ssl \
    no-autoload-config no-module no-shared no-tests
  make -j "$jobs" build_libs
  make install_dev
  cp LICENSE.txt "$out/licenses/openssl.txt"
fi

# libzip 1.12.1. Firmware files only need zlib.
fetch https://github.com/nih-at/libzip 8e037534ccd62f444abbe4ce265443ee74bbfeb3
cmake -B build -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$prefix" \
  -DCMAKE_INSTALL_LIBDIR=lib -DBUILD_SHARED_LIBS=OFF -DBUILD_TOOLS=OFF \
  -DBUILD_REGRESS=OFF -DBUILD_OSSFUZZ=OFF -DBUILD_EXAMPLES=OFF -DBUILD_DOC=OFF \
  -DENABLE_BZIP2=OFF -DENABLE_LZMA=OFF -DENABLE_ZSTD=OFF -DENABLE_COMMONCRYPTO=OFF \
  -DENABLE_GNUTLS=OFF -DENABLE_MBEDTLS=OFF -DENABLE_OPENSSL=OFF
cmake --build build -j "$jobs"
cmake --install build
cp LICENSE "$out/licenses/libzip.txt"

while read -r repo commit <&3; do
  fetch "https://github.com/libimobiledevice/$repo" "$commit"
  echo "$repo $(git describe --tags --always)" | tee -a "$out/VERSIONS.txt"
  # LIBS: what libzip needs itself
  ./autogen.sh --prefix="$prefix" --disable-shared --enable-static \
    --without-cython --without-readline --without-udev LIBS=-lz
  make -j "$jobs"
  make install
  for license in COPYING*; do
    cp "$license" "$out/licenses/$repo-$license.txt"
  done
done 3< <(grep -v '^#' "$sources")

echo "=== Result"
for tool in idevice_id ideviceinfo ideviceenterrecovery idevicebackup2 \
  idevicediagnostics idevicesyslog idevicecrashreport idevicescreenshot \
  afcclient ideviceinstaller irecovery idevicerestore; do
  install -m 755 "$prefix/bin/$tool" "$out/$tool"
  strip "$out/$tool"
  "$out/$tool" --version
  if [ "$(uname)" = Darwin ] &&
    otool -L "$out/$tool" | tail -n +2 | grep -vE '^[[:space:]]+(/usr/lib|/System)/'; then
    echo "error: $tool needs libraries that are not part of macOS"
    exit 1
  fi
done
