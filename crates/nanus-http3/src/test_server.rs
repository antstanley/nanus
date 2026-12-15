//! In-memory local HTTP/3 + SSE test server for adapter integration tests.
//!
//! Enabled only by the `test-server` feature in `[dev-dependencies]`. Generates an
//! ephemeral self-signed certificate for `localhost` and `127.0.0.1`, binds an ephemeral
//! loopback UDP port, and serves scripted streaming HTTP/3 responses.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Buf, Bytes};
use http::header::{HeaderName, HeaderValue};
use quinn::crypto::rustls::QuicServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::task::JoinHandle;

use crate::error::Http3Error;

/// A single chunk in a [`ScriptedResponse`], optionally delayed to test streaming SSE
/// delivery and idle timeouts.
#[derive(Clone, Debug)]
pub struct ScriptedChunk {
    /// Delay before flushing this chunk on the HTTP/3 stream.
    pub delay: Duration,
    /// Payload bytes to send.
    pub data: Bytes,
}

impl ScriptedChunk {
    /// Creates an immediately flushed chunk.
    #[must_use]
    pub fn immediate(data: impl Into<Bytes>) -> Self {
        Self {
            delay: Duration::ZERO,
            data: data.into(),
        }
    }

    /// Creates a chunk flushed after `delay`.
    #[must_use]
    pub fn delayed(delay: Duration, data: impl Into<Bytes>) -> Self {
        Self {
            delay,
            data: data.into(),
        }
    }
}

/// A scripted HTTP/3 response served by [`TestH3Server`].
#[derive(Clone, Debug)]
pub struct ScriptedResponse {
    /// HTTP status code (e.g. `200`, `401`, `307`).
    pub status: u16,
    /// Response headers to emit.
    pub headers: Vec<(String, String)>,
    /// Ordered body chunks to stream.
    pub chunks: Vec<ScriptedChunk>,
    /// Optional delay before sending the response head (for head-idle timeout tests).
    pub head_delay: Duration,
}

impl ScriptedResponse {
    /// Builds a `200 OK` SSE (`text/event-stream`) response with immediately flushed chunks.
    #[must_use]
    pub fn sse(chunks: Vec<String>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
            chunks: chunks.into_iter().map(ScriptedChunk::immediate).collect(),
            head_delay: Duration::ZERO,
        }
    }

    /// Builds a `200 OK` SSE response with explicitly timed chunks.
    #[must_use]
    pub fn sse_chunks(chunks: Vec<ScriptedChunk>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
            chunks,
            head_delay: Duration::ZERO,
        }
    }
}

/// A request captured by [`TestH3Server`] for test assertions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedRequest {
    /// HTTP method (`POST`, etc.).
    pub method: String,
    /// Request path and optional query.
    pub path: String,
    /// Lowercase header `(name, value)` pairs.
    pub headers: Vec<(String, String)>,
    /// Full request body bytes.
    pub body: Vec<u8>,
}

/// An in-memory QUIC + HTTP/3 loopback server that serves queued [`ScriptedResponse`]s.
pub struct TestH3Server {
    addr: SocketAddr,
    cert_der: Vec<u8>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    connections: Arc<Mutex<Vec<quinn::Connection>>>,
    endpoint: quinn::Endpoint,
    task: JoinHandle<()>,
}

impl TestH3Server {
    /// Spawns a local HTTP/3 server on `127.0.0.1:0` with an ephemeral certificate valid
    /// for `localhost` and `127.0.0.1`.
    pub fn spawn(responses: Vec<ScriptedResponse>) -> Result<Self, Http3Error> {
        let (cert_der, server_config) = build_server_config()?;
        let bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
        let endpoint = quinn::Endpoint::server(server_config, bind_addr)
            .map_err(|err| Http3Error::Connect(format!("binding test h3 server: {err}")))?;
        let addr = endpoint
            .local_addr()
            .map_err(|err| Http3Error::Connect(format!("reading test h3 server addr: {err}")))?;

        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(Mutex::new(Vec::new()));
        let accept_endpoint = endpoint.clone();
        let accept_captured = Arc::clone(&captured);
        let accept_conns = Arc::clone(&connections);

        let task = tokio::spawn(async move {
            while let Some(incoming) = accept_endpoint.accept().await {
                let q = Arc::clone(&queue);
                let cap = Arc::clone(&accept_captured);
                let conns = Arc::clone(&accept_conns);
                tokio::spawn(async move {
                    if let Ok(conn) = incoming.await {
                        conns
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(conn.clone());
                        serve_connection(conn, q, cap).await;
                    }
                });
            }
        });

        Ok(Self {
            addr,
            cert_der,
            captured,
            connections,
            endpoint,
            task,
        })
    }

