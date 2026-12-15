//! # nanus-adapter-anthropic
//!
//! Anthropic's Messages API: request encoding, event-typed streaming, and tool use.
//!
//! ## Why this is its own crate rather than another vendor
//!
//! Anthropic's API is not chat-completions with different names. A system turn is a
//! top-level field rather than a role; a tool result is a *user* turn carrying a
//! `tool_result` block rather than a `tool` role; a tool call's arguments are a JSON
//! object rather than a JSON string; the credential travels in `x-api-key` and every
//! request must declare an API version; and the stream is event-typed with a
//! `message_stop` rather than a `[DONE]` sentinel. Those are the shapes this crate
//! translates, and they belong beside each other rather than inside an
//! `OpenAI`-compatible encoder that would need a branch per line.
//!
//! ## Adaptive thinking and signed replay
//!
//! Opus 5.5, Sonnet 5.5, Haiku 5.5, Fable 5.2 and Fable 5.1 request adaptive thinking. Original ordered signed blocks, including
//! empty thinking, are retained beside the neutral assistant response and replayed only
//! with the unchanged system/tools/history prefix. A changed prefix strips old thinking
//! from the derived request; the durable log remains unchanged. Other encoders use the
//! neutral text/tool calls. Earlier model behavior is preserved.
//!
//! A managed-context request applies exactly the same per-turn check to the body it
//! prepares, and refuses a kept turn that only its signed blocks could express rather than
//! skipping it; the reasoning is in the `managed` module.
//!
//! ## What the adapter owns
//!
//! HTTP and stream decoding, exactly as the other adapters do. Everything it
//! produces is [`nanus_ports`] vocabulary.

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

mod response;
#[cfg(test)]
mod tool_support_tests;
mod wire;

pub use config::{
    API_KEY_ENV, API_VERSION, AnthropicConfig, DEFAULT_BASE_URL, MAX_OUTPUT_TOKENS, PROVIDER,
    effort_levels, model_max_output_tokens, replay_across_tail,
};
pub use error::AnthropicError;
pub use nanus_ports::ReasoningEffort;

use core::pin::Pin;
use futures::StreamExt as _;
use nanus_ports::{ChatRequest, LlmEvent, LlmPort, LlmStream};

/// The path appended to a configured base URL for a message request.
const MESSAGES_PATH: &str = "/messages";

/// A stream of model events.
type EventStream = Pin<Box<dyn futures::Stream<Item = LlmEvent> + 'static>>;

/// Builds the HTTP client every request of this adapter goes through.
///
/// Two things are decided here because they are the client's and not a request's.
///
/// **No redirect is followed.** A request carries a credential and the whole conversation, and
/// the endpoint it was built for is the only host both were meant for. The client would
/// otherwise re-post the body to wherever a `307` pointed, and with it the `x-api-key` header,
/// which it does not know to strip the way it strips a bearer. A redirect is reported as the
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

fn http3_client(config: &AnthropicConfig) -> nanus_http3::Http3Client {
    let mut client = nanus_http3::Http3Client::new(config.timeouts());
    if !config.http3_root_certificates().is_empty() {
        client = client.with_root_certificates(config.http3_root_certificates().to_vec());
    }
    if let Some((host, addr)) = config.http3_resolve() {
        client = client.with_resolve(host, addr);
    }
    client
}

/// An Anthropic Messages client.
///
/// The client holds one `reqwest::Client` and one lazy `Http3Client` so connections are
/// pooled across steps, which matters for an agent loop that issues a request per step.
pub struct AnthropicLlm {
    client: reqwest::Client,
    h3_client: nanus_http3::Http3Client,
    config: AnthropicConfig,
}

