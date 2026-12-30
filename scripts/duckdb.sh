#!/bin/sh
# Fetches DuckDB's own prebuilt static library, which OttoSQL links, into .duckdb/<target>:
#
#   scripts/duckdb.sh            for this computer (and .duckdb/host, which .cargo/config.toml names)
#   scripts/duckdb.sh <target>…  for others, such as x86_64-apple-darwin; build with
#                                DUCKDB_LIB_DIR=$PWD/.duckdb/<target> cargo build --target <target>
#
# Run once, and again when the version below changes. Each download is checked against the checksum
# here, which came with the release: a file that differs is thrown away.
set -eu

# The same DuckDB as the duckdb crate in Cargo.toml (1.20001.0 is 2.0.1).
VERSION=v2.0.1
# What's linked, and nothing more: DuckDB, its everyday functions, JSON and time zones (build.rs).
PIECES="duckdb_static core_functions_extension json_extension icu_extension duckdb_loadable_extensions"

CDPATH= cd "$(dirname "$0")/.."

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) host=aarch64-apple-darwin ;;
  Darwin-x86_64) host=x86_64-apple-darwin ;;
  Linux-x86_64) host=x86_64-unknown-linux-gnu ;;
  Linux-aarch64 | Linux-arm64) host=aarch64-unknown-linux-gnu ;;
  MINGW*-x86_64 | MSYS*-x86_64 | CYGWIN*-x86_64) host=x86_64-pc-windows-msvc ;;
  *) host= ;;
esac

fetch() {
  case "$1" in
    aarch64-apple-darwin) name=osx-arm64 sum=adaada35202db67d010b06277320aa700f1313d9997b549a948349c9fd749a41 ;;
    x86_64-apple-darwin) name=osx-amd64 sum=c4458122a44182f8e790d2b1e731139d7f8437ce0b14fe5a0e461612979db76b ;;
    x86_64-unknown-linux-gnu) name=linux-amd64 sum=2d5655fd5948dfb0cd16df5fc8f7cdf0b37948374cf0629af995cf4a5e3a4c82 ;;
    aarch64-unknown-linux-gnu) name=linux-arm64 sum=3d581ff935f1836363cc459e640737cdc1892ab3ed69e74853e93f01d9d071f0 ;;
    x86_64-pc-windows-msvc) name=windows-amd64 sum=5dc279579e87ae657bc7b5e2988742a6fd6ca3cd1c326990c05bb0a0f9939bf0 ;;
    *) echo "No DuckDB library is pinned for $1." >&2; exit 1 ;;
  esac
  into=".duckdb/$1"
  if [ "$(cat "$into/version" 2>/dev/null)" = "$VERSION $sum" ]; then
    echo "$into: DuckDB $VERSION is there."
    return
  fi
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  echo "$into: fetching DuckDB $VERSION ($name)…"
  curl -sSfL --retry 3 -o "$work/lib.tar.gz" \
    "https://github.com/duckdb/duckdb/releases/download/$VERSION/duckdb-static-libs-$name.tar.gz"
  got=$( (sha256sum "$work/lib.tar.gz" 2>/dev/null || shasum -a 256 "$work/lib.tar.gz") | cut -d' ' -f1)
  if [ "$got" != "$sum" ]; then
    echo "The download isn't the one pinned here ($got), so it was thrown away." >&2
    exit 1
  fi
  mkdir "$work/all" "$work/lib"
  tar -xzf "$work/lib.tar.gz" -C "$work/all"
  for piece in $PIECES; do
    case "$name" in windows*) file="$piece.lib" ;; *) file="lib$piece.a" ;; esac
    mv "$work/all/$file" "$work/lib/"
  done
  echo "$VERSION $sum" >"$work/lib/version"
  rm -rf "$into"
  mkdir -p .duckdb
  mv "$work/lib" "$into"
  rm -rf "$work"
  trap - EXIT
}

if [ $# -eq 0 ]; then
  [ -n "$host" ] || { echo "This computer ($(uname -s) $(uname -m)) isn't one DuckDB's library is pinned for." >&2; exit 1; }
  fetch "$host"
  # A copy where there are no links (Git Bash on Windows makes one by itself).
  rm -rf .duckdb/host
  ln -s "$host" .duckdb/host 2>/dev/null || cp -R ".duckdb/$host" .duckdb/host
else
  for target in "$@"; do fetch "$target"; done
fi
