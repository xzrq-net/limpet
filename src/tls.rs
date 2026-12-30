//! Keys and TLS. Each end is an ed25519 key and nothing else: no certificates, no names (RFC 7250).
//!
//! link pins gate's key. gate lets any key in and then looks for its ticket.

use std::sync::Arc;

use anyhow::{Context, Result};
use aws_lc_rs::{rand::SystemRandom, signature::Ed25519KeyPair};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, PeerIncompatible, SignatureScheme,
    client::{
        AlwaysResolvesClientRawPublicKeys, Resumption,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{
        CryptoProvider, WebPkiSupportedAlgorithms, aws_lc_rs::sign::any_eddsa_type, verify_tls13_signature_with_raw_key,
    },
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime},
    server::{
        AlwaysResolvesServerRawPublicKeys,
        danger::{ClientCertVerified, ClientCertVerifier},
    },
    sign::CertifiedKey,
    version::TLS13,
};

use crate::wire::PROTOCOL;

/// A new private key, in PKCS#8.
pub fn generate() -> Result<Vec<u8>> {
    let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).ok().context("generate a key")?;
    Ok(key.as_ref().to_vec())
}

pub struct Key {
    certified: Arc<CertifiedKey>,
    /// The public half, as everything outside this file writes it.
    pub public: String,
}

impl Key {
    pub fn new(pkcs8: &[u8]) -> Result<Self> {
        let signer = any_eddsa_type(&PrivatePkcs8KeyDer::from(pkcs8))?;
        let public = signer.public_key().context("no public key")?.to_vec();
        let text = hex(&public);
        // rustls carries a raw public key in the place of a certificate.
        Ok(Self { certified: Arc::new(CertifiedKey::new(vec![public.into()], signer)), public: text })
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn client(key: &Key, gate: &str) -> Result<QuicClientConfig> {
    let (provider, any) = provider();
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { gate: gate.into(), any }))
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(key.certified.clone())));
    config.alpn_protocols = vec![PROTOCOL.into()];
    config.resumption = Resumption::disabled();
    Ok(config.try_into()?)
}

pub fn server(key: &Key, protocol: &[u8]) -> Result<QuicServerConfig> {
    let (provider, any) = provider();
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])?
        .with_client_cert_verifier(Arc::new(any))
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(key.certified.clone())));
    config.alpn_protocols = vec![protocol.into()];
    // link never resumes.
    config.send_tls13_tickets = 0;
    Ok(config.try_into()?)
}

/// The key that the other end of a connection proved to hold.
pub fn peer(connection: &quinn::Connection) -> Option<String> {
    let identity = connection.peer_identity()?.downcast::<Vec<CertificateDer>>().ok()?;
    Some(hex(identity.first()?))
}

/// The alert link raises when gate has another key than the pinned one, and gate when the protocols differ.
pub const WRONG_KEY: rustls::AlertDescription = rustls::AlertDescription::AccessDenied;
pub const WRONG_PROTOCOL: rustls::AlertDescription = rustls::AlertDescription::NoApplicationProtocol;

fn provider() -> (Arc<CryptoProvider>, AnyKey) {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let any = AnyKey(provider.signature_verification_algorithms);
    (Arc::new(provider), any)
}

/// Requires only that the peer holds the key it presents.
#[derive(Debug)]
struct AnyKey(WebPkiSupportedAlgorithms);

impl AnyKey {
    fn verify(&self, message: &[u8], key: &CertificateDer, signature: &DigitallySignedStruct) -> Verified {
        verify_tls13_signature_with_raw_key(message, &SubjectPublicKeyInfoDer::from(key.as_ref()), signature, &self.0)
    }
}

type Verified = Result<HandshakeSignatureValid, Error>;

impl ClientCertVerifier for AnyKey {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _: &CertificateDer,
        _: &[CertificateDer],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer, _: &DigitallySignedStruct) -> Verified {
        Err(PeerIncompatible::Tls13RequiredForQuic.into())
    }

    fn verify_tls13_signature(&self, m: &[u8], key: &CertificateDer, s: &DigitallySignedStruct) -> Verified {
        self.verify(m, key, s)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct Pinned {
    gate: String,
    any: AnyKey,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        key: &CertificateDer,
        _: &[CertificateDer],
        _: &ServerName,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if hex(key) == self.gate {
            Ok(ServerCertVerified::assertion())
        } else {
            // Raised as WRONG_KEY.
            Err(CertificateError::ApplicationVerificationFailure.into())
        }
    }

    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer, _: &DigitallySignedStruct) -> Verified {
        Err(PeerIncompatible::Tls13RequiredForQuic.into())
    }

    fn verify_tls13_signature(&self, m: &[u8], key: &CertificateDer, s: &DigitallySignedStruct) -> Verified {
        self.any.verify(m, key, s)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}
