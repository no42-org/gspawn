# Contributing

Thank you for helping with gspawn.

## Before you start

Open an issue first, as a bug report or an enhancement request.
A pull request refers to its issue with a closing keyword, such as `Closes #12`.

## Build and test

You need `rustup`, `make`, [mise](https://mise.jdx.dev/) and Docker.
`rust-toolchain.toml` pins the Rust release and `mise.toml` pins every other tool.

```sh
make setup
make check
```

`make setup` installs the pinned tools.
CI runs `make check`, `make commitlint` and `make audit` on every pull request.
The other targets are in the [Makefile targets](README.md#makefile-targets) table.

## Commits

Commits follow [Conventional Commits](https://www.conventionalcommits.org/): `<type>[scope]: <description>`.
Every new source file starts with the copyright line and `SPDX-License-Identifier: MIT`, as the existing files do.

## Developer Certificate of Origin

All commits must be signed off with `git commit -s`.
The sign-off certifies the [DCO](https://developercertificate.org/).
The `Signed-off-by` trailer must name a human, the person responsible for the contribution.

## AI-assisted contributions

AI assistance is welcome.
A commit made with an AI agent also carries an `Assisted-by: <Agent>:<model>` trailer, such as `Assisted-by: ClaudeCode:claude-fable-5-2`, above the sign-off.
The human who signs off reviews all generated code and stays responsible for its correctness and its license compliance.

## Security

Do not report a vulnerability in a public issue.
See [SECURITY.md](SECURITY.md).
