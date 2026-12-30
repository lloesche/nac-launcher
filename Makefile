# nac-launcher
#
#   make          build the programs for the unit
#   make test     run all host tests
#   make check    formatting, lints (host and unit targets) and tests
#   make glibc    fetch the reproducible Debian 12 armel glibc 2.36 runtime and sysroot
#   make clean    remove build artefacts
#
# Machine-specific settings (toolchain, cache and temp paths) may go in an untracked local.mk.

.DEFAULT_GOAL := all

-include local.mk

CARGO ?= cargo
MUSL_TARGET := armv7-unknown-linux-musleabi
GNU_TARGET := armv7-unknown-linux-gnueabi

.PHONY: all test lint check glibc clean

all:
	$(CARGO) build --release --locked -p start-stop-stopper --target $(MUSL_TARGET)

test:
	$(CARGO) test --release --locked --workspace

lint:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --release --locked --workspace --all-targets -- -D warnings
	$(CARGO) clippy --release --locked --workspace --target $(MUSL_TARGET) -- -D warnings
	$(CARGO) clippy --release --locked --workspace --target $(GNU_TARGET) -- -D warnings

check: lint test

glibc:
	bash scripts/fetch-glibc.sh

clean:
	$(CARGO) clean
