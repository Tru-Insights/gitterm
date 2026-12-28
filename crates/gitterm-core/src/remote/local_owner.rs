//! Local owner proof (TRU-150): the agent's loopback-only listener admits a
//! connection only after both ends prove they hold the agent's owner token,
//! without sending it.
//!
//! On a fresh TCP connection:
//!
//! 1. Client: magic, version and a fresh 32-byte nonce.
//! 2. Agent: its fresh nonce, the SHA-256 digest of its TLS raw public key,
//!    and `HMAC(token, SERVER_LABEL || transcript)`.
//! 3. The client checks that proof, then runs TLS 1.3 on the same socket,
//!    accepting only the key whose digest the proof covered.
//! 4. Inside TLS the client sends `HMAC(token, CLIENT_LABEL || transcript ||
//!    exporter)`, where the exporter is the RFC 9266 channel binding.
//! 5. The agent checks it and acknowledges inside TLS with the installation
//!    ID. Nothing before the client proof reads installation state, so an
//!    unauthenticated connection never reaches the OS credential store.
//!
//! Only then does gRPC start, so device bearers and enrollment secrets go
//! only to a peer that proved the token, over TLS bound to that proof. A port
//! squatter can refuse service but learns neither credential, a replayed
//! proof fails against fresh nonces and a fresh exporter, and a relay that
//! terminates TLS cannot present the agent's key. There is no plaintext
//! fallback, no early data and no session resumption.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::WebPkiSupportedAlgorithms;
use tokio_rustls::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer,
    UnixTime,
};
use tokio_rustls::rustls::{DigitallySignedStruct, SignatureScheme};

/// Agent root file holding the listener's `host:port`. Not a secret: a
/// squatter on the port cannot complete the proof.
pub const ADDRESS_FILE: &str = "local-owner-addr";
/// Handshake capability: desktop identity admission is available here.
pub const DESKTOP_IDENTITY_CAPABILITY: &str = "desktop_identity";
/// Handshake capability: the installation needs `InitializeInstallation`.
pub const DESKTOP_IDENTITY_SETUP_CAPABILITY: &str = "desktop_identity_setup_required";
/// Legacy-listener Handshake capability: the local-owner listener is up
/// (its address is in `ADDRESS_FILE`).
pub const LOCAL_OWNER_LISTENER_CAPABILITY: &str = "local_owner_listener";
/// Legacy-listener Handshake capability: this agent has desktop identity
/// but it is not available (unsupported platform, or the listener failed).
/// An older agent sends neither this nor `LOCAL_OWNER_LISTENER_CAPABILITY`.
pub const DESKTOP_IDENTITY_UNAVAILABLE_CAPABILITY: &str = "desktop_identity_unavailable";
/// gRPC metadata carrying a device proof: `<device id>:<base64url secret>`.
pub use super::metadata::DEVICE_METADATA;
/// Desktop device secrets are 256 random bits.
pub const DEVICE_SECRET_BYTES: usize = 32;

const MAGIC: &[u8; 4] = b"GTLO";
const VERSION: u8 = 2;
const NONCE_BYTES: usize = 32;
const DIGEST_BYTES: usize = 32;
const PROOF_BYTES: usize = 32;
const MAX_INSTALLATION_ID: usize = 64;
const ACK: u8 = 1;
const TRANSCRIPT_LABEL: &[u8] = b"gitterm local owner transcript v1\0";
const SERVER_LABEL: &[u8] = b"gitterm local owner server proof v1\0";
const CLIENT_LABEL: &[u8] = b"gitterm local owner client proof v1\0";
/// RFC 9266 `tls-exporter` channel binding.
const EXPORTER_LABEL: &[u8] = b"EXPORTER-Channel-Binding";
/// The server name the client asks for; the pinned key, not the name,
/// authenticates the agent.
const SERVER_NAME: &str = "gitterm-agent.local";
/// One bounded exchange per connection.
pub const PROOF_TIMEOUT: Duration = Duration::from_secs(5);

/// Ed25519 SubjectPublicKeyInfo prefix (RFC 8410).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

pub type ServerStream = tokio_rustls::server::TlsStream<TcpStream>;
pub type ClientStream = tokio_rustls::client::TlsStream<TcpStream>;

