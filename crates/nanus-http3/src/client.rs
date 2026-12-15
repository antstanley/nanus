//! Pooled, lazy-initialized HTTP/3 over QUIC client with streaming SSE body support.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::{Duration, Instant, SystemTime};

use bytes::{Buf, Bytes};
use futures::stream::{FuturesUnordered, StreamExt as _};
use futures::{Stream, stream};
use h3::client::SendRequest;
use h3::error::{Code, StreamError};
use http::header::{HeaderName, HeaderValue};
use nanus_ports::{HttpTimeouts, HttpVersion};
use tokio::sync::Mutex;

use crate::alt_svc::{AltSvcCache, Origin};
use crate::error::Http3Error;
use crate::tls::build_client_config;

/// Maximum concurrent pooled HTTP/3 origins kept by one [`Http3Client`].
const MAX_POOLED_CONNECTIONS: usize = 16;

/// Maximum resolved addresses attempted during one QUIC connect.
const MAX_CONNECT_ADDRS: usize = 8;

/// Happy-Eyeballs stagger delay before launching the next resolved address concurrently.
const CONNECT_STAGGER: Duration = Duration::from_millis(250);

/// How long a pooled connection may sit unused before it is closed rather than reused.
///
/// The transport pings every pooled connection to keep a NAT binding alive through a long
/// silence, so without this bound a connection nobody is using would be kept open, and pinged,
/// for as long as the process lives. It is also what stops a request being written to a
/// connection the far end forgot while the machine slept: the bound is measured on the wall
/// clock, which keeps counting through a suspend where the monotonic clock does not.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// The variables that route an `https://` request through a proxy, in either spelling.
const PROXY_VARIABLES: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"];

/// A boxed byte stream produced by an HTTP/3 response body.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, String>> + 'static>>;

/// An HTTP/3 response head paired with its idle-bounded streaming body.
pub struct Http3Response {
    status: u16,
    alt_svc: Vec<String>,
    body: ByteStream,
}

impl Http3Response {
    /// HTTP status code returned by the server (redirects are never followed).
    #[must_use]
    pub const fn status(&self) -> u16 {
        self.status
    }

    /// Raw `Alt-Svc` header values returned on the HTTP/3 response, if any.
    #[must_use]
    pub fn alt_svc_values(&self) -> &[String] {
        &self.alt_svc
    }

    /// Consumes the response into `(status, body)`.
    #[must_use]
    pub fn into_parts(self) -> (u16, ByteStream) {
        (self.status, self.body)
    }
}

/// Dispatch decision computed from an [`HttpVersion`] policy, a target URL, and
/// observed `Alt-Svc` state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchPlan {
    /// Send directly over HTTP/1.1 or HTTP/2 without attempting QUIC.
    Classic,
    /// Attempt HTTP/3 (using `target_port` when `Alt-Svc` advertised an alternate
    /// same-origin UDP port), falling back to HTTP/1.1 or HTTP/2 on pre-dispatch errors.
    Http3WithFallback {
        /// Alternate UDP port on the same origin host, if advertised via `Alt-Svc`.
        target_port: Option<u16>,
    },
    /// Require HTTP/3 exclusively and never fall back.
    Http3Only,
}

type H3SendRequest = SendRequest<h3_quinn::OpenStreams, Bytes>;
type H3RequestStream = h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;
type H3Driver = h3::client::Connection<h3_quinn::Connection, Bytes>;

struct PooledConn {
    id: u64,
    quic: quinn::Connection,
    sender: H3SendRequest,
    /// One reference is the pool's; every other is a request still using the connection.
    in_use: Arc<()>,
    /// When a request last took the connection, on the wall clock (see [`POOL_IDLE_TIMEOUT`]).
    last_used: SystemTime,
}

impl PooledConn {
    fn is_idle(&self) -> bool {
        Arc::strong_count(&self.in_use) == 1
    }

    /// Whether nothing is using the connection and nothing has for `idle_timeout`.
    fn is_expired(&self, now: SystemTime, idle_timeout: Duration) -> bool {
        self.is_idle() && idle_expired(self.last_used, now, idle_timeout)
    }

    fn lease(&self) -> Lease {
        Lease {
            _sender: self.sender.clone(),
            _in_use: Arc::clone(&self.in_use),
        }
    }
}

/// Keeps a connection open for the request that is using it.
///
/// `h3` closes a connection when its last `SendRequest` is dropped, whatever is still being read
/// from it. The pool's copy is dropped whenever the entry is evicted or replaced, so a request
/// holds a copy of its own until its response body has been read or abandoned.
struct Lease {
    _sender: H3SendRequest,
    _in_use: Arc<()>,
}

