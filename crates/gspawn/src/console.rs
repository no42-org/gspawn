/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The console of a game server: a small trait, and gcon behind it.

use gspawn_protocol::{ErrorCode, Player, ProtocolError, ServerStatus};
use std::future::Future;

/// The console of one game server.
pub trait Console: Send + Sync + 'static {
    fn command(&self, command: &str) -> impl Future<Output = Result<String, gcon::Error>> + Send;
    /// What the server reports about itself, in protocol terms.
    fn status(&self) -> impl Future<Output = Result<ServerStatus, gcon::Error>> + Send;
}

/// Opens consoles. One console per server, kept for the server's whole life,
/// because it owns the request pacing.
pub trait Consoles: Send + Sync + 'static {
    type Console: Console;
    /// Does no I/O. The console talks to 127.0.0.1 only.
    fn open(&self, game: gcon::Game, port: u16, password: &str) -> Self::Console;
}

/// Consoles over RCON, through gcon.
pub struct Rcon;

impl Consoles for Rcon {
    type Console = gcon::Client;

    fn open(&self, game: gcon::Game, port: u16, password: &str) -> gcon::Client {
        gcon::Client::new(game, &format!("127.0.0.1:{port}"), password)
    }
}

impl Console for gcon::Client {
    fn command(&self, command: &str) -> impl Future<Output = Result<String, gcon::Error>> + Send {
        gcon::Client::command(self, command)
    }

    async fn status(&self) -> Result<ServerStatus, gcon::Error> {
        gcon::Client::status(self).await.map(server_status)
    }
}

/// The protocol error for a failed console call.
/// Timeout: `timeout`, "no reply in time, the command may still have run".
/// Auth: `console_locked`. Invalid: `bad_request` with gcon's reason. Protocol and Io: `internal`.
pub fn console_error(error: gcon::Error) -> ProtocolError {
    let (code, message) = match error {
        gcon::Error::Timeout => (
            ErrorCode::Timeout,
            "no reply in time, the command may still have run".to_owned(),
        ),
        // gcon cannot tell a wrong password from a ban or a missing privilege.
        gcon::Error::Auth => (
            ErrorCode::ConsoleLocked,
            "the game server refused the console".to_owned(),
        ),
        gcon::Error::Invalid(why) => (
            ErrorCode::BadRequest,
            format!("the console cannot send this: {why}"),
        ),
        // Protocol, Io and any variant a newer gcon adds. gcon's text never holds the password.
        other => (ErrorCode::Internal, format!("console: {other}")),
    };
    ProtocolError { code, message }
}

/// gcon's status as the protocol reports it.
fn server_status(status: gcon::Status) -> ServerStatus {
    ServerStatus {
        name: status.name,
        map: status.map,
        max_players: status.max_players,
        players: status
            .players
            .into_iter()
            .map(|p| Player {
                name: p.name,
                score: p.score,
                ping: p.ping,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use tokio::net::UdpSocket;

    #[test]
    fn each_gcon_error_maps_to_its_code() {
        let timeout = console_error(gcon::Error::Timeout);
        assert_eq!(timeout.code, ErrorCode::Timeout);
        assert_eq!(
            timeout.message,
            "no reply in time, the command may still have run"
        );

        let auth = console_error(gcon::Error::Auth);
        assert_eq!(auth.code, ErrorCode::ConsoleLocked);
        // gcon's Auth also covers a ban and a missing privilege, so the message names none.
        for hint in ["password", "ban", "privilege"] {
            assert!(!auth.message.contains(hint), "{}", auth.message);
        }

        let invalid = console_error(gcon::Error::Invalid("the command holds a line break"));
        assert_eq!(invalid.code, ErrorCode::BadRequest);
        assert!(
            invalid.message.contains("the command holds a line break"),
            "{}",
            invalid.message
        );

        assert_eq!(
            console_error(gcon::Error::Protocol).code,
            ErrorCode::Internal
        );
        assert_eq!(
            console_error(gcon::Error::Io(ErrorKind::PermissionDenied)).code,
            ErrorCode::Internal
        );
    }

    /// gcon's `Player` has no public constructor, so a fake Quake 3 server on
    /// 127.0.0.1 makes the status. That also checks that `Rcon` asks 127.0.0.1 on `port`.
    #[tokio::test]
    async fn status_maps_every_field() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let console = Rcon.open(gcon::Game::Quake3, port, "secret");
        let reply = tokio::spawn(async move {
            let mut buf = [0; 1500];
            let (len, from) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..len], b"\xff\xff\xff\xffgetstatus");
            let status = b"\xff\xff\xff\xffstatusResponse\n\
                \\sv_hostname\\gspawn test\\mapname\\oa_dm1\\sv_maxclients\\12\n\
                7 33 \"Alice\"\n-2 0 \"Bot\"\n";
            server.send_to(status, from).await.unwrap();
        });

        let status = Console::status(&console).await.unwrap();
        reply.await.unwrap();

        assert_eq!(
            status,
            ServerStatus {
                name: Some("gspawn test".into()),
                map: Some("oa_dm1".into()),
                max_players: Some(12),
                players: vec![
                    Player {
                        name: "Alice".into(),
                        score: Some(7),
                        ping: Some(33),
                    },
                    Player {
                        name: "Bot".into(),
                        score: Some(-2),
                        ping: Some(0),
                    },
                ],
            }
        );
    }
}
