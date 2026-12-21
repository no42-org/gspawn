/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The text a person sees at the dev broker: event lines and command answers.

use gspawn_protocol::{BrokerMessage, Call, Outcome, Request};

use crate::{BrokerEvent, DevBroker};

const HELP: &str = "commands:
  agents             list the connected agents
  list <agent_id>    ask an agent for its servers
  help               show this text";

/// One line for an event, without a trailing newline.
pub fn describe(event: &BrokerEvent) -> String {
    match event {
        BrokerEvent::Enrolled { agent_id } => format!("enrolled {agent_id}"),
        BrokerEvent::Connected { hello } => format!(
            "connected {} (agent {}, protocol {}, {}, {} cores, {} bytes of memory)",
            hello.agent_id,
            hello.agent_version,
            hello.protocol,
            hello.arch,
            hello.cores,
            hello.memory_bytes
        ),
        BrokerEvent::Disconnected { agent_id } => format!("disconnected {agent_id}"),
        BrokerEvent::Reply { agent_id, reply } => format!(
            "reply from {agent_id}: {}",
            serde_json::to_string(reply).expect("replies serialise")
        ),
    }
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
        ["list", agent_id] => match broker
            .request(agent_id, |id| {
                BrokerMessage::Request(Request {
                    id,
                    call: Call::List,
                })
            })
            .await
        {
            Ok(Outcome::Result(body)) => pretty(&body),
            Ok(Outcome::Error(error)) => pretty(&error),
            Err(e) => format!("{agent_id}: {e}"),
        },
        _ => HELP.into(),
    }
}

fn pretty(value: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(value).expect("protocol values serialise")
}