/// Whether a connection last used at `last_used` has been unused for `idle_timeout` at `now`.
///
/// A clock that has gone backwards cannot say how long it has been, so it counts as expired:
/// reconnecting costs a handshake, and reusing a dead connection costs the request.
fn idle_expired(last_used: SystemTime, now: SystemTime, idle_timeout: Duration) -> bool {
    now.duration_since(last_used)
        .map_or(true, |unused| unused >= idle_timeout)
}

/// Whether the environment routes `https://` requests through a proxy.
///
/// QUIC does not go through an HTTP or SOCKS proxy, so an upgrade nobody asked for would take
/// the request, and its credential, around the proxy the user configured.
fn proxy_configured(lookup: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    PROXY_VARIABLES
        .iter()
        .any(|name| lookup(name).is_some_and(|value| !value.is_empty()))
}

#[derive(Default)]
struct PoolState {
    client_config: Option<quinn::ClientConfig>,
    v4_endpoint: Option<quinn::Endpoint>,
    v6_endpoint: Option<quinn::Endpoint>,
    next_id: u64,
    connections: HashMap<(String, u16), PooledConn>,
}

struct ClientInner {
    timeouts: HttpTimeouts,
    pool_idle_timeout: Duration,
    root_certs_der: Vec<Vec<u8>>,
    resolve_overrides: HashMap<String, SocketAddr>,
    alt_svc: AltSvcCache,
    pool: Mutex<PoolState>,
}

/// An HTTP/3 over QUIC client suitable for streaming JSON and Server-Sent Events (SSE).
///
/// Construction is pure and synchronous: no UDP sockets or TLS verifiers are touched until
/// the first HTTP/3 request is dispatched inside an active Tokio runtime.
#[derive(Clone)]
pub struct Http3Client {
    inner: Arc<ClientInner>,
}

impl fmt::Debug for Http3Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Http3Client")
            .field("timeouts", &self.inner.timeouts)
            .field("custom_roots", &self.inner.root_certs_der.len())
            .field("resolve_overrides", &self.inner.resolve_overrides.len())
            .finish_non_exhaustive()
    }
}

impl Http3Client {
    /// Creates a new client bounded by `timeouts`.
    ///
    /// Safe to call outside a Tokio runtime and in offline unit tests.
    #[must_use]
    pub fn new(timeouts: HttpTimeouts) -> Self {
        Self {
            inner: Arc::new(ClientInner {
                timeouts,
                pool_idle_timeout: POOL_IDLE_TIMEOUT,
                root_certs_der: Vec::new(),
                resolve_overrides: HashMap::new(),
                alt_svc: AltSvcCache::new(),
                pool: Mutex::new(PoolState::default()),
            }),
        }
    }

    /// Configures custom DER-encoded X.509 root certificates instead of the platform
    /// verifier. Intended for private CAs and local integration tests.
    #[must_use]
    pub fn with_root_certificates(self, certs_der: Vec<Vec<u8>>) -> Self {
        Self {
            inner: Arc::new(ClientInner {
                timeouts: self.inner.timeouts,
                pool_idle_timeout: self.inner.pool_idle_timeout,
                root_certs_der: certs_der,
                resolve_overrides: self.inner.resolve_overrides.clone(),
                alt_svc: self.inner.alt_svc.clone(),
                pool: Mutex::new(PoolState::default()),
            }),
        }
    }

    /// Overrides DNS resolution for `host` to `addr`.
    ///
    /// If `addr.port()` is `0`, the request's target port is preserved; otherwise `addr`
    /// is used verbatim.
    #[must_use]
    pub fn with_resolve(self, host: impl Into<String>, addr: SocketAddr) -> Self {
        let mut overrides = self.inner.resolve_overrides.clone();
        overrides.insert(normalize_resolve_host(&host.into()), addr);
        Self {
            inner: Arc::new(ClientInner {
                timeouts: self.inner.timeouts,
                pool_idle_timeout: self.inner.pool_idle_timeout,
                root_certs_der: self.inner.root_certs_der.clone(),
                resolve_overrides: overrides,
                alt_svc: self.inner.alt_svc.clone(),
                pool: Mutex::new(PoolState::default()),
            }),
        }
    }

