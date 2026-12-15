//! # nanus-adapter-openai
//!
//! The `OpenAI`-compatible model adapter: `OpenAI`'s own API, z.ai's GLM API, Inception
//! Labs' Mercury API, and generic user-defined `openai-chat-completions` instances
//! ([`Vendor::Compatible`]) over the `chat/completions` protocol.
//!
//! ## Why one crate serves compatible providers
//!
//! `OpenAI`'s chat-completions protocol is a de facto standard, and z.ai, Inception, and
//! generic compatible servers implement it: the request body, the tool-call envelope, the
//! server-sent-events framing, and the usage object are the same shape across all of them.
//! What differs is a handful of documented facts — the host, the credential variable, the
//! model ids, the output ceiling, and how reasoning is requested — and those are collected
//! in [`Vendor`] rather than being spread through the code as `if provider == ...`. Another
//! compiled-in compatible provider is one more entry in that enum.
//!
//! `DeepSeek` has its own adapter despite also being compatible, because its
//! requirements are its own: it needs an earlier turn's `reasoning_content` replayed
//! and it expresses "do not think" as a mode beside the effort. Folding four
//! vendors' exceptions into one encoder would make the exceptions harder to see
//! than they are here, where each one is a line in a table.
//!
//! ## Plans are endpoints
//!
//! z.ai sells a pay-as-you-go API and a coding subscription, and they are the same
//! key and the same protocol at different hosts, so a plan is a base URL
//! ([`ZAI_CODING_BASE_URL`]) rather than a second adapter. The coding plan is
//! selected by the harness, which knows about plans; this crate only needs to be
//! told where to send.
//!
//! ## What the adapter owns
//!
//! HTTP and stream decoding. Everything it produces is [`nanus_ports`] vocabulary,
//! so the agent core never learns what a `reqwest::Response` is. A transport
//! failure becomes a single terminal [`LlmEvent::Error`] rather than a stream that
//! ends silently, so the agent loop always learns why a step stopped.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
// A `pub` item inside a private module is reachable only through this crate's own
// re-exports. The lint cannot tell that from an orphaned item, and every such item
// here is deliberate.
#![allow(unreachable_pub)]

mod bearer;
#[cfg(test)]
mod compatible_tests;
mod config;
mod error;
mod function_policy;
mod inception;
#[cfg(test)]
mod inception_tests;
#[cfg(test)]
mod layout_tests;
mod managed;
#[cfg(test)]
mod managed_tests;
pub mod oauth;
mod response;
#[cfg(test)]
mod session_header_tests;
#[cfg(test)]
mod stateless_tests;
mod tool_support;

pub mod responses;
#[cfg(test)]
mod tool_support_tests;
mod wire;
mod zai;
#[cfg(test)]
mod zai_tests;

pub use config::{
    COMPATIBLE_API_KEY_ENV, CachePath, INCEPTION_API_KEY_ENV, INCEPTION_BASE_URL,
    MAX_EXTRA_HEADERS, MAX_HEADER_NAME_BYTES, MAX_HEADER_VALUE_BYTES, OPENAI_API_KEY_ENV,
    OPENAI_BASE_URL, OPENAI_SUBSCRIPTION_BASE_URL, OpenAiConfig, Protocol, ProtocolPreference,
    SystemCarrier, TailCarrier, Vendor, ZAI_API_KEY_ENV, ZAI_BASE_URL, ZAI_CODING_BASE_URL,
    effort_spelling, is_forbidden_extra_header, openai_effort_levels, valid_base_url,
    validate_extra_headers, zai_effort_levels,
};

/// Which request a body is decorated for: the head breakpoint marks a managed request only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// A request the ordinary path sends, legacy context included.
    Ordinary,
    /// A managed request, whose head ends at the first user item.
    Managed,
}
pub use bearer::{Bearer, BearerSource};
pub use error::OpenAiError;
pub use nanus_ports::ReasoningEffort;

use core::pin::Pin;
use futures::StreamExt as _;
use nanus_ports::{ChatRequest, LlmEvent, LlmPort, LlmStream};

/// A stream of model events.
type EventStream = Pin<Box<dyn futures::Stream<Item = LlmEvent> + 'static>>;

