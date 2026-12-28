/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

use std::collections::BTreeMap;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    ErrorCode, Outcome, ProtocolError, ProtocolVersion, Reply, ServerSpec, is_package_name,
    is_server_name, is_server_ref,
};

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
    /// The registry logins the agent uses to pull images. Left out on the wire when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registry_logins: Vec<RegistryLogin>,
}

/// A login for one registry host, as `docker login` would take it.
/// The agent uses a login only when no member is empty.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RegistryLogin {
    /// The registry host, with a port when it has one: `registry.example.org:5000`.
    pub registry: String,
    /// The user name, as `docker login` takes it.
    pub username: String,
    /// The password, as `docker login` takes it. A registry token goes here.
    pub password: String,
}

/// Debug redacts `password`.
impl fmt::Debug for RegistryLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryLogin")
            .field("registry", &self.registry)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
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
    /// Start a server under the name of its spec. The reply comes at once, progress follows
    /// as `server_state` events. A repeated spawn of a name with the same spec returns the
    /// server it made.
    Spawn { spec: Spawn },
    /// Stop a server. Succeeds for a server that has already ended.
    Stop { name: String },
    /// Delete an ended server now, with its container, its files and its place in the list.
    /// Sends no event. A server that has not ended answers `not_ready`.
    Purge { name: String },
    /// Run one console command on a ready server and return its output.
    Command { name: String, command: String },
    /// Read what a ready server reports about itself.
    Status { name: String },
    /// The newest lines of a server's log, in any state.
    /// While the server has a container they come from Docker, afterwards from the
    /// server log the agent saved when it ended.
    /// A server with neither, such as one in `fetching`, answers with an empty list.
    Logs {
        name: String,
        /// How many lines to return, 1 to 1000. Left out, 50.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<u32>,
    },
    /// The files an ended server left: what its package's globs match, and its server log.
    /// A server that has not ended answers `not_ready`.
    Artifacts { name: String },
    /// Send one artifact of an ended server to `url` with HTTP PUT. The reply comes at once,
    /// the outcome follows as one `upload_done` event.
    Upload {
        name: String,
        /// A name the `artifacts` listing returns now.
        artifact: String,
        url: UploadUrl,
    },
}

/// Where an upload goes: an `http` or `https` URL. Whatever grants access to the store is in it.
// The URL is a secret, so Debug prints `UploadUrl(..)` and nothing of it.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct UploadUrl(String);

impl UploadUrl {
    pub fn new(url: impl Into<String>) -> UploadUrl {
        UploadUrl(url.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for UploadUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UploadUrl(..)")
    }
}

/// The `type` of each `Call`. Every `Call` wire test goes through `parse`, which keeps this complete.
const CALLS: [&str; 9] = [
    "list",
    "spawn",
    "stop",
    "purge",
    "command",
    "status",
    "logs",
    "artifacts",
    "upload",
];

/// What a `spawn` asks for: the server's spec and the text of its config file.
/// Debug redacts `config`.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Spawn {
    /// The server's name, picked by the broker. Unique on one agent.
    pub name: String,
    /// The package to run, as `repository:tag`.
    pub package: String,
    /// Startup settings of the game, by name. The game's definition says which exist
    /// and what values each takes. A setting left out takes the game's default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, String>,
    /// The text of the server config file. Never sent back.
    pub config: String,
    /// The longest the server lives, in seconds from the spawn, 60 to 604800.
    /// Then the agent stops it, and it ends `stopped` with the reason `lifetime`.
    /// Left out, 43200 (12 hours). 0 means no end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lifetime_secs: Option<u32>,
    /// The UDP game port, 1 to 65535. Left out, the agent picks one from the package's range.
    /// A port that is outside the range or taken ends the server as `failed`. The agent never
    /// picks another one in its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// The lifetime of a server whose spawn names none: 12 hours.
pub const DEFAULT_MAX_LIFETIME_SECS: u32 = 43_200;

impl Spawn {
    /// The spec without the config text, as the agent reports the server.
    /// It always holds a lifetime: the default when the spawn names none.
    pub fn spec(&self) -> ServerSpec {
        ServerSpec {
            name: self.name.clone(),
            package: self.package.clone(),
            settings: self.settings.clone(),
            max_lifetime_secs: Some(self.lifetime_secs()),
            port: self.port,
        }
    }