    /// Sets how long a pooled connection may sit unused before it is closed rather than reused
    /// (90 seconds unless chosen).
    #[must_use]
    pub fn with_pool_idle_timeout(self, idle_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(ClientInner {
                timeouts: self.inner.timeouts,
                pool_idle_timeout: idle_timeout,
                root_certs_der: self.inner.root_certs_der.clone(),
                resolve_overrides: self.inner.resolve_overrides.clone(),
                alt_svc: self.inner.alt_svc.clone(),
                pool: Mutex::new(PoolState::default()),
            }),
        }
    }

    /// Records the `Alt-Svc` values of a response that arrived over HTTP/1.1 or HTTP/2, when
    /// the connection that carried it went to the origin itself.
    ///
    /// An advertisement is what later upgrades a request to QUIC, and QUIC does not go through
    /// a proxy. So one is ignored when the environment names a proxy, and when the response's
    /// peer is not on the origin's port — which is what a proxy the environment does not name
    /// (a system setting) looks like from here. An unknown peer is not shown to be the origin
    /// either. A proxy listening on the origin's own port is not told apart; `docs/status.md`
    /// says so.
    pub fn observe_alt_svc<'a>(
        &self,
        url: &str,
        peer: Option<SocketAddr>,
        header_values: impl IntoIterator<Item = &'a str>,
    ) {
        let proxied = proxy_configured(|name| std::env::var_os(name));
        self.observe_alt_svc_with(url, peer, header_values, proxied);
    }

    fn observe_alt_svc_with<'a>(
        &self,
        url: &str,
        peer: Option<SocketAddr>,
        header_values: impl IntoIterator<Item = &'a str>,
        proxied: bool,
    ) {
        let Some(origin) = Origin::from_https_url(url) else {
            return;
        };
        if proxied || peer.is_none_or(|addr| addr.port() != origin.port()) {
            return;
        }
        self.inner.alt_svc.observe(&origin, header_values);
    }

    /// Returns the shared same-origin `Alt-Svc` cache attached to this client.
    #[must_use]
    pub fn alt_svc_cache(&self) -> &AltSvcCache {
        &self.inner.alt_svc
    }

    /// Computes how `url` should be dispatched under `version`.
    ///
    /// `Auto` never plans HTTP/3 while the environment names a proxy: the upgrade is this
    /// client's own idea, and it would leave the proxy out. `Http3` and `Http3Only` are the
    /// user's instruction and are followed as written.
    #[must_use]
    pub fn plan(&self, version: HttpVersion, url: &str) -> DispatchPlan {
        self.plan_with(
            version,
            url,
            proxy_configured(|name| std::env::var_os(name)),
        )
    }

    fn plan_with(&self, version: HttpVersion, url: &str, proxied: bool) -> DispatchPlan {
        match version {
            HttpVersion::Auto if proxied => DispatchPlan::Classic,
            HttpVersion::Http3Only => DispatchPlan::Http3Only,
            HttpVersion::Http3 => match Origin::from_https_url(url) {
                Some(origin) if !self.inner.alt_svc.is_failed(&origin) => {
                    DispatchPlan::Http3WithFallback {
                        target_port: self.inner.alt_svc.h3_port(&origin),
                    }
                }
                _ => DispatchPlan::Classic,
            },
            HttpVersion::Auto => Origin::from_https_url(url)
                .and_then(|origin| self.inner.alt_svc.h3_port(&origin))
                .map_or(DispatchPlan::Classic, |port| {
                    DispatchPlan::Http3WithFallback {
                        target_port: Some(port),
                    }
                }),
        }
    }

    /// Sends a `POST` request over HTTP/3 and returns the response head plus an
    /// idle-bounded streaming body (suitable for SSE or JSON responses).
    pub async fn post_stream(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: String,
    ) -> Result<Http3Response, Http3Error> {
        self.post_stream_to_port(url, None, headers, body).await
    }

    /// Sends a `POST` request over HTTP/3, optionally targeting an alternate same-origin
    /// UDP port advertised via `Alt-Svc` while keeping `:authority` and TLS SNI bound to
    /// the original URL's host.
    pub async fn post_stream_to_port(
        &self,
        url: &str,
        target_port: Option<u16>,
        headers: &[(String, String)],
        body: String,
    ) -> Result<Http3Response, Http3Error> {
        let (origin, parsed_url) = Origin::require_https_url(url)?;
        let request = build_post_request(parsed_url.as_str(), headers)?;
        let connect_port = target_port.unwrap_or_else(|| origin.port());

        let (mut req_stream, lease) = self
            .open_request_stream(&origin, connect_port, request)
            .await?;

        let idle = self.inner.timeouts.idle();
        send_request_body(&mut req_stream, body, idle).await?;

        let response = tokio::time::timeout(idle, req_stream.recv_response())
            .await
            .map_err(|_| Http3Error::IdleTimeout)?
            .map_err(|err| Http3Error::Protocol(format!("receiving response head: {err}")))?;

        let status = response.status().as_u16();
        let alt_svc = extract_alt_svc(response.headers());
        if !alt_svc.is_empty() {
            let refs: Vec<&str> = alt_svc.iter().map(String::as_str).collect();
            self.inner.alt_svc.observe(&origin, refs);
        }

        let body_stream = response_body_stream(req_stream, lease, idle);
        Ok(Http3Response {
            status,
            alt_svc,
            body: body_stream,
        })
    }

    async fn open_request_stream(
        &self,
        origin: &Origin,
        connect_port: u16,
        request: http::Request<()>,
    ) -> Result<(H3RequestStream, Lease), Http3Error> {
        let pool_key = (origin.bare_host().to_string(), connect_port);

        if let Some((conn_id, mut pooled, lease)) = self.get_pooled(&pool_key).await {
            match tokio::time::timeout(
                self.inner.timeouts.connect(),
                pooled.send_request(request.clone()),
            )
            .await
            {
                Ok(Ok(stream)) => return Ok((stream, lease)),
                Ok(Err(err)) if is_retryable_pooled_open_error(&err) => {
                    self.evict_pooled_if(&pool_key, conn_id).await;
                }
                Err(_) => {
                    self.evict_pooled_if(&pool_key, conn_id).await;
                }
                Ok(Err(err)) => {
                    self.evict_pooled_if(&pool_key, conn_id).await;
                    return Err(Http3Error::Protocol(format!(
                        "opening http/3 stream: {err}"
                    )));
                }
            }
        }

        let (quic, mut fresh, driver) = self.connect_h3(origin, connect_port).await?;
        let (conn_id, lease) = self.put_pooled(pool_key.clone(), quic, fresh.clone()).await;
        spawn_driver(
            Arc::downgrade(&self.inner),
            pool_key.clone(),
            conn_id,
            driver,
        );

        match tokio::time::timeout(self.inner.timeouts.idle(), fresh.send_request(request)).await {
            Ok(Ok(stream)) => Ok((stream, lease)),
            Ok(Err(err)) => {
                self.evict_pooled_if(&pool_key, conn_id).await;
                Err(Http3Error::Protocol(format!(
                    "opening http/3 stream: {err}"
                )))
            }
            Err(_) => {
                self.evict_pooled_if(&pool_key, conn_id).await;
                Err(Http3Error::IdleTimeout)
            }
        }
    }

    fn upgrade(inner: &Weak<ClientInner>) -> Option<Self> {
        inner.upgrade().map(|inner| Self { inner })
    }

    async fn get_pooled(&self, key: &(String, u16)) -> Option<(u64, H3SendRequest, Lease)> {
        let now = SystemTime::now();
        let idle_timeout = self.inner.pool_idle_timeout;
        let mut guard = self.inner.pool.lock().await;
        let is_unusable = guard.connections.get(key).is_some_and(|entry| {
            entry.quic.close_reason().is_some() || entry.is_expired(now, idle_timeout)
        });
        if is_unusable {
            guard.connections.remove(key);
            return None;
        }
        guard.connections.get_mut(key).map(|entry| {
            entry.last_used = now;
            (entry.id, entry.sender.clone(), entry.lease())
        })
    }

    /// Closes the pooled connection `id` if nothing is using it and nothing has for the pool's
    /// idle timeout. Returns whether the driver that asked should keep asking.
    async fn reap_if_idle(&self, key: &(String, u16), id: u64) -> bool {
        let now = SystemTime::now();
        let idle_timeout = self.inner.pool_idle_timeout;
        let mut guard = self.inner.pool.lock().await;
        let expired = guard
            .connections
            .get(key)
            .filter(|entry| entry.id == id)
            .map(|entry| entry.is_expired(now, idle_timeout));
        if expired == Some(true) {
            guard.connections.remove(key);
        }
        drop(guard);
        expired == Some(false)
    }

    async fn evict_pooled_if(&self, key: &(String, u16), id: u64) {
        let mut guard = self.inner.pool.lock().await;
        if guard
            .connections
            .get(key)
            .is_some_and(|entry| entry.id == id)
        {
            guard.connections.remove(key);
        }
    }

    async fn put_pooled(
        &self,
        key: (String, u16),
        quic: quinn::Connection,
        sender: H3SendRequest,
    ) -> (u64, Lease) {
        let mut guard = self.inner.pool.lock().await;
        guard
            .connections
            .retain(|_, entry| entry.quic.close_reason().is_none());
        if guard.connections.len() >= MAX_POOLED_CONNECTIONS
            && !guard.connections.contains_key(&key)
            && let Some(oldest) = guard
                .connections
                .iter()
                .min_by_key(|(_, entry)| entry.id)
                .map(|(k, _)| k.clone())
        {
            guard.connections.remove(&oldest);
        }
        let id = guard.next_id;
        guard.next_id = guard.next_id.wrapping_add(1);
        let entry = PooledConn {
            id,
            quic,
            sender,
            in_use: Arc::new(()),
            last_used: SystemTime::now(),
        };
        let lease = entry.lease();
        guard.connections.insert(key, entry);
        drop(guard);
        (id, lease)
    }

    async fn connect_h3(
        &self,
        origin: &Origin,
        connect_port: u16,
    ) -> Result<(quinn::Connection, H3SendRequest, H3Driver), Http3Error> {
        let deadline = Instant::now()
            .checked_add(self.inner.timeouts.connect())
            .ok_or(Http3Error::ConnectTimeout)?;
        let addrs = interleave_addrs(self.resolve_addrs(origin, connect_port, deadline).await?);
        let server_name = origin.bare_host();
        self.connect_raced(addrs, server_name, deadline).await
    }

    async fn connect_raced(
        &self,
        addrs: Vec<SocketAddr>,
        server_name: &str,
        deadline: Instant,
    ) -> Result<(quinn::Connection, H3SendRequest, H3Driver), Http3Error> {
        let mut pending = VecDeque::from(addrs);
        let mut in_flight = FuturesUnordered::new();
        let mut last_err = Http3Error::Connect(format!("no addresses resolved for {server_name}"));

        if let Some(first) = pending.pop_front() {
            in_flight.push(self.connect_single(first, server_name, deadline));
        }

        while !in_flight.is_empty() || !pending.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Http3Error::ConnectTimeout);
            }
            if in_flight.is_empty()
                && let Some(next) = pending.pop_front()
            {
                in_flight.push(self.connect_single(next, server_name, deadline));
            }
            let wait = if pending.is_empty() {
                remaining
            } else {
                remaining.min(CONNECT_STAGGER)
            };
            match tokio::time::timeout(wait, in_flight.next()).await {
                Ok(Some(Ok(conn))) => return Ok(conn),
                Ok(Some(Err(Http3Error::Tls(msg)))) => return Err(Http3Error::Tls(msg)),
                Ok(Some(Err(err))) => {
                    last_err = err;
                    if let Some(next) = pending.pop_front() {
                        in_flight.push(self.connect_single(next, server_name, deadline));
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    if let Some(next) = pending.pop_front() {
                        in_flight.push(self.connect_single(next, server_name, deadline));
                    } else {
                        return Err(Http3Error::ConnectTimeout);
                    }
                }
            }
        }
        Err(last_err)
    }

    async fn resolve_addrs(
        &self,
        origin: &Origin,
        connect_port: u16,
        deadline: Instant,
    ) -> Result<Vec<SocketAddr>, Http3Error> {
        let bare = origin.bare_host();
        if let Some(&override_addr) = self.inner.resolve_overrides.get(bare) {
            let effective = if override_addr.port() == 0 {
                SocketAddr::new(override_addr.ip(), connect_port)
            } else {
                override_addr
            };
            return Ok(vec![effective]);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Http3Error::ConnectTimeout);
        }

        let resolved =
            tokio::time::timeout(remaining, tokio::net::lookup_host((bare, connect_port)))
                .await
                .map_err(|_| Http3Error::ConnectTimeout)?
                .map_err(|err| Http3Error::Connect(format!("dns lookup for {bare}: {err}")))?;

        let addrs: Vec<SocketAddr> = resolved.collect();
        if addrs.is_empty() {
            return Err(Http3Error::Connect(format!(
                "dns lookup returned no addresses for {bare}"
            )));
        }
        Ok(addrs)
    }

    async fn connect_single(
        &self,
        addr: SocketAddr,
        server_name: &str,
        deadline: Instant,
    ) -> Result<(quinn::Connection, H3SendRequest, H3Driver), Http3Error> {
        let endpoint = self.ensure_endpoint_for(addr).await?;
        let connecting = endpoint
            .connect(addr, server_name)
            .map_err(|err| Http3Error::Connect(format!("starting quic handshake: {err}")))?;

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Http3Error::ConnectTimeout);
        }
        let quic_conn = tokio::time::timeout(remaining, connecting)
            .await
            .map_err(|_| Http3Error::ConnectTimeout)?
            .map_err(|err| Http3Error::Connect(format!("quic handshake failed: {err}")))?;

        let setup_remaining = deadline.saturating_duration_since(Instant::now());
        if setup_remaining.is_zero() {
            return Err(Http3Error::ConnectTimeout);
        }
        let (driver, send_request) = tokio::time::timeout(
            setup_remaining,
            h3::client::new(h3_quinn::Connection::new(quic_conn.clone())),
        )
        .await
        .map_err(|_| Http3Error::ConnectTimeout)?
        .map_err(|err| Http3Error::Connect(format!("http/3 setup failed: {err}")))?;

        Ok((quic_conn, send_request, driver))
    }

    async fn ensure_endpoint_for(&self, addr: SocketAddr) -> Result<quinn::Endpoint, Http3Error> {
        let mut guard = self.inner.pool.lock().await;
        let client_config = if let Some(cfg) = guard.client_config.as_ref() {
            cfg.clone()
        } else {
            let built = build_client_config(self.inner.timeouts, &self.inner.root_certs_der)?;
            guard.client_config = Some(built.clone());
            built
        };

        let slot = if addr.is_ipv4() {
            &mut guard.v4_endpoint
        } else {
            &mut guard.v6_endpoint
        };

        if let Some(existing) = slot.as_ref() {
            return Ok(existing.clone());
        }

        let bind_addr: SocketAddr = if addr.is_ipv4() {
            SocketAddr::from(([0, 0, 0, 0], 0))
        } else {
            SocketAddr::from(([0u16; 8], 0))
        };

        let mut endpoint = quinn::Endpoint::client(bind_addr)
            .map_err(|err| Http3Error::Connect(format!("binding udp socket: {err}")))?;
        endpoint.set_default_client_config(client_config);
        *slot = Some(endpoint.clone());
        Ok(endpoint)
    }
}

