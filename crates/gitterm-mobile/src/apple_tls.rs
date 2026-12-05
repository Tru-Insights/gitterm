//! iOS cannot enumerate system roots. Ask Security.framework to validate the
//! server chain/hostname and keep rustls/ring's TLS handshake signature checks.
use security_framework::{
    certificate::SecCertificate, policy::SecPolicy, secure_transport::SslProtocolSide,
    trust::SecTrust,
};
use tokio_rustls::rustls::{
    self,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};

#[derive(Debug)]
pub(crate) struct AppleVerifier;
impl ServerCertVerifier for AppleVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let invalid = || {
            rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            )
        };
        let certificates = std::iter::once(end_entity)
            .chain(intermediates)
            .map(|der| SecCertificate::from_der(der.as_ref()).map_err(|_| invalid()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let policy = SecPolicy::create_ssl(SslProtocolSide::SERVER, Some(&server_name.to_str()));
        let mut trust =
            SecTrust::create_with_certificates(&certificates, &[policy]).map_err(|_| invalid())?;
        // The peer supplies its intermediates; avoid blocking the Tokio executor
        // on Security.framework fetching missing intermediates over the network.
        trust
            .set_network_fetch_allowed(false)
            .map_err(|_| invalid())?;
        trust.evaluate_with_error().map_err(|_| invalid())?;
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_peer_certificate_is_refused() {
        let result = AppleVerifier.verify_server_cert(
            &CertificateDer::from(vec![1, 2, 3]),
            &[],
            &ServerName::try_from("fixture.invalid").unwrap(),
            &[],
            UnixTime::now(),
        );
        assert!(result.is_err());
        assert!(!AppleVerifier.supported_verify_schemes().is_empty());
    }
}
