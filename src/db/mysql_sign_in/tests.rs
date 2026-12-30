//! A server of the tests' own, so they run anywhere: it signs in with the password sent as it
//! is, and keeps every byte that came over the wire to look for it in.
//! `tests/live_servers.rs` does the same with MariaDB's PAM sign-in.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use super::*;
use crate::model::{Draft, Driver};

const PASSWORD: &str = "from ldap";
const CLEAR: &str = "mysql_clear_password";

/// When the server says it wants the password as it is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Asks {
    /// In its first words, before the client has said a thing.
    Greeting,
    /// Once it knows who's signing in, as MySQL's LDAP and MariaDB's PAM do.
    Later,
    /// The same with nothing after the name, as AWS does.
    LaterBare,
    /// Never: it takes a scrambled one, whatever it is.
    Never,
}

/// What it does when it's asked for encryption.
#[derive(Clone)]
enum Tls {
    /// It has none.
    None,
    Good(Arc<ServerConfig>),
    /// None of the kinds it has is one of the client's, which it says, as MySQL's own 5.7 does.
    NoneInCommon,
    /// The same, and it only hangs up.
    HangsUp,
}

struct Server {
    port: u16,
    seen: Arc<Mutex<Seen>>,
}

#[derive(Default)]
struct Seen {
    /// Every byte clients sent, as a listener on the network has them.
    wire: Vec<u8>,
    connections: usize,
    /// Each that got in: whether it was encrypted.
    signed_in: Vec<bool>,
}

/// The client's bytes, noted before TLS reads them.
struct Tapped(TcpStream, Arc<Mutex<Seen>>);

impl Read for Tapped {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.lock().unwrap().wire.extend(&buf[..n]);
        Ok(n)
    }
}

impl Write for Tapped {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

trait Wire: Read + Write {}
impl<T: Read + Write> Wire for T {}

fn receive(from: &mut dyn Wire) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 4];
    from.read_exact(&mut head)?;
    let mut body = vec![0; u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize];
    from.read_exact(&mut body)?;
    Ok((head[3], body))
}

fn send(to: &mut dyn Wire, number: u8, body: &[u8]) -> io::Result<()> {
    let length = (body.len() as u32).to_le_bytes();
    to.write_all(&[&length[..3], &[number], body].concat())?;
    to.flush()
}

fn greeting(version: &str, plugin: &str, tls: bool) -> Vec<u8> {
    // Protocol 4.1, a database's name, transactions, a 20-byte scramble, plugins.
    let can: u32 = 0x200 | 0x8 | 0x2000 | 0x8000 | 0x8_0000 | if tls { 0x800 } else { 0 };
    let can = can.to_le_bytes();
    let mut body = [b"\x0a", version.as_bytes(), b"\0\x01\0\0\0abcdefgh\0"].concat();
    body.extend([can[0], can[1], 45, 2, 0, can[2], can[3], 21]);
    body.extend([0; 10]);
    body.extend(b"ijklmnopqrst\0");
    body.extend(plugin.as_bytes());
    body.push(0);
    body
}

impl Server {
    fn start(asks: Asks, tls: bool) -> Self {
        Self::of("8.4.0", asks, if tls { Tls::Good(certificate()) } else { Tls::None })
    }

    fn of(version: &'static str, asks: Asks, tls: Tls) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let noted = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (tls, noted) = (tls.clone(), noted.clone());
                std::thread::spawn(move || {
                    // A client that hangs up is one way for it to end.
                    let _ = serve(Tapped(stream?, noted.clone()), version, asks, tls, &noted);
                    io::Result::Ok(())
                });
            }
        });
        Self { port, seen }
    }

    /// The settings that lead to it.
    fn config(&self, tls: MyTls) -> ConnectionConfig {
        let mut draft = Draft::new();
        draft.set_driver(Driver::Mysql);
        draft.host = "127.0.0.1".into();
        draft.port = self.port.to_string();
        draft.user = "ldapuser".into();
        draft.database = "shop".into();
        draft.my_tls = tls;
        draft.to_config(false).unwrap()
    }

    fn password_was_readable(&self) -> bool {
        self.seen.lock().unwrap().wire.windows(PASSWORD.len()).any(|w| w == PASSWORD.as_bytes())
    }

    fn signed_in(&self) -> Vec<bool> {
        self.seen.lock().unwrap().signed_in.clone()
    }
}

fn certificate() -> Arc<ServerConfig> {
    let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let config = ServerConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key.into())
        .unwrap();
    Arc::new(config)
}

