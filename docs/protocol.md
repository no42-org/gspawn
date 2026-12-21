# gspawn wire protocol

This is the contract between a gspawn agent and its broker.
It describes protocol version 0.1, which is what milestone 1 implements.
The agent dials out to the broker, so the broker needs no route to the agent's host.
The only request in this version is `list`.

The messages are defined by [protocol.schema.json](protocol.schema.json).
The schema is generated from the Rust types in `crates/gspawn-protocol` with `make schema`.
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
  "protocol": "0.1",
  "agent_id": "agent-1",
  "agent_version": "0.1.0",
  "arch": "x86_64",
  "cores": 8,
  "memory_bytes": 17179869184,
  "max_servers": 4,
  "games": [{"name": "valheim", "version": "1.2"}],
  "servers": [{"id": "s1", "label": "Main", "game": "valheim", "state": "ready"}]
}
```

The broker accepts the hello with a `welcome`.

```json
{"type": "welcome"}
```

The agent sends nothing else until it has the welcome.
The broker sends no requests before it has sent the welcome.

In milestone 1 an agent has no games and no servers, so both lists are empty.
`servers[].state` is one of `fetching`, `starting`, `ready`, `stopping`, `stopped`, `crashed`, `failed` or `unmanaged`.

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

## Requests and replies

The broker sends a request.
The agent answers it with a `reply` that carries the same `id`.

```json
{"type": "list", "id": 7}
```

`list` asks for every server the agent knows.
A successful reply has a `result` member whose `kind` echoes the request.

```json
{"type": "reply", "id": 7, "result": {"kind": "list", "servers": []}}
```

A failed reply has an `error` member instead, with a `code` and a `message`.

```json
{
  "type": "reply",
  "id": 7,
  "error": {"code": "unknown_request", "message": "no such request: frobnicate"}
}
```

The error codes are:

| Code | Meaning |
| --- | --- |
| `unknown_request` | The `type` is not a request this agent knows. The message names it. |
| `internal` | The agent failed while handling a request that it understood. |

The agent answers an unknown `type` only when the message has a numeric `id`.
Without one, it drops the message.
It also drops frames that are not JSON.

### Request IDs

The broker picks the request IDs.
An ID is an unsigned 64-bit integer.
IDs are scoped to one connection.
After a reconnect, the same number can mean a different request.

The agent handles requests concurrently, so replies can arrive in any order.
Match each reply to its request by `id`.

### When the link drops

The agent runs a request to completion even if the connection drops while it works.
It discards the reply when the connection the request arrived on is gone.
It does not resend the reply on the new connection.

So a missing reply does not mean the request failed.
After a reconnect, the broker must reconcile from the new `hello`, which lists the agent's servers as they are now.
Treat a request with no reply as unknown, never as failed.

## Keeping the link alive

The agent sends a WebSocket ping every 20 seconds.
Any frame from the broker counts as proof that the broker is alive, a pong included.
After 60 seconds without a frame the agent drops the connection and reconnects.
A broker that has nothing to say must still answer pings, as WebSocket libraries do by default.

## Reconnecting

When a connection ends, for any reason, the agent waits and connects again.
It sends a fresh hello each time.

The wait starts at 1 second and doubles after each failed attempt, up to 60 seconds.
The agent then scales the wait by a random factor between 0.5 and 1, so a fleet does not reconnect in step.
A connection that reached the welcome resets the wait to 1 second.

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
