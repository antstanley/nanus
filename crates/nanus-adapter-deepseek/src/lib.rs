//! # nanus-adapter-deepseek
//!
//! The `DeepSeek` model provider, over its OpenAI-compatible
//! chat-completions endpoint.
//!
//! ## Why this crate is narrow on purpose
//!
//! nanus supports `DeepSeek` first, so the adapter may depend on `DeepSeek`'s
//! documented behaviour instead of flattening it into a lowest common denominator.
//! The behaviours that matter, all encoded below and covered by tests:
//!
//! - **The base URL is `https://api.deepseek.com`**, with `/chat/completions`
//!   appended. There is no `/v1` prefix in `DeepSeek`'s documentation or in the
//!   reference harness's own client.
//! - **Current model ids are [`MODEL_FLASH`] (`deepseek-flash`) and
//!   [`MODEL_PRO`] (`deepseek-v4-pro`).** The retired ids — `deepseek-chat` and
//!   `deepseek-reasoner`, discontinued on 2026-07-24 — are deliberately absent.
//! - **Thinking is on by default**, and the model's reasoning arrives in
//!   `reasoning_content` beside `content`. When a request carries tools the API
//!   requires `reasoning_content` to be passed back for *earlier* assistant turns
//!   too, or it rejects the request; [`wire`] therefore preserves it on the way out.
//! - **An assistant turn with no text must send `content: ""`, never `null`.** The
//!   live API answers 400 for a null-content, no-tool-call assistant message.
//! - **Usage rides on the last content chunk** rather than arriving in its own
//!   usage-only chunk, and is `null` on every other chunk.
//! - **A tool call's `arguments` is a JSON *string* the model may get wrong**, so it
//!   is accumulated as text here and only parsed at the boundary, where a malformed
//!   value becomes a reported failure instead of a panic.
//!
//! The crate's job is HTTP and stream decoding. Everything it produces is
//! [`nanus_ports`] vocabulary, so the agent core never learns what a
//! `reqwest::Response` is.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
// A `pub` item inside a private module is reachable only through this crate's own
// re-exports. The lint cannot tell that from an orphaned item, and every such item
// here is deliberate.
#![allow(unreachable_pub)]

mod config;
mod error;
#[cfg(test)]
mod layout_tests;
mod managed;
#[cfg(test)]
mod managed_tests;
mod metadata;

#[cfg(test)]
mod metadata_tests;
mod response;
mod wire;

pub use config::{
    API_KEY_ENV, DEFAULT_BASE_URL, DEFAULT_MAX_OUTPUT_TOKENS, DeepSeekConfig, MODEL_FLASH,
    MODEL_PRO, PROVIDER,
};
pub use nanus_ports::ReasoningEffort;

/// Translates the harness's provider-neutral effort into `DeepSeek`'s wire vocabulary.
///
/// The two vocabularies differ, and the difference is the adapter's job to absorb:
///
/// | Port | `DeepSeek` | Effect |
/// |---|---|---|
/// | `None` | `none` | thinking disabled entirely |
/// | `Minimal`, `Low` | `low` | |
/// | `Medium`, `High`, `XHigh` | `high` | `DeepSeek`'s documented default, so the neutral middle maps to it |
/// | `Max` | `max` | |
///
/// `None` is the one that is not a scale step: `DeepSeek` expresses "do not think"
/// as a separate mode, so the adapter writes `thinking: {"type": "disabled"}` and
/// omits `reasoning_effort` rather than sending a contradictory pair. The other steps
/// collapse onto the three efforts `DeepSeek` documents, which is its own mapping made
/// here rather than on the wire.
#[must_use]
pub const fn wire_effort(effort: ReasoningEffort) -> Option<&'static str> {
    match effort {
        ReasoningEffort::None => None,
        ReasoningEffort::Minimal | ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium | ReasoningEffort::High | ReasoningEffort::XHigh => Some("high"),
        ReasoningEffort::Max => Some("max"),
    }
}

/// The effort steps `DeepSeek` acts on, in increasing order.
///
/// The three efforts its API documents — `low`, `high`, and `max` — plus `none` to turn
/// thinking off. The remaining neutral steps are not listed because they collapse onto
/// these: offering `minimal` beside `low` would be two rows that do the same thing.
#[must_use]
pub const fn effort_levels() -> &'static [ReasoningEffort] {
    &[
        ReasoningEffort::None,
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::Max,
    ]
}
pub use error::DeepSeekError;

