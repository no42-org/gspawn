/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The registry logins the broker sent, kept for the pulls of images.

use crate::packages::{host_of, is_registry_host};
use crate::printable::printable;
use gspawn_protocol::RegistryLogin;
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{info, warn};

/// The most logins a welcome may use.
const MAX_LOGINS: usize = 16;
/// The longest registry, user name or password, in bytes.
const MAX_TEXT: usize = 4096;

/// The registry logins the broker sent with its last welcome. Kept in memory only.
pub struct Logins {
    trusted_hosts: Vec<String>,
    /// `None` until the first welcome.
    current: watch::Sender<Option<Arc<Vec<RegistryLogin>>>>,
}

impl Logins {
    /// `trusted_hosts` are the hosts a pull can go to. A login for another host is never used.
    pub fn new(trusted_hosts: Vec<String>) -> Logins {
        Logins {
            trusted_hosts,
            current: watch::Sender::new(None),
        }
    }

    /// Replaces the whole list with what a welcome carried. An empty list clears it.
    /// Uses the first 16 logins. Ignores a login with an invalid `registry`, an empty
    /// `username` or `password`, or a text longer than 4096 bytes, and a second login for
    /// a host. Each of these is a warning that names the registry text at most.
    /// Logs once at `info` each host that has a login and is not trusted.
    pub fn welcomed(&self, logins: Vec<RegistryLogin>) {
        if logins.len() > MAX_LOGINS {
            warn!(
                "registry logins past the first {MAX_LOGINS} are ignored: {}",
                logins.len() - MAX_LOGINS
            );
        }
        let mut kept: Vec<RegistryLogin> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for mut login in logins.into_iter().take(MAX_LOGINS) {
            // A host name has no case, so the list holds it in lowercase.
            login.registry.make_ascii_lowercase();
            let shown = printable(&login.registry);
            if let Err(reason) = check(&login) {
                warn!("ignored the registry login for \"{shown}\": {reason}");
            } else if seen.contains(&login.registry) {
                warn!("ignored a second registry login for \"{shown}\"");
            } else {
                seen.push(login.registry.clone());
                if self.trusted_hosts.contains(&login.registry) {
                    kept.push(login);
                } else {
                    info!("no registry login for \"{shown}\" is used: the host is not trusted");
                }
            }
        }
        self.current.send_replace(Some(Arc::new(kept)));
    }

    /// The host of each login of the last welcome, sorted. Empty before the first welcome.
    pub fn hosts(&self) -> Vec<String> {
        let current = self.current.borrow();
        let mut hosts: Vec<String> = (current.iter().flat_map(|list| list.iter()))
            .map(|login| login.registry.clone())
            .collect();
        hosts.sort();
        hosts
    }

    /// The login to send with a pull of `image`, a name that starts with a registry host.
    /// `None` means the pull is anonymous.
    /// Waits until the first `welcomed` of this process.
    pub async fn for_image(&self, image: &str) -> Option<RegistryLogin> {
        let host = host_of(image);
        let mut current = self.current.subscribe();
        let ready = current.wait_for(Option::is_some).await.ok()?;
        let list = ready.as_ref()?;
        // Both are lowercase: the list by `welcomed`, the image by the rule of trusted prefixes.
        list.iter().find(|l| l.registry == host).cloned()
    }
}

