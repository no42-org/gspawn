# gspawn

A Rust agent that runs game servers in Docker on a Linux box and dials out to a broker over a WebSocket.

## Commands

- `make setup`: installs the pinned tools of `mise.toml` with `mise`. Run it once, and again after a change of that file.
- `make check`: the format check, clippy with warnings as errors, shellcheck, actionlint, zizmor, gitleaks, all tests and a release build. CI runs this.
- `make commitlint` and `make audit`: the commit messages of the branch, and `cargo audit`. CI runs both.
- `make msrv`: builds on the minimum Rust version, 1.88.
- `make fuzz`: runs each fuzz target for `FUZZ_SECONDS` seconds, by default 60.
- `make integration-linux`: the integration tests in a Linux container. They start a real game server and remove every container that carries the gspawn agent label.
- `make schema`: regenerates `docs/protocol.schema.json` after a change of the protocol types.
- `make release-build`: the release files in `dist/`. See `RELEASING.md`.
- One test: `cargo test -p gspawn <name>`.

CI steps call Makefile targets only.

## Layout

- `crates/gspawn-protocol`: the wire types and the JSON Schema. `docs/protocol.md` describes them, and a change of the types needs `make schema`.
- `crates/gspawn`: the agent. `main.rs` holds the commands `up`, `run`, `status` and `down`. The library keeps one module per thing it knows, such as `store`, `containers`, `packages`, `service` and `status`.
- `crates/gspawn-devbroker`: a broker for trying the agent by hand and for tests.
- `fuzz`: a `cargo-fuzz` target for each parser of outside text. A new such parser gets one.
- `packages/openarena`: the sample package.
- `packages/quake3`: a package that its user builds from their own game files. No game file and no such image is ever published.
- `install.sh` and `tests/install/run.sh`: the installer and its test, in POSIX sh.
- `Makefile` down to its `include` line and `mk/`: copied from the CI standard, the same in every repository. They keep the standard's header. Change gspawn's own targets below the `include` line only.

## Rules that are easy to get wrong

- A registry password, a credential, a poll secret or an enrollment token never appears in a log line, an error message, a reply, an event, a record, a file or Debug output.
- The enrollment token stays off command lines. It is read from `GSPAWN_TOKEN`.
- "Link" alone means the WebSocket connection, in `link.rs`. Linking a box to an account is an "account link", in `account_link.rs`.
- The repository is public. Docs and tests name registries only as `registry.example.org`, `registry.test` or `ghcr.io/no42-org`.
- Commits follow Conventional Commits and are signed off with `git commit -s`. See `CONTRIBUTING.md`.
- Every source file starts with the copyright line and `SPDX-License-Identifier: MIT`.
- Markdown has one sentence per line.
- Actions are pinned to a commit SHA with the full version in a trailing comment.
- A ruleset protects `main`: changes arrive by pull request, and the jobs of `.github/workflows/gates.yml` are required by name, as `gates / <job>`. Renaming a job there blocks every merge until the ruleset names the new one.

## Comments & Documentation
- Do NOT write comments that narrate *what* the code does (e.g., `// increment counter`, `# fetch user`). Let clear naming carry the intent.
- DO write brief comments explaining *why* non-obvious decisions exist (API quirks, race conditions, regulatory rules, performance trade-offs).
- Preserve all linter/compiler directives (`eslint-disable`, `type: ignore`, `@ts-expect-error`) and license headers.
- Update or delete adjacent comments whenever you modify the code they describe.