    /// Closes every currently accepted QUIC connection without shutting down the server,
    /// forcing clients to evict stale pooled sessions and reconnect on the next request.
    pub fn close_connections(&self) {
        let conns: Vec<quinn::Connection> = {
            let mut guard = self
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core::mem::take(&mut *guard)
        };
        for conn in conns {
            conn.close(0u32.into(), b"test close");
        }
    }

    /// How many QUIC connections are open: accepted, and not ended by either side.
    #[must_use]
    pub fn open_connection_count(&self) -> usize {
        self.connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|conn| conn.close_reason().is_none())
            .count()
    }

    /// How many QUIC connections have been accepted since the server started or last closed
    /// its connections.
    #[must_use]
    pub fn accepted_connection_count(&self) -> usize {
        self.connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// The bound loopback socket address (`127.0.0.1:<port>`).
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The bound UDP port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.addr.port()
    }

    /// DER-encoded leaf/self-signed certificate for configuring the client's root store.
    #[must_use]
    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    /// Formats an `https://localhost:<port><path>` URL targeting this server.
    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!("https://localhost:{}{path}", self.addr.port())
    }

    /// Snapshot of all HTTP/3 requests received so far.
    #[must_use]
    pub fn captured_requests(&self) -> Vec<CapturedRequest> {
        self.captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Drop for TestH3Server {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"test shutdown");
        self.task.abort();
    }
}

fn build_server_config() -> Result<(Vec<u8>, quinn::ServerConfig), Http3Error> {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .map_err(|err| Http3Error::Tls(format!("generating test cert: {err}")))?;
    let cert_der = certified.cert.der().to_vec();
    let key_der =
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| Http3Error::Tls(err.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(cert_der.clone())], key_der)
        .map_err(|err| Http3Error::Tls(format!("building test server tls: {err}")))?;
    tls.alpn_protocols = vec![b"h3".to_vec()];

    let quic_crypto = QuicServerConfig::try_from(tls)
        .map_err(|err| Http3Error::Tls(format!("building test quic server config: {err}")))?;
    Ok((
        cert_der,
        quinn::ServerConfig::with_crypto(Arc::new(quic_crypto)),
    ))
}

async fn serve_connection(
    conn: quinn::Connection,
    queue: Arc<Mutex<VecDeque<ScriptedResponse>>>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
) {
    let Ok(mut h3_conn) = h3::server::builder()
        .build::<_, Bytes>(h3_quinn::Connection::new(conn))
        .await
    else {
        return;
    };

    while let Ok(Some(resolver)) = h3_conn.accept().await {
        let q = Arc::clone(&queue);
        let cap = Arc::clone(&captured);
        tokio::spawn(async move {
            let Ok((req, mut stream)) = resolver.resolve_request().await else {
                return;
            };
            let mut body = Vec::new();
            while let Ok(Some(mut chunk)) = stream.recv_data().await {
                body.extend_from_slice(chunk.chunk());
                chunk.advance(chunk.remaining());
            }

            let headers = req
                .headers()
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_string(),
                        v.to_str().unwrap_or_default().to_string(),
                    )
                })
                .collect();
            let path = req
                .uri()
                .path_and_query()
                .map_or_else(|| "/".to_string(), ToString::to_string);
            cap.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(CapturedRequest {
                    method: req.method().as_str().to_string(),
                    path,
                    headers,
                    body,
                });

            let scripted = q
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .unwrap_or_else(|| ScriptedResponse {
                    status: 500,
                    headers: Vec::new(),
                    chunks: vec![ScriptedChunk::immediate("no scripted response left")],
                    head_delay: Duration::ZERO,
                });

            write_scripted_response(stream, scripted).await;
        });
    }
}

