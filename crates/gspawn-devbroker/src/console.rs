/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The text a person sees at the dev broker: event lines and command answers.

use gspawn_protocol::{Call, Event, Outcome, ReplyBody, Server, Spawn, UploadOutcome};
use std::collections::{BTreeMap, HashMap};

use crate::{BrokerEvent, DevBroker, RequestError};

const HELP: &str = "commands:
  agents             list the connected agents
  list <agent_id>    ask an agent for its servers
  spawn <agent_id> <name> <package> <config-file>
        [--set <name> <value>]... [--lifetime <secs>] [--port <port>]
                     start a server named <name> with the text of the
                     config file, and with each startup setting of the game.
                     The agent stops it after <secs> seconds, 12 hours if left out
                     and never with 0. It picks the port when none is given
  stop <agent_id> <name>
  purge <agent_id> <name>
                     delete an ended server with its files
  logs <agent_id> <name> [lines]
                     show the newest log lines of a server, 50 if left out
  cmd <agent_id> <name> <command...>
                     run a console command on a ready server
  status <agent_id> <name>
  artifacts <agent_id> <name>
                     list the files an ended server left, with size and SHA-256
  upload <agent_id> <name> <artifact>
                     have the agent send one of those files to this broker.
                     Needs --uploads
  approve <code> [box-name]
                     link the box that shows <code> to the account dev,
                     under its host name if no name is given
  reject <code>      refuse the box that shows <code>
  help               show this text";

/// The longest single piece of agent text shown, in characters.
const MAX_SHOWN: usize = 200;

/// The longest reply shown, in characters.
/// A `list` of a few servers with 50 log lines each is about 5,000 characters per server,
/// so 20,000 shows a handful in full and still stops a flood.
const MAX_REPLY: usize = 20_000;