/// The per-protocol half of decoding: how a body's events become model events.
///
/// An enum rather than a trait object, because the decode loop is monomorphic and the two arms are
/// known: each protocol's accumulator owns the part that differs, and the loop only moves bytes and
/// flushes.
enum Decoder {
    /// `chat/completions`: `choices` deltas.
    Chat(Box<wire::StreamAccumulator>),
    /// `responses`: named events.
    Responses(Box<responses::StreamAccumulator>),
}

impl Decoder {
    fn set_response_limits(&mut self, limits: Option<nanus_ports::ResponseLimits>) {
        match self {
            Self::Chat(accumulator) => accumulator.set_response_limits(limits),
            Self::Responses(accumulator) => accumulator.set_response_limits(limits),
        }
    }
    fn is_closed(&self) -> bool {
        match self {
            Self::Chat(accumulator) => accumulator.is_closed(),
            Self::Responses(accumulator) => accumulator.is_closed(),
        }
    }
    fn terminal_received(&self, sentinel: bool) -> bool {
        match self {
            Self::Chat(accumulator) => sentinel || accumulator.is_closed(),
            Self::Responses(accumulator) => accumulator.terminal_received(),
        }
    }
    /// Closes a stream whose body ended with no protocol terminator; see the accumulators.
    fn close_unterminated(&mut self) {
        match self {
            Self::Chat(accumulator) => accumulator.close_unterminated(),
            Self::Responses(accumulator) => accumulator.close_unterminated(),
        }
    }
    fn take_ready(&mut self) -> Option<LlmEvent> {
        match self {
            Self::Chat(accumulator) => accumulator.take_ready(),
            Self::Responses(accumulator) => accumulator.take_ready(),
        }
    }

    fn fail(&mut self, message: String) {
        match self {
            Self::Chat(accumulator) => accumulator.fail(message),
            Self::Responses(accumulator) => accumulator.fail(message),
        }
    }

    fn observe_line(&mut self, payload: &str) {
        match self {
            Self::Chat(accumulator) => accumulator.observe_line(payload),
            Self::Responses(accumulator) => accumulator.observe_line(payload),
        }
    }

    fn close(&mut self) {
        match self {
            Self::Chat(accumulator) => accumulator.close(),
            Self::Responses(accumulator) => accumulator.close(),
        }
    }
}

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

fn http3_client(config: &OpenAiConfig) -> nanus_http3::Http3Client {
    let mut client = nanus_http3::Http3Client::new(config.timeouts());
    if !config.http3_root_certificates().is_empty() {
        client = client.with_root_certificates(config.http3_root_certificates().to_vec());
    }
    if let Some((host, addr)) = config.http3_resolve() {
        client = client.with_resolve(host, addr);
    }
    client
}

/// A chat-completions client for one `OpenAI`-compatible vendor.
///
/// The client holds one `reqwest::Client` and one lazy `Http3Client` so connections are
/// pooled across steps, which matters for an agent loop that issues a request per step.
pub struct OpenAiLlm {
    client: reqwest::Client,
    h3_client: nanus_http3::Http3Client,
    config: OpenAiConfig,
    /// Where each request's bearer comes from, when it is not the configuration's key.
    bearer: Option<std::rc::Rc<dyn BearerSource>>,
    /// A test-only origin the transport sends to, instead of the configured base URL.
    #[cfg(feature = "test-endpoint")]
    test_origin: Option<String>,
}

#[cfg(feature = "test-endpoint")]
impl OpenAiLlm {
    /// Sends every request to `origin` instead of the configured base URL, so a test can serve the
    /// wire from a local listener. Only the transport moves: every support decision, limit and
    /// digest is still the configured endpoint's.
    #[must_use]
    pub fn with_test_origin(mut self, origin: &str) -> Self {
        self.test_origin = Some(origin.to_owned());
        self
    }
}

