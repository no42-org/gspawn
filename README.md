# gspawn

gspawn is an agent for a Linux box that runs game servers.
The agent dials out to a broker over a WebSocket, so the box needs no inbound port.
This repository also holds the wire protocol and a small broker for development.

## State of the project

This is milestone 3 of 5, in progress.
The agent runs game servers in Docker.
OpenArena and Quake 3 Arena ship.

The agent does this today:

- enrolls with a one-time token
- keeps a reconnecting WebSocket link with ping and silence detection, over TLS with the system roots or a private CA
- starts, stops and watches game servers from TOML game definitions, and reports each state change as an event
- runs console commands and reads the status of a ready server
- finds its servers again after an agent restart
- fetches the files a `spawn` names, checks their SHA-256, caches them and mounts them read-only
- starts a server with the startup settings a `spawn` sets, such as `dedicated`, when the game definition declares them

Quake 3 Arena ships as a second game.
Its game data is licensed, so the image holds the engine only and the agent fetches the data.
[Run Quake 3](docs/quake3.md) has the steps.

## Crates

| Crate | What it is |
| --- | --- |
| `gspawn` | The agent: the `gspawn` command and its library. |
| `gspawn-protocol` | The message types and the JSON Schema. |
| `gspawn-devbroker` | A broker for trying the agent by hand and for tests. |

The wire format is in [docs/protocol.md](docs/protocol.md).
The schema is [docs/protocol.schema.json](docs/protocol.schema.json).
Game definitions are in [docs/game-definitions.md](docs/game-definitions.md).

## Build

`rust-toolchain.toml` pins the toolchain, and `rustup` installs it on the first build.
The code also builds on Rust 1.88, which `make msrv` checks.

```sh
cargo build --workspace
```

## Run a game server