fn spawn_driver(
    inner: Weak<ClientInner>,
    pool_key: (String, u16),
    conn_id: u64,
    mut driver: H3Driver,
) {
    tokio::spawn(async move {
        let period = inner
            .upgrade()
            .map_or(POOL_IDLE_TIMEOUT, |client| client.pool_idle_timeout);
        let mut reaper = tokio::time::interval(period);
        let mut reaping = true;
        loop {
            // `None` is the reaper's tick; `Some` is the connection ending.
            let closed = futures::future::poll_fn(|cx| {
                if let Poll::Ready(err) = driver.poll_close(cx) {
                    return Poll::Ready(Some(err));
                }
                if reaping && reaper.poll_tick(cx).is_ready() {
                    return Poll::Ready(None);
                }
                Poll::Pending
            })
            .await;
            let client = Http3Client::upgrade(&inner);
            if let Some(err) = closed {
                tracing::debug!("http/3 connection driver closed: {err}");
                if let Some(client) = client {
                    client.evict_pooled_if(&pool_key, conn_id).await;
                }
                return;
            }
            // Once the pool no longer holds this connection, the requests still on it are all
            // that keeps it open, and there is nothing left for the reaper to decide.
            reaping = match client {
                Some(client) => client.reap_if_idle(&pool_key, conn_id).await,
                None => false,
            };
        }
    });
}

