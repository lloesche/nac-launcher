#!/usr/bin/env bash
# Fetch and verify the pinned Zig 0.14.0 toolchain from ziglang.org for cross-compiling
# C/assembly crates (such as `ring`) to ARMv7 Linux without pre-installing a cross-compiler.
# Runs in MSYS2 bash on Windows, on Linux, and on macOS.
#
# Output (git-ignored):
#   data/zig/zig/        Unpacked Zig 0.14.0 toolchain
#   data/zig/bin/        Wrapper scripts (zig-cc-arm-musl, zig-cc-arm-gnu, zig-ar)
set -euo pipefail

ZIG_VERSION="0.14.0"
ZIG_BASE="https://ziglang.org/download/${ZIG_VERSION}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_ROOT="${1:-$REPO_ROOT/data/zig}"
mkdir -p "$OUT_ROOT"
OUT_ROOT="$(cd "$OUT_ROOT" && pwd)"

MANIFEST="$SCRIPT_DIR/zig-${ZIG_VERSION}.sha256"
CACHE_DIR="$OUT_ROOT/downloads"
ZIG_CACHE_DIR="$OUT_ROOT/cache"
ZIG_DIR="$OUT_ROOT/zig"
BIN_DIR="$OUT_ROOT/bin"

detect_archive() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    MINGW*|MSYS*|CYGWIN*)
      echo "zig-windows-x86_64-${ZIG_VERSION}.zip"
      ;;
    Linux)
      case "$arch" in
        x86_64|amd64) echo "zig-linux-x86_64-${ZIG_VERSION}.tar.xz" ;;
        aarch64|arm64) echo "zig-linux-aarch64-${ZIG_VERSION}.tar.xz" ;;
        *) echo "error: unsupported Linux arch '$arch'" >&2; exit 1 ;;
      esac
      ;;
    Darwin)
      case "$arch" in
        arm64|aarch64) echo "zig-macos-aarch64-${ZIG_VERSION}.tar.xz" ;;
        *) echo "error: unsupported macOS arch '$arch' (only Apple Silicon is pinned)" >&2; exit 1 ;;
      esac
      ;;
    *)
      echo "error: unsupported OS '$os'" >&2
      exit 1
      ;;
  esac
}

ARCHIVE="$(detect_archive)"
EXPECTED="$(awk -v a="$ARCHIVE" '$2 == a { print $1; exit }' "$MANIFEST")"
if [ -z "$EXPECTED" ]; then
  echo "error: no checksum entry for '$ARCHIVE' in $MANIFEST" >&2
  exit 1
fi

is_windows=0
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) is_windows=1 ;;
esac

ZIG_EXE="$ZIG_DIR/zig"
[ "$is_windows" -eq 1 ] && ZIG_EXE="$ZIG_DIR/zig.exe"

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "error: neither sha256sum nor shasum found in PATH" >&2
    exit 1
  fi
}

if [ -x "$ZIG_EXE" ] && [ -f "$OUT_ROOT/.version" ] && [ "$(cat "$OUT_ROOT/.version")" = "${ZIG_VERSION}:${EXPECTED}" ]; then
  echo "Zig ${ZIG_VERSION} already verified in $ZIG_DIR"
else
  if ! command -v curl >/dev/null 2>&1; then
    echo "error: required tool 'curl' not found in PATH" >&2
    exit 1
  fi

  mkdir -p "$CACHE_DIR"
  DST="$CACHE_DIR/$ARCHIVE"
  if [ ! -f "$DST" ]; then
    echo "Downloading $ARCHIVE ..."
    curl -fL --retry 3 --retry-delay 2 "${ZIG_BASE}/${ARCHIVE}" -o "$DST.tmp"
    mv "$DST.tmp" "$DST"
  fi

  ACTUAL="$(sha256_file "$DST")"
  if [ "$ACTUAL" != "$EXPECTED" ]; then
    echo "error: SHA-256 mismatch for $ARCHIVE (removing damaged download)" >&2
    rm -f "$DST"
    exit 1
  fi
  echo "$ARCHIVE: OK"

  WORK="$(mktemp -d "$OUT_ROOT/.work.XXXXXX")"
  trap 'rm -rf "$WORK"' EXIT

  echo "Extracting $ARCHIVE ..."
  if [[ "$ARCHIVE" == *.zip ]]; then
    if command -v unzip >/dev/null 2>&1; then
      unzip -q "$DST" -d "$WORK"
    elif command -v bsdtar >/dev/null 2>&1; then
      bsdtar -xf "$DST" -C "$WORK"
    else
      powershell.exe -NoProfile -Command "Expand-Archive -LiteralPath '$(cygpath -w "$DST")' -DestinationPath '$(cygpath -w "$WORK")' -Force"
    fi
  else
    tar -xf "$DST" -C "$WORK"
  fi

  TOP="$(find "$WORK" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
  if [ -z "$TOP" ]; then
    echo "error: unexpected archive layout in $ARCHIVE" >&2
    exit 1
  fi

  rm -rf "$ZIG_DIR"
  mv "$TOP" "$ZIG_DIR"
  printf '%s:%s\n' "$ZIG_VERSION" "$EXPECTED" > "$OUT_ROOT/.version"
