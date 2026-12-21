/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The games installed on this box, one TOML file each.

use crate::printable::printable;
use gspawn_protocol::GameInfo;
use serde::Deserialize;
use std::ops::RangeInclusive;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// The games installed on this box.
pub struct Games {
    by_name: Vec<Arc<GameDefinition>>,
}

impl Games {
    /// Loads every `*.toml` file in `dir`.
    /// A file that cannot be read or is not a valid definition is skipped and named in the log.
    /// A missing directory gives no games. Two files with one name: the first in file name order wins.
    pub fn load(dir: &Path) -> Games {
        let mut files: Vec<PathBuf> = match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "toml"))
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                tracing::warn!(error = %e.kind(), "cannot read the games directory");
                Vec::new()
            }
        };
        files.sort();

        let mut by_name: Vec<Arc<GameDefinition>> = Vec::new();
        for path in files {
            let file = printable(&path.file_name().unwrap_or_default().to_string_lossy());
            // A reason is fixed text, at most with a line and column. A definition could one
            // day hold a secret, so a reason never repeats what the file says.
            let game = match std::fs::read_to_string(&path) {
                Ok(text) => parse(&text),
                Err(_) => Err("cannot be read as UTF-8 text".into()),
            };
            match game {
                Ok(g) if by_name.iter().any(|k| k.name == g.name) => {
                    tracing::warn!(%file, "skipping game definition: the name is already taken");
                }
                Ok(g) => by_name.push(Arc::new(g)),
                Err(reason) => tracing::warn!(%file, %reason, "skipping game definition"),
            }
        }
        by_name.sort_by(|a, b| a.name.cmp(&b.name));
        Games { by_name }
    }

    pub fn get(&self, name: &str) -> Option<Arc<GameDefinition>> {
        self.by_name.iter().find(|g| g.name == name).cloned()
    }

    /// Name and version of each game, sorted by name, for `hello`.
    pub fn info(&self) -> Vec<GameInfo> {
        self.by_name
            .iter()
            .map(|g| GameInfo {
                name: g.name.clone(),
                version: g.version.clone(),
            })
            .collect()
    }
}

/// One game, as described by its definition file.
pub struct GameDefinition {
    pub name: String,
    pub version: String,
    pub image: String,
    pub console: gcon::Game,
    pub ports: RangeInclusive<u16>,
    /// The uid and gid the container runs as when the agent is root. The uid is not 0.
    pub user: (u32, u32),
    /// Where the server directory is mounted in the container.
    pub data_dir: String,
    /// Where the broker's config text is written, relative to the server directory.
    pub config_path: PathBuf,
    /// Absolute path in the container where the agent's own config file is mounted read-only.
    pub agent_config_mount: String,
    pub ready_command: String,
    pub quit_command: String,
    command: Vec<String>,
    password_line: String,
}

impl GameDefinition {
    /// The container's argument list for a server on `port`.
    pub fn command(&self, port: u16) -> Vec<String> {
        let port = port.to_string();
        self.command
            .iter()
            .map(|arg| arg.replace("{port}", &port))
            .collect()
    }

    /// The text of the agent's own config file. Holds the password.
    pub fn agent_config(&self, password: &str) -> String {
        format!("{}\n", self.password_line.replace("{password}", password))
    }
}

/// The file's shape. Unknown keys are refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    name: String,
    version: String,
    image: String,
    console: String,
    ports: RawPorts,
    user: String,
    data_dir: String,
    config_path: PathBuf,
    agent_config_mount: String,
    ready_command: String,
    quit_command: String,
    password_line: String,
    command: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPorts {
    first: u16,
    last: u16,
}

