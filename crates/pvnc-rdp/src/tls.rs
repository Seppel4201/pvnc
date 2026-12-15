//! TLS for RDP. Windows, GNOME and xrdp use self-signed certificates, so instead of a
//! certificate authority we pin the certificate the first time (trust on first use): the
//! caller passes the fingerprint it saw last time, and a different certificate is refused.

use std::io::Write as _;
use std::net::TcpStream;
use std::sync::{Arc, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

use crate::Error;

pub type TlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

/// SHA-256 of the server's certificate.
pub type Fingerprint = [u8; 32];

pub struct Upgraded {
    pub stream: TlsStream,
    /// The certificate's public key, which CredSSP binds the login to.
    pub public_key: Vec<u8>,
    pub fingerprint: Fingerprint,
}

/// What to do with the server's certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pin {
    /// First connection: accept and report the fingerprint.
    FirstUse,
    /// Only this certificate is accepted.
    Expect(Fingerprint),
}

/// Pins the certificate and still checks that the server owns its key.
#[derive(Debug)]
struct PinVerifier {
    pin: Pin,
    seen: Mutex<Option<Fingerprint>>,
    algorithms: WebPkiSupportedAlgorithms,
}

/// Whether a certificate with fingerprint `seen` may be used under `pin`.
pub fn check_pin(pin: Pin, seen: &Fingerprint) -> bool {
    match pin {
        Pin::FirstUse => true,
        Pin::Expect(expected) => expected == *seen,
    }
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp: Fingerprint = Sha256::digest(end_entity.as_ref()).into();
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(fp);
        if check_pin(self.pin, &fp) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("certificate changed".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// Switch the connection to TLS.
pub fn upgrade(tcp: TcpStream, host: &str, pin: Pin) -> Result<Upgraded, Error> {
    // The post-quantum key exchange needs aws-lc; ring keeps the build free of C toolchains.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinVerifier {
        pin,
        seen: Mutex::new(None),
        algorithms: provider.signature_verification_algorithms,
    });
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(tls_err)?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    // CredSSP does not support TLS session resumption.
    config.resumption = rustls::client::Resumption::disabled();
    // The name only matters for SNI; servers here don't use it.
    let name = ServerName::try_from(host.to_owned())
        .unwrap_or_else(|_| ServerName::try_from("rdp.invalid").expect("valid name"));
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(tls_err)?;
    let mut stream = rustls::StreamOwned::new(conn, tcp);
    // Drive the handshake so the certificate is known.
    if let Err(e) = stream.flush() {
        let seen = *verifier.seen.lock().unwrap_or_else(|e| e.into_inner());
        return Err(match seen {
            Some(fp) if !check_pin(pin, &fp) => Error::CertificateChanged(fp),
            _ => Error::Io(e),
        });
    }
    let cert = stream
        .conn
        .peer_certificates()
        .and_then(|c| c.first())
        .ok_or(Error::Protocol("server sent no certificate".into()))?;
    let fingerprint: Fingerprint = Sha256::digest(cert.as_ref()).into();
    let public_key = public_key(cert.as_ref())?;
    Ok(Upgraded {
        stream,
        public_key,
        fingerprint,
    })
}

fn public_key(cert: &[u8]) -> Result<Vec<u8>, Error> {
    use x509_cert::der::Decode as _;
    let cert = x509_cert::Certificate::from_der(cert)
        .map_err(|e| Error::Protocol(format!("bad server certificate: {e}")))?;
    cert.tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .as_bytes()
        .map(<[u8]>::to_vec)
        .ok_or(Error::Protocol("bad server certificate key".into()))
}

fn tls_err(e: rustls::Error) -> Error {
    Error::Protocol(format!("TLS: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_use_accepts_any_certificate() {
        assert!(check_pin(Pin::FirstUse, &[7; 32]));
    }

    #[test]
    fn pinned_certificate_must_match() {
        assert!(check_pin(Pin::Expect([7; 32]), &[7; 32]));
        assert!(!check_pin(Pin::Expect([7; 32]), &[8; 32]));
    }
}
