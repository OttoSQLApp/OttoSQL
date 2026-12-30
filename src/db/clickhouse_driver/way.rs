//! Getting to a server: a connection to it, encrypted or not, over an SSH tunnel or not.
//!
//! Each is made here and only to the one server it's for, whatever a request asks for. Nothing
//! else is ever connected to: no proxy the computer is set up with, and nowhere the server would
//! send us on to, as the password goes with every request.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::Uri;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::{Address, Tls};
use crate::db::Failure;

/// How often a quiet connection says it's alive: a query can think for minutes without a word,
/// and what's between would take the connection for dead.
const KEEPALIVE: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(super) struct Way {
    host: Arc<str>,
    port: u16,
    tls: Option<(TlsConnector, ServerName<'static>)>,
    limit: Duration,
}

/// Why there's no connection.
#[derive(Debug)]
pub(super) enum NoWay {
    Net(io::Error),
    Tls(io::Error),
    TimedOut(Duration),
}

impl std::fmt::Display for NoWay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoWay::Net(why) | NoWay::Tls(why) => why.fmt(f),
            NoWay::TimedOut(limit) => write!(f, "no response after {} s", limit.as_secs()),
        }
    }
}

impl std::error::Error for NoWay {}

impl NoWay {
    /// What was wrong with the encryption, when that's what it was.
    pub(super) fn tls(&self) -> Option<&rustls::Error> {
        match self {
            NoWay::Tls(why) => why.get_ref()?.downcast_ref(),
            NoWay::Net(_) | NoWay::TimedOut(_) => None,
        }
    }
}

impl Way {
    /// `roots`: whose certificates are trusted.
    pub(super) fn to(address: &Address, roots: RootCertStore) -> Result<Self, Failure> {
        let tls = match address.tls {
            Tls::Off => None,
            Tls::On | Tls::Unchecked => {
                let host = address.host.trim_matches(['[', ']']).to_owned();
                let name = ServerName::try_from(host).map_err(|_| {
                    Failure::new(
                        format!("“{}” isn't a host's name", address.host),
                        "Enter the name or address alone, without https:// or a port.",
                    )
                })?;
                Some((TlsConnector::from(Arc::new(encryption(address.tls, roots)?)), name))
            }
        };
        let (host, port) = match address.tunnel {
            Some(port) => ("127.0.0.1", port),
            None => (address.host.trim_matches(['[', ']']), address.port),
        };
        Ok(Self { host: host.into(), port, tls, limit: address.limit })
    }

    /// A new connection, in time or not at all.
    pub(super) async fn connect(&self) -> Result<TokioIo<Link>, NoWay> {
        let there = tokio::time::timeout(self.limit, self.through()).await;
        there.unwrap_or(Err(NoWay::TimedOut(self.limit))).map(TokioIo::new)
    }

    async fn through(&self) -> Result<Link, NoWay> {
        // Each address the name has, until one answers.
        let stream = TcpStream::connect((&*self.host, self.port)).await.map_err(NoWay::Net)?;
        let _ = stream.set_nodelay(true);
        let alive = socket2::TcpKeepalive::new().with_time(KEEPALIVE);
        let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&alive);
        let Some((tls, name)) = &self.tls else { return Ok(Link(Box::new(stream))) };
        Ok(Link(Box::new(tls.connect(name.clone(), stream).await.map_err(NoWay::Tls)?)))
    }
}

/// The certificates this computer trusts, as sqlx's connections go by. It can take a while to
/// read them, so on a thread for it.
pub(super) async fn trusted() -> RootCertStore {
    let read = tokio::task::spawn_blocking(|| {
        let mut roots = RootCertStore::empty();
        // Some may not be readable, or not be certificates: the others are what counts.
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        roots
    });
    read.await.unwrap_or_else(|_| RootCertStore::empty())
}

fn encryption(tls: Tls, roots: RootCertStore) -> Result<ClientConfig, Failure> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| Failure::plain(format!("Encryption couldn't be set up: {e}")))?;
    Ok(match tls {
        Tls::Unchecked => config
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Anyone(provider)))
            .with_no_client_auth(),
        Tls::On | Tls::Off => config.with_root_certificates(roots).with_no_client_auth(),
    })
}

/// Takes any certificate, for a server whose own nobody vouches for ([`Tls::Unchecked`]). What's
/// sent is encrypted all the same, to whoever holds that certificate's key.
#[derive(Debug)]
struct Anyone(Arc<CryptoProvider>);

impl ServerCertVerifier for Anyone {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let known = &self.0.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, signed, known)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let known = &self.0.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, signed, known)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

impl tower_service::Service<Uri> for Way {
    type Response = TokioIo<Link>;
    type Error = NoWay;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, NoWay>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), NoWay>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Uri) -> Self::Future {
        let way = self.clone();
        Box::pin(async move { way.connect().await })
    }
}

trait Wire: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Wire for T {}

/// A connection, encrypted or not.
pub(super) struct Link(Box<dyn Wire>);

impl Connection for Link {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

impl AsyncRead for Link {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, into)
    }
}

impl AsyncWrite for Link {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, from: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, from)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
