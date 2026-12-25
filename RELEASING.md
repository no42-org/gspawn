# Releasing

Versions follow [SemVer](https://semver.org/).
A release is a tag `vX.Y.Z` and a GitHub release with the files the `release` workflow builds.

## Cutting a release

1. Check that CI on `main` is green.
2. Open a pull request `chore(release): vX.Y.Z` and merge it.
   It sets `version` in `[workspace.package]` of `Cargo.toml` to `X.Y.Z`.
   It sets the `version` of `gspawn-protocol` in `[workspace.dependencies]` to the same value.
   It also carries `Cargo.lock`, which `cargo update --workspace` updates.
   The first release, `v0.1.0`, needs no such pull request, because the workspace already has `0.1.0`.
3. Put your checkout on the merged commit: `git switch main && git pull`.
4. Tag it: `git tag -a vX.Y.Z -m "vX.Y.Z" && git push origin vX.Y.Z`.
5. Wait for the `release` workflow.
   It checks the tag and runs the gates.
   It builds one archive on an `x86_64` runner and one on an `aarch64` runner.
   It writes `install.sh` and `SHA256SUMS` and attests build provenance.
   Then it creates a **draft** release with these files:
   - `gspawn-X.Y.Z-x86_64-unknown-linux-musl.tar.gz`
   - `gspawn-X.Y.Z-aarch64-unknown-linux-musl.tar.gz`
   - `install.sh`, which installs version `X.Y.Z`
   - `SHA256SUMS`, over the two archives and `install.sh`
6. Edit the notes of the draft and publish it: `gh release edit vX.Y.Z --notes-file notes.md --draft=false`.

Each archive holds `gspawn`, `gspawn.service` and `LICENSE`.

A tag with a `-`, such as `v0.2.0-rc.1`, makes a prerelease.

Only a published release answers under `releases/latest`.
A draft and a prerelease do not.
So the install line of the README installs the new version only after the draft is published.

## When the tag does not match

The tag must be `v` followed by the version in `Cargo.toml`.
Otherwise the run fails in its first job, and it builds nothing.
`make tag-check TAG=vX.Y.Z` runs the same check on your machine.

A ruleset of the repository protects every tag that starts with `v`.
Such a tag cannot be moved or deleted once it is pushed.
A tag on the wrong commit is therefore not fixed by moving it.
Release the next version instead.

## Running it again

Re-run the workflow of a tag whose release is still a draft, and it replaces the files of the draft.
Re-run it once the release is published, and it fails before it attests anything or touches the release.
The published files stay the ones of the run that built them.

## Rehearsing a release

Start `release` by hand to try it without a tag:

```sh
gh workflow run release.yml --ref main
```

The run checks no tag.
It runs the gates and builds all four files, and it publishes nothing.
It attests nothing and creates no release.
Take the files from the artifact `release-files` of the run:

```sh
gh run download <run-id> --name release-files
```

`make dist` builds the same four files in `dist/` on your machine.
The archives are not byte for byte the same from one build to the next.
So their hashes differ from those of the release.

## Signing and provenance

The release has no cosign signature.
The `release` job attests the build provenance of the four files with `actions/attest-build-provenance`.
Verify an archive with the GitHub CLI:

```sh
gh attestation verify gspawn-X.Y.Z-x86_64-unknown-linux-musl.tar.gz --repo no42-org/gspawn
```

## The sample package

`make image-publish` builds the image that `IMAGE_OPENARENA` in the Makefile names, for `linux/amd64`, and pushes it.
Today that is `ghcr.io/no42-org/gspawn-openarena:1`.
It refuses when the tag is already in the registry.
To publish a new image:

1. Change the tag of `IMAGE_OPENARENA` in the Makefile in a pull request, and merge it.
2. Start the `package` workflow: `gh workflow run package.yml --ref main`.

The first push of a new package name creates the package in `ghcr.io/no42-org`.
Check its visibility in the settings of the package after that push.
Boxes can pull it without a login only when it is public.

## A mirror on the LAN

A box can install from a mirror of a release.
[Install](README.md#install) in the README says how to set one up.
