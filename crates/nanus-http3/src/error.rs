//! Typed errors for HTTP/3 over QUIC transport operations.
//!
//! Vendor errors from `quinn`, `h3`, and `rustls` are converted into strings at this
//! boundary so no transport crate leaks into adapter public APIs or the domain.

use thiserror::Error;

/// Failure returned by [`crate::Http3Client`].
#[derive(Debug, Error)]
pub enum Http3Error {
    /// The request URL is malformed, missing a host, or not an `https://` URL.
    #[error("invalid http/3 url: {0}")]
    InvalidUrl(String),

    /// One of the caller-supplied request headers is not a valid HTTP header name or value.
    #[error("invalid http/3 header: {0}")]
    InvalidHeader(String),

    /// Failed to construct the client TLS configuration or parse custom root certificates.
    #[error("http/3 tls configuration error: {0}")]
    Tls(String),

    /// Failed before the HTTP/3 request was transmitted (socket bind, DNS, QUIC/TLS handshake,
    /// or opening the HTTP/3 connection).
    #[error("http/3 connect error: {0}")]
    Connect(String),

    /// Connecting the QUIC/HTTP/3 session exceeded the configured connect timeout.
    #[error("http/3 connect timed out")]
    ConnectTimeout,

    /// Waiting for response headers or the next response chunk exceeded the configured idle
    /// timeout.
    #[error("http/3 idle timed out")]
    IdleTimeout,

    /// An HTTP/3 stream or protocol error occurred after the request began transmitting.
    #[error("http/3 protocol error: {0}")]
    Protocol(String),
}

impl Http3Error {
    /// Whether this failure occurred strictly before any request bytes were transmitted.
    ///
    /// Only pre-dispatch failures are safe to fall back to HTTP/2 or HTTP/1.1 without
    /// risking duplicate execution of a non-idempotent `POST` request.
    #[must_use]
    pub const fn is_before_dispatch(&self) -> bool {
        matches!(self, Self::Connect(_) | Self::ConnectTimeout)
    }
}
