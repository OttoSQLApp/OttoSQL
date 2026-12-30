//! Signing in to MySQL and MariaDB, and with what encryption.
//!
//! LDAP, PAM and cloud accounts (Azure's Entra, AWS's IAM) sign in with the password as it is:
//! the server passes it on to be checked, so it can't be scrambled (`mysql_clear_password`).
//! It goes only over an encrypted connection.
//!
//! The driver can't be left to see to that. Preferred, there, goes on without encryption where
//! a server offers none. And its switch for this is asked only when the server names the
//! sign-in once it knows the user: named in the server's first words, the password is sent
//! whatever the switch says (sqlx 0.9). So Preferred is settled here into Required or Disabled,
//! and before signing in unencrypted the server's first words are read.
//!
//! They're read as well when the encryption can't be agreed on: MySQL's own 5.7 only has kinds
//! that ours leaves out as unsafe, so its version is never got to ask ([`TooOld`]).

use sqlx::ConnectOptions;
use sqlx::mysql::MySqlConnection;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpStream;

use super::too_old::TooOld;
use super::{Failure, mysql_options};
use crate::model::{ConnectionConfig, MyTls, ServerSettings};

/// What the driver says when it needs encryption and the server has none.
const NO_TLS: &str = "server does not support TLS";
/// What it says when the server wants the password as it is and its switch is off.
const SWITCHED_OFF: &str = "mysql_cleartext_plugin disabled";

/// The server wants the password as it is, and the connection isn't encrypted.
#[derive(Debug)]
struct Unencrypted;

impl std::fmt::Display for Unencrypted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(REFUSED)
    }
}

impl std::error::Error for Unencrypted {}

const REFUSED: &str =
    "The server wants the password sent as it is, which OttoSQL only does over an encrypted connection";

/// Whether the password may go as it is: only where `tls` never settles for no encryption.
pub(super) fn may_send_password(tls: MyTls) -> bool {
    match tls {
        MyTls::Required | MyTls::VerifyCa | MyTls::VerifyIdentity => true,
        MyTls::Disabled | MyTls::Preferred => false,
    }
}

/// A connection, and the encryption it has, for those opened after it: Preferred becomes
/// Required, or Disabled where the server has none.
pub(super) async fn sign_in(
    route: &ConnectionConfig,
    password: Option<&str>,
) -> Result<(MySqlConnection, MyTls), sqlx::Error> {
    match settle(route, password).await {
        Err(err) if no_agreement(&err) => {
            let words = first_words(&route.server).await.unwrap_or_default();
            Err(version_in(&words).and_then(|v| TooOld::mysql(&v)).map_or(err, Into::into))
        }
        settled => settled,
    }
}

/// Whether the two may have had no encryption in common, which the server says or hangs up over.
/// Not a certificate that's no good: by then they've agreed.
fn no_agreement(err: &sqlx::Error) -> bool {
    use rustls::AlertDescription::{HandshakeFailure, InsufficientSecurity, ProtocolVersion};
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    let said = |why: Option<&rustls::Error>| {
        matches!(
            why,
            Some(
                rustls::Error::AlertReceived(HandshakeFailure | InsufficientSecurity | ProtocolVersion)
                    | rustls::Error::PeerIncompatible(_)
            )
        )
    };
    match err {
        sqlx::Error::Tls(why) => said(why.downcast_ref()),
        sqlx::Error::Io(why) => {
            said(why.get_ref().and_then(|why| why.downcast_ref()))
                || matches!(why.kind(), BrokenPipe | ConnectionAborted | ConnectionReset | UnexpectedEof)
        }
        _ => false,
    }
}

async fn settle(
    route: &ConnectionConfig,
    password: Option<&str>,
) -> Result<(MySqlConnection, MyTls), sqlx::Error> {
    let over = async |tls| {
        let mut route = route.clone();
        route.server.my_tls = tls;
        Ok((mysql_options(&route, password).connect().await?, tls))
    };
    match route.server.my_tls {
        MyTls::Preferred => match over(MyTls::Required).await {
            Err(sqlx::Error::Tls(why)) if why.to_string() == NO_TLS => {}
            settled => return settled,
        },
        MyTls::Disabled => {}
        strict @ (MyTls::Required | MyTls::VerifyCa | MyTls::VerifyIdentity) => return over(strict).await,
    }
    let has_password = password.is_some_and(|p| !p.is_empty());
    if has_password && asks_at_once(&route.server).await? {
        return Err(sqlx::Error::Configuration(Box::new(Unencrypted)));
    }
    over(MyTls::Disabled).await
}

/// Whether the server's first words name the sign-in with the password as it is.
async fn asks_at_once(server: &ServerSettings) -> std::io::Result<bool> {
    // Over a Unix socket nothing leaves this computer.
    if server.host.starts_with('/') {
        return Ok(false);
    }
    let words = first_words(server).await?;
    // The name comes last, ended by a zero; some servers leave that out.
    let words = words.strip_suffix(b"\0").unwrap_or(&words);
    Ok(words.ends_with(b"mysql_clear_password"))
}

/// What the server says before the client has said a thing.
async fn first_words(server: &ServerSettings) -> std::io::Result<Vec<u8>> {
    #[cfg(unix)]
    if server.host.starts_with('/') {
        return packet(tokio::net::UnixStream::connect(&server.host).await?).await;
    }
    packet(TcpStream::connect((server.host.as_str(), server.port)).await?).await
}

async fn packet(mut stream: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    // Its length in three bytes, and its number.
    let mut head = [0; 4];
    stream.read_exact(&mut head).await?;
    let length = u32::from_le_bytes([head[0], head[1], head[2], 0]);
    let mut words = Vec::new();
    stream.take(length.into()).read_to_end(&mut words).await?;
    Ok(words)
}

/// "5.7.44-log": what the server's first words say its version is, after the protocol's and up
/// to a zero. None when they're an error instead, as when it has too many connections.
fn version_in(words: &[u8]) -> Option<String> {
    let version = words.strip_prefix(&[10])?.split(|b| *b == 0).next()?;
    Some(String::from_utf8_lossy(version).into_owned())
}

/// The failure to show when it's the password that wasn't sent; `tls` is what was asked for.
pub(super) fn refused(err: &sqlx::Error, tls: MyTls) -> Option<Failure> {
    let unencrypted = match err {
        sqlx::Error::Configuration(why) => why.is::<Unencrypted>(),
        sqlx::Error::Protocol(why) => why.contains(SWITCHED_OFF),
        _ => false,
    };
    unencrypted.then(|| {
        Failure::new(
            REFUSED,
            match tls {
                MyTls::Disabled => "Set TLS to Required.",
                _ => "This server offers no encryption: TLS has to be turned on there first.",
            },
        )
    })
}

#[cfg(test)]
mod tests;
