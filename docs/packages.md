# Packages

A game is a package.
A package is a Docker image that carries its own definition as the label `org.no42.gspawn.definition`.
The definition is a TOML text that tells the agent how to run the game.
A broker names a package in the spec of a `spawn`, and the agent does the rest.
This page is for people who build packages.

## Trust

The box owner trusts every image below a trusted prefix.
`gspawn run --registry <prefix>` sets a prefix, and the flag repeats.
On an installed agent the service starts `gspawn run` without flags, so the owner names the prefixes with `gspawn up --registry <prefix>`.
Whoever can push below a prefix decides what runs on the box.
The container uses host networking and runs as the user the definition names.

The broker can run any package below a trusted prefix, and nothing else.
It cannot send an image name with a `/`, a command line or a mount.
It can set the startup settings a definition declares.
A value is one word from a fixed set of characters, so it cannot add a second command to the command line.

A definition cannot ask for root, a mount or a capability.
Its `user` must have a uid and a gid other than 0.

A prefix must start with a registry host.
Its first component holds a `.` or a `:`, or is `localhost`.
This keeps Docker from falling back to Docker Hub.
`gspawn run` exits with status 2 on any other prefix, on a prefix that ends in `/` or holds `//`, and on one with whitespace or an uppercase letter.

The image of a package is `<prefix>/<package>`.
The agent looks for the image on the box under each prefix, in the order given.
The first one found wins.
Only when no prefix has it on the box does the agent pull, again in that order, and the first pull that succeeds wins.
A pull that fails below an earlier prefix therefore hands the package to a later prefix on that box, until that image is removed from the box.
When every pull fails, the server's `message` carries the first failure.

The broker can send a login for a registry host.
The agent then pulls from that host with it.
The login's `registry` must be spelled as the host of the trusted prefix, port included.
For the prefix `registry.example.org:5000/games` that is `registry.example.org:5000`.
An image that is on the box is used without a pull and without a login.
The login is kept in memory only.
A login the registry refuses fails the pull below that prefix, like any failed pull, so the package can then come from a later prefix.
On a link started with `--insecure`, the login crosses the network in plain text, as the agent's own credential does.
After an agent restart, a pull waits until the broker has welcomed the agent.
`docker pull` and `docker load` by hand still work.

An agent started without `--registry` runs.
Every `spawn` on it ends as `failed` with `image_pull_failed` and the message `no trusted registry is set`.

## Naming a package

A package name is `repository:tag`.
Each part is 1 to 64 characters from `a-z`, `0-9`, `.`, `_` and `-`, and starts with a letter or digit.
There is no `/`, no digest and no default tag.
`gspawn-openarena:1` is a package name.
`gspawn-openarena` and `ghcr.io/no42-org/gspawn-openarena:1` are not.

Never rebuild a tag with other content.
The agent pulls only when the box lacks the image.
A rebuilt tag would run old content on one box and new content on another.
Give new content a new tag.

## The label

Put the definition into the image at build time:

```sh
docker build -t ghcr.io/no42-org/gspawn-openarena:1 \
  --label "org.no42.gspawn.definition=$(cat packages/openarena/gspawn.toml)" \
  packages/openarena
```

`make images` runs this command.
A label larger than 65536 bytes is invalid.

For a server, the agent reads the label once, when it starts the server, after the image is on the box.
It stores the full image name, the image ID and the definition text in the server's record.
The container starts from the image ID, not from the tag, so the definition and the image cannot drift apart.
The agent also reads the labels of the images on the box at each connect to a broker, to list the packages in its `hello`.

## Keys

Every key in this table is required, except `artifacts`.
The agent refuses a definition with an unknown key.
The keys `name`, `version`, `image`, `content_dir`, `required_files` and `allowed_files` are unknown.
The image's name and tag give the name and the version.
The image is the one that carries the label.

A server whose package has no label, or an invalid one, ends as `failed` with `no_definition`.
The message is a fixed reason that gives the line and column of a TOML error.
It never repeats what the label says.

| Key | Type | Rule |
| --- | --- | --- |
| **`console`** | string | `openarena` or `quake3`. Picks the RCON dialect of the agent's console. |
| **`ports`** | table | `{ first = 27960, last = 27999 }`. UDP ports, `first` from 1, `first` at most `last`. Each server gets the port its `spawn` names, or else the lowest one that no live server holds or names and the box has free. |
| **`user`** | string | `uid:gid`, both numbers, and neither is 0. The container runs as this user when the agent runs as root. Otherwise it runs as the agent's own user. |
| **`data_dir`** | string | Absolute path in the container. The server's own directory on the box is mounted here read-write. |
| **`config_path`** | string | Relative path below `data_dir` that names a file, with no `..`. The agent writes the broker's `config` text there before the start, and deletes the file when the server ends. It leaves the file when a directory on the way is a link. It also leaves it for a server listed as `unmanaged` whose definition the agent cannot read, until the server is dropped. |
| **`artifacts`** | array of strings | Optional. Globs for the files the server leaves behind, relative to the server directory. At most 16. See "Artifacts". |
| **`agent_config_mount`** | string | Absolute path in the container. The agent mounts the per-server password file here, read-only. The file holds the line from `password_line`. The path must exist in the image, because the root file system is read-only. |
| **`ready_command`** | string | A console command, not empty. The agent sends it once a second after the container starts. The server is `ready` when it answers without an error. |
| **`quit_command`** | string | A console command, not empty. A stop of a `ready` server sends it and waits 10 seconds before it kills the container. A server that is still `starting` is killed at once. |
| **`password_line`** | string | One line for the per-server password file, with exactly one `{password}`. |
| **`command`** | array of strings | The container's command. At least one entry. `{port}` is the server's port, and `{name}` is the value of the setting `name`. Any other `{` or `}` is refused. |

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
A definition that breaks it is invalid.
The rule is fixed and not a pattern in the definition, so a definition cannot get it wrong.
ioquake3 joins its arguments with spaces and starts a new command at every `+`.
A value without a space and without a `+` stays one word of one command.
A value that names a directory, such as `fs_game`, cannot be `.` or `..`.
A value never reads as an option of the engine, because it does not start with a dash.