/// Why `login`, whose registry is in lowercase, cannot be used.
fn check(login: &RegistryLogin) -> Result<(), &'static str> {
    if !is_registry_host(&login.registry) {
        Err("the registry is no host")
    } else if login.username.is_empty() || login.password.is_empty() {
        Err("the user name or the password is empty")
    } else if [&login.registry, &login.username, &login.password]
        .iter()
        .any(|text| text.len() > MAX_TEXT)
    {
        Err("a text is too long")
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_logs::Logs;
    use std::time::Duration;
    use tracing_subscriber::EnvFilter;

    fn login(registry: &str, username: &str, password: &str) -> RegistryLogin {
        RegistryLogin {
            registry: registry.into(),
            username: username.into(),
            password: password.into(),
        }
    }

    fn logins() -> Logins {
        Logins::new(vec!["registry.test".into(), "localhost:5099".into()])
    }

    const ARENA: &str = "registry.test/games/arena:1";
    const LOCAL: &str = "localhost:5099/arena:1";

    #[tokio::test(start_paused = true)]
    async fn a_login_for_an_untrusted_host_is_never_handed_out() {
        let logins = logins();
        logins.welcomed(vec![login("untrusted.test", "u", "p")]);
        assert_eq!(logins.for_image("untrusted.test/games/arena:1").await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pull_gets_the_login_of_its_host() {
        let logins = logins();
        let a = login("registry.test", "u", "p");
        logins.welcomed(vec![a.clone()]);
        assert_eq!(logins.for_image(ARENA).await, Some(a));
        assert_eq!(logins.for_image(LOCAL).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_welcome_replaces_the_list() {
        let logins = logins();
        let b = login("localhost:5099", "u", "p");
        logins.welcomed(vec![login("registry.test", "u", "p")]);
        logins.welcomed(vec![b.clone()]);
        assert_eq!(logins.for_image(ARENA).await, None);
        assert_eq!(logins.for_image(LOCAL).await, Some(b));
    }

    #[tokio::test(start_paused = true)]
    async fn a_welcome_without_logins_clears_the_list() {
        let logins = logins();
        logins.welcomed(vec![login("registry.test", "u", "p")]);
        logins.welcomed(Vec::new());
        assert_eq!(logins.for_image(ARENA).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn for_image_waits_for_the_first_welcome() {
        let logins = Arc::new(logins());
        let waiting = {
            let logins = logins.clone();
            tokio::spawn(async move { logins.for_image(ARENA).await })
        };
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert!(!waiting.is_finished());
        logins.welcomed(Vec::new());
        assert_eq!(waiting.await.unwrap(), None);
    }

    #[test]
    fn hosts_are_those_of_the_kept_logins_sorted() {
        let logins = logins();
        assert!(logins.hosts().is_empty());
        logins.welcomed(vec![
            login("registry.test", "u", "p"),
            login("untrusted.test", "u", "p"),
            login("localhost:5099", "u", "p"),
        ]);
        assert_eq!(logins.hosts(), ["localhost:5099", "registry.test"]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_host_is_compared_without_case() {
        let logins = logins();
        logins.welcomed(vec![login("Registry.Test", "u", "p")]);
        assert!(logins.for_image(ARENA).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_registry_that_is_no_host_is_ignored() {
        for registry in [
            "https://registry.test",
            "registry.test/games",
            "",
            "registry test",
            "registry",
        ] {
            let logins = logins();
            let other = login("localhost:5099", "u2", "p2");
            logins.welcomed(vec![login(registry, "u", "p"), other.clone()]);
            assert_eq!(logins.for_image(ARENA).await, None, "{registry}");
            assert_eq!(logins.for_image(LOCAL).await, Some(other), "{registry}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_login_without_a_registry_is_ignored_with_a_warning() {
        let logs = Logs::default();
        let _guard = tracing::subscriber::set_default(logs.subscriber(EnvFilter::new("info")));
        let read: RegistryLogin =
            serde_json::from_str(r#"{"username": "u", "password": "p"}"#).unwrap();
        let other = login("localhost:5099", "u2", "p2");
        let logins = logins();
        logins.welcomed(vec![read, other.clone()]);
        assert_eq!(logins.for_image(LOCAL).await, Some(other));
        let logged = logs.text();
        assert!(
            logged.contains("ignored the registry login for \"\": the registry is no host"),
            "{logged}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_port_is_part_of_the_host() {
        let logins = logins();
        logins.welcomed(vec![login("registry.test:443", "u", "p")]);
        assert_eq!(logins.for_image(ARENA).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_or_over_long_text_is_ignored() {
        let long = "x".repeat(4097);
        let exact = "x".repeat(4096);
        for (username, password) in [
            ("", "p"),
            ("u", ""),
            ("u", long.as_str()),
            (long.as_str(), "p"),
        ] {
            let logins = logins();
            logins.welcomed(vec![login("registry.test", username, password)]);
            assert_eq!(logins.for_image(ARENA).await, None);
        }
        let logins = logins();
        logins.welcomed(vec![login("registry.test", "u", &exact)]);
        assert!(logins.for_image(ARENA).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn an_over_long_registry_is_ignored() {
        // Hosts of 4097 and 4096 bytes, both trusted, so only the length decides.
        let long = format!("{}.test", "x".repeat(4092));
        let exact = format!("{}.test", "x".repeat(4091));
        let logins = Logins::new(vec![long.clone(), exact.clone()]);
        logins.welcomed(vec![login(&long, "u", "p"), login(&exact, "u", "p")]);
        assert_eq!(logins.for_image(&format!("{long}/a:1")).await, None);
        assert!(logins.for_image(&format!("{exact}/a:1")).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_valid_login_after_an_invalid_one_for_its_host_is_used() {
        let logins = logins();
        logins.welcomed(vec![
            login("registry.test", "", "p"),
            login("registry.test", "second", "p"),
        ]);
        assert_eq!(logins.for_image(ARENA).await.unwrap().username, "second");
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_login_for_a_host_wins() {
        let logins = logins();
        logins.welcomed(vec![
            login("registry.test", "first", "p"),
            login("registry.test", "second", "p"),
        ]);
        assert_eq!(logins.for_image(ARENA).await.unwrap().username, "first");
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_first_16_logins_are_used() {
        let host = |n: usize| format!("h{n}.test");
        let logins = Logins::new((1..=17).map(host).collect());
        let logs = Logs::default();
        let _guard = tracing::subscriber::set_default(logs.subscriber(EnvFilter::new("info")));
        logins.welcomed((1..=17).map(|n| login(&host(n), "u", "p")).collect());
        assert!(logins.for_image("h16.test/a:1").await.is_some());
        assert_eq!(logins.for_image("h17.test/a:1").await, None);
        let logged = logs.text();
        assert_eq!(
            logged
                .matches("registry logins past the first 16 are ignored: 1")
                .count(),
            1,
            "{logged}"
        );
        assert!(!logged.contains("h17.test"), "{logged}");
    }

    #[tokio::test(start_paused = true)]
    async fn sixteen_logins_are_all_used_without_a_warning() {
        let host = |n: usize| format!("h{n}.test");
        let logins = Logins::new((1..=16).map(host).collect());
        let logs = Logs::default();
        let _guard = tracing::subscriber::set_default(logs.subscriber(EnvFilter::new("info")));
        logins.welcomed((1..=16).map(|n| login(&host(n), "u", "p")).collect());
        assert!(logins.for_image("h16.test/a:1").await.is_some());
        assert_eq!(logs.text(), "");
    }

    #[tokio::test]
    async fn a_second_login_for_a_host_is_ignored_with_a_warning() {
        let logs = Logs::default();
        let _guard = tracing::subscriber::set_default(logs.subscriber(EnvFilter::new("info")));
        logins().welcomed(vec![
            login("registry.test", "first", "p"),
            login("REGISTRY.test", "second", "p"),
        ]);
        let logged = logs.text();
        assert_eq!(
            logged
                .matches("ignored a second registry login for \"registry.test\"")
                .count(),
            1,
            "{logged}"
        );
    }

    #[tokio::test]
    async fn no_warning_names_the_user_or_the_password() {
        let logs = Logs::default();
        let _guard = tracing::subscriber::set_default(logs.subscriber(EnvFilter::new("info")));
        let with = |registry: &str, user: &str| login(registry, user, "marker-password");
        let mut sent = vec![
            with("https://bad.test", "marker-user"),
            with("registry.test", ""),
            with("registry.test", "marker-user"),
            with("registry.test", "marker-user"),
            with("untrusted.test", "marker-user"),
            with("untrusted.test", "marker-user"),
        ];
        sent.extend((0..16).map(|n| with(&format!("h{n}.test"), "marker-user")));
        logins().welcomed(sent);
        let logged = logs.text();
        assert!(!logged.contains("marker-user"), "{logged}");
        assert!(!logged.contains("marker-password"), "{logged}");
        assert_eq!(
            logged
                .matches("login for \"untrusted.test\" is used")
                .count(),
            1,
            "{logged}"
        );
    }

    #[tokio::test]
    async fn a_registry_with_control_characters_is_logged_escaped() {
        let logs = Logs::default();
        let _guard = tracing::subscriber::set_default(logs.subscriber(EnvFilter::new("info")));
        logins().welcomed(vec![login("\u{1b}[2J.test", "u", "p")]);
        let logged = logs.text();
        assert!(logged.contains("\\u{1b}[2j.test"), "{logged}");
        assert!(!logged.contains('\u{1b}'), "{logged}");
    }
}
