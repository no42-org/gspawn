# gspawn wire protocol

This is the contract between a gspawn agent and its broker.
It describes protocol version 0.8.
The agent dials out to the broker, so the broker needs no route to the agent's host.
The broker sends the requests `list`, `spawn`, `stop`, `purge`, `command`, `status` and `logs`.
The agent answers each with a reply and reports what happens to its servers as `server_state` events.
[Changes in 0.8](#changes-in-08) lists what differs from 0.7, [Changes in 0.7](#changes-in-07) what differs from 0.6, [Changes in 0.6](#changes-in-06) what differs from 0.5, [Changes in 0.5](#changes-in-05) what differs from 0.4, [Changes in 0.4](#changes-in-04) what differs from 0.3, [Changes in 0.3](#changes-in-03) what differs from 0.2, and [Changes in 0.2](#changes-in-02) what differs from 0.1.

The messages are defined by [protocol.schema.json](protocol.schema.json).
The schema is generated from the Rust types in `crates/gspawn-protocol` with `make schema`.
Its root member `x-protocol-version` names the protocol version it describes.
The broker in `crates/gspawn-devbroker` is a working reference for the broker side.

## Validating messages

The schema root validates nothing.
Validate what an agent sends against `#/$defs/AgentMessage`.
Validate what a broker sends against `#/$defs/BrokerMessage`.
The enrollment bodies are `#/$defs/EnrollRequest`, `#/$defs/EnrollResponse` and `#/$defs/EnrollRefusal`.
The bodies of an account link are `#/$defs/AccountLinkRequest`, `#/$defs/AccountLinkOffer`, `#/$defs/AccountLinkPoll` and `#/$defs/AccountLinkState`.

Every message is one JSON object in one WebSocket text frame.
The `type` member names the message.
The agent ignores binary frames.

Two number rules matter in languages with 64-bit floats, such as JavaScript.
Request IDs are unsigned 64-bit integers, and the broker picks them.
A broker written in such a language should pick IDs below 2^53.
`memory_bytes` is also an unsigned 64-bit integer and can exceed 2^53.
Parse it as a big integer, not as a double.

## Enrollment

An agent enrolls once, in one of two ways.
It sends a one-time token the operator gives it, as this section says.
Or its owner approves it in a browser, see [Account links](#account-links).
Both end with the same agent ID and credential.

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

## Account links

An account link enrolls a box without a token.
The agent asks the broker for a page, the owner opens it in a browser and approves, and the agent collects its credential.
How the owner signs in is the broker's business, and the agent learns nothing about it.
A broker may leave account links out.
It then answers 404 to `/link`, and the agent asks for a token.

This link has nothing to do with the WebSocket connection, which other sections call the link.

### Asking for a link

The agent sends `POST <broker>/link` with an `AccountLinkRequest` body.
It describes the box, so the page can show the owner what they are about to link.
`hostname` is empty when the box has none.

```json
{"hostname": "scummbar", "arch": "x86_64", "cores": 2, "memory_bytes": 2147483648, "agent_version": "0.3.0"}
```

The broker answers `200` with an `AccountLinkOffer` body.

```json
{
  "url": "https://broker.example/link/KDWP-TRXM",
  "code": "KDWP-TRXM",
  "poll_secret": "Zq8rX2vLk9TnWb4YcHs7JmPd3FgA6eRu",
  "expires_in_secs": 600,
  "poll_interval_secs": 2
}
```

| Member | Meaning |
| --- | --- |
| `url` | The page the owner opens. It has the scheme, host and port of the broker URL, and no user name or password. |
| `code` | What the terminal and the page both show, for the owner to compare. |
| `poll_secret` | The secret the agent polls with. It never appears in a URL. |
| `expires_in_secs` | How long the owner has to decide. |
| `poll_interval_secs` | How long the agent waits between two polls. |

The agent refuses a `url` on any other site and does not show it.
It waits at most an hour and at least a second for the owner, and polls every 1 to 60 seconds, whatever the broker says.

### Waiting for the owner

The agent sends `POST <broker>/link/poll` with an `AccountLinkPoll` body.

```json
{"poll_secret": "Zq8rX2vLk9TnWb4YcHs7JmPd3FgA6eRu"}
```

The broker answers `200` with an `AccountLinkState` body.

| `state` | Meaning |
| --- | --- |
| `pending` | The owner has not decided yet. |
| `approved` | The box is linked. `enrollment` is an `EnrollResponse`, `account` names the account and `box_name` the box in it. |
| `rejected` | The owner refused. |
| `expired` | The time is over without a decision, or the broker does not know the poll secret. |

```json
{
  "state": "approved",
  "enrollment": {"agent_id": "agent-1", "credential": "Zq8rX2vLk9TnWb4YcHs7JmPd3FgA6eRu"},
  "account": "ronny",
  "box_name": "scummbar"
}
```

An `approved` answer can get lost, and the agent then polls again.
Until the agent connects, the broker answers each poll with the same agent ID and a new credential.
All of them work until the agent connects with one.
Then the broker drops the others, and the state is `expired`.
A broker must not drop them earlier.
A poll that the agent gave up on can arrive after the agent has stored the answer to a newer one, and the stored credential must still work.

`expires_in_secs` limits the decision, not its collection.
The agent's last poll reaches the broker after the time is over, because the agent's clock starts later.
So the broker takes no decision after that time, and keeps one that was made in time for another 90 seconds.

Every other answer to a poll, and none at all, counts as a broker that is away for a moment.
The agent polls again until the time is over, with a last poll at the very end.
When that last poll fails, the agent asks again for up to 60 seconds, because the owner may have decided in time.
The agent never follows a redirect on either call.

## Connecting

The agent opens a WebSocket at `<broker>/agent`.
An `https` broker URL gives `wss`.
An `http` URL gives `ws` and is for development only.
A path in the broker URL is kept, so `https://lan.example/gspawn` gives `wss://lan.example/gspawn/agent`.

The upgrade request carries `Authorization: Bearer <credential>`.

The agent allows 10 seconds to connect and 10 seconds for the broker's welcome.

## Handshake

The first frame on a connection is the agent's `hello`.
It states the agent's protocol version, ID, host facts, packages and servers.

```json
{
  "type": "hello",
  "protocol": "0.8",
  "agent_id": "agent-1",
  "agent_version": "0.1.0",
  "arch": "x86_64",
  "cores": 8,
  "memory_bytes": 17179869184,
  "max_servers": 4,
  "packages": ["gspawn-openarena:1"],
  "servers": [
    {
      "spec": {"name": "match-4711", "package": "gspawn-openarena:1"},
      "status": {"state": "ready", "address": "192.0.2.10", "port": 27960}
    }
  ]
}
```

The broker accepts the hello with a `welcome`.
It names the protocol version the broker speaks.
It can also carry registry logins for the agent's image pulls.

```json
{
  "type": "welcome",
  "protocol": "0.8",
  "registry_logins": [
    {"registry": "registry.example.org", "username": "pull", "password": "s3cret"}
  ]
}
```

A 0.1 broker sends `{"type": "welcome"}` without `protocol`.
The agent accepts both.

`registry_logins` is optional.
Each `welcome` replaces the agent's whole list of logins.
A `welcome` without the member clears the list.
Each login has a `registry`, a `username` and a `password`, as `docker login` takes them.
All three are required.
The agent refuses a `welcome` with a login that lacks one, or with `"registry_logins": null`, and closes the connection.
A registry token goes into `password`.
`registry` is a registry host, with a port when it has one: `registry.example.org` or `localhost:5000`.
It has no scheme, no path and no whitespace.
It holds a `.` or a `:`, or it is `localhost`.
A `registry` of any other form is invalid.
The agent compares it as text, without case.
The agent uses the first 16 logins and ignores the rest.
It ignores a login with an invalid `registry`, an empty `username` or an empty `password`.
It also ignores a login with a text longer than 4096 bytes.
The other logins of the `welcome` still hold.
When two logins name the same host, the first wins.
These limits are the agent's.
The schema sets no `maxItems` and no `maxLength` for them, and a `welcome` that exceeds them is still a `welcome`.

The agent uses a login only for a host of its trusted prefixes.
It ignores a login for any other host.
The box owner sets the trusted prefixes, and the broker cannot see them.

A member of the wrong type, such as a number as `password`, makes the `welcome` unreadable.
The agent then drops the connection and reconnects.
Its log says that the welcome had a bad member, and quotes no value from it.

The agent sends nothing else until it has the welcome.
The broker sends no requests before it has sent the welcome.

`packages` lists the packages on the box that a `spawn` can run without a pull.
Each is a name as `spec.package` takes it, `repository:tag`, sorted and without repeats.
A package is listed when its image is on the box below a trusted prefix and carries a valid definition label.
When several trusted prefixes hold the name on the box, the image below the first of them decides, as it does for a `spawn`.
The broker can prefer a box that needs no pull.
The agent asks Docker for the list at each connect and waits 5 seconds for the answer.
The list is empty when Docker does not answer in time, and the agent logs a warning.
An empty list does not mean the agent refuses a `spawn`: the agent pulls the image when the box lacks it.

`servers` lists every server the agent knows, each as described in [Spec and status](#spec-and-status).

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
Run `gspawn down` before you enroll again if you want none of these left behind.

A second connection from the same agent replaces the first.
The broker ends the old one.
It may drop the old connection without a close frame, as the dev broker does.

## Spec and status

A server is an object with two members, `spec` and `status`.
The agent sends it everywhere in the same shape: in `hello.servers`, in each entry of the `list` reply, in the `spawn` reply and in the `server_state` event.

```json
{
  "spec": {
    "name": "match-4711",
    "package": "gspawn-openarena:1",
    "settings": {"dedicated": "2"},
    "max_lifetime_secs": 43200
  },
  "status": {
    "state": "crashed",
    "address": "192.0.2.10",
    "port": 27960,
    "exit_code": 139,
    "log_tail": ["Sys_Error: boom"]
  }
}
```

The `spec` says what the broker asked for.
It has these members:

| Member | Meaning |
| --- | --- |
| `name` | The server's name. The broker picks it, and it is unique on one agent. See [Names](#names). |
| `package` | The package, as `repository:tag`, in the form `hello.packages` lists. |
| `settings` | The startup settings the broker chose, by name. Left out when there are none. A setting the broker left out is not listed, even though the agent used the default. |
| `max_lifetime_secs` | The longest the server lives, in seconds from the spawn. The agent fills in the default, 43200, so every server it manages has it. `0` means no end. See [spawn](#spawn). |
| `port` | The port the broker named. Left out when the agent picked it. The port the server has is in the `status`. |

The `config` text of a `spawn` is not part of the spec.
The agent never sends it back, in a reply, an event or a `list`.
It keeps the text only while the server is in `fetching`, so a restart in that state can start the server.

The `status` says where the server is.
`state` is always present.
The other members are the state's detail.
A member that does not apply is left out, never sent as `null`.

| Member | Meaning |
| --- | --- |
| `state` | Where the server is in its life. See [States](#states). |
| `address` | Where players connect. |
| `port` | The server's UDP game port. Absent until `starting`. |
| `reason` | Why the server ended. |
| `message` | What went wrong, for people to read. |
| `exit_code` | The container's exit code. |
| `log_tail` | At most the last 50 lines of the server's log, oldest first. |
| `container_id` | The Docker container's ID. |

An `unmanaged` server without a record has no package, no settings, no `max_lifetime_secs` and no `port` in its `spec`.
Its `spec` holds its name and an empty `package`.

### Names

A server name is 1 to 63 characters from `a-z`, `0-9` and `-`.
It starts and ends with a letter or digit.
`match-4711-map1` is a name.
`Match_1`, `-a` and `a.b` are not.

The broker picks the name, and the agent holds it as the key of the server.
It is also the name of the server's Docker container, `gspawn-<name>`.
`stop`, `command` and `status` address a server by it.
The agent names an `unmanaged` server itself, with a name that holds a `.`, which no broker can pick.
See [Unmanaged servers](#unmanaged-servers).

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

| State | Meaning | Members of `status` besides `state` |
| --- | --- | --- |
| `fetching` | The agent finds or pulls the image, reads its definition, checks the settings and picks the port. | `address` |
| `starting` | The container runs, but the server does not answer yet. | `address`, `port` |
| `ready` | The server answered a console command. Players can join. | `address`, `port` |
| `stopping` | The agent is stopping the server. | `address`, `port` |
| `stopped` | The server stopped on request. | `address`, `port` when it had one, `reason` |
| `crashed` | The container exited without a stop request. | `address`, `port`, and `exit_code` and `log_tail` when Docker gave an exit code |
| `failed` | The server never reached `ready`. | `address`, `port` when it had one, `reason`, `message`, and `exit_code` and `log_tail` when a container ran and Docker gave an exit code |
| `unmanaged` | A running container that the agent cannot manage. See [Unmanaged servers](#unmanaged-servers). | `container_id` |

`stopped` has no `exit_code` and no `log_tail`, even when the agent had to kill the container.
`crashed` has no `reason`.
It carries a `message` in two cases.
One is that the agent failed while it ran the server.
The agent kills the server's container before it reports that end.
The other is that the agent cannot read the server's definition after an agent restart and the container no longer runs, with the message `the agent cannot read the server's definition`.
`exit_code` is missing when the container was already gone, so Docker had no code to give.
After an agent restart, a `ready` server whose container is gone is `crashed` with none of these members.

A server in `fetching` has an address and no port.
The port is in the `starting` event and from then on.
It stays reserved until the server ends.
A server that ends in `fetching`, or before it has a port, has none.
The agent waits 60 seconds after the container has started for the server to answer a console command.
The image pull does not count.
After that it kills the container and the server fails with `start_timeout`.

`reason` is one of:

| Reason | State | Meaning |
| --- | --- | --- |
| `requested` | `stopped` | The broker sent `stop`. |
| `lifetime` | `stopped` | The server reached its `max_lifetime_secs`, and the agent stopped it. |
| `image_pull_failed` | `failed` | No trusted prefix has the image, on the box or by pull. The message holds Docker's error, or says `no trusted registry is set` or that no trusted registry has the package. |
| `start_failed` | `failed` | The container could not be started. |
| `start_timeout` | `failed` | The server did not answer within 60 seconds. |
| `exited_before_ready` | `failed` | The container exited before the server was ready. |
| `no_definition` | `failed` | The image has no definition label, or the label is invalid. The message is a fixed reason, such as `the image has no definition label`. |
| `setting_not_allowed` | `failed` | The package has no setting of that name, or does not admit the value. The message names the setting. |
| `no_free_port` | `failed` | Every port in the definition's range is taken. |
| `port_not_allowed` | `failed` | The port the `spawn` names is outside the definition's range. The message names the range. |
| `port_taken` | `failed` | The port the `spawn` names is held by another server, or is in use on the box. |
| `agent_restarted` | `failed` | The agent restarted while the server was `fetching` without its config, or `starting` with no container yet, and cannot resume it. |

An ended server stays in the list for the retention time, and keeps its name.
A `spawn` of that name returns the ended server for the same spec, and is `name_conflict` for another.
A `failed` server is the exception: a `spawn` drops it and starts a new server.
The retention time is 4 hours by default, and `--keep-ended-hours` on `gspawn run` sets it.
Then the agent drops the server: it removes the record, the server directory and the server log, and the server leaves the list.
The agent sends no event for that.
A broker that is away for longer than the retention time does not learn how the server ended.
A [purge](#purge) drops an ended server before its retention time is over.

The retention time counts while the agent runs.
It starts when the server ends, and it starts over for every ended server when the agent restarts.
The agent asks Docker once a minute to remove the exited container of an ended server.
While Docker does not remove it, because it still runs or Docker is down, the retention time keeps starting over.
The server directory therefore stays while a container may use it.

To clear the state directory by hand, stop every live server first, then stop the agent, remove the directory and start the agent again.
A record holds the server's spec, the definition text it started with, the console password until the server ends, and the `config` text while the server is in `fetching`.
The agent deletes the password when the server ends.
It deletes the config when the server leaves `fetching`.
A server whose record is gone while its container runs shows up as `unmanaged`, and the agent can only stop it.

### Unmanaged servers

An `unmanaged` server is a running container that the agent cannot manage.
It happens when the agent's record of the container is gone or unreadable, and when a container outlives its ended server.
It also happens when the agent cannot read a server's saved definition after an agent restart, for example after an upgrade that changed the contract.
It may hold a running match, so the agent leaves it running.

- It counts toward `max_servers`.
- It takes `stop` and `logs` and nothing else.
- Its name is taken. A `spawn` of that name is refused with `name_conflict`, whatever the spec.
- `command`, `status` and `purge` answer `not_ready`.
- When it is stopped, the agent sends one `server_state` event with `stopped` and reason `requested`.
- Then the agent drops the server from its list.
- When its container exits by itself, the agent sends one `server_state` event with `crashed`.
- That event carries `exit_code` when Docker gives one, and no `log_tail`.
- Then the agent drops the server and leaves the container in place.

The exited container keeps the Docker name `gspawn-<name>`, and a new server of that name needs it.
The server's directory stays in the state directory too.
A new server never takes over the directory of an earlier one, because a container wrote the files in it.
So the first `spawn` of that name after the drop is accepted and then ends `failed` with `start_failed`, because the directory exists or Docker refuses the name.
That failed server is dropped with the directory and with the container by name, so a second `spawn` of the name works.
A broker that wants the name back at once spawns it, waits for the `failed` event and spawns again.

A server whose saved definition the agent cannot read keeps its own name and spec.
The agent leaves its record as it is.
An agent that reads the definition manages the server again after a restart.
When such a server is stopped or its container exits, the agent does not drop it.
It ends as the server it was spawned as: the event and the list carry its `address` and `port` again, and no `container_id`.
The agent saves that end in the record, and the server stays in the list like any other ended server.

Any other unmanaged server has no package and no settings, so its `package` is an empty string.
Its name is the one on the container's `org.no42.gspawn.server` label, when that is a server name that no other server holds.
Otherwise it is `unmanaged.` and the first 12 lowercase letters and digits of the container ID.
`stop`, `command` and `status` take both forms.
A container whose derived name is already another server's is not listed.
A running container whose label names a server that has already ended is not that server's.
It shows up as `unmanaged` under the derived name, so the broker can see and stop it.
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
The broker picks the server's name.

```json
{
  "type": "spawn",
  "id": 1,
  "spec": {
    "name": "match-7",
    "package": "gspawn-openarena:1",
    "config": "set sv_hostname \"Final\"\nmap oa_dm1\n"
  }
}
```

`spec` has the members `name`, `package`, `settings`, `config`, `max_lifetime_secs` and `port`.
`name` follows the rule in [Names](#names).
`package` names a package as `repository:tag`.
A package is a Docker image below a trusted registry prefix of the agent.
The image carries the definition of the game as a label.
[Packages](packages.md) has the rules for the name and for the definition.
`config` is the text of the server's config file.
Host name, game type, map rotation and join password belong there.
The agent's port and console password override anything `config` sets, at start.
The agent never logs `config`.
It deletes the config file when the server ends, with two exceptions.
The file stays when a directory on the way is a link, as [Packages](packages.md) says for `config_path`.
It also stays for a server listed as `unmanaged` whose definition the agent cannot read, until the server is dropped.

The agent does not filter `config`.
A config must not set `net_port` or `rconpassword` after the start, and must not run `net_restart`.
OpenArena latches `net_port`, so a `net_restart` moves the server to the port in the config.
The agent's console still talks to the old port and loses the server.
The agent's password file runs after the config.
A config that sets `rconpassword`, starts a map and then waits delays the agent's password.
The start probe may then fail with `start_timeout`.
Leave `rconpassword` out of the config.

`settings` is optional.
It sets startup settings of the game, which a config file cannot set because the engine reads them from its command line.

```json
"settings": {"dedicated": "2", "fs_game": "cpma"}
```

Each member is the name of a setting and its value as text.
The definition of the package declares which settings exist and which values each takes.
A setting that the `spawn` leaves out takes the default from the definition.
A setting the package does not declare, or a value it does not admit, ends the server as `failed` with `setting_not_allowed`.
The message names the setting.
The `spec` that the agent returns lists the settings the broker sent, and not the defaults it added.

`max_lifetime_secs` is optional.
It is the longest the server lives, in seconds, counted from the moment the agent accepts the `spawn`.
Left out, it is 43200, which is 12 hours.
`0` means that the server has no end and runs until something stops it.
At that age the agent stops the server the way `stop` does, in every state before the end, `fetching` included.
The server then ends `stopped` with reason `lifetime`.
A `stop` and the lifetime can meet.
The first one sets the reason.
The `spec` that the agent returns holds the lifetime, with the default filled in.

`port` is optional.
It is the UDP game port, for a server whose address players already have.
Left out, the agent picks the lowest free port of the definition's range that no other live server names.
The agent never picks another port in place of the one named.
A port outside the range ends the server as `failed` with `port_not_allowed`, and one that is taken with `port_taken`.
A server holds its port until it has ended.

What the agent does depends on the server that holds the name now.
Two specs are the same when `package`, `config`, `settings`, `max_lifetime_secs` and `port` are the same.
The name is the key and is not part of the comparison.
Two sets of settings are the same when they hold the same names with the same values.
A setting sent with its default value differs from a setting left out.
A `max_lifetime_secs` left out is the same as 43200.
A `port` left out differs from every named one, even from the port the server has.

| The name is held by | The agent |
| --- | --- |
| No server, or a `failed` one | Starts a new server. A `failed` server is dropped first, with its container and its files. |
| A server with the same spec, in any other state | Creates nothing. The reply holds that server as it is now. |
| A server with another spec | Refuses with `name_conflict` and the message `the name is taken by a server with another spec`. |
| An `unmanaged` server, with any spec | Refuses with `name_conflict` and the message `the name is taken by an unmanaged server`. |

A `spawn` onto the name of a `failed` server waits until that server's task is over, at most 30 seconds, so its reply can come later than at once.
Only one `spawn` at a time drops a failed server.
A second `spawn` of that name waits for the first, then decides again.
A `spawn` also waits while the agent's retention sweep removes the container of that failed server.
The 30 seconds count for each spawn that drops.
A spawn that waited for another spawn's drop and then drops the server itself waits again, so a reply can take longer than 30 seconds when several spawns of one failed name arrive together.
Two `spawn` requests with one name that arrive at the same moment create one server.
Both replies hold it.
When the agent cannot drop the failed server, it answers `internal` and the old server stays listed as it was.
The server limit is checked before anything is dropped.

The reply comes at once, with the server as `server`.
A new server starts in `fetching`, with an address and no port.
Its progress arrives as `server_state` events.

```json
{
  "type": "reply",
  "id": 1,
  "result": {
    "kind": "spawn",
    "server": {
      "spec": {"name": "match-7", "package": "gspawn-openarena:1", "max_lifetime_secs": 43200},
      "status": {"state": "fetching", "address": "192.0.2.10"}
    }
  }
}
```

The agent checks a spawn in this order and refuses it with the first code that applies: `name_conflict`, `server_limit`.
It checks nothing else at the request.
Everything that needs the image happens in `fetching`: finding or pulling the image, reading the definition, checking the settings and picking the port.
An image on the box needs no pull.
A pull waits for the first `welcome` the agent gets after it starts, so it can send a login from it.
A check that fails there ends the server as `failed`, with the reason in [States](#states).
If the agent cannot save the new server's record, it answers `internal` and creates nothing.
When it had dropped a `failed` server for this `spawn`, that server is gone too, so the name is free.
The agent sends no event for the dropped server.
The broker may retry with the same spec.

### stop

`stop` stops the server with the given `name`.

```json
{"type": "stop", "id": 2, "name": "match-7"}
```

The agent asks the game server to quit, waits up to 10 seconds, then kills the container.
In `fetching` it drops the image pull and ends the server.
In `starting` it kills the container.
The reply comes when the server has ended.

The reply is bounded.
The agent waits 30 seconds for the server to end, counted from the moment it receives the `stop`.
For a `ready` server, the 10 seconds of quit time come first, so the wait is 40 seconds.
If the server has not ended by then, for example because Docker is down, the agent answers `timeout` with the message `the server has not ended yet, the stop continues`.
The stop does go on.
The agent sends the kill again every 5 seconds, and the end arrives as a `server_state` event.
The agent also copies the server log before it reports the end.
So a `stop` of a server with a very large log can answer `timeout` too, while the stop goes on.
A broker that waits for a `stop` reply must wait longer than these 40 seconds.

```json
{"type": "reply", "id": 2, "result": {"kind": "stop"}}
```

`stop` on a server that has already ended succeeds and changes nothing.
A retry after a lost reply is therefore safe.
There are two exceptions, and both answer `unknown_server`.
An `unmanaged` server is dropped once it has stopped, unless the agent cannot read its saved definition.
Any other ended server is dropped after the retention time.
Read `unknown_server` as success for a server that the broker has asked to stop.

A `stop` that arrives when the container has just exited by itself can answer success while the event says `crashed`.
The reply says the server has ended.
The event says how.
Take the final state from the event or from `list`.

`stop` on an `unmanaged` server kills its container.
See [Unmanaged servers](#unmanaged-servers).

### purge

`purge` deletes the ended server with the given `name` now, without waiting for the retention time.

```json
{"type": "purge", "id": 6, "name": "match-7"}
```

```json
{"type": "reply", "id": 6, "result": {"kind": "purge"}}
```

It works for a server in `stopped`, `crashed` or `failed`.
Any other state answers `not_ready`, and the message names the state.
The agent removes the server's container when Docker still has one.
Then it deletes the server's directory, its server log, its record and its place in the list.
The reply comes when the server is gone.
No event follows.
A server that has just ended may still be finishing its end, so `purge` waits for that first, at most 30 seconds.

While the agent's retention sweep removes the server's container, or a `spawn` drops a `failed` server of that name, `purge` waits for that to end.
Then it decides again.
The server may still be there, or a new server may hold the name, which then answers `not_ready`.
When Docker refuses to remove the container, or the agent cannot delete the files, the answer is `internal` and the server stays listed as it was.
A later `purge` can try again.
A `purge` of a name the agent does not hold answers `unknown_server`.
Read it as success, as for `stop`.

### command

`command` runs one console command on the `ready` server with the given `name` and returns what the console printed.

```json
{"type": "command", "id": 3, "name": "match-7", "command": "map oa_dm2"}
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

`status` reads what the `ready` server with the given `name` reports about itself.

```json
{"type": "status", "id": 4, "name": "match-7"}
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

### logs

`logs` reads the newest lines of the log of the server with the given `name`.
`lines` says how many, 1 to 1000.
It is optional and defaults to 50.

```json
{"type": "logs", "id": 5, "name": "match-7", "lines": 200}
```

```json
{"type": "reply", "id": 5, "result": {"kind": "logs", "lines": ["Opening IP socket: 0.0.0.0:27960", "Hunk_Clear: reset the hunk ok"]}}
```

`logs` works in every state, `unmanaged` included.
The lines are oldest first.
Each is made printable and cut to 200 characters, as in `log_tail`.

- Until the server has ended, the lines come from Docker's log of its container.
  A server without a container yet has no lines.
  While Docker fails for another reason than not knowing the container, the answer is `internal`.
- Once it has ended, they come from the server log.
  The agent saves that copy of the container's whole log when the server ends, before it reports the end.
  The copy has no size limit and stays in the state directory until the server is dropped, so that directory needs room for the logs of every ended server it keeps.
  They also come from there when Docker no longer knows the container of a server that has not ended yet.
- The lines never come from another server, such as an earlier container under the same name.
- The agent reads at most the last MiB of the server log.
- A reply holds at most 256 KiB of line text, from Docker's log as from the server log.
  The agent leaves out the oldest lines to fit.

The list is empty when the server has neither log.
That covers a server in `fetching`, a server that ended before it had a container, and a server whose log the agent could not save.

### artifacts

`artifacts` lists the files that the ended server with the given `name` left.

```json
{"type": "artifacts", "id": 6, "name": "match-7"}
```

```json
{"type": "reply", "id": 6, "result": {"kind": "artifacts", "artifacts": [{"name": "baseoa/games.log", "size_bytes": 18234, "sha256": "9f2c0b5e8d7a6c4f3e2d1c0b9a8f7e6d5c4b3a291807f6e5d4c3b2a1908f7e6d"}, {"name": "server.log", "size_bytes": 40961, "sha256": "03ab6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b"}]}}
```

It works for a server in `stopped`, `crashed` or `failed`.
Any other state answers `not_ready`.

- An artifact is a regular file below the server's directory whose path matches a glob of the package's `artifacts` key.
  The globs are those of the definition the server started with, so a listing works after the image is gone.
  The [package format](packages.md#artifacts) says how a glob matches.
- `name` is the path below the server's directory, with `/`.
- The agent follows no symbolic link, neither at the file nor in a directory on the way.
  A link is skipped, and so is any file that is not a regular file.
- A file whose path is not UTF-8, is longer than 255 bytes or holds a control character is skipped.
- The server log is the artifact `server.log`, when it exists.
  A file of the game with that name at the top of the server's directory is skipped.
- `size_bytes` is the size of the file and `sha256` the SHA-256 of its content, as 64 lower-case hex digits.
  The agent reads each file anew for every listing.
- The list is sorted by name.
  It holds at most 256 artifacts.
  The server log is always among them when it exists, so the game's files then fill at most 255 places.
  When more of the game's files match, it holds the first of them by name and the reply carries `"more": true`.
  Otherwise `more` is left out.
- An ended server can still have a running container, listed as a second, `unmanaged` server.
  The game may then write a file while the agent reads it.
  A file that is gone by the time the agent opens it is left out.
- The agent walks at most 16 directories deep and reads at most 65536 directory entries.
  Past either bound the answer is `internal`.
  So is a file it cannot read.

A record whose definition this agent cannot read has no globs, and its listing holds only the server log.
The list is empty when the server has neither artifacts nor a server log.

### upload

`upload` sends one artifact of the ended server with the given `name` to `url` with HTTP PUT.

```json
{"type": "upload", "id": 7, "name": "match-7", "artifact": "baseoa/games.log", "url": "https://store.example.org/put/abc"}
```

```json
{"type": "reply", "id": 7, "result": {"kind": "upload"}}
```

The reply comes at once.
The transfer runs in the background, and one [`upload_done`](#upload_done) event reports how it ended.

- `artifact` is a name the `artifacts` listing would return now.
  The agent finds the file through the same walk.
  It never builds a path from the broker's text.
- The server log needs no walk.
  An `upload` of `server.log` works even when a listing of the server answers `internal`.
- The agent checks in this order: `unknown_server`, `not_ready` for a server that has not ended, `bad_request` for a URL that does not parse or is not `http` or `https`, `unknown_artifact`, and `busy`.
- The agent sends one `PUT` with `Content-Length` and `Content-Type: application/octet-stream`, and the file as the body.
- The body is the file as it was when the agent opened it for the upload.
  A file the game still writes is sent up to the size it had then.
  A file that shrank since fails the upload.
- A status of 200 to 299 is success.
  Anything else is a failure.
  The agent follows no redirect and retries nothing.
- It sends no credentials.
  Whatever grants access is in the URL.
- It connects to the host of the URL directly and ignores proxy settings.
- Uploads trust what the broker link trusts: the system's roots and the `ca_cert` of the agent's config.
  `http` is allowed too.
- At most 4 uploads run at once.
  A fifth `upload` answers `busy`.
- Connecting may take 10 seconds.
  A transfer that moves no byte for 60 seconds fails, and so does a receiver that gives no answer for 60 seconds after the whole body.
  There is no total time limit.
- A `purge` or the retention sweep may delete the server while an upload runs.
  The upload holds the file open and finishes.
- The agent writes the URL into no log line, no error message, no event and no record.
- The receiver learns the box's address.
  That is the broker's choice of URL.

### Limits

The agent refuses a request with `bad_request` when a member breaks its limit.

| Member | Limit |
| --- | --- |
| `name` of a `spawn` | A server name: 1 to 63 characters from `a-z`, `0-9` and `-`, starting and ending with a letter or digit. |
| `package` | A package name: `repository:tag`, each part 1 to 64 characters from `a-z`, `0-9`, `.`, `_` and `-`, starting with a letter or digit. |
| `config` | At most 65536 bytes, no NUL. May be empty. |
| `settings` | At most 32 members. May be left out. |
| `max_lifetime_secs` | 0, or 60 to 604800. May be left out, which means 43200. |
| `port` | 1 to 65535. May be left out, and then the agent picks one. |
| name of a setting | 1 to 64 characters from `a-z`, `0-9` and `_`. |
| value of a setting | 1 to 64 bytes of visible ASCII. The definition of the package narrows this further. |
| `name` of a `stop`, `purge`, `command`, `status`, `logs`, `artifacts` or `upload` | A server name, or the `unmanaged.` form of [Unmanaged servers](#unmanaged-servers). |
| `command` | 1 to 1024 bytes, no control character. |
| `lines` | 1 to 1000. May be left out, which means 50. |
| `artifact` | 1 to 255 bytes, no control character. `server.log` names the server log, whatever the game wrote. |
| `url` | At most 2048 bytes, no control character, starting with `http://` or `https://`. The agent then parses it. |

### Error codes

| Code | Meaning |
| --- | --- |
| `unknown_request` | The `type` is not a request this agent knows. The message names it. |
| `bad_request` | A member is missing, has the wrong type or breaks its limit. The message names the request and the rule, never the value. |
| `internal` | The agent failed while handling a request that it understood. For example it could not save a new server's record, or the console failed in a way no other code names. |
| `busy` | The agent handles 64 requests at once on this connection, or for an `upload` it runs 4 uploads already. Try again later. |
| `server_limit` | The servers that have not ended, `unmanaged` ones included, number `max_servers` already. |
| `name_conflict` | The name of a `spawn` is held by a server with another spec, or by an `unmanaged` server. |
| `unknown_server` | The agent has no server with this name. |
| `not_ready` | The server is not `ready`, or for a `purge`, `artifacts` or `upload` it has not ended. The message names its state. |
| `unknown_artifact` | The ended server has no artifact of the name an `upload` gives, as the listing would return it now. |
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
`server` is the whole server, `spec` and `status`, after the change.

```json
{
  "type": "server_state",
  "server": {
    "spec": {"name": "match-7", "package": "gspawn-openarena:1"},
    "status": {"state": "ready", "address": "192.0.2.10", "port": 27960}
  }
}
```

The `server_state` event of an end comes after the agent saved the server log.
A broker that sees `stopped`, `crashed` or `failed` can read the server log with `logs` at once.

### upload_done

`upload_done` reports that an [upload](#upload) has ended.
On success it carries the size and the SHA-256 of the bytes sent, hashed while sending:

```json
{"type": "upload_done", "name": "match-7", "artifact": "baseoa/games.log", "size_bytes": 18234, "sha256": "9f2c0b5e8d7a6c4f3e2d1c0b9a8f7e6d5c4b3a291807f6e5d4c3b2a1908f7e6d"}
```

On failure it carries `error` and neither of the two:

```json
{"type": "upload_done", "name": "match-7", "artifact": "baseoa/games.log", "error": "the server answered 403"}
```

- `error` is one short line in the agent's words.
  It never holds the URL, a query string or a response body.
  Examples are `the server answered 403`, `cannot connect to the server`, `the transfer stalled` and `the file changed while it was sent`.
  These texts are for people.
  They are no contract, and a later agent may word them differently.
- The event is sent once.
  It is lost in three cases: the link is down when the upload ends, the agent restarts during the upload, or the agent drops the connection because the broker reads too slowly.
  No `hello` carries it.

Events are not sent again after a reconnect.
Changes that happen while the link is down produce no event for that connection.
The `hello` on the new connection carries every server's current state and detail, so the broker loses no `server_state`.
The `hello` is the truth.
Compare it with what the broker knows and settle the difference.

The agent reconnects when it cannot keep up with its own events.
This happens when the broker reads too slowly.
The `hello` on the new connection carries what the dropped `server_state` events would have said.
A dropped `upload_done` is lost, as [upload_done](#upload_done) says.

## Agent restarts

The agent keeps a record of each server on disk.
When it restarts, it leaves the containers running, matches them to the records by the container's `org.no42.gspawn.server` label, and carries on.
When no container with the agent's label carries a live record's name, the agent uses the container ID in the record.
It sends no event for what it finds, so the broker learns it from the `hello` of its first connection.
An ended server is listed again, and its retention time starts over.
The record holds the `config` only while the server is in `fetching`.
A server that was already `starting` has none, and the agent cannot start it again.

| Record before the restart | Docker has | The server is |
| --- | --- | --- |
| `fetching`, no stop requested, the record holds the `config` | no container of the server's name | `fetching` again. The agent carries on with the spawn, with the spec and the config it saved. An image on the box needs no pull. A pull waits for the first `welcome` after the restart. |
| `fetching`, no stop requested, the record holds the `config` | an exited container of the server's name | `failed` with `agent_restarted`. The start would meet the container, which the agent removes. The broker spawns again under the same name. |
| `fetching` | a running container of the server's name | `unmanaged`. The agent keeps the record. |
| `fetching`, a stop was asked for | an exited container of the server's name | `failed` with `start_failed` and the message `the agent cannot read the server's definition`. The agent removes the container. |
| `fetching`, no stop requested, the record holds no `config` | anything | `failed` with `agent_restarted`. The broker spawns again under the same name. |
| `starting`, no stop requested | no container, and the record names none | `failed` with `agent_restarted`. The broker spawns again under the same name. |
| `starting`, no stop requested | no container, but the record names one | still `starting` until Docker answers a wait on that ID. Then `failed` with `exited_before_ready` when it is gone. |
| `starting` | a container | still `starting`. The agent probes the console again with a fresh 60 seconds. |
| `ready` | a container | `ready` again, or `crashed` with `exit_code` and `log_tail` when the container exited meanwhile. |
| `ready` | no container, and the record names none | `crashed` with no `exit_code` and no `log_tail`. |
| `ready` | no container, but the record names one | still `ready` until Docker answers a wait on that ID. Then `crashed` with no `exit_code` and no `log_tail` when it is gone. |
| `stopping`, or a stop was asked for, and the record holds a definition | a container | The stop finishes. The server ends as `stopped`, with the reason of the stop. |
| `stopping`, or a stop was asked for | no container | `stopped` with the reason of the stop, `requested` or `lifetime`. This covers `fetching`, which the agent does not start, and a `starting` server with no container. |
| ended | an exited container | The same state. The agent removes the container. |
| ended | a running container | The same state. The container is listed as `unmanaged`, and the ended server is kept until the container is removed. |
| none | a running container | `unmanaged`. |
| none | an exited container | removed. |

A record the agent cannot read counts as none, with one exception.
An exited container whose server label names that record stays, because it holds that server's only log.

A record in `fetching` holds no definition yet.
With a running container it is `unmanaged`, as its own row says, also when a stop was asked for.

A `fetching` server that carries on needs no running container.
When Docker cannot list containers, the agent carries on without knowing whether a container of the name is left over.
A leftover container then fails the start.

The record holds the server's deadline as wall clock time.
It is the time of the spawn plus its `max_lifetime_secs`.
A server with a `max_lifetime_secs` of 0 has none.
The agent reads it against the clock once, when it carries on with the server.
A deadline that passed while the agent was down takes effect at the start.
The agent stops the server at once, and it ends `stopped` with reason `lifetime`.
A clock that jumps while the agent runs moves no deadline until the next restart.
A stop that the lifetime began and a restart cut short still ends with `lifetime`.
A server whose record holds no deadline has no lifetime limit.
An `unmanaged` server has no deadline, with or without a record.
One with a record still shows the `max_lifetime_secs` of its spawn.

A running server is handled by the definition text in its record.
The agent does not read the image again and makes no call to Docker for it.
A moved tag, a removed image or a Docker that does not answer about the image changes nothing for a running server.

A live server whose record holds no definition the agent can read is not managed.
Such a record comes from an agent upgrade that changed the contract.
Docker may list its container as running, or not list the container its record names at all.
Then the server is listed as `unmanaged` under its own name, and its record stays as it is.
See [Unmanaged servers](#unmanaged-servers).
Otherwise the table applies, with one change.
Where the table says the server carries on, it ends instead with the message `the agent cannot read the server's definition`.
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
A live server whose saved definition the agent cannot read is listed as `unmanaged` when its record names a container.

## Broker duties

The agent trusts its broker with every package below its trusted prefixes.
The broker can run any of them, with the settings their definitions declare, and nothing else.
It cannot send an image name with a `/`, a command line or a mount.
With a login in `welcome` it can try a user name and a password against the registry of a trusted prefix, from the network address of the box.
A broker must in turn protect the agents.

- Issue enrollment tokens that work once, and let them expire.
- Store the credentials you issue hashed, never in plain text.
- Put a timeout on the first frame, and close a connection that sends no valid `hello` soon after the upgrade.
  Make that timeout longer than 5 seconds: the agent asks Docker for `packages` before it sends the `hello`.
- Wait for a `stop` reply as long as [stop](#stop) says.
- Use the server name as the retry key of a `spawn`. After a lost reply, send the same spec again. It is safe, and it never makes a second server.
- Remember that a `stopped` or `crashed` server keeps its name until the retention time drops it.
  A `spawn` of that name with the same spec returns the ended server and starts nothing.
  With another spec it is `name_conflict`.
  Pick a fresh name for each new match.
  Or `purge` the ended server first, which frees its name at once.
- To start a server again on the port it had, wait until the first one has ended.
  Until then the port is taken, and the new server ends `failed` with `port_taken`.
- Read `unknown_server` from a `purge` as success.
  The server is gone.
- Fetch the artifacts of an ended server within the retention time.
  When it is dropped, its files go with it.
- Treat an `upload` with no `upload_done` at the next `hello` as unknown.
  Check the store or send `upload` again.
  A PUT of the same file to the same URL is safe to repeat.
- Compare the SHA-256 of `upload_done` with what the store received.
- Purge or spawn again only after the uploads you want are done.
- Treat `log_tail`, `output`, `message` and the names of artifacts as untrusted text.
- Escape them before you show them or log them, and cap their length.
- Apply the same care to what `status` returns, such as player names.

Account links add duties of their own.

- Let a link expire after a few minutes, and let it work once.
- Keep a decision for the agent for 90 seconds after the link expired.
  Otherwise the page says that a box is linked, and the box never learns it.
- Opening the page changes nothing.
  Only an explicit approval by a signed-in person links the box, and the page shows the code and the box.
  Otherwise a stranger could send someone a link for a box of their own.
- Limit the rate of both calls and of code lookups, and the number of open links.
- Store poll secrets hashed, like credentials.
- Treat `hostname` and the other facts of the box as untrusted text.

Registry logins add three more duties.

- Send the logins in every `welcome`.
- Use a token that can pull and nothing else.
  The box owner is root on the box and can read it.
- To rotate, change the token and close the agent's connection.
  The agent reconnects and gets the new one.

A broker should not send a login over plain HTTP outside a test.

A game server writes `log_tail`, `output` and the names of its artifacts.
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

## Changes in 0.8

- `spawn` and the server spec gain the optional member `port`, the UDP port the server must get.
  It counts for the spec.
- New end reasons `port_not_allowed` and `port_taken`, both with `failed`.
- `max_lifetime_secs` takes `0`, which means no end.
- An agent older than 0.8 ignores `port` and picks a port itself, and it refuses a `max_lifetime_secs` of 0 with `bad_request`.
  A broker that needs either looks at the `protocol` of the `hello`.

## Changes in 0.7

- New HTTP calls `POST /link` and `POST /link/poll` with the types `AccountLinkRequest`, `AccountLinkOffer`, `AccountLinkPoll` and `AccountLinkState`.
- `/enroll` and the messages of the WebSocket do not change.
- A broker without the new calls answers 404, and the agent says that it needs a token.

## Changes in 0.6

- New optional member `registry_logins` of `welcome`, a list of the new type `RegistryLogin` with the members `registry`, `username` and `password`.
- An agent older than 0.6 ignores the member and pulls without a login.
  A broker reads `hello.protocol` to know which agent it has.
- The agent of release 0.1.0 speaks 0.6 and reads `"registry_logins": null` as an empty list, and a member left out of a login as empty.
  Later agents speak 0.6 too and refuse such a `welcome`.
  `hello.protocol` does not tell the two apart, so a broker sends a list and all three members.

## Changes in 0.5

- New request `logs` with the members `name` and `lines`, and its reply `logs` with the member `lines`.
- The agent saves a container's whole log as the server log when a server ends.
  The end's `server_state` event comes after that.
- An `unmanaged` server takes `logs` too.
- New request `purge` with the member `name`, and its reply `purge`.
  It deletes an ended server now.
- `spawn` and the server spec gain the optional member `max_lifetime_secs`, 60 to 604800 and 43200 by default.
  It counts for the spec.
  A server that reaches it ends `stopped` with the new reason `lifetime`.
- The agent deletes the file at the package's `config_path` when a server ends.
- At start the agent removes each exited container with its label that no record claims.
- The record format changed, and there is no migration.
  An agent of this version starts with an empty state directory.
- New request `artifacts` with the member `name`, and its reply `artifacts` with the members `artifacts` and `more`.
  It lists the files an ended server left, with their sizes and SHA-256 hashes.
- New request `upload` with the members `name`, `artifact` and `url`, and its reply `upload`.
  It sends one artifact to a URL with HTTP PUT.
- New event `upload_done` with the members `name` and `artifact`, and either `size_bytes` and `sha256` or `error`.
- New error code `unknown_artifact`.

## Changes in 0.4

- A server has one name, which the broker picks. `server_id`, `request_key` and `label` are gone. The name is 1 to 63 characters from `a-z`, `0-9` and `-`, and starts and ends with a letter or digit.
- `spawn` carries `spec` with the members `name`, `package`, `settings` and `config`. `spec.package` replaces `spawn.game`.
- `stop`, `command` and `status` carry `name` where they carried `server_id`.
- A server is `spec` and `status`. The `spawn` reply, the `server_state` event and each entry of `list` and `hello.servers` carry it so. The `spawn` reply holds it as `server`, where it held `server_id`.
- The `spec` lists the settings of the spawn. The agent never sends `config` back.
- The server's `state`, `address`, `port`, `reason`, `message`, `exit_code`, `log_tail` and `container_id` moved into `status`.
- New error code `name_conflict`. `request_key_conflict` is gone.
- A `spawn` of the name of a `failed` server drops that server and starts a new one.
- An `unmanaged` server keeps the name on its container's label when that is a free server name. Otherwise it is `unmanaged.` and 12 characters of the container ID. Its name is taken.
- A `fetching` server carries on after an agent restart when its record holds the `config` and no container of its name exists.
- A game is a package. `spec.package` names a package as `repository:tag`, and an agent no longer reads game definitions from a directory. [Packages](packages.md) describes the contract.
- `hello.games` is gone. `hello.packages` replaces it and lists the package names on the box.
- `spawn` loses the member `files`.
- A `spawn` names a package at the request only by its form. The agent checks the rest in `fetching`.
- A server in `fetching` has no `port`. It gets the port in `starting`.
- New end reasons: `no_definition`, `setting_not_allowed` and `no_free_port`.
- Removed end reasons: `fetch_failed` and `checksum_mismatch`.
- Removed error codes: `unknown_game`, `missing_file`, `file_not_allowed`, `setting_not_allowed` and `no_free_port`. The last two are end reasons now.
- A running server keeps the definition text it started with. After an agent restart the agent handles it by that text.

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
