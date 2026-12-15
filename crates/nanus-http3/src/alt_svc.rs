//! Same-origin RFC 7838 `Alt-Svc` parsing and bounded discovery cache.
//!
//! `nanus` forbids HTTP redirects so credentials never leave the configured host. The same
//! rule applies to `Alt-Svc`: only same-origin `h3=":port"` advertisements (empty host,
//! non-zero port) are accepted, and any cross-host authority (`h3="other.example:443"`) is
//! ignored.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use url::Url;

use crate::error::Http3Error;

/// Maximum distinct origins tracked in one [`AltSvcCache`].
const MAX_ORIGINS: usize = 64;

/// RFC 7838 §3.1 default freshness lifetime when `ma` is omitted (24 hours).
const DEFAULT_ALT_SVC_MAX_AGE_SECS: u64 = 86_400;

/// Upper bound on cached `ma` lifetime (7 days) to keep `Instant` arithmetic well-bounded.
const MAX_ALT_SVC_MAX_AGE_SECS: u64 = 7 * 86_400;

/// An `https://` origin identified by lowercase host and TCP/UDP port.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Origin {
    host: String,
    port: u16,
}

impl Origin {
    /// Creates an origin from a host and port.
    #[must_use]
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into().to_ascii_lowercase(),
            port,
        }
    }

    /// Parses an `https://` URL into its [`Origin`], returning `None` for non-HTTPS or
    /// hostless URLs.
    #[must_use]
    pub fn from_https_url(raw: &str) -> Option<Self> {
        let parsed = Url::parse(raw).ok()?;
        if parsed.scheme() != "https" {
            return None;
        }
        let host = parsed.host_str()?;
        let port = parsed.port_or_known_default()?;
        Some(Self::new(host, port))
    }

    /// Parses an `https://` URL or returns [`Http3Error::InvalidUrl`].
    pub(crate) fn require_https_url(raw: &str) -> Result<(Self, Url), Http3Error> {
        let parsed = Url::parse(raw)
            .map_err(|err| Http3Error::InvalidUrl(format!("malformed url: {err}")))?;
        if parsed.scheme() != "https" {
            return Err(Http3Error::InvalidUrl(format!(
                "http/3 requires an https:// endpoint, got scheme `{}`",
                parsed.scheme()
            )));
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| Http3Error::InvalidUrl("url has no host".to_string()))?;
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| Http3Error::InvalidUrl("url has no port".to_string()))?;
        Ok((Self::new(host, port), parsed))
    }

    /// Lowercase hostname (`url::Url::host_str` keeps brackets for IPv6 literals, which
    /// [`Self::bare_host`] strips for TLS SNI and DNS lookup).
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Hostname suitable for TLS SNI and DNS lookup (brackets stripped on IPv6 literals).
    #[must_use]
    pub fn bare_host(&self) -> &str {
        self.host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(&self.host)
    }

    /// Origin port (defaults to `443` for `https://`).
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }
}

/// Outcome of parsing an `Alt-Svc` header value for same-origin `h3` support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AltSvcDirective {
    /// The server asked clients to clear cached alternative services (`Alt-Svc: clear`).
    Clear,
    /// The server advertised RFC 9114 `h3` on the same host at the given UDP port.
    SameOriginPort(u16),
    /// No usable same-origin `h3` advertisement was present.
    Ignore,
}