/// Text an agent sent, made safe to print: control characters escaped, cut at `max` characters.
/// DEL and the C1 controls count as control characters, so nothing here can move the cursor,
/// clear the screen or start a line of its own.
/// With `keep_newlines` a line feed stays, for output that is multi-line on purpose.
/// This is the only sanitiser at the prompt.
fn sanitise(text: &str, max: usize, keep_newlines: bool) -> String {
    let mut out = String::new();
    for c in text.chars().take(max) {
        if c.is_control() && !(keep_newlines && c == '\n') {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    if text.chars().nth(max).is_some() {
        out.push('…');
    }
    out
}

/// One piece of agent text, such as a version or a log line.
fn shown(text: &str) -> String {
    sanitise(text, MAX_SHOWN, false)
}

/// A whole reply, which may span lines.
fn shown_reply(text: &str) -> String {
    sanitise(text, MAX_REPLY, true)
}

/// Turns broker events into the text a person sees.
/// It pairs each file the broker received with the agent's `upload_done` for it,
/// and says whether the two SHA-256 agree.
#[derive(Default)]
pub struct Describer {
    /// The half of a pair seen first, by server and artifact.
    unpaired: HashMap<(String, String), Half>,
}

/// One side of an upload, with its SHA-256.
enum Half {
    /// The file the broker wrote.
    Received(String),
    /// What the agent reported as sent.
    Reported(String),
}

impl Describer {
    /// One entry for an event, without a trailing newline.
    /// An agent event is several lines: the state, then each detail the agent sent.
    /// A received file and its `upload_done` come in either order.
    /// The second of the two gets a line that compares them.
    pub fn describe(&mut self, event: &BrokerEvent) -> String {
        match event {
            BrokerEvent::Enrolled { agent_id } => format!("enrolled {agent_id}"),
            BrokerEvent::AccountLinkRequested { code, request } => format!(
                "link request {code} from {} (agent {}, {}, {} cores, {} bytes of memory)",
                shown(&request.hostname),
                shown(&request.agent_version),
                shown(&request.arch),
                request.cores,
                request.memory_bytes
            ),
            BrokerEvent::Connected { hello } => format!(
                "connected {} (agent {}, protocol {}, {}, {} cores, {} bytes of memory)",
                hello.agent_id,
                shown(&hello.agent_version),
                hello.protocol,
                shown(&hello.arch),
                hello.cores,
                hello.memory_bytes
            ),
            BrokerEvent::Disconnected { agent_id } => format!("disconnected {agent_id}"),
            BrokerEvent::Reply { agent_id, reply } => format!(
                "reply from {agent_id}: {}",
                shown_reply(&serde_json::to_string(reply).expect("replies serialise"))
            ),
            BrokerEvent::Agent {
                agent_id,
                event: Event::ServerState { server },
            } => describe_server(agent_id, server),
            BrokerEvent::Agent {
                agent_id,
                event:
                    Event::UploadDone {
                        name,
                        artifact,
                        outcome,
                    },
            } => {
                let key = (name.clone(), artifact.clone());
                let (name, artifact) = (shown(name), shown(artifact));
                match outcome {
                    UploadOutcome::Sent { size_bytes, sha256 } => {
                        let line = format!(
                            "{agent_id}: {name} sent {artifact}: {size_bytes} bytes, sha256 {}",
                            shown(sha256)
                        );
                        self.paired(line, key, Half::Reported(sha256.clone()))
                    }
                    UploadOutcome::Failed { error } => {
                        // A file received before it does not belong to a later upload.
                        self.unpaired.remove(&key);
                        format!(
                            "{agent_id}: {name} failed to send {artifact}: {}",
                            shown(error)
                        )
                    }
                }
            }
            BrokerEvent::Rejected { why } => format!("rejected a connection: {why}"),
            BrokerEvent::Dropped { agent_id, why } => {
                format!("dropped a frame from {agent_id}: {why}")
            }
            BrokerEvent::Uploaded {
                server,
                artifact,
                size_bytes,
                sha256,
                path,
            } => {
                let line = format!(
                    "received {} of {}: {size_bytes} bytes, sha256 {sha256}, in {}",
                    shown(artifact),
                    shown(server),
                    shown(&path.display().to_string())
                );
                let key = (server.clone(), artifact.clone());
                self.paired(line, key, Half::Received(sha256.clone()))
            }
        }
    }

    /// `line`, and a line that compares `half` with the other half of its pair
    /// when that came first. Otherwise `half` waits for its other half under `key`,
    /// the server and the artifact.
    fn paired(&mut self, line: String, key: (String, String), half: Half) -> String {
        let (received, reported) = match (self.unpaired.remove(&key), half) {
            (Some(Half::Received(received)), Half::Reported(reported))
            | (Some(Half::Reported(reported)), Half::Received(received)) => (received, reported),
            (_, half) => {
                self.unpaired.insert(key, half);
                return line;
            }
        };
        if received == reported {
            format!("{line}\n  the received file has the reported sha256")
        } else {
            format!("{line}\n  the received file differs from the reported sha256")
        }
    }
}

fn describe_server(agent_id: &str, server: &Server) -> String {
    let status = &server.status;
    let state = serde_json::to_value(&status.state).expect("states serialise");
    let mut lines = vec![format!(
        "{agent_id}: {} is {}",
        shown(&server.spec.name),
        state.as_str().unwrap_or("unknown")
    )];
    let mut detail = |name: &str, value: Option<String>| {
        lines.extend(value.map(|value| format!("  {name}: {value}")));
    };
    detail("address", status.address.as_deref().map(shown));
    detail("port", status.port.map(|port| port.to_string()));
    detail(
        "reason",
        status
            .reason
            .as_ref()
            .and_then(|reason| serde_json::to_value(reason).ok())
            .and_then(|reason| reason.as_str().map(str::to_owned)),
    );
    detail("message", status.message.as_deref().map(shown));
    detail("exit_code", status.exit_code.map(|code| code.to_string()));
    detail("container_id", status.container_id.as_deref().map(shown));
    for line in status.log_tail.iter().flatten() {
        lines.push(format!("  log: {}", shown(line)));
    }
    lines.join("\n")
}

/// Runs one line typed at the prompt and returns what to print.
/// A blank line gives an empty string.
/// A line that is not a command gives the help text.
/// A failed request gives a one-line error. Nothing here ends the broker.
pub async fn command(broker: &DevBroker, line: &str) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    match words.as_slice() {
        [] => String::new(),
        ["help"] => HELP.into(),
        ["agents"] => match broker.agents() {
            agents if agents.is_empty() => "no agents connected".into(),
            agents => agents.join("\n"),
        },
        ["approve", code, box_name @ ..] if box_name.len() < 2 => decided(
            broker.approve_link(code, "dev", box_name.first().copied()),
            "approved",
            code,
        ),
        ["reject", code] => decided(broker.reject_link(code), "rejected", code),
        ["list", agent_id] => ask(broker, agent_id, Call::List).await,
        ["spawn", agent_id, name, package, path, options @ ..] => {
            let Some(options) = spawn_options(options) else {
                return HELP.into();
            };
            let config = match std::fs::read_to_string(path) {
                Ok(config) => config,
                Err(e) => return format!("{path}: {e}"),
            };
            let spec = Spawn {
                name: (*name).into(),
                package: (*package).into(),
                settings: options.settings,
                config,
                max_lifetime_secs: options.lifetime,
                port: options.port,
            };
            ask(broker, agent_id, Call::Spawn { spec }).await
        }
        ["stop", agent_id, name] => {
            let call = Call::Stop {
                name: (*name).into(),
            };
            ask(broker, agent_id, call).await
        }
        ["cmd", agent_id, name, words @ ..] if !words.is_empty() => {
            let call = Call::Command {
                name: (*name).into(),
                command: words.join(" "),
            };
            ask(broker, agent_id, call).await
        }
        ["purge", agent_id, name] => {
            let call = Call::Purge {
                name: (*name).into(),
            };
            ask(broker, agent_id, call).await
        }
        ["logs", agent_id, name, count @ ..] => {
            let lines = match count {
                [] => None,
                [count] => match count.parse() {
                    Ok(count) => Some(count),
                    Err(_) => return HELP.into(),
                },
                _ => return HELP.into(),
            };
            let call = Call::Logs {
                name: (*name).into(),
                lines,
            };
            match broker.request(agent_id, call).await {
                Ok(Outcome::Result(ReplyBody::Logs { lines })) if lines.is_empty() => {
                    "no log lines".into()
                }
                Ok(Outcome::Result(ReplyBody::Logs { lines })) => lines
                    .iter()
                    .map(|line| shown(line))
                    .collect::<Vec<_>>()
                    .join("\n"),
                answer => shown_answer(agent_id, answer),
            }
        }
        ["artifacts", agent_id, name] => {
            let call = Call::Artifacts {
                name: (*name).into(),
            };
            match broker.request(agent_id, call).await {
                Ok(Outcome::Result(ReplyBody::Artifacts { artifacts, more })) => {
                    let mut lines: Vec<String> = artifacts
                        .iter()
                        .map(|a| {
                            let (name, sha256) = (shown(&a.name), shown(&a.sha256));
                            format!("{name}  {} bytes  sha256 {sha256}", a.size_bytes)
                        })
                        .collect();
                    if more {
                        lines.push("and more files, which the agent does not list".into());
                    }
                    if lines.is_empty() {
                        "no artifacts".into()
                    } else {
                        lines.join("\n")
                    }
                }
                answer => shown_answer(agent_id, answer),
            }
        }
        ["upload", agent_id, name, artifact] => {
            let Some(url) = broker.upload_url(name, artifact) else {
                return "this broker takes no uploads. Start it with --uploads <dir>".into();
            };
            let call = Call::Upload {
                name: (*name).into(),
                artifact: (*artifact).into(),
                url,
            };
            ask(broker, agent_id, call).await
        }
        ["status", agent_id, name] => {
            let call = Call::Status {
                name: (*name).into(),
            };
            ask(broker, agent_id, call).await
        }
        _ => HELP.into(),
    }
}

/// What a decision about an account link prints. `done` is false when no request has the code.
fn decided(done: bool, decision: &str, code: &str) -> String {
    if done {
        format!("{decision} {code}")
    } else {
        format!("no open link request with code {code}")
    }
}

/// Sends `call` and formats the outcome, or the one-line reason there is none.
async fn ask(broker: &DevBroker, agent_id: &str, call: Call) -> String {
    shown_answer(agent_id, broker.request(agent_id, call).await)
}

/// The outcome of a request to `agent_id` as pretty JSON, or the one-line reason there is none.
fn shown_answer(agent_id: &str, answer: Result<Outcome, RequestError>) -> String {
    match answer {
        Ok(Outcome::Result(body)) => shown_reply(&pretty(&body)),
        Ok(Outcome::Error(error)) => shown_reply(&pretty(&error)),
        Err(e) => format!("{agent_id}: {e}"),
    }
}

fn pretty(value: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(value).expect("protocol values serialise")
}

/// What the words after the config file of a `spawn` ask for.
#[derive(Default)]
struct SpawnOptions {
    settings: BTreeMap<String, String>,
    lifetime: Option<u32>,
    port: Option<u16>,
}

/// Reads groups of `--set <name> <value>`, `--lifetime <secs>` and `--port <port>`, in any order.
/// `None` when a group is incomplete, a number is none, or something else stands between them.
/// The agent checks the ranges.
fn spawn_options(mut args: &[&str]) -> Option<SpawnOptions> {
    let mut options = SpawnOptions::default();
    while !args.is_empty() {
        // An option given twice is a typing mistake, not a choice of the last one.
        args = match args {
            ["--set", name, value, rest @ ..] => {
                let earlier = options.settings.insert((*name).into(), (*value).into());
                if earlier.is_some() {
                    return None;
                }
                rest
            }
            ["--lifetime", secs, rest @ ..] if options.lifetime.is_none() => {
                options.lifetime = Some(secs.parse().ok()?);
                rest
            }
            ["--port", port, rest @ ..] if options.port.is_none() => {
                options.port = Some(port.parse().ok()?);
                rest
            }
            _ => return None,
        };
    }
    Some(options)
}
