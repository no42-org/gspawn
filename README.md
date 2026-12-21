# gspawn

gspawn is an agent for a Linux box that runs game servers.
The agent dials out to a broker over a WebSocket, so the box needs no inbound port.
This repository also holds the wire protocol and a small broker for development.

## State of the project

This is milestone 1 of 5.
No game server can be started yet.

Milestone 1 delivers the link between agent and broker:

- enrollment with a one-time token
- a reconnecting WebSocket link with ping and silence detection
- TLS with the system roots or a private CA
- the `hello`, `welcome` and `list` messages

Later milestones add the game servers themselves.

## Crates

| Crate | What it is |
| --- | --- |
| `gspawn` | The agent: the `gspawn` command and its library. |
| `gspawn-protocol` | The message types and the JSON Schema. |
| `gspawn-devbroker` | A broker for trying the agent by hand and for tests. |

The wire format is in [docs/protocol.md](docs/protocol.md).
The schema is [docs/protocol.schema.json](docs/protocol.schema.json).

## Build

`rust-toolchain.toml` pins the toolchain, and `rustup` installs it on the first build.
The code also builds on Rust 1.88, which `make msrv` checks.

```sh
cargo build --workspace
```

## Try the link locally

Start the dev broker in one terminal.
`t0ken` is a placeholder for the enrollment token.
The dev broker accepts the same token for every enrollment until it stops.
A real broker issues a token that works once.

```sh
cargo run -p gspawn-devbroker -- --token t0ken
```

Enroll the agent in a second terminal.
This writes the config file.
It refuses to replace a file that exists.
It creates the file's directory with mode 0700 when it is missing.
It checks that it can write the file before it sends the token, so a bad path does not use the token up.

```sh
cargo run -p gspawn -- up --broker http://127.0.0.1:8787 --insecure --token t0ken --config /tmp/gspawn-agent.toml
```

Run the agent.
It stops on Ctrl-C or SIGTERM.

```sh
cargo run -p gspawn -- run --config /tmp/gspawn-agent.toml
```

The broker prints an `enrolled` and a `connected` line.
Type commands at the broker's prompt:

| Command | Effect |
| --- | --- |
| `agents` | List the connected agents. |
| `list <agent_id>` | Ask an agent for its servers and print the reply. |
| `spawn <agent_id> <game> <config-file> [label]` | Start a server. The config file's text is sent as the config. |
| `stop <agent_id> <server_id>` | Stop a server. |
| `cmd <agent_id> <server_id> <command...>` | Run a console command on a ready server. |
| `status <agent_id> <server_id>` | Ask a ready server what it reports about itself. |
| `help` | Show the commands. |

For example, `list agent-1` prints an empty server list.

The dev broker keeps credentials in memory only.
After you restart it, the agent reconnects and the broker closes it with `unauthorized`.
Enroll again with a new config path.

### Options

`gspawn up` also takes `--ca-cert <file>` to trust a private CA, `--max-servers <n>` and `--config <path>`.
It stores the `--ca-cert` path as an absolute path, so `gspawn run` works from any directory.
It reads the token from `GSPAWN_TOKEN` when `--token` is absent.
Prefer `GSPAWN_TOKEN` on a shared box.
A `--token` argument shows up in `ps` output and in your shell history.
The default config path is `/etc/gspawn/agent.toml`.
`gspawn run` exits with status 2 when the config is missing or invalid.

`gspawn-devbroker` listens on `127.0.0.1:8787`.
Use `--listen <addr>` to change that.
Use `--tls-cert <file> --tls-key <file>` to serve HTTPS.

Set `GSPAWN_LOG` to change the agent's log level.
The default is `info`.

## Checks

```sh
make check
```

This runs the format check, clippy with warnings denied, and all tests.
`make msrv` builds on the minimum Rust version.
`make schema` regenerates the JSON Schema.

## License

MIT.
