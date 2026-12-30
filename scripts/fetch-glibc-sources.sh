#!/usr/bin/env bash
# Fetch and verify the Debian 12 (bookworm) source packages corresponding to data/glibc/runtime/
# (glibc 2.36-9+deb12u10 and gcc-12 12.2.0-14+deb12u1) and pack them into a single tar archive
# for release distribution (LGPL-2.1 / GPL-3.0 corresponding source requirement).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT_ARCHIVE="${1:?usage: fetch-glibc-sources.sh <output.tar>}"
MANIFEST="$SCRIPT_DIR/glibc-bookworm-sources.sha256"
SNAP_BASE="https://snapshot.debian.org/archive/debian/20250601T000000Z"

for tool in curl tar sha256sum; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "error: required tool '$tool' not found in PATH" >&2
    exit 1
  fi
done

mkdir -p "$(dirname "$OUT_ARCHIVE")"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

while read -r expected rel || [ -n "${expected:-}" ]; do
  [ -z "$expected" ] && continue
  name="$(basename "$rel")"
  dst="$WORK/$name"
  echo "Downloading $name ..."
  curl -fL --retry 3 --retry-delay 2 "$SNAP_BASE/$rel" -o "$dst.tmp"
  mv "$dst.tmp" "$dst"
  actual="$(sha256sum "$dst" | awk '{print $1}')"
  if [ "$actual" != "$expected" ]; then
    echo "error: SHA-256 mismatch for $rel" >&2
    exit 1
  fi
  echo "$name: OK"
done < "$MANIFEST"

tar --owner=0 --group=0 --numeric-owner -C "$WORK" -cf "$OUT_ARCHIVE.tmp" .
mv "$OUT_ARCHIVE.tmp" "$OUT_ARCHIVE"
echo "Packed $OUT_ARCHIVE"