use core::pin::Pin;
use futures::StreamExt as _;
use nanus_ports::{ChatRequest, LlmEvent, LlmPort, LlmStream};

/// The path appended to a configured base URL for a chat completion.
const CHAT_COMPLETIONS_PATH: &str = "/chat/completions";

/// A stream of model events.
type EventStream = Pin<Box<dyn futures::Stream<Item = LlmEvent> + 'static>>;

/// Builds the HTTP client every request of this adapter goes through.
///
/// Two things are decided here because they are the client's and not a request's.
///
/// **No redirect is followed.** A request carries a credential and the whole conversation, and
/// the endpoint it was built for is the only host both were meant for. The client would
/// otherwise re-post the body to wherever a `307` pointed, with every header but the bearer, so a redirect is reported as the
/// status it is instead.
///
/// **Both waits are bounded**: reaching the host, and each silence after that — before the
/// response's head and between any two reads of its body. The bound is on the silence rather
/// than on the response, so a long answer that keeps arriving is never cut.
fn http_client(timeouts: nanus_ports::HttpTimeouts) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeouts.connect())
        .read_timeout(timeouts.idle())
        .build()
}

fn http3_client(config: &DeepSeekConfig) -> nanus_http3::Http3Client {
    let mut client = nanus_http3::Http3Client::new(config.timeouts());
    if !config.http3_root_certificates().is_empty() {
        client = client.with_root_certificates(config.http3_root_certificates().to_vec());
    }
    if let Some((host, addr)) = config.http3_resolve() {
        client = client.with_resolve(host, addr);
    }
    client
}

/// A `DeepSeek` chat-completions client.
///
/// The client holds one `reqwest::Client` and one lazy `Http3Client` so connections are
/// pooled across steps, which matters for an agent loop that issues a request per step.
pub struct DeepSeekLlm {
    client: reqwest::Client,
    h3_client: nanus_http3::Http3Client,
    config: DeepSeekConfig,
}

impl core::fmt::Debug for DeepSeekLlm {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // The API key is deliberately absent: a `Debug` rendering reaches logs.
        f.debug_struct("DeepSeekLlm")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl DeepSeekLlm {
    /// Builds an adapter for `config`.
    ///
    /// # Errors
    ///
    /// Returns [`DeepSeekError::Client`] when the underlying HTTP client cannot be
    /// constructed, which happens only when the platform TLS stack is unavailable.
    pub fn new(config: DeepSeekConfig) -> Result<Self, DeepSeekError> {
        let client =
            http_client(config.timeouts()).map_err(|source| DeepSeekError::client(&source))?;
        let h3_client = http3_client(&config);
        Ok(Self {
            client,
            h3_client,
            config,
        })
    }

    /// Builds an adapter for `model`, reading the API key from the environment.
    ///
    /// # Errors
    ///
    /// Returns [`DeepSeekError::MissingCredential`] when `DEEPSEEK_API_KEY` is
    /// unset or empty. Failing here rather than on the first step is deliberate: a
    /// missing credential is a configuration mistake, and reporting it at startup
    /// is what makes it diagnosable.
    pub fn from_env(model: impl Into<String>) -> Result<Self, DeepSeekError> {
        Self::new(DeepSeekConfig::from_env(model)?)
    }

    /// Returns the configuration in use.
    #[must_use]
    pub const fn config(&self) -> &DeepSeekConfig {
        &self.config
    }

    /// The full endpoint a request is posted to.
    #[must_use]
    pub fn endpoint(&self) -> String {
        let base = self.config.base_url().trim_end_matches('/');
        // Postcondition: a usable base URL is absolute, so a misconfigured one
        // fails here rather than as a confusing transport error later.
        assert!(base.starts_with("http"), "a base URL is absolute");
        format!("{base}{CHAT_COMPLETIONS_PATH}")
    }

    /// Encodes a request as the JSON body `DeepSeek` expects.
    ///
    /// Exposed so tests and diagnostics can inspect the exact wire payload without
    /// performing a request.
    #[must_use]
    pub fn encode(&self, request: &ChatRequest) -> serde_json::Value {
        wire::build_request(&self.config, request)
    }
}

impl LlmPort for DeepSeekLlm {
    fn model(&self) -> &str {
        self.config.model()
    }

    fn reasoning_effort(&self, _model: &str) -> Option<ReasoningEffort> {
        // Both offered models are the same family with the same knob, so the id does not
        // change the answer.
        Some(self.config.reasoning_effort())
    }

