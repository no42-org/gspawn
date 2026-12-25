# Copyright 2026 Ronny Trommer <ronny@no42.org>
# SPDX-License-Identifier: MIT

.PHONY: build test check shellcheck msrv schema images integration integration-tests integration-linux image-publish dist-archive dist-sums dist tag-check install-test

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

# IMAGE_PLATFORM is empty by default, so the image has the platform of the Docker host.
images:
	docker build $(if $(IMAGE_PLATFORM),--platform $(IMAGE_PLATFORM)) -t $(IMAGE_OPENARENA) \
		--label "org.no42.gspawn.definition=$$(cat packages/openarena/gspawn.toml)" \
		packages/openarena

# Pushes the image for linux/amd64, and only when its tag is not in the registry yet,
# so a published tag never changes. The check runs first, so a refusal builds nothing.
# `docker manifest inspect` fails alike for an absent tag, a registry it may not read and a
# network error. Such a failure reads as "absent" here. The push then ends in the registry's
# refusal, or it succeeds because the tag was absent after all.
# Signing in to the registry is the caller's job.
image-publish:
	@if docker manifest inspect $(IMAGE_OPENARENA) >/dev/null 2>&1; then \
	  echo "$(IMAGE_OPENARENA) exists in the registry, change its tag in the Makefile" >&2; exit 1; \
	fi
	$(MAKE) images IMAGE_PLATFORM=linux/amd64
	docker push $(IMAGE_OPENARENA)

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
# Expanding it fails when there is none, so only the targets that need it fail.
CARGO_VERSION := $(shell sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$$/\1/p' Cargo.toml)
VERSION = $(or $(CARGO_VERSION),$(error no version in [workspace.package] of Cargo.toml))

# The architecture of a release archive, in the spelling of the Rust target.
DIST_ARCH := $(patsubst arm64,aarch64,$(shell uname -m))
DIST_PLATFORM_x86_64 := linux/amd64
DIST_PLATFORM_aarch64 := linux/arm64
DIST_PLATFORM = $(or $(DIST_PLATFORM_$(DIST_ARCH)),$(error DIST_ARCH $(DIST_ARCH) is not x86_64 or aarch64))
# The musl build environment: rustup, a C compiler and the musl headers. The Rust it ships
# is not used, see dist-archive. Pinned as IMAGE_RUST is, but by the digest of each
# platform's manifest: a daemon with the classic image store keeps one platform per index digest.
IMAGE_RUST_MUSL_x86_64 := rust:1.99.1-alpine@sha256:2c83bf1a38975801abfd05e92387242ab4d5f96fe05131e2a279f3009ad16393
IMAGE_RUST_MUSL_aarch64 := rust:1.99.1-alpine@sha256:0a555e8b51945db91fd7b8411b4272bb5b8bfa04261d31eaeb2ada564bc02632
IMAGE_RUST_MUSL = $(IMAGE_RUST_MUSL_$(DIST_ARCH))
# The Rust release the repository builds with, from the channel of rust-toolchain.toml.
TOOLCHAIN_CHANNEL := $(shell sed -n 's/^channel = "\(.*\)"$$/\1/p' rust-toolchain.toml)
DIST_ARCHIVE = dist/gspawn-$(VERSION)-$(DIST_ARCH)-unknown-linux-musl.tar.gz

# Builds a static gspawn for DIST_ARCH in a musl container and writes $(DIST_ARCHIVE)
# with gspawn, gspawn.service and LICENSE at its top level.
# The container runs with the caller's uid, so on Linux too dist/ and target/dist belong to
# the caller. CARGO_HOME moves into target/dist, because that uid cannot write the image's.
# The compiler is the channel of rust-toolchain.toml, as in every other build of the
# repository, so a new Rust release needs no new image. rustup installs it into target/dist,
# because the caller's uid cannot write the image's RUSTUP_HOME. It is installed by name with
# the minimal profile, since the build needs neither clippy nor rustfmt from the toolchain file.
# The readelf output is captured first, so a failing readelf stops the script.
# The archive is written only after the binary passed its checks.
dist-archive:
	mkdir -p dist target/dist
	rm -f $(DIST_ARCHIVE)
	docker run --rm --platform $(DIST_PLATFORM) --user "$$(id -u):$$(id -g)" \
	  -v "$(CURDIR)":"$(CURDIR)" -w "$(CURDIR)" \
	  -e CARGO_HOME="$(CURDIR)/target/dist/cargo-home" \
	  -e RUSTUP_HOME="$(CURDIR)/target/dist/rustup-home-$(DIST_ARCH)" \
	  -e CARGO_TARGET_DIR="$(CURDIR)/target/dist/$(DIST_ARCH)" \
	  $(IMAGE_RUST_MUSL) sh -euc '\
	    die() { echo "$$*" >&2; exit 1; }; \
	    rustup toolchain install "$(TOOLCHAIN_CHANNEL)" --profile minimal --no-self-update; \
	    export RUSTUP_TOOLCHAIN="$(TOOLCHAIN_CHANNEL)"; \
	    cargo build --release --locked -p gspawn; \
	    bin="$$CARGO_TARGET_DIR/release/gspawn"; \
	    headers=$$(readelf -lW "$$bin"); \
	    case "$$headers" in *"program interpreter"*) die "$$bin names an ELF interpreter" ;; esac; \
	    dynamic=$$(readelf -dW "$$bin"); \
	    case "$$dynamic" in *"(NEEDED)"*) die "$$bin needs a shared library" ;; esac; \
	    out=$$("$$bin" --version); \
	    [ "$$out" = "gspawn $(VERSION)" ] || die "gspawn --version printed: $$out"; \
	    stage="$$CARGO_TARGET_DIR/archive"; \
	    rm -rf "$$stage"; mkdir "$$stage"; \
	    cp "$$bin" packaging/gspawn.service LICENSE "$$stage"; \
	    tar -czf "$(DIST_ARCHIVE).tmp" -C "$$stage" gspawn gspawn.service LICENSE; \
	    mv "$(DIST_ARCHIVE).tmp" "$(DIST_ARCHIVE)"'

# Completes the release in dist/ around the archives there: install.sh with its version and
# SHA256SUMS in text mode over the archives and install.sh. Removes every other file first.
# sha256sum runs in the container of DIST_ARCH, so the lines are the same on Linux and on a Mac.
# The host writes both files, so they belong to the caller.
dist-sums:
	@ls dist/gspawn-$(VERSION)-*.tar.gz >/dev/null 2>&1 || { echo "dist/ holds no archive of version $(VERSION)" >&2; exit 1; }
	find dist -type f ! -name 'gspawn-$(VERSION)-*.tar.gz' -delete
	sed 's/@VERSION@/$(VERSION)/' install.sh > dist/install.sh
	docker run --rm --platform $(DIST_PLATFORM) -v "$(CURDIR)/dist":/dist -w /dist $(IMAGE_RUST_MUSL) \
	  sh -c 'sha256sum gspawn-$(VERSION)-*.tar.gz install.sh' > dist/SHA256SUMS.tmp
	mv dist/SHA256SUMS.tmp dist/SHA256SUMS

# Writes the whole release to dist/.
dist:
	$(MAKE) dist-archive DIST_ARCH=x86_64
	$(MAKE) dist-archive DIST_ARCH=aarch64
	$(MAKE) dist-sums

# Fails unless TAG names the version in Cargo.toml.
# The shell reads TAG from the environment, so a tag name never becomes shell text.
tag-check:
	@test "$$TAG" = "v$(VERSION)" || { echo "TAG is $$TAG, but the version in Cargo.toml asks for v$(VERSION)" >&2; exit 1; }

# Installs the release in dist/ for the host's architecture on this machine as a systemd
# service, drives up, status and down through it, and removes it again.
# Needs Linux with systemd, Docker and sudo.
# It changes the machine it runs on, so it is meant for CI.
install-test:
	$(MAKE) dist-archive
	$(MAKE) dist-sums
	cargo build --release -p gspawn-devbroker
	sh tests/install/run.sh dist
