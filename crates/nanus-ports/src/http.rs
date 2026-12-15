//! Which HTTP transport version a model adapter should speak.
//!
//! `nanus` talks to model endpoints over HTTP/1.1 and HTTP/2 via TLS/TCP, and over
//! HTTP/3 via QUIC/UDP. Because UDP 443 is blocked on some corporate networks and
//! because not every provider advertises HTTP/3 on every endpoint, callers choose a
//! policy rather than a hard-coded socket type.

use core::fmt;

/// The HTTP transport policy for outbound model requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HttpVersion {
    /// Automatic selection: use HTTP/1.1 or HTTP/2 initially, upgrade same-origin
    /// `https://` endpoints when the server advertises `Alt-Svc: h3`, and fall back
    /// to HTTP/2 / HTTP/1.1 if the QUIC handshake fails before sending.
    #[default]
    Auto,
    /// Prefer HTTP/3 over QUIC immediately on `https://` endpoints, falling back to
    /// HTTP/2 / HTTP/1.1 if the QUIC or HTTP/3 handshake fails before sending.
    Http3,
    /// Require HTTP/3 over QUIC exclusively. Refuses non-`https://` endpoints and
    /// never falls back to HTTP/1.1 or HTTP/2.
    Http3Only,
}

impl HttpVersion {
    /// The canonical lowercase spelling used in configuration and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Http3 => "http3",
            Self::Http3Only => "http3_only",
        }
    }
}

impl fmt::Display for HttpVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_http_version_is_auto() {
        assert_eq!(HttpVersion::default(), HttpVersion::Auto);
        assert_eq!(HttpVersion::Auto.as_str(), "auto");
    }

    #[test]
    fn every_variant_has_a_distinct_display_name() {
        let names = [
            HttpVersion::Auto.to_string(),
            HttpVersion::Http3.to_string(),
            HttpVersion::Http3Only.to_string(),
        ];
        assert_eq!(names, ["auto", "http3", "http3_only"]);
    }
}