A `spawn` with a setting the definition does not declare, or with a value the setting does not take, ends as `failed` with `setting_not_allowed`.
The message names the setting.

## Artifacts

The key `artifacts` lists globs for the files a server leaves behind, such as logs and demos.
A definition without it has no artifacts.
Each glob is relative to the server directory and uses `/`.
A glob is split at `/`.
The component `**` matches zero or more components, but at the end of a glob it matches one or more.
So `demos/**` matches `demos/a/b` and not `demos`.
In any other component `*` matches any run of characters and `?` matches exactly one.
Both match a leading dot.
Every other character stands for itself.
There are no classes and no escapes.

The agent refuses a definition with a glob that is empty, starts with `/`, has a `..` component or an empty component, holds `**` beside other characters, holds a control character or is longer than 255 bytes.
It also refuses a list of more than 16 globs.

The agent follows no link below the server directory, so a link is never an artifact.
An artifact is named by its path below the server directory, with `/`, for example `baseoa/games.log`.
The agent adds the server's log, which is what the container wrote to its output, under the name `server.log`.
A file of the game with that name at the top of the server directory is left out.
The config file is deleted when the server ends, so it is never an artifact.

## What the agent decides

The definition does not set any of this.

The agent makes a 24 character alphanumeric console password for each server.
It writes the password into the per-server password file from `password_line`, mode 0400.
The agent's own config file, which holds the broker credential, is never mounted into a container.
The password is never in a process argument, an environment variable, a label or a message to the broker.

Each container runs with host networking, a read-only root file system, all capabilities dropped and `no-new-privileges`.
It carries the labels `org.no42.gspawn.agent` and `org.no42.gspawn.server`, and the name `gspawn-<name>`.
It has two mounts: the server's directory at `data_dir` and the password file at `agent_config_mount`.
The agent picks the password, and the port when the `spawn` names none.

## Example

`packages/openarena/gspawn.toml` is the definition of the sample package.

```toml
console = "openarena"
ports = { first = 27960, last = 27999 }
user = "10001:10001"
data_dir = "/data"
config_path = "baseoa/server.cfg"
artifacts = ["baseoa/games.log"]
agent_config_mount = "/usr/lib/openarena-server/baseoa/gspawn.cfg"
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
`packages/openarena/Dockerfile` builds the image, and `make images` adds the label and tags it `ghcr.io/no42-org/gspawn-openarena:1`.

## Quake 3

`packages/quake3` runs Quake III Arena on ioquake3.
The files of the game are commercial, so there is no image to pull.
You build it on the box, from the directory `baseq3` of your own copy.
The agent uses an image that is on the box and pulls nothing.
Do not push this image to a registry that other people can read.

The directory needs `pak0.pk3` from the game and `pak1.pk3` to `pak8.pk3` from the point release 1.32.
The build takes every `.pk3` file in it, so custom maps come along.
It takes nothing else, so a `server.cfg` stays out.

On a box without a checkout, with the directory in `/srv/baseq3`:

```sh
repo=https://github.com/no42-org/gspawn
curl -fsSL -o gspawn.toml https://raw.githubusercontent.com/no42-org/gspawn/v0.4.0/packages/quake3/gspawn.toml
docker build -t ghcr.io/no42-org/gspawn-quake3:1 \
  --build-context baseq3=/srv/baseq3 \
  --label "org.no42.gspawn.definition=$(cat gspawn.toml)" \
  "$repo.git#v0.4.0:packages/quake3"
```

In a checkout, `make image-quake3 BASEQ3=/srv/baseq3` does the same.
The name must be below a prefix the box trusts.
A mod needs an image of its own.
Build it `FROM` this one, with the mod's directory below `/usr/lib/ioquake3/`, and name the directory in the setting `fs_game`.
Give an image with other maps a new tag, such as `gspawn-quake3:2`.
A running server keeps the image it started with.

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
The broker cannot change anything but the config text and the settings a definition declares.
A `spawn` carries no files, so put what the server needs into the image.

A running server keeps the definition text it started with.
After an agent restart the agent handles it by that text and does not read the image again.
A moved tag, a removed image or a Docker that does not answer changes nothing for a running server.
A server whose saved definition no longer parses, for example after an agent upgrade that changed the contract, is listed as `unmanaged` while its container runs.
The broker can only stop it.