impl core::fmt::Debug for AnthropicLlm {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // The API key is deliberately absent: a `Debug` rendering reaches logs.
        f.debug_struct("AnthropicLlm")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AnthropicLlm {
    /// Builds an adapter for `config`.
    ///
    /// # Errors
    ///
    /// Returns [`AnthropicError::Client`] when the underlying HTTP client cannot be
    /// constructed, which happens only when the platform TLS stack is unavailable.
    pub fn new(config: AnthropicConfig) -> Result<Self, AnthropicError> {
        let client =
            http_client(config.timeouts()).map_err(|source| AnthropicError::client(&source))?;
        let h3_client = http3_client(&config);
        Ok(Self {
            client,
            h3_client,
            config,
        })
    }

    /// Builds an adapter for `model`, reading the key from the environment.
    ///
    /// # Errors
    ///
    /// Returns [`AnthropicError::MissingCredential`] when `ANTHROPIC_API_KEY` is
    /// unset or empty.
    pub fn from_env(model: impl Into<String>) -> Result<Self, AnthropicError> {
        Self::new(AnthropicConfig::from_env(model)?)
    }

    /// Returns the configuration in use.
    #[must_use]
    pub const fn config(&self) -> &AnthropicConfig {
        &self.config
    }

    /// The full endpoint a request is posted to.
    #[must_use]
    pub fn endpoint(&self) -> String {
        let base = self.config.base_url().trim_end_matches('/');
        // Postcondition: a usable base URL is absolute, so a misconfigured one fails
        // here rather than as a confusing transport error later.
        assert!(base.starts_with("http"), "a base URL is absolute");
        format!("{base}{MESSAGES_PATH}")
    }

    /// Encodes a request as the JSON body the API expects.
    ///
    /// Exposed so tests and diagnostics can inspect the exact wire payload without
    /// performing a request.
    ///
    /// # Panics
    ///
    /// When the request carries a tail but does not end with a user message or tool results;
    /// [`ChatRequest::check_tail`] says so first, and every dispatch checks it.
    #[must_use]
    pub fn encode(&self, request: &ChatRequest) -> serde_json::Value {
        wire::build_request(&self.config, request)
    }

    /// Encodes an ordinary request under a chosen signed-replay fingerprint rule, returning the
    /// body and the digest a reply to it binds its signed blocks to.
    ///
    /// `across_tail` true leaves the request's tail out of the digest. Production requests take the
    /// rule from [`replay_across_tail`]; this is what the live acceptance case uses to ask the
    /// provider whether the relaxed rule is accepted for a model before it is promoted.
    ///
    /// # Panics
    ///
    /// As [`AnthropicLlm::encode`].
    #[must_use]
    pub fn encode_with_replay_rule(
        &self,
        request: &ChatRequest,
        across_tail: bool,
    ) -> (serde_json::Value, String) {
        let encoded = wire::encode_with(&self.config, request, wire::Layout::Ordinary, across_tail);
        (encoded.body, encoded.prefix_digest)
    }
}

impl LlmPort for AnthropicLlm {
    fn model(&self) -> &str {
        self.config.model()
    }

    fn reasoning_effort(&self, model: &str) -> Option<ReasoningEffort> {
        // The API's own default is `high` (except Opus 5.5 and Haiku 5.5, which default to
        // `medium`), and only the models that take the parameter report an effort at all:
        // Haiku 4.5 and the previous generation answer with the absence, which is the truth
        // rather than a default. The id is the request's, not the configured one, because a
        // runner may switch models without rebuilding the adapter — the same reason
        // `effort_levels` takes it.
        if effort_levels(model).is_empty() {
            return None;
        }
        Some(if matches!(model, "claude-opus-5-5" | "claude-haiku-5-5") {
            ReasoningEffort::Medium
        } else {
            ReasoningEffort::High
        })
    }

    fn effort_levels(&self, model: &str) -> &'static [ReasoningEffort] {
        effort_levels(model)
    }

    fn tool_call_support(
        &self,
        model: &str,
        request_effort: Option<ReasoningEffort>,
    ) -> nanus_ports::ToolCallSupport {
        if self.config.base_url().trim_end_matches('/') != DEFAULT_BASE_URL
            || !config::is_adaptive_model(model)
        {
            return nanus_ports::ToolCallSupport::Unknown;
        }
        let effective = request_effort.or_else(|| self.reasoning_effort(model));
        if effective.is_some_and(|effort| effort_levels(model).contains(&effort)) {
            nanus_ports::ToolCallSupport::Supported
        } else {
            nanus_ports::ToolCallSupport::Unsupported
        }
    }

    fn capabilities(&self, model: &str) -> nanus_ports::ModelCapabilities {
        self.config.capabilities(model)
    }

    fn prompt_cache_lifetime_ms(
        &self,
        model: &str,
        retention: nanus_ports::PromptCacheRetention,
    ) -> Option<u64> {
        let _ = model;
        // The breakpoints carry the retention's TTL, which Anthropic's own endpoint documents as
        // the entry's life from its last use. A proxy configured as Anthropic is not known to
        // honour it, so it is not answered for; nor is a request that marks no entries.
        if self.config.base_url().trim_end_matches('/') != DEFAULT_BASE_URL {
            return None;
        }
        match retention {
            nanus_ports::PromptCacheRetention::None => None,
            // Five minutes and one hour: the `5m` and `1h` the breakpoints carry.
            nanus_ports::PromptCacheRetention::Short => Some(300_000),
            nanus_ports::PromptCacheRetention::Long => Some(3_600_000),
        }
    }

