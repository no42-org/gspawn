# Copyright 2026 Ronny Trommer <ronny@no42.org>
# SPDX-License-Identifier: MIT

.PHONY: build test check shellcheck msrv schema images integration integration-tests integration-linux install-test-release install-test

build:
	cargo build --workspace --all-targets

test:
	cargo test --workspace

check: shellcheck
	cargo fmt --check
	cargo clippy --workspace --all-targets --features gspawn/integration -- -D warnings
	cargo test --workspace

shellcheck:
	shellcheck install.sh tests/install/run.sh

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

# The version of every crate, from [workspace.package] in Cargo.toml.
VERSION := $(shell sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$$/\1/p' Cargo.toml)
INSTALL_TEST_RELEASE := target/install-test/release
ARCHIVE := gspawn-$(VERSION)-$(shell uname -m)-unknown-linux-musl.tar.gz

# Writes a release for the host's architecture to $(INSTALL_TEST_RELEASE): the archive with
# gspawn, gspawn.service and LICENSE at its top level, install.sh with its version, and
# SHA256SUMS over both.
# The archive is named for musl, as a release archive is, but holds a binary built for the
# host's default target. It is for the install test only.
install-test-release:
	@test -n "$(VERSION)" || { echo "no version in [workspace.package] of Cargo.toml" >&2; exit 1; }
	cargo build --release -p gspawn
	rm -rf $(INSTALL_TEST_RELEASE)
	mkdir -p $(INSTALL_TEST_RELEASE)
	tar -czf $(INSTALL_TEST_RELEASE)/$(ARCHIVE) \
	  -C $(CURDIR)/target/release gspawn \
	  -C $(CURDIR)/packaging gspawn.service \
	  -C $(CURDIR) LICENSE
	sed 's/@VERSION@/$(VERSION)/' install.sh > $(INSTALL_TEST_RELEASE)/install.sh
	cd $(INSTALL_TEST_RELEASE) && sha256sum $(ARCHIVE) install.sh > SHA256SUMS

# Installs the release on this machine as a systemd service, drives up, status and down
# through it, and removes it again. Needs Linux with systemd, Docker and sudo.
# It changes the machine it runs on, so it is meant for CI.
install-test: install-test-release
	cargo build --release -p gspawn-devbroker
	sh tests/install/run.sh $(INSTALL_TEST_RELEASE)
