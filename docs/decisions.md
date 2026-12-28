# Decisions

This page records decisions that shape gspawn and that the code alone does not explain.
Each entry says what was decided and why.

## Servers that stay (v0.4.0)

### The broker may name the port

Players keep the address they were given, so a server that starts again needs the port it had.
The agent never picks another port in its place, because the broker would then hand out a wrong address.
A failed start is easy to see, and a server on an unexpected port is not.

### A server may have no end

A lifetime protects a box from servers that a broker forgot.
A broker that keeps a list of servers does not forget them, so it may ask for no end with a lifetime of 0.
The default stays 12 hours.

### The Quake 3 image is built by its user

The game files are commercial, so the repository holds only the definition and the build.
The build takes the files from the owner's own copy, and no workflow runs it.

## Account links (v0.3.0)

### A box is linked by its broker, not by an identity provider

`gspawn up` without a token asks the broker for a page, and the owner approves the box there.
The broker decides how the owner signs in, so gspawn needs no setting for an identity provider and never holds a person's token.
The page can also show which box asks, which the device login of an identity provider cannot.

### The agent waits, and the owner clicks

The agent polls until the owner decides, so nothing has to be copied from the browser to the box.
Opening the page is not enough, because anyone can send someone a link.
The terminal and the page show the same code for the owner to compare.

### The token stays

A box without a person in front of it enrolls with a token.
An empty `GSPAWN_TOKEN` is an error and not a switch to the link, because it means that something went wrong with the token.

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

### Build provenance and a signed checksum file

Each release file carries a build provenance attestation, checked with `gh attestation verify`.
From the release after `v0.1.0` on, `SHA256SUMS` also carries a cosign keyless signature, and the release holds an SBOM.
The attestation covers what the signature does, but it needs the GitHub CLI.
The signature can be checked with cosign alone, as on every repository of the CI standard.

### A published release is never overwritten

A re-run of the release workflow on a published release fails before it attests anything.
The archives are not byte-reproducible, so a rebuild would replace files that people may have installed and verified.

### The release compiler comes from rust-toolchain.toml

The build container is only the musl build environment, and `rustup` installs the Rust release that `rust-toolchain.toml` names.
The Rust release is then named in one place, and a Rust update needs no new build image.
The compiler is verified by `rustup` against the release manifest, not pinned by an image digest.

### On the CI standard, with its own release files

The root `Makefile` and `mk/` come from the CI standard, and `mise.toml` pins the tools.
The gates are `check`, `commitlint` and `audit` of the standard, next to gspawn's own: `msrv`, `integration`, `integration-root`, `install` and `build-macos`.
CodeQL and Scorecard run on `main` and once a week, and they block no merge.

The release differs from the standard in three ways, all because of the installer:

- The files are static musl archives with the unit file inside, `install.sh` and `SHA256SUMS`.
  The standard would write a bare binary per platform and `checksums.txt`.
  `install.sh` of every published release reads the archive names and `SHA256SUMS`.
- Each archive is built on a runner of its own architecture, in the reusable workflow `dist.yml`.
  The standard builds everything in one job with `make release-build`, which would build `aarch64` under emulation.
- The signature is on `SHA256SUMS`, and `SHA256SUMS` does not list the SBOM.

Two more differences come from code scanning:

- An action pinned by commit installs mise.
  The standard pipes the installer from `mise.run` into a shell, and no hash pins that script.
- CodeQL also runs on pull requests, and it scans the code that ships.
  It leaves out `cfg(test)` code and the integration tests, whose sample passwords it reported as hard-coded secrets.

There is no container image of the agent, so the image steps of the standard do not apply.
The OpenArena sample image keeps its own workflow, started by hand.

### Donations buy nothing

gspawn is free under the MIT license and stays free.
A donation is a thank-you and brings no support contract, no feature and no early access.