#[derive(Debug)]
pub struct ProofError {
    message: String,
    unavailable: bool,
    authentication: bool,
}

impl std::fmt::Display for ProofError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProofError {}

fn fail(message: impl Into<String>) -> ProofError {
    ProofError {
        message: message.into(),
        unavailable: false,
        authentication: false,
    }
}

fn unavailable(message: impl Into<String>) -> ProofError {
    ProofError {
        unavailable: true,
        ..fail(message)
    }
}

pub fn transport_unavailable(error: &tonic::transport::Error) -> bool {
    proof_failure(error).is_some_and(|proof| proof.unavailable)
}

pub fn transport_authentication_failed(error: &tonic::transport::Error) -> bool {
    proof_failure(error).is_some_and(|proof| proof.authentication)
}

fn proof_failure(error: &tonic::transport::Error) -> Option<&ProofError> {
    use std::error::Error as _;
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(proof) = cause.downcast_ref::<ProofError>() {
            return Some(proof);
        }
        source = cause.source();
    }
    None
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The agent's TLS identity: an ephemeral Ed25519 raw public key, made per
/// agent run. Its digest is authenticated per connection by the proof.
pub struct ServerIdentity {
    config: Arc<rustls::ServerConfig>,
    digest: [u8; DIGEST_BYTES],
}

impl ServerIdentity {
    pub fn generate() -> Result<Self, ProofError> {
        let rng = SystemRandom::new();
        let pkcs8 =
            Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| fail("generate agent TLS key"))?;
        let pair =
            Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| fail("load agent TLS key"))?;
        let mut spki = ED25519_SPKI_PREFIX.to_vec();
        spki.extend_from_slice(pair.public_key().as_ref());
        let digest = sha256(&spki);
        let provider = provider();
        let key = provider
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                pkcs8.as_ref().to_vec(),
            )))
            .map_err(|e| fail(format!("load agent TLS signing key: {e}")))?;
        let certified = Arc::new(rustls::sign::CertifiedKey::new(
            vec![CertificateDer::from(spki)],
            key,
        ));
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| fail(format!("agent TLS config: {e}")))?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(
                rustls::server::AlwaysResolvesServerRawPublicKeys::new(certified),
            ));
        config.max_early_data_size = 0;
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        config.alpn_protocols = vec![b"h2".to_vec()];
        Ok(Self {
            config: Arc::new(config),
            digest,
        })
    }

    pub fn digest(&self) -> [u8; DIGEST_BYTES] {
        self.digest
    }
}

