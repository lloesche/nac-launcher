# nac-launcher
#
#   make            build the programs for the unit
#   make installer  build nac-launcher-setup (ARMv7) and nac-launcher-install with it embedded
#   make test       run all host tests
#   make check      formatting, lints (host and unit targets) and tests
#   make glibc      fetch the reproducible Debian 12 armel glibc 2.36 runtime and sysroot
#   make clean      remove build artefacts
#
# Machine-specific settings (toolchain, cache and temp paths) may go in an untracked local.mk.

.DEFAULT_GOAL := all

-include local.mk

CARGO ?= cargo
TARGET_DIR := $(abspath $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),target))
MUSL_TARGET := armv7-unknown-linux-musleabi
GNU_TARGET := armv7-unknown-linux-gnueabi
SETUP_BIN := $(TARGET_DIR)/$(MUSL_TARGET)/release/nac-launcher-setup

.PHONY: all installer test lint check glibc clean

all:
	$(CARGO) build --release --locked -p start-stop-stopper -p nac-launcher --target $(MUSL_TARGET)

installer:
	$(CARGO) build --release --locked -p nac-launcher-setup --target $(MUSL_TARGET)
	NAC_LAUNCHER_SETUP="$(SETUP_BIN)" $(CARGO) build --release --locked -p nac-launcher-install

test:
	$(CARGO) test --release --locked --workspace
	$(CARGO) test --release --locked -p nac-draw --features cpu,gles2

lint:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --release --locked --workspace --all-targets -- -D warnings
	$(CARGO) clippy --release --locked -p nac-draw --all-targets --features cpu,gles2 -- -D warnings
	$(CARGO) clippy --release --locked --workspace --target $(MUSL_TARGET) -- -D warnings
	$(CARGO) clippy --release --locked --workspace --target $(GNU_TARGET) -- -D warnings
	$(CARGO) clippy --release --locked -p nac-draw --all-targets --features cpu,top-screen --target $(GNU_TARGET) -- -D warnings

check: lint test

glibc:
	bash scripts/fetch-glibc.sh

clean:
	$(CARGO) clean
