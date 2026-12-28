/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The contract of a game package: the definition its image carries, the names a package
//! goes by and the registries an agent trusts.

use crate::artifacts::Globs;
use crate::containers::{ContainerError, Containers, Image};
use crate::logins::Logins;
use crate::printable::printable;
use crate::store::Packaged;
use gspawn_protocol::is_package_name;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::path::{Component, PathBuf};

/// The longest definition text taken, in bytes.
pub const MAX_DEFINITION_BYTES: usize = 65536;

/// One game, as its package describes it.
pub struct Definition {
    pub console: gcon::Game,
    pub ports: RangeInclusive<u16>,
    /// The uid and gid the container runs as when the agent is root. The uid is not 0.
    pub user: (u32, u32),
    /// Where the server directory is mounted in the container.
    pub data_dir: String,
    /// Where the broker's config text is written, relative to the server directory.
    pub config_path: PathBuf,
    /// The files the server leaves behind, relative to the server directory.
    pub artifacts: Globs,
    /// Absolute path in the container where the agent's own config file is mounted read-only.
    pub agent_config_mount: String,
    pub ready_command: String,
    pub quit_command: String,
    /// The container's arguments, each as the pieces it is put together from.
    command: Vec<Vec<Piece>>,
    password_line: String,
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

/// The container's argument list with the spawn's settings in it, waiting for the port.
pub struct Command {
    /// Each argument as the texts between its `{port}` placeholders.
    args: Vec<Vec<String>>,
}

impl Command {
    /// The argument list for a server on `port`.
    pub fn on(self, port: u16) -> Vec<String> {
        let port = port.to_string();
        (self.args.iter()).map(|texts| texts.join(&port)).collect()
    }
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

impl Definition {
    /// Checks the spawn's `settings` and fills them into the container's argument list.
    /// A setting the spawn leaves out takes its default.
    /// A refusal holds for every port, so the settings can be checked before a port is taken.
    pub fn command(&self, settings: &BTreeMap<String, String>) -> Result<Command, SettingRefusal> {
        for (name, value) in settings {
            let Some(setting) = self.settings.get(name) else {
                return Err(SettingRefusal::Unknown(name.clone()));
            };
            if !setting.admits(value) {
                return Err(SettingRefusal::BadValue(name.clone()));
            }
        }
        let filled = |arg: &Vec<Piece>| {
            let mut around_port = Vec::new();
            let mut text = String::new();
            for piece in arg {
                match piece {
                    Piece::Text(piece) => text.push_str(piece),
                    Piece::Port => around_port.push(std::mem::take(&mut text)),
                    // `parse` keeps only pieces that name a declared setting.
                    Piece::Setting(name) => {
                        text.push_str(settings.get(name).unwrap_or(&self.settings[name].default))
                    }
                }
            }
            around_port.push(text);
            around_port
        };
        Ok(Command {
            args: self.command.iter().map(filled).collect(),
        })
    }

    /// The text of the agent's own config file. Holds the password.
    pub fn agent_config(&self, password: &str) -> String {
        format!("{}\n", self.password_line.replace("{password}", password))
    }

