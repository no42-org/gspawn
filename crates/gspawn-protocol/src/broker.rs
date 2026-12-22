/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::collections::BTreeMap;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ErrorCode, Outcome, ProtocolError, ProtocolVersion, Reply};

/// A message the broker sends to the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BrokerMessage {
    /// The broker accepted the agent's hello.
    Welcome(Welcome),
    /// A request. The agent answers it with a reply carrying the same `id`.
    /// Its own `type` names it.
    #[serde(untagged)]
    Request(Request),
}

/// The broker's answer to an accepted hello.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Welcome {
    /// The protocol version the broker speaks. A 0.1 broker leaves it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ProtocolVersion>,
}

/// One request from the broker. On the wire `id` sits next to the members of `call`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Request {
    /// Picked by the broker. The reply carries the same `id`.
    pub id: u64,
    #[serde(flatten)]
    pub call: Call,
}

/// What a request asks for. The variant is the request's `type`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Call {
    /// Every server the agent knows, whatever its state.
    List,
    /// Start a server. The reply comes at once, progress follows as `server_state` events.
    Spawn(Spawn),
    /// Stop a server. Succeeds for a server that has already ended.
    Stop { server_id: String },
    /// Run one console command on a ready server and return its output.
    Command { server_id: String, command: String },
    /// Read what a ready server reports about itself.
    Status { server_id: String },
}

/// The `type` of each `Call`. Every `Call` wire test goes through `parse`, which keeps this complete.
const CALLS: [&str; 5] = ["list", "spawn", "stop", "command", "status"];

/// The members of a `spawn` request. Debug redacts `config`.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Spawn {
    /// Chosen by the broker. A repeated spawn with the same key and parameters
    /// returns the existing server.
    pub request_key: String,
    /// Free text, such as a match ID. The agent stores and returns it.
    pub label: String,
    /// The name of an installed game definition.
    pub game: String,
    /// The text of the server config file.
    pub config: String,
    /// The files the server needs beyond its image. The agent fetches each one, checks
    /// its SHA-256 and mounts it read-only at `path`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<SpawnFile>,
    /// Startup settings of the game, by name. The game's definition says which exist
    /// and what values each takes. A setting left out takes the game's default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, String>,
}

/// One file a server needs. Debug redacts `url`.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SpawnFile {
    /// Where the game finds the file, relative to the game's content directory.
    pub path: String,
    /// Where the agent downloads it, over HTTP or HTTPS. A secret: it may carry its own
    /// authorisation, so the agent never logs or stores it.
    pub url: String,
    /// The SHA-256 of the file, as 64 lowercase hexadecimal digits.
    pub sha256: String,
}

impl fmt::Debug for SpawnFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpawnFile")
            .field("path", &self.path)
            .field("url", &"<redacted>")
            .field("sha256", &self.sha256)
            .finish()
    }
}

impl fmt::Debug for Spawn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Spawn")
            .field("request_key", &self.request_key)
            .field("label", &self.label)
            .field("game", &self.game)
            .field("config", &"<redacted>")
            .field("files", &self.files)
            .field("settings", &self.settings)
            .finish()
    }
}

/// A text frame from the broker that `BrokerMessage::parse` cannot turn into a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Unreadable {
    /// The frame has an `id`. Send this reply.
    Answer(Reply),
    /// The frame has no usable `id`. Log this reason and drop the frame.
    Drop(String),
}