    /// The longest the server lives, in seconds from the spawn: `max_lifetime_secs`, or
    /// `DEFAULT_MAX_LIFETIME_SECS` when the spawn names none. 0 means no end.
    pub fn lifetime_secs(&self) -> u32 {
        self.max_lifetime_secs.unwrap_or(DEFAULT_MAX_LIFETIME_SECS)
    }
}

impl fmt::Debug for Spawn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Spawn")
            .field("name", &self.name)
            .field("package", &self.package)
            .field("settings", &self.settings)
            .field("config", &"<redacted>")
            .field("max_lifetime_secs", &self.max_lifetime_secs)
            .field("port", &self.port)
            .finish()
    }
}

/// A text frame from the broker that `BrokerMessage::parse` cannot turn into a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Unreadable {
    /// The frame has an `id`. Send this reply.
    /// Boxed, because a reply can carry a whole server and the frame is rarely unreadable.
    Answer(Box<Reply>),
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
            Err(Unreadable::Answer(Box::new(Reply {
                id,
                outcome: Outcome::Error(ProtocolError { code, message }),
            })))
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
            Call::Spawn { spec: spawn } => &[
                (
                    is_server_name(&spawn.name),
                    "name must be 1 to 63 characters from a-z, 0-9 and -, \
                     and start and end with a letter or digit",
                ),
                (
                    is_package_name(&spawn.package),
                    "package must be a package name, as repository:tag",
                ),
                (
                    spawn.config.len() <= 65536 && !spawn.config.contains('\0'),
                    "config must be at most 65536 bytes without NUL",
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
                (
                    (spawn.max_lifetime_secs)
                        .is_none_or(|secs| secs == 0 || (60..=604_800).contains(&secs)),
                    "max_lifetime_secs must be 0 or 60 to 604800",
                ),
                (spawn.port != Some(0), "port must be 1 to 65535"),
            ],
            Call::Stop { name }
            | Call::Purge { name }
            | Call::Status { name }
            | Call::Artifacts { name } => &[(is_server_ref(name), NAME_LIMIT)],
            Call::Command { name, command } => &[
                (is_server_ref(name), NAME_LIMIT),
                (
                    (1..=1024).contains(&command.len()) && !has_control(command),
                    "command must be 1 to 1024 bytes without control characters",
                ),
            ],
            Call::Upload {
                name,
                artifact,
                url,
            } => &[
                (is_server_ref(name), NAME_LIMIT),
                (
                    (1..=255).contains(&artifact.len()) && !has_control(artifact),
                    "artifact must be 1 to 255 bytes without control characters",
                ),
                (is_upload_url(url.as_str()), URL_LIMIT),
            ],
            Call::Logs { name, lines } => &[
                (is_server_ref(name), NAME_LIMIT),
                (
                    lines.is_none_or(|n| (1..=1000).contains(&n)),
                    "lines must be 1 to 1000",
                ),
            ],
        };
        rules
            .iter()
            .find(|(kept, _)| !kept)
            .map(|(_, limit)| *limit)
    }
}

const NAME_LIMIT: &str = "name must be a server name";
const URL_LIMIT: &str =
    "url must start with http:// or https:// and be at most 2048 bytes without control characters";