/// Checks the text as a definition. The error is fixed text, with the line and column of a
/// TOML error, and never repeats the input.
fn parse(text: &str) -> Result<GameDefinition, String> {
    let raw: Raw = toml::from_str(text).map_err(|e| {
        let reason = "is not valid TOML or has a wrong or unknown key";
        match e.span() {
            Some(span) => {
                let before = &text[..span.start];
                let line = before.matches('\n').count() + 1;
                let column = before
                    .rsplit('\n')
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .count()
                    + 1;
                format!("{reason} at line {line}, column {column}")
            }
            None => reason.to_string(),
        }
    })?;
    let name_ok = !raw.name.is_empty()
        && raw.name.len() <= 64
        && raw
            .name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'));
    if !name_ok {
        return Err("has an invalid name".into());
    }
    let console = match raw.console.as_str() {
        "openarena" => gcon::Game::OpenArena,
        "quake3" => gcon::Game::Quake3,
        _ => return Err("has an unknown console".into()),
    };
    if raw.ports.first == 0 || raw.ports.first > raw.ports.last {
        return Err("has an invalid port range".into());
    }
    if raw.config_path.is_absolute()
        || raw
            .config_path
            .components()
            .any(|c| c == Component::ParentDir)
    {
        return Err("has a config_path that is absolute or leaves the server directory".into());
    }
    if raw.config_path.file_name().is_none() {
        return Err("has a config_path that names no file".into());
    }
    // Digits only: u32::from_str would also accept a leading "+".
    let id = |part: &str| {
        if part.bytes().all(|b| b.is_ascii_digit()) {
            part.parse::<u32>().ok()
        } else {
            None
        }
    };
    let user = match raw.user.split_once(':') {
        Some((uid, gid)) => id(uid).zip(id(gid)),
        None => None,
    };
    let Some(user) = user.filter(|(uid, _)| *uid != 0) else {
        return Err("has a user that is not a numeric uid:gid with a uid other than 0".into());
    };
    if raw.ready_command.is_empty() || raw.quit_command.is_empty() {
        return Err("has an empty ready_command or quit_command".into());
    }
    if !raw.data_dir.starts_with('/') || !raw.agent_config_mount.starts_with('/') {
        return Err("has a data_dir or agent_config_mount that is not absolute".into());
    }
    // Only `{port}` is a placeholder in a command argument.
    let only_port = |arg: &String| !arg.replace("{port}", "").contains(['{', '}']);
    if raw.command.is_empty() || !raw.command.iter().all(only_port) {
        return Err("has an empty command or an unknown placeholder in it".into());
    }
    if raw.password_line.matches("{password}").count() != 1 {
        return Err("needs exactly one {password} in password_line".into());
    }
    Ok(GameDefinition {
        name: raw.name,
        version: raw.version,
        image: raw.image,
        console,
        ports: raw.ports.first..=raw.ports.last,
        user,
        data_dir: raw.data_dir,
        config_path: raw.config_path,
        agent_config_mount: raw.agent_config_mount,
        ready_command: raw.ready_command,
        quit_command: raw.quit_command,
        command: raw.command,
        password_line: raw.password_line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const VALID: &str = r#"
name = "arena"
version = "2"
image = "example/arena:2"
console = "quake3"
ports = { first = 100, last = 110 }
user = "1:1"
data_dir = "/data"
config_path = "cfg/server.cfg"
agent_config_mount = "/opt/gspawn.cfg"
ready_command = "echo ready"
quit_command = "quit"
password_line = "pw {password}"
command = ["/bin/arena", "--port", "{port}"]
"#;

    /// Writes `files` (name, content) into a fresh directory and loads it.
    fn load(files: &[(&str, &str)]) -> Games {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            fs::write(dir.path().join(name), content).unwrap();
        }
        Games::load(dir.path())
    }

    /// `VALID` with the line that starts with `key =` replaced by `line`.
    fn with(key: &str, line: &str) -> String {
        let prefix = format!("{key} =");
        VALID
            .lines()
            .map(|l| if l.starts_with(&prefix) { line } else { l })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_shipped_openarena_definition_loads() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../games");
        let games = Games::load(&dir);
        let game = games.get("openarena").expect("openarena is shipped");
        assert_eq!(game.version, "1");
        assert_eq!(game.ports, 27960..=27999);
    }

    #[test]
    fn the_command_carries_the_port_twice_and_no_password() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../games");
        let games = Games::load(&dir);
        let game = games.get("openarena").unwrap();
        let command = game.command(27961);
        assert_eq!(command.iter().filter(|a| *a == "27961").count(), 2);
        assert!(!command.iter().any(|a| a.contains("Xy12")));
        assert_eq!(game.agent_config("Xy12"), "set rconpassword \"Xy12\"\n");
    }

    #[test]
    fn a_broken_file_is_skipped_and_the_others_load() {
        let unknown = format!("{VALID}\nsurprise = 1\n");
        let games = load(&[
            ("a.toml", "this is = = not toml"),
            ("b.toml", VALID),
            ("c.toml", &unknown),
        ]);
        assert_eq!(games.info().len(), 1);
        assert!(games.get("arena").is_some());
    }

    #[test]
    fn each_invalid_definition_is_refused() {
        let long_name = format!("name = \"{}\"", "a".repeat(65));
        let cases = [
            ("uppercase name", with("name", "name = \"Arena\"")),
            ("empty name", with("name", "name = \"\"")),
            ("long name", with("name", &long_name)),
            ("slash in name", with("name", "name = \"a/b\"")),
            ("unknown console", with("console", "console = \"doom\"")),
            (
                "first above last",
                with("ports", "ports = { first = 9, last = 5 }"),
            ),
            (
                "first zero",
                with("ports", "ports = { first = 0, last = 5 }"),
            ),
            (
                "absolute config_path",
                with("config_path", "config_path = \"/etc/x\""),
            ),
            (
                "config_path with ..",
                with("config_path", "config_path = \"a/../../x\""),
            ),
            ("relative data_dir", with("data_dir", "data_dir = \"data\"")),
            (
                "relative mount",
                with("agent_config_mount", "agent_config_mount = \"x.cfg\""),
            ),
            (
                "empty config_path",
                with("config_path", "config_path = \"\""),
            ),
            ("user without a gid", with("user", "user = \"10001\"")),
            ("user by name", with("user", "user = \"games:games\"")),
            ("user with three parts", with("user", "user = \"1:1:1\"")),
            ("user with a sign", with("user", "user = \"+1:1\"")),
            ("user root", with("user", "user = \"0:1\"")),
            (
                "empty ready_command",
                with("ready_command", "ready_command = \"\""),
            ),
            (
                "empty quit_command",
                with("quit_command", "quit_command = \"\""),
            ),
            ("empty command", with("command", "command = []")),
            (
                "other placeholder",
                with("command", "command = [\"/bin/a\", \"{host}\"]"),
            ),
            (
                "no password placeholder",
                with("password_line", "password_line = \"pw\""),
            ),
            (
                "two password placeholders",
                with("password_line", "password_line = \"{password}{password}\""),
            ),
        ];
        for (what, text) in &cases {
            assert!(load(&[("g.toml", text)]).get("arena").is_none(), "{what}");
            assert!(load(&[("g.toml", text)]).info().is_empty(), "{what}");
        }
        // The unchanged base is valid, so each case above fails for its own reason.
        assert!(load(&[("g.toml", VALID)]).get("arena").is_some());
    }

    #[test]
    fn a_toml_error_names_its_line_and_column_and_not_the_text() {
        let text = VALID.replace("version = \"2\"", "version = = \"s3cret\"");
        let reason = parse(&text).err().expect("a refusal");
        assert!(reason.contains("line 3, column 11"), "{reason}");
        assert!(!reason.contains("s3cret"), "{reason}");
        let unknown = format!("{VALID}surprise = \"s3cret\"\n");
        let reason = parse(&unknown).err().expect("a refusal");
        assert!(reason.contains("line 15, column 1"), "{reason}");
        assert!(
            !reason.contains("s3cret") && !reason.contains("surprise"),
            "{reason}"
        );
    }

    #[test]
    fn two_files_with_one_name_keep_the_first_by_file_name() {
        let second = VALID.replace("version = \"2\"", "version = \"3\"");
        let games = load(&[("b.toml", &second), ("a.toml", VALID)]);
        assert_eq!(games.get("arena").unwrap().version, "2");
    }

    #[test]
    fn a_missing_directory_gives_no_games() {
        let games = Games::load(Path::new("/nonexistent/gspawn-games"));
        assert!(games.info().is_empty());
    }

    #[test]
    fn info_is_sorted_by_name() {
        let b = VALID.replace("name = \"arena\"", "name = \"b-game\"");
        let a = VALID.replace("name = \"arena\"", "name = \"a-game\"");
        let games = load(&[("1.toml", &b), ("2.toml", &a)]);
        let names: Vec<_> = games.info().into_iter().map(|g| g.name).collect();
        assert_eq!(names, ["a-game", "b-game"]);
    }
}
