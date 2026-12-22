# gspawn wire protocol

This is the contract between a gspawn agent and its broker.
It describes protocol version 0.3.
The agent dials out to the broker, so the broker needs no route to the agent's host.
The broker sends the requests `list`, `spawn`, `stop`, `command` and `status`.
The agent answers each with a reply and reports what happens to its servers as `server_state` events.
[Changes in 0.3](#changes-in-03) lists what differs from 0.2, and [Changes in 0.2](#changes-in-02) what differs from 0.1.

The messages are defined by [protocol.schema.json](protocol.schema.json).
The schema is generated from the Rust types in `crates/gspawn-protocol` with `make schema`.
Its root member `x-protocol-version` names the protocol version it describes.
The broker in `crates/gspawn-devbroker` is a working reference for the broker side.

## Validating messages

The schema root validates nothing.
Validate what an agent sends against `#/$defs/AgentMessage`.
Validate what a broker sends against `#/$defs/BrokerMessage`.
The enrollment bodies are `#/$defs/EnrollRequest`, `#/$defs/EnrollResponse` and `#/$defs/EnrollRefusal`.

Every message is one JSON object in one WebSocket text frame.
The `type` member names the message.
The agent ignores binary frames.

Two number rules matter in languages with 64-bit floats, such as JavaScript.
Request IDs are unsigned 64-bit integers, and the broker picks them.
A broker written in such a language should pick IDs below 2^53.
`memory_bytes` is also an unsigned 64-bit integer and can exceed 2^53.
Parse it as a big integer, not as a double.

## Enrollment

An agent enrolls once, with a one-time token the operator gives it.
A broker accepts each token for one enrollment only.
The dev broker in this repository is the exception: it accepts its single token until it stops.
It sends `POST <broker>/enroll` with an `EnrollRequest` body.
Request and answer bodies are JSON, sent with `Content-Type: application/json`.

```json
{"token": "t0ken"}
```

On success the broker answers `200` with an `EnrollResponse` body.
`agent_id` is the agent's name from now on.
It is not empty and holds no whitespace or control character.
`credential` is a secret the agent presents on every connection.
It is not empty and is visible ASCII only, because it travels in an HTTP header.
The agent refuses an answer that breaks these rules, and one larger than 64 KiB.
The agent stores both in its config file with mode 0600.

```json
{"agent_id": "agent-1", "credential": "Zq8rX2vLk9TnWb4YcHs7JmPd3FgA6eRu"}
```

On failure the broker answers a non-200 status with an `EnrollRefusal` body.
The agent shows the `error` text to the operator.
It escapes control characters and shows at most 200 characters.
The agent never follows a redirect from this endpoint, because the request body holds the token.

```json
{"error": "invalid token"}
```

## Connecting

The agent opens a WebSocket at `<broker>/agent`.
An `https` broker URL gives `wss`.
An `http` URL gives `ws` and is for development only.
A path in the broker URL is kept, so `https://lan.example/gspawn` gives `wss://lan.example/gspawn/agent`.

The upgrade request carries `Authorization: Bearer <credential>`.

The agent allows 10 seconds to connect and 10 seconds for the broker's welcome.

## Handshake

The first frame on a connection is the agent's `hello`.
It states the agent's protocol version, ID, host facts, games and servers.

```json
{
  "type": "hello",
  "protocol": "0.3",
  "agent_id": "agent-1",
  "agent_version": "0.1.0",
  "arch": "x86_64",
  "cores": 8,
  "memory_bytes": 17179869184,
  "max_servers": 4,
  "games": [{"name": "valheim", "version": "1.2"}],
  "servers": [
    {
      "server_id": "s-4k2m9x7q1b3z",
      "label": "Final",
      "game": "openarena",
      "state": "ready",
      "address": "192.0.2.10",
      "port": 27960
    }
  ]
}
```

The broker accepts the hello with a `welcome`.
It names the protocol version the broker speaks.

```json
{"type": "welcome", "protocol": "0.3"}
```

A 0.1 broker sends `{"type": "welcome"}` without `protocol`.
The agent accepts both.

The agent sends nothing else until it has the welcome.
The broker sends no requests before it has sent the welcome.

`servers` lists every server the agent knows, in the shape described in [Servers](#servers).

### Version

The version string is `MAJOR.MINOR`.
Each part is decimal digits only and between 0 and 65535.
`"1"`, `"1.x"`, `"+1.2"` and `"1.2.3"` are invalid.
Schema validation checks the digits but not the range, so check the range in code.

Two sides can talk when their majors are equal.
The minor is ignored.
[Compatibility](#compatibility) says what a minor may change.

### Close codes

The broker ends a connection it does not accept with a WebSocket close frame.
The code and the reason string are both fixed.

| Code | Reason | When |
| --- | --- | --- |
| 4000 | `protocol_mismatch` | The first frame is not a valid hello, or its major differs from the broker's. |
| 4001 | `unauthorized` | The credential is unknown, or `agent_id` in the hello is not the ID the credential belongs to. |

A broker may also reject an unknown credential before the upgrade, with HTTP 401.
The agent treats a 401 and a 4001 close the same way: it retries.
The dev broker completes the upgrade and then closes with 4001.

A broker that restarts and forgets its credentials answers 4001.
The agent does not stop on a close code.
It keeps reconnecting with the same credential until the operator enrolls it again.

Enrolling again gives the agent a new `agent_id`.
Containers started before keep the old ID in their `org.no42.gspawn.agent` label.
The agent lists only containers with its current ID.
It still finds the container of each live server by the container ID in the server's record, and carries on with it.
A running container with the old ID and no live record is not listed, not even as `unmanaged`.
The exited container of an ended server with the old ID is removed like any other, because the agent asks for it by the container ID in the record.
Stop the servers before you enroll again if you want none of these left behind.

A second connection from the same agent replaces the first.
The broker ends the old one.
It may drop the old connection without a close frame, as the dev broker does.

## Servers

The agent describes each game server with the same object everywhere: in `hello.servers`, in the `list` reply and in the `server_state` event.

```json
{
  "server_id": "s-4k2m9x7q1b3z",
  "label": "Final",
  "game": "openarena",
  "state": "crashed",
  "address": "192.0.2.10",
  "port": 27960,
  "exit_code": 139,
  "log_tail": ["Sys_Error: boom"]
}
```

`server_id`, `label`, `game` and `state` are always present.
`server_id` is the agent's name for the server and is unique on one agent.
`label` is the free text the broker gave at spawn.
The agent stores and returns it and never interprets it.
`game` is the name of the game definition, as listed in `hello.games[].name`.
An `unmanaged` server without a record has no label and no game, so both are empty strings.

The other members are the state's detail.
A member that does not apply is left out, never sent as `null`.

| Member | Meaning |
| --- | --- |
| `address` | Where players connect. |
| `port` | The server's UDP game port. |
| `reason` | Why the server ended. |
| `message` | What went wrong, for people to read. |
| `exit_code` | The container's exit code. |
| `log_tail` | At most the last 50 lines of the server's log, oldest first. |
| `container_id` | The Docker container's ID. |

### States

```text
fetching -> starting -> ready -> stopping -> stopped
   |           |          |
   |           |          +-> crashed
   |           +-> failed
   +-> failed
   +-> stopped          (a stop in fetching)
```

`stop` works in every state before `stopped`.
A stop in `fetching` ends the server as `stopped` at once, with no `stopping` state.
A stop in `starting` or `ready` goes through `stopping`, and a `ready` server can also end as `crashed`.
`stopped`, `crashed` and `failed` are final.

| State | Meaning | Members besides the four above |
| --- | --- | --- |
| `fetching` | The agent pulls the image, then downloads the files the spawn named. | `address`, `port` |
| `starting` | The container runs, but the server does not answer yet. | `address`, `port` |
| `ready` | The server answered a console command. Players can join. | `address`, `port` |
| `stopping` | The agent is stopping the server. | `address`, `port` |
| `stopped` | The server stopped on request. | `address`, `port`, `reason` |
| `crashed` | The container exited without a stop request. | `address`, `port`, and `exit_code` and `log_tail` when Docker gave an exit code |
| `failed` | The server never reached `ready`. | `address`, `port`, `reason`, `message`, and `exit_code` and `log_tail` when a container ran and Docker gave an exit code |
| `unmanaged` | A running container that the agent cannot manage. See [Unmanaged servers](#unmanaged-servers). | `container_id` |

`stopped` has no `exit_code` and no `log_tail`, even when the agent had to kill the container.
`crashed` has no `reason`.
It carries a `message` in two cases.
One is that the agent failed while it ran the server.
The agent kills the server's container before it reports that end.
The other is that the game definition is gone after an agent restart and the container no longer runs, with the message `the game is not installed`.
`exit_code` is missing when the container was already gone, so Docker had no code to give.
After an agent restart, a `ready` server whose container is gone is `crashed` with none of these members.

The port stays reserved for the server from `spawn` until it ends, so it is known in `fetching` already.
The agent waits 60 seconds after the container has started for the server to answer a console command.
The image pull does not count.
After that it kills the container and the server fails with `start_timeout`.

`reason` is one of:

| Reason | State | Meaning |
| --- | --- | --- |
| `requested` | `stopped` | The broker sent `stop`. |
| `image_pull_failed` | `failed` | The image was not on the box and could not be pulled. |
| `start_failed` | `failed` | The container could not be started. |
| `start_timeout` | `failed` | The server did not answer within 60 seconds. |
| `exited_before_ready` | `failed` | The container exited before the server was ready. |
| `fetch_failed` | `failed` | A file the spawn named could not be downloaded. The message names its `path`. |
| `checksum_mismatch` | `failed` | A file the spawn named was downloaded and has another SHA-256. The message names its `path`. |
| `agent_restarted` | `failed` | The agent restarted while the server was `fetching`, or `starting` with no container yet, and cannot resume it. |

An ended server stays in the list for the retention time.
The retention time is 4 hours by default, and `--keep-ended-hours` on `gspawn run` sets it.
Then the agent drops the server: it removes the record and the server directory, and the server leaves the list.
The agent sends no event for that.
A broker that is away for longer than the retention time does not learn how the server ended.

The retention time counts while the agent runs.
It starts when the server ends, and it starts over for every ended server when the agent restarts.
The agent asks Docker once a minute to remove the exited container of an ended server.
While Docker does not remove it, because it still runs or Docker is down, the retention time keeps starting over.
The server directory therefore stays while a container may use it.

To clear the state directory by hand, stop every live server first, then stop the agent, remove the directory and start the agent again.
A record holds the request key of its server, and the console password until the server ends.
The agent deletes the password when the server ends.
A server whose record is gone while its container runs shows up as `unmanaged`, and the agent can only stop it.

### Unmanaged servers

An `unmanaged` server is a running container that the agent cannot manage.
It happens when the agent's record of the container is gone or unreadable, and when a container outlives its ended server.
It also happens when a server's game definition is missing after an agent restart, for example after a typo in the file.
It may hold a running match, so the agent leaves it running.

- It counts toward `max_servers`.
- It takes `stop` and nothing else.
- `command` and `status` answer `not_ready`.
- When it is stopped, the agent sends one `server_state` event with `stopped` and reason `requested`.
- Then the agent drops the server from its list.
- When its container exits by itself, the agent sends one `server_state` event with `crashed`.
- That event carries `exit_code` when Docker gives one, and no `log_tail`.
- Then the agent drops the server and leaves the container in place.

A server whose game definition is missing keeps its own `server_id`, `label` and `game`.
The agent leaves its record as it is.
Put the definition back and restart the agent, and the server is managed again.
When such a server is stopped or its container exits, the agent does not drop it.
It ends as the server it was spawned as: the event and the list carry its `address` and `port` again, and no `container_id`.
The agent saves that end in the record, and the server stays in the list like any other ended server.

Any other unmanaged server has no label and no game.
Its `server_id` is the one on the container's label when that is a valid ID that no other server uses.
Otherwise it is `s-` and the first 12 lowercase letters and digits of the container ID.
A container whose derived ID is already another server's is not listed.
A running container whose label names a server that has already ended is not that server's.
It shows up as `unmanaged` under the derived ID, so the broker can see and stop it.
The agent removes only the exited container of an ended server, and keeps that server until the container is removed.

## Requests and replies

The broker sends a request.
The agent answers it with a `reply` that carries the same `id`.
A successful reply has a `result` member whose `kind` echoes the request.
A failed reply has an `error` member instead, with a `code` and a `message`.

```json
{
  "type": "reply",
  "id": 7,
  "error": {"code": "unknown_request", "message": "no such request: frobnicate"}
}
```

### list

`list` asks for every server the agent knows, whatever its state.

```json
{"type": "list", "id": 7}
```

```json
{"type": "reply", "id": 7, "result": {"kind": "list", "servers": []}}
```

### spawn

`spawn` starts a server.

```json
{
  "type": "spawn",
  "id": 1,
  "request_key": "match-7",
  "label": "Final",
  "game": "openarena",
  "config": "set sv_hostname \"Final\"\nmap oa_dm1\n"
}
```

`game` names a game definition installed on the agent.
`config` is the text of the server's config file.
Host name, game type, map rotation and join password belong there.
The agent's port and console password override anything `config` sets, at start.
The agent never logs `config`.

The agent does not filter `config`.
A config must not set `net_port` or `rconpassword` after the start, and must not run `net_restart`.
OpenArena latches `net_port`, so a `net_restart` moves the server to the port in the config.
The agent's console still talks to the old port and loses the server.
The agent's password file runs after the config.
A config that sets `rconpassword`, starts a map and then waits delays the agent's password.
The start probe may then fail with `start_timeout`.
Leave `rconpassword` out of the config.
[Game definitions](game-definitions.md) has the details.

`files` is optional.
It names the files the server needs beyond its image, such as licensed game data, maps or a mod.

```json
"files": [
  {
    "path": "baseq3/pak0.pk3",
    "url": "https://files.example/pak0.pk3?signature=...",
    "sha256": "7ce8b3910620cd50a09e4f1100f426e8c6180f68895d589f80e6bd95af54bcae"
  }
]
```

`path` is relative to the content directory of the game definition.
`url` is where the agent downloads the file, over HTTP or HTTPS.
It carries its own authorisation, as a presigned or secret URL.
The agent treats every `url` as a secret: it never logs it, never stores it and never sends it back.
`sha256` is the SHA-256 of the file.
A `spawn` without `files` works as it did in 0.2.

The agent downloads each file once and keeps it in a cache by its checksum.
A later `spawn` that names the same checksum uses the cached file and never opens its URL.
Two servers that need the same file share one download.
Each file is mounted read-only into the container.
A download fails when the answer is not status 200, when no data arrives for 60 seconds, or when the file is larger than 4 GiB.
The server then ends as `failed` with `fetch_failed`.
A file with another SHA-256 ends it with `checksum_mismatch`.
The message is `cannot fetch <path>: <why>`.
The agent follows redirects.
It checks an HTTPS server against the system root certificates only.
The CA from `--ca-cert` is for the broker and does not apply to downloads.

The game definition decides which paths a `spawn` may name.
A path it does not admit, or a path named twice, is refused with `file_not_allowed`.
A required file that is left out is refused with `missing_file`.
[Game definitions](game-definitions.md) has the rules.

`settings` is optional.
It sets startup settings of the game, which a config file cannot set because the engine reads them from its command line.

```json
"settings": {"dedicated": "2", "fs_game": "cpma"}
```

Each member is the name of a setting and its value as text.
The game definition declares which settings exist and which values each takes.
A setting that the `spawn` leaves out takes the default from the definition.
A setting the game does not declare, or a value it does not admit, is refused with `setting_not_allowed`.
The message names the setting.
The agent does not store settings and does not return them in `list` or `status`.

The reply comes at once, with the new server's ID.
The server starts in `fetching`.
Its progress arrives as `server_state` events.

```json
{"type": "reply", "id": 1, "result": {"kind": "spawn", "server_id": "s-4k2m9x7q1b3z"}}
```

The agent checks a spawn in this order and refuses it with the first code that applies: `request_key_conflict`, `unknown_game`, `file_not_allowed`, `missing_file`, `server_limit`, `no_free_port`, `setting_not_allowed`.
If the agent cannot save the new server's record, it answers `internal` and creates nothing.
The broker may retry with the same key.

#### Request keys

`request_key` makes a retry after a lost reply safe.
The broker chooses it.

- A second `spawn` with the same key and the same `label`, `game`, `config`, files and settings creates nothing. Its reply names the server the key is bound to, whatever that server's state.
- Two lists of files are the same when they name the same `path` and `sha256` in the same order. The `url` does not count, so a retry may carry fresh URLs.
- Two sets of settings are the same when they hold the same names with the same values. A setting sent with its default value differs from a setting left out.
- The same key with a different `label`, `game`, `config`, list of files or set of settings is refused with `request_key_conflict`.
- The key stays bound after an agent restart, because the agent saves it with the server.
- A key whose server ended in `failed` is free again, so the broker can retry with a corrected request. The retry creates a new server.
- A key is free once the agent has dropped its server after the retention time. A `spawn` with it then creates a new server.
- Two `spawn` requests with one key that arrive at the same moment create one server. Both replies name it.

### stop

`stop` stops a server.

```json
{"type": "stop", "id": 2, "server_id": "s-4k2m9x7q1b3z"}
```

The agent asks the game server to quit, waits up to 10 seconds, then kills the container.
In `fetching` it drops the image pull and the downloads and ends the server.
A download that another server waits for goes on.
In `starting` it kills the container.
The reply comes when the server has ended.

The reply is bounded.
The agent waits 30 seconds for the server to end, counted from the moment it receives the `stop`.
For a `ready` server, the 10 seconds of quit time come first, so the wait is 40 seconds.
If the server has not ended by then, for example because Docker is down, the agent answers `timeout` with the message `the server has not ended yet, the stop continues`.
The stop does go on.
The agent sends the kill again every 5 seconds, and the end arrives as a `server_state` event.
A broker that waits for a `stop` reply must wait longer than these 40 seconds.

```json
{"type": "reply", "id": 2, "result": {"kind": "stop"}}
```

`stop` on a server that has already ended succeeds and changes nothing.
A retry after a lost reply is therefore safe.
There are two exceptions, and both answer `unknown_server`.
An `unmanaged` server is dropped once it has stopped, unless its game definition is missing.
Any other ended server is dropped after the retention time.
Read `unknown_server` as success for a server that the broker has asked to stop.

A `stop` that arrives when the container has just exited by itself can answer success while the event says `crashed`.
The reply says the server has ended.
The event says how.
Take the final state from the event or from `list`.

`stop` on an `unmanaged` server kills its container.
See [Unmanaged servers](#unmanaged-servers).

### command

`command` runs one console command on a `ready` server and returns what the console printed.

```json
{"type": "command", "id": 3, "server_id": "s-4k2m9x7q1b3z", "command": "map oa_dm2"}
```

```json
{"type": "reply", "id": 3, "result": {"kind": "command", "output": "map oa_dm2\n"}}
```

The agent passes the command to the game server unchanged.
A reply can take seconds.
Commands to one server queue, because the game server accepts about one console packet per second.
The error `timeout` means the game server did not answer in time.
The command may still have run, and the agent never sends it twice.
The error `bad_request` also covers a command that the console cannot send.
Any other console failure is `internal`.

The agent does not quote player names.
A name with a space or a quote changes how the game server reads the command.
Quote a player name before you put it in a command.
A name with a double quote or a control character cannot be quoted.
Address players by client number instead, for example `clientkick 3` rather than `kick Anarki`.
ioquake3 servers also replace `%` and non-ASCII characters in a command with `.`, and read `//` outside quotes as the start of a comment.

The broker can read and change the console password with a command, because the agent does not filter commands.
A broker that changes it locks itself out of that server.
Every later `command` then fails with `console_locked`.

### status

`status` reads what a `ready` server reports about itself.

```json
{"type": "status", "id": 4, "server_id": "s-4k2m9x7q1b3z"}
```

```json
{
  "type": "reply",
  "id": 4,
  "result": {
    "kind": "status",
    "name": "Final",
    "map": "oa_dm1",
    "max_players": 8,
    "players": [{"name": "Anarki", "score": 3, "ping": 40}]
  }
}
```

`players` is always present and empty when nobody plays.
`name`, `map` and `max_players`, and each player's `score` and `ping`, are left out when the server does not report them.
`ping` is in milliseconds.

### Limits

The agent refuses a request with `bad_request` when a member breaks its limit.

| Member | Limit |
| --- | --- |
| `request_key` | 1 to 128 bytes of visible ASCII, so no space. |
| `label` | At most 200 characters, no control character. May be empty. |
| `game` | 1 to 64 characters from `a-z`, `0-9`, `-` and `_`. |
| `config` | At most 65536 bytes, no NUL. May be empty. |
| `files` | At most 64 entries. May be left out. |
| `path` of a file | 1 to 255 bytes, no control character. |
| `url` of a file | Starts with `http://` or `https://`. At most 2048 bytes of visible ASCII. |
| `sha256` of a file | 64 lowercase hexadecimal digits. |
| `settings` | At most 32 members. May be left out. |
| name of a setting | 1 to 64 characters from `a-z`, `0-9` and `_`. |
| value of a setting | 1 to 64 bytes of visible ASCII. The game definition narrows this further. |
| `server_id` | 1 to 64 bytes of visible ASCII. |
| `command` | 1 to 1024 bytes, no control character. |

### Error codes

| Code | Meaning |
| --- | --- |
| `unknown_request` | The `type` is not a request this agent knows. The message names it. |
| `bad_request` | A member is missing, has the wrong type or breaks its limit. The message names the request and the rule, never the value. |
| `internal` | The agent failed while handling a request that it understood. For example it could not save a new server's record, or the console failed in a way no other code names. |
| `busy` | The agent handles 64 requests at once on this connection. Try again later. |
| `unknown_game` | `spawn` names a game that is not installed on the agent. |
| `server_limit` | The servers that have not ended, `unmanaged` ones included, number `max_servers` already. |
| `no_free_port` | Every port in the game's range is taken. |
| `request_key_conflict` | The `request_key` is bound to a server spawned with other parameters. |
| `missing_file` | The game requires a file that the `spawn` does not name. The message names its `path`. |
| `file_not_allowed` | The game does not admit a file's `path`, or the `spawn` names a `path` twice. The message names it. |
| `setting_not_allowed` | The game has no setting of that name, or does not admit the value. The message names the setting. |
| `unknown_server` | The agent has no server with this `server_id`. |
| `not_ready` | The server is not `ready`. The message names its state. |
| `timeout` | A `command` or `status` got no answer from the game server in time, and the command may still have run. Or a `stop` found that the server has not ended yet, and the stop continues. |
| `console_locked` | The game server refused the agent's console password. |

A newer agent may send a code this list lacks.
Treat it as a failure that this document does not describe.

### Frames the agent cannot serve

The agent answers a frame with an `id` that it cannot serve.
An `id` is an unsigned integer that fits in 64 bits.
A `type` it does not know gets `unknown_request`.
A known `type` with a bad member gets `bad_request`.
A frame without a usable `id` is dropped, and so is text that is not a JSON object.

### Request IDs

The broker picks the request IDs.
An ID is an unsigned 64-bit integer.
IDs are scoped to one connection.
After a reconnect, the same number can mean a different request.

The agent handles requests concurrently, so replies can arrive in any order.
Match each reply to its request by `id`.

The agent handles at most 64 requests at once on each connection.
A request holds its slot from its arrival until its reply is ready to send, and a slow `stop` holds one for as long as it takes.
The agent refuses the 65th with `busy` at once.

### When the link drops

The agent runs a request to completion even if the connection drops while it works.
It discards the reply when the connection the request arrived on is gone.
It does not resend the reply on the new connection.

So a missing reply does not mean the request failed.
After a reconnect, the broker must reconcile from the new `hello`, which lists the agent's servers as they are now.
Treat a request with no reply as unknown, never as failed.

## Events

The agent sends an event when something happens that the broker did not ask about.
An event has no `id` and gets no answer.

`server_state` reports that a server changed state.
`server` is the whole server object after the change.

```json
{
  "type": "server_state",
  "server": {
    "server_id": "s-4k2m9x7q1b3z",
    "label": "Final",
    "game": "openarena",
    "state": "ready",
    "address": "192.0.2.10",
    "port": 27960
  }
}
```

Events are not sent again after a reconnect.
Changes that happen while the link is down produce no event for that connection.
The `hello` on the new connection carries every server's current state and detail, so the broker loses nothing.
The `hello` is the truth.
Compare it with what the broker knows and settle the difference.

The agent reconnects when it cannot keep up with its own events.
This happens when the broker reads too slowly.
The `hello` on the new connection carries what the dropped events would have said.

## Agent restarts

The agent keeps a record of each server on disk.
When it restarts, it leaves the containers running, matches them to the records by the container label, and carries on.
When no container with the agent's label carries a live record's server ID, the agent uses the container ID in the record.
It sends no event for what it finds, so the broker learns it from the `hello` of its first connection.
An ended server is listed again, and its retention time starts over.

| Record before the restart | Docker has | The server is |
| --- | --- | --- |
| `fetching`, no stop requested | anything | `failed` with `agent_restarted`. The agent saves no URL, so it cannot resume the downloads. |
| `starting`, no stop requested | no container, and the record names none | `failed` with `agent_restarted`. |
| `starting`, no stop requested | no container, but the record names one | still `starting` until Docker answers a wait on that ID. Then `failed` with `exited_before_ready` when it is gone. |
| `starting` | a container | still `starting`. The agent probes the console again with a fresh 60 seconds. |
| `ready` | a container | `ready` again, or `crashed` with `exit_code` and `log_tail` when the container exited meanwhile. |
| `ready` | no container, and the record names none | `crashed` with no `exit_code` and no `log_tail`. |
| `ready` | no container, but the record names one | still `ready` until Docker answers a wait on that ID. Then `crashed` with no `exit_code` and no `log_tail` when it is gone. |
| `stopping`, or a stop was requested | a container | The stop finishes. The server ends as `stopped`. |
| `stopping`, or a stop was requested | no container | `stopped` with reason `requested`. This covers `fetching` and a `starting` server with no container. |
| ended | an exited container | The same state. The agent removes the container. |
| ended | a running container | The same state. The container is listed as `unmanaged`, and the ended server is kept until the container is removed. |
| none | a running container | `unmanaged`. |

A live server whose game definition is missing is not managed.
Docker may list its container as running, or not list the container its record names at all.
Then the server is listed as `unmanaged` under its own `server_id`, and its record stays as it is.
See [Unmanaged servers](#unmanaged-servers).
Otherwise the table applies, with one change.
Where the table says the server carries on, it ends instead with the message `the game is not installed`.
It ends as `failed` with `start_failed` when it was `starting`, and as `crashed` when it was `ready` or `stopping`.

## Docker outages

The agent keeps the servers it knows when Docker stops answering.
A failed wait on a container is not an exit.
The agent asks again every 5 seconds.
A container that Docker reports as gone ends the server as `crashed` or `failed` without an exit code.

Seen from the broker:

- A `ready` server stays `ready`.
- `command` and `status` keep working while the game container survives the outage.
- `spawn` ends as `failed` with `image_pull_failed` or `start_failed` when Docker is down at that moment.
- `stop` answers `timeout` after the wait described under [stop](#stop).
- The agent sends the kill again until Docker takes it.
- Then the `stopped` event arrives.

When the agent starts while Docker is down, it cannot list containers.
A `starting` or `ready` server then stays as it was.
The agent asks Docker again every 5 seconds before it decides.
A server whose stop had begun finishes that stop on the container it knows.
It is not reported `stopped` before the container is gone.
Ended servers stay as they are.
No container without a live record is listed as `unmanaged` until the next agent restart.
The exited container of an ended server is removed once Docker answers again.
A live server whose game definition is missing is listed as `unmanaged` when its record names a container.

## Broker duties

The agent trusts its broker with everything a game definition allows.
That includes the URLs in `files`: the agent sends a GET to each one, so a broker can make an agent reach any HTTP or HTTPS address the box can reach.
The agent keeps a download only when its SHA-256 matches, and reports nothing from the response but a status code.
A broker must in turn protect the agents.

- Issue enrollment tokens that work once, and let them expire.
- Store the credentials you issue hashed, never in plain text.
- Put a timeout on the first frame, and close a connection that sends no valid `hello` soon after the upgrade.
- Wait for a `stop` reply as long as [stop](#stop) says.
- Treat `log_tail`, `output` and `message` as untrusted text.
- Escape them before you show them or log them, and cap their length.
- Apply the same care to what `status` returns, such as player names.

A game server writes `log_tail` and `output`.
An error from Docker can end up in `message`.
A leaked credential database gives no way to impersonate an agent only when the credentials are hashed.

The dev broker in this repository does none of the first three.
It keeps credentials in memory, accepts one token until it stops, and has no hello timeout.
Its request timeout is 30 seconds, which is shorter than a `stop` can take, so it can give up first.

## Keeping the link alive

The agent sends a WebSocket ping every 20 seconds.
Any frame from the broker counts as proof that the broker is alive, a pong included.
After 60 seconds without a frame the agent drops the connection and reconnects.
It does the same when sending one frame takes longer than 60 seconds, because the broker stopped reading.
A broker that has nothing to say must still answer pings, as WebSocket libraries do by default.

## Reconnecting

When a connection ends, for any reason, the agent waits and connects again.
It sends a fresh hello each time.

The wait starts at 1 second and doubles after each failed attempt, up to 60 seconds.
The agent then scales the wait by a random factor between 0.5 and 1, so a fleet does not reconnect in step.
A connection that stayed up for at least 30 seconds after the welcome resets the wait to 1 second.
A shorter one does not, so a broker that drops agents right after the welcome is not flooded with reconnects.

## Compatibility

Within one major version, a new minor may add message types, members and enum values.
It removes and changes nothing.
So a receiver must accept what a newer minor sends:

- It ignores members it does not know.
- It ignores a message with an unknown `type` and no `id`.
- It treats an enum value it does not know as unknown, not as an error.

A message with an unknown `type` and an `id` is a request, and the agent answers it with `unknown_request`.

While the major is 0, a new minor may also break compatibility.
The version check does not catch such a break, because it compares majors only.

## Changes in 0.3

- `spawn` gains the optional member `files`. A 0.2 `spawn` stays valid.
- New end reasons: `fetch_failed` and `checksum_mismatch`.
- New error codes: `missing_file` and `file_not_allowed`.
- `spawn` gains the optional member `settings`, and the error code `setting_not_allowed`.

## Changes in 0.2

- The server object names its ID `server_id`. In 0.1 it was `id`. This change breaks 0.1 brokers that read server IDs.
- The server object gains the optional members `address`, `port`, `reason`, `message`, `exit_code`, `log_tail` and `container_id`.
- New requests: `spawn`, `stop`, `command` and `status`.
- New event: `server_state`.
- New state `unmanaged`, and the end reason `agent_restarted`.
- New error codes: `bad_request`, `busy`, `unknown_game`, `server_limit`, `no_free_port`, `request_key_conflict`, `unknown_server`, `not_ready`, `timeout` and `console_locked`.
- `welcome` may carry `protocol`.
- The schema root carries `x-protocol-version`.