impl BrokerMessage {
    /// Reads one text frame from the broker.
    /// `Answer` holds the reply to send when the frame has an `id` but cannot be served:
    /// `unknown_request` for a `type` this version does not know,
    /// `bad_request` for a known `type` with a missing, mistyped or out-of-range member.
    /// `Drop` holds a reason to log for a frame with no usable `id`.
    /// Neither ever repeats a value from the frame, except the `type` in an `unknown_request`,
    /// cut to 64 characters and with control characters escaped.
    pub fn parse(text: &str) -> Result<BrokerMessage, Unreadable> {
        let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(text) else {
            return Err(Unreadable::Drop("text that is not a JSON object".into()));
        };
        let kind = frame
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let frame = Value::Object(frame);
        if kind == "welcome" {
            return serde_json::from_value(frame)
                .map(BrokerMessage::Welcome)
                .map_err(|_| Unreadable::Drop("a welcome with a bad member".into()));
        }
        let Some(id) = frame.get("id").and_then(Value::as_u64) else {
            return Err(Unreadable::Drop(
                "a message without an unsigned integer id".into(),
            ));
        };
        let refuse = |code, message| {
            Err(Unreadable::Answer(Reply {
                id,
                outcome: Outcome::Error(ProtocolError { code, message }),
            }))
        };
        if !CALLS.contains(&kind.as_str()) {
            return refuse(
                ErrorCode::UnknownRequest,
                format!("no such request: {}", shown_type(&kind)),
            );
        }
        // serde's errors can quote a value from the frame, so they are not passed on.
        let Ok(call) = serde_json::from_value::<Call>(frame) else {
            return refuse(
                ErrorCode::BadRequest,
                format!("bad {kind} request: a member is missing or has the wrong type"),
            );
        };
        match call.broken_limit() {
            Some(limit) => refuse(
                ErrorCode::BadRequest,
                format!("bad {kind} request: {limit}"),
            ),
            None => Ok(BrokerMessage::Request(Request { id, call })),
        }
    }
}

impl Call {
    /// The first limit a member breaks, stated without the member's value.
    fn broken_limit(&self) -> Option<&'static str> {
        let rules: &[(bool, &'static str)] = match self {
            Call::List => &[],
            Call::Spawn(spawn) => &[
                (
                    visible_ascii(&spawn.request_key, 128),
                    "request_key must be 1 to 128 bytes of visible ASCII",
                ),
                (
                    spawn.label.chars().count() <= 200 && !has_control(&spawn.label),
                    "label must be at most 200 characters without control characters",
                ),
                (
                    (1..=64).contains(&spawn.game.len())
                        && spawn.game.bytes().all(|b| {
                            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                        }),
                    "game must be 1 to 64 characters from a-z, 0-9, - and _",
                ),
                (
                    spawn.config.len() <= 65536 && !spawn.config.contains('\0'),
                    "config must be at most 65536 bytes without NUL",
                ),
                (spawn.files.len() <= 64, "files must name at most 64 files"),
                (
                    spawn
                        .files
                        .iter()
                        .all(|f| (1..=255).contains(&f.path.len()) && !has_control(&f.path)),
                    "a file path must be 1 to 255 bytes without control characters",
                ),
                (
                    spawn.files.iter().all(|f| {
                        (f.url.starts_with("http://") || f.url.starts_with("https://"))
                            && visible_ascii(&f.url, 2048)
                    }),
                    "a file url must start with http:// or https:// and be at most 2048 bytes of visible ASCII",
                ),
                (
                    spawn.files.iter().all(|f| {
                        f.sha256.len() == 64
                            && f.sha256
                                .bytes()
                                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    }),
                    "a file sha256 must be 64 lowercase hexadecimal digits",
                ),
                (
                    spawn.settings.len() <= 32,
                    "settings must name at most 32 settings",
                ),
                (
                    spawn.settings.keys().all(|name| {
                        (1..=64).contains(&name.len())
                            && name
                                .bytes()
                                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
                    }),
                    "a setting name must be 1 to 64 characters from a-z, 0-9 and _",
                ),
                (
                    spawn.settings.values().all(|v| visible_ascii(v, 64)),
                    "a setting value must be 1 to 64 bytes of visible ASCII",
                ),
            ],
            Call::Stop { server_id } | Call::Status { server_id } => {
                &[(visible_ascii(server_id, 64), SERVER_ID_LIMIT)]
            }
            Call::Command { server_id, command } => &[
                (visible_ascii(server_id, 64), SERVER_ID_LIMIT),
                (
                    (1..=1024).contains(&command.len()) && !has_control(command),
                    "command must be 1 to 1024 bytes without control characters",
                ),
            ],
        };
        rules
            .iter()
            .find(|(kept, _)| !kept)
            .map(|(_, limit)| *limit)
    }
}