async fn send_request_body(
    req_stream: &mut H3RequestStream,
    body: String,
    idle: Duration,
) -> Result<(), Http3Error> {
    if !body.is_empty() {
        tokio::time::timeout(idle, req_stream.send_data(Bytes::from(body)))
            .await
            .map_err(|_| Http3Error::IdleTimeout)?
            .map_err(|err| Http3Error::Protocol(format!("sending request body: {err}")))?;
    }
    tokio::time::timeout(idle, req_stream.finish())
        .await
        .map_err(|_| Http3Error::IdleTimeout)?
        .map_err(|err| Http3Error::Protocol(format!("finishing request stream: {err}")))
}

/// Only pre-processing pooled-connection errors may retry on a fresh connection:
/// `RemoteClosing` (GOAWAY), `ConnectionError` (closed QUIC session before body/FIN),
/// and `RemoteTerminate(H3_REQUEST_REJECTED)` (RFC 9114 §8.1 unprocessed guarantee).
fn is_retryable_pooled_open_error(err: &StreamError) -> bool {
    matches!(
        err,
        StreamError::RemoteClosing { .. }
            | StreamError::ConnectionError { .. }
            | StreamError::RemoteTerminate {
                code: Code::H3_REQUEST_REJECTED,
                ..
            }
    )
}

