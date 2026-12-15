//! TLS 1.3 and QUIC transport configuration for HTTP/3 clients.

use std::sync::Arc;
use std::time::Duration;

use nanus_ports::HttpTimeouts;
use quinn::crypto::rustls::QuicClientConfig;
use rustls::pki_types::CertificateDer;
use rustls_platform_verifier::BuilderVerifierExt;

use crate::error::Http3Error;

/// Maximum QUIC transport idle timeout we request (24 hours), well within QUIC `VarInt`.
const MAX_QUIC_IDLE_SECS: u64 = 86_400;

/// Minimum QUIC transport idle timeout (60 seconds).
const MIN_QUIC_IDLE_SECS: u64 = 60;

/// Periodic QUIC PING keepalive to prevent NAT/firewall UDP bindings from expiring
/// during long model reasoning silences.
const QUIC_KEEP_ALIVE_SECS: u64 = 15;

/// Builds a `quinn::ClientConfig` pinned to TLS 1.3, `aws-lc-rs`, and ALPN `h3`.
pub fn build_client_config(
    timeouts: HttpTimeouts,
    root_certs_der: &[Vec<u8>],
) -> Result<quinn::ClientConfig, Http3Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| Http3Error::Tls(err.to_string()))?;

    let mut tls = if root_certs_der.is_empty() {
        builder
            .with_platform_verifier()
            .map_err(|err| Http3Error::Tls(err.to_string()))?
            .with_no_client_auth()
    } else {
        let mut store = rustls::RootCertStore::empty();
        for cert in root_certs_der {
            store
                .add(CertificateDer::from(cert.clone()))
                .map_err(|err| Http3Error::Tls(format!("invalid root certificate: {err}")))?;
        }
        builder.with_root_certificates(store).with_no_client_auth()
    };

    tls.alpn_protocols = vec![b"h3".to_vec()];

    let quic_crypto = QuicClientConfig::try_from(tls)
        .map_err(|err| Http3Error::Tls(format!("quic tls setup failed: {err}")))?;

    let mut config = quinn::ClientConfig::new(Arc::new(quic_crypto));
    config.transport_config(Arc::new(build_transport_config(timeouts)));
    Ok(config)
}

fn build_transport_config(timeouts: HttpTimeouts) -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    let target_idle = timeouts
        .idle()
        .saturating_mul(2)
        .max(Duration::from_secs(MIN_QUIC_IDLE_SECS))
        .min(Duration::from_secs(MAX_QUIC_IDLE_SECS));

    if let Ok(idle) = quinn::IdleTimeout::try_from(target_idle) {
        transport.max_idle_timeout(Some(idle));
    }
    transport.keep_alive_interval(Some(Duration::from_secs(QUIC_KEEP_ALIVE_SECS)));
    transport
}
