# gspawn wire protocol

This is the contract between a gspawn agent and its broker.
It describes protocol version 0.2.
The agent dials out to the broker, so the broker needs no route to the agent's host.
The broker sends the requests `list`, `spawn`, `stop`, `command` and `status`.
The agent answers each with a reply and reports what happens to its servers as `server_state` events.
[Changes in 0.2](#changes-in-02) lists what differs from 0.1.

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
  "protocol": "0.2",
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
{"type": "welcome", "protocol": "0.2"}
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
    |           |         |
    v           v         v
  failed      failed   crashed
```

`stop` works in every state before `stopped`, so `fetching` and `starting` can also lead to `stopping`.
`stopped`, `crashed` and `failed` are final.

| State | Meaning | Members besides the four above |
| --- | --- | --- |
| `fetching` | The agent pulls the image. | `address`, `port` |
| `starting` | The container runs, but the server does not answer yet. | `address`, `port` |
| `ready` | The server answered a console command. Players can join. | `address`, `port` |
| `stopping` | The agent is stopping the server. | `address`, `port` |
| `stopped` | The server stopped on request. | `address`, `port`, `reason` |
| `crashed` | The container exited without a stop request. | `address`, `port`, `exit_code`, `log_tail` |
| `failed` | The server never reached `ready`. | `address`, `port`, `reason`, `message`, and `exit_code` and `log_tail` when a container ran and exited |
| `unmanaged` | A container with this agent's label that the agent cannot manage, because its record is gone. | `container_id` |

The port stays reserved for the server from `spawn` until it ends, so it is known in `fetching` already.
The agent waits 60 seconds after `starting` begins for the server to answer.
After that it kills the container and the server fails with `start_timeout`.

An `unmanaged` server may hold a running match, so the agent leaves it running.
It takes `stop` and nothing else.
When it is stopped, the agent sends one `server_state` event with `stopped` and reason `requested`, then forgets the server.

`reason` is one of:

| Reason | State | Meaning |
| --- | --- | --- |
| `requested` | `stopped` | The broker sent `stop`. |
| `image_pull_failed` | `failed` | The image was not on the box and could not be pulled. |
| `start_failed` | `failed` | The container could not be started. |
| `start_timeout` | `failed` | The server did not answer within 60 seconds. |
| `exited_before_ready` | `failed` | The container exited before the server was ready. |
| `agent_restarted` | `failed` | The agent restarted while it set the server up, and cannot resume it. |

An ended server stays in the list until the operator clears the agent's state directory.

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
The agent's port and console password override anything `config` sets.
The agent never logs `config`.

The reply comes at once, with the new server's ID.
The server starts in `fetching`.
Its progress arrives as `server_state` events.

```json
{"type": "reply", "id": 1, "result": {"kind": "spawn", "server_id": "s-4k2m9x7q1b3z"}}
```

The agent checks a spawn in this order and refuses it with the first code that applies: `request_key_conflict`, `unknown_game`, `server_limit`, `no_free_port`.

#### Request keys

`request_key` makes a retry after a lost reply safe.
The broker chooses it.

- A second `spawn` with the same key and the same `label`, `game` and `config` creates nothing. Its reply names the server the key is bound to, whatever that server's state.
- The same key with a different `label`, `game` or `config` is refused with `request_key_conflict`.
- A key whose server ended in `failed` is free again, so the broker can retry with a corrected request. The retry creates a new server.
- Two `spawn` requests with one key that arrive at the same moment create one server. Both replies name it.

### stop

`stop` stops a server.

```json
{"type": "stop", "id": 2, "server_id": "s-4k2m9x7q1b3z"}
```

The agent asks the game server to quit, waits up to 10 seconds, then kills the container.
In `fetching` and `starting` it ends the server at once.
The reply comes when the server has ended.

```json
{"type": "reply", "id": 2, "result": {"kind": "stop"}}
```

`stop` on a server that has already ended succeeds and changes nothing.
A retry after a lost reply is therefore safe.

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
| `server_id` | 1 to 64 bytes of visible ASCII. |
| `command` | 1 to 1024 bytes, no control character. |

### Error codes

| Code | Meaning |
| --- | --- |
| `unknown_request` | The `type` is not a request this agent knows. The message names it. |
| `bad_request` | A member is missing, has the wrong type or breaks its limit. The message names the request and the rule, never the value. |
| `internal` | The agent failed while handling a request that it understood. |
| `busy` | The agent handles too many requests at once. Try again later. |
| `unknown_game` | `spawn` names a game that is not installed on the agent. |
| `server_limit` | The servers that have not ended number `max_servers` already. |
| `no_free_port` | Every port in the game's range is taken. |
| `request_key_conflict` | The `request_key` is bound to a server spawned with other parameters. |
| `unknown_server` | The agent has no server with this `server_id`. |
| `not_ready` | The server is not `ready`. The message names its state. |
| `timeout` | The game server did not answer in time. The command may still have run. |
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

The agent handles at most 64 requests at once on one connection.
A request counts until its reply is sent.
The agent refuses one more with `busy` at once.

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
The `hello` on the new connection carries every server's current state and detail, so the broker loses nothing.

The agent reconnects when it cannot keep up with its own events.
This happens when the broker reads too slowly.
The `hello` on the new connection carries what the dropped events would have said.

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

## Changes in 0.2

- The server object names its ID `server_id`. In 0.1 it was `id`. This change breaks 0.1 brokers that read server IDs.
- The server object gains the optional members `address`, `port`, `reason`, `message`, `exit_code`, `log_tail` and `container_id`.
- New requests: `spawn`, `stop`, `command` and `status`.
- New event: `server_state`.
- New error codes: `bad_request`, `busy`, `unknown_game`, `server_limit`, `no_free_port`, `request_key_conflict`, `unknown_server`, `not_ready`, `timeout` and `console_locked`.
- `welcome` may carry `protocol`.
- The schema root carries `x-protocol-version`.