impl core::fmt::Debug for OpenAiLlm {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // The API key is deliberately absent: a `Debug` rendering reaches logs.
        f.debug_struct("OpenAiLlm")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OpenAiLlm {
    /// Builds an adapter for `config`.
    ///
    /// # Errors
    ///
    /// Returns [`OpenAiError::Client`] when the underlying HTTP client cannot be
    /// constructed, or `UnsupportedProtocol` when an exact policy conflicts with its endpoint.
    pub fn new(config: OpenAiConfig) -> Result<Self, OpenAiError> {
        let base_ok = if config.vendor() == Vendor::Compatible {
            valid_base_url(config.base_url())
        } else {
            config::valid_builtin_base_url(config.base_url())
        };
        if !base_ok {
            return Err(OpenAiError::invalid_config(
                "base_url",
                "must be an absolute http:// or https:// URL with a non-empty host",
            ));
        }
        if !config.extra_headers().is_empty() && config.vendor() != Vendor::Compatible {
            return Err(OpenAiError::invalid_config(
                "headers",
                "custom HTTP headers are supported only for openai-chat-completions",
            ));
        }
        validate_extra_headers(config.extra_headers())?;
        config
            .resolve_protocol(config.model())
            .map_err(|_| OpenAiError::UnsupportedProtocol)?;
        if config.stateless_responses()
            && (config.vendor() != Vendor::OpenAi
                || config.base_url().trim_end_matches('/') != OPENAI_BASE_URL
                || config.account_id().is_some()
                || config.response_limits().is_none()
                || config.protocol_preference() != ProtocolPreference::Exact(Protocol::Responses))
        {
            return Err(OpenAiError::UnsupportedProtocol);
        }
        if config.instruction_revisions() && !config.stateless_responses() {
            return Err(OpenAiError::UnsupportedProtocol);
        }
        let client =
            http_client(config.timeouts()).map_err(|source| OpenAiError::client(&source))?;
        let h3_client = http3_client(&config);
        Ok(Self {
            client,
            h3_client,
            config,
            bearer: None,
            // The binary's end-to-end tests name their listener in the environment; see the feature's
            // manifest comment. Read here, once, so a request never consults the environment.
            #[cfg(feature = "test-endpoint")]
            test_origin: std::env::var("NANUS_TEST_OPENAI_ORIGIN").ok(),
        })
    }

    /// Builds an adapter for `model`, reading the key from the vendor's variable.
    ///
    /// # Errors
    ///
    /// Returns [`OpenAiError::MissingCredential`] when the variable is unset or
    /// empty. Failing here rather than on the first step is deliberate: a missing
    /// credential is a configuration mistake, and reporting it at startup is what
    /// makes it diagnosable.
    pub fn from_env(vendor: Vendor, model: impl Into<String>) -> Result<Self, OpenAiError> {
        Self::new(OpenAiConfig::from_env(vendor, model)?)
    }

    /// Asks `source` for the bearer of every request, instead of sending the configuration's.
    ///
    /// For a credential that runs out while the adapter lives — a subscription's access token.
    /// The source is asked at the moment a request is sent, so a token renewed between two
    /// requests is the one the second carries; the configuration's key and account are then
    /// only what the adapter was described with.
    #[must_use]
    pub fn with_bearer_source(mut self, source: std::rc::Rc<dyn BearerSource>) -> Self {
        self.bearer = Some(source);
        self
    }

    /// Returns the configuration in use.
    #[must_use]
    pub const fn config(&self) -> &OpenAiConfig {
        &self.config
    }

    /// Returns the vendor this adapter talks to.
    #[must_use]
    pub const fn vendor(&self) -> Vendor {
        self.config.vendor()
    }

    /// The full endpoint a request for the configured model is posted to.
    #[must_use]
    pub fn endpoint(&self) -> String {
        self.endpoint_for(self.config.model())
    }

    /// The full endpoint a request for `model` is posted to.
    ///
    /// The caller's exact preference wins; otherwise the model and fallback select the wire.
    /// This diagnostic accessor does not validate endpoint compatibility.
    #[must_use]
    pub fn endpoint_for(&self, model: &str) -> String {
        self.url(self.config.protocol_for(model))
    }

    /// The wire a request takes: its model's.
    fn protocol_of(&self, request: &ChatRequest) -> Protocol {
        self.config.protocol_for(&request.model)
    }

    fn checked_protocol(&self, request: &ChatRequest) -> nanus_ports::LlmResult<Protocol> {
        let protocol = self.config.resolve_protocol(&request.model)?;
        function_policy::validate(&self.config, request)?;
        if matches!(
            self.config.protocol_preference(),
            ProtocolPreference::Exact(_)
        ) && protocol == Protocol::Responses
            && !self.config.sends_output_ceiling()
            && request.max_tokens.is_some()
        {
            return Err(nanus_ports::LlmError::Unsupported {
                feature: "this exact endpoint cannot honor an explicit output ceiling".into(),
            });
        }
        Ok(protocol)
    }

    fn url(&self, protocol: Protocol) -> String {
        let base = self.config.base_url().trim_end_matches('/');
        #[cfg(feature = "test-endpoint")]
        let base = self.test_origin.as_deref().unwrap_or(base);
        // Postcondition: a usable base URL is absolute, so a misconfigured one fails
        // here rather than as a confusing transport error later.
        assert!(base.starts_with("http"), "a base URL is absolute");
        format!("{base}{}", protocol.path())
    }

    /// Prepares a bounded, stateless public Responses body with original replay items.
    ///
    /// This pure inspection API performs no HTTP; stock dispatch keeps its existing encoder.
    /// The adapter supplies its own exact-model capabilities and tool support evidence.
    ///
    /// # Errors
    ///
    /// Refuses incompatible endpoints, unknown models, changed controls, incomplete history,
    /// legacy assistant turns and requests outside the explicit byte or token ceilings.
    pub fn prepare_responses(
        &self,
        request: &ChatRequest,
    ) -> nanus_ports::LlmResult<responses::PreparedResponses> {
        self.checked_protocol(request)?;
        responses::prepare_request(
            &self.config,
            request,
            self.capabilities(&request.model),
            self.tool_call_support(&request.model, request.reasoning_effort),
        )
    }

    /// Estimates original Responses items, allowing only final complete-batch result substitution.
    ///
    /// Pure estimation never dispatches the candidate or mutates its immutable source.
    /// # Errors
    /// Refuses invalid history/controls, substitutions outside the final batch, or exceeded limits.
    pub fn estimate_responses(
        &self,
        request: &ChatRequest,
    ) -> nanus_ports::LlmResult<nanus_ports::RequestEstimate> {
        self.checked_protocol(request)?;
        responses::estimate_request(
            &self.config,
            request,
            self.capabilities(&request.model),
            self.tool_call_support(&request.model, request.reasoning_effort),
        )
    }

    /// Encodes a request as the JSON body the vendor expects.
    ///
    /// Raw encoding for wire inspection, without capability or endpoint validation.
    /// `estimate_request` and `stream_chat` validate before estimating or dispatching.
    #[must_use]
    pub fn encode(&self, request: &ChatRequest) -> serde_json::Value {
        match self.protocol_of(request) {
            Protocol::ChatCompletions => wire::build_request(&self.config, request),
            Protocol::Responses => responses::build_request(&self.config, request),
        }
    }
}

impl OpenAiLlm {
    fn prepare_dispatch(
        &self,
        request: &ChatRequest,
    ) -> nanus_ports::LlmResult<(Protocol, serde_json::Value, Decoder)> {
        request.check_tail()?;
        let protocol = self.checked_protocol(request)?;
        if self.config.stateless_responses() {
            let prepared = self.prepare_responses(request)?;
            let limits = self.config.response_limits().ok_or_else(|| {
                nanus_ports::LlmError::Unsupported {
                    feature: "stateless Responses requires response limits".into(),
                }
            })?;
            let decoder = responses::StreamAccumulator::with_context(
                prepared.prefix_digest,
                prepared.context_receipt,
                limits,
            )?;
            return Ok((
                protocol,
                prepared.body,
                Decoder::Responses(Box::new(decoder)),
            ));
        }
        nanus_ports::capabilities::validate_image_input(
            self.capabilities(&request.model),
            request,
        )?;
        nanus_ports::tool_support::validate_input(
            self.tool_call_support(&request.model, request.reasoning_effort),
            request,
        )?;
        let payload = if zai::requires_preflight(&self.config, request)
            || inception::requires_preflight(&self.config, request)
        {
            // The body the estimate measured is the body that is sent: encoding it a second
            // time rebuilt the whole history, images included, to produce the same bytes.
            request.check_tail()?;
            let (estimate, payload) = self.estimate_encoded(request)?;
            nanus_ports::capabilities::validate_estimate(
                self.capabilities(&request.model),
                request,
                estimate,
            )?;
            payload
        } else {
            self.encode(request)
        };
        let decoder = match protocol {
            Protocol::ChatCompletions => Decoder::Chat(Box::default()),
            Protocol::Responses => Decoder::Responses(Box::default()),
        };
        Ok((protocol, payload, decoder))
    }

