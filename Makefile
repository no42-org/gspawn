# Copyright 2026 Ronny Trommer <ronny@no42.org>
# SPDX-License-Identifier: MIT

.PHONY: build test check msrv

build:
	cargo build --workspace --all-targets

test:
	cargo test --workspace

check:
	cargo fmt --check
	cargo clippy --workspace --all-targets -- -D warnings
	cargo test --workspace

# The workspace builds on its declared rust-version.
msrv:
	rustup toolchain install 1.85 --profile minimal
	cargo +1.85 check --workspace --all-targets