fi

write_cc_wrapper() {
  local name="$1" target="$2"
  if [ "$is_windows" -eq 1 ]; then
    local out="$BIN_DIR/${name}.cmd"
    # Emit CRLF for cmd.exe and keep delayed expansion off while copying %1 so paths
    # containing '!' are never corrupted.
    sed 's/$/\r/' > "$out" <<EOF
@echo off
setlocal disabledelayedexpansion
set "ZIG_GLOBAL_CACHE_DIR=$ZIG_CACHE_WIN"
set "ZIG_LOCAL_CACHE_DIR=$ZIG_CACHE_WIN"
set "ARGS="
:loop
if "%~1"=="" goto done
set "A=%~1"
setlocal enabledelayedexpansion
set "PFX=!A:~0,9!"
if /i "!PFX!"=="--target=" (endlocal & shift & goto loop)
endlocal
set "ARGS=%ARGS% %1"
shift
goto loop
:done
"$ZIG_WIN" cc -target $target -mcpu=generic+v7a %ARGS%
EOF
    chmod +x "$out"
  else
    local out="$BIN_DIR/${name}"
    cat > "$out" <<EOF
#!/usr/bin/env bash
export ZIG_GLOBAL_CACHE_DIR="$ZIG_CACHE_DIR"
export ZIG_LOCAL_CACHE_DIR="$ZIG_CACHE_DIR"
args=()
for a in "\$@"; do
  case "\$a" in
    --target=*) ;;
    *) args+=("\$a") ;;
  esac
done
exec "$ZIG_DIR/zig" cc -target $target -mcpu=generic+v7a "\${args[@]}"
EOF
    chmod +x "$out"
  fi
}

mkdir -p "$BIN_DIR" "$ZIG_CACHE_DIR"
if [ "$is_windows" -eq 1 ]; then
  ZIG_WIN="$(cygpath -w "$ZIG_DIR/zig.exe")"
  ZIG_CACHE_WIN="$(cygpath -w "$ZIG_CACHE_DIR")"
  write_cc_wrapper zig-cc-arm-musl arm-linux-musleabihf
  write_cc_wrapper zig-cc-arm-gnu arm-linux-gnueabi.2.36
  sed 's/$/\r/' > "$BIN_DIR/zig-ar.cmd" <<EOF
@echo off
set "ZIG_GLOBAL_CACHE_DIR=$ZIG_CACHE_WIN"
set "ZIG_LOCAL_CACHE_DIR=$ZIG_CACHE_WIN"
"$ZIG_WIN" ar %*
EOF
  chmod +x "$BIN_DIR/zig-ar.cmd"
else
  write_cc_wrapper zig-cc-arm-musl arm-linux-musleabihf
  write_cc_wrapper zig-cc-arm-gnu arm-linux-gnueabi.2.36
  cat > "$BIN_DIR/zig-ar" <<EOF
#!/usr/bin/env bash
export ZIG_GLOBAL_CACHE_DIR="$ZIG_CACHE_DIR"
export ZIG_LOCAL_CACHE_DIR="$ZIG_CACHE_DIR"
exec "$ZIG_DIR/zig" ar "\$@"
EOF
  chmod +x "$BIN_DIR/zig-ar"
fi

echo "Done:"
echo "  zig: $ZIG_EXE"
echo "  wrappers: $BIN_DIR"