    fn effort_levels(&self, _model: &str) -> &'static [ReasoningEffort] {
        // Both offered models are the same family with the same knob, so the id does not
        // change the answer.
        effort_levels()
    }

    fn tool_call_support(
        &self,
        model: &str,
        request_effort: Option<ReasoningEffort>,
    ) -> nanus_ports::ToolCallSupport {
        metadata::tool_support(&self.config, model, request_effort)
    }

    fn capabilities(&self, model: &str) -> nanus_ports::ModelCapabilities {
        self.config.capabilities(model)
    }

    fn estimate_request(
        &self,
        request: &ChatRequest,
    ) -> nanus_ports::LlmResult<nanus_ports::RequestEstimate> {
        self.estimate_encoded(request).map(|(estimate, _)| estimate)
    }

    fn stream_chat(&self, request: ChatRequest) -> LlmStream {
        if let Err(error) = request.check_tail() {
            return error_stream(&error.to_string());
        }
        if let Err(error) = nanus_ports::capabilities::validate_image_input(
            self.capabilities(&request.model),
            &request,
        ) {
            return error_stream(&error.to_string());
        }
        let payload = if metadata::requires_preflight(&self.config, &request) {
            // The body the estimate measured is the body that is sent: encoding it a second
            // time rebuilt the whole history, images included, to produce the same bytes.
            let checked = self
                .estimate_encoded(&request)
                .and_then(|(estimate, payload)| {
                    nanus_ports::capabilities::validate_estimate(
                        self.capabilities(&request.model),
                        &request,
                        estimate,
                    )
                    .map(|()| payload)
                });
            match checked {
                Ok(payload) => payload,
                Err(error) => return error_stream(&error.to_string()),
            }
        } else {
            self.encode(&request)
        };

        let Ok(body) = serde_json::to_string(&payload) else {
            return error_stream("could not encode the request as JSON");
        };
        tracing::debug!(
            model = %request.model,
            endpoint = %self.endpoint(),
            messages = request.messages.len(),
            tools = request.tools.len(),
            "dispatching a chat completion"
        );

        send(
            self.transport(),
            body,
            nanus_ports::ToolArgumentLimits::default(),
        )
    }

    fn managed_support(&self, model: &str) -> nanus_ports::ManagedSupport {
        managed::support(&self.config, model)
    }

    fn canonical_encoding(&self, request: &ChatRequest) -> Option<nanus_ports::CanonicalEncoding> {
        // The tail is the only decoration this wire has: it carries no cache hints.
        let body = wire::build_request(&self.config, &request.undecorated());
        Some(nanus_ports::CanonicalEncoding::from_body(&body, "messages"))
    }

    fn prepare_managed(
        &self,
        request: nanus_ports::ManagedRequest,
    ) -> nanus_ports::LlmResult<Box<dyn nanus_ports::PreparedModelCall>> {
        Ok(Box::new(managed::prepare(self, request)?))
    }
}

impl DeepSeekLlm {
    /// Estimates a request and hands back the body the estimate was made from.
    ///
    /// The checks run before the body is built, in the order [`LlmPort::estimate_request`]
    /// has always run them, so a request that is refused is refused for the same reason.
    fn estimate_encoded(
        &self,
        request: &ChatRequest,
    ) -> nanus_ports::LlmResult<(nanus_ports::RequestEstimate, serde_json::Value)> {
        request.check_tail()?;
        metadata::validate_output(&self.config, request)?;
        let payload = self.encode(request);
        let estimate = nanus_ports::capabilities::estimate_payload(
            self.capabilities(&request.model),
            request,
            &payload,
        )?;
        Ok((estimate, payload))
    }

    /// Everything a dispatch needs beyond its body, resolved now and owned from here on.
    fn transport(&self) -> Transport {
        Transport {
            client: self.client.clone(),
            h3_client: self.h3_client.clone(),
            http_version: self.config.http_version(),
            endpoint: self.endpoint(),
            api_key: self.config.api_key().to_owned(),
            // The host is resolved before the request so it survives as an owned value inside
            // the stream: the transport failure is reported after `&self` has gone out of scope.
            host: self.config.base_url().to_owned(),
            limits: self.config.response_limits(),
        }
    }
}

