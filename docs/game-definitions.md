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
It cannot send an image, a command line or a mount.
It can name files to fetch, and the definition decides which paths it admits.
The shipped definitions admit `.pk3` files only, so a broker can add maps and mods but no native library.
It can set the startup settings a definition declares.
A value is one word from a fixed set of characters, so it cannot add a second command to the command line.

## Keys

Every key in the first table is required.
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
| **`command`** | array of strings | The container's command. At least one entry. `{port}` is the server's port, and `{name}` is the value of the setting `name`. Any other `{` or `}` is refused. |

These keys are optional.
They say which files a `spawn` may name in `files`.
A definition without them takes no files.

| Key | Type | Rule |
| --- | --- | --- |
| **`content_dir`** | string | Absolute path in the container. The `path` of a file is relative to it. Each fetched file is mounted there read-only. Required when one of the next two keys is set. |
| **`required_files`** | array of tables | `[{ path = "baseq3/pak0.pk3", description = "Quake 3 game data" }]`. Every `spawn` must name each `path`. The `description` is for the reader of the file. |
| **`allowed_files`** | array of strings | Patterns for the other paths a `spawn` may name, such as `*/*.pk3`. A `*` matches any run of characters inside one path component. There is no other wildcard. |

A path or pattern is a plain relative path: no leading `/`, and no empty, `.` or `..` component.
The agent refuses a `spawn` whose file path is not plain, matches no rule or appears twice, with `file_not_allowed`.
It refuses a `spawn` that leaves out a required file with `missing_file`.

A mod often ships loose files next to its `.pk3` files, such as config directories.
With `.pk3` patterns only, those do not reach the box.
Pack them into a `.pk3` of your own and name that.

## Settings

Some things an engine reads from its command line only, such as `fs_game` and `dedicated` in ioquake3.
A definition declares each one as a setting, and a `spawn` sets it in `settings`.
The `settings` table is optional.
A definition without it takes no settings.

```toml
[settings.dedicated]
default = "1"
values = ["1", "2"]

[settings.fs_game]
default = "baseq3"
free = true
```

| Key | Type | Rule |
| --- | --- | --- |
| **`default`** | string | The value when a `spawn` leaves the setting out. It must be a value the setting takes. |
| **`values`** | array of strings | The values the setting takes. At least one. |
| **`free`** | boolean | `true`: the setting takes any value the rule below admits. |

A setting has either `values` or `free = true`, never both.
`free = false` is refused: leave the key out.
Its name is 1 to 64 characters from `a-z`, `0-9` and `_`, and it is not `port`.
The command must name every setting as `{name}` at least once.

Every value follows one rule: 1 to 64 characters from `A-Z`, `a-z`, `0-9`, `_`, `-` and `.`, and the first is neither a dot nor a dash.
The rule holds for a `default`, for each entry in `values` and for a free value in a `spawn`.
A definition that breaks it does not load.
The rule is fixed and not a pattern in the definition, so a definition cannot get it wrong.
ioquake3 joins its arguments with spaces and starts a new command at every `+`.
A value without a space and without a `+` stays one word of one command.
A value that names a directory, such as `fs_game`, cannot be `.` or `..`.
A value never reads as an option of the engine, because it does not start with a dash.

The agent refuses a `spawn` with a setting the definition does not declare, or with a value the setting does not take, with `setting_not_allowed`.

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
# The engine's base path. A broker may add .pk3 files to the game directory, such as maps.
content_dir = "/usr/lib/openarena-server"
allowed_files = ["baseoa/*.pk3"]
ready_command = "echo gspawn-ready"
quit_command = "quit"
password_line = "set rconpassword \"{password}\""
command = [
  "/usr/games/openarena-server",
  "+set", "fs_homepath", "/data",
  "+set", "dedicated", "{dedicated}",
  "+set", "net_port", "{port}",
  "+set", "net_port6", "{port}",
  "+set", "vm_game", "2",
  "+set", "logfile", "2",
  "+exec", "server.cfg",
  "+exec", "gspawn.cfg",
]

# 1 is a LAN server. 2 also announces the server to the master servers.
[settings.dedicated]
default = "1"
values = ["1", "2"]
```

The broker's config lands in `/data/baseoa/server.cfg`.
The command runs it first and the password file `gspawn.cfg` second, so the agent's password wins.
The port comes from the command line.
`make images` builds the image from `images/openarena/Dockerfile`.

`games/quake3.toml` is the definition for Quake 3 Arena on ioquake3.
Its image holds the engine only, and it requires the licensed game data as files of every spawn.
[Run Quake 3](quake3.md) has the steps.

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

A definition has no CPU or memory limits.
The broker cannot change anything but the config text, the files a definition admits and the settings it declares.
The agent does not reload definitions while it runs.
Do not remove a definition while its servers run.
A typo that makes the file invalid has the same effect.
After the next agent restart, a server of a missing definition whose container runs is listed as `unmanaged` under its own ID.
The broker can only stop it.
Its record stays as it is, so a corrected definition and another restart bring the server back.
A server whose container no longer runs ends as `failed` or `crashed` with the message `the game is not installed`.
