/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The games installed on this box, one TOML file each.

use crate::printable::printable;
use gspawn_protocol::GameInfo;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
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
    /// Absolute path in the container that the `path` of a spawn's file is relative to.
    /// `None`: the game takes no files.
    pub content_dir: Option<String>,
    /// The container's arguments, each as the pieces it is put together from.
    command: Vec<Vec<Piece>>,
    password_line: String,
    /// Paths every spawn must name.
    required_files: Vec<String>,
    /// Patterns for the other paths a spawn may name.
    allowed_files: Vec<String>,
    /// The startup settings a spawn may set, by name. The command names each as `{name}`.
    settings: BTreeMap<String, Setting>,
}

/// One piece of a command argument.
enum Piece {
    Text(String),
    /// `{port}`: the server's port.
    Port,
    /// `{name}`: the value of the setting `name`.
    Setting(String),
}

/// One startup setting of a game.
struct Setting {
    default: String,
    /// The values the setting takes. `None`: any value `allowed_value` admits.
    values: Option<Vec<String>>,
}

impl Setting {
    fn admits(&self, value: &str) -> bool {
        match &self.values {
            Some(values) => values.iter().any(|v| v == value),
            None => allowed_value(value),
        }
    }
}

/// Why a game does not take the settings of a spawn. Each holds the setting's name.
#[derive(Debug, PartialEq)]
pub enum SettingRefusal {
    /// A setting the game does not declare.
    Unknown(String),
    /// A value the setting's rule does not admit.
    BadValue(String),
}

/// Why a game does not take the files of a spawn. Each holds the path in question.
#[derive(Debug, PartialEq)]
pub enum FileRefusal {
    /// A required file the spawn does not name.
    Missing(String),
    /// A path that is not a plain relative path, or that no rule of the game admits.
    NotAllowed(String),
    /// A path the spawn names twice.
    Twice(String),
}

