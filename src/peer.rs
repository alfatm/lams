//! The line between two hosts: TLS where each side knows the other by its key.
//!
//! There are no certificate authorities and no host names: the hash of the certificate comes with the pairing code and
//! is compared on every connection. The dates in a certificate do not count either, because clocks go wrong.

use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::{Request, Uri, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::access::hex;
use crate::config::private_file;
use crate::error::without_secrets;
use crate::{Error, Result};

pub const PORT: u16 = 5444;

/// A page with the longest texts, and a long history now and then.
pub const BODY_MAX: usize = 64 * 1024 * 1024;

const CONNECT: Duration = Duration::from_secs(5);
/// A page is merged before it is answered.
const ANSWER: Duration = Duration::from_secs(120);
/// For a whole connection. A host that needs longer calls again and goes on where it was.
const CONNECTION: Duration = Duration::from_secs(15 * 60);
/// For whoever has not shown a known key by then, so that strangers do not take all the places.
const STRANGER: Duration = Duration::from_secs(10);
const CONNECTIONS: usize = 64;

/// The key of this host. Whoever has the file is this host to all the others.
pub struct Identity {
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl Identity {
    /// Made when it is needed for the first time.
    pub fn of(directory: &Path) -> Result<Self> {
        let path = directory.join("node.pem");
        let failed = |reason: String| Error::invalid("node.pem", format!("{}: {reason}", path.display()));
        let kept = private_file(&path)?;
        let pem = match kept {
            Some(pem) => pem,
            None => {
                let made = rcgen::generate_simple_self_signed(["lams".to_owned()]);
                let made = made.map_err(|error| failed(error.to_string()))?;
                let pem = format!("{}{}", made.cert.pem(), made.signing_key.serialize_pem());
                write_new(directory, &path, &pem).map_err(|error| failed(error.to_string()))?;
                // Another process may have been faster.
                private_file(&path)?.ok_or_else(|| failed("it has vanished".into()))?
            }
        };
        let unreadable = |_| failed("it holds no certificate with its key".into());
        Ok(Self {
            certificate: CertificateDer::from_pem_slice(pem.as_bytes()).map_err(unreadable)?,
            key: PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(unreadable)?,
        })
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.certificate)
    }
}

/// Appears whole or not at all, and never in place of another.
fn write_new(directory: &Path, path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)?;
    let mut file = tempfile::Builder::new()
        .make_in(directory, |path| OpenOptions::new().write(true).create_new(true).mode(0o600).open(path))?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Err(error) if error.error.kind() != std::io::ErrorKind::AlreadyExists => Err(error.error),
        _ => Ok(()),
    }
}

fn fingerprint(certificate: &CertificateDer<'_>) -> String {
    hex(&Sha256::digest(certificate))
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(aws_lc_rs::default_provider())
}

/// Never asked for: neither side offers an older version.
fn only_tls13() -> rustls::Error {
    rustls::Error::General("only TLS 1.3 is spoken here".into())
}

/// The host with this key and no other.
#[derive(Debug)]
struct Pinned {
    fingerprint: String,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if fingerprint(certificate) == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("the host there has another key than the one it was paired with".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Err(only_tls13())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, certificate, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// Anybody who proves to have the key of the certificate shown. Whether that key is known is asked with every request,
/// so that a revocation counts at once.
#[derive(Debug)]
struct AnyKey(WebPkiSupportedAlgorithms);

impl ClientCertVerifier for AnyKey {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Err(only_tls13())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, certificate, signature, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// An open connection to a peer.
pub struct Line {
    sender: SendRequest<Full<Bytes>>,
    url: String,
    host: String,
}

impl Line {
    pub async fn open(identity: &Identity, url: &str, fingerprint: &str) -> Result<Self> {
        let (host, port) = address(url)?;
        let failed = |reason: String| Error::PeerUnreachable { url: url.into(), reason };
        let provider = provider();
        let pinned = Pinned { fingerprint: fingerprint.into(), algorithms: provider.signature_verification_algorithms };
        let config = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|error| failed(error.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(pinned))
            .with_client_auth_cert(vec![identity.certificate.clone()], identity.key.clone_key())
            .map_err(|error| failed(error.to_string()))?;
        let connecting = async {
            let stream = TcpStream::connect((host.as_str(), port)).await?;
            // The name is not checked, the key is.
            let name = ServerName::try_from("lams").expect("a valid name");
            TlsConnector::from(Arc::new(config)).connect(name, stream).await
        };
        let stream = timeout(CONNECT, connecting).await;
        let stream = stream
            .map_err(|_| failed(format!("no answer in {} seconds", CONNECT.as_secs())))?
            .map_err(|error| failed(error.to_string()))?;
        let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|error| failed(error.to_string()))?;
        // Ends with the sender. What goes wrong there is told by the request.
        tokio::spawn(connection);
        Ok(Self { sender, url: url.into(), host: format!("{host}:{port}") })
    }

    pub async fn ask<T: DeserializeOwned>(&mut self, path: &str, question: &impl Serialize) -> Result<T> {
        let failed = |reason: String| Error::PeerUnreachable { url: self.url.clone(), reason };
        let body = serde_json::to_vec(question).map_err(|error| failed(error.to_string()))?;
        let request = Request::post(path)
            .header(header::HOST, &self.host)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body)))
            .map_err(|error| failed(error.to_string()))?;
        let answer = async {
            self.sender.ready().await.map_err(|error| error.to_string())?;
            let response = self.sender.send_request(request).await.map_err(|error| error.to_string())?;
            let body = Limited::new(response.into_body(), BODY_MAX).collect().await;
            Ok::<_, String>(body.map_err(|error| error.to_string())?.to_bytes())
        };
        let answer = timeout(ANSWER, answer).await;
        let answer = answer
            .map_err(|_| failed(format!("no answer in {} seconds", ANSWER.as_secs())))?
            .map_err(|reason| failed(format!("the connection broke: {reason}")))?;
        let strange = |error: serde_json::Error| {
            failed(format!("its answer is not understood: {}", without_secrets(&error.to_string())))
        };
        let mut answer: Value = serde_json::from_slice(&answer).map_err(strange)?;
        if answer["ok"] != true {
            let text = |name: &str| {
                let text = answer["error"][name].as_str().unwrap_or("nothing more");
                without_secrets(&text.chars().take(500).collect::<String>())
            };
            return Err(Error::PeerRefused { code: text("code"), message: text("message") });
        }
        serde_json::from_value(answer["data"].take()).map_err(strange)
    }
}