fn serve(mut plain: Tapped, version: &str, asks: Asks, tls: Tls, seen: &Mutex<Seen>) -> io::Result<()> {
    seen.lock().unwrap().connections += 1;
    let first = if asks == Asks::Greeting { CLEAR } else { "caching_sha2_password" };
    send(&mut plain, 0, &greeting(version, first, !matches!(tls, Tls::None)))?;
    let (mut number, mut said) = receive(&mut plain)?;
    // The short one asks for encryption, and the rest follows in it.
    let encrypted = said.len() == 32;
    let mut stream: Box<dyn Wire> = match tls {
        _ if !encrypted => Box::new(plain),
        Tls::None => unreachable!("asked for only when offered"),
        Tls::Good(config) => Box::new(StreamOwned::new(ServerConnection::new(config).unwrap(), plain)),
        Tls::NoneInCommon | Tls::HangsUp => {
            // The kinds the client has, after five bytes of which the last two are its length.
            let mut head = [0; 5];
            plain.read_exact(&mut head)?;
            plain.read_exact(&mut vec![0; u16::from_be_bytes([head[3], head[4]]).into()])?;
            if matches!(tls, Tls::NoneInCommon) {
                // An alert, fatal: handshake_failure.
                plain.write_all(&[0x15, 3, 3, 0, 2, 2, 40])?;
            }
            return Ok(());
        }
    };
    if encrypted {
        (number, said) = receive(&mut *stream)?;
    }
    if matches!(asks, Asks::Later | Asks::LaterBare) {
        let scramble: &[u8] = if asks == Asks::Later { b"abcdefghijklmnopqrst\0" } else { b"" };
        send(&mut *stream, number + 1, &[b"\xfe", CLEAR.as_bytes(), b"\0", scramble].concat())?;
        (number, said) = receive(&mut *stream)?;
    }
    let right = asks == Asks::Never || said.windows(PASSWORD.len()).any(|w| w == PASSWORD.as_bytes());
    if !right {
        return send(&mut *stream, number + 1, b"\xff\x15\x04#28000Access denied for user 'ldapuser'");
    }
    seen.lock().unwrap().signed_in.push(encrypted);
    let done: &[u8] = &[0, 0, 0, 2, 0, 0, 0];
    send(&mut *stream, number + 1, done)?;
    // The settings the client then makes.
    loop {
        receive(&mut *stream)?;
        send(&mut *stream, 1, done)?;
    }
}

/// What came of signing in: encrypted or not, or why not.
async fn signs_in(server: &Server, tls: MyTls) -> Result<MyTls, Failure> {
    let config = server.config(tls);
    match sign_in(&config, Some(PASSWORD)).await {
        Ok((_, settled)) => Ok(settled),
        Err(err) => Err(crate::db::describe(&err, &config)),
    }
}

const WANTS_IT: [Asks; 3] = [Asks::Greeting, Asks::Later, Asks::LaterBare];

/// Refused until 27 Dec 2026, whatever TLS was set to (ISSUES-OTHERS.md, 10).
#[tokio::test]
async fn a_password_wanted_as_it_is_goes_over_an_encrypted_connection() {
    for asks in WANTS_IT {
        for tls in [MyTls::Preferred, MyTls::Required] {
            let server = Server::start(asks, true);
            assert_eq!(signs_in(&server, tls).await, Ok(MyTls::Required), "{asks:?} {tls:?}");
            assert_eq!(server.signed_in(), [true], "{asks:?} {tls:?}");
            assert!(!server.password_was_readable(), "{asks:?} {tls:?}");
        }
    }
}

/// Until 27 Dec 2026 it did, to a server that asks for it in its first words.
#[tokio::test]
async fn it_never_goes_over_one_that_isn_t() {
    for asks in WANTS_IT {
        for (tls, offered, hint) in [
            (MyTls::Disabled, true, "Set TLS to Required."),
            (MyTls::Disabled, false, "Set TLS to Required."),
            (
                MyTls::Preferred,
                false,
                "This server offers no encryption: TLS has to be turned on there first.",
            ),
        ] {
            let server = Server::start(asks, offered);
            let refused = signs_in(&server, tls).await.unwrap_err();
            assert_eq!(refused, Failure::new(REFUSED, hint), "{asks:?} {tls:?}");
            assert!(!server.password_was_readable(), "{asks:?} {tls:?}");
            assert!(server.signed_in().is_empty());
        }
        // The stricter ones fail before the password's turn.
        for (tls, offered) in
            [(MyTls::Required, false), (MyTls::VerifyCa, true), (MyTls::VerifyIdentity, true)]
        {
            let server = Server::start(asks, offered);
            signs_in(&server, tls).await.unwrap_err();
            assert!(!server.password_was_readable(), "{asks:?} {tls:?}");
            assert!(server.signed_in().is_empty(), "{asks:?} {tls:?}");
        }
    }
}

