# Decisions

This page records decisions that shape gspawn and that the code alone does not explain.
Each entry says what was decided and why.

## Registry login, bootstrap and release (v0.1.0)

### The broker holds the registry login

A box pulls private packages by itself, with a login the broker sends in `welcome`.
The box owner would otherwise have to place a credential on every box.
The login must be pull-only, because root on the box can read it.

### The box owner names the trusted prefixes

The agent uses a login only for a registry prefix the box owner named with `gspawn up --registry`.
The broker picks the package, and the owner decides where packages may come from.
A broker that is wrong or hostile can then not make a box pull from anywhere.

### A password never leaves the agent's memory in clear text

A registry password never appears in a log line, an error message, a reply, an event, a record or Debug output.
The status file, the config file and every message of `up`, `status` and `down` hold no password and no enrollment token.

### The enrollment token stays off command lines

`gspawn up` reads the token from `GSPAWN_TOKEN`.
A token on a command line shows in `ps` output and in the shell history, also as an argument of `sudo`.

### One install script and static binaries

A box owner installs with one line and needs no checkout and no Rust.
The binaries are static musl builds, so one archive per architecture runs on every distribution.
The script checks the archive against `SHA256SUMS` before it unpacks it.

### A release is a draft built from a tag

A tag `vX.Y.Z` runs the same gates as a pull request and creates a draft release.
A maintainer reads the draft and publishes it.
The tag must name the version in `Cargo.toml`, so a binary never reports another version than its release.

### Build provenance, no signature

Each release file carries a build provenance attestation, checked with `gh attestation verify`.
There is no cosign signature, because the attestation covers what a signature on the checksum file would.

### A published release is never overwritten

A re-run of the release workflow on a published release fails before it attests anything.
The archives are not byte-reproducible, so a rebuild would replace files that people may have installed and verified.

### The release compiler comes from rust-toolchain.toml

The build container is only the musl build environment, and `rustup` installs the Rust release that `rust-toolchain.toml` names.
The Rust release is then named in one place, and a Rust update needs no new build image.
The compiler is verified by `rustup` against the release manifest, not pinned by an image digest.

### Not on the full CI standard yet

The pipeline has a reusable gates workflow, least permissions and pinned actions.
It has no preview pipeline, no SBOM and no cosign signature.
That move changes the whole build and is its own piece of work.

### Donations buy nothing

gspawn is free under the MIT license and stays free.
A donation is a thank-you and brings no support contract, no feature and no early access.