fn normalize_resolve_host(host: &str) -> String {
    let lower = host.to_ascii_lowercase();
    lower
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(&lower)
        .to_string()
}

/// Interleaves IPv6 and IPv4 addresses (RFC 8305 §4) and bounds the list to
/// [`MAX_CONNECT_ADDRS`] so one blackholed address family cannot starve the other.
fn interleave_addrs(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut v6 = VecDeque::new();
    let mut v4 = VecDeque::new();
    for addr in addrs {
        if addr.is_ipv6() {
            v6.push_back(addr);
        } else {
            v4.push_back(addr);
        }
    }
    let mut out = Vec::with_capacity(MAX_CONNECT_ADDRS);
    while out.len() < MAX_CONNECT_ADDRS && (!v6.is_empty() || !v4.is_empty()) {
        if let Some(addr) = v6.pop_front() {
            out.push(addr);
            if out.len() >= MAX_CONNECT_ADDRS {
                break;
            }
        }
        if let Some(addr) = v4.pop_front() {
            out.push(addr);
        }
    }
    out
}

fn build_post_request(
    url: &str,
    headers: &[(String, String)],
) -> Result<http::Request<()>, Http3Error> {
    let uri: http::Uri = url
        .parse()
        .map_err(|err| Http3Error::InvalidUrl(format!("invalid http/3 uri: {err}")))?;
    let mut builder = http::Request::builder().method(http::Method::POST).uri(uri);

    for (raw_name, raw_value) in headers {
        let name = HeaderName::from_bytes(raw_name.as_bytes()).map_err(|err| {
            Http3Error::InvalidHeader(format!("invalid header name `{raw_name}`: {err}"))
        })?;
        // RFC 9114 §4.2 forbids connection-specific headers, `host`, and non-`trailers` `te`.
        if is_disallowed_h3_header(name.as_str(), raw_value) {
            continue;
        }
        let mut value = HeaderValue::from_str(raw_value).map_err(|err| {
            Http3Error::InvalidHeader(format!("invalid value for header `{raw_name}`: {err}"))
        })?;
        // Mark credentials and custom headers sensitive so debug/tracing logs and QPACK
        // never expose or index their values.
        if !is_public_h3_header(name.as_str()) {
            value.set_sensitive(true);
        }
        builder = builder.header(name, value);
    }

    builder
        .body(())
        .map_err(|err| Http3Error::InvalidHeader(format!("building request: {err}")))
}