    /// Estimates an ordinary request and hands back the body the estimate was made from.
    ///
    /// The checks run before the body is built, in the order [`LlmPort::estimate_request`]
    /// has always run them, so a request that is refused is refused for the same reason.
    fn estimate_encoded(
        &self,
        request: &ChatRequest,
    ) -> nanus_ports::LlmResult<(nanus_ports::RequestEstimate, serde_json::Value)> {
        self.checked_protocol(request)?;
        zai::validate(&self.config, request)?;
        inception::validate(&self.config, request)?;
        let capabilities = self.capabilities(&request.model);
        nanus_ports::capabilities::validate_image_input(capabilities, request)?;
        nanus_ports::tool_support::validate_input(
            self.tool_call_support(&request.model, request.reasoning_effort),
            request,
        )?;
        let payload = self.encode(request);
        let estimate =
            nanus_ports::capabilities::estimate_payload(capabilities, request, &payload)?;
        Ok((estimate, payload))
    }

    fn transmit(
        &self,
        request: &ChatRequest,
        payload: &serde_json::Value,
        decoder: Decoder,
        endpoint: &str,
    ) -> LlmStream {
        let Ok(body) = serde_json::to_string(payload) else {
            return error_stream("could not encode the request as JSON");
        };
        tracing::debug!(vendor=%self.config.vendor(),model=%request.model,endpoint=%endpoint,
            messages=request.messages.len(),tools=request.tools.len(),"dispatching a chat completion");
        let session = self.session_header(request, self.protocol_of(request));
        send(self.transport(endpoint, session), body, decoder)
    }

