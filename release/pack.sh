#!/usr/bin/env bash
# Packs `nac-launcher-install` for download with its licences and corresponding source notice.
#
#   release/pack.sh version
#   release/pack.sh sources-archive
#   release/pack.sh pack <name> <system> <binary> <glibc_licenses_dir> <unit_crates_txt> <installer_crates_txt> <out_dir>
set -euo pipefail
export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

REPO_URL="${GITHUB_SERVER_URL:-https://github.com}/${GITHUB_REPOSITORY:-lloesche/nac-launcher}"

# The workspace version, with NAC_BUILD_NUMBER (if set) as the fourth number of a development build.
version() {
  local base
  base="$(awk '
    /^\[workspace\.package\]/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^version[[:space:]]*=/ {
      gsub(/.*=[[:space:]]*"|".*/, "")
      print
      exit
    }
  ' Cargo.toml)"
  echo "$base${NAC_BUILD_NUMBER:+.$NAC_BUILD_NUMBER}"
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

sources_archive() {
  local key
  key="$(sha256_file "$REPO_ROOT/scripts/glibc-bookworm-sources.sha256" | cut -c1-12)"
  echo "nac-launcher-glibc-sources-${key}.tar"
}

pack() {
  local name="$1" system="$2" binary="$3" glibc_licenses="$4"
  local unit_crates="$5" installer_crates="$6" out_dir="$7"
  local folder="nac-launcher-$name-$system"
  local archive
  archive="$(sources_archive)"
  mkdir -p "$out_dir"
  local out_abs
  out_abs="$(cd "$out_dir" && pwd)"

  STAGING="$(mktemp -d)"
  trap 'rm -rf "${STAGING:-}"' EXIT

  local root="$STAGING/$folder"
  mkdir -p "$root/LICENSES"

  local exe_name="nac-launcher-install"
  case "$system" in
    windows-*) exe_name="nac-launcher-install.exe" ;;
  esac
  cp -f "$binary" "$root/$exe_name"
  chmod 0755 "$root/$exe_name" || true

  cp -f "$REPO_ROOT/LICENSE" "$root/LICENSE"
  cp -f "$REPO_ROOT/THIRD_PARTY.md" "$root/THIRD_PARTY.md"
  cp -f "$REPO_ROOT/LICENSES/"* "$root/LICENSES/"
  cp -f "$REPO_ROOT/crates/nac-draw/assets/"*-OFL.txt "$root/LICENSES/"
  for f in libc6.copyright libgcc-s1.copyright; do
    if [ ! -f "$glibc_licenses/$f" ]; then
      echo "error: missing required licence file $glibc_licenses/$f" >&2
      exit 1
    fi
    cp -f "$glibc_licenses/$f" "$root/LICENSES/$f"
  done
  for pair in "unit-crates.txt:$unit_crates" "installer-crates.txt:$installer_crates"; do
    local dest="${pair%%:*}" src="${pair#*:}"
    if [ ! -s "$src" ]; then
      echo "error: missing or empty crate licence file $src" >&2
      exit 1
    fi
    cp -f "$src" "$root/LICENSES/$dest"
  done

  local commit
  commit="${GITHUB_SHA:-$(git rev-parse HEAD 2>/dev/null || echo unknown)}"
  cat >"$root/SOURCES.txt" <<EOF
nac-launcher source code:
    $REPO_URL/tree/$commit

Corresponding source packages for the bundled Debian 12 armel glibc 2.36 and libgcc-s1 runtime
(LGPL-2.1 and GPL-3.0 with GCC Runtime Library Exception):
    $REPO_URL/releases/download/sources/$archive

Tagged releases also attach $archive directly beside the release downloads.
EOF

  case "$system" in
    linux-*)
      tar --owner=0 --group=0 --numeric-owner -C "$STAGING" -czf "$out_abs/$folder.tar.gz" "$folder"
      ;;
    *)
      rm -f "$out_abs/$folder.zip"
      (cd "$STAGING" && zip -qry "$out_abs/$folder.zip" "$folder")
      ;;
  esac
  ls -lh "$out_abs"
}

case "${1:-} $#" in
  "version 1") version ;;
  "sources-archive 1") sources_archive ;;
  "pack 8") shift; pack "$@" ;;
  *)
    echo "usage: release/pack.sh version | sources-archive | pack <name> <system> <binary> <glibc_licenses_dir> <unit_crates_txt> <installer_crates_txt> <out_dir>" >&2
    exit 2
    ;;
esac
