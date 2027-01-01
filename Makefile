# nac-launcher
#
#   make            build everything: the launcher and the apps for the unit, and the installer for
#                   this computer with all of it inside (nac-launcher-install)
#   make bundle     build only what goes on the unit, as a folder tree
#   make test       run all host tests
#   make check      formatting, lints (host and unit targets) and tests
#   make glibc      fetch the reproducible Debian 12 armel glibc 2.36 runtime and sysroot
#   make zig        fetch the pinned Zig 0.14.0 toolchain for ARMv7 C/assembly crates (ring)
#   make clean      remove build artefacts
#
# Machine-specific settings (toolchain, cache and temp paths) may go in an untracked local.mk.

.DEFAULT_GOAL := all

-include local.mk

CARGO ?= cargo
TARGET_DIR := $(abspath $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),target))
MUSL_TARGET := armv7-unknown-linux-musleabihf
GNU_TARGET := armv7-unknown-linux-gnueabi
SETUP_BIN := $(TARGET_DIR)/$(MUSL_TARGET)/release/nac-launcher-setup
ZIG_BIN := $(CURDIR)/data/zig/bin
BUNDLE_DIR := $(TARGET_DIR)/bundle

ifeq ($(OS),Windows_NT)
  ZIG_EXT := .cmd
else
  ZIG_EXT :=
endif

export CC_armv7_unknown_linux_musleabihf ?= $(ZIG_BIN)/zig-cc-arm-musl$(ZIG_EXT)
export AR_armv7_unknown_linux_musleabihf ?= $(ZIG_BIN)/zig-ar$(ZIG_EXT)
export CC_armv7_unknown_linux_gnueabi ?= $(ZIG_BIN)/zig-cc-arm-gnu$(ZIG_EXT)
export AR_armv7_unknown_linux_gnueabi ?= $(ZIG_BIN)/zig-ar$(ZIG_EXT)

.PHONY: all bundle test lint check glibc zig require-zig clean

require-zig:
	@if [ ! -f "$(ZIG_BIN)/zig-cc-arm-musl$(ZIG_EXT)" ]; then \
		echo "error: pinned Zig toolchain not found; run 'make zig' first." >&2; \
		exit 1; \
	fi

all: bundle
	NAC_LAUNCHER_SETUP="$(SETUP_BIN)" NAC_LAUNCHER_BUNDLE="$(BUNDLE_DIR)" \
	  $(CARGO) build --release --locked -p nac-launcher-install

bundle: require-zig
	CARGO="$(CARGO)" CARGO_TARGET_DIR="$(TARGET_DIR)" bash release/bundle.sh "$(BUNDLE_DIR)"

test:
	$(CARGO) test --release --locked --workspace
	$(CARGO) test --release --locked -p nac-draw --features cpu,gles2
	$(CARGO) test --release --locked -p nac-video --features vpu
	$(CARGO) test --release --locked -p drive-in --features test-decoder
	$(CARGO) test --release --locked -p drive-in --features vpu-decoder

lint: require-zig
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --release --locked --workspace --all-targets -- -D warnings
	$(CARGO) clippy --release --locked -p nac-draw --all-targets --features cpu,gles2 -- -D warnings
	$(CARGO) clippy --release --locked -p nac-video --all-targets --features vpu -- -D warnings
	$(CARGO) clippy --release --locked -p drive-in --all-targets --features test-decoder -- -D warnings
	$(CARGO) clippy --release --locked -p drive-in --all-targets --features vpu-decoder -- -D warnings
	$(CARGO) clippy --release --locked -p drive-in --features vpu-decoder --target $(GNU_TARGET) -- -D warnings
	$(CARGO) clippy --release --locked --workspace --target $(MUSL_TARGET) -- -D warnings
	$(CARGO) clippy --release --locked --workspace --target $(GNU_TARGET) -- -D warnings
	$(CARGO) clippy --release --locked -p nac-draw --all-targets --features cpu,top-screen --target $(GNU_TARGET) -- -D warnings

check: lint test

glibc:
	bash scripts/fetch-glibc.sh

zig:
	bash scripts/fetch-zig.sh

clean:
	$(CARGO) clean