/// Everyone else signs in as before, and where there's encryption on one connection.
#[tokio::test]
async fn a_scrambled_password_goes_either_way() {
    for (tls, offered, settled, connections) in [
        (MyTls::Preferred, true, MyTls::Required, 1),
        (MyTls::Required, true, MyTls::Required, 1),
        (MyTls::Disabled, true, MyTls::Disabled, 2),
        (MyTls::Disabled, false, MyTls::Disabled, 2),
        (MyTls::Preferred, false, MyTls::Disabled, 3),
    ] {
        let server = Server::start(Asks::Never, offered);
        assert_eq!(signs_in(&server, tls).await, Ok(settled), "{tls:?} {offered}");
        assert_eq!(server.signed_in(), [settled == MyTls::Required], "{tls:?} {offered}");
        assert_eq!(server.seen.lock().unwrap().connections, connections, "{tls:?} {offered}");
        assert!(!server.password_was_readable());
    }
}

/// The connections opened after the first go by what it settled: the password as it is only
/// where encryption can't fall away.
#[test]
fn only_settings_that_insist_on_encryption_may_send_it() {
    let may: Vec<MyTls> = MyTls::ALL.into_iter().filter(|tls| may_send_password(*tls)).collect();
    assert_eq!(may, [MyTls::Required, MyTls::VerifyCa, MyTls::VerifyIdentity]);
}

#[tokio::test]
async fn a_wrong_password_is_said_to_be_wrong() {
    let server = Server::start(Asks::Later, true);
    let config = server.config(MyTls::Preferred);
    let err = sign_in(&config, Some("not it")).await.unwrap_err();
    let failure = crate::db::describe(&err, &config);
    assert_eq!(failure.hint.as_deref(), Some("Check the user name and password."), "{failure:?}");
}

/// Said until 27 Dec 2026 as "Couldn't reach …: received fatal alert: HandshakeFailure"
/// (ISSUES-OTHERS.md, 8), and only once its TLS was set to Disabled did it connect.
#[tokio::test]
async fn one_too_old_to_encrypt_as_we_do_is_said_to_be_too_old() {
    for failing in [Tls::NoneInCommon, Tls::HangsUp] {
        for tls in [MyTls::Preferred, MyTls::Required, MyTls::VerifyCa, MyTls::VerifyIdentity] {
            let server = Server::of("5.7.44-log", Asks::Never, failing.clone());
            let refused = signs_in(&server, tls).await.unwrap_err();
            assert_eq!(refused.message, "This server is MySQL 5.7.44, which is too old for OttoSQL");
            assert!(!refused.broken, "{tls:?}: another try won't help");
            assert!(server.signed_in().is_empty(), "{tls:?}");
            assert!(!server.password_was_readable(), "{tls:?}");
        }
    }
    let server = Server::of("5.5.5-10.1.48-MariaDB-1~bionic", Asks::Never, Tls::NoneInCommon);
    let refused = signs_in(&server, MyTls::Required).await.unwrap_err();
    assert_eq!(refused.message, "This server is MariaDB 10.1.48, which is too old for OttoSQL");
}

/// One that isn't old, or can't be told from its first words, fails as it did.
#[tokio::test]
async fn encryption_that_fails_on_a_newer_one_is_said_to_have_failed() {
    for version in ["8.4.0", "5.5.5-10.11.6-MariaDB", "unknown"] {
        for tls in [MyTls::Preferred, MyTls::Required] {
            let server = Server::of(version, Asks::Never, Tls::NoneInCommon);
            let refused = signs_in(&server, tls).await.unwrap_err();
            assert!(refused.message.ends_with("HandshakeFailure"), "{version}: {refused:?}");
            assert!(server.signed_in().is_empty(), "{version} {tls:?}");
        }
    }
}

/// ProxySQL greets as 5.5.30, whatever is behind it.
#[tokio::test]
async fn a_certificate_that_is_no_good_is_not_a_server_too_old() {
    for tls in [MyTls::VerifyCa, MyTls::VerifyIdentity] {
        let server = Server::of("5.5.30", Asks::Never, Tls::Good(certificate()));
        let refused = signs_in(&server, tls).await.unwrap_err();
        assert!(!refused.message.contains("too old"), "{tls:?}: {refused:?}");
        assert!(refused.message.contains("certificate"), "{tls:?}: {refused:?}");
    }
}

#[test]
fn a_server_s_first_words_name_its_version() {
    let named = |words: &[u8]| version_in(words);
    assert_eq!(named(&greeting("5.7.44-log", CLEAR, true)).as_deref(), Some("5.7.44-log"));
    assert_eq!(named(&greeting("10.11.6-MariaDB", CLEAR, false)).as_deref(), Some("10.11.6-MariaDB"));
    // "Too many connections", and nothing at all.
    assert_eq!(named(b"\xff\x10\x04Too many connections"), None);
    assert_eq!(named(b""), None);
}