fn is_disallowed_h3_header(lowercase_name: &str, raw_value: &str) -> bool {
    match lowercase_name {
        "host" | "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding"
        | "upgrade" => true,
        "te" => !raw_value.trim().eq_ignore_ascii_case("trailers"),
        _ => false,
    }
}

fn is_public_h3_header(lowercase_name: &str) -> bool {
    matches!(
        lowercase_name,
        "accept" | "content-type" | "anthropic-version" | "chatgpt-account-id" | "session-id"
    )
}

fn extract_alt_svc(headers: &http::HeaderMap) -> Vec<String> {
    headers
        .get_all("alt-svc")
        .iter()
        .filter_map(|val| val.to_str().ok().map(ToOwned::to_owned))
        .collect()
}

fn response_body_stream(
    req_stream: H3RequestStream,
    lease: Lease,
    idle_timeout: Duration,
) -> ByteStream {
    // The lease is dropped with the request stream: when the body ends, fails, or is abandoned.
    Box::pin(stream::unfold(
        (Some((req_stream, lease)), idle_timeout),
        |(slot, idle)| async move {
            let (mut stream, lease) = slot?;
            match tokio::time::timeout(idle, stream.recv_data()).await {
                Err(_) => {
                    // Dropping `stream` releases the underlying `quinn::RecvStream`, which
                    // sends `STOP_SENDING` without triggering `h3-quinn`'s `stop_sending`
                    // panic after a cancelled pending read.
                    drop(stream);
                    Some((Err(Http3Error::IdleTimeout.to_string()), (None, idle)))
                }
                Ok(Err(err)) => {
                    drop(stream);
                    Some((
                        Err(format!("http/3 stream read error: {err}")),
                        (None, idle),
                    ))
                }
                Ok(Ok(Some(mut chunk))) => {
                    let bytes = chunk.copy_to_bytes(chunk.remaining());
                    Some((Ok(bytes), (Some((stream, lease)), idle)))
                }
                Ok(Ok(None)) => None,
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use super::*;

    #[test]
    fn build_post_request_marks_credentials_and_custom_headers_sensitive_and_strips_disallowed() {
        let headers = vec![
            ("accept".to_string(), "text/event-stream".to_string()),
            ("content-type".to_string(), "application/json".to_string()),
            ("authorization".to_string(), "Bearer sk-secret".to_string()),
            ("x-api-key".to_string(), "sk-ant-secret".to_string()),
            ("x-custom-routing".to_string(), "tenant-a".to_string()),
            ("host".to_string(), "override.example".to_string()),
            ("connection".to_string(), "keep-alive".to_string()),
            ("te".to_string(), "chunked".to_string()),
        ];
        let req = build_post_request("https://api.example.com/v1/chat", &headers).expect("req");
        assert!(!req.headers()["accept"].is_sensitive());
        assert!(!req.headers()["content-type"].is_sensitive());
        assert!(req.headers()["authorization"].is_sensitive());
        assert!(req.headers()["x-api-key"].is_sensitive());
        assert!(req.headers()["x-custom-routing"].is_sensitive());
        assert!(!req.headers().contains_key("host"));
        assert!(!req.headers().contains_key("connection"));
        assert!(!req.headers().contains_key("te"));

        let trailers = vec![("te".to_string(), "trailers".to_string())];
        let req_te = build_post_request("https://api.example.com/v1/chat", &trailers).expect("te");
        assert_eq!(req_te.headers()["te"], "trailers");
    }

    #[test]
    fn interleave_addrs_alternates_families_and_bounds_count() {
        let v6a = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443);
        let v6b = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2)),
            443,
        );
        let v4a = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443);
        let v4b = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 443);
        assert_eq!(
            interleave_addrs(vec![v6a, v6b, v4a, v4b]),
            vec![v6a, v4a, v6b, v4b]
        );
        let many: Vec<SocketAddr> = (1..=12u8)
            .map(|n| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, n)), 443))
            .collect();
        assert_eq!(interleave_addrs(many).len(), MAX_CONNECT_ADDRS);
    }

    const ADVERTISED: &str = r#"h3=":8443"; ma=3600"#;
    const URL: &str = "https://api.example.com/v1/chat";

    fn peer(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    #[test]
    fn a_proxy_is_named_by_either_spelling_and_not_by_an_empty_or_unrelated_variable() {
        let only = |name: &'static str, value: &'static str| {
            move |asked: &str| (asked == name).then(|| std::ffi::OsString::from(value))
        };
        for name in PROXY_VARIABLES {
            assert!(proxy_configured(only(name, "http://proxy:3128")), "{name}");
            assert!(!proxy_configured(only(name, "")), "an empty {name}");
        }
        assert!(!proxy_configured(only("HTTP_PROXY", "http://proxy:3128")));
        assert!(!proxy_configured(|_| None));
    }

    #[test]
    fn auto_does_not_upgrade_past_a_proxy_and_an_explicit_policy_is_followed() {
        let client = Http3Client::new(HttpTimeouts::default());
        client.observe_alt_svc_with(URL, Some(peer(443)), [ADVERTISED], false);
        let upgraded = DispatchPlan::Http3WithFallback {
            target_port: Some(8443),
        };
        assert_eq!(client.plan_with(HttpVersion::Auto, URL, false), upgraded);
        assert_eq!(
            client.plan_with(HttpVersion::Auto, URL, true),
            DispatchPlan::Classic
        );
        assert_eq!(client.plan_with(HttpVersion::Http3, URL, true), upgraded);
        assert_eq!(
            client.plan_with(HttpVersion::Http3Only, URL, true),
            DispatchPlan::Http3Only
        );
    }

    #[test]
    fn an_advertisement_counts_only_from_a_connection_to_the_origin_itself() {
        let planned = |peer: Option<SocketAddr>, proxied: bool| {
            let client = Http3Client::new(HttpTimeouts::default());
            client.observe_alt_svc_with(URL, peer, [ADVERTISED], proxied);
            client.plan_with(HttpVersion::Auto, URL, false)
        };
        assert_eq!(
            planned(Some(peer(443)), false),
            DispatchPlan::Http3WithFallback {
                target_port: Some(8443)
            }
        );
        // A proxy's port, an unknown peer, and a proxy the environment names.
        assert_eq!(planned(Some(peer(3128)), false), DispatchPlan::Classic);
        assert_eq!(planned(None, false), DispatchPlan::Classic);
        assert_eq!(planned(Some(peer(443)), true), DispatchPlan::Classic);
    }

    #[test]
    fn a_connection_expires_after_the_idle_timeout_or_when_the_clock_went_backwards() {
        let timeout = Duration::from_secs(90);
        let used = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        assert!(!idle_expired(used, used, timeout));
        assert!(!idle_expired(used, used + Duration::from_secs(89), timeout));
        assert!(idle_expired(used, used + Duration::from_secs(90), timeout));
        assert!(idle_expired(used, used - Duration::from_secs(1), timeout));
    }

    #[test]
    fn normalize_resolve_host_strips_ipv6_brackets_and_lowercases() {
        assert_eq!(normalize_resolve_host("[::1]"), "::1");
        assert_eq!(normalize_resolve_host("API.Example.COM"), "api.example.com");
    }
}