    /// Checks `text` as a definition. The error is fixed text, with the line and column of a
    /// TOML error, and never repeats the input.
    pub fn parse(text: &str) -> Result<Definition, String> {
        if text.len() > MAX_DEFINITION_BYTES {
            return Err(format!("is larger than {MAX_DEFINITION_BYTES} bytes"));
        }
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
        let Some(user) = user.filter(|(uid, gid)| *uid != 0 && *gid != 0) else {
            return Err("has a user that is not a numeric uid:gid without a 0".into());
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
        let artifacts = Globs::parse(&raw.artifacts)?;
        Ok(Definition {
            console,
            ports: raw.ports.first..=raw.ports.last,
            user,
            data_dir: raw.data_dir,
            config_path: raw.config_path,
            artifacts,
            agent_config_mount: raw.agent_config_mount,
            ready_command: raw.ready_command,
            quit_command: raw.quit_command,
            command,
            password_line: raw.password_line,
            settings,
        })
    }
}

/// The file's shape. Unknown keys are refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    console: String,
    ports: RawPorts,
    user: String,
    data_dir: String,
    config_path: PathBuf,
    #[serde(default)]
    artifacts: Vec<String>,
    agent_config_mount: String,
    ready_command: String,
    quit_command: String,
    password_line: String,
    command: Vec<String>,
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
struct RawPorts {
    first: u16,
    last: u16,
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

/// Whether `host` can start a trusted prefix: no `/`, no whitespace, no uppercase letter,
/// and it holds a `.` or a `:` or is `localhost`.
pub fn is_registry_host(host: &str) -> bool {
    !host.contains(|c: char| c == '/' || c.is_whitespace() || c.is_uppercase())
        && (host.contains(['.', ':']) || host == "localhost")
}

/// The first `/`-separated component of `name`: the registry host of a prefix or an image name.
pub fn host_of(name: &str) -> &str {
    name.split('/').next().unwrap_or_default()
}

/// The registry prefixes an agent trusts, in the order it tries them.
/// A prefix is a registry host, perhaps followed by a path: `ghcr.io/no42-org`.
pub struct Registries {
    prefixes: Vec<String>,
}

impl Registries {
    /// Checks each prefix.
    /// A prefix starts with a registry host: its first `/`-separated component holds a `.`
    /// or a `:`, or is `localhost`.
    /// A prefix is not empty, does not end in `/`, holds no `//` and holds no whitespace or
    /// uppercase letter.
    /// No prefix at all is valid: the agent then trusts no registry.
    /// A refusal names the prefix, made printable.
    pub fn new(prefixes: Vec<String>) -> Result<Registries, String> {
        for prefix in &prefixes {
            let has_host = is_registry_host(host_of(prefix));
            let plain = !prefix.split('/').any(str::is_empty)
                && !prefix.contains(|c: char| c.is_whitespace() || c.is_uppercase());
            if !has_host || !plain {
                return Err(format!(
                    "the registry prefix \"{}\" must be lowercase text without whitespace, \
                     must not end in / or hold //, and must start with a registry host",
                    printable(prefix)
                ));
            }
        }
        Ok(Registries { prefixes })
    }

    /// The prefixes as the owner wrote them, in order.
    pub fn prefixes(&self) -> &[String] {
        &self.prefixes
    }

    /// The registry host of each prefix, without repeats, in the order of the prefixes.
    pub fn hosts(&self) -> Vec<String> {
        let mut hosts: Vec<String> = Vec::new();
        for host in self.prefixes.iter().map(|prefix| host_of(prefix)) {
            if !hosts.iter().any(|seen| seen == host) {
                hosts.push(host.to_string());
            }
        }
        hosts
    }

    /// The images that may hold `package`, one per prefix, in the order of the prefixes.
    pub fn images(&self, package: &str) -> Vec<String> {
        (self.prefixes.iter())
            .map(|prefix| format!("{prefix}/{package}"))
            .collect()
    }