    /// The `session-id` header `request` carries on `protocol`, if its path takes one.
    ///
    /// The opt-in stateless replay mode sends no cache key, so it sends no header either.
    fn session_header(&self, request: &ChatRequest, protocol: Protocol) -> Option<String> {
        if self.config.stateless_responses() {
            return None;
        }
        responses::session_header(request, self.config.cache_path(protocol))
    }

    /// Everything a dispatch needs beyond its body, resolved now and owned from here on.
    fn transport(&self, endpoint: &str, session: Option<String>) -> Transport {
        Transport {
            client: self.client.clone(),
            h3_client: self.h3_client.clone(),
            http_version: self.config.http_version(),
            endpoint: endpoint.to_owned(),
            api_key: self.config.api_key().to_owned(),
            account_id: self.config.account_id().map(str::to_owned),
            source: self.bearer.clone(),
            host: self.config.base_url().to_owned(),
            provider: self.config.provider_label_cow(),
            extra_headers: self.config.extra_headers().to_vec(),
            limits: self.config.response_limits(),
            session,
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
    account_id: Option<String>,
    /// Asked for the bearer when the request is sent; the two fields above are used without one.
    source: Option<std::rc::Rc<dyn BearerSource>>,
    host: String,
    provider: std::borrow::Cow<'static, str>,
    extra_headers: Vec<(String, String)>,
    limits: Option<nanus_ports::ResponseLimits>,
    /// The `session-id` header, on a path whose cache routing follows it; see
    /// [`CachePath::session_header`]. Settled with the body, so a prepared call cannot drift.
    session: Option<String>,
}

/// Attaches validated custom HTTP headers with `sensitive = true` so their values are redacted
/// from HTTP-client and transport debug logs as defense in depth.
fn attach_extra_headers(
    mut request: reqwest::RequestBuilder,
    extra_headers: &[(String, String)],
) -> Result<reqwest::RequestBuilder, String> {
    for (name, value) in extra_headers {
        let header_name =
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                OpenAiError::invalid_config(
                    "headers",
                    "header name must be 1..=128 bytes of valid HTTP header syntax",
                )
                .to_string()
            })?;
        let mut header_value = reqwest::header::HeaderValue::from_str(value).map_err(|_| {
            OpenAiError::invalid_config(
                "headers",
                "header value must be at most 1024 bytes of visible ASCII or tab characters",
            )
            .to_string()
        })?;
        header_value.set_sensitive(true);
        request = request.header(header_name, header_value);
    }
    Ok(request)
}

fn build_h3_headers(
    token: &str,
    account: Option<&str>,
    session: Option<&str>,
    extra_headers: &[(String, String)],
) -> Vec<(String, String)> {
    let mut headers = Vec::with_capacity(extra_headers.len().saturating_add(5));
    headers.push(("accept".to_owned(), "text/event-stream".to_owned()));
    headers.push(("content-type".to_owned(), "application/json".to_owned()));
    if !token.trim().is_empty() {
        headers.push(("authorization".to_owned(), format!("Bearer {token}")));
    }
    headers.extend(extra_headers.iter().cloned());
    if let Some(account) = account {
        headers.push(("chatgpt-account-id".to_owned(), account.to_owned()));
    }
    if let Some(session) = session {
        headers.push(("session-id".to_owned(), session.to_owned()));
    }
    headers
}

async fn dispatch_classic(
    transport: &Transport,
    token: &str,
    account: Option<&str>,
    body: String,
) -> Result<response::HttpResponse, String> {
    let mut sent = transport
        .client
        .post(&transport.endpoint)
        .header("accept", "text/event-stream")
        .header("content-type", "application/json");
    if !token.trim().is_empty() {
        sent = sent.bearer_auth(token);
    }
    sent = attach_extra_headers(sent, &transport.extra_headers)?;
    sent = sent.body(body);
    if let Some(account) = account {
        sent = sent.header("chatgpt-account-id", account);
    }
    if let Some(session) = transport.session.as_deref() {
        sent = sent.header("session-id", session);
    }
    match sent.send().await {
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
        Err(source) => Err(OpenAiError::transport(&source, &transport.host).to_string()),
    }
}

async fn dispatch_http(
    transport: &Transport,
    token: &str,
    account: Option<&str>,
    body: String,
) -> Result<response::HttpResponse, String> {
    match transport
        .h3_client
        .plan(transport.http_version, &transport.endpoint)
    {
        nanus_http3::DispatchPlan::Http3Only => {
            let headers = build_h3_headers(
                token,
                account,
                transport.session.as_deref(),
                &transport.extra_headers,
            );
            transport
                .h3_client
                .post_stream(&transport.endpoint, &headers, body)
                .await
                .map(|resp| response::HttpResponse::from_http3(resp, transport.host.clone()))
                .map_err(|err| {
                    OpenAiError::transport_message(err.to_string(), &transport.host).to_string()
                })
        }
        nanus_http3::DispatchPlan::Http3WithFallback { target_port } => {
            let headers = build_h3_headers(
                token,
                account,
                transport.session.as_deref(),
                &transport.extra_headers,
            );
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
                    dispatch_classic(transport, token, account, body).await
                }
                Err(err) => Err(
                    OpenAiError::transport_message(err.to_string(), &transport.host).to_string(),
                ),
            }
        }
        nanus_http3::DispatchPlan::Classic => {
            dispatch_classic(transport, token, account, body).await
        }
    }
}