    fn estimate_request(
        &self,
        request: &ChatRequest,
    ) -> nanus_ports::LlmResult<nanus_ports::RequestEstimate> {
        nanus_ports::tool_support::validate_input(
            self.tool_call_support(&request.model, request.reasoning_effort),
            request,
        )?;
        request.check_tail()?;
        nanus_ports::capabilities::estimate_payload(
            self.capabilities(&request.model),
            request,
            &self.encode(request),
        )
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
        if let Err(error) = nanus_ports::tool_support::validate_input(
            self.tool_call_support(&request.model, request.reasoning_effort),
            &request,
        ) {
            return error_stream(&error.to_string());
        }
        if request.context_budget.is_some()
            || nanus_ports::capabilities::has_images(&request.messages)
        {
            let checked = self.estimate_request(&request).and_then(|estimate| {
                nanus_ports::capabilities::validate_estimate(
                    self.capabilities(&request.model),
                    &request,
                    estimate,
                )
            });
            if let Err(error) = checked {
                return error_stream(&error.to_string());
            }
        }
        let wire::Encoded {
            body: payload,
            prefix_digest,
            ..
        } = wire::encode(&self.config, &request, wire::Layout::Ordinary);
        let Ok(body) = serde_json::to_string(&payload) else {
            return error_stream("could not encode the request as JSON");
        };
        tracing::debug!(
            model = %request.model,
            endpoint = %self.endpoint(),
            messages = request.messages.len(),
            tools = request.tools.len(),
            "dispatching a message request"
        );

        let accumulator = wire::StreamAccumulator::with_prefix(prefix_digest);
        send(self.transport(), body, accumulator)
    }

    fn managed_support(&self, model: &str) -> nanus_ports::ManagedSupport {
        managed::support(&self.config, model)
    }

    fn canonical_encoding(&self, request: &ChatRequest) -> Option<nanus_ports::CanonicalEncoding> {
        // The canonical body every decorated one is made from: no tail, no breakpoints, and the
        // system prompt as the string a signed block is bound to.
        let (body, _) = wire::encode_canonical(&self.config, request);
        Some(nanus_ports::CanonicalEncoding::from_body(&body, "messages"))
    }

    fn prepare_managed(
        &self,
        request: nanus_ports::ManagedRequest,
    ) -> nanus_ports::LlmResult<Box<dyn nanus_ports::PreparedModelCall>> {
        Ok(Box::new(managed::prepare(self, request)?))
    }
}