    /// The package name of `image`, when `image` is a package under one of the prefixes.
    /// `image` is a name as Docker lists it on the box.
    pub fn package_of<'a>(&self, image: &'a str) -> Option<&'a str> {
        // An official image of Docker Hub is listed without a path.
        let (path, package) = image.rsplit_once('/').unwrap_or(("", image));
        let trusted = self.prefixes.iter().any(|prefix| listed(prefix) == path);
        (trusted && is_package_name(package)).then_some(package)
    }
}

/// `prefix` as Docker spells it in the name of an image on the box.
/// Docker leaves the host of Docker Hub out of such a name, and `library` after that host.
fn listed(prefix: &str) -> &str {
    let hub = ["docker.io", "index.docker.io"]
        .iter()
        .find_map(|host| prefix.strip_prefix(host));
    match hub {
        Some("" | "/library") => "",
        Some(path) if path.starts_with('/') => &path[1..],
        _ => prefix,
    }
}

/// A package on the box: its image and the definition the image carries.
pub struct Package {
    /// The image and the definition text, as a server's record keeps them.
    pub packaged: Packaged,
    pub definition: Definition,
}

/// Why a package did not resolve. The text is the message for the broker.
#[derive(Debug, PartialEq)]
pub enum ResolveError {
    /// No trusted registry has the image, or Docker could not look.
    NotFound(String),
    /// The image has no valid definition label.
    NoDefinition(String),
}

/// Finds the image of `package` under the trusted prefixes, in their order.
/// The images on the box come first. Only when none is there does it pull each prefix in turn,
/// each with the login `logins` holds for its host. A pull waits for the first welcome.
/// The first image found is final: its label decides, and no later prefix is tried.
/// A failed lookup ends the call without a pull.
/// When every pull fails, the error names the first failure.
/// A `package` that is not a package name is not found, and Docker is not asked.
pub async fn resolve(
    containers: &impl Containers,
    registries: &Registries,
    logins: &Logins,
    package: &str,
) -> Result<Package, ResolveError> {
    if !is_package_name(package) {
        return Err(ResolveError::NotFound(format!(
            "{} is not a package name",
            printable(package)
        )));
    }
    let names = registries.images(package);
    if names.is_empty() {
        return Err(ResolveError::NotFound("no trusted registry is set".into()));
    }
    let lookup_failed = |e: ContainerError| ResolveError::NotFound(e.to_string());
    if let Some((name, image)) =
        (on_the_box(containers, registries, package).await).map_err(lookup_failed)?
    {
        return with_definition(&name, image);
    }
    let mut first_pull_error = None;
    for name in &names {
        let login = logins.for_image(name).await;
        match containers.pull(name, login.as_ref()).await {
            Ok(()) => {
                if let Some(image) = containers.image(name).await.map_err(lookup_failed)? {
                    return with_definition(name, image);
                }
            }
            Err(e) => {
                first_pull_error.get_or_insert(e.to_string());
            }
        }
    }
    Err(ResolveError::NotFound(first_pull_error.unwrap_or_else(
        || format!("no trusted registry has the package {}", printable(package)),
    )))
}

/// The packages on the box that `resolve` gives without a pull, sorted and without repeats.
pub async fn runnable(
    containers: &impl Containers,
    registries: &Registries,
) -> Result<Vec<String>, ContainerError> {
    let labelled = containers.packaged().await?;
    let mut names: Vec<&str> = (labelled.iter())
        .filter_map(|(image, _)| registries.package_of(image))
        .collect();
    names.sort_unstable();
    names.dedup();
    let mut runnable = Vec::new();
    for package in names {
        // A labelled image does not decide when an earlier prefix has the name too.
        if let Some((name, image)) = on_the_box(containers, registries, package).await?
            && with_definition(&name, image).is_ok()
        {
            runnable.push(package.to_owned());
        }
    }
    Ok(runnable)
}

/// The image of `package` on the box and its name: the one under the earliest prefix that
/// has it.
async fn on_the_box(
    containers: &impl Containers,
    registries: &Registries,
    package: &str,
) -> Result<Option<(String, Image)>, ContainerError> {
    for name in registries.images(package) {
        if let Some(image) = containers.image(&name).await? {
            return Ok(Some((name, image)));
        }
    }
    Ok(None)
}

/// The package that `image`, found under `name`, makes.
fn with_definition(name: &str, image: Image) -> Result<Package, ResolveError> {
    let text = image
        .definition
        .ok_or_else(|| ResolveError::NoDefinition("the image has no definition label".into()))?;
    let definition = Definition::parse(&text)
        .map_err(|reason| ResolveError::NoDefinition(format!("the definition {reason}")))?;
    Ok(Package {
        packaged: Packaged {
            image: name.into(),
            image_id: image.id,
            definition: text,
        },
        definition,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::servers::fakes::{Call, FakeContainers};
    use gspawn_protocol::RegistryLogin;

    const OPENARENA: &str = include_str!("../../../packages/openarena/gspawn.toml");
    const QUAKE3: &str = include_str!("../../../packages/quake3/gspawn.toml");

    const DEF: &str = OPENARENA;

    const VALID: &str = r#"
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
    fn the_shipped_openarena_definition_parses() {
        let definition = Definition::parse(OPENARENA).unwrap();
        assert_eq!(definition.ports, 27960..=27999);
        assert_eq!(definition.user, (10001, 10001));
        assert!(definition.artifacts.matches("baseoa/games.log"));
    }

    #[test]
    fn the_shipped_quake3_definition_parses() {
        let definition = Definition::parse(QUAKE3).unwrap();
        assert_eq!(definition.ports, 27960..=27999);
        let settings = BTreeMap::from([("dedicated".to_owned(), "2".to_owned())]);
        let command = definition.command(&settings).unwrap().on(27961).join(" ");
        assert!(command.contains("+set dedicated 2"), "{command}");
        assert!(command.contains("+set net_port 27961"), "{command}");
        // The password file runs last, so its password wins over one in the config.
        assert!(
            command.ends_with("+exec server.cfg +exec gspawn.cfg"),
            "{command}"
        );
    }

    #[test]
    fn a_definition_without_artifacts_has_none() {
        let definition = Definition::parse(VALID).unwrap();
        assert_eq!(definition.artifacts, Globs::default());
    }

    #[test]
    fn a_definition_carries_its_artifacts() {
        let text = format!("{VALID}\nartifacts = [\"logs/*.log\", \"demos/**\"]\n");
        let definition = Definition::parse(&text).unwrap();
        assert!(definition.artifacts.matches("logs/a.log"));
        assert!(definition.artifacts.matches("demos/x/y"));
        assert!(!definition.artifacts.matches("logs/a.txt"));
    }

    #[test]
    fn a_refused_glob_makes_the_definition_unreadable() {
        let text = format!("{VALID}\nartifacts = [\"../x\"]\n");
        let reason = Definition::parse(&text).err().expect("a refusal");
        assert!(reason.starts_with("has an artifacts glob"), "{reason}");
    }

    #[test]
    fn the_command_carries_the_port_twice_and_no_password() {
        let game = Definition::parse(OPENARENA).unwrap();
        let command = game.command(&BTreeMap::new()).unwrap().on(27961);
        assert_eq!(command.iter().filter(|a| *a == "27961").count(), 2);
        assert!(!command.iter().any(|a| a.contains("Xy12")));
        assert_eq!(game.agent_config("Xy12"), "set rconpassword \"Xy12\"\n");
    }

    #[test]
    fn each_key_that_left_the_contract_is_refused() {
        for line in [
            "name = \"openarena\"",
            "version = \"1\"",
            "image = \"x/y:1\"",
            "content_dir = \"/data\"",
            "allowed_files = [\"baseoa/*.pk3\"]",
            "required_files = []",
        ] {
            let reason = Definition::parse(&format!("{line}\n{OPENARENA}"))
                .err()
                .unwrap();
            assert!(
                reason.starts_with("is not valid TOML or has a wrong or unknown key"),
                "{line}: {reason}"
            );
        }
    }

    #[test]
    fn a_definition_past_the_size_limit_is_refused_and_not_repeated() {
        let filled = |bytes: usize| {
            let comment = format!("{OPENARENA}\n# ");
            format!("{comment}{}", "x".repeat(bytes - comment.len()))
        };
        assert!(Definition::parse(&filled(MAX_DEFINITION_BYTES)).is_ok());
        assert_eq!(
            Definition::parse(&filled(MAX_DEFINITION_BYTES + 1))
                .err()
                .unwrap(),
            "is larger than 65536 bytes"
        );
    }

    #[test]
    fn a_prefix_needs_a_registry_host() {
        for good in [
            "registry.example.org/games",
            "ghcr.io/no42-org",
            "localhost/games",
            "registry:5000",
            "localhost",
        ] {
            assert!(Registries::new(vec![good.into()]).is_ok(), "{good}");
        }
        for bad in [
            "games",
            "games/arena",
            "games/a.b",
            "games/localhost",
            "",
            "registry.example.org/games/",
            "Registry.example.org/games",
            "registry.example.org/ games",
            "ghcr.io//x",
            "Ghcr.io/\u{1b}[2J",
        ] {
            let reason = Registries::new(vec![bad.into()]).err().unwrap();
            let named = format!("the registry prefix \"{}\" ", printable(bad));
            assert!(reason.starts_with(&named), "{bad:?}: {reason}");
        }
    }

    #[test]
    fn hosts_are_the_first_component_of_each_prefix_without_repeats() {
        let r = Registries::new(vec![
            "registry.test/games".into(),
            "localhost:5099".into(),
            "registry.test/other".into(),
        ])
        .unwrap();
        assert_eq!(r.hosts(), ["registry.test", "localhost:5099"]);
    }

    #[test]
    fn no_prefix_at_all_is_valid_and_trusts_nothing() {
        let registries = Registries::new(Vec::new()).unwrap();
        assert!(registries.images("quake3-ioq3:1").is_empty());
        assert_eq!(
            registries.package_of("ghcr.io/no42-org/quake3-ioq3:1"),
            None
        );
    }

    #[test]
    fn images_follow_the_order_of_the_prefixes() {
        let registries = Registries::new(vec![
            "ghcr.io/no42-org".into(),
            "registry.example.org/games".into(),
        ])
        .unwrap();
        assert_eq!(
            registries.images("quake3-ioq3:1"),
            [
                "ghcr.io/no42-org/quake3-ioq3:1",
                "registry.example.org/games/quake3-ioq3:1"
            ]
        );
        assert_eq!(
            registries.package_of("registry.example.org/games/quake3-ioq3:1"),
            Some("quake3-ioq3:1")
        );
        assert_eq!(
            registries.package_of("registry.example.org/games/sub/quake3-ioq3:1"),
            None
        );
        assert_eq!(registries.package_of("docker.io/games/quake3-ioq3:1"), None);
        assert_eq!(
            registries.package_of("registry.example.org/games/quake3-ioq3"),
            None
        );
    }

    #[test]
    fn a_docker_hub_package_is_known_by_the_name_docker_lists() {
        for (prefix, listed) in [
            ("docker.io/games", "games/arena:1"),
            ("index.docker.io/games", "games/arena:1"),
            ("docker.io/library", "arena:1"),
            ("docker.io", "arena:1"),
        ] {
            let registries = Registries::new(vec![prefix.into()]).unwrap();
            assert_eq!(registries.package_of(listed), Some("arena:1"), "{prefix}");
            assert_eq!(registries.package_of("other/arena:1"), None, "{prefix}");
        }
        // A host that only starts like Docker Hub keeps its name on the box.
        let other = Registries::new(vec!["docker.io.example/games".into()]).unwrap();
        assert_eq!(other.package_of("games/arena:1"), None);
        assert_eq!(
            other.package_of("docker.io.example/games/arena:1"),
            Some("arena:1")
        );
        assert_eq!(two().package_of("arena:1"), None);
    }

    #[test]
    fn each_invalid_definition_is_refused() {
        let cases = [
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
            ("group root", with("user", "user = \"1:0\"")),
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
            assert!(Definition::parse(text).is_err(), "{what}");
        }
        // The unchanged base is valid, so each case above fails for its own reason.
        assert!(Definition::parse(VALID).is_ok());
    }

    #[test]
    fn a_toml_error_names_its_line_and_column_and_not_the_text() {
        let text = VALID.replace("quit_command = \"quit\"", "quit_command = = \"s3cret\"");
        let reason = Definition::parse(&text).err().expect("a refusal");
        assert!(reason.contains("line 9, column 16"), "{reason}");
        assert!(!reason.contains("s3cret"), "{reason}");
        let unknown = format!("{VALID}surprise = \"s3cret\"\n");
        let reason = Definition::parse(&unknown).err().expect("a refusal");
        assert!(reason.contains("line 12, column 1"), "{reason}");
        assert!(
            !reason.contains("s3cret") && !reason.contains("surprise"),
            "{reason}"
        );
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
    fn with_tables(tables: &str) -> Result<Definition, String> {
        Definition::parse(&format!("{}\n{tables}", with("command", SETTINGS_COMMAND)))
    }

    fn with_settings() -> Definition {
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
            tail(game.command(&settings(&[])).unwrap().on(105)),
            "--port 105 +set dedicated 1 +set fs_game baseq3"
        );
        assert_eq!(
            tail(
                game.command(&settings(&[("dedicated", "2")]))
                    .unwrap()
                    .on(105)
            ),
            "--port 105 +set dedicated 2 +set fs_game baseq3"
        );
        let both = settings(&[("dedicated", "2"), ("fs_game", "cpma")]);
        assert_eq!(
            tail(game.command(&both).unwrap().on(105)),
            "--port 105 +set dedicated 2 +set fs_game cpma"
        );
    }

    #[test]
    fn a_setting_the_game_does_not_declare_is_refused() {
        let refusal = with_settings()
            .command(&settings(&[("sv_pure", "0")]))
            .map(|c| c.on(105));
        assert_eq!(refusal, Err(SettingRefusal::Unknown("sv_pure".into())));
        // `port` is a placeholder of the command, and still no setting.
        let refusal = with_settings()
            .command(&settings(&[("port", "1")]))
            .map(|c| c.on(105));
        assert_eq!(refusal, Err(SettingRefusal::Unknown("port".into())));
    }

    #[test]
    fn a_value_outside_the_list_is_refused() {
        let refusal = with_settings()
            .command(&settings(&[("dedicated", "3")]))
            .map(|c| c.on(105));
        assert_eq!(refusal, Err(SettingRefusal::BadValue("dedicated".into())));
    }

    #[test]
    fn a_free_value_follows_the_fixed_rule() {
        let game = with_settings();
        let longest = "v".repeat(64);
        for value in ["cpma", "osp-1.03", "A_b.c", "x-", &longest] {
            let command = game
                .command(&settings(&[("fs_game", value)]))
                .map(|c| c.on(105));
            assert_eq!(command.unwrap().last().unwrap(), value);
        }
        let too_long = "v".repeat(65);
        for value in [
            "", &too_long, "+quit", "a+b", "a b", "a;b", "a/b", "a\"b", "a\nb", ".", "..",
            ".hidden", "ä", "{port}",
        ] {
            assert_eq!(
                game.command(&settings(&[("fs_game", value)]))
                    .map(|c| c.on(105)),
                Err(SettingRefusal::BadValue("fs_game".into())),
                "{value:?}"
            );
        }
    }

    #[test]
    fn a_free_value_does_not_start_with_a_dash() {
        let refusal = with_settings()
            .command(&settings(&[("fs_game", "--option")]))
            .map(|c| c.on(105));
        assert_eq!(refusal, Err(SettingRefusal::BadValue("fs_game".into())));
    }

    #[test]
    fn a_placeholder_inside_a_placeholder_is_refused() {
        let tables = "[settings.a]\ndefault = \"1\"\nfree = true\n\
                      [settings.b]\ndefault = \"1\"\nfree = true\n";
        for nested in ["X{b{a}}", "Y{a{port}}", "{a", "a}", "{}", "}{a}{"] {
            let command =
                format!(r#"command = ["/bin/arena", "{{port}}", "{{a}}", "{{b}}", "{nested}"]"#);
            let reason =
                Definition::parse(&format!("{}\n{tables}", with("command", &command))).err();
            assert_eq!(
                reason.as_deref(),
                Some("has an empty command or an unknown placeholder in it"),
                "{nested}"
            );
        }
        // Two placeholders and text in one argument are fine.
        let command = r#"command = ["/bin/arena", "{port}:{a}-{b}.{a}"]"#;
        let game = Definition::parse(&format!("{}\n{tables}", with("command", command))).unwrap();
        let command = game.command(&settings(&[("a", "x")])).unwrap().on(105);
        assert_eq!(command[1], "105:x-1.x");
    }

    #[test]
    fn a_definition_without_settings_loads_as_before() {
        let game = Definition::parse(VALID).unwrap();
        assert_eq!(
            game.command(&settings(&[])).unwrap().on(105),
            ["/bin/arena", "--port", "105"]
        );
        assert_eq!(
            game.command(&settings(&[("dedicated", "2")]))
                .map(|c| c.on(105)),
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

    fn two() -> Registries {
        Registries::new(vec!["a.example/x".into(), "b.example/y".into()]).unwrap()
    }

    /// Logins for the hosts of `two()` after a welcome that carried `sent`.
    fn welcomed(sent: Vec<RegistryLogin>) -> Logins {
        let logins = Logins::new(two().hosts());
        logins.welcomed(sent);
        logins
    }

    /// Logins after a welcome without any.
    fn anonymous() -> Logins {
        welcomed(Vec::new())
    }

    fn login(registry: &str, username: &str, password: &str) -> RegistryLogin {
        RegistryLogin {
            registry: registry.into(),
            username: username.into(),
            password: password.into(),
        }
    }

    #[tokio::test]
    async fn a_pull_sends_the_login_of_its_prefix_and_none_for_another() {
        let c = FakeContainers::new();
        // The first pull fails: the fake has nothing under that name.
        c.offer("b.example/y/arena:1", "sha256:b1", Some(DEF));
        let logins = welcomed(vec![login("a.example", "u", "p")]);
        assert!(resolve(&c, &two(), &logins, "arena:1").await.is_ok());
        let pulls: Vec<_> = (c.calls().into_iter())
            .filter(|call| matches!(call, Call::Pull(..)))
            .collect();
        assert_eq!(
            pulls,
            [
                Call::Pull("a.example/x/arena:1".into(), Some("u".into())),
                Call::Pull("b.example/y/arena:1".into(), None)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_image_on_the_box_needs_no_welcome() {
        let c = FakeContainers::new();
        c.add_image("b.example/y/arena:1", "sha256:b1", Some(DEF));
        let never_welcomed = Logins::new(two().hosts());
        let registries = two();
        let resolved = resolve(&c, &registries, &never_welcomed, "arena:1");
        let resolved = tokio::time::timeout(std::time::Duration::from_secs(3600), resolved)
            .await
            .expect("no wait for a welcome");
        assert!(resolved.is_ok());
        assert!(c.calls().iter().all(|call| !matches!(call, Call::Pull(..))));
    }

    #[tokio::test]
    async fn a_password_reaches_the_pull_unchanged() {
        // No escaping and no trimming on the way: Docker takes the password as it came.
        let c = FakeContainers::new();
        c.offer("a.example/x/arena:1", "sha256:a1", Some(DEF));
        let logins = welcomed(vec![login("a.example", "u", "p\"a\nß")]);
        assert!(resolve(&c, &two(), &logins, "arena:1").await.is_ok());
        assert_eq!(c.pull_passwords(), [Some("p\"a\nß".to_string())]);
    }

    #[tokio::test]
    async fn a_package_is_runnable_when_resolve_gives_it_without_a_pull() {
        let c = FakeContainers::new();
        c.add_image("b.example/y/arena:1", "sha256:b1", Some(DEF));
        c.add_image("a.example/x/arena:1", "sha256:a1", Some(DEF));
        c.add_image("b.example/y/zone:2", "sha256:b2", Some(DEF));
        c.add_image("b.example/y/broken:1", "sha256:b3", Some("nope"));
        c.add_image("other.example/arena:9", "sha256:o1", Some(DEF));
        // The earlier prefix decides, and its image has no valid definition.
        c.add_image("b.example/y/shadowed:1", "sha256:b4", Some(DEF));
        c.add_image("a.example/x/shadowed:1", "sha256:a4", None);
        assert_eq!(runnable(&c, &two()).await.unwrap(), ["arena:1", "zone:2"]);
    }

    #[tokio::test]
    async fn the_first_failed_pull_is_the_one_reported() {
        let c = FakeContainers::new();
        assert_eq!(
            resolve(&c, &two(), &anonymous(), "arena:1")
                .await
                .err()
                .unwrap(),
            ResolveError::NotFound("pull access denied for a.example/x/arena:1".into())
        );
    }

    #[tokio::test]
    async fn an_image_on_the_box_is_used_without_a_pull() {
        let c = FakeContainers::new();
        c.add_image("b.example/y/arena:1", "sha256:b1", Some(DEF));
        let package = resolve(&c, &two(), &anonymous(), "arena:1")
            .await
            .ok()
            .unwrap()
            .packaged;
        assert_eq!(
            (package.image.as_str(), package.image_id.as_str()),
            ("b.example/y/arena:1", "sha256:b1")
        );
        assert!(c.calls().iter().all(|call| !matches!(call, Call::Pull(..))));
    }

    #[tokio::test]
    async fn the_first_prefix_wins_on_the_box_and_by_pull() {
        let c = FakeContainers::new();
        c.add_image("a.example/x/arena:1", "sha256:a1", Some(DEF));
        c.add_image("b.example/y/arena:1", "sha256:b1", Some(DEF));
        assert_eq!(
            resolve(&c, &two(), &anonymous(), "arena:1")
                .await
                .ok()
                .unwrap()
                .packaged
                .image_id,
            "sha256:a1"
        );

        let c = FakeContainers::new();
        c.offer("b.example/y/arena:1", "sha256:b1", Some(DEF));
        assert_eq!(
            resolve(&c, &two(), &anonymous(), "arena:1")
                .await
                .ok()
                .unwrap()
                .packaged
                .image,
            "b.example/y/arena:1"
        );
        let pulls: Vec<_> = (c.calls().into_iter())
            .filter(|call| matches!(call, Call::Pull(..)))
            .collect();
        assert_eq!(
            pulls,
            [
                Call::Pull("a.example/x/arena:1".into(), None),
                Call::Pull("b.example/y/arena:1".into(), None)
            ]
        );
    }

    #[tokio::test]
    async fn no_image_anywhere_is_not_found() {
        let c = FakeContainers::new();
        assert!(matches!(
            resolve(&c, &two(), &anonymous(), "arena:1").await,
            Err(ResolveError::NotFound(_))
        ));
        let none = Registries::new(Vec::new()).unwrap();
        let Err(ResolveError::NotFound(message)) =
            resolve(&c, &none, &anonymous(), "arena:1").await
        else {
            panic!()
        };
        assert_eq!(message, "no trusted registry is set");
    }

    #[tokio::test]
    async fn a_name_that_is_no_package_name_asks_docker_nothing() {
        for name in ["../x:1", "a/b:1", "arena"] {
            let c = FakeContainers::new();
            assert!(
                matches!(
                    resolve(&c, &two(), &anonymous(), name).await,
                    Err(ResolveError::NotFound(_))
                ),
                "{name}"
            );
            assert!(
                (c.calls().iter()).all(|call| !matches!(call, Call::Image(_) | Call::Pull(..))),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_lookup_is_not_read_as_a_missing_image() {
        let c = FakeContainers::new();
        c.offer("a.example/x/arena:1", "sha256:a1", Some(DEF));
        c.fail_images(1);
        assert!(matches!(
            resolve(&c, &two(), &anonymous(), "arena:1").await,
            Err(ResolveError::NotFound(_))
        ));
        assert!(c.calls().iter().all(|call| !matches!(call, Call::Pull(..))));
    }

    #[tokio::test]
    async fn a_missing_or_invalid_label_is_no_definition() {
        let c = FakeContainers::new();
        c.add_image("a.example/x/arena:1", "sha256:a1", None);
        let Err(ResolveError::NoDefinition(message)) =
            resolve(&c, &two(), &anonymous(), "arena:1").await
        else {
            panic!()
        };
        assert_eq!(message, "the image has no definition label");

        let c = FakeContainers::new();
        c.add_image("a.example/x/arena:1", "sha256:a1", Some("name = \"x\""));
        let Err(ResolveError::NoDefinition(message)) =
            resolve(&c, &two(), &anonymous(), "arena:1").await
        else {
            panic!()
        };
        assert!(
            message.starts_with("the definition is not valid TOML or has a wrong or unknown key")
        );
    }
}
