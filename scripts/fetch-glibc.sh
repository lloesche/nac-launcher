#!/usr/bin/env bash
# Fetch and verify the pinned Debian 12 (bookworm) armel glibc 2.36 runtime and
# link sysroot from snapshot.debian.org. Runs in MSYS2 bash on Windows and on Linux.
#
# Output (git-ignored):
#   data/glibc/runtime/   Libraries, licences, and Debian copyright files for /mnt/mmc_ovip_rw/launcher/glibc/
#   data/glibc/sysroot/   Scrt1.o, libc_nonshared.a, libutil.so.1, and GNU ld scripts for rust-lld
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_ROOT="${1:-$REPO_ROOT/data/glibc}"
mkdir -p "$OUT_ROOT"
OUT_ROOT="$(cd "$OUT_ROOT" && pwd)"

CACHE_DIR="$OUT_ROOT/downloads"
RUNTIME_DIR="$OUT_ROOT/runtime"
SYSROOT_DIR="$OUT_ROOT/sysroot"
MANIFEST="$SCRIPT_DIR/glibc-bookworm-armel.sha256"
SNAP_BASE="https://snapshot.debian.org/archive/debian/20250601T000000Z"

for tool in curl ar tar xz sha256sum; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "error: required tool '$tool' not found in PATH" >&2
    exit 1
  fi
done

mkdir -p "$CACHE_DIR"

# Read package paths and expected SHA-256 digests directly from the checksum manifest.
# A damaged download is deleted immediately so re-running recovers cleanly.
while read -r expected rel || [ -n "${expected:-}" ]; do
  [ -z "$expected" ] && continue
  dst="$CACHE_DIR/$rel"
  mkdir -p "$(dirname "$dst")"
  if [ ! -f "$dst" ]; then
    echo "Downloading $(basename "$rel") ..."
    curl -fL --retry 3 --retry-delay 2 "$SNAP_BASE/$rel" -o "$dst.tmp"
    mv "$dst.tmp" "$dst"
  fi
  actual="$(sha256sum "$dst" | awk '{print $1}')"
  if [ "$actual" != "$expected" ]; then
    echo "error: SHA-256 mismatch for $rel (removing damaged download)" >&2
    rm -f "$dst"
    exit 1
  fi
  echo "$(basename "$rel"): OK"
done < "$MANIFEST"

# Stage everything in a work directory under OUT_ROOT (same drive on MSYS2) and move into place
# at the end so an interrupted run never leaves a half-filled bundle.
WORK="$(mktemp -d "$OUT_ROOT/.work.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

extract_deb() {
  local deb="$1"
  local dest="$2"
  shift 2
  local sub="$WORK/deb_$(basename "$deb" .deb)"
  mkdir -p "$sub" "$dest"
  (cd "$sub" && ar x "$deb")
  local data_tar=""
  for f in "$sub"/data.tar.*; do
    if [ -f "$f" ]; then
      data_tar="$f"
      break
    fi
  done
  if [ -z "$data_tar" ]; then
    echo "error: no data.tar.* found in $deb" >&2
    exit 1
  fi
  tar --no-same-owner --no-same-permissions "$@" -xf "$data_tar" -C "$dest"
}

echo "Extracting packages ..."
LIBC_DEB="$(awk '$2 ~ /\/libc6_/{print $2; exit}' "$MANIFEST")"
LIBC_DEV_DEB="$(awk '$2 ~ /\/libc6-dev_/{print $2; exit}' "$MANIFEST")"
LIBGCC_DEB="$(awk '$2 ~ /\/libgcc-s1_/{print $2; exit}' "$MANIFEST")"
GCC_BASE_DEB="$(awk '$2 ~ /\/gcc-12-base_/{print $2; exit}' "$MANIFEST")"

extract_deb "$CACHE_DIR/$LIBC_DEB" "$WORK/rt" --exclude='./usr/share/lintian*' --exclude='./usr/share/man*'
extract_deb "$CACHE_DIR/$LIBGCC_DEB" "$WORK/rt" --exclude='./usr/share*'
extract_deb "$CACHE_DIR/$GCC_BASE_DEB" "$WORK/gcc_base" --exclude='./usr/share/lintian*'
extract_deb "$CACHE_DIR/$LIBC_DEV_DEB" "$WORK/dev" --exclude='./usr/share*' --exclude='*.so'

