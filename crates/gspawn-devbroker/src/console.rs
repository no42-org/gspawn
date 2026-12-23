/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The text a person sees at the dev broker: event lines and command answers.

use gspawn_protocol::{Call, Event, Outcome, ReplyBody, Server, Spawn, UploadOutcome};
use std::collections::BTreeMap;

use crate::{BrokerEvent, DevBroker, RequestError};

const HELP: &str = "commands:
  agents             list the connected agents
  list <agent_id>    ask an agent for its servers
  spawn <agent_id> <name> <package> <config-file> [--set <name> <value>]... [--lifetime <secs>]
                     start a server named <name> with the text of the
                     config file, and with each startup setting of the game.
                     The agent stops it after <secs> seconds, 12 hours if left out
  stop <agent_id> <name>
  purge <agent_id> <name>
                     delete an ended server with its files
  logs <agent_id> <name> [lines]
                     show the newest log lines of a server, 50 if left out
  cmd <agent_id> <name> <command...>
                     run a console command on a ready server
  status <agent_id> <name>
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
        BrokerEvent::Agent {
            agent_id,
            event:
                Event::UploadDone {
                    name,
                    artifact,
                    outcome,
                },
        } => {
            let outcome = match outcome {
                UploadOutcome::Sent { size_bytes, sha256 } => {
                    format!("sent {size_bytes} bytes, sha256 {}", shown(sha256))
                }
                UploadOutcome::Failed { error } => format!("failed: {}", shown(error)),
            };
            format!(
                "{agent_id}: upload of {} of {} {outcome}",
                shown(artifact),
                shown(name)
            )
        }
        BrokerEvent::Rejected { why } => format!("rejected a connection: {why}"),
        BrokerEvent::Dropped { agent_id, why } => format!("dropped a frame from {agent_id}: {why}"),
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
        ["list", agent_id] => ask(broker, agent_id, Call::List).await,
        ["spawn", agent_id, name, package, path, options @ ..] => {
            let Some((settings, max_lifetime_secs)) = spawn_options(options) else {
                return HELP.into();
            };
            let config = match std::fs::read_to_string(path) {
                Ok(config) => config,
                Err(e) => return format!("{path}: {e}"),
            };
            let spec = Spawn {
                name: (*name).into(),
                package: (*package).into(),
                settings,
                config,
                max_lifetime_secs,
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
        ["status", agent_id, name] => {
            let call = Call::Status {
                name: (*name).into(),
            };
            ask(broker, agent_id, call).await
        }
        _ => HELP.into(),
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

/// The settings named by `--set <name> <value>` groups and the lifetime of a
/// `--lifetime <secs>`, in any order. `None` when a group is incomplete, a lifetime
/// is not a number or something else stands between them.
/// The agent checks the range of the lifetime.
fn spawn_options(mut args: &[&str]) -> Option<(BTreeMap<String, String>, Option<u32>)> {
    let mut settings = BTreeMap::new();
    let mut lifetime = None;
    while !args.is_empty() {
        // A name or a lifetime given twice is a typing mistake, not a choice of the last one.
        args = match args {
            ["--set", name, value, rest @ ..] => {
                if settings.insert((*name).into(), (*value).into()).is_some() {
                    return None;
                }
                rest
            }
            ["--lifetime", secs, rest @ ..] if lifetime.is_none() => {
                lifetime = Some(secs.parse().ok()?);
                rest
            }
            _ => return None,
        };
    }
    Some((settings, lifetime))
}
