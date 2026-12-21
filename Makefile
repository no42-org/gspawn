# Copyright 2026 Ronny Trommer <ronny@no42.org>
# SPDX-License-Identifier: MIT

.PHONY: build test check msrv schema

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
	rustup toolchain install 1.88 --profile minimal
	cargo +1.88 check --workspace --all-targets

# Regenerate the protocol JSON Schema from the Rust types.
# Writes a temporary file first, so a failed build leaves the old schema in place.
schema:
	cargo run --quiet -p gspawn-protocol --example schema > docs/protocol.schema.json.tmp
	mv docs/protocol.schema.json.tmp docs/protocol.schema.json