const SERVER_ID_LIMIT: &str = "server_id must be 1 to 64 bytes of visible ASCII";

/// The first 64 characters of an unknown `type`, with control characters escaped,
/// so the broker's text cannot reach a log or a terminal raw.
fn shown_type(kind: &str) -> String {
    let mut shown = String::new();
    for c in kind.chars().take(64) {
        if c.is_control() {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    shown
}

/// 1 to `max` bytes, each a printable ASCII character other than space.
fn visible_ascii(text: &str, max: usize) -> bool {
    (1..=max).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_graphic())
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{ErrorCode, Outcome, ProtocolError, ProtocolVersion};

    fn assert_wire(msg: BrokerMessage, wire: Value) {
        assert_eq!(serde_json::to_value(&msg).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<BrokerMessage>(wire.clone()).unwrap(),
            msg
        );
        assert_eq!(BrokerMessage::parse(&wire.to_string()).unwrap(), msg);
    }

    fn request(id: u64, call: Call) -> BrokerMessage {
        BrokerMessage::Request(Request { id, call })
    }

    /// The error `parse` answers `frame` with. Panics when it answers nothing.
    fn answer(frame: &Value) -> Reply {
        match BrokerMessage::parse(&frame.to_string()) {
            Err(Unreadable::Answer(reply)) => reply,
            other => panic!("expected an answer to {frame}, got {other:?}"),
        }
    }

    fn assert_answer(frame: &Value, code: ErrorCode) {
        let reply = answer(frame);
        assert_eq!(reply.id, 9, "{frame}");
        let Outcome::Error(error) = reply.outcome else {
            panic!("expected an error for {frame}");
        };
        assert_eq!(error.code, code, "{frame}");
    }

    fn assert_dropped(text: &str) {
        assert!(
            matches!(BrokerMessage::parse(text), Err(Unreadable::Drop(_))),
            "{text}"
        );
    }

    /// A valid spawn with `id` 9 and `members` set on top of it.
    fn spawn_with(members: Value) -> Value {
        let mut frame = json!({"type": "spawn", "id": 9, "request_key": "match-7",
                               "label": "Final", "game": "openarena", "config": "map oa_dm1\n"});
        for (name, value) in members.as_object().unwrap() {
            frame[name] = value.clone();
        }
        frame
    }

    #[test]
    fn welcome_wire_format() {
        assert_wire(
            BrokerMessage::Welcome(Welcome { protocol: None }),
            json!({"type": "welcome"}),
        );
    }

    #[test]
    fn welcome_with_a_version_wire_format() {
        assert_wire(
            BrokerMessage::Welcome(Welcome {
                protocol: Some(ProtocolVersion { major: 0, minor: 2 }),
            }),
            json!({"type": "welcome", "protocol": "0.2"}),
        );
    }

    #[test]
    fn a_welcome_from_a_0_1_broker_still_parses() {
        assert_eq!(
            BrokerMessage::parse(r#"{"type":"welcome"}"#).unwrap(),
            BrokerMessage::Welcome(Welcome { protocol: None })
        );
    }

    #[test]
    fn list_request_wire_format() {
        assert_wire(request(7, Call::List), json!({"type": "list", "id": 7}));
    }

    #[test]
    fn spawn_request_wire_format() {
        let call = Call::Spawn(Spawn {
            request_key: "match-7".into(),
            label: "Final".into(),
            game: "openarena".into(),
            config: "set sv_hostname \"Final\"\nmap oa_dm1\n".into(),
            files: Vec::new(),
            settings: BTreeMap::new(),
        });
        assert_wire(
            request(1, call),
            json!({"type": "spawn", "id": 1, "request_key": "match-7", "label": "Final",
                   "game": "openarena", "config": "set sv_hostname \"Final\"\nmap oa_dm1\n"}),
        );
    }

    #[test]
    fn stop_request_wire_format() {
        let call = Call::Stop {
            server_id: "s-4k2m9x7q1b3z".into(),
        };
        assert_wire(
            request(2, call),
            json!({"type": "stop", "id": 2, "server_id": "s-4k2m9x7q1b3z"}),
        );
    }

    #[test]
    fn command_request_wire_format() {
        let call = Call::Command {
            server_id: "s-4k2m9x7q1b3z".into(),
            command: "map oa_dm2".into(),
        };
        assert_wire(
            request(3, call),
            json!({"type": "command", "id": 3, "server_id": "s-4k2m9x7q1b3z", "command": "map oa_dm2"}),
        );
    }

    #[test]
    fn status_request_wire_format() {
        let call = Call::Status {
            server_id: "s-4k2m9x7q1b3z".into(),
        };
        assert_wire(
            request(4, call),
            json!({"type": "status", "id": 4, "server_id": "s-4k2m9x7q1b3z"}),
        );
    }

    #[test]
    fn a_spawn_in_debug_output_hides_the_config() {
        let spawn = Spawn {
            request_key: "match-7".into(),
            label: "Final".into(),
            game: "openarena".into(),
            config: "set rconpassword s3cret\n".into(),
            files: Vec::new(),
            settings: BTreeMap::new(),
        };
        let shown = format!("{spawn:?}");
        assert!(
            shown.contains("match-7") && !shown.contains("s3cret"),
            "{shown}"
        );
    }

    const SHA: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    fn file(path: &str) -> Value {
        json!({"path": path, "url": "https://files.example/s3cret-token/pak0.pk3", "sha256": SHA})
    }

    #[test]
    fn a_spawn_without_files_parses_as_before() {
        let frame = spawn_with(json!({}));
        let Ok(BrokerMessage::Request(request)) = BrokerMessage::parse(&frame.to_string()) else {
            panic!("expected a request");
        };
        let Call::Spawn(spawn) = &request.call else {
            panic!("expected a spawn");
        };
        assert!(spawn.files.is_empty());
        let sent = serde_json::to_value(BrokerMessage::Request(request)).unwrap();
        assert_eq!(sent.get("files"), None);
    }

    fn parsed_spawn(frame: &Value) -> Spawn {
        match BrokerMessage::parse(&frame.to_string()) {
            Ok(BrokerMessage::Request(Request {
                call: Call::Spawn(spawn),
                ..
            })) => spawn,
            other => panic!("expected a spawn, got {other:?}"),
        }
    }

    #[test]
    fn a_spawn_without_settings_parses_and_serialises_without_the_key() {
        let spawn = parsed_spawn(&spawn_with(json!({})));
        assert!(spawn.settings.is_empty());
        let sent = serde_json::to_value(Call::Spawn(spawn)).unwrap();
        assert_eq!(sent.get("settings"), None);
    }

    #[test]
    fn a_spawn_with_settings_round_trips() {
        let frame = spawn_with(json!({"settings": {"dedicated": "2", "fs_game": "cpma"}}));
        let spawn = parsed_spawn(&frame);
        assert_eq!(spawn.settings["dedicated"], "2");
        assert_eq!(spawn.settings["fs_game"], "cpma");
        let parsed = BrokerMessage::parse(&frame.to_string()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), frame);
    }

    #[test]
    fn spawn_limits_settings() {
        let many = |n: usize| -> Value {
            let settings: serde_json::Map<String, Value> =
                (0..n).map(|i| (format!("s{i}"), json!("1"))).collect();
            spawn_with(json!({"settings": settings}))
        };
        let one = |name: &str, value: &str| spawn_with(json!({"settings": {name: value}}));
        let refused = [
            (many(33), "settings must name at most 32 settings"),
            (one("", "1"), "a setting name must be"),
            (one(&"n".repeat(65), "1"), "a setting name must be"),
            (one("Dedicated", "1"), "a setting name must be"),
            (one("fs-game", "1"), "a setting name must be"),
            (one("fs game", "1"), "a setting name must be"),
            (one("fs_game", ""), "a setting value must be"),
            (one("fs_game", &"v".repeat(65)), "a setting value must be"),
            (one("fs_game", "a b"), "a setting value must be"),
            (one("fs_game", "a\nb"), "a setting value must be"),
        ];
        for (frame, text) in &refused {
            assert_answer(frame, ErrorCode::BadRequest);
            let shown = format!("{:?}", answer(frame));
            assert!(shown.contains(text), "{shown}");
        }
        let accepted = [
            many(32),
            one(&"n".repeat(64), &"v".repeat(64)),
            one("fs_game_2", "+quit"),
        ];
        for frame in &accepted {
            let result = BrokerMessage::parse(&frame.to_string());
            assert!(result.is_ok(), "{result:?}");
        }
    }

    #[test]
    fn a_spawn_with_files_round_trips() {
        let frame = spawn_with(json!({"files": [file("baseq3/pak0.pk3")]}));
        let parsed = BrokerMessage::parse(&frame.to_string()).unwrap();
        let BrokerMessage::Request(Request {
            call: Call::Spawn(spawn),
            ..
        }) = &parsed
        else {
            panic!("expected a spawn");
        };
        assert_eq!(
            spawn.files,
            [SpawnFile {
                path: "baseq3/pak0.pk3".into(),
                url: "https://files.example/s3cret-token/pak0.pk3".into(),
                sha256: SHA.into(),
            }]
        );
        assert_eq!(serde_json::to_value(&parsed).unwrap(), frame);
    }

    #[test]
    fn debug_of_a_spawn_never_shows_a_url() {
        let frame = spawn_with(json!({"files": [file("baseq3/pak0.pk3")]}));
        let parsed = BrokerMessage::parse(&frame.to_string()).unwrap();
        let shown = format!("{parsed:?}");
        assert!(shown.contains("baseq3/pak0.pk3"), "{shown}");
        assert!(
            !shown.contains("files.example") && !shown.contains("s3cret"),
            "{shown}"
        );
    }

    #[test]
    fn parse_refuses_each_out_of_range_file_member() {
        let with = |member: &str, value: Value| {
            let mut entry = file("baseq3/pak0.pk3");
            entry[member] = value;
            spawn_with(json!({"files": [entry]}))
        };
        let refused = [
            spawn_with(json!({"files": vec![file("baseq3/pak0.pk3"); 65]})),
            with("path", json!("")),
            with("path", json!("p".repeat(256))),
            with("path", json!("baseq3/pak0\n.pk3")),
            with("url", json!(format!("https://{}", "u".repeat(2041)))),
            with("url", json!("ftp://files.example/pak0.pk3")),
            with("url", json!("https://files.example/pak 0.pk3")),
            with("sha256", json!(&SHA[1..])),
            with("sha256", json!(SHA.to_uppercase())),
        ];
        for frame in &refused {
            assert_answer(frame, ErrorCode::BadRequest);
            let shown = format!("{:?}", answer(frame));
            assert!(!shown.contains("files.example"), "{shown}");
        }
        let accepted = [
            spawn_with(json!({"files": vec![file("baseq3/pak0.pk3"); 64]})),
            with("path", json!("p".repeat(255))),
            with("url", json!(format!("http://{}", "u".repeat(2041)))),
        ];
        for frame in &accepted {
            let result = BrokerMessage::parse(&frame.to_string());
            assert!(result.is_ok(), "{result:?}");
        }
    }

    #[test]
    fn parse_answers_an_unknown_type_with_unknown_request() {
        let reply = answer(&json!({"type": "teleport", "id": 9}));
        assert_eq!(
            reply,
            Reply {
                id: 9,
                outcome: Outcome::Error(ProtocolError {
                    code: ErrorCode::UnknownRequest,
                    message: "no such request: teleport".into(),
                }),
            }
        );
    }

    #[test]
    fn an_unknown_type_is_echoed_capped_and_escaped() {
        let kind = format!("tele\u{1b}[2J\n{}", "p".repeat(100));
        let Outcome::Error(error) = answer(&json!({"type": kind, "id": 9})).outcome else {
            panic!("expected an error");
        };
        assert!(
            error.message.starts_with("no such request: tele"),
            "{}",
            error.message
        );
        assert!(
            !error.message.chars().any(char::is_control),
            "{:?}",
            error.message
        );
        let shown = error.message.trim_start_matches("no such request: ");
        assert!(shown.chars().filter(|c| *c == 'p').count() < 64, "{shown}");
    }

    #[test]
    fn parse_answers_a_known_type_with_a_bad_body_with_bad_request() {
        assert_answer(&json!({"type": "stop", "id": 9}), ErrorCode::BadRequest);
        assert_answer(
            &json!({"type": "stop", "id": 9, "server_id": 7}),
            ErrorCode::BadRequest,
        );
    }

    #[test]
    fn parse_never_repeats_a_value_from_the_frame() {
        let config = "s3cret".repeat(70000 / "s3cret".len() + 1);
        let frame = spawn_with(json!({"config": config}));
        assert_answer(&frame, ErrorCode::BadRequest);
        let shown = format!("{:?}", answer(&frame));
        assert!(!shown.contains("s3cret"), "{shown}");

        for text in [
            r#"{"type":"spawn","config":"s3cret"}"#.to_string(),
            r#"{"type":"spawn","id":"s3cret"}"#.to_string(),
            "s3cret".to_string(),
            format!(r#"{{"type":"spawn","id":1,"config":"{}"#, "s3cret"),
        ] {
            let Err(Unreadable::Drop(reason)) = BrokerMessage::parse(&text) else {
                panic!("expected a drop for {text}");
            };
            assert!(!reason.contains("s3cret"), "{reason}");
        }
    }

    #[test]
    fn parse_refuses_each_out_of_range_member() {
        let refused = [
            spawn_with(json!({"request_key": ""})),
            spawn_with(json!({"request_key": "k".repeat(129)})),
            spawn_with(json!({"request_key": "match 7"})),
            spawn_with(json!({"request_key": "match-ä"})),
            spawn_with(json!({"label": "é".repeat(201)})),
            spawn_with(json!({"label": "Final\n"})),
            spawn_with(json!({"game": ""})),
            spawn_with(json!({"game": "g".repeat(65)})),
            spawn_with(json!({"game": "OpenArena"})),
            spawn_with(json!({"game": "open.arena"})),
            spawn_with(json!({"config": "c".repeat(65537)})),
            spawn_with(json!({"config": "map oa_dm1\u{0}"})),
            json!({"type": "stop", "id": 9, "server_id": ""}),
            json!({"type": "stop", "id": 9, "server_id": "s".repeat(65)}),
            json!({"type": "status", "id": 9, "server_id": "s 1"}),
            json!({"type": "command", "id": 9, "server_id": "s-1", "command": ""}),
            json!({"type": "command", "id": 9, "server_id": "s-1", "command": "c".repeat(1025)}),
            json!({"type": "command", "id": 9, "server_id": "s-1", "command": "map\noa_dm2"}),
        ];
        for frame in &refused {
            assert_answer(frame, ErrorCode::BadRequest);
        }

        // Each limit is inclusive.
        let accepted = [
            spawn_with(
                json!({"request_key": "k".repeat(128), "label": "é".repeat(200),
                              "game": format!("{}-_09", "g".repeat(60)),
                              "config": "c".repeat(65536)}),
            ),
            spawn_with(json!({"label": "", "config": ""})),
            json!({"type": "stop", "id": 9, "server_id": "s".repeat(64)}),
            json!({"type": "command", "id": 9, "server_id": "s-1", "command": "c".repeat(1024)}),
        ];
        for frame in &accepted {
            let result = BrokerMessage::parse(&frame.to_string());
            assert!(result.is_ok(), "{result:?}");
        }
    }

    #[test]
    fn parse_drops_a_frame_without_an_id() {
        assert_dropped(r#"{"type":"list"}"#);
        assert_dropped(r#"{"type":"list","id":-1}"#);
        assert_dropped(r#"{"type":"list","id":"7"}"#);
        assert_dropped(r#"{"type":"teleport"}"#);
    }

    #[test]
    fn parse_drops_text_that_is_not_json() {
        assert_dropped("not json");
        assert_dropped("[1, 2]");
        assert_dropped(r#""list""#);
    }
}