fn sha256(bytes: &[u8]) -> [u8; DIGEST_BYTES] {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = [0; DIGEST_BYTES];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Compare two digests without an early exit (the phone registry's pattern).
pub fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

fn random<const N: usize>() -> Result<[u8; N], ProofError> {
    let mut out = [0; N];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| fail("system randomness unavailable"))?;
    Ok(out)
}

/// The canonical transcript both proofs cover.
fn transcript(
    client_nonce: &[u8; NONCE_BYTES],
    server_nonce: &[u8; NONCE_BYTES],
    digest: &[u8; DIGEST_BYTES],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(TRANSCRIPT_LABEL.len() + 1 + 64 + 32);
    out.extend_from_slice(TRANSCRIPT_LABEL);
    out.push(VERSION);
    out.extend_from_slice(client_nonce);
    out.extend_from_slice(server_nonce);
    out.extend_from_slice(digest);
    out
}

fn proof_key(owner_token: &str) -> hmac::Key {
    hmac::Key::new(hmac::HMAC_SHA256, owner_token.as_bytes())
}

fn sign(key: &hmac::Key, label: &[u8], parts: &[&[u8]]) -> [u8; PROOF_BYTES] {
    let mut context = hmac::Context::with_key(key);
    context.update(label);
    for part in parts {
        context.update(part);
    }
    let mut out = [0; PROOF_BYTES];
    out.copy_from_slice(context.sign().as_ref());
    out
}

/// Constant-time verification.
fn verify(key: &hmac::Key, label: &[u8], parts: &[&[u8]], proof: &[u8]) -> bool {
    let mut message = label.to_vec();
    for part in parts {
        message.extend_from_slice(part);
    }
    hmac::verify(key, &message, proof).is_ok()
}

fn exporter(result: Result<[u8; 32], rustls::Error>) -> Result<[u8; 32], ProofError> {
    result.map_err(|e| fail(format!("TLS exporter: {e}")))
}

async fn read_exact<S: AsyncRead + Unpin>(
    stream: &mut S,
    out: &mut [u8],
) -> Result<(), ProofError> {
    stream
        .read_exact(out)
        .await
        .map(|_| ())
        .map_err(|e| fail(format!("local owner proof read: {e}")))
}

async fn write_all<S: AsyncWrite + Unpin>(stream: &mut S, bytes: &[u8]) -> Result<(), ProofError> {
    stream
        .write_all(bytes)
        .await
        .map_err(|e| fail(format!("local owner proof write: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| fail(format!("local owner proof write: {e}")))
}

/// A connection whose client proved the owner token, not yet acknowledged.
/// The agent resolves its installation only now, then `admit`s it.
pub struct ProvenConnection {
    tls: ServerStream,
}

impl ProvenConnection {
    /// Acknowledge inside TLS with `installation_id`: the verified
    /// installation, or empty while its binding is unverified.
    pub async fn admit(mut self, installation_id: &str) -> Result<ServerStream, ProofError> {
        if installation_id.len() > MAX_INSTALLATION_ID {
            return Err(fail("installation ID is too long"));
        }
        let mut ack = Vec::with_capacity(2 + installation_id.len());
        ack.push(ACK);
        ack.push(installation_id.len() as u8);
        ack.extend_from_slice(installation_id.as_bytes());
        tokio::time::timeout(PROOF_TIMEOUT, write_all(&mut self.tls, &ack))
            .await
            .map_err(|_| fail("local owner acknowledgement timed out"))??;
        Ok(self.tls)
    }
}

/// The agent's half up to the verified client proof, bounded by
/// `PROOF_TIMEOUT`. It reads no installation state. Any failure means the
/// caller drops the connection.
pub async fn accept(
    tcp: TcpStream,
    identity: &ServerIdentity,
    owner_token: &str,
) -> Result<ProvenConnection, ProofError> {
    tokio::time::timeout(PROOF_TIMEOUT, accept_inner(tcp, identity, owner_token))
        .await
        .map_err(|_| fail("local owner proof timed out"))?
}

async fn accept_inner(
    mut tcp: TcpStream,
    identity: &ServerIdentity,
    owner_token: &str,
) -> Result<ProvenConnection, ProofError> {
    if owner_token.is_empty() {
        return Err(fail("agent owner token is empty"));
    }
    if !tcp.peer_addr().is_ok_and(|peer| peer.ip().is_loopback()) {
        return Err(fail("local owner listener admits loopback peers only"));
    }
    let mut hello = [0u8; 4 + 1 + NONCE_BYTES];
    read_exact(&mut tcp, &mut hello).await?;
    if &hello[..4] != MAGIC || hello[4] != VERSION {
        return Err(fail("not a local owner proof"));
    }
    let mut client_nonce = [0u8; NONCE_BYTES];
    client_nonce.copy_from_slice(&hello[5..]);
    let server_nonce = random::<NONCE_BYTES>()?;
    let digest = identity.digest;
    let transcript = transcript(&client_nonce, &server_nonce, &digest);
    let key = proof_key(owner_token);
    let proof = sign(&key, SERVER_LABEL, &[&transcript]);
    let mut reply = Vec::with_capacity(1 + 96);
    reply.push(VERSION);
    reply.extend_from_slice(&server_nonce);
    reply.extend_from_slice(&digest);
    reply.extend_from_slice(&proof);
    write_all(&mut tcp, &reply).await?;

    let mut tls = tokio_rustls::TlsAcceptor::from(identity.config.clone())
        .accept(tcp)
        .await
        .map_err(|e| fail(format!("local owner TLS: {e}")))?;
    let binding = exporter(tls.get_ref().1.export_keying_material(
        [0u8; 32],
        EXPORTER_LABEL,
        None,
    ))?;
    let mut client_proof = [0u8; PROOF_BYTES];
    read_exact(&mut tls, &mut client_proof).await?;
    if !verify(&key, CLIENT_LABEL, &[&transcript, &binding], &client_proof) {
        return Err(fail("local owner proof refused"));
    }
    Ok(ProvenConnection { tls })
}

/// The client's half: connect to `address`, verify the agent's proof first
/// and return the admitted TLS stream with the installation ID the agent
/// sent inside it. With `expected_installation`, any other ID is refused
/// before the stream is returned, so before any device credential is sent.
pub async fn connect(
    address: SocketAddr,
    owner_token: &str,
    expected_installation: Option<&str>,
) -> Result<(ClientStream, String), ProofError> {
    tokio::time::timeout(PROOF_TIMEOUT, async {
        let tcp = TcpStream::connect(address).await.map_err(|error| {
            let message = format!("connect local owner listener {address}: {error}");
            match error.kind() {
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut => {
                    unavailable(message)
                }
                _ => fail(message),
            }
        })?;
        let _ = tcp.set_nodelay(true);
        connect_stream(tcp, owner_token, expected_installation).await
    })
    .await
    .map_err(|_| unavailable("local owner proof timed out"))?
}

/// `connect` on an already-open socket (for tests and relays).
pub async fn connect_stream(
    mut tcp: TcpStream,
    owner_token: &str,
    expected_installation: Option<&str>,
) -> Result<(ClientStream, String), ProofError> {
    if owner_token.is_empty() {
        return Err(fail("agent owner token is empty"));
    }
    let client_nonce = random::<NONCE_BYTES>()?;
    let mut hello = MAGIC.to_vec();
    hello.push(VERSION);
    hello.extend_from_slice(&client_nonce);
    write_all(&mut tcp, &hello).await?;

    let mut rest = [0u8; 1 + NONCE_BYTES + DIGEST_BYTES + PROOF_BYTES];
    read_exact(&mut tcp, &mut rest).await?;
    if rest[0] != VERSION {
        return Err(fail("unexpected local owner reply"));
    }
    let rest = &rest[1..];
    let mut server_nonce = [0u8; NONCE_BYTES];
    server_nonce.copy_from_slice(&rest[..NONCE_BYTES]);
    let mut digest = [0u8; DIGEST_BYTES];
    digest.copy_from_slice(&rest[NONCE_BYTES..NONCE_BYTES + DIGEST_BYTES]);
    let server_proof = &rest[NONCE_BYTES + DIGEST_BYTES..];
    let transcript = transcript(&client_nonce, &server_nonce, &digest);
    let key = proof_key(owner_token);
    if !verify(&key, SERVER_LABEL, &[&transcript], server_proof) {
        return Err(ProofError {
            authentication: true,
            ..fail("the local agent did not prove the owner token; refusing to connect")
        });
    }

    let provider = provider();
    let verifier = Arc::new(PinnedRawKey {
        digest,
        algorithms: provider.signature_verification_algorithms,
    });
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| fail(format!("client TLS config: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.enable_early_data = false;
    config.resumption = rustls::client::Resumption::disabled();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let name = ServerName::try_from(SERVER_NAME).map_err(|_| fail("server name"))?;
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .map_err(|e| fail(format!("local owner TLS: {e}")))?;
    let binding = exporter(tls.get_ref().1.export_keying_material(
        [0u8; 32],
        EXPORTER_LABEL,
        None,
    ))?;
    let proof = sign(&key, CLIENT_LABEL, &[&transcript, &binding]);
    write_all(&mut tls, &proof).await?;
    let mut ack = [0u8; 2];
    read_exact(&mut tls, &mut ack)
        .await
        .map_err(|_| fail("the local agent refused the owner proof"))?;
    if ack[0] != ACK || ack[1] as usize > MAX_INSTALLATION_ID {
        return Err(fail("the local agent refused the owner proof"));
    }
    // Inside TLS pinned to the key the agent's proof covered.
    let mut id = vec![0u8; ack[1] as usize];
    read_exact(&mut tls, &mut id).await?;
    let installation_id =
        String::from_utf8(id).map_err(|_| fail("installation ID is not UTF-8"))?;
    if let Some(expected) = expected_installation {
        if expected != installation_id {
            return Err(fail(
                "the local agent proved a different installation; set up local trust again",
            ));
        }
    }
    Ok((tls, installation_id))
}

/// Accepts exactly the raw public key whose digest the agent's proof covered.
#[derive(Debug)]
struct PinnedRawKey {
    digest: [u8; DIGEST_BYTES],
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedRawKey {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let presented = sha256(end_entity.as_ref());
        // Digests are public; compare in constant time anyway.
        if intermediates.is_empty() && constant_time_eq(&presented, &self.digest) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOffered,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(cert.as_ref()),
            dss,
            &self.algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

/// Encode a device proof for `DEVICE_METADATA`.
pub fn device_proof(device_id: &str, secret: &[u8]) -> String {
    use base64::Engine;
    format!(
        "{device_id}:{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret)
    )
}

/// Decode `DEVICE_METADATA`; `None` for anything malformed.
pub fn parse_device_proof(value: &str) -> Option<(String, [u8; DEVICE_SECRET_BYTES])> {
    use base64::Engine;
    let (id, secret) = value.split_once(':')?;
    if id.is_empty() || id.len() > 64 {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(secret)
        .ok()?;
    Some((id.to_string(), bytes.try_into().ok()?))
}

/// A fresh desktop device secret.
pub fn new_device_secret() -> Result<[u8; DEVICE_SECRET_BYTES], ProofError> {
    random::<DEVICE_SECRET_BYTES>()
}

/// A tonic channel to the agent's local-owner listener. Every new HTTP/2
/// connection runs the full proof; the channel never falls back to plain
/// gRPC or to bearer admission.
pub async fn channel(
    address: SocketAddr,
    owner_token: String,
    expected_installation: Option<String>,
) -> Result<tonic::transport::Channel, tonic::transport::Error> {
    owner_endpoint()
        .connect_with_connector(Connector {
            address,
            owner_token: Arc::new(owner_token),
            expected_installation: expected_installation.map(Arc::new),
            root: None,
            observed: None,
        })
        .await
}

mod observed;
pub(super) mod shared;
pub use observed::{channel_with_connection, ConnectionState};

fn owner_endpoint() -> tonic::transport::Endpoint {
    use super::metadata::{RELAY_CONNECTION_WINDOW, RELAY_STREAM_WINDOW};
    tonic::transport::Endpoint::from_static("http://gitterm-agent.local")
        .initial_connection_window_size(RELAY_CONNECTION_WINDOW)
        .initial_stream_window_size(RELAY_STREAM_WINDOW)
}

/// Resolve the published listener again on every new transport connection.
pub(super) async fn channel_at_root(
    root: &std::path::Path,
    expected_installation: Option<String>,
) -> Result<tonic::transport::Channel, tonic::transport::Error> {
    owner_endpoint()
        .connect_with_connector(root_connector(root, expected_installation))
        .await
}

fn root_connector(root: &std::path::Path, expected_installation: Option<String>) -> Connector {
    Connector {
        address: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        owner_token: Arc::new(String::new()),
        expected_installation: expected_installation.map(Arc::new),
        root: Some(Arc::new(root.to_path_buf())),
        observed: None,
    }
}

#[derive(Clone)]
struct Connector {
    address: SocketAddr,
    owner_token: Arc<String>,
    expected_installation: Option<Arc<String>>,
    root: Option<Arc<std::path::PathBuf>>,
    observed: Option<tokio::sync::watch::Sender<ConnectionState>>,
}

impl tonic::codegen::Service<tonic::codegen::http::Uri> for Connector {
    type Response = hyper_util::rt::TokioIo<observed::Stream>;
    type Error = ProofError;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, _uri: tonic::codegen::http::Uri) -> Self::Future {
        let this = self.clone();
        Box::pin(async move {
            // An observed channel leaves reconnection to its caller. A unary
            // request racing EOF must not reconnect without a new Handshake.
            if this
                .observed
                .as_ref()
                .is_some_and(|state| *state.borrow() != ConnectionState::Connecting)
            {
                return Err(unavailable("the observed local owner connection ended"));
            }
            let agent = match this.root {
                Some(root) => tokio::task::spawn_blocking(move || {
                    super::stage4_client::LocalAgent::read(&root)
                })
                .await
                .map_err(|_| fail("read the local owner address"))?
                .map_err(|error| {
                    if error.is_startup_unavailable() {
                        unavailable("read the local owner address")
                    } else {
                        fail("read the local owner address")
                    }
                })?,
                None => super::stage4_client::LocalAgent::new(
                    this.address,
                    this.owner_token.as_str().to_owned(),
                ),
            };
            let (stream, _) = connect(
                agent.address,
                agent.token(),
                this.expected_installation.as_deref().map(String::as_str),
            )
            .await?;
            Ok(hyper_util::rt::TokioIo::new(observed::Stream::new(
                stream,
                this.observed,
            )))
        })
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Hand-driven halves of the exchange, for forged and replayed proofs.
    use super::*;

    /// What a client sends and sees, so a test can replay or alter it.
    pub struct Captured {
        pub client_proof: [u8; PROOF_BYTES],
    }

    /// Run the client half but send `proof_override` (when set) instead of
    /// the real client proof. Returns the real proof it computed and whether
    /// the agent acknowledged.
    pub async fn client_with_proof(
        address: SocketAddr,
        owner_token: &str,
        proof_override: Option<[u8; PROOF_BYTES]>,
    ) -> Result<(Captured, bool), ProofError> {
        let mut tcp = TcpStream::connect(address)
            .await
            .map_err(|e| fail(e.to_string()))?;
        let client_nonce = random::<NONCE_BYTES>()?;
        let mut hello = MAGIC.to_vec();
        hello.push(VERSION);
        hello.extend_from_slice(&client_nonce);
        write_all(&mut tcp, &hello).await?;
        let mut rest = [0u8; 1 + NONCE_BYTES + DIGEST_BYTES + PROOF_BYTES];
        read_exact(&mut tcp, &mut rest).await?;
        let rest = &rest[1..];
        let mut server_nonce = [0u8; NONCE_BYTES];
        server_nonce.copy_from_slice(&rest[..NONCE_BYTES]);
        let mut digest = [0u8; DIGEST_BYTES];
        digest.copy_from_slice(&rest[NONCE_BYTES..NONCE_BYTES + DIGEST_BYTES]);
        let transcript = transcript(&client_nonce, &server_nonce, &digest);
        let provider = provider();
        let verifier = Arc::new(PinnedRawKey {
            digest,
            algorithms: provider.signature_verification_algorithms,
        });
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from(SERVER_NAME).unwrap(), tcp)
            .await
            .map_err(|e| fail(e.to_string()))?;
        let binding = exporter(tls.get_ref().1.export_keying_material(
            [0u8; 32],
            EXPORTER_LABEL,
            None,
        ))?;
        let real = sign(
            &proof_key(owner_token),
            CLIENT_LABEL,
            &[&transcript, &binding],
        );
        write_all(&mut tls, &proof_override.unwrap_or(real)).await?;
        let mut ack = [0u8; 1];
        let acknowledged = matches!(tls.read(&mut ack).await, Ok(1) if ack[0] == ACK);
        Ok((Captured { client_proof: real }, acknowledged))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "owner-token-fixture";

    /// An agent half on a loopback port that reports each outcome.
    async fn agent(
        token: &'static str,
        installation: &'static str,
    ) -> (
        SocketAddr,
        Arc<ServerIdentity>,
        tokio::sync::mpsc::UnboundedReceiver<Result<(), String>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let identity = Arc::new(ServerIdentity::generate().unwrap());
        let served = identity.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let identity = served.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let admitted = match accept(tcp, &identity, token).await {
                        Ok(proven) => proven.admit(installation).await,
                        Err(error) => Err(error),
                    };
                    let outcome = match admitted {
                        Ok(mut tls) => {
                            // Echo one byte so the client sees an admitted stream.
                            let mut byte = [0u8; 1];
                            if tls.read_exact(&mut byte).await.is_ok() {
                                let _ = tls.write_all(&byte).await;
                            }
                            Ok(())
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    let _ = tx.send(outcome);
                });
            }
        });
        (address, identity, rx)
    }

    #[tokio::test]
    async fn genuine_proof_is_admitted_and_reports_the_installation() {
        let (address, _, mut outcomes) = agent(TOKEN, "inst-1").await;
        let (mut tls, installation) = connect(address, TOKEN, Some("inst-1")).await.unwrap();
        assert_eq!(installation, "inst-1");
        tls.write_all(b"x").await.unwrap();
        let mut echo = [0u8; 1];
        tls.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"x");
        assert_eq!(outcomes.recv().await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn forged_client_proof_is_refused() {
        let (address, _, mut outcomes) = agent(TOKEN, "inst-1").await;
        // Positive control on the same agent.
        let (_, acknowledged) = test_support::client_with_proof(address, TOKEN, None)
            .await
            .unwrap();
        assert!(acknowledged);
        assert_eq!(outcomes.recv().await.unwrap(), Ok(()));
        // A caller without the token signs with another key.
        let (_, acknowledged) = test_support::client_with_proof(address, "guessed", None)
            .await
            .unwrap();
        assert!(!acknowledged);
        assert!(outcomes.recv().await.unwrap().is_err());
    }

    #[tokio::test]
    async fn replayed_client_proof_is_refused() {
        let (address, _, mut outcomes) = agent(TOKEN, "inst-1").await;
        let (captured, acknowledged) = test_support::client_with_proof(address, TOKEN, None)
            .await
            .unwrap();
        assert!(acknowledged);
        assert_eq!(outcomes.recv().await.unwrap(), Ok(()));
        // The same bytes on a fresh connection: new nonces, new exporter.
        let (_, acknowledged) =
            test_support::client_with_proof(address, "not-the-token", Some(captured.client_proof))
                .await
                .unwrap();
        assert!(!acknowledged);
        assert!(outcomes.recv().await.unwrap().is_err());
    }

    #[tokio::test]
    async fn client_refuses_a_squatter_before_sending_its_proof() {
        // A squatter without the token cannot sign the transcript.
        let (address, _, mut outcomes) = agent("squatter-guess", "inst-1").await;
        let error = connect(address, TOKEN, None).await.unwrap_err();
        assert!(error.to_string().contains("did not prove the owner token"));
        // The squatter never received a client proof (it fails reading one).
        assert!(outcomes.recv().await.unwrap().is_err());
    }

    #[tokio::test]
    async fn client_refuses_a_different_installation() {
        let (address, _, _) = agent(TOKEN, "copied-root").await;
        let error = connect(address, TOKEN, Some("inst-1")).await.unwrap_err();
        assert!(error.to_string().contains("different installation"));
    }

    /// A relay that forwards the genuine proof but terminates TLS with its
    /// own key fails the pin; rewriting the digest breaks the proof.
    #[tokio::test]
    async fn relay_with_substituted_key_is_refused() {
        let (real, _, _) = agent(TOKEN, "inst-1").await;
        // Positive control: the real agent admits this client.
        connect(real, TOKEN, Some("inst-1")).await.unwrap();
        for rewrite_digest in [false, true] {
            let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let relay_address = relay.local_addr().unwrap();
            let relay_identity = Arc::new(ServerIdentity::generate().unwrap());
            tokio::spawn(async move {
                let (mut client, _) = relay.accept().await.unwrap();
                let mut upstream = TcpStream::connect(real).await.unwrap();
                let mut hello = [0u8; 37];
                client.read_exact(&mut hello).await.unwrap();
                upstream.write_all(&hello).await.unwrap();
                let mut body = vec![0u8; 1 + 96];
                upstream.read_exact(&mut body).await.unwrap();
                if rewrite_digest {
                    let at = 1 + NONCE_BYTES;
                    body[at..at + DIGEST_BYTES].copy_from_slice(&relay_identity.digest());
                }
                client.write_all(&body).await.unwrap();
                // Terminate TLS with the relay's own key.
                let _ = tokio_rustls::TlsAcceptor::from(relay_identity.config.clone())
                    .accept(client)
                    .await;
            });
            let error = connect(relay_address, TOKEN, Some("inst-1"))
                .await
                .unwrap_err()
                .to_string();
            if rewrite_digest {
                assert!(error.contains("did not prove"), "{error}");
            } else {
                assert!(error.contains("TLS"), "{error}");
            }
        }
    }

    #[test]
    fn device_proof_round_trips_and_rejects_malformed_values() {
        let secret = [7u8; DEVICE_SECRET_BYTES];
        let encoded = device_proof("device-1", &secret);
        assert_eq!(
            parse_device_proof(&encoded),
            Some(("device-1".into(), secret))
        );
        assert_eq!(parse_device_proof("device-1"), None);
        assert_eq!(parse_device_proof(":AAAA"), None);
        assert_eq!(parse_device_proof("device-1:short"), None);
    }
}