impl GameDefinition {
    /// Checks the paths of a spawn's files against this definition: each is a plain
    /// relative path that is required or matches an allowed pattern, none appears twice,
    /// and every required file is among them.
    pub fn check_files<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), FileRefusal> {
        let mut named = BTreeSet::new();
        for path in paths {
            let admitted = self.required_files.iter().any(|r| r == path)
                || self.allowed_files.iter().any(|p| matches(p, path));
            if !plain_relative(path) || !admitted {
                return Err(FileRefusal::NotAllowed(path.into()));
            }
            if !named.insert(path) {
                return Err(FileRefusal::Twice(path.into()));
            }
        }
        match self
            .required_files
            .iter()
            .find(|r| !named.contains(r.as_str()))
        {
            Some(missing) => Err(FileRefusal::Missing(missing.clone())),
            None => Ok(()),
        }
    }

    /// The container's argument list for a server on `port` with the spawn's `settings`.
    /// A setting the spawn leaves out takes its default.
    pub fn command(
        &self,
        port: u16,
        settings: &BTreeMap<String, String>,
    ) -> Result<Vec<String>, SettingRefusal> {
        for (name, value) in settings {
            let Some(setting) = self.settings.get(name) else {
                return Err(SettingRefusal::Unknown(name.clone()));
            };
            if !setting.admits(value) {
                return Err(SettingRefusal::BadValue(name.clone()));
            }
        }
        let port = port.to_string();
        let filled = |arg: &Vec<Piece>| {
            let mut filled = String::new();
            for piece in arg {
                filled.push_str(match piece {
                    Piece::Text(text) => text,
                    Piece::Port => &port,
                    // `parse` keeps only pieces that name a declared setting.
                    Piece::Setting(name) => {
                        settings.get(name).unwrap_or(&self.settings[name].default)
                    }
                });
            }
            filled
        };
        Ok(self.command.iter().map(filled).collect())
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
    content_dir: Option<String>,
    #[serde(default)]
    required_files: Vec<RawRequired>,
    #[serde(default)]
    allowed_files: Vec<String>,
    #[serde(default)]
    settings: BTreeMap<String, RawSetting>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSetting {
    default: String,
    values: Option<Vec<String>>,
    free: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRequired {
    path: String,
    /// For the operator who reads the file. The agent does not use it.
    #[serde(rename = "description")]
    _description: String,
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
    let mut settings = BTreeMap::new();
    for (name, setting) in raw.settings {
        let name_ok = (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'));
        // `{port}` is the agent's own placeholder.
        if !name_ok || name == "port" {
            return Err("has an invalid setting name".into());
        }
        let values = match (setting.values, setting.free) {
            (Some(values), None) if !values.is_empty() => Some(values),
            (None, Some(true)) => None,
            _ => return Err("has a setting that needs either values or free = true".into()),
        };
        let setting = Setting {
            default: setting.default,
            values,
        };
        // A listed value follows the rule of a free one, so no definition can admit a
        // value that starts a second command on the engine's command line.
        let mut listed = setting.values.iter().flatten();
        if !listed.all(|v| allowed_value(v)) || !setting.admits(&setting.default) {
            return Err("has a setting with a default or value that is not allowed".into());
        }
        settings.insert(name, setting);
    }
    let command: Option<Vec<Vec<Piece>>> = (raw.command.iter())
        .map(|arg| pieces(arg, &settings))
        .collect();
    let Some(command) = command.filter(|command| !command.is_empty()) else {
        return Err("has an empty command or an unknown placeholder in it".into());
    };
    let used = |name: &String| {
        let names = |piece: &Piece| matches!(piece, Piece::Setting(n) if n == name);
        command.iter().flatten().any(names)
    };
    if !settings.keys().all(used) {
        return Err("has a setting the command does not use".into());
    }
    if raw.password_line.matches("{password}").count() != 1 {
        return Err("needs exactly one {password} in password_line".into());
    }
    let required_files: Vec<String> = raw.required_files.into_iter().map(|r| r.path).collect();
    match &raw.content_dir {
        Some(dir) if !dir.starts_with('/') => {
            return Err("has a content_dir that is not absolute".into());
        }
        None if !required_files.is_empty() || !raw.allowed_files.is_empty() => {
            return Err("names files but has no content_dir".into());
        }
        _ => {}
    }
    if !required_files
        .iter()
        .chain(&raw.allowed_files)
        .all(|path| plain_relative(path))
    {
        return Err("has a file path or pattern that is not a plain relative path".into());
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
        content_dir: raw.content_dir,
        command,
        password_line: raw.password_line,
        required_files,
        allowed_files: raw.allowed_files,
        settings,
    })
}

/// Splits a command argument at its placeholders: `{port}` and `{name}` for each of
/// `settings`. `None` when a `{` or `}` is not part of one of those.
fn pieces(arg: &str, settings: &BTreeMap<String, Setting>) -> Option<Vec<Piece>> {
    let mut pieces = Vec::new();
    let mut rest = arg;
    while let Some((text, after)) = rest.split_once('{') {
        let (name, after) = after.split_once('}')?;
        pieces.push(Piece::Text(text.into()));
        pieces.push(match name {
            "port" => Piece::Port,
            name if settings.contains_key(name) => Piece::Setting(name.into()),
            _ => return None,
        });
        rest = after;
    }
    pieces.push(Piece::Text(rest.into()));
    let stray = |piece: &Piece| matches!(piece, Piece::Text(text) if text.contains('}'));
    (!pieces.iter().any(stray)).then_some(pieces)
}

/// The one rule for the value of a setting: 1 to 64 characters from `A-Z a-z 0-9 _ - .`,
/// and the first is a letter, a digit or `_`. Such a value is one word to the engine. It
/// cannot start a second command, it does not read as an option, and as a directory name
/// it stays where it is.
fn allowed_value(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && !value.starts_with(['.', '-'])
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// True for a relative path whose components are all names: none is empty, `.` or `..`.
/// So the path stays below the directory it is joined to, and has one spelling.
fn plain_relative(path: &str) -> bool {
    path.split('/')
        .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// True when `path` matches `pattern`, component by component.
/// A `*` in the pattern matches any run of characters inside one component.
fn matches(pattern: &str, path: &str) -> bool {
    let (mut patterns, mut parts) = (pattern.split('/'), path.split('/'));
    loop {
        match (patterns.next(), parts.next()) {
            (Some(pattern), Some(part)) if matches_component(pattern, part) => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn matches_component(pattern: &str, part: &str) -> bool {
    let Some((before, after)) = pattern.split_once('*') else {
        return pattern == part;
    };
    let Some(rest) = part.strip_prefix(before) else {
        return false;
    };
    // The star takes any run, so try every place the rest of the pattern could start.
    (0..=rest.len())
        .filter(|&at| rest.is_char_boundary(at))
        .any(|at| matches_component(after, &rest[at..]))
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

    fn shipped(name: &str) -> Arc<GameDefinition> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../games");
        Games::load(&dir).get(name).expect("the game is shipped")
    }

    /// The nine files of a patched Quake 3, as a spawn names them.
    fn quake3_paks() -> Vec<String> {
        (0..=8).map(|n| format!("baseq3/pak{n}.pk3")).collect()
    }

    #[test]
    fn the_shipped_quake3_definition_loads() {
        let game = shipped("quake3");
        assert_eq!(game.console, gcon::Game::Quake3);
        assert_eq!(game.content_dir.as_deref(), Some("/usr/lib/ioquake3"));
    }

    #[test]
    fn the_quake3_command_takes_fs_game_and_dedicated() {
        let game = shipped("quake3");
        let command = game.command(27960, &BTreeMap::new()).unwrap().join(" ");
        assert!(command.contains("+set fs_game baseq3"), "{command}");
        assert!(command.contains("+set dedicated 1"), "{command}");
        let chosen = BTreeMap::from([
            ("fs_game".to_string(), "cpma".to_string()),
            ("dedicated".to_string(), "2".to_string()),
        ]);
        let command = game.command(27960, &chosen).unwrap().join(" ");
        assert!(command.contains("+set fs_game cpma"), "{command}");
        assert!(command.contains("+set dedicated 2"), "{command}");
        let outside = BTreeMap::from([("fs_game".to_string(), "../x".to_string())]);
        assert_eq!(
            game.command(27960, &outside),
            Err(SettingRefusal::BadValue("fs_game".into()))
        );
    }

    #[test]
    fn quake3_requires_its_game_data_and_admits_pk3_only() {
        let game = shipped("quake3");
        let paks = quake3_paks();
        let with = |extra: &'static str| paks.iter().map(String::as_str).chain([extra]);
        assert_eq!(
            game.check_files(paks[1..].iter().map(String::as_str)),
            Err(FileRefusal::Missing("baseq3/pak0.pk3".into()))
        );
        assert_eq!(game.check_files(paks.iter().map(String::as_str)), Ok(()));
        assert_eq!(game.check_files(with("cpma/z-cpma-pak150.pk3")), Ok(()));
        for refused in ["cpma/qagamex86_64.so", "baseq3/server.cfg", "extra.pk3"] {
            assert_eq!(
                game.check_files(with(refused)),
                Err(FileRefusal::NotAllowed(refused.into()))
            );
        }
    }

    #[test]
    fn the_command_carries_the_port_twice_and_no_password() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../games");
        let games = Games::load(&dir);
        let game = games.get("openarena").unwrap();
        let command = game.command(27961, &BTreeMap::new()).unwrap();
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

    const CONTENT: &str = r#"
content_dir = "/content"
required_files = [{ path = "baseq3/pak0.pk3", description = "the game data" }]
allowed_files = ["*/*.pk3"]
"#;

    fn with_content() -> GameDefinition {
        parse(&format!("{VALID}{CONTENT}")).unwrap()
    }

    #[test]
    fn a_definition_without_content_keys_loads_and_takes_no_files() {
        let game = parse(VALID).unwrap();
        assert_eq!(game.content_dir, None);
        assert_eq!(game.check_files([]), Ok(()));
        assert_eq!(
            game.check_files(["baseoa/a.pk3"]),
            Err(FileRefusal::NotAllowed("baseoa/a.pk3".into()))
        );
    }

    #[test]
    fn a_definition_with_files_needs_a_content_dir() {
        for keys in [
            "allowed_files = [\"*/*.pk3\"]\n",
            "required_files = [{ path = \"a/b.pk3\", description = \"d\" }]\n",
        ] {
            let reason = parse(&format!("{VALID}{keys}")).err().expect("a refusal");
            assert_eq!(reason, "names files but has no content_dir");
        }
    }

    #[test]
    fn a_content_dir_must_be_absolute() {
        let reason = parse(&format!("{VALID}content_dir = \"content\"\n")).err();
        assert_eq!(reason.unwrap(), "has a content_dir that is not absolute");
    }

    #[test]
    fn a_required_path_or_a_pattern_that_leaves_the_directory_is_refused() {
        let content = "content_dir = \"/content\"\n";
        for keys in [
            "required_files = [{ path = \"../pak0.pk3\", description = \"d\" }]\n",
            "required_files = [{ path = \"/pak0.pk3\", description = \"d\" }]\n",
            "required_files = [{ path = \"\", description = \"d\" }]\n",
            "allowed_files = [\"../*.pk3\"]\n",
            "allowed_files = [\"/*/*.pk3\"]\n",
            "allowed_files = [\"a//*.pk3\"]\n",
            "allowed_files = [\"./*.pk3\"]\n",
        ] {
            let reason = parse(&format!("{VALID}{content}{keys}")).err();
            assert_eq!(
                reason.as_deref(),
                Some("has a file path or pattern that is not a plain relative path"),
                "{keys}"
            );
        }
    }

    #[test]
    fn required_and_allowed_files_pass() {
        let game = with_content();
        assert_eq!(game.content_dir.as_deref(), Some("/content"));
        assert_eq!(
            game.check_files(["baseq3/pak0.pk3", "cpma/z-cpma.pk3"]),
            Ok(())
        );
    }

    #[test]
    fn a_missing_required_file_is_named() {
        assert_eq!(
            with_content().check_files(["cpma/z-cpma.pk3"]),
            Err(FileRefusal::Missing("baseq3/pak0.pk3".into()))
        );
    }

    #[test]
    fn a_path_that_no_rule_admits_is_refused() {
        let game = with_content();
        for path in [
            "/etc/passwd",
            "../x.pk3",
            "baseq3/../x.pk3",
            "baseq3//pak0.pk3",
            "./baseq3/pak0.pk3",
            "baseq3/lib.so",
            "a/b/c.pk3",
            "pak0.pk3",
            "baseq3/pak0.pk3/",
            "",
        ] {
            assert_eq!(
                game.check_files(["baseq3/pak0.pk3", path]),
                Err(FileRefusal::NotAllowed(path.into())),
                "{path}"
            );
        }
    }

    #[test]
    fn a_path_named_twice_is_refused() {
        assert_eq!(
            with_content().check_files(["baseq3/pak0.pk3", "baseq3/pak0.pk3"]),
            Err(FileRefusal::Twice("baseq3/pak0.pk3".into()))
        );
    }

    #[test]
    fn a_star_matches_inside_one_component_only() {
        let game = parse(&format!(
            "{VALID}content_dir = \"/c\"\nallowed_files = [\"base/map-*.pk3\"]\n"
        ))
        .unwrap();
        assert_eq!(
            game.check_files(["base/map-dm1.pk3", "base/map-.pk3"]),
            Ok(())
        );
        for path in [
            "base/dm1.pk3",
            "base/map-a/b.pk3",
            "other/map-a.pk3",
            "base/map-a.pk3x",
        ] {
            assert_eq!(
                game.check_files([path]),
                Err(FileRefusal::NotAllowed(path.into())),
                "{path}"
            );
        }
    }
    const SETTINGS_COMMAND: &str = r#"command = ["/bin/arena", "--port", "{port}", "+set", "dedicated", "{dedicated}", "+set", "fs_game", "{fs_game}"]"#;

    const SETTINGS: &str = r#"
[settings.dedicated]
default = "1"
values = ["1", "2"]

[settings.fs_game]
default = "baseq3"
free = true
"#;

    /// `VALID` with a command that names `dedicated` and `fs_game`, and `tables` after it.
    fn with_tables(tables: &str) -> Result<GameDefinition, String> {
        parse(&format!("{}\n{tables}", with("command", SETTINGS_COMMAND)))
    }

    fn with_settings() -> GameDefinition {
        with_tables(SETTINGS).unwrap()
    }

    fn settings(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn a_command_takes_each_setting_or_its_default() {
        let game = with_settings();
        let tail = |command: Vec<String>| command[1..].join(" ");
        assert_eq!(
            tail(game.command(105, &settings(&[])).unwrap()),
            "--port 105 +set dedicated 1 +set fs_game baseq3"
        );
        assert_eq!(
            tail(game.command(105, &settings(&[("dedicated", "2")])).unwrap()),
            "--port 105 +set dedicated 2 +set fs_game baseq3"
        );
        let both = settings(&[("dedicated", "2"), ("fs_game", "cpma")]);
        assert_eq!(
            tail(game.command(105, &both).unwrap()),
            "--port 105 +set dedicated 2 +set fs_game cpma"
        );
    }

    #[test]
    fn a_setting_the_game_does_not_declare_is_refused() {
        let refusal = with_settings().command(105, &settings(&[("sv_pure", "0")]));
        assert_eq!(refusal, Err(SettingRefusal::Unknown("sv_pure".into())));
        // `port` is a placeholder of the command, and still no setting.
        let refusal = with_settings().command(105, &settings(&[("port", "1")]));
        assert_eq!(refusal, Err(SettingRefusal::Unknown("port".into())));
    }

    #[test]
    fn a_value_outside_the_list_is_refused() {
        let refusal = with_settings().command(105, &settings(&[("dedicated", "3")]));
        assert_eq!(refusal, Err(SettingRefusal::BadValue("dedicated".into())));
    }

    #[test]
    fn a_free_value_follows_the_fixed_rule() {
        let game = with_settings();
        let longest = "v".repeat(64);
        for value in ["cpma", "osp-1.03", "A_b.c", "x-", &longest] {
            let command = game.command(105, &settings(&[("fs_game", value)]));
            assert_eq!(command.unwrap().last().unwrap(), value);
        }
        let too_long = "v".repeat(65);
        for value in [
            "", &too_long, "+quit", "a+b", "a b", "a;b", "a/b", "a\"b", "a\nb", ".", "..",
            ".hidden", "ä", "{port}",
        ] {
            assert_eq!(
                game.command(105, &settings(&[("fs_game", value)])),
                Err(SettingRefusal::BadValue("fs_game".into())),
                "{value:?}"
            );
        }
    }

    #[test]
    fn a_free_value_does_not_start_with_a_dash() {
        let refusal = with_settings().command(105, &settings(&[("fs_game", "--option")]));
        assert_eq!(refusal, Err(SettingRefusal::BadValue("fs_game".into())));
    }

    #[test]
    fn a_placeholder_inside_a_placeholder_is_refused() {
        let tables = "[settings.a]\ndefault = \"1\"\nfree = true\n\
                      [settings.b]\ndefault = \"1\"\nfree = true\n";
        for nested in ["X{b{a}}", "Y{a{port}}", "{a", "a}", "{}", "}{a}{"] {
            let command =
                format!(r#"command = ["/bin/arena", "{{port}}", "{{a}}", "{{b}}", "{nested}"]"#);
            let reason = parse(&format!("{}\n{tables}", with("command", &command))).err();
            assert_eq!(
                reason.as_deref(),
                Some("has an empty command or an unknown placeholder in it"),
                "{nested}"
            );
        }
        // Two placeholders and text in one argument are fine.
        let command = r#"command = ["/bin/arena", "{port}:{a}-{b}.{a}"]"#;
        let game = parse(&format!("{}\n{tables}", with("command", command))).unwrap();
        let command = game.command(105, &settings(&[("a", "x")])).unwrap();
        assert_eq!(command[1], "105:x-1.x");
    }

    #[test]
    fn a_definition_without_settings_loads_as_before() {
        let game = parse(VALID).unwrap();
        assert_eq!(
            game.command(105, &settings(&[])).unwrap(),
            ["/bin/arena", "--port", "105"]
        );
        assert_eq!(
            game.command(105, &settings(&[("dedicated", "2")])),
            Err(SettingRefusal::Unknown("dedicated".into()))
        );
    }

    #[test]
    fn a_definition_with_a_broken_setting_does_not_load() {
        let fs_game = "[settings.fs_game]\ndefault = \"baseq3\"\nfree = true\n";
        let dedicated = |body: &str| format!("{fs_game}[settings.dedicated]\n{body}");
        let either = "has a setting that needs either values or free = true";
        let value = "has a setting with a default or value that is not allowed";
        let long_name = format!(
            "[settings.{}]\ndefault = \"1\"\nfree = true\n",
            "n".repeat(65)
        );
        let cases = [
            (
                dedicated("default = \"1\"\nvalues = [\"1\"]\nfree = true\n"),
                either,
            ),
            (dedicated("default = \"1\"\n"), either),
            (dedicated("default = \"1\"\nfree = false\n"), either),
            (dedicated("default = \"1\"\nvalues = []\n"), either),
            (
                dedicated("default = \"3\"\nvalues = [\"1\", \"2\"]\n"),
                value,
            ),
            (
                dedicated("default = \"1\"\nvalues = [\"1\", \"+quit\"]\n"),
                value,
            ),
            (dedicated("default = \"a b\"\nfree = true\n"), value),
            (dedicated("default = \"\"\nfree = true\n"), value),
            (
                format!("{SETTINGS}[settings.port]\ndefault = \"1\"\nfree = true\n"),
                "has an invalid setting name",
            ),
            (
                format!("{SETTINGS}[settings.Dedicated]\ndefault = \"1\"\nfree = true\n"),
                "has an invalid setting name",
            ),
            (
                format!("{SETTINGS}[settings.fs-game]\ndefault = \"1\"\nfree = true\n"),
                "has an invalid setting name",
            ),
            (
                format!("{SETTINGS}{long_name}"),
                "has an invalid setting name",
            ),
            (
                format!("{SETTINGS}[settings.sv_pure]\ndefault = \"1\"\nfree = true\n"),
                "has a setting the command does not use",
            ),
            (
                fs_game.to_string(),
                "has an empty command or an unknown placeholder in it",
            ),
        ];
        for (tables, reason) in cases {
            assert_eq!(
                with_tables(&tables).err().as_deref(),
                Some(reason),
                "{tables}"
            );
        }
        let unknown_key = dedicated("default = \"1\"\nfree = true\npattern = \".*\"\n");
        let reason = with_tables(&unknown_key).err().expect("a refusal");
        assert!(reason.starts_with("is not valid TOML"), "{reason}");
    }
}