/// The resolved route and credential of one dispatch.
///
/// Built once, before the body is sent, so a prepared call cannot change where it goes or
/// which key it carries between the moment it is admitted and the moment it is sent.
#[derive(Clone)]
struct Transport {
    client: reqwest::Client,
    h3_client: nanus_http3::Http3Client,
    http_version: nanus_ports::HttpVersion,
    endpoint: String,
    api_key: String,
    host: String,
    limits: Option<nanus_ports::ResponseLimits>,
}

fn build_h3_headers(api_key: &str) -> Vec<(String, String)> {
    vec![
        ("accept".to_owned(), "text/event-stream".to_owned()),
        ("content-type".to_owned(), "application/json".to_owned()),
        ("authorization".to_owned(), format!("Bearer {api_key}")),
    ]
}

async fn dispatch_http(
    transport: &Transport,
    body: String,
) -> Result<response::HttpResponse, String> {
    match transport
        .h3_client
        .plan(transport.http_version, &transport.endpoint)
    {
        nanus_http3::DispatchPlan::Http3Only => {
            let headers = build_h3_headers(&transport.api_key);
            transport
                .h3_client
                .post_stream(&transport.endpoint, &headers, body)
                .await
                .map(|resp| response::HttpResponse::from_http3(resp, transport.host.clone()))
                .map_err(|err| {
                    DeepSeekError::transport_message(err.to_string(), &transport.host).to_string()
                })
        }
        nanus_http3::DispatchPlan::Http3WithFallback { target_port } => {
            let headers = build_h3_headers(&transport.api_key);
            match transport
                .h3_client
                .post_stream_to_port(&transport.endpoint, target_port, &headers, body.clone())
                .await
            {
                Ok(resp) => Ok(response::HttpResponse::from_http3(
                    resp,
                    transport.host.clone(),
                )),
                Err(err) if err.is_before_dispatch() => {
                    if let Some(origin) = nanus_http3::Origin::from_https_url(&transport.endpoint) {
                        transport.h3_client.alt_svc_cache().mark_failed(&origin);
                    }
                    tracing::debug!(
                        endpoint = %transport.endpoint,
                        error = %err,
                        "http/3 connect failed before dispatch; falling back to http/2 or http/1.1"
                    );
                    dispatch_classic(transport, body).await
                }
                Err(err) => Err(
                    DeepSeekError::transport_message(err.to_string(), &transport.host).to_string(),
                ),
            }
        }
        nanus_http3::DispatchPlan::Classic => dispatch_classic(transport, body).await,
    }
}

async fn dispatch_classic(
    transport: &Transport,
    body: String,
) -> Result<response::HttpResponse, String> {
    let sent = transport
        .client
        .post(&transport.endpoint)
        .header("accept", "text/event-stream")
        .header("content-type", "application/json")
        .bearer_auth(&transport.api_key)
        .body(body)
        .send()
        .await;
    match sent {
        Ok(response) => {
            if transport.http_version == nanus_ports::HttpVersion::Auto {
                // The peer goes with the advertisement: one that came through a proxy is not
                // an invitation to go around it.
                transport.h3_client.observe_alt_svc(
                    &transport.endpoint,
                    response.remote_addr(),
                    response
                        .headers()
                        .get_all("alt-svc")
                        .iter()
                        .filter_map(|value| value.to_str().ok()),
                );
            }
            Ok(response::HttpResponse::from_reqwest(
                response,
                transport.host.clone(),
            ))
        }
        Err(source) => Err(DeepSeekError::transport(&source, &transport.host).to_string()),
    }
}

/// Sends exactly `body` over `transport`, decoding under the raw argument limits `arguments`.
///
/// Nothing touches the network until the returned stream is polled: the request is built
/// inside the future the stream resolves first.
fn send(
    transport: Transport,
    body: String,
    arguments: nanus_ports::ToolArgumentLimits,
) -> LlmStream {
    let limits = transport.limits;
    let credential = transport.api_key.clone();
    let response = async move { dispatch_http(&transport, body).await };

    // The stream resolves the request, then decodes the body it produced. A transport failure
    // becomes a single terminal `Error` event rather than a stream that ends silently, so the
    // agent loop always learns why.
    let stream = futures::stream::once(response).flat_map(move |outcome| match outcome {
        Ok(response) => {
            // The head is in hand, so the server is answering and everything from here is its
            // body. Reported before the body is read, because this is the earliest moment the
            // fact is true — reading even one byte of it would put the wait for that byte on
            // the wrong side of the split.
            let head = futures::stream::iter([LlmEvent::ResponseHead]);
            // A provider's failure is passed on in its own words, and a gateway that echoes the
            // request puts the key in them. It is taken out here, before the sentence reaches
            // a terminal or the session log.
            let secret = credential.clone();
            let decoded = response::decode(response, limits, arguments.clone())
                .map(move |event| nanus_ports::redact_failure(event, &secret));
            let announced: EventStream = Box::pin(head.chain(decoded));
            announced
        }
        Err(message) => {
            let redacted = nanus_ports::redact_failure(LlmEvent::Error(message), &credential);
            Box::pin(futures::stream::iter(vec![redacted]))
        }
    });
    Box::pin(stream)
}