impl AnthropicLlm {
    /// Everything a dispatch needs beyond its body, resolved now and owned from here on.
    fn transport(&self) -> Transport {
        Transport {
            client: self.client.clone(),
            h3_client: self.h3_client.clone(),
            http_version: self.config.http_version(),
            endpoint: self.endpoint(),
            api_key: self.config.api_key().to_owned(),
            // The host survives as an owned value inside the stream: the transport failure is
            // reported after `&self` has gone out of scope.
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
        ("x-api-key".to_owned(), api_key.to_owned()),
        ("anthropic-version".to_owned(), API_VERSION.to_owned()),
        ("accept".to_owned(), "text/event-stream".to_owned()),
        ("content-type".to_owned(), "application/json".to_owned()),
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
                    AnthropicError::transport_message(err.to_string(), &transport.host).to_string()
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
                Err(err) => Err(AnthropicError::transport_message(
                    err.to_string(),
                    &transport.host,
                )
                .to_string()),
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
        // The credential is a header of its own rather than a bearer token, and the
        // version is declared on every request: there is no "latest", which is what makes
        // this client's expectations explicit.
        .header("x-api-key", &transport.api_key)
        .header("anthropic-version", API_VERSION)
        .header("accept", "text/event-stream")
        .header("content-type", "application/json")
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
        Err(source) => Err(AnthropicError::transport(&source, &transport.host).to_string()),
    }
}

/// Sends exactly `body` over `transport` and decodes the answer with `accumulator`.
///
/// Nothing touches the network until the returned stream is polled: the request is built
/// inside the future the stream resolves first.
fn send(transport: Transport, body: String, accumulator: wire::StreamAccumulator) -> LlmStream {
    let limits = transport.limits;
    let credential = transport.api_key.clone();
    let response = async move { dispatch_http(&transport, body).await };

    let mut accumulator = Some(accumulator);
    let stream = futures::stream::once(response).flat_map(move |outcome| match outcome {
        Ok(response) => {
            let Some(accumulator) = accumulator.take() else {
                return error_stream_owned("response decoder was already consumed".into());
            };
            let head = futures::stream::iter([LlmEvent::ResponseHead]);
            // A provider's failure is passed on in its own words, and a gateway that echoes the
            // request puts the key in them. It is taken out here, before the sentence reaches
            // a terminal or the session log.
            let secret = credential.clone();
            let decoded = response::decode(response, accumulator, limits)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter() -> Option<AnthropicLlm> {
        AnthropicLlm::new(AnthropicConfig::new("claude-sonnet-4-20250514", "test-key")).ok()
    }

    #[test]
    fn the_endpoint_is_the_messages_path() {
        let Some(llm) = adapter() else {
            return;
        };
        assert_eq!(llm.endpoint(), "https://api.anthropic.com/v1/messages");
        // The version prefix is part of the host, not of the credential.
        assert!(llm.endpoint().ends_with("/v1/messages"));
    }

    #[test]
    fn a_trailing_slash_on_the_base_url_is_tolerated() {
        let config = AnthropicConfig::with_base_url(
            "claude-sonnet-4-20250514",
            "test-key",
            "https://proxy.test/",
        );
        let Ok(llm) = AnthropicLlm::new(config) else {
            return;
        };
        assert_eq!(llm.endpoint(), "https://proxy.test/messages");
    }

    /// The cache lifetime is the TTL the breakpoints carry, answered only at Anthropic's own
    /// endpoint and only for a request that marks entries; a proxy's is not known.
    #[test]
    fn the_cache_lifetime_is_the_ttl_asked_for_at_anthropic_and_unknown_elsewhere() {
        use nanus_ports::PromptCacheRetention;
        let Some(own) = adapter() else {
            return;
        };
        let model = "claude-opus-5-5";
        assert_eq!(
            own.prompt_cache_lifetime_ms(model, PromptCacheRetention::Short),
            Some(300_000)
        );
        assert_eq!(
            own.prompt_cache_lifetime_ms(model, PromptCacheRetention::Long),
            Some(3_600_000)
        );
        assert_eq!(
            own.prompt_cache_lifetime_ms(model, PromptCacheRetention::None),
            None
        );
        let proxied = AnthropicConfig::with_base_url(model, "test-key", "https://proxy.test/");
        let Ok(proxied) = AnthropicLlm::new(proxied) else {
            return;
        };
        assert_eq!(
            proxied.prompt_cache_lifetime_ms(model, PromptCacheRetention::Long),
            None
        );
    }

    #[test]
    fn debug_never_renders_the_api_key() {
        let config = AnthropicConfig::new("claude-sonnet-4-20250514", "sk-ant-super-secret-value");
        let Ok(llm) = AnthropicLlm::new(config) else {
            return;
        };
        let rendered = format!("{llm:?}");
        assert!(
            !rendered.contains("sk-ant-super-secret-value"),
            "{rendered}"
        );
        assert!(rendered.contains("claude-sonnet-4"), "{rendered}");
    }

    /// Which models take an effort parameter is a fact about the id, not about the adapter's
    /// configuration: a 5-series id reports the API default and a previous-generation id reports
    /// the absence, whatever the adapter was built for.
    #[test]
    fn only_the_models_that_take_an_effort_report_one() {
        let Some(legacy) = adapter() else {
            return;
        };
        // The adapter is built for a previous-generation model, and still answers for the model it
        // is asked about — which is what makes a switch truthful without a rebuild.
        assert_eq!(legacy.reasoning_effort("claude-sonnet-4-20250514"), None);
        assert_eq!(
            legacy.reasoning_effort("claude-sonnet-5"),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            legacy.reasoning_effort("claude-fable-5-2"),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            legacy.reasoning_effort("claude-haiku-5-5"),
            Some(ReasoningEffort::Medium)
        );
        assert_eq!(API_VERSION, "2023-06-01");
    }

    #[test]
    fn a_missing_credential_is_a_typed_error() {
        let config = AnthropicConfig::new("claude-sonnet-4-20250514", "");
        assert!(matches!(
            AnthropicConfig::validate(&config),
            Err(AnthropicError::MissingCredential { .. })
        ));
    }
}
