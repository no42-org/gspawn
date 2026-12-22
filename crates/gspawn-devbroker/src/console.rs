/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The text a person sees at the dev broker: event lines and command answers.

use gspawn_protocol::{Call, Event, Outcome, ServerSummary, Spawn, SpawnFile};
use rand::distr::{Alphanumeric, SampleString};
use std::collections::BTreeMap;

use crate::{BrokerEvent, DevBroker};

const HELP: &str = "commands:
  agents             list the connected agents
  list <agent_id>    ask an agent for its servers
  spawn <agent_id> <game> <config-file> [label] [--file <path> <sha256> <url>]... [--set <name> <value>]...
                     start a server with the text of the config file,
                     with each file fetched from its URL,
                     and with each startup setting of the game
  stop <agent_id> <server_id>
  cmd <agent_id> <server_id> <command...>
                     run a console command on a ready server
  status <agent_id> <server_id>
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

/// One entry for an event, without a trailing newline.
/// An agent event is several lines: the state, then each detail the agent sent.
pub fn describe(event: &BrokerEvent) -> String {
    match event {
        BrokerEvent::Enrolled { agent_id } => format!("enrolled {agent_id}"),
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
        BrokerEvent::Rejected { why } => format!("rejected a connection: {why}"),
        BrokerEvent::Dropped { agent_id, why } => format!("dropped a frame from {agent_id}: {why}"),
    }
}

fn describe_server(agent_id: &str, server: &ServerSummary) -> String {
    let state = serde_json::to_value(&server.state).expect("states serialise");
    let mut lines = vec![format!(
        "{agent_id}: {} is {}",
        shown(&server.server_id),
        state.as_str().unwrap_or("unknown")
    )];
    let mut detail = |name: &str, value: Option<String>| {
        lines.extend(value.map(|value| format!("  {name}: {value}")));
    };
    detail("address", server.address.as_deref().map(shown));
    detail("port", server.port.map(|port| port.to_string()));
    detail(
        "reason",
        server
            .reason
            .as_ref()
            .and_then(|reason| serde_json::to_value(reason).ok())
            .and_then(|reason| reason.as_str().map(str::to_owned)),
    );
    detail("message", server.message.as_deref().map(shown));
    detail("exit_code", server.exit_code.map(|code| code.to_string()));
    detail("container_id", server.container_id.as_deref().map(shown));
    for line in server.log_tail.iter().flatten() {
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
        ["list", agent_id] => ask(broker, agent_id, Call::List).await,
        ["spawn", agent_id, game, path, rest @ ..] => {
            let label_len = rest
                .iter()
                .position(|a| matches!(*a, "--file" | "--set"))
                .unwrap_or(rest.len());
            let (label, options) = rest.split_at(label_len);
            let Some((files, settings)) = spawn_options(options).filter(|_| label.len() <= 1)
            else {
                return HELP.into();
            };
            let config = match std::fs::read_to_string(path) {
                Ok(config) => config,
                Err(e) => return format!("{path}: {e}"),
            };
            let spawn = Spawn {
                request_key: Alphanumeric.sample_string(&mut rand::rng(), 16),
                label: label.first().copied().unwrap_or_default().into(),
                game: (*game).into(),
                config,
                files,
                settings,
            };
            ask(broker, agent_id, Call::Spawn(spawn)).await
        }
        ["stop", agent_id, server_id] => {
            let call = Call::Stop {
                server_id: (*server_id).into(),
            };
            ask(broker, agent_id, call).await
        }
        ["cmd", agent_id, server_id, words @ ..] if !words.is_empty() => {
            let call = Call::Command {
                server_id: (*server_id).into(),
                command: words.join(" "),
            };
            ask(broker, agent_id, call).await
        }
        ["status", agent_id, server_id] => {
            let call = Call::Status {
                server_id: (*server_id).into(),
            };
            ask(broker, agent_id, call).await
        }
        _ => HELP.into(),
    }
}

/// Sends `call` and formats the outcome, or the one-line reason there is none.
async fn ask(broker: &DevBroker, agent_id: &str, call: Call) -> String {
    match broker.request(agent_id, call).await {
        Ok(Outcome::Result(body)) => shown_reply(&pretty(&body)),
        Ok(Outcome::Error(error)) => shown_reply(&pretty(&error)),
        Err(e) => format!("{agent_id}: {e}"),
    }
}

fn pretty(value: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(value).expect("protocol values serialise")
}

/// The files and settings named by `--file <path> <sha256> <url>` and
/// `--set <name> <value>` groups, in any order. `None` when a group is incomplete or
/// something else stands between them.
fn spawn_options(mut args: &[&str]) -> Option<(Vec<SpawnFile>, BTreeMap<String, String>)> {
    let (mut files, mut settings) = (Vec::new(), BTreeMap::new());
    while !args.is_empty() {
        args = match args {
            ["--file", path, sha256, url, rest @ ..] => {
                files.push(SpawnFile {
                    path: (*path).into(),
                    url: (*url).into(),
                    sha256: (*sha256).into(),
                });
                rest
            }
            ["--set", name, value, rest @ ..] => {
                // A name set twice is a typing mistake, not a choice of the last one.
                if settings.insert((*name).into(), (*value).into()).is_some() {
                    return None;
                }
                rest
            }
            _ => return None,
        };
    }
    Some((files, settings))
}