/// Sends exactly `body` over `transport` and decodes the answer with `decoder`.
///
/// Building the request performs no I/O; nothing touches the network until the returned stream
/// is polled.
fn send(transport: Transport, body: String, decoder: Decoder) -> LlmStream {
    let provider = transport.provider.clone();
    let limits = transport.limits;
    let response = async move {
        // The credential is settled here, as the request leaves, and not when the adapter was
        // built: a grant that has run out since is renewed first, and one that cannot be is the
        // turn's failure — without a request, which could only have been refused.
        let (token, account) = match transport.source.as_ref() {
            Some(source) => {
                let bearer = source
                    .bearer()
                    .await
                    .map_err(|message| (message, String::new()))?;
                let account = bearer.account_id().map(str::to_owned);
                (bearer.expose().to_owned(), account)
            }
            None => (transport.api_key.clone(), transport.account_id.clone()),
        };
        // The bearer goes on with the response, because it is known only here and the
        // provider's own words are checked for it before they are passed on.
        dispatch_http(&transport, &token, account.as_deref(), body)
            .await
            .map(|response| (response, token.clone()))
            .map_err(|message| (message, token))
    };
    let mut decoder = Some(decoder);
    Box::pin(
        futures::stream::once(response).flat_map(move |outcome| match outcome {
            Ok((response, secret)) => {
                let Some(decoder) = decoder.take() else {
                    return error_stream_owned("response decoder was already consumed".into());
                };
                let head = futures::stream::iter([LlmEvent::ResponseHead]);
                // A provider's failure is passed on in its own words, and a gateway that
                // echoes the request puts the bearer in them. It is taken out here, before
                // the sentence reaches a terminal or the session log.
                let body = response::decode(response, provider.clone(), decoder, limits)
                    .map(move |event| nanus_ports::redact_failure(event, &secret));
                let announced: EventStream = Box::pin(head.chain(body));
                announced
            }
            Err((message, secret)) => {
                let redacted = nanus_ports::redact_failure(LlmEvent::Error(message), &secret);
                Box::pin(futures::stream::iter(vec![redacted]))
            }
        }),
    )
}