/// A one-event stream carrying an error.
fn error_stream(message: &str) -> LlmStream {
    error_stream_owned(message.to_owned())
}

/// A one-event stream carrying an error message.
fn error_stream_owned(message: String) -> LlmStream {
    Box::pin(futures::stream::iter(vec![LlmEvent::Error(message)]))
}

/// Truncates `text` to at most `max` bytes, on a character boundary.
fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let prefix = text.get(..end).unwrap_or_default();
    format!(
        "{prefix}… ({} bytes omitted)",
        text.len().saturating_sub(end)
    )
}

/// Returns the default maximum output tokens for a `DeepSeek` request.
#[must_use]
pub const fn default_max_output_tokens() -> u32 {
    DEFAULT_MAX_OUTPUT_TOKENS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(config: DeepSeekConfig) -> Option<DeepSeekLlm> {
        DeepSeekLlm::new(config).ok()
    }

    #[test]
    fn endpoint_has_no_version_prefix() {
        let Some(llm) = adapter(DeepSeekConfig::new(MODEL_FLASH, "test-key")) else {
            return;
        };
        // DeepSeek's documentation and the reference harness both use the bare
        // host; a `/v1` prefix is a common mistake that produces a 404.
        assert_eq!(llm.endpoint(), "https://api.deepseek.com/chat/completions");
        assert!(!llm.endpoint().contains("/v1"));
    }

    #[test]
    fn a_trailing_slash_on_the_base_url_is_tolerated() {
        let config = DeepSeekConfig::with_base_url(MODEL_FLASH, "test-key", "https://proxy.test/");
        let Some(llm) = adapter(config) else {
            return;
        };
        assert_eq!(llm.endpoint(), "https://proxy.test/chat/completions");
    }

    #[test]
    fn debug_never_renders_the_api_key() {
        let config = DeepSeekConfig::new(MODEL_FLASH, "sk-super-secret-value");
        let Some(llm) = adapter(config) else {
            return;
        };
        // A `Debug` rendering reaches logs and error reports, so the key must not
        // be recoverable from it.
        let rendered = format!("{llm:?}");
        assert!(!rendered.contains("sk-super-secret-value"));
        assert!(rendered.contains(MODEL_FLASH));
    }

    #[test]
    fn truncate_respects_character_boundaries() {
        // Positive space: short input is untouched.
        assert_eq!(truncate("hello", 10), "hello");
        // Boundary: exactly at the cap.
        assert_eq!(truncate("hello", 5), "hello");
        // Negative space: a multi-byte character must not be split.
        let text = "日本語テキスト";
        let cut = truncate(text, 7);
        assert!(
            cut.starts_with("日本"),
            "expected a boundary-safe cut, got {cut}"
        );
        assert!(cut.contains("bytes omitted"));
        // Pair assertion: the retained prefix is a real prefix of the input.
        assert!(text.starts_with("日本"));
    }

    #[test]
    fn a_missing_credential_is_a_typed_error() {
        let config = DeepSeekConfig::new(MODEL_FLASH, "");
        let outcome = DeepSeekConfig::validate(&config);
        assert!(matches!(
            outcome,
            Err(DeepSeekError::MissingCredential { .. })
        ));
    }

    fn sse_http1_response(text: &str, extra_header: Option<&str>) -> String {
        let body = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: [DONE]\n\n"
        );
        let extra = extra_header.map_or_else(String::new, |h| format!("{h}\r\n"));
        format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: text/event-stream\r\n\
             {extra}\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {body}",
            body.len()
        )
    }

    fn collect_text(events: &[LlmEvent]) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                LlmEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn auto_policy_upgrades_to_http3_after_observing_same_origin_alt_svc() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::time::Duration;

        use nanus_domain::Message;
        use nanus_http3::test_server::{ScriptedResponse, TestH3Server, TestHttpsServer};
        use nanus_ports::{HttpTimeouts, HttpVersion};

        let h3 = TestH3Server::spawn(vec![ScriptedResponse::sse(vec![
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"upgraded-h3\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .to_owned(),
        ])])
        .expect("spawn h3");
        let alt_svc = format!(r#"Alt-Svc: h3=":{}"; ma=3600"#, h3.port());
        let https = TestHttpsServer::spawn(vec![sse_http1_response("first-h1", Some(&alt_svc))])
            .expect("spawn https");

        let mut config = DeepSeekConfig::with_base_url(MODEL_FLASH, "sk-auto", https.url(""));
        config.set_timeouts(HttpTimeouts::new(
            Duration::from_secs(5),
            Duration::from_secs(2),
        ));
        config.set_http_version(HttpVersion::Auto);
        config.set_http3_root_certificates(vec![h3.cert_der().to_vec()]);
        config.set_http3_resolve(
            "localhost",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        );

        let cert = reqwest::Certificate::from_der(https.cert_der()).expect("https cert");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .add_root_certificate(cert)
            .resolve("localhost", https.addr())
            .build()
            .expect("reqwest client");
        let h3_client = http3_client(&config);
        let llm = DeepSeekLlm {
            client,
            h3_client,
            config,
        };

        // First request runs over HTTPS/1.1 and observes `Alt-Svc: h3=":<h3_port>"`.
        let first: Vec<LlmEvent> = llm
            .stream_chat(ChatRequest::new(MODEL_FLASH, vec![Message::user("one")]))
            .collect()
            .await;
        assert_eq!(collect_text(&first), "first-h1");
        assert_eq!(https.request_count(), 1);
        assert_eq!(h3.captured_requests().len(), 0);

        // Second request automatically upgrades to HTTP/3 on the advertised same-origin port.
        let second: Vec<LlmEvent> = llm
            .stream_chat(ChatRequest::new(MODEL_FLASH, vec![Message::user("two")]))
            .collect()
            .await;
        assert_eq!(collect_text(&second), "upgraded-h3");
        assert_eq!(https.request_count(), 1);
        assert_eq!(h3.captured_requests().len(), 1);
    }

    #[tokio::test]
    async fn http3_policy_falls_back_before_dispatch_and_remembers_failed_origin() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::time::Duration;

        use nanus_domain::Message;
        use nanus_http3::test_server::TestHttpsServer;
        use nanus_ports::{HttpTimeouts, HttpVersion};

        let https = TestHttpsServer::spawn(vec![
            sse_http1_response("fallback-1", None),
            sse_http1_response("fallback-2", None),
        ])
        .expect("spawn https");

        let mut config = DeepSeekConfig::with_base_url(MODEL_FLASH, "sk-h3-fb", https.url(""));
        // Short connect timeout so UDP refusal/timeout falls back quickly.
        config.set_timeouts(HttpTimeouts::new(
            Duration::from_millis(250),
            Duration::from_secs(2),
        ));
        config.set_http_version(HttpVersion::Http3);
        config.set_http3_resolve(
            "localhost",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        );

        let cert = reqwest::Certificate::from_der(https.cert_der()).expect("https cert");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .add_root_certificate(cert)
            .resolve("localhost", https.addr())
            .build()
            .expect("reqwest client");
        let h3_client = http3_client(&config);
        let llm = DeepSeekLlm {
            client,
            h3_client,
            config,
        };

        // First request tries QUIC against the HTTPS TCP port (no UDP server), fails before
        // dispatch, marks the origin failed, and falls back to HTTPS/1.1 transparently.
        let first: Vec<LlmEvent> = llm
            .stream_chat(ChatRequest::new(MODEL_FLASH, vec![Message::user("one")]))
            .collect()
            .await;
        assert_eq!(collect_text(&first), "fallback-1");
        assert_eq!(https.request_count(), 1);

        let origin = nanus_http3::Origin::from_https_url(&llm.endpoint()).expect("origin");
        assert!(llm.h3_client.alt_svc_cache().is_failed(&origin));
        assert_eq!(
            llm.h3_client.plan(HttpVersion::Http3, &llm.endpoint()),
            nanus_http3::DispatchPlan::Classic
        );

        // Second request skips QUIC immediately and goes straight to HTTPS/1.1.
        let second: Vec<LlmEvent> = llm
            .stream_chat(ChatRequest::new(MODEL_FLASH, vec![Message::user("two")]))
            .collect()
            .await;
        assert_eq!(collect_text(&second), "fallback-2");
        assert_eq!(https.request_count(), 2);
    }
}
