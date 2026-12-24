# Copyright 2026 Ronny Trommer <ronny@no42.org>
# SPDX-License-Identifier: MIT

.PHONY: build test check msrv schema images integration integration-tests integration-linux

build:
	cargo build --workspace --all-targets

test:
	cargo test --workspace

check:
	cargo fmt --check
	cargo clippy --workspace --all-targets --features gspawn/integration -- -D warnings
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

IMAGE_OPENARENA := ghcr.io/no42-org/gspawn-openarena:1
# Pinned by digest, because a tag can move. Dependabot does not read this file, so the
# digest is updated by hand together with the version.
IMAGE_RUST := rust:1.99.1@sha256:8a4e90c7946b74626488b1446f712c0fe0ed1a596cbd3d871684bc9c5433ae07

images:
	docker build -t $(IMAGE_OPENARENA) \
		--label "org.no42.gspawn.definition=$$(cat packages/openarena/gspawn.toml)" \
		packages/openarena

# Needs Docker with host networking, so Linux. See integration-linux for other hosts.
# The tests run `gspawn down`, which removes every container on the Docker host that carries the gspawn agent label.
integration: images
	$(MAKE) integration-tests

# The tests only. The images must be built.
integration-tests:
	cargo test -p gspawn --features integration --test integration -- --test-threads=1

# Runs the same tests in a Linux container that shares the Docker daemon's network.
# The repository has the same path inside, because the agent hands Docker host paths to mount.
# The agent runs as root in there, as in production, so it hands the server files to the
# game's user. On a Linux host this leaves target/linux and target/integration-state owned
# by root. That is fine on a CI runner. Elsewhere, remove them with sudo.
integration-linux: images
	docker run --rm --network host \
	  -v /var/run/docker.sock:/var/run/docker.sock \
	  -v "$(CURDIR)":"$(CURDIR)" -w "$(CURDIR)" \
	  -e CARGO_TARGET_DIR="$(CURDIR)/target/linux" \
	  -e GSPAWN_TEST_STATE_ROOT="$(CURDIR)/target/integration-state" \
	  $(IMAGE_RUST) make integration-tests
