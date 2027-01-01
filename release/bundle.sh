#!/usr/bin/env bash
# Builds the ARMv7 unit programs and assembles the `/mnt/mmc_ovip_rw` bundle tree for embedding
# into `nac-launcher-install`.
#
# Usage:
#   release/bundle.sh [output_dir]
#   release/bundle.sh license-specs
#
# With NAC_BUILD_NUMBER set, the apps in the bundle carry it as the fourth number of their version, as
# the launcher does. The tracked app.toml files stay as they are.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

CARGO="${CARGO:-cargo}"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
OUT_DIR="${1:-$TARGET_DIR/bundle}"
MUSL_TARGET="armv7-unknown-linux-musleabihf"
GNU_TARGET="armv7-unknown-linux-gnueabi"

# Single canonical list of bundled apps (each has apps/<id>/app.toml).
BUNDLED_APPS=(
  start-stop-stopper
  van-diesel
  light-foot
  drive-in
)

parse_toml_field() {
  local file="$1" key="$2"
  sed -n "s/^[[:space:]]*$key[[:space:]]*=[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p" "$file" | head -n 1
}

# Copies an app.toml into the bundle with the version of this build.
place_app_toml() {
  local src="$1" dst="$2" version
  version="$(parse_toml_field "$src" version)${NAC_BUILD_NUMBER:+.$NAC_BUILD_NUMBER}"
  sed "s/^\([[:space:]]*version[[:space:]]*=[[:space:]]*\)\"[^\"]*\"/\1\"$version\"/" "$src" >"$dst"
  if [ "$(parse_toml_field "$dst" version)" != "$version" ]; then
    echo "error: could not set version $version in $dst" >&2
    exit 1
  fi
}

# Tasks are static. What shows pictures draws with the unit's OpenGL library, which takes a program
# linked against the bundled glibc.
app_target() {
  local toml="$1"
  local kind
  kind="$(parse_toml_field "$toml" kind)"
  case "$kind" in
    task)         echo "$MUSL_TARGET" ;;
    top | window) echo "$GNU_TARGET" ;;
    *)
      echo "error: unknown kind '$kind' in $toml" >&2
      exit 1
      ;;
  esac
}

if [ "${1:-}" = "license-specs" ]; then
  echo "$MUSL_TARGET:nac-launcher"
  echo "$MUSL_TARGET:nac-launcher-setup"
  for id in "${BUNDLED_APPS[@]}"; do
    target="$(app_target "$REPO_ROOT/apps/$id/app.toml")"
    echo "$target:$id"
  done
  exit 0
fi

if [ ! -f "$REPO_ROOT/data/glibc/runtime/ld-linux.so.3" ]; then
  bash "$REPO_ROOT/scripts/fetch-glibc.sh"
fi

echo "Building nac-launcher-setup and nac-launcher ($MUSL_TARGET) ..."
"$CARGO" build --release --locked -p nac-launcher-setup -p nac-launcher --target "$MUSL_TARGET"

mkdir -p "$(dirname "$OUT_DIR")"
WORK="$(mktemp -d "${OUT_DIR}.work.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

mkdir -p "$WORK/launcher/glibc" "$WORK/apps"
cp -f "$TARGET_DIR/$MUSL_TARGET/release/nac-launcher" "$WORK/launcher/nac-launcher"
cp -R "$REPO_ROOT/data/glibc/runtime/." "$WORK/launcher/glibc/"

for id in "${BUNDLED_APPS[@]}"; do
  app_src="$REPO_ROOT/apps/$id"
  toml="$app_src/app.toml"
  program="$(parse_toml_field "$toml" program)"
  target="$(app_target "$toml")"
  echo "Building app '$id' ($target) ..."
  "$CARGO" build --release --locked -p "$id" --target "$target"
  app_dst="$WORK/apps/$id"
  mkdir -p "$app_dst"
  place_app_toml "$toml" "$app_dst/app.toml"
  if [ -f "$app_src/icon.png" ]; then
    cp -f "$app_src/icon.png" "$app_dst/icon.png"
  fi
  cp -f "$TARGET_DIR/$target/release/$program" "$app_dst/$program"
  if [ "$id" = "drive-in" ]; then
    if grep -q "NAC_TEST_PATTERN_DECODER_DO_NOT_SHIP" "$app_dst/$program"; then
      echo "error: drive-in is built with the test pattern (test-decoder)" >&2
      exit 1
    fi
    if ! grep -q "vpu_DecOpen" "$app_dst/$program"; then
      echo "error: drive-in is built without the decoder for the unit's video chip" >&2
      exit 1
    fi
  fi
done

rm -rf "$OUT_DIR"
mv "$WORK" "$OUT_DIR"
echo "Bundle ready: $OUT_DIR"