/// A URL the agent may try to parse for an upload. The agent parses it fully.
fn is_upload_url(url: &str) -> bool {
    url.len() <= 2048
        && !has_control(url)
        && (url.starts_with("http://") || url.starts_with("https://"))
}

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
    use crate::{ErrorCode, Outcome, PROTOCOL_VERSION, ProtocolError, ProtocolVersion, ServerSpec};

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
            Err(Unreadable::Answer(reply)) => *reply,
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

    /// A valid spawn with `id` 9 and `members` of its spec set on top of it.
    fn spawn_with(members: Value) -> Value {
        let mut frame = json!({"type": "spawn", "id": 9, "spec": {"name": "match-7",
                               "package": "openarena:1", "config": "map oa_dm1\n"}});
        for (name, value) in members.as_object().unwrap() {
            frame["spec"][name] = value.clone();
        }
        frame
    }

    #[test]
    fn welcome_wire_format() {
        assert_wire(
            BrokerMessage::Welcome(Welcome {
                protocol: None,
                registry_logins: vec![],
            }),
            json!({"type": "welcome"}),
        );
    }

    #[test]
    fn welcome_with_a_version_wire_format() {
        assert_wire(
            BrokerMessage::Welcome(Welcome {
                protocol: Some(ProtocolVersion { major: 0, minor: 2 }),
                registry_logins: vec![],
            }),
            json!({"type": "welcome", "protocol": "0.2"}),
        );
    }

    #[test]
    fn welcome_with_logins_wire_format() {
        assert_wire(
            BrokerMessage::Welcome(Welcome {
                protocol: Some(PROTOCOL_VERSION),
                registry_logins: vec![RegistryLogin {
                    registry: "registry.example.org".into(),
                    username: "pull".into(),
                    password: "s3cret".into(),
                }],
            }),
            json!({"type": "welcome", "protocol": "0.7", "registry_logins": [
                {"registry": "registry.example.org", "username": "pull", "password": "s3cret"}
            ]}),
        );
    }

    #[test]
    fn a_welcome_with_17_logins_and_a_long_text_is_read() {
        let login =
            json!({"registry": "r.example.org", "username": "u", "password": "p".repeat(5000)});
        let frame = json!({"type": "welcome", "registry_logins": vec![login; 17]}).to_string();
        let Ok(BrokerMessage::Welcome(welcome)) = BrokerMessage::parse(&frame) else {
            panic!("not read as a welcome");
        };
        assert_eq!(welcome.registry_logins.len(), 17);
    }

    #[test]
    fn null_logins_make_a_bad_welcome() {
        assert_eq!(
            BrokerMessage::parse(r#"{"type":"welcome","registry_logins":null}"#),
            Err(Unreadable::Drop("a welcome with a bad member".into()))
        );
    }

    #[test]
    fn a_login_without_a_member_makes_a_bad_welcome() {
        for missing in ["registry", "username", "password"] {
            let mut login = json!({"registry": "r.example.org", "username": "u", "password": "p"});
            login.as_object_mut().unwrap().remove(missing);
            let frame = json!({"type": "welcome", "registry_logins": [login]});
            assert_eq!(
                BrokerMessage::parse(&frame.to_string()),
                Err(Unreadable::Drop("a welcome with a bad member".into())),
                "{missing}"
            );
        }
    }

    #[test]
    fn a_login_member_of_the_wrong_type_makes_a_bad_welcome() {
        let frame = json!({"type": "welcome", "registry_logins": [
            {"registry": "r.example.org", "username": "u", "password": 7319}
        ]});
        assert_eq!(
            BrokerMessage::parse(&frame.to_string()),
            Err(Unreadable::Drop("a welcome with a bad member".into()))
        );
    }

    #[test]
    fn debug_of_a_welcome_hides_the_password() {
        let welcome = Welcome {
            protocol: None,
            registry_logins: vec![RegistryLogin {
                registry: "registry.example.org".into(),
                username: "pull".into(),
                password: "marker-password".into(),
            }],
        };
        let debug = format!("{welcome:?}");
        assert!(!debug.contains("marker-password"), "{debug}");
        assert!(debug.contains("registry.example.org"), "{debug}");
    }

    #[test]
    fn a_welcome_from_a_0_1_broker_still_parses() {
        assert_eq!(
            BrokerMessage::parse(r#"{"type":"welcome"}"#).unwrap(),
            BrokerMessage::Welcome(Welcome {
                protocol: None,
                registry_logins: vec![]
            })
        );
    }

    #[test]
    fn list_request_wire_format() {
        assert_wire(request(7, Call::List), json!({"type": "list", "id": 7}));
    }

    #[test]
    fn spawn_request_wire_format() {
        let call = Call::Spawn {
            spec: Spawn {
                name: "match-7".into(),
                package: "openarena:1".into(),
                settings: BTreeMap::new(),
                config: "set sv_hostname \"Final\"\nmap oa_dm1\n".into(),
                max_lifetime_secs: None,
                port: None,
            },
        };
        assert_wire(
            request(1, call),
            json!({"type": "spawn", "id": 1, "spec": {"name": "match-7", "package": "openarena:1",
                   "config": "set sv_hostname \"Final\"\nmap oa_dm1\n"}}),
        );
    }

    #[test]
    fn stop_request_wire_format() {
        let call = Call::Stop {
            name: "match-7".into(),
        };
        assert_wire(
            request(2, call),
            json!({"type": "stop", "id": 2, "name": "match-7"}),
        );
    }

    #[test]
    fn command_request_wire_format() {
        let call = Call::Command {
            name: "match-7".into(),
            command: "map oa_dm2".into(),
        };
        assert_wire(
            request(3, call),
            json!({"type": "command", "id": 3, "name": "match-7", "command": "map oa_dm2"}),
        );
    }

    #[test]
    fn status_request_wire_format() {
        let call = Call::Status {
            name: "match-7".into(),
        };
        assert_wire(
            request(4, call),
            json!({"type": "status", "id": 4, "name": "match-7"}),
        );
    }

    #[test]
    fn logs_request_wire_format() {
        let call = Call::Logs {
            name: "duel-1".into(),
            lines: None,
        };
        assert_wire(
            request(1, call),
            json!({"type": "logs", "id": 1, "name": "duel-1"}),
        );
        let call = Call::Logs {
            name: "duel-1".into(),
            lines: Some(200),
        };
        assert_wire(
            request(1, call),
            json!({"type": "logs", "id": 1, "name": "duel-1", "lines": 200}),
        );
    }

    #[test]
    fn artifacts_request_wire_format() {
        let call = Call::Artifacts {
            name: "duel-1".into(),
        };
        assert_wire(
            request(1, call),
            json!({"type": "artifacts", "id": 1, "name": "duel-1"}),
        );
    }

    #[test]
    fn artifacts_takes_a_server_name() {
        let reply = answer(&json!({"type": "artifacts", "id": 9, "name": "s/1"}));
        assert_eq!(
            reply.outcome,
            Outcome::Error(ProtocolError {
                code: ErrorCode::BadRequest,
                message: format!("bad artifacts request: {NAME_LIMIT}"),
            })
        );
        let frame = json!({"type": "artifacts", "id": 9, "name": "unmanaged.0123456789ab"});
        assert!(BrokerMessage::parse(&frame.to_string()).is_ok());
    }

    /// An upload of `baseoa/games.log` of `duel-1` to `url`, as a frame with the `id` 9.
    fn upload_with(url: &str) -> Value {
        json!({"type": "upload", "id": 9, "name": "duel-1", "artifact": "baseoa/games.log",
               "url": url})
    }

    #[test]
    fn upload_request_wire_format() {
        let call = Call::Upload {
            name: "duel-1".into(),
            artifact: "baseoa/games.log".into(),
            url: UploadUrl::new("https://store.example.org/put/abc"),
        };
        assert_wire(
            request(1, call),
            json!({"type": "upload", "id": 1, "name": "duel-1", "artifact": "baseoa/games.log",
                   "url": "https://store.example.org/put/abc"}),
        );
        assert!(CALLS.contains(&"upload"));
    }

    #[test]
    fn an_upload_in_debug_output_hides_the_url() {
        let url = "https://marker-host.example.org/marker-path?sig=marker-query";
        let call = Call::Upload {
            name: "duel-1".into(),
            artifact: "baseoa/games.log".into(),
            url: UploadUrl::new(url),
        };
        let shown = format!("{call:?}");
        assert!(shown.contains("UploadUrl(..)"), "{shown}");
        for marker in ["marker-host", "marker-path", "marker-query"] {
            assert!(!shown.contains(marker), "{shown}");
        }
        assert_eq!(UploadUrl::new(url).as_str(), url);
    }

    #[test]
    fn upload_limits_the_url_without_repeating_it() {
        let long = format!("https://store.example.org/{}", "u".repeat(2049 - 26));
        assert_eq!(long.len(), 2049);
        let refused = [
            long.clone(),
            "https://store.example.org/a\nb".to_string(),
            "https://store.example.org/a\u{7f}b".to_string(),
            "ftp://x".to_string(),
            "store.example.org/x".to_string(),
        ];
        for url in &refused {
            let reply = answer(&upload_with(url));
            assert_eq!(
                reply.outcome,
                Outcome::Error(ProtocolError {
                    code: ErrorCode::BadRequest,
                    message: format!("bad upload request: {URL_LIMIT}"),
                }),
                "{url:?}"
            );
        }
        for url in [
            &long[..2048],
            "http://store.example.org/x",
            "https://store.example.org/put/abc?sig=1",
        ] {
            let parsed = BrokerMessage::parse(&upload_with(url).to_string());
            assert!(parsed.is_ok(), "{url}");
        }
    }

    #[test]
    fn upload_limits_the_artifact_and_the_name() {
        let with = |artifact: &str| {
            let mut frame = upload_with("https://store.example.org/x");
            frame["artifact"] = json!(artifact);
            frame
        };
        let long = "a".repeat(256);
        for artifact in ["", &long, "games\n.log", "games\u{1b}.log"] {
            let reply = answer(&with(artifact));
            assert_eq!(
                reply.outcome,
                Outcome::Error(ProtocolError {
                    code: ErrorCode::BadRequest,
                    message: "bad upload request: artifact must be 1 to 255 bytes \
                              without control characters"
                        .into(),
                }),
                "{artifact:?}"
            );
        }
        for artifact in [&long[..255], "server.log", "baseoa/games.log"] {
            let parsed = BrokerMessage::parse(&with(artifact).to_string());
            assert!(parsed.is_ok(), "{artifact}");
        }
        let mut frame = with("server.log");
        frame["name"] = json!("s/1");
        assert_answer(&frame, ErrorCode::BadRequest);
    }

    #[test]
    fn purge_request_wire_format() {
        let call = Call::Purge {
            name: "duel-1".into(),
        };
        assert_wire(
            request(1, call),
            json!({"type": "purge", "id": 1, "name": "duel-1"}),
        );
    }

    #[test]
    fn logs_limits_lines_and_name() {
        for lines in [0, 1001] {
            let reply = answer(&json!({"type": "logs", "id": 9, "name": "duel-1", "lines": lines}));
            assert_eq!(
                reply.outcome,
                Outcome::Error(ProtocolError {
                    code: ErrorCode::BadRequest,
                    message: "bad logs request: lines must be 1 to 1000".into(),
                }),
                "{lines}"
            );
        }
        for lines in [1, 1000] {
            let frame = json!({"type": "logs", "id": 9, "name": "duel-1", "lines": lines});
            assert!(BrokerMessage::parse(&frame.to_string()).is_ok(), "{lines}");
        }
        let reply = answer(&json!({"type": "logs", "id": 9, "name": "s/1"}));
        assert_eq!(
            reply.outcome,
            Outcome::Error(ProtocolError {
                code: ErrorCode::BadRequest,
                message: format!("bad logs request: {NAME_LIMIT}"),
            })
        );
    }

    #[test]
    fn a_spawn_carries_a_spec() {
        let frame = json!({"type": "spawn", "id": 7, "spec": {
            "name": "match-1", "package": "arena:1", "config": "map q3dm17\n",
            "settings": {"dedicated": "1"}}});
        let Ok(BrokerMessage::Request(Request {
            id: 7,
            call: Call::Spawn { spec },
        })) = BrokerMessage::parse(&frame.to_string())
        else {
            panic!("expected a spawn")
        };
        assert_eq!(
            spec.spec(),
            ServerSpec {
                name: "match-1".into(),
                package: "arena:1".into(),
                settings: BTreeMap::from([("dedicated".into(), "1".into())]),
                max_lifetime_secs: Some(43200),
                port: None,
            }
        );
        assert!(!format!("{spec:?}").contains("q3dm17"));
    }

    #[test]
    fn a_bad_name_is_refused_without_repeating_it() {
        let long = "a".repeat(64);
        for name in ["", "..", "a/b", "-a", "a-", "A", &long] {
            let frame = json!({"type": "spawn", "id": 1, "spec": {
                "name": name, "package": "arena:1", "config": ""}});
            let Err(Unreadable::Answer(reply)) = BrokerMessage::parse(&frame.to_string()) else {
                panic!("{name}")
            };
            let Outcome::Error(e) = reply.outcome else {
                panic!("{name}")
            };
            assert_eq!(e.code, ErrorCode::BadRequest);
            assert_eq!(
                e.message,
                "bad spawn request: name must be 1 to 63 characters \
                 from a-z, 0-9 and -, and start and end with a letter or digit"
            );
        }
    }

    #[test]
    fn stop_purge_command_and_status_take_a_name() {
        for (kind, extra) in [
            ("stop", json!({})),
            ("purge", json!({})),
            ("status", json!({})),
            ("command", json!({"command": "status"})),
        ] {
            for (name, ok) in [
                ("match-1", true),
                ("unmanaged.0123456789ab", true),
                ("s/1", false),
                ("", false),
            ] {
                let mut frame = json!({"type": kind, "id": 1, "name": name});
                let frame_members = frame.as_object_mut().unwrap();
                frame_members.extend(extra.as_object().unwrap().clone());
                let parsed = BrokerMessage::parse(&frame.to_string());
                assert_eq!(parsed.is_ok(), ok, "{kind} {name}");
            }
        }
        let old = json!({"type": "stop", "id": 1, "server_id": "s-abc"});
        assert!(BrokerMessage::parse(&old.to_string()).is_err());
    }

    #[test]
    fn a_bad_name_to_address_is_refused_with_its_rule() {
        let reply = answer(&json!({"type": "stop", "id": 9, "name": "s/1"}));
        let Outcome::Error(error) = reply.outcome else {
            panic!("expected an error");
        };
        assert_eq!(
            error.message,
            "bad stop request: name must be a server name"
        );
    }

    #[test]
    fn a_spawn_in_debug_output_hides_the_config() {
        let spawn = Spawn {
            name: "match-7".into(),
            package: "openarena:1".into(),
            settings: BTreeMap::new(),
            config: "set rconpassword s3cret\n".into(),
            max_lifetime_secs: None,
            port: None,
        };
        let shown = format!("{spawn:?}");
        assert!(
            shown.contains("match-7") && shown.contains("<redacted>") && !shown.contains("s3cret"),
            "{shown}"
        );
    }

    fn parsed_spawn(frame: &Value) -> Spawn {
        match BrokerMessage::parse(&frame.to_string()) {
            Ok(BrokerMessage::Request(Request {
                call: Call::Spawn { spec },
                ..
            })) => spec,
            other => panic!("expected a spawn, got {other:?}"),
        }
    }

    #[test]
    fn a_spawn_without_settings_parses_and_serialises_without_the_key() {
        let spawn = parsed_spawn(&spawn_with(json!({})));
        assert!(spawn.settings.is_empty());
        let sent = serde_json::to_value(Call::Spawn { spec: spawn }).unwrap();
        assert_eq!(sent["spec"].get("settings"), None);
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
    fn a_spawn_without_a_lifetime_gets_the_default_in_its_spec() {
        let spawn = parsed_spawn(&spawn_with(json!({})));
        assert_eq!(spawn.max_lifetime_secs, None);
        assert_eq!(spawn.spec().max_lifetime_secs, Some(43200));
        assert_eq!(spawn.lifetime_secs(), 43200);
        assert_eq!(DEFAULT_MAX_LIFETIME_SECS, 43200);
        let spawn = parsed_spawn(&spawn_with(json!({"max_lifetime_secs": 3600})));
        assert_eq!(spawn.spec().max_lifetime_secs, Some(3600));
    }

    #[test]
    fn a_spawn_without_an_end_keeps_the_zero_in_its_spec() {
        let spawn = parsed_spawn(&spawn_with(json!({"max_lifetime_secs": 0})));
        assert_eq!(spawn.lifetime_secs(), 0);
        assert_eq!(spawn.spec().max_lifetime_secs, Some(0));
    }

    #[test]
    fn a_spawn_can_name_the_port() {
        let frame = spawn_with(json!({"port": 27965}));
        let spawn = parsed_spawn(&frame);
        assert_eq!(spawn.port, Some(27965));
        assert_eq!(spawn.spec().port, Some(27965));
        assert_eq!(serde_json::to_value(&spawn).unwrap(), frame["spec"]);

        let spawn = parsed_spawn(&spawn_with(json!({})));
        assert_eq!(spawn.port, None);
        for value in [
            serde_json::to_value(&spawn).unwrap(),
            serde_json::to_value(spawn.spec()).unwrap(),
        ] {
            assert_eq!(value.get("port"), None);
        }
    }

    #[test]
    fn spawn_refuses_port_0() {
        assert_eq!(
            answer(&spawn_with(json!({"port": 0}))).outcome,
            Outcome::Error(ProtocolError {
                code: ErrorCode::BadRequest,
                message: "bad spawn request: port must be 1 to 65535".into(),
            })
        );
    }

    #[test]
    fn spawn_limits_the_lifetime() {
        for secs in [1, 59, 604801] {
            let reply = answer(&spawn_with(json!({"max_lifetime_secs": secs})));
            assert_eq!(
                reply.outcome,
                Outcome::Error(ProtocolError {
                    code: ErrorCode::BadRequest,
                    message: "bad spawn request: max_lifetime_secs must be 0 or 60 to 604800"
                        .into(),
                }),
                "{secs}"
            );
        }
        for secs in [0, 60, 604800] {
            let spawn = parsed_spawn(&spawn_with(json!({"max_lifetime_secs": secs})));
            assert_eq!(spawn.max_lifetime_secs, Some(secs));
        }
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
            &json!({"type": "stop", "id": 9, "name": 7}),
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
            r#"{"type":"spawn","spec":{"config":"s3cret"}}"#.to_string(),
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
            spawn_with(json!({"name": ""})),
            spawn_with(json!({"name": "n".repeat(64)})),
            spawn_with(json!({"name": "match 7"})),
            spawn_with(json!({"name": "unmanaged.0123"})),
            spawn_with(json!({"package": ""})),
            spawn_with(json!({"package": "g".repeat(65)})),
            spawn_with(json!({"package": "OpenArena"})),
            spawn_with(json!({"package": "open.arena"})),
            spawn_with(json!({"package": "games/arena:1"})),
            spawn_with(json!({"package": "openarena"})),
            spawn_with(json!({"package": format!("{}:1", "g".repeat(65))})),
            spawn_with(json!({"config": "c".repeat(65537)})),
            spawn_with(json!({"config": "map oa_dm1\u{0}"})),
            json!({"type": "stop", "id": 9, "name": ""}),
            json!({"type": "stop", "id": 9, "name": "s".repeat(64)}),
            json!({"type": "status", "id": 9, "name": "s 1"}),
            json!({"type": "command", "id": 9, "name": "s-1", "command": ""}),
            json!({"type": "command", "id": 9, "name": "s-1", "command": "c".repeat(1025)}),
            json!({"type": "command", "id": 9, "name": "s-1", "command": "map\noa_dm2"}),
        ];
        for frame in &refused {
            assert_answer(frame, ErrorCode::BadRequest);
        }

        // Each limit is inclusive.
        let accepted = [
            spawn_with(json!({"name": "n".repeat(63),
                              "package": format!("{}-_09:{}", "g".repeat(60), "t".repeat(64)),
                              "config": "c".repeat(65536)})),
            spawn_with(json!({"config": ""})),
            spawn_with(json!({"package": "arena:1"})),
            json!({"type": "stop", "id": 9, "name": "s".repeat(63)}),
            json!({"type": "command", "id": 9, "name": "s-1", "command": "c".repeat(1024)}),
        ];
        for frame in &accepted {
            let result = BrokerMessage::parse(&frame.to_string());
            assert!(result.is_ok(), "{result:?}");
        }
    }

    #[test]
    fn a_plain_game_name_is_refused() {
        let reply = answer(&spawn_with(json!({"package": "openarena"})));
        let Outcome::Error(error) = reply.outcome else {
            panic!("expected an error");
        };
        assert_eq!(error.code, ErrorCode::BadRequest);
        assert_eq!(
            error.message,
            "bad spawn request: package must be a package name, as repository:tag"
        );
        let frame = spawn_with(json!({"package": "arena:1"}));
        assert!(BrokerMessage::parse(&frame.to_string()).is_ok());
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