impl LlmPort for OpenAiLlm {
    fn model(&self) -> &str {
        self.config.model()
    }

    fn reasoning_effort(&self, _model: &str) -> Option<ReasoningEffort> {
        if self.config.vendor() == Vendor::Compatible {
            self.config.configured_reasoning_effort()
        } else {
            // Record the captured default. Admission separately checks the request model and endpoint.
            Some(self.config.reasoning_effort())
        }
    }

    fn effort_levels(&self, model: &str) -> &'static [ReasoningEffort] {
        if self.config.vendor() == Vendor::Compatible {
            return if self.config.configured_reasoning_effort().is_some() {
                config::COMPATIBLE_CONFIGURED_EFFORTS
            } else {
                &[]
            };
        }
        zai::efforts(&self.config, model)
            .unwrap_or_else(|| self.config.vendor().effort_levels(model))
    }

    fn tool_call_support(
        &self,
        model: &str,
        request_effort: Option<ReasoningEffort>,
    ) -> nanus_ports::ToolCallSupport {
        tool_support::support(&self.config, model, request_effort)
    }

    fn capabilities(&self, model: &str) -> nanus_ports::ModelCapabilities {
        self.config.capabilities(model)
    }

    fn estimate_request(
        &self,
        request: &ChatRequest,
    ) -> nanus_ports::LlmResult<nanus_ports::RequestEstimate> {
        request.check_tail()?;
        if self.config.stateless_responses() {
            return self.estimate_responses(request);
        }
        self.estimate_encoded(request).map(|(estimate, _)| estimate)
    }

    fn stream_chat(&self, request: ChatRequest) -> LlmStream {
        match self.prepare_dispatch(&request) {
            Ok((protocol, payload, decoder)) => {
                self.transmit(&request, &payload, decoder, &self.url(protocol))
            }
            Err(error) => error_stream(&error.to_string()),
        }
    }

    fn managed_support(&self, model: &str) -> nanus_ports::ManagedSupport {
        managed::support(&self.config, model)
    }

    fn canonical_encoding(&self, request: &ChatRequest) -> Option<nanus_ports::CanonicalEncoding> {
        // The stateless replay mode binds its receipts to a body of its own, which is not a path
        // either managed or ordinary requests share, so nothing is stated for it.
        if self.config.stateless_responses() {
            return None;
        }
        let undecorated = request.undecorated();
        Some(match self.protocol_of(request) {
            Protocol::ChatCompletions => nanus_ports::CanonicalEncoding::from_body(
                &wire::build_request(&self.config, &undecorated),
                "messages",
            ),
            Protocol::Responses => nanus_ports::CanonicalEncoding::from_body(
                &responses::encode(&self.config, &undecorated, Layout::Managed),
                "input",
            ),
        })
    }

    fn prepare_managed(
        &self,
        request: nanus_ports::ManagedRequest,
    ) -> nanus_ports::LlmResult<Box<dyn nanus_ports::PreparedModelCall>> {
        Ok(Box::new(managed::prepare(self, request)?))
    }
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

    fn adapter(vendor: Vendor) -> Option<OpenAiLlm> {
        OpenAiLlm::new(OpenAiConfig::new(vendor, "test-model", "test-key")).ok()
    }

    #[test]
    fn the_endpoint_carries_the_vendors_version_prefix() {
        let Some(llm) = adapter(Vendor::OpenAi) else {
            return;
        };
        // OpenAI's documentation puts `/v1` in the base URL, unlike DeepSeek's.
        assert_eq!(llm.endpoint(), "https://api.openai.com/v1/chat/completions");

        let Some(zai) = adapter(Vendor::Zai) else {
            return;
        };
        assert_eq!(
            zai.endpoint(),
            "https://api.z.ai/api/paas/v4/chat/completions"
        );
    }

    /// A switch between models changes the endpoint and the body with it, because the adapter was
    /// built once and the request names the model.
    #[test]
    fn a_newer_model_is_posted_to_responses_and_an_older_one_to_chat_completions() {
        let Some(llm) = adapter(Vendor::OpenAi) else {
            return;
        };
        assert_eq!(
            llm.endpoint_for("gpt-6.1-sol"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            llm.endpoint_for("gpt-5"),
            "https://api.openai.com/v1/chat/completions"
        );
        let newer = llm.encode(&ChatRequest::new(
            "gpt-6.1-sol",
            vec![nanus_domain::Message::user("hi")],
        ));
        assert!(newer.get("input").is_some() && newer.get("messages").is_none());
        let older = llm.encode(&ChatRequest::new(
            "gpt-5",
            vec![nanus_domain::Message::user("hi")],
        ));
        assert!(older.get("messages").is_some() && older.get("input").is_none());
    }

    #[test]
    fn a_trailing_slash_on_the_base_url_is_tolerated() {
        let config = OpenAiConfig::with_base_url(
            Vendor::Zai,
            "glm-4.5",
            "test-key",
            format!("{ZAI_CODING_BASE_URL}/"),
        );
        let Ok(llm) = OpenAiLlm::new(config) else {
            return;
        };
        // The coding plan is a host, so the path is the same one the API plan uses.
        assert_eq!(
            llm.endpoint(),
            "https://api.z.ai/api/coding/paas/v4/chat/completions"
        );
    }

    #[test]
    fn debug_never_renders_the_api_key() {
        let config = OpenAiConfig::new(Vendor::OpenAi, "gpt-5", "sk-super-secret-value");
        let Ok(llm) = OpenAiLlm::new(config) else {
            return;
        };
        let rendered = format!("{llm:?}");
        assert!(!rendered.contains("sk-super-secret-value"), "{rendered}");
        assert!(rendered.contains("gpt-5"), "{rendered}");
    }

    /// Both vendors name an effort on the wire now, and every model they offer takes it, so the
    /// answer is the configured default whatever id a switch names.
    #[test]
    fn both_vendors_report_the_effort_they_send() {
        let Some(openai) = adapter(Vendor::OpenAi) else {
            return;
        };
        assert_eq!(
            openai.reasoning_effort("gpt-5.6-sol"),
            Some(ReasoningEffort::Medium)
        );
        let Some(zai) = adapter(Vendor::Zai) else {
            return;
        };
        assert_eq!(
            zai.reasoning_effort("glm-5.2"),
            Some(ReasoningEffort::Medium)
        );
    }

    #[test]
    fn a_missing_credential_is_a_typed_error() {
        // An empty key is rejected by validation rather than at the first request.
        let config = OpenAiConfig::new(Vendor::Zai, "glm-4.5", "");
        assert!(matches!(
            OpenAiConfig::validate(&config),
            Err(OpenAiError::MissingCredential { .. })
        ));
    }
}
