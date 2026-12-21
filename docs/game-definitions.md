# Game definitions

A game definition is a TOML file that tells the agent how to run one game.
The agent reads every `*.toml` file in its games directory when it starts.
The default directory is `/etc/gspawn/games`.
Set another with `gspawn run --games-dir <dir>`.
The agent reads the files once.
Restart the agent to pick up a change.

## Trust

Definitions live on the box, and the operator owns them.
The broker names a definition in `spawn`.
It cannot send an image, a command line, a path or a mount.
Everything that reaches the host comes from a file the operator put there.

## Keys

Every key is required.
The agent refuses a file with an unknown key.
It skips a file that is not valid and logs its file name and a fixed reason.
For a TOML error the reason gives the line and column.
It never logs what the file says.

| Key | Type | Rule |
| --- | --- | --- |
| **`name`** | string | 1 to 64 characters from `a-z`, `0-9`, `-` and `_`. The broker's `spawn.game` names it. Two files with one name keep the first in file name order. |
| **`version`** | string | Free text. Reported in `hello.games`. |
| **`image`** | string | The Docker image. The agent pulls it when the box does not have it. A name without a tag gets `latest`. |
| **`console`** | string | `openarena` or `quake3`. Picks the RCON dialect of the agent's console. |
| **`ports`** | table | `{ first = 27960, last = 27999 }`. UDP ports, `first` from 1, `first` at most `last`. Each server gets the lowest port that no live server holds and the box has free. |
| **`user`** | string | `uid:gid`, both numbers, and the uid is not 0. The agent checks it at load. The container runs as this user when the agent runs as root. Otherwise it runs as the agent's own user. |
| **`data_dir`** | string | Absolute path in the container. The server's own directory on the box is mounted here read-write. |
| **`config_path`** | string | Relative path below `data_dir` that names a file, with no `..`. The agent writes the broker's `config` text there before the start. |
| **`agent_config_mount`** | string | Absolute path in the container. The agent mounts the per-server password file here, read-only. The file holds the line from `password_line`. |
| **`ready_command`** | string | A console command, not empty. The agent sends it once a second after the container starts. The server is `ready` when it answers without an error. |
| **`quit_command`** | string | A console command, not empty. A stop of a `ready` server sends it and waits 10 seconds before it kills the container. A server that is still `starting` is killed at once. |
| **`password_line`** | string | One line for the per-server password file, with exactly one `{password}`. |
| **`command`** | array of strings | The container's command. At least one entry. `{port}` is the only placeholder. Any other `{` or `}` is refused. |

## What the agent adds

The agent makes a 24 character alphanumeric console password for each server.
It writes the password into the per-server password file from `password_line`, mode 0400.
The agent's own config file, which holds the broker credential, is never mounted into a container.
The password is never in a process argument, an environment variable, a label or a message to the broker.

Each container runs with host networking, a read-only root file system, all capabilities dropped and `no-new-privileges`.
It carries the labels `org.no42.gspawn.agent` and `org.no42.gspawn.server`, and the name `gspawn-<server_id>`.

## Example

`games/openarena.toml` is the definition that ships with the agent.

```toml
name = "openarena"
version = "1"
image = "ghcr.io/no42-org/gspawn-openarena:1"
console = "openarena"
ports = { first = 27960, last = 27999 }
user = "10001:10001"
data_dir = "/data"
config_path = "baseoa/server.cfg"
agent_config_mount = "/usr/lib/openarena-server/baseoa/gspawn.cfg"
ready_command = "echo gspawn-ready"
quit_command = "quit"
password_line = "set rconpassword \"{password}\""
command = [
  "/usr/games/openarena-server",
  "+set", "fs_homepath", "/data",
  "+set", "dedicated", "1",
  "+set", "net_port", "{port}",
  "+set", "net_port6", "{port}",
  "+set", "vm_game", "2",
  "+set", "logfile", "2",
  "+exec", "server.cfg",
  "+exec", "gspawn.cfg",
]
```

The broker's config lands in `/data/baseoa/server.cfg`.
The command runs it first and the password file `gspawn.cfg` second, so the agent's password wins.
The port comes from the command line.
`make images` builds the image from `images/openarena/Dockerfile`.

## What a config must not do

The agent's port and password win at the start.
The agent does not filter the broker's config.
A config must not change `net_port` or `rconpassword` later, and must not run `net_restart`.
OpenArena latches `net_port`, so a `net_restart` moves the server to the port in the config.
The agent's console still talks to the old port, so the agent loses the server.
The password file runs after the config.
A config that sets `rconpassword`, starts a map and then waits delays the agent's password.
The start probe may then fail with `start_timeout`.

## Not in this version

A definition has no `settings`, no `files` and no CPU or memory limits.
The broker cannot send files or change anything but the config text.
The agent does not reload definitions while it runs.
Do not remove a definition while its servers run.
A typo that makes the file invalid has the same effect.
After the next agent restart, a server of a missing definition whose container runs is listed as `unmanaged` under its own ID.
The broker can only stop it.
Its record stays as it is, so a corrected definition and another restart bring the server back.
A server whose container no longer runs ends as `failed` or `crashed` with the message `the game is not installed`.