STAGE_RT="$WORK/runtime"
STAGE_SYS="$WORK/sysroot"
mkdir -p "$STAGE_RT/LICENSES" "$STAGE_SYS"

copy_lib() {
  local root="$1"
  local name="$2"
  local dst="$3"
  for dir in "$root/lib/arm-linux-gnueabi" "$root/usr/lib/arm-linux-gnueabi"; do
    if [ -e "$dir/$name" ]; then
      cp -fL "$dir/$name" "$dst/$name"
      return 0
    fi
  done
  echo "error: '$name' not found in extracted package" >&2
  exit 1
}

# libresolv.so.2 is included so unit libraries opened via dlopen (e.g. libWindowManagerLib.so)
# never fall back to the unit's older glibc 2.11 libresolv.so.2 (which needs GLIBC_PRIVATE).
RUNTIME_LIBS=(
  ld-linux.so.3
  libc.so.6
  libm.so.6
  libpthread.so.0
  libdl.so.2
  librt.so.1
  libresolv.so.2
  libgcc_s.so.1
)

for lib in "${RUNTIME_LIBS[@]}"; do
  copy_lib "$WORK/rt" "$lib" "$STAGE_RT"
done

# Bundle licences, font OFL notices, third-party notices, and Debian package copyright files.
cp -f "$REPO_ROOT/THIRD_PARTY.md" "$STAGE_RT/THIRD_PARTY.md"
cp -f "$REPO_ROOT/LICENSES/"* "$STAGE_RT/LICENSES/"
cp -f "$REPO_ROOT/crates/nac-draw/assets/"*-OFL.txt "$STAGE_RT/LICENSES/"
cp -f "$WORK/rt/usr/share/doc/libc6/copyright" "$STAGE_RT/LICENSES/libc6.copyright"
cp -f "$WORK/gcc_base/usr/share/doc/gcc-12-base/copyright" "$STAGE_RT/LICENSES/libgcc-s1.copyright"

# Link-only library stub passed by rustc (-lutil, unused with --as-needed).
copy_lib "$WORK/rt" "libutil.so.1" "$STAGE_SYS"

# Startup object and nonshared archive needed for linking armv7-unknown-linux-gnueabi with rust-lld.
for obj in Scrt1.o libc_nonshared.a; do
  copy_lib "$WORK/dev" "$obj" "$STAGE_SYS"
done

# Plain GNU ld scripts instead of symlinks so linking works on Windows without symlink privileges.
cat <<'EOF' > "$STAGE_SYS/libc.so"
/* GNU ld script */
GROUP ( libc.so.6 libc_nonshared.a AS_NEEDED ( ld-linux.so.3 ) )
EOF
echo "INPUT ( libm.so.6 )" > "$STAGE_SYS/libm.so"
echo "INPUT ( libpthread.so.0 )" > "$STAGE_SYS/libpthread.so"
echo "INPUT ( libdl.so.2 )" > "$STAGE_SYS/libdl.so"
echo "INPUT ( librt.so.1 )" > "$STAGE_SYS/librt.so"
echo "INPUT ( libresolv.so.2 )" > "$STAGE_SYS/libresolv.so"
echo "INPUT ( libutil.so.1 )" > "$STAGE_SYS/libutil.so"
echo "INPUT ( libgcc_s.so.1 )" > "$STAGE_SYS/libgcc_s.so"

# Atomically move completed directories into place.
rm -rf "$RUNTIME_DIR" "$SYSROOT_DIR"
mv "$STAGE_RT" "$RUNTIME_DIR"
mv "$STAGE_SYS" "$SYSROOT_DIR"

echo "Done:"
echo "  runtime: $RUNTIME_DIR ($(du -sh "$RUNTIME_DIR" | cut -f1))"
echo "  sysroot: $SYSROOT_DIR"
