# gspawn

[![ci](https://github.com/no42-org/gspawn/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/no42-org/gspawn/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/no42-org/gspawn)](https://github.com/no42-org/gspawn/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

gspawn is an agent for a Linux box that runs game servers.
The agent dials out to a broker over a WebSocket, so the box needs no inbound port.
This repository also holds the wire protocol and a small broker for development.

## State of the project

All six milestones are done.
The first release is [v0.1.0](https://github.com/no42-org/gspawn/releases/tag/v0.1.0).
The decisions behind the last milestone are in [docs/decisions.md](docs/decisions.md).
The agent runs game servers in Docker.
OpenArena ships as the sample package.
A [Quake 3 package](docs/packages.md#quake-3) is built from your own game files.

The agent does this today:

- enrolls by a link its owner approves in a browser, or with a one-time token
- keeps a reconnecting WebSocket link with ping and silence detection, over TLS with the system roots or a private CA
- starts, stops and watches game servers from packages, each under a name the broker picks, and reports each state change as an event
- runs console commands and reads the status of a ready server
- finds its servers again after an agent restart, and carries on with a server that was still fetching its image
- runs the Docker images below the registry prefixes the operator trusts, and reads the definition of a game from the image's label
- pulls a package from a registry that needs a login, with a login the broker sends
- lists the packages on the box in its `hello`
- starts a server with the startup settings a `spawn` sets, such as `dedicated`, when the package's definition declares them
- stops a server when its lifetime runs out, or lets it run without an end
- gives a server the port the broker names, or picks a free one
- keeps the log of an ended server and reads the newest lines of a server's log
- keeps an ended server for a retention time, or until the broker purges it
- lists the files an ended server left, with size and SHA-256: what the globs of its package's `artifacts` match, and its server log
- uploads one of those files to a URL the broker names, with HTTP PUT, and reports the size and SHA-256 it sent
- installs as a systemd service with `install.sh`, enrolls and starts the service with `gspawn up`, reports how it is with `gspawn status`, and takes the box out of service with `gspawn down`

A package is a Docker image that carries its definition as a label.
A server name is 1 to 63 characters from `a-z`, `0-9` and `-`.
It starts and ends with a letter or digit.
Sending the same spec again is safe, so the name is the retry key.
[Packages](docs/packages.md) says how to build one.

## Crates

| Crate | What it is |
| --- | --- |
| `gspawn` | The agent: the `gspawn` command and its library. |
| `gspawn-protocol` | The message types and the JSON Schema. |
| `gspawn-devbroker` | A broker for trying the agent by hand and for tests. |

The wire format is in [docs/protocol.md](docs/protocol.md).
The schema is [docs/protocol.schema.json](docs/protocol.schema.json).
Packages are in [docs/packages.md](docs/packages.md).

## Install

Install gspawn on a Linux box as a systemd service:

```sh
curl -fsSL https://github.com/no42-org/gspawn/releases/latest/download/install.sh | sudo sh
```

The script installs `/usr/local/bin/gspawn` and `/etc/systemd/system/gspawn.service`.
It does not enable the service.
Its last line is the `gspawn up` command to run next:

```sh
sudo gspawn up --broker <broker-url> --registry <prefix>
```

`gspawn up` prints a link and waits.
Open the link in any browser, check that the page shows the code of the terminal, and approve the box.
The command then finishes by itself and starts the service.

A box without a person in front of it enrolls with a one-time token from the broker.
Read the token into `GSPAWN_TOKEN` first:

```sh
read -r GSPAWN_TOKEN && export GSPAWN_TOKEN
sudo --preserve-env=GSPAWN_TOKEN gspawn up --broker <broker-url> --registry <prefix>
```

`read` takes the token from the terminal, so it stays out of `ps` output and your shell history.
Do not write `sudo GSPAWN_TOKEN=<token> gspawn up`, because that puts the token on the command line of `sudo`.
`gspawn up`, `gspawn status` and `gspawn down` need root with the default paths, because `/etc/gspawn` and `/var/lib/gspawn` have mode 0700.
Without root they stop with an error that names the path.
When they could not read it for lack of permission, the error ends with `run it with sudo`.

The script checks the box first and installs nothing when a check fails:

- it runs as root
- the box runs Linux on `x86_64` or `aarch64`
- systemd is the running init
- `tar`, `sha256sum`, `awk`, and `curl` or `wget` are there
- Docker runs as the root daemon, not rootless and not Docker Desktop

It checks the archive against the release's `SHA256SUMS` before it unpacks it.

To install from a mirror on the LAN, copy four files of a release into one directory of a web server with HTTPS.
They are the two archives, `install.sh` and `SHA256SUMS`.
Point `GSPAWN_RELEASE_URL` at that directory:

```sh
curl -fsSL https://mirror.example.org/gspawn/install.sh | sudo GSPAWN_RELEASE_URL=https://mirror.example.org/gspawn sh
```

The script takes the archive and `SHA256SUMS` from there.
It installs the version it carries, so one directory holds one release.

Running the script again upgrades gspawn.
It restarts the service when the service runs.

Verify where an archive was built with the GitHub CLI.
Download the archive from the release first, because the check reads the file on disk:

```sh
gh attestation verify gspawn-<version>-<arch>-unknown-linux-musl.tar.gz --repo no42-org/gspawn
```

[RELEASING.md](RELEASING.md) says how a release is made.

## Build

Build gspawn from a checkout to work on it.
A box that only runs game servers needs no build, see [Install](#install).
`rust-toolchain.toml` pins the toolchain, and `rustup` installs it on the first build.
The code also builds on Rust 1.88, which `make msrv` checks.

```sh
cargo build --workspace
```

`make release-build` builds the release files in `dist/`, see [Makefile targets](#makefile-targets).

## Run a game server

This runs one game server on a box with gspawn installed, under the dev broker.
The box needs Linux, systemd and Docker as the root daemon.
Docker Desktop does not work for playing.
Host networking there belongs to a virtual machine, so the server's port never reaches the machine's own network.
On a Mac or Windows machine you can still run the tests, see [Makefile targets](#makefile-targets).

1. Install gspawn on the box, as [Install](#install) says.

2. Start the dev broker from a checkout of this repository.
   Run it in a second terminal on the box, or on another machine.
   `t0ken` is a placeholder for the enrollment token.
   The dev broker accepts the same token for every enrollment until it stops.
   A real broker issues a token that works once.
   `--uploads` names the directory for the files the agent uploads.

   ```sh
   cargo run -p gspawn-devbroker -- --token t0ken --uploads /tmp/gspawn-uploads
   ```

   Expected output:

   ```text
   listening on 127.0.0.1:8787, type help for commands
   ```

   On another machine, add `--listen <address>:8787` with an address of that machine the box can reach.
   The broker puts that address into the upload URL, so do not listen on `0.0.0.0`.

3. Enroll the box in the first terminal.

   ```sh
   sudo gspawn up --broker http://127.0.0.1:8787 --insecure --registry ghcr.io/no42-org
   ```

   It prints a link and waits, with a code of its own each time:

   ```text

   To link this box, open:
       http://127.0.0.1:8787/link/KDWP-TRXM
   Check that the page shows the code KDWP-TRXM.
   Waiting for approval...
   ```

   The dev broker has no page behind the link.
   It prints a `link request` line with the code and the facts of the box.
   Approve the box at its prompt in the second terminal, with the code of your terminal:

   ```text
   approve KDWP-TRXM demo-box
   ```

   To enroll with the token instead, set `GSPAWN_TOKEN` as [Install](#install) says and type `t0ken`.

   With the broker on another machine, put its address into `--broker`.
   `--insecure` allows the plain `http` URL of the dev broker.
   Over `http` to another machine the credential travels in plain text, which is fine for a test only.
   `--registry` names the prefix the box trusts.

   `gspawn up` writes the config file `/etc/gspawn/agent.toml`.
   It refuses to replace a file that exists.
   It creates the file's directory with mode 0700 when it is missing.
   It checks that it can write the file before it contacts the broker, so a bad path does not use a token up.
   Then it starts the `gspawn` service.

   Expected output in the first terminal:

   ```text

   Linked to dev as "demo-box". Service started.
   ```

   The broker terminal prints `approved KDWP-TRXM` and `enrolled agent-1`, and then this line when the service connects:

   ```text
   connected agent-1 (agent 0.4.1, protocol 0.8, x86_64, 2 cores, 4112908288 bytes of memory)
   ```

4. Check the agent in the first terminal.

   ```sh
   sudo gspawn status
   ```

   Expected output, with the numbers of your box:

   ```text
   agent id    agent-1
   version     0.4.1
   pid         4242
   broker      http://127.0.0.1:8787/
   link        connected for 12 s, protocol 0.8
   registries  ghcr.io/no42-org
   servers     0
   ```

5. Write the server's config file on the broker's machine.
   The broker sends its text with `spawn`.

   ```sh
   printf 'set sv_hostname "gspawn demo"\nmap oa_dm1\n' > /tmp/oa.cfg
   ```

6. Spawn a server.
   The broker picks the server's name, here `demo`.
   Type at the broker's prompt in the second terminal.

   ```text
   spawn agent-1 demo gspawn-openarena:1 /tmp/oa.cfg
   ```

   The agent pulls `ghcr.io/no42-org/gspawn-openarena:1` while the server is `fetching`.
   The image in the registry is for `x86_64` only.
   On an `aarch64` box, build it with `make images` before you spawn, and the agent pulls nothing.

   Expected output.
   The server is ready a few seconds after the pull.
   The server has no port while it is `fetching`.

   ```text
   agent-1: demo is fetching
     address: 127.0.0.1
   {
     "kind": "spawn",
     "server": {
       "spec": {
         "name": "demo",
         "package": "gspawn-openarena:1"
       },
       "status": {
         "state": "fetching",
         "address": "127.0.0.1"
       }
     }
   }
   agent-1: demo is starting
     address: 127.0.0.1
     port: 27960
   agent-1: demo is ready
     address: 127.0.0.1
     port: 27960
   ```

   The broker prints each reply twice, once as indented JSON and once as a `reply from` line.
   The examples show the first form.
   The reply and the first events can arrive in either order.
   The address is the local address of the route to the broker, so `127.0.0.1` with the broker on the box.
   Pass `--advertise-addr <address>` to `gspawn up` to give players another one.
   Send the same `spawn` again and the agent answers with the server as it is now.
   Send the name with another config and it answers `name_conflict`.

7. Run a console command, read the status and stop the server.

   ```text
   cmd agent-1 demo echo hello
   status agent-1 demo
   stop agent-1 demo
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
   agent-1: demo is stopping
     address: 127.0.0.1
     port: 27960
   agent-1: demo is stopped
     address: 127.0.0.1
     port: 27960
     reason: requested
   {
     "kind": "stop"
   }
   ```

8. Read the log of the stopped server.

   ```text
   logs agent-1 demo 20
   ```

   `logs` prints the last 20 lines the server wrote, one per line.
   The agent saved them when the server ended.

9. List the files the stopped server left, and upload one to the broker.

   ```text
   artifacts agent-1 demo
   upload agent-1 demo server.log
   ```

   Expected output, with the sizes and hashes of your run:

   ```text
   baseoa/games.log  0 bytes  sha256 <sha256>
   server.log  5120 bytes  sha256 <sha256>
   {
     "kind": "upload"
   }
   received server.log of demo: 5120 bytes, sha256 <sha256>, in /tmp/gspawn-uploads/1-demo-server.log
   agent-1: demo sent server.log: 5120 bytes, sha256 <sha256>
     the received file has the reported sha256
   ```

   The sample package lists `baseoa/games.log`, the game log of OpenArena.
   `server.log` is the server log the agent saved.
   The broker writes each upload to `<ticket>-<server>-<artifact>` in its uploads directory.
   Then it compares the file with the SHA-256 the agent reports in `upload_done`.

10. Purge the server.

    ```text
    purge agent-1 demo
    ```

    `purge` answers `{"kind": "purge"}`, and the server is no longer in `list`.

11. Check that no container is left.

    ```sh
    sudo docker ps -a --filter label=org.no42.gspawn.agent --format '{{.ID}}'
    ```

    Expected output: nothing.

12. Take the box out of service.

    ```sh
    sudo gspawn down
    ```

    It stops and disables the service, and removes the config file and the agent's files.
    It asks `Remove all of this? [y/N]` first.
    The broker terminal prints `disconnected agent-1`.
    gspawn stays installed, so `gspawn up` can enroll the box again.

The dev broker keeps credentials in memory only.
After you restart it, the agent reconnects and the broker closes it with `unauthorized`.
Run `sudo gspawn down`, then enroll again.

The agent keeps one record per server in `/var/lib/gspawn`, and the game servers' files.
After `sudo systemctl restart gspawn`, it finds the running servers again and the broker sees them in the next `hello`.

### Broker prompt

| Command | Effect |
| --- | --- |
| `agents` | List the connected agents. |
| `approve <code> [box-name]` | Approve the account link with this code, for the account `dev`. The box gets its host name when no name is given. |
| `reject <code>` | Reject the account link with this code. |
| `list <agent_id>` | Ask an agent for its servers and print the reply. |
| `spawn <agent_id> <name> <package> <config-file> [--set <name> <value>]... [--lifetime <secs>] [--port <port>]` | Start a server named `<name>`. `package` is a package name, as `repository:tag`. The config file's text is sent as the config. Each `--set` sets a startup setting of the package. The agent stops the server after `--lifetime` seconds, 60 to 604800, or after 12 hours. With `--lifetime 0` it never does. `--port` names the port, and without it the agent picks one. |
| `stop <agent_id> <name>` | Stop a server. |
| `purge <agent_id> <name>` | Delete an ended server with its container and its files. |
| `logs <agent_id> <name> [lines]` | Print the newest log lines of a server, 1 to 1000, 50 if left out. |
| `cmd <agent_id> <name> <command...>` | Run a console command on a ready server. |
| `status <agent_id> <name>` | Ask a ready server what it reports about itself. |
| `artifacts <agent_id> <name>` | List the files an ended server left, one per line, with size and SHA-256. |
| `upload <agent_id> <name> <artifact>` | Have the agent send one artifact of an ended server to this broker. Needs `--uploads`. The broker never prints the upload URL. |
| `help` | Show the commands. |

### Options

`gspawn run` takes these flags.
The last three are also flags of `gspawn up`, which writes them to the config file as `registries`, `advertise_addr` and `keep_ended_hours`.
`gspawn run` reads them from the file, and a flag of `gspawn run` wins over the file.
A `--registry` flag replaces the whole list of the file.
To change a setting, edit the file and restart the service.

| Flag | Default | Meaning |
| --- | --- | --- |
| **`--config <path>`** | `/etc/gspawn/agent.toml` | The config file written by `gspawn up`. |
| **`--state-dir <dir>`** | `/var/lib/gspawn` | Where the agent keeps its server records and server directories. |
| **`--registry <prefix>`** | none | A registry prefix this box trusts, such as `registry.example.org/games`. It starts with a registry host. Repeat the flag for more. Without it, every `spawn` ends as `failed`. See [Packages](docs/packages.md). |
| **`--advertise-addr <address>`** | The local address of the route to the broker | The address players use to reach this box. |
| **`--keep-ended-hours <n>`** | `4` | How long an ended server stays listed and keeps its record and server directory, counted while the agent runs. `0` drops it within a minute. |

`gspawn run` exits with status 2 when the config is missing or invalid, and when a registry prefix of `--registry` or of the config file is invalid.
`gspawn up` also takes `--ca-cert <file>` to trust a private CA, `--max-servers <n>`, `--config <path>` and `--state-dir <dir>`.
It refuses a state directory that holds server records of an earlier enrollment.
It also refuses while the status file in the state directory names an agent that still runs.
`--max-servers` sets how many game servers run at once, one per core by default.
It stores the `--ca-cert` path as an absolute path, so `gspawn run` works from any directory.
It reads the token from `GSPAWN_TOKEN` when `--token` is absent.
Without either it prints a link to approve in a browser, and waits until the link expires.
Ctrl-C ends the wait and leaves nothing behind.
An empty token is an error.
Prefer `GSPAWN_TOKEN` on a shared box.
A `--token` argument shows up in `ps` output and in your shell history.
The default config path is `/etc/gspawn/agent.toml`.

`gspawn up` also starts the agent as a systemd service, when it can.
It does so when `--config` and `--state-dir` are both the defaults and `/etc/systemd/system/gspawn.service` exists.
The unit file is `packaging/gspawn.service`.
It then runs `systemctl enable --now gspawn` and prints `enrolled as <id>, service started`, or `Linked to <account> as "<box>". Service started.` after a link.
When the start fails, `gspawn up` still keeps the config file.
It prints the reason and `gspawn: start it with: systemctl enable --now gspawn` to stderr, and exits with status 1.

`gspawn-devbroker` listens on `127.0.0.1:8787`.
Use `--listen <addr>` to change that.
Use `--tls-cert <file> --tls-key <file>` to serve HTTPS.
Use `--uploads <dir>` to receive uploads into `<dir>`, which it creates when missing.
Use `--registry-login <registry>` to send one registry login in every welcome.
It reads the user from `GSPAWN_REGISTRY_USER` and the password from `GSPAWN_REGISTRY_PASSWORD`, and exits with status 2 when either is unset or empty.
Without `--tls-cert`, the login crosses the network in plain text, so use a login that guards nothing or stay on one machine.
Ticket numbers start at 1 with each start of the broker, so a second run writes over the files of an earlier run in the same directory.
The upload URL names the scheme and the address the broker listens on, so listen on an address the agent can reach.

`gspawn status` tells whether the agent runs, whether it is connected and which servers it has.
It reads the status file the running agent keeps in the state directory.
Pass `--state-dir <dir>` when the agent uses another directory than `/var/lib/gspawn`.

```text
agent id    agent-1
version     0.4.1
pid         4242
broker      https://broker.example.org/
link        connected for 3 m, protocol 0.8
registries  registry.example.org/games (login), ghcr.io/no42-org
servers     1
  match-7  openarena:1  ready  27960
```

It exits with status 0 when the agent runs and is connected.
It exits with status 1 when the agent runs without a connection, and when it does not run at all.
In that last case it prints `the agent is not running`.
When it cannot read the status file, it prints why to stderr and exits with status 1.

`gspawn down` takes the box out of service, so that a later `gspawn up` finds nothing of this enrollment.
It removes every game server container on the box, whatever agent it belongs to.
It also removes the agent's files from the state directory, and the config file.
These are the status file, the server records, server logs, secrets and server directories.
Pass `--config <path>` and `--state-dir <dir>` when the agent uses other paths than the defaults.

It works in this order:

1. It refuses any other file than a gspawn config at `--config`.
   A gspawn config is a TOML table with the key `agent_id`.
   Remove another file by hand.
   It also refuses a state directory that holds `servers` or `secrets` but no `meta`, because gspawn did not make it.
2. It stops and disables the systemd service, when both paths are the defaults and the unit file is installed.
3. It refuses while an agent still runs, and names the agent's process ID.
   An agent counts when the status file in the state directory names it.
   On Linux, any process `gspawn run` on the box counts too.
   The service of step 2 is stopped and disabled by then, and stays so.
4. It kills each running container, waits up to 30 seconds for it to exit, and removes it.
5. It removes the agent's files from the state directory.
6. It deletes the config file.

It prints what it will remove and asks `Remove all of this? [y/N]`.
`--yes` skips the question.
Without a terminal on stdin it needs `--yes`.
It exits with status 0 when the box is clean, also when there was nothing to clean.
On a failure it exits with status 1, and the message says what is left.
Run it again to carry on.
When Docker does not answer, it removes nothing.

Run `gspawn down` on the host, not inside a container, because it cannot see an agent outside its own container.

`gspawn down` sends no event to the broker.
The broker sees only that the agent no longer connects.

`gspawn down` leaves the program, the unit file, the directories `/etc/gspawn` and `/var/lib/gspawn`, and any other file in the state directory, such as a temporary file a crash left.
To remove gspawn from the box, delete them too:

```sh
sudo rm -r /usr/local/bin/gspawn /etc/systemd/system/gspawn.service /etc/gspawn /var/lib/gspawn
sudo systemctl daemon-reload
```

Set `GSPAWN_LOG` to change the agent's log level.
The default is `info`.

## Packages

A game is a Docker image that carries its definition as the label `org.no42.gspawn.definition`.
`packages/openarena` is the sample.
[docs/packages.md](docs/packages.md) describes the label, the trust rules and how to name a package.
The broker can send a login for a registry host.
The agent then pulls from that host with it.
`docker pull` and `docker load` by hand still work.

## Makefile targets

```sh
make setup
make check
```

`make setup` installs the tools that `mise.toml` pins.
It needs [mise](https://mise.jdx.dev/).
`make check` runs the format check, the linters, all tests and a release build.
The linters are clippy with warnings denied, shellcheck, actionlint and zizmor on the workflows, and gitleaks.
It needs no Docker.
`make help` lists the targets that every repository of the CI standard has.

| Target | Needs | What it does |
| --- | --- | --- |
| `make audit` | `make setup` | Checks the dependencies in `Cargo.lock` against the RustSec advisories. |
| `make commitlint` | | Checks the commits of `COMMIT_RANGE`, by default `origin/main..HEAD`: a Conventional Commit subject and a sign-off. |
| `make release-build` | Docker that runs `linux/amd64` and `linux/arm64` | Empties `dist/`, then runs `make dist`. |
| `make dist` | Docker that runs `linux/amd64` and `linux/arm64` | Writes the whole release to `dist/`: an archive for each of `x86_64` and `aarch64`, `install.sh` and `SHA256SUMS`. |
| `make dist-archive` | Docker | Builds a static musl `gspawn` for `DIST_ARCH` in a Rust Alpine container, with the Rust release that `rust-toolchain.toml` names, and writes its archive to `dist/`. `DIST_ARCH` is `x86_64` or `aarch64` and defaults to the host's architecture. |
| `make dist-sums` | Docker, an archive in `dist/` | Writes `install.sh` with its version and `SHA256SUMS` over the archives and `install.sh` to `dist/`. It removes every other file from `dist/` first. |
| `make images` | Docker | Builds the OpenArena image `ghcr.io/no42-org/gspawn-openarena:1`. |
| `make image-publish` | Docker, a sign-in to `ghcr.io` | Pushes the OpenArena image for `linux/amd64`. It refuses when the tag is already in the registry, and builds nothing then. The `package` workflow runs it. |
| `make integration` | Linux with Docker, host networking | Runs `images`, then `integration-tests`. |
| `make integration-tests` | Docker, the image from `make images`, host networking | Runs the integration tests with cargo and nothing else. |
| `make integration-linux` | Docker on any host, such as OrbStack or Docker Desktop | Builds the image on the host, then runs `make integration-tests` in a Rust container that shares the Docker daemon's network. The repository is mounted at the same path inside. |
| `make install-test` | Linux with systemd, Docker and `sudo` | Writes the release for the host's architecture to `dist/` with `dist-archive` and `dist-sums`, installs it with `install.sh`, and drives `gspawn up`, `status` and `down` through the installed service. It changes the machine it runs on, so it is meant for CI. |
| `make fuzz` | `make setup` | Feeds generated input to each parser that reads text from outside the agent, for `FUZZ_SECONDS` seconds each, by default 60. `make -j4 fuzz` runs them side by side. A failing input lands in `fuzz/artifacts/`. |
| `make msrv` | `rustup` | Builds on the minimum Rust version. |
| `make sbom` | `make setup` | Writes a CycloneDX SBOM of the agent to `dist/`. |
| `make schema` | | Regenerates the JSON Schema. |
| `make tag-check TAG=<tag>` | | Fails unless `TAG` is `v` followed by the version in `Cargo.toml`. |

The integration tests start a real OpenArena server.
They remove the containers they start.
They also remove every container on the Docker host that carries the gspawn agent label, because they run `gspawn down`.

## Support

gspawn is free and open source, and it stays that way.
A donation is a thank-you that helps to pay for the time spent on releases, security fixes, issues and docs.
It buys nothing: no support contract, no feature and no early access.

- [GitHub Sponsors](https://github.com/sponsors/indigo423)
- [Ko-fi](https://ko-fi.com/indigo423)

Supporters who agree to be named are listed in [SPONSORS.md](SPONSORS.md).
A good bug report or a pull request helps as much.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for how to contribute, [SUPPORT.md](SUPPORT.md) for where questions go and [SECURITY.md](SECURITY.md) for how to report a vulnerability.

## License

MIT.