async fn write_scripted_response(
    mut stream: h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    scripted: ScriptedResponse,
) {
    if !scripted.head_delay.is_zero() {
        tokio::time::sleep(scripted.head_delay).await;
    }

    let mut builder = http::Response::builder().status(scripted.status);
    for (k, v) in scripted.headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            builder = builder.header(name, val);
        }
    }
    let Ok(resp) = builder.body(()) else {
        return;
    };
    if stream.send_response(resp).await.is_err() {
        return;
    }

    for chunk in scripted.chunks {
        if !chunk.delay.is_zero() {
            tokio::time::sleep(chunk.delay).await;
        }
        if stream.send_data(chunk.data).await.is_err() {
            return;
        }
    }
    let _ = stream.finish().await;
}

/// An in-memory HTTPS/1.1 loopback server for testing `Auto` (`Alt-Svc: h3`) upgrades
/// and `Http3` pre-dispatch fallback against a real TLS/TCP origin.
pub struct TestHttpsServer {
    addr: SocketAddr,
    cert_der: Vec<u8>,
    hits: Arc<Mutex<usize>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestHttpsServer {
    /// Spawns a local HTTPS/1.1 server on `127.0.0.1:0` serving raw HTTP/1.1 responses
    /// in order (e.g., `"HTTP/1.1 200 OK\r\n...\r\n\r\nbody"`).
    pub fn spawn(raw_responses: Vec<String>) -> Result<Self, Http3Error> {
        let certified = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .map_err(|err| Http3Error::Tls(format!("generating test https cert: {err}")))?;
        let cert_der = certified.cert.der().to_vec();
        let key_der =
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));

        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|err| Http3Error::Tls(err.to_string()))?
                .with_no_client_auth()
                .with_single_cert(vec![CertificateDer::from(cert_der.clone())], key_der)
                .map_err(|err| Http3Error::Tls(format!("building test https tls: {err}")))?,
        );

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .map_err(|err| Http3Error::Connect(format!("binding test https server: {err}")))?;
        listener.set_nonblocking(true).map_err(|err| {
            Http3Error::Connect(format!("configuring test https listener: {err}"))
        })?;
        let addr = listener
            .local_addr()
            .map_err(|err| Http3Error::Connect(format!("reading test https addr: {err}")))?;

        let queue = Arc::new(Mutex::new(VecDeque::from(raw_responses)));
        let hits = Arc::new(Mutex::new(0usize));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_hits = Arc::clone(&hits);
        let thread_stop = Arc::clone(&stop);

        let thread = std::thread::spawn(move || {
            serve_https_loop(&listener, &tls, &queue, &thread_hits, &thread_stop);
        });

        Ok(Self {
            addr,
            cert_der,
            hits,
            stop,
            thread: Some(thread),
        })
    }

    /// Bound loopback address (`127.0.0.1:<port>`).
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// DER-encoded self-signed certificate for configuring `reqwest`'s root store.
    #[must_use]
    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    /// Formats an `https://localhost:<port><path>` URL targeting this server.
    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!("https://localhost:{}{path}", self.addr.port())
    }

    /// Number of HTTPS/1.1 requests served so far.
    #[must_use]
    pub fn request_count(&self) -> usize {
        *self
            .hits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for TestHttpsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn serve_https_loop(
    listener: &TcpListener,
    tls: &Arc<rustls::ServerConfig>,
    queue: &Arc<Mutex<VecDeque<String>>>,
    hits: &Arc<Mutex<usize>>,
    stop: &Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let reply = queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pop_front()
                    .unwrap_or_else(|| {
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    });
                serve_https_once(stream, tls, &reply, hits);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}

fn serve_https_once(
    mut stream: std::net::TcpStream,
    tls: &Arc<rustls::ServerConfig>,
    reply: &str,
    hits: &Arc<Mutex<usize>>,
) {
    let Ok(mut conn) = rustls::ServerConnection::new(Arc::clone(tls)) else {
        return;
    };
    let mut tls_stream = rustls::Stream::new(&mut conn, &mut stream);
    let mut buf = [0u8; 4096];
    let _ = tls_stream.read(&mut buf);
    {
        let mut count = hits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *count = count.saturating_add(1);
    }
    let _ = tls_stream.write_all(reply.as_bytes());
    let _ = tls_stream.flush();
}