/// Parses an RFC 7838 `Alt-Svc` header value for a same-origin `h3` advertisement.
///
/// Only protocol identifier `h3` (RFC 9114) with an empty host (`":port"`), a valid
/// non-zero port, and a non-zero `ma` lifetime is accepted. Draft identifiers (`h3-29`),
/// cross-host authorities (`"other.host:443"`), `ma=0` expirations, and malformed entries
/// are ignored.
#[must_use]
pub fn parse_alt_svc_h3(header_value: &str) -> AltSvcDirective {
    match parse_alt_svc_h3_detailed(header_value) {
        ParsedDirective::Clear => AltSvcDirective::Clear,
        ParsedDirective::SameOrigin { port, .. } => AltSvcDirective::SameOriginPort(port),
        ParsedDirective::ExpiredH3 | ParsedDirective::Ignore => AltSvcDirective::Ignore,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedDirective {
    Clear,
    SameOrigin { port: u16, max_age: Duration },
    ExpiredH3,
    Ignore,
}

fn parse_alt_svc_h3_detailed(header_value: &str) -> ParsedDirective {
    let trimmed = header_value.trim();
    if trimmed.eq_ignore_ascii_case("clear") {
        return ParsedDirective::Clear;
    }

    let mut saw_expired = false;
    for entry in split_outside_quotes(trimmed, ',') {
        match parse_single_h3_entry(entry) {
            EntryOutcome::Valid { port, max_age } => {
                return ParsedDirective::SameOrigin { port, max_age };
            }
            EntryOutcome::Expired => saw_expired = true,
            EntryOutcome::Ignore => {}
        }
    }

    if saw_expired {
        ParsedDirective::ExpiredH3
    } else {
        ParsedDirective::Ignore
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryOutcome {
    Valid { port: u16, max_age: Duration },
    Expired,
    Ignore,
}

fn parse_single_h3_entry(entry: &str) -> EntryOutcome {
    let mut parts = split_outside_quotes(entry, ';').into_iter();
    let Some(main) = parts.next().map(str::trim) else {
        return EntryOutcome::Ignore;
    };
    let Some((proto, raw_authority)) = main.split_once('=') else {
        return EntryOutcome::Ignore;
    };
    if proto.trim() != "h3" {
        return EntryOutcome::Ignore;
    }
    let Some(authority) = raw_authority
        .trim()
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return EntryOutcome::Ignore;
    };
    // Strictly same-origin: the authority must start with `:` (empty host).
    let Some(port) = authority
        .strip_prefix(':')
        .and_then(|port_str| port_str.parse::<u16>().ok())
        .filter(|&p| p != 0)
    else {
        return EntryOutcome::Ignore;
    };

    let mut max_age_secs = DEFAULT_ALT_SVC_MAX_AGE_SECS;
    for param in parts {
        let Some((key, raw_val)) = param.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("ma") {
            // RFC 7838 §3: a parameter's value is a token or a quoted string.
            let val = raw_val.trim();
            let val = val
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .unwrap_or(val);
            let Ok(secs) = val.parse::<u64>() else {
                return EntryOutcome::Ignore;
            };
            max_age_secs = secs;
        }
    }
    if max_age_secs == 0 {
        return EntryOutcome::Expired;
    }
    EntryOutcome::Valid {
        port,
        max_age: Duration::from_secs(max_age_secs.min(MAX_ALT_SVC_MAX_AGE_SECS)),
    }
}

/// Splits `input` on unquoted occurrences of `delim`, honoring backslash escapes inside
/// RFC 9110 quoted strings.
fn split_outside_quotes(input: &str, delim: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if !in_quotes && ch == delim {
            parts.push(&input[start..idx]);
            start = idx.saturating_add(ch.len_utf8());
        }
    }
    parts.push(&input[start..]);
    parts
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OriginEntry {
    Advertised { port: u16, expires_at: Instant },
    Failed,
}

#[derive(Debug, Default)]
struct CacheInner {
    entries: HashMap<Origin, OriginEntry>,
}

impl CacheInner {
    fn prune_expired(&mut self, now: Instant) {
        self.entries.retain(|_, entry| match entry {
            OriginEntry::Advertised { expires_at, .. } => *expires_at > now,
            OriginEntry::Failed => true,
        });
    }
}

/// Thread-safe, bounded cache of discovered same-origin `h3` endpoints and failed QUIC
/// origins.
#[derive(Clone, Debug, Default)]
pub struct AltSvcCache {
    inner: Arc<Mutex<CacheInner>>,
}

impl AltSvcCache {
    /// Creates an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records `Alt-Svc` response header values observed from `origin`.
    ///
    /// A failed origin is not re-enabled until the server clears or restarts, so a
    /// UDP-blocked network does not repeatedly pay a QUIC handshake timeout on every turn.
    pub fn observe<'a>(&self, origin: &Origin, header_values: impl IntoIterator<Item = &'a str>) {
        self.observe_at(origin, header_values, Instant::now());
    }

    fn observe_at<'a>(
        &self,
        origin: &Origin,
        header_values: impl IntoIterator<Item = &'a str>,
        now: Instant,
    ) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for value in header_values {
            match parse_alt_svc_h3_detailed(value) {
                ParsedDirective::Clear => {
                    guard.entries.remove(origin);
                }
                ParsedDirective::ExpiredH3 => {
                    if matches!(
                        guard.entries.get(origin),
                        Some(OriginEntry::Advertised { .. })
                    ) {
                        guard.entries.remove(origin);
                    }
                }
                ParsedDirective::SameOrigin { port, max_age } => {
                    if matches!(guard.entries.get(origin), Some(OriginEntry::Failed)) {
                        continue;
                    }
                    if guard.entries.len() >= MAX_ORIGINS && !guard.entries.contains_key(origin) {
                        guard.prune_expired(now);
                    }
                    if guard.entries.len() >= MAX_ORIGINS && !guard.entries.contains_key(origin) {
                        continue;
                    }
                    if let Some(expires_at) = now.checked_add(max_age) {
                        guard
                            .entries
                            .insert(origin.clone(), OriginEntry::Advertised { port, expires_at });
                    }
                }
                ParsedDirective::Ignore => {}
            }
        }
    }

    /// Returns the cached same-origin `h3` UDP port for `origin`, if advertised, unexpired,
    /// and not marked failed.
    #[must_use]
    pub fn h3_port(&self, origin: &Origin) -> Option<u16> {
        self.h3_port_at(origin, Instant::now())
    }

    fn h3_port_at(&self, origin: &Origin, now: Instant) -> Option<u16> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.entries.get(origin) {
            Some(OriginEntry::Advertised { port, expires_at }) if *expires_at > now => Some(*port),
            Some(OriginEntry::Advertised { .. } | OriginEntry::Failed) | None => None,
        }
    }

    /// Whether QUIC/HTTP/3 has already failed for `origin` in this client's lifetime.
    #[must_use]
    pub fn is_failed(&self, origin: &Origin) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        matches!(guard.entries.get(origin), Some(OriginEntry::Failed))
    }

    /// Marks `origin` as unable to reach HTTP/3 so `Auto` and `Http3` stop retrying QUIC.
    pub fn mark_failed(&self, origin: &Origin) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.entries.len() >= MAX_ORIGINS && !guard.entries.contains_key(origin) {
            guard.prune_expired(Instant::now());
        }
        if guard.entries.len() >= MAX_ORIGINS && !guard.entries.contains_key(origin) {
            return;
        }
        guard.entries.insert(origin.clone(), OriginEntry::Failed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_same_origin_h3_header() {
        assert_eq!(
            parse_alt_svc_h3(r#"h3=":443"; ma=86400"#),
            AltSvcDirective::SameOriginPort(443)
        );
        assert_eq!(
            parse_alt_svc_h3(r#"h3-29=":443"; ma=2592000, h3=":8443"; ma=2592000, persist=1"#),
            AltSvcDirective::SameOriginPort(8443)
        );
    }

    #[test]
    fn rejects_cross_host_draft_and_zero_port_entries() {
        assert_eq!(
            parse_alt_svc_h3(r#"h3="evil.example:443"; ma=86400"#),
            AltSvcDirective::Ignore
        );
        assert_eq!(
            parse_alt_svc_h3(r#"h3-29=":443"; ma=86400"#),
            AltSvcDirective::Ignore
        );
        assert_eq!(
            parse_alt_svc_h3(r#"h3=":0"; ma=86400"#),
            AltSvcDirective::Ignore
        );
        assert_eq!(
            parse_alt_svc_h3(r#"h3=":notaport""#),
            AltSvcDirective::Ignore
        );
    }

    #[test]
    fn parses_clear_directive_case_insensitively() {
        assert_eq!(parse_alt_svc_h3("clear"), AltSvcDirective::Clear);
        assert_eq!(parse_alt_svc_h3("  CLEAR "), AltSvcDirective::Clear);
    }

    #[test]
    fn cache_observes_clears_and_remembers_failures() {
        let cache = AltSvcCache::new();
        let origin = Origin::new("api.example.com", 443);

        assert_eq!(cache.h3_port(&origin), None);
        cache.observe(&origin, [r#"h3=":8443"; ma=3600"#]);
        assert_eq!(cache.h3_port(&origin), Some(8443));

        cache.mark_failed(&origin);
        assert!(cache.is_failed(&origin));
        assert_eq!(cache.h3_port(&origin), None);

        // Re-observing an advertisement does not undo a failed-QUIC verdict.
        cache.observe(&origin, [r#"h3=":443"; ma=3600"#]);
        assert!(cache.is_failed(&origin));
        assert_eq!(cache.h3_port(&origin), None);

        // An explicit `clear` resets the origin entry.
        cache.observe(&origin, ["clear"]);
        assert!(!cache.is_failed(&origin));
        assert_eq!(cache.h3_port(&origin), None);
    }

    #[test]
    fn cache_enforces_maximum_origin_bound() {
        let cache = AltSvcCache::new();
        for idx in 0..=MAX_ORIGINS {
            let origin = Origin::new(format!("host-{idx}.example.com"), 443);
            cache.observe(&origin, [r#"h3=":443""#]);
        }
        let overflow = Origin::new(format!("host-{MAX_ORIGINS}.example.com"), 443);
        assert_eq!(cache.h3_port(&overflow), None);
    }

    #[test]
    fn origin_requires_https_and_lowercases_host() {
        let origin = Origin::from_https_url("https://API.Example.COM/v1/chat");
        assert_eq!(origin, Some(Origin::new("api.example.com", 443)));
        assert_eq!(
            Origin::from_https_url("http://api.example.com/v1/chat"),
            None
        );
        let ipv6 = Origin::from_https_url("https://[::1]:8443/v1/chat").expect("ipv6 origin");
        assert_eq!(ipv6.host(), "[::1]");
        assert_eq!(ipv6.bare_host(), "::1");
        assert_eq!(ipv6.port(), 8443);
    }

    #[test]
    fn handles_quoted_commas_ma_zero_and_expiration() {
        // Commas and semicolons inside earlier quoted authorities do not corrupt h3 parsing.
        assert_eq!(
            parse_alt_svc_h3(r#"other="a,b;c:443", h3=":8443"; MA=60"#),
            AltSvcDirective::SameOriginPort(8443)
        );
        // ma=0 is immediately expired and skipped in favor of a subsequent valid entry.
        assert_eq!(
            parse_alt_svc_h3(r#"h3=":443"; ma=0"#),
            AltSvcDirective::Ignore
        );
        assert_eq!(
            parse_alt_svc_h3(r#"h3=":443"; ma=0, h3=":8443"; ma=30"#),
            AltSvcDirective::SameOriginPort(8443)
        );
        // A quoted ma is the same lifetime as a bare one.
        assert_eq!(
            parse_alt_svc_h3(r#"h3=":443"; ma="60""#),
            AltSvcDirective::SameOriginPort(443)
        );
        assert_eq!(
            parse_alt_svc_h3(r#"h3=":443"; ma="0""#),
            AltSvcDirective::Ignore
        );
        // Malformed ma value is rejected rather than silently cached.
        assert_eq!(
            parse_alt_svc_h3(r#"h3=":443"; ma=abc"#),
            AltSvcDirective::Ignore
        );

        let cache = AltSvcCache::new();
        let origin = Origin::new("api.example.com", 443);
        let t0 = Instant::now();
        cache.observe_at(&origin, [r#"h3=":8443"; ma=10"#], t0);
        assert_eq!(cache.h3_port_at(&origin, t0), Some(8443));
        assert_eq!(
            cache.h3_port_at(&origin, t0 + Duration::from_secs(9)),
            Some(8443)
        );
        assert_eq!(
            cache.h3_port_at(&origin, t0 + Duration::from_secs(10)),
            None
        );

        // Observing ma=0 removes an advertised entry without clearing a Failed verdict.
        cache.observe_at(&origin, [r#"h3=":8443"; ma=60"#], t0);
        cache.observe_at(&origin, [r#"h3=":8443"; ma=0"#], t0);
        assert_eq!(cache.h3_port_at(&origin, t0), None);
        cache.mark_failed(&origin);
        cache.observe_at(&origin, [r#"h3=":8443"; ma=0"#], t0);
        assert!(cache.is_failed(&origin));

        // Expired entries are pruned before rejecting new origins at MAX_ORIGINS.
        let bounded = AltSvcCache::new();
        for idx in 0..MAX_ORIGINS {
            let o = Origin::new(format!("exp-{idx}.example.com"), 443);
            bounded.observe_at(&o, [r#"h3=":443"; ma=5"#], t0);
        }
        let fresh = Origin::new("fresh.example.com", 443);
        let t_later = t0 + Duration::from_secs(10);
        bounded.observe_at(&fresh, [r#"h3=":443"; ma=60"#], t_later);
        assert_eq!(bounded.h3_port_at(&fresh, t_later), Some(443));
    }
}