You need a Linux box with Docker and a user that can use the Docker socket.
Docker Desktop does not work for playing.
Host networking there belongs to a virtual machine, so the server's port never reaches the machine's own network.
On a Mac or Windows machine you can still run the tests, see [Makefile targets](#makefile-targets).

1. Build the OpenArena image and the agent.

   ```sh
   make images
   cargo build --workspace
   ```

2. Start the dev broker in a first terminal.
   `t0ken` is a placeholder for the enrollment token.
   The dev broker accepts the same token for every enrollment until it stops.
   A real broker issues a token that works once.

   ```sh
   cargo run -p gspawn-devbroker -- --token t0ken
   ```

   Expected output:

   ```text
   listening on 127.0.0.1:8787, type help for commands
   ```

3. Enroll the agent in a second terminal.
   This writes the config file.
   It refuses to replace a file that exists.
   It creates the file's directory with mode 0700 when it is missing.
   It checks that it can write the file before it sends the token, so a bad path does not use the token up.

   ```sh
   cargo run -p gspawn -- up --broker http://127.0.0.1:8787 --insecure --token t0ken --config /tmp/gspawn-agent.toml
   ```

   Expected output in the second terminal:

   ```text
   enrolled as agent-1, config written to /tmp/gspawn-agent.toml
   ```

   The first terminal prints `enrolled agent-1`.

4. Write the server's config file.
   The broker sends its text with `spawn`.

   ```sh
   printf 'set sv_hostname "gspawn demo"\nmap oa_dm1\n' > /tmp/oa.cfg
   ```

5. Run the agent from the repository root, in the second terminal.
   It stops on Ctrl-C or SIGTERM and leaves the game servers running.

   ```sh
   cargo run -p gspawn -- run --config /tmp/gspawn-agent.toml --state-dir /tmp/gspawn-state --games-dir games
   ```

   Expected output in the broker terminal:

   ```text
   connected agent-1 (agent 0.1.0, protocol 0.3, x86_64, 8 cores, 16777216000 bytes of memory)
   ```

6. Spawn a server.
   Type at the broker's prompt in the first terminal.

   ```text
   spawn agent-1 openarena /tmp/oa.cfg Demo
   ```

   Expected output, with another server ID.
   The server is ready after a few seconds.

   ```text
   {
     "kind": "spawn",
     "server_id": "s-58sw6dxx46uw"
   }
   agent-1: s-58sw6dxx46uw is fetching
     address: 127.0.0.1
     port: 27960
   agent-1: s-58sw6dxx46uw is starting
     address: 127.0.0.1
     port: 27960
   agent-1: s-58sw6dxx46uw is ready
     address: 127.0.0.1
     port: 27960
   ```

   The broker prints each reply twice, once as indented JSON and once as a `reply from` line.
   The examples show the first form.
   The address is the local address of the route to the broker.
   Pass `--advertise-addr <address>` to `gspawn run` to give players another one.

7. Run a console command, read the status and stop the server.

   ```text
   cmd agent-1 s-58sw6dxx46uw echo hello
   status agent-1 s-58sw6dxx46uw
   stop agent-1 s-58sw6dxx46uw
   ```

   Expected output:

   ```text
   {
     "kind": "command",
     "output": "hello\n"
   }
   {
     "kind": "status",
     "name": "gspawn demo",
     "map": "oa_dm1",
     "max_players": 8,
     "players": []
   }
   agent-1: s-58sw6dxx46uw is stopping
     address: 127.0.0.1
     port: 27960
   agent-1: s-58sw6dxx46uw is stopped
     address: 127.0.0.1
     port: 27960
     reason: requested
   {
     "kind": "stop"
   }
   ```

8. Check that no container is left.

   ```sh
   docker ps -a --filter label=org.no42.gspawn.agent --format '{{.ID}}'
   ```

   Expected output: nothing.

The dev broker keeps credentials in memory only.
After you restart it, the agent reconnects and the broker closes it with `unauthorized`.
Enroll again with a new config path.

The agent keeps one record per server in `--state-dir`, and the game servers' files.
Fetched files are cached in `<state-dir>/cache`, one per SHA-256.
The cache is never emptied by the agent.
After you stop the agent and start it again, it finds the running servers again and the broker sees them in the next `hello`.

### Broker prompt

| Command | Effect |
| --- | --- |
| `agents` | List the connected agents. |
| `list <agent_id>` | Ask an agent for its servers and print the reply. |
| `spawn <agent_id> <game> <config-file> [label] [--file <path> <sha256> <url>]... [--set <name> <value>]...` | Start a server. The config file's text is sent as the config. Each `--file` names a file for the agent to fetch from `url` and mount at `path`. Each `--set` sets a startup setting of the game. |
| `stop <agent_id> <server_id>` | Stop a server. |
| `cmd <agent_id> <server_id> <command...>` | Run a console command on a ready server. |
| `status <agent_id> <server_id>` | Ask a ready server what it reports about itself. |
| `help` | Show the commands. |

### Options

`gspawn run` takes these flags:

| Flag | Default | Meaning |
| --- | --- | --- |
| **`--config <path>`** | `/etc/gspawn/agent.toml` | The config file written by `gspawn up`. |
| **`--state-dir <dir>`** | `/var/lib/gspawn` | Where the agent keeps its server records, server directories and the cache of fetched files. |
| **`--games-dir <dir>`** | `/etc/gspawn/games` | The directory with one [game definition](docs/game-definitions.md) file per game. |
| **`--advertise-addr <address>`** | The local address of the route to the broker | The address players use to reach this box. |
| **`--keep-ended-hours <n>`** | `4` | How long an ended server stays listed and keeps its record and server directory, counted while the agent runs. `0` drops it within a minute. |

`gspawn run` exits with status 2 when the config is missing or invalid.
`gspawn up` also takes `--ca-cert <file>` to trust a private CA, `--max-servers <n>` and `--config <path>`.
`--max-servers` sets how many game servers run at once, one per core by default.
It stores the `--ca-cert` path as an absolute path, so `gspawn run` works from any directory.
It reads the token from `GSPAWN_TOKEN` when `--token` is absent.
Prefer `GSPAWN_TOKEN` on a shared box.
A `--token` argument shows up in `ps` output and in your shell history.
The default config path is `/etc/gspawn/agent.toml`.

`gspawn-devbroker` listens on `127.0.0.1:8787`.
Use `--listen <addr>` to change that.
Use `--tls-cert <file> --tls-key <file>` to serve HTTPS.

Set `GSPAWN_LOG` to change the agent's log level.
The default is `info`.

## Makefile targets

```sh
make check
```

`make check` runs the format check, clippy with warnings denied, and all tests.
It needs no Docker.

| Target | Needs | What it does |
| --- | --- | --- |
| `make images` | Docker | Builds the OpenArena image `ghcr.io/no42-org/gspawn-openarena:1`. |
| `make integration` | Linux with Docker, host networking | Runs `images`, then `integration-tests`. |
| `make integration-tests` | Docker, the image from `make images`, host networking | Runs the integration tests with cargo and nothing else. |
| `make integration-linux` | Docker on any host, such as OrbStack or Docker Desktop | Builds the image on the host, then runs `make integration-tests` in a `rust:1.99.1` container that shares the Docker daemon's network. The repository is mounted at the same path inside. |
| `make msrv` | `rustup` | Builds on the minimum Rust version. |
| `make schema` | | Regenerates the JSON Schema. |

The integration tests start a real OpenArena server.
They remove the containers they start.

## License

MIT.