/// Checked when a peer is added, too.
pub fn address(url: &str) -> Result<(String, u16)> {
    let wrong =
        || Error::invalid("url", format!("it is not https://<host>, or https://<host>:<port> instead of {PORT}"));
    let uri: Uri = url.parse().map_err(|_| wrong())?;
    let bare = uri.scheme_str() == Some("https") && uri.path() == "/" && uri.query().is_none();
    let authority = uri.authority().filter(|authority| bare && !authority.as_str().contains('@')).ok_or_else(wrong)?;
    // An IPv6 address has its brackets only in a URL.
    let host = authority.host().trim_start_matches('[').trim_end_matches(']');
    Ok((host.into(), authority.port_u16().unwrap_or(PORT)))
}

/// Whom the requests of a connection come from: the hash of the certificate whose key it has proved to have.
#[derive(Debug, Clone)]
pub struct Shown {
    pub fingerprint: String,
    /// Set when a peer with this key was found.
    pub is_known: Arc<AtomicBool>,
}

/// What answers the calls of other hosts.
pub fn acceptor(identity: &Identity) -> Result<TlsAcceptor> {
    let failed = |error: rustls::Error| Error::invalid("node.pem", error.to_string());
    let provider = provider();
    let any = AnyKey(provider.signature_verification_algorithms);
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(failed)?
        .with_client_cert_verifier(Arc::new(any))
        .with_single_cert(vec![identity.certificate.clone()], identity.key.clone_key())
        .map_err(failed)?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Serves other hosts for as long as the process lives.
pub async fn serve(listener: TcpListener, acceptor: TlsAcceptor, router: Router) {
    let free = Arc::new(Semaphore::new(CONNECTIONS));
    while let Ok(place) = free.clone().acquire_owned().await {
        let accepted = listener.accept().await;
        let Ok((stream, _)) = accepted else {
            // Out of file descriptors, most likely.
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        let (acceptor, router) = (acceptor.clone(), router.clone());
        tokio::spawn(async move {
            _ = timeout(CONNECTION, connection(acceptor, stream, router)).await;
            drop(place);
        });
    }
}

async fn connection(acceptor: TlsAcceptor, stream: TcpStream, router: Router) {
    let Ok(Ok(stream)) = timeout(CONNECT, acceptor.accept(stream)).await else { return };
    let certificate = stream.get_ref().1.peer_certificates().and_then(<[_]>::first);
    let Some(certificate) = certificate else { return };
    let is_known = Arc::new(AtomicBool::new(false));
    let shown = Shown { fingerprint: fingerprint(certificate), is_known: is_known.clone() };
    let router = router.layer(axum::Extension(shown));
    let serving = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(ANSWER)
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router));
    let mut serving = std::pin::pin!(serving);
    // Whoever hangs up has its reasons, and it is there that they are told.
    let ended = timeout(STRANGER, &mut serving).await.is_ok();
    if !ended && is_known.load(Ordering::Relaxed) {
        _ = serving.await;
    }
}

/// Tries again until it works.
pub async fn listen_at_last(address: SocketAddr, first: Result<TcpListener>) -> TcpListener {
    let mut tried = first;
    while tried.is_err() {
        tokio::time::sleep(CONNECT).await;
        tried = listen(address).await;
    }
    tried.expect("the loop has ended")
}

pub async fn listen(address: SocketAddr) -> Result<TcpListener> {
    TcpListener::bind(address).await.map_err(|error| Error::invalid("peers", format!("{address}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_has_one_key_that_only_its_user_can_read() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let first = Identity::of(directory.path()).unwrap().fingerprint();
        assert_eq!(Identity::of(directory.path()).unwrap().fingerprint(), first);
        let path = directory.path().join("node.pem");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::write(&path, "").unwrap();
        assert_eq!(Identity::of(directory.path()).err().unwrap().code(), "invalid");
    }

    #[test]
    fn an_address_is_a_host_and_nothing_more() {
        assert_eq!(address("https://nas.example").unwrap(), ("nas.example".into(), PORT));
        assert_eq!(address("https://100.64.0.2:7000/").unwrap(), ("100.64.0.2".into(), 7000));
        assert_eq!(address("https://[fd00::1]:7000").unwrap(), ("fd00::1".into(), 7000));
        for wrong in ["http://nas.example", "nas.example", "https://u:p@nas.example", "https://nas.example/x", ""] {
            assert_eq!(address(wrong).unwrap_err().code(), "invalid", "{wrong}");
        }
    }
}
