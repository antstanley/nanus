//! Adapter configuration: which compatible vendor, which endpoint, and which knobs.
//!
//! Three built-in providers (`OpenAI`'s `chat/completions`, z.ai's GLM endpoint, and
//! Inception Labs' Mercury endpoint) plus generic user-defined `openai-chat-completions`
//! instances ([`Vendor::Compatible`]) share this adapter because they take the same request
//! body and stream the same frames. What differs is the *vendor* — the host, the credential
//! variable, the model ids, the output ceiling, and how the reasoning knob is spelled — so
//! that is what [`Vendor`] names, and the rest of the crate reads it rather than branching on
//! a provider string.

use std::collections::BTreeSet;

use nanus_ports::ReasoningEffort;

use crate::error::OpenAiError;

/// Maximum custom HTTP headers allowed on a generic compatible provider configuration.
pub const MAX_EXTRA_HEADERS: usize = 16;

/// Maximum byte length of a custom HTTP header name.
pub const MAX_HEADER_NAME_BYTES: usize = 128;

/// Maximum byte length of a custom HTTP header value.
pub const MAX_HEADER_VALUE_BYTES: usize = 1024;

/// Default environment variable name for direct [`Vendor::Compatible`] library use.
pub const COMPATIBLE_API_KEY_ENV: &str = "OPENAI_CHAT_COMPLETIONS_API_KEY";

/// The neutral effort steps offered for [`Vendor::Compatible`] when an effort is configured.
pub const COMPATIBLE_CONFIGURED_EFFORTS: &[ReasoningEffort] = &[
    ReasoningEffort::Minimal,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
];

/// `OpenAI`'s API host, with the version prefix its documentation requires.
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

/// The Responses endpoint whose subscription image profiles have recorded live evidence.
pub const OPENAI_SUBSCRIPTION_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

/// z.ai's pay-as-you-go API host.
pub const ZAI_BASE_URL: &str = "https://api.z.ai/api/paas/v4";

/// z.ai's coding-plan host.
///
/// The subscription plans are a different *endpoint* for the same key and the same
/// protocol rather than a different product, which is why a plan is a base URL here
/// and needs no adapter of its own: a coding-plan key is used exactly like an API
/// key, against this host.
pub const ZAI_CODING_BASE_URL: &str = "https://api.z.ai/api/coding/paas/v4";

/// Inception Labs' OpenAI-compatible API host, with the version prefix its documentation
/// requires.
pub const INCEPTION_BASE_URL: &str = "https://api.inceptionlabs.ai/v1";

/// The credential variable `OpenAI`'s own tooling reads.
pub const OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";

/// The credential variable z.ai's documentation uses.
pub const ZAI_API_KEY_ENV: &str = "ZAI_API_KEY";

/// The credential variable Inception Labs' documentation uses.
pub const INCEPTION_API_KEY_ENV: &str = "INCEPTION_API_KEY";

/// The models offered for `OpenAI`, in cycling order.
///
/// The reasoning models are the ones offered because they are the ones that accept
/// the `reasoning_effort` control this adapter sends, and because a harness that
/// reports thinking wants a model that produces it. A non-reasoning id set by hand
/// still works, but the provider refuses the effort field — which is why the
/// offered list is the reasoning family.
///
/// Every plan's default model is in the list, because a plan whose default the agent does not
/// offer would put a client on a model it could cycle away from and never back to, and
/// `SetModel` would refuse the id the session was already running.
///
/// The current flagships come first, so the fallback default is one of them, and the
/// previous generation stays behind them rather than being dropped: a session resumed
/// against `gpt-5.6-sol` can still cycle back to it, and removing an offered id would strand
/// exactly the runs that predate the update. The ids `OpenAI`'s deprecations page lists as shut
/// down (`gpt-5.3-codex`, `gpt-5-mini`, `gpt-5-codex`) are gone.
static OPENAI_MODELS: [&str; 10] = [
    "gpt-6.3-astra",
    "gpt-6.2-sol",
    "gpt-6.1-terra",
    "gpt-6-luna",
    "gpt-6.2-astra",
    "gpt-6-astra",
    "gpt-6.1-sol",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
];

/// The models offered for z.ai, in cycling order.
///
/// The default is the first, which is the same rule the composition's plan follows: z.ai's
/// plans resolve to `glm-5.4`, and a plan whose default model the agent did not offer
/// would put a client on a model it could cycle away from and never back to.
static ZAI_MODELS: [&str; 5] = [
    "glm-5.4",
    "glm-5.3-flashx",
    "glm-5.3-flash",
    "glm-5.3",
    "glm-5.2",
];

/// One `OpenAI`-compatible vendor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Vendor {
    /// `OpenAI`'s own API.
    OpenAi,
    /// z.ai's GLM API, pay-as-you-go and coding plans alike.
    Zai,
    /// Inception Labs' Mercury API.
    Inception,
    /// Generic `OpenAI`-compatible `/chat/completions` endpoint.
    Compatible,
}

impl Vendor {
    /// Returns the name the harness knows this provider by.
    ///
    /// The same word is the secret-store account, the configuration's `provider`
    /// value, and the `nanus auth set` argument, so one spelling names a provider
    /// everywhere.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Zai => "zai",
            Self::Inception => "inception",
            Self::Compatible => "openai-chat-completions",
        }
    }

    /// Returns the vendor a provider name names, when it names one.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "openai" => Some(Self::OpenAi),
            "zai" | "z.ai" => Some(Self::Zai),
            "inception" => Some(Self::Inception),
            "openai-chat-completions" => Some(Self::Compatible),
            _ => None,
        }
    }

    /// Returns the environment variable this vendor's key is read from.
    #[must_use]
    pub const fn env_var(self) -> &'static str {
        match self {
            Self::OpenAi => OPENAI_API_KEY_ENV,
            Self::Zai => ZAI_API_KEY_ENV,
            Self::Inception => INCEPTION_API_KEY_ENV,
            Self::Compatible => COMPATIBLE_API_KEY_ENV,
        }
    }

    /// Returns the default base URL.
    #[must_use]
    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAi => OPENAI_BASE_URL,
            Self::Zai => ZAI_BASE_URL,
            Self::Inception => INCEPTION_BASE_URL,
            Self::Compatible => "",
        }
    }

    /// Returns the models offered for this vendor, in cycling order.
    #[must_use]
    pub const fn models(self) -> &'static [&'static str] {
        match self {
            Self::OpenAi => &OPENAI_MODELS,
            Self::Zai => &ZAI_MODELS,
            // The adapter's exact-evidence module owns the list, so the offered ids and the
            // ids its limits are recorded for cannot drift apart.
            Self::Inception => &crate::inception::MODELS,
            Self::Compatible => &[],
        }
    }

    /// Returns the field a request names its output ceiling with.
    ///
    /// The vendors spell this differently and none accepts another's: `OpenAI`'s and Inception's
    /// reasoning models require `max_completion_tokens` and reject `max_tokens`, while z.ai's GLM
    /// models and generic compatible endpoints use the original `max_tokens`. Sending the wrong
    /// one is a refused request rather than a truncated answer, so the field is a vendor fact in
    /// the same sense the endpoint and the credential are.
    #[must_use]
    pub const fn output_token_field(self) -> &'static str {
        match self {
            Self::OpenAi | Self::Inception => "max_completion_tokens",
            Self::Zai | Self::Compatible => "max_tokens",
        }
    }

    /// Returns the effort steps this vendor acts on for `model`, in increasing order.
    ///
    /// Which steps a model takes is the provider's fact and it differs between them: the
    /// `gpt-5.6` family takes `none` through `max` while `gpt-5.3-codex` has no `none`, and
    /// z.ai's GLM-5.3 models cannot turn thinking off at all. A chooser that offered the whole
    /// scale would offer steps the provider refuses, so the interface draws this list.
    ///
    /// Inception's own scale is `instant`, `low`, `medium` and `high`; the three steps the
    /// neutral scale shares with it are offered, `minimal` travels as `instant`, and `none` is
    /// refused because the provider has no way to switch reasoning off (see
    /// [`crate::inception::effort_spelling`] and [`crate::inception::validate`]).
    #[must_use]
    pub fn effort_levels(self, model: &str) -> &'static [ReasoningEffort] {
        match self {
            Self::OpenAi => openai_effort_levels(model),
            Self::Zai => zai_effort_levels(model),
            Self::Inception => crate::inception::effort_levels(model),
            Self::Compatible => &[],
        }
    }

    /// Returns the output ceiling this vendor applies when no exact-model evidence exists.
    ///
    /// A request may not ask for more than the ceiling that applies: the provider refuses the
    /// request rather than truncating the answer, so [`crate::OpenAiConfig`] caps the configured
    /// budget at it and says when it did. For `OpenAI` and z.ai this is the provider's documented
    /// maximum. For Inception it is the *smallest* offered model's ceiling, because an unknown id
    /// or a gateway could name any of the three and a request above the smallest is the one most
    /// likely to be refused; an exact model on the documented endpoint reports its own ceiling
    /// from its capabilities. For [`Vendor::Compatible`] there is no vendor-imposed ceiling
    /// (`u32::MAX`), and unset budgets are omitted from the wire entirely.
    #[must_use]
    pub const fn max_output_tokens(self) -> u32 {
        match self {
            Self::OpenAi => 128_000,
            Self::Zai => 98_304,
            // The smallest offered Mercury model's documented ceiling. A proxy or an id this
            // table does not know is never asked for more than every offered model accepts.
            Self::Inception => 50_000,
            Self::Compatible => u32::MAX,
        }
    }
}

impl core::fmt::Display for Vendor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which request shape a vendor's endpoint speaks.
///
/// The two are different APIs rather than options of one: the conversation is messages with
/// `choices` deltas in one, and items with named events in the other. Which one is a fact of the
/// endpoint — a `ChatGPT` subscription is reached through `responses`, the API through
/// `chat/completions` — so it travels with the configuration. On the API, `OpenAI`'s newer
/// models are the exception: [`OpenAiConfig::protocol_for`] sends them to `responses`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// `chat/completions`: the conversation as messages, streamed as `choices` deltas.
    ChatCompletions,
    /// `responses`: the conversation as items, streamed as named events.
    Responses,
}

/// Caller-selected wire policy, independent of the stock plan's fallback protocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProtocolPreference {
    /// Preserve stock model-dependent routing and the configured fallback.
    #[default]
    Automatic,
    /// Use exactly this wire or fail before HTTP; never redirect to the other API.
    Exact(Protocol),
}

impl Protocol {
    /// Whether `OpenAI` serves `model` through the Responses API first: the `gpt-5.6` generation
    /// and everything numbered after it.
    ///
    /// Read from the id's version rather than from a list, so a model `OpenAI` ships next month is
    /// already on the right wire. An id that does not begin `gpt-` followed by a version — an
    /// `o`-series name, a gateway's alias — is not claimed, because guessing a wire for a name
    /// the table cannot read would break a request that worked.
    #[must_use]
    pub fn responses_first(model: &str) -> bool {
        let Some(rest) = model.strip_prefix("gpt-") else {
            return false;
        };
        let version: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let mut parts = version.split('.');
        let major = parts.next().and_then(|part| part.parse::<u32>().ok());
        let minor = parts
            .next()
            .map_or(Some(0), |part| part.parse::<u32>().ok());
        matches!((major, minor), (Some(major), Some(minor)) if (major, minor) >= (5, 6))
    }

    /// Returns the path appended to a base URL for this protocol.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/chat/completions",
            Self::Responses => "/responses",
        }
    }
}

/// Where a path sends the request's leading system messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemCarrier {
    /// Leading `system` messages, as chat completions has always sent them.
    System,
    /// One leading `developer` input item with one `input_text` part per system message, in
    /// order. A part can carry an explicit cache breakpoint, so the harness's prompt — the first
    /// part, ahead of any seed or summary — can be an entry of its own, still read after a change
    /// that follows it.
    Developer,
    /// The top-level `instructions` string, which cannot carry a breakpoint.
    Instructions,
}

/// Where a path places the request's tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TailCarrier {
    /// A trailing `developer` message. `OpenAI`'s implicit cache breakpoint lands at the end of
    /// the latest *eligible* message — a user message or the last tool response of a group — and a
    /// trailing developer message is not one, so the entry is written before the tail and the next
    /// request can read it. A tail appended inside the eligible message would be inside every write.
    TrailingDeveloper,
    /// Appended to the final message: a trailing text part when its content is a list, otherwise
    /// after a blank line. For vendors with no established mid-conversation system or developer
    /// message, where a new user message would read as the person interrupting the tool loop.
    /// Inception accepted a trailing `system` and a trailing `user` message on 2026-11-10 with
    /// `mercury-3`, and neither read measurably more from cache than this, so it stays here.
    Appended,
    /// The fallback if a Responses path refuses a trailing developer message: explicit-only caching
    /// (`prompt_cache_options`), every tool output as an `input_text` list, breakpoints at the head,
    /// before the last answer and before the tail, and the tail appended as a trailing part.
    AppendedExplicit,
}

/// How one path lays a request out for the provider's prompt cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachePath {
    /// Where the leading system messages go.
    pub system_carrier: SystemCarrier,
    /// Where the tail goes.
    pub tail_carrier: TailCarrier,
    /// Whether the system prompt's part carries an explicit breakpoint when caching is asked for.
    pub system_breakpoint: bool,
    /// Whether a managed request's head carries an explicit breakpoint when caching is asked for.
    pub head_breakpoint: bool,
    /// Whether the request's `prompt_cache_key` is sent when caching is asked for.
    pub cache_key: bool,
    /// Whether that key is also sent as the `session-id` header, under the same conditions.
    ///
    /// The `ChatGPT` backend routes a request to its cache by this header and not by the body's
    /// key: measured on 2026-11-10 with `gpt-6.1-sol`, a turn's later steps read nothing without it
    /// and read the previous step with it. The public API documents no such header, so it goes to
    /// the subscription endpoint alone.
    pub session_header: bool,
}

/// The adapter's settings.
///
/// `Debug` is implemented by hand so the API key cannot leak into a log line; this
/// is the type that reaches `tracing` output, so it is the place to enforce that.
#[derive(Clone)]
pub struct OpenAiConfig {
    vendor: Vendor,
    /// Optional provider instance label used in HTTP status errors (falls back to `vendor.as_str()`).
    provider_label: Option<String>,
    model: String,
    api_key: String,
    base_url: String,
    /// The output budget a request that names none asks for; `None` is the model's ceiling
    /// (or omitted on the wire for [`Vendor::Compatible`]).
    max_tokens: Option<u32>,
    /// Configured reasoning effort; `None` omits `reasoning_effort` for [`Vendor::Compatible`].
    reasoning_effort: Option<ReasoningEffort>,
    temperature: Option<f32>,
    response_limits: Option<nanus_ports::ResponseLimits>,
    /// How long a connection and a silence may last; see [`nanus_ports::HttpTimeouts`].
    timeouts: nanus_ports::HttpTimeouts,
    /// Which HTTP transport version outbound requests use.
    http_version: nanus_ports::HttpVersion,
    /// Optional DER-encoded root certificates for HTTP/3 TLS verification (private CAs / tests).
    http3_root_certificates: Vec<Vec<u8>>,
    /// Optional DNS override for HTTP/3 connections (host, socket address).
    http3_resolve: Option<(String, std::net::SocketAddr)>,
    function_strictness: Option<bool>,
    stateless_responses: bool,
    instruction_revisions: bool,
    protocol: Protocol,
    protocol_preference: ProtocolPreference,
    /// Whether chat-completions requests send `stream_options: { "include_usage": true }`.
    stream_usage: bool,
    /// Validated static non-credential HTTP headers for [`Vendor::Compatible`].
    extra_headers: Vec<(String, String)>,
    /// The `ChatGPT` account a subscription request names in its own header.
    ///
    /// `None` for the API, which names the account by its key alone. The id is not a secret: it is
    /// an opaque account name the backend wants on every subscription request.
    account_id: Option<String>,
}

impl core::fmt::Debug for OpenAiConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let header_names: Vec<&str> = self
            .extra_headers
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        f.debug_struct("OpenAiConfig")
            .field("vendor", &self.vendor)
            .field("provider_label", &self.provider_label)
            .field("model", &self.model)
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("max_tokens", &self.max_tokens)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("temperature", &self.temperature)
            .field("response_limits", &self.response_limits)
            .field("timeouts", &self.timeouts)
            .field("http_version", &self.http_version)
            .field(
                "http3_root_certificates",
                &self.http3_root_certificates.len(),
            )
            .field("http3_resolve", &self.http3_resolve)
            .field("function_strictness", &self.function_strictness)
            .field("stateless_responses", &self.stateless_responses)
            .field("instruction_revisions", &self.instruction_revisions)
            .field("protocol", &self.protocol)
            .field("protocol_preference", &self.protocol_preference)
            .field("stream_usage", &self.stream_usage)
            .field("extra_headers", &header_names)
            .field("account_id", &self.account_id)
            .finish()
    }
}

impl OpenAiConfig {
    /// Selects bounded original-item replay on the exact public Responses API.
    /// Disabled by default. Construction/requests refuse incompatible endpoints or missing limits.
    pub const fn set_stateless_responses(&mut self, enabled: bool) {
        self.stateless_responses = enabled;
    }

    /// Whether dispatch uses bounded original-item replay and source/fitting receipts.
    #[must_use]
    pub const fn stateless_responses(&self) -> bool {
        self.stateless_responses
    }

    /// Allows trusted leading-System changes at new user turns in stateless Responses.
    /// Disabled by default. Requires stateless mode and revision-aware history from its start;
    /// legacy receipts are never upgraded or rewritten. No model output can enable this policy.
    pub const fn set_instruction_revisions(&mut self, enabled: bool) {
        self.instruction_revisions = enabled;
    }

    /// Whether original response receipts retain bounded historical instruction snapshots.
    #[must_use]
    pub const fn instruction_revisions(&self) -> bool {
        self.instruction_revisions
    }

    /// Selects an explicit function-schema policy; absence retains the provider default.
    /// No parameters are rewritten. Strict schemas are checked before estimation or HTTP.
    pub fn set_function_strictness(&mut self, strict: Option<bool>) {
        self.function_strictness = strict;
    }

    /// Explicit strict/non-strict policy, or the stock omitted field.
    #[must_use]
    pub const fn function_strictness(&self) -> Option<bool> {
        self.function_strictness
    }

    /// Chooses how long a connection and a silence in a response may last.
    ///
    /// Read when the adapter is built, because the waits are the HTTP client's.
    pub const fn set_timeouts(&mut self, timeouts: nanus_ports::HttpTimeouts) {
        self.timeouts = timeouts;
    }
    /// The waits a request is bounded by: [`nanus_ports::HttpTimeouts::default`] unless chosen.
    #[must_use]
    pub const fn timeouts(&self) -> nanus_ports::HttpTimeouts {
        self.timeouts
    }

    /// Selects the HTTP transport version policy (`auto`, `http3`, or `http3_only`).
    pub const fn set_http_version(&mut self, version: nanus_ports::HttpVersion) {
        self.http_version = version;
    }

    /// The HTTP transport version policy: [`nanus_ports::HttpVersion::Auto`] unless chosen.
    #[must_use]
    pub const fn http_version(&self) -> nanus_ports::HttpVersion {
        self.http_version
    }

    /// Configures custom DER-encoded root certificates for HTTP/3 TLS verification.
    pub fn set_http3_root_certificates(&mut self, certs_der: Vec<Vec<u8>>) {
        self.http3_root_certificates = certs_der;
    }

    /// Custom DER-encoded root certificates for HTTP/3, if any.
    #[must_use]
    pub fn http3_root_certificates(&self) -> &[Vec<u8>] {
        &self.http3_root_certificates
    }

    /// Overrides DNS resolution for HTTP/3 connections to `host`.
    pub fn set_http3_resolve(&mut self, host: impl Into<String>, addr: std::net::SocketAddr) {
        self.http3_resolve = Some((host.into(), addr));
    }

    /// Configured HTTP/3 DNS override, if any.
    #[must_use]
    pub fn http3_resolve(&self) -> Option<(&str, std::net::SocketAddr)> {
        self.http3_resolve
            .as_ref()
            .map(|(host, addr)| (host.as_str(), *addr))
    }

    /// Selects generic transport/decoder budgets before any request is dispatched.
    pub fn set_response_limits(&mut self, limits: nanus_ports::ResponseLimits) {
        self.response_limits = Some(limits);
    }
    /// Absent limits preserve the stock provider behavior.
    #[must_use]
    pub const fn response_limits(&self) -> Option<nanus_ports::ResponseLimits> {
        self.response_limits
    }

    /// Builds a configuration for `model` at the vendor's default endpoint.
    #[must_use]
    pub fn new(vendor: Vendor, model: impl Into<String>, api_key: impl Into<String>) -> Self {
        let mut config = Self {
            vendor,
            provider_label: None,
            model: model.into(),
            api_key: api_key.into(),
            base_url: vendor.default_base_url().to_owned(),
            // Inception's ceiling is a fact about the model, and an unset budget is resolved per
            // request so a switch follows it. Compatible endpoints omit `max_tokens` when unset.
            max_tokens: (!matches!(vendor, Vendor::Inception | Vendor::Compatible))
                .then_some(vendor.max_output_tokens()),
            reasoning_effort: (vendor != Vendor::Compatible).then_some(ReasoningEffort::Medium),
            temperature: None,
            response_limits: None,
            timeouts: nanus_ports::HttpTimeouts::default(),
            http_version: nanus_ports::HttpVersion::default(),
            http3_root_certificates: Vec::new(),
            http3_resolve: None,
            function_strictness: None,
            stateless_responses: false,
            instruction_revisions: false,
            protocol: Protocol::ChatCompletions,
            protocol_preference: ProtocolPreference::Automatic,
            stream_usage: true,
            extra_headers: Vec::new(),
            account_id: None,
        };
        if vendor != Vendor::Compatible {
            config.reasoning_effort = Some(crate::zai::default_effort(&config));
        }
        config
    }

    /// Sets the provider instance label used in HTTP status error messages.
    ///
    /// # Errors
    ///
    /// Returns [`OpenAiError::InvalidConfig`] when `label` is empty, padded with whitespace, or
    /// contains control characters.
    pub fn set_provider_label(&mut self, label: impl Into<String>) -> Result<(), OpenAiError> {
        let label = label.into();
        if label.is_empty() || label != label.trim() || label.chars().any(char::is_control) {
            return Err(OpenAiError::invalid_config(
                "provider_label",
                "must be non-empty, trimmed, and contain no control characters",
            ));
        }
        self.provider_label = Some(label);
        Ok(())
    }

    /// Returns the provider label used in HTTP status error messages.
    #[must_use]
    pub fn provider_label(&self) -> &str {
        self.provider_label
            .as_deref()
            .unwrap_or_else(|| self.vendor.as_str())
    }

    /// Returns the provider label as a [`std::borrow::Cow`], borrowing built-in vendor names
    /// without allocating.
    #[must_use]
    pub(crate) fn provider_label_cow(&self) -> std::borrow::Cow<'static, str> {
        self.provider_label.as_ref().map_or_else(
            || std::borrow::Cow::Borrowed(self.vendor.as_str()),
            |label| std::borrow::Cow::Owned(label.clone()),
        )
    }

    /// Controls whether streaming chat-completions requests send `stream_options.include_usage`.
    pub const fn set_stream_usage(&mut self, enabled: bool) {
        self.stream_usage = enabled;
    }

    /// Returns whether streaming chat-completions requests send `stream_options.include_usage`.
    #[must_use]
    pub const fn stream_usage(&self) -> bool {
        self.stream_usage
    }

    /// Installs validated static non-credential HTTP headers for [`Vendor::Compatible`].
    ///
    /// # Errors
    ///
    /// Returns [`OpenAiError::InvalidConfig`] when the vendor is not [`Vendor::Compatible`] (for
    /// non-empty headers), when the count or byte bounds are exceeded, when a name or value is
    /// not valid HTTP header syntax, when duplicate names collide case-insensitively, or when a
    /// forbidden authentication or transport-owned header is named.
    pub fn set_extra_headers(
        &mut self,
        headers: impl IntoIterator<Item = (String, String)>,
    ) -> Result<(), OpenAiError> {
        let collected: Vec<(String, String)> = headers.into_iter().collect();
        if !collected.is_empty() && self.vendor != Vendor::Compatible {
            return Err(OpenAiError::invalid_config(
                "headers",
                "custom HTTP headers are supported only for openai-chat-completions",
            ));
        }
        validate_extra_headers(&collected)?;
        self.extra_headers = collected;
        Ok(())
    }

    /// Returns the validated custom HTTP headers attached to each request.
    #[must_use]
    pub fn extra_headers(&self) -> &[(String, String)] {
        &self.extra_headers
    }

    /// Returns the request shape this configuration speaks.
    #[must_use]
    pub const fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Returns the selected request shape without validating endpoint compatibility.
    /// Use `resolve_protocol` before dispatch or estimation.
    ///
    /// The configured shape is the endpoint's own, and an endpoint that serves only the Responses
    /// API stays on it. On the other shape, `OpenAI`'s own models from the `gpt-5.6` generation on
    /// are sent to `responses` instead, per request rather than per adapter, so a switch between
    /// a newer and an older model changes the wire with it. z.ai and Inception have no Responses
    /// API.
    #[must_use]
    pub fn protocol_for(&self, model: &str) -> Protocol {
        if let ProtocolPreference::Exact(protocol) = self.protocol_preference {
            return protocol;
        }
        if self.vendor == Vendor::OpenAi && Protocol::responses_first(model) {
            Protocol::Responses
        } else {
            self.protocol
        }
    }

    /// The caller's policy; absent configuration retains stock automatic routing.
    #[must_use]
    pub const fn protocol_preference(&self) -> ProtocolPreference {
        self.protocol_preference
    }

    /// Installs a policy without changing the fallback protocol or endpoint.
    /// # Errors
    /// Refuses exact Responses for z.ai and exact Chat for the subscription endpoint.
    /// A rejected policy leaves the configuration unchanged.
    pub fn set_protocol_preference(
        &mut self,
        preference: ProtocolPreference,
    ) -> nanus_ports::LlmResult<()> {
        self.check_protocol_preference(preference)?;
        self.protocol_preference = preference;
        Ok(())
    }

    /// Resolves the actual wire and rechecks it against the current vendor/endpoint.
    ///
    /// # Errors
    ///
    /// Refuses an incompatible exact policy, including after an endpoint edit, and refuses a
    /// Responses wire for a vendor that serves only chat completions — whether it came from the
    /// exact preference or from the fallback set by [`Self::set_protocol`].
    pub fn resolve_protocol(&self, model: &str) -> nanus_ports::LlmResult<Protocol> {
        self.check_protocol_preference(self.protocol_preference)?;
        let protocol = self.protocol_for(model);
        if protocol == Protocol::Responses
            && matches!(
                self.vendor,
                Vendor::Zai | Vendor::Inception | Vendor::Compatible
            )
        {
            return Err(nanus_ports::LlmError::Unsupported {
                feature: format!("{} has no Responses API", self.vendor),
            });
        }
        Ok(protocol)
    }

    fn check_protocol_preference(
        &self,
        preference: ProtocolPreference,
    ) -> nanus_ports::LlmResult<()> {
        let refused = match preference {
            // z.ai, Inception, and generic compatible endpoints serve chat completions only, so an
            // exact Responses request is refused rather than sent to an endpoint that rejects it.
            ProtocolPreference::Exact(Protocol::Responses)
                if matches!(
                    self.vendor,
                    Vendor::Zai | Vendor::Inception | Vendor::Compatible
                ) =>
            {
                true
            }
            ProtocolPreference::Exact(Protocol::ChatCompletions)
                if self.base_url.trim_end_matches('/') == OPENAI_SUBSCRIPTION_BASE_URL =>
            {
                true
            }
            _ => false,
        };
        if refused {
            return Err(nanus_ports::LlmError::Unsupported {
                feature: "exact protocol is unsupported by the configured vendor/endpoint".into(),
            });
        }
        Ok(())
    }

    /// Whether the encoded Responses request can carry an output ceiling.
    /// Automatic preserves the legacy plan hint; exact policy follows the actual endpoint.
    #[must_use]
    pub fn sends_output_ceiling(&self) -> bool {
        match self.protocol_preference {
            ProtocolPreference::Automatic => self.protocol != Protocol::Responses,
            ProtocolPreference::Exact(_) => {
                self.base_url.trim_end_matches('/') != OPENAI_SUBSCRIPTION_BASE_URL
            }
        }
    }

    /// How a request on `protocol` is laid out for the provider's prompt cache.
    ///
    /// Every Responses path at `OpenAI` sends its system prompt as a leading developer message and
    /// its tail as a trailing one; the explicit breakpoints are sent only to the API endpoint,
    /// the one whose acceptance of them the live cases check. Chat completions keeps its system
    /// messages; `OpenAI`'s own endpoint takes the trailing developer tail, while a gateway or local
    /// server configured as `OpenAI` — like the other vendors, which have no established developer
    /// role mid-conversation — takes it appended to the final message.
    ///
    /// The cache key goes to `OpenAI`'s own endpoints, the API and the subscription alike: a plan
    /// changes who pays, not how a session's requests are routed to its cache. A gateway configured
    /// as `OpenAI` and the other vendors are sent none, since they document no such field. The
    /// subscription's Responses path also sends the key as its `session-id` header, which is what
    /// that backend's cache routing follows; see [`CachePath::session_header`].
    #[must_use]
    pub fn cache_path(&self, protocol: Protocol) -> CachePath {
        let base = self.base_url.trim_end_matches('/');
        let api = base == OPENAI_BASE_URL;
        let subscription = base == OPENAI_SUBSCRIPTION_BASE_URL;
        match (self.vendor, protocol) {
            (Vendor::OpenAi, Protocol::Responses) => CachePath {
                system_carrier: SystemCarrier::Developer,
                tail_carrier: TailCarrier::TrailingDeveloper,
                system_breakpoint: api,
                head_breakpoint: api,
                cache_key: api || subscription,
                session_header: subscription,
            },
            (Vendor::OpenAi, Protocol::ChatCompletions) => CachePath {
                system_carrier: SystemCarrier::System,
                tail_carrier: if api {
                    TailCarrier::TrailingDeveloper
                } else {
                    TailCarrier::Appended
                },
                system_breakpoint: false,
                head_breakpoint: false,
                cache_key: api,
                session_header: false,
            },
            (Vendor::Zai | Vendor::Inception | Vendor::Compatible, Protocol::Responses) => {
                CachePath {
                    system_carrier: SystemCarrier::Instructions,
                    tail_carrier: TailCarrier::TrailingDeveloper,
                    system_breakpoint: false,
                    head_breakpoint: false,
                    cache_key: false,
                    session_header: false,
                }
            }
            (Vendor::Zai | Vendor::Inception | Vendor::Compatible, Protocol::ChatCompletions) => {
                CachePath {
                    system_carrier: SystemCarrier::System,
                    tail_carrier: TailCarrier::Appended,
                    system_breakpoint: false,
                    head_breakpoint: false,
                    cache_key: false,
                    session_header: false,
                }
            }
        }
    }

    /// Whether this exact base URL has recorded Responses capability evidence.
    pub fn has_verified_responses_endpoint(&self) -> bool {
        self.vendor == Vendor::OpenAi
            && matches!(
                self.base_url.trim_end_matches('/'),
                OPENAI_BASE_URL | OPENAI_SUBSCRIPTION_BASE_URL
            )
    }

    /// Sets the stock fallback/plan protocol. Exact preference, if present, still wins.
    /// This preserves historical automatic routing; use `set_protocol_preference` for an exact wire.
    pub fn set_protocol(&mut self, protocol: Protocol) {
        self.protocol = protocol;
    }

    /// Returns the `ChatGPT` account a subscription request names, when there is one.
    #[must_use]
    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    /// Records the `ChatGPT` account a subscription request names.
    pub fn set_account_id(&mut self, account_id: impl Into<String>) {
        self.account_id = Some(account_id.into());
    }

    /// Builds a configuration pointing at a different endpoint.
    ///
    /// This is what a *plan* is: z.ai's coding plan is the same protocol and the
    /// same key at a different host, so choosing a plan is choosing a base URL.
    #[must_use]
    pub fn with_base_url(
        vendor: Vendor,
        model: impl Into<String>,
        api_key: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        let mut config = Self::new(vendor, model, api_key);
        config.base_url = base_url.into();
        if vendor != Vendor::Compatible {
            config.reasoning_effort = Some(crate::zai::default_effort(&config));
        }
        config
    }

    /// Builds a configuration for `model`, reading the key from the environment.
    ///
    /// # Errors
    ///
    /// Returns [`OpenAiError::MissingCredential`] when the vendor's variable is
    /// unset or empty.
    pub fn from_env(vendor: Vendor, model: impl Into<String>) -> Result<Self, OpenAiError> {
        let key = std::env::var(vendor.env_var()).unwrap_or_default();
        let config = Self::new(vendor, model, key);
        Self::validate(&config)?;
        Ok(config)
    }

    /// Checks that the configuration can issue a request.
    ///
    /// # Errors
    ///
    /// Returns [`OpenAiError::MissingCredential`] for an empty key, and
    /// [`OpenAiError::InvalidConfig`] for an empty model or base URL.
    pub fn validate(config: &Self) -> Result<(), OpenAiError> {
        if config.model.trim().is_empty() {
            return Err(OpenAiError::invalid_config("model", "must not be empty"));
        }
        if !valid_base_url(&config.base_url) {
            return Err(OpenAiError::invalid_config(
                "base_url",
                "must be an absolute http:// or https:// URL with a non-empty host",
            ));
        }
        if config.vendor != Vendor::Compatible && config.api_key.trim().is_empty() {
            return Err(OpenAiError::missing_credential(config.vendor));
        }
        if !config.extra_headers.is_empty() && config.vendor != Vendor::Compatible {
            return Err(OpenAiError::invalid_config(
                "headers",
                "custom HTTP headers are supported only for openai-chat-completions",
            ));
        }
        validate_extra_headers(&config.extra_headers)?;
        Ok(())
    }

    /// Returns the vendor.
    #[must_use]
    pub const fn vendor(&self) -> Vendor {
        self.vendor
    }

    /// Returns the model id.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns the API key.
    #[must_use]
    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    /// Returns the base URL.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Returns the requested maximum output tokens for the configured model, before the
    /// provider's ceiling is applied.
    #[must_use]
    pub fn max_tokens(&self) -> u32 {
        self.max_tokens_for(&self.model)
    }

    /// Returns the requested maximum output tokens for `model`, before the ceiling is applied.
    ///
    /// The configured budget when one is set, and otherwise `model`'s own ceiling. Read per
    /// request, because a runner switches models by naming another id without rebuilding the
    /// adapter, and the ceiling is a fact about the model being asked.
    #[must_use]
    pub fn max_tokens_for(&self, model: &str) -> u32 {
        self.max_tokens
            .unwrap_or_else(|| self.output_ceiling(model))
    }

    /// Returns the most output tokens `model` may be asked for on this endpoint and wire.
    ///
    /// The exact model's documented ceiling where this endpoint has evidence for it, and
    /// otherwise the vendor's [`Vendor::max_output_tokens`]: a proxy, a plan without API
    /// evidence, or an unknown id inherits nothing.
    #[must_use]
    pub fn output_ceiling(&self, model: &str) -> u32 {
        self.capabilities(model)
            .max_output_tokens
            .unwrap_or_else(|| self.vendor.max_output_tokens())
    }

    /// Returns the maximum output tokens a request to the configured model may ask for.
    ///
    /// The provider refuses a request above its ceiling rather than truncating the
    /// answer, so the budget sent is the smaller of what was configured and what
    /// the provider permits — and a caller that wants to *report* the difference
    /// asks this rather than repeating the rule.
    #[must_use]
    pub fn effective_max_tokens(&self) -> u32 {
        self.effective_max_tokens_for(&self.model)
    }

    /// Returns the maximum output tokens a request to `model` may ask for.
    #[must_use]
    pub fn effective_max_tokens_for(&self, model: &str) -> u32 {
        self.max_tokens_for(model).min(self.output_ceiling(model))
    }

    /// Returns the output budget to place on the wire for `model`, or `None` when omitted.
    ///
    /// Built-in vendors always send their effective output ceiling; [`Vendor::Compatible`] sends
    /// `max_tokens` only when explicitly configured and omits the field otherwise.
    #[must_use]
    pub fn wire_max_tokens_for(&self, model: &str) -> Option<u32> {
        if self.vendor == Vendor::Compatible {
            self.max_tokens
        } else {
            Some(self.effective_max_tokens_for(model))
        }
    }

    /// Returns the documented limits and image support for `model` on this endpoint and wire.
    ///
    /// Evidence belongs to an exact model on a known endpoint: z.ai's API models, Inception's
    /// chat models, and `OpenAI`'s image-profiled models on the Responses endpoints. Chat and
    /// proxies inherit nothing. A model's window and ceilings are the model's, though: `OpenAI`'s
    /// offered ids declare the same limits on chat, on Responses, and on either plan, so a budget
    /// is the same whichever way the access is paid for. Only image and tool evidence stays with
    /// the wire it was recorded on.
    #[must_use]
    pub fn capabilities(&self, model: &str) -> nanus_ports::ModelCapabilities {
        match self.vendor {
            Vendor::Zai => crate::zai::capabilities(self, model),
            Vendor::Inception => crate::inception::capabilities(self, model),
            Vendor::Compatible => nanus_ports::ModelCapabilities::default(),
            Vendor::OpenAi => {
                let official = matches!(
                    self.base_url.trim_end_matches('/'),
                    OPENAI_BASE_URL | OPENAI_SUBSCRIPTION_BASE_URL
                );
                if !official || !Vendor::OpenAi.models().contains(&model) {
                    return nanus_ports::ModelCapabilities::default();
                }
                // A profile says how an image would be priced; only a live run says the model
                // reads one. A model with a candidate profile and no run stays Unknown.
                let profile = if matches!(self.resolve_protocol(model), Ok(Protocol::Responses))
                    && has_live_image_evidence(model)
                {
                    nanus_ports::capabilities::ImageProfile::for_openai_model(model)
                } else {
                    None
                };
                let image_input = if profile.is_some() {
                    nanus_ports::ImageInputSupport::Supported
                } else {
                    nanus_ports::ImageInputSupport::Unknown
                };
                nanus_ports::ModelCapabilities {
                    image_input,
                    image_profile: profile,
                    context_window_tokens: Some(1_050_000),
                    max_input_tokens: Some(if model == "gpt-6-astra" {
                        1_050_000
                    } else {
                        922_000
                    }),
                    max_output_tokens: Some(128_000),
                }
            }
        }
    }

    /// Returns the configured reasoning effort, defaulting to `Medium` when absent.
    #[must_use]
    pub const fn reasoning_effort(&self) -> ReasoningEffort {
        match self.reasoning_effort {
            Some(effort) => effort,
            None => ReasoningEffort::Medium,
        }
    }

    /// Returns the explicitly configured reasoning effort, or `None` when unset.
    #[must_use]
    pub const fn configured_reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort
    }

    /// Clears the configured reasoning effort so [`Vendor::Compatible`] omits it on the wire.
    pub const fn clear_reasoning_effort(&mut self) {
        self.reasoning_effort = None;
    }

    /// Returns the configured sampling temperature, if any.
    #[must_use]
    pub const fn temperature(&self) -> Option<f32> {
        self.temperature
    }

    /// Sets the maximum output tokens.
    ///
    /// # Errors
    ///
    /// Returns [`OpenAiError::InvalidConfig`] when `max_tokens` is zero.
    pub fn set_max_tokens(&mut self, max_tokens: u32) -> Result<(), OpenAiError> {
        if max_tokens == 0 {
            return Err(OpenAiError::invalid_config(
                "max_tokens",
                "must be greater than zero",
            ));
        }
        self.max_tokens = Some(max_tokens);
        Ok(())
    }

    /// Makes a request that names no budget ask for its model's own ceiling.
    ///
    /// Undoes [`set_max_tokens`](Self::set_max_tokens) and the library default alike. The
    /// ceiling is resolved per request, so it follows a model switch.
    pub const fn use_model_output_ceiling(&mut self) {
        self.max_tokens = None;
    }

    /// Sets the reasoning effort.
    pub const fn set_reasoning_effort(&mut self, effort: ReasoningEffort) {
        self.reasoning_effort = Some(effort);
    }

    /// Sets the sampling temperature.
    ///
    /// # Errors
    ///
    /// Returns [`OpenAiError::InvalidConfig`] when `temperature` is negative or not
    /// finite.
    pub fn set_temperature(&mut self, temperature: f32) -> Result<(), OpenAiError> {
        if !temperature.is_finite() || temperature < 0.0 {
            return Err(OpenAiError::invalid_config(
                "temperature",
                "must be finite and non-negative",
            ));
        }
        self.temperature = Some(temperature);
        Ok(())
    }

    /// Sets the base URL.
    ///
    /// # Errors
    ///
    /// Returns [`OpenAiError::InvalidConfig`] when `base_url` is not an absolute `http://` or
    /// `https://` URL with a non-empty host, no embedded credentials, and no query or fragment.
    pub fn set_base_url(&mut self, base_url: impl Into<String>) -> Result<(), OpenAiError> {
        let base_url = base_url.into();
        if !valid_base_url(&base_url) {
            return Err(OpenAiError::invalid_config(
                "base_url",
                "must be an absolute http:// or https:// URL with a non-empty host, \
                 no credentials, and no query or fragment",
            ));
        }
        self.base_url = base_url;
        Ok(())
    }
}

/// Parses `base_url` as an absolute `http://` or `https://` URL with a non-empty host, no
/// embedded userinfo, no backslashes, and no whitespace or control characters.
fn parse_base_url(base_url: &str) -> Option<reqwest::Url> {
    if base_url.is_empty()
        || base_url != base_url.trim()
        || base_url
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
    {
        return None;
    }
    let rest = base_url
        .strip_prefix("http://")
        .or_else(|| base_url.strip_prefix("https://"))?;
    // WHATWG URL parsing normalizes extra leading slashes (`http:///v1` -> `http://v1/`), so
    // reject an empty authority before delegating to `Url::parse`.
    if rest.starts_with('/') {
        return None;
    }
    let parsed = reqwest::Url::parse(base_url).ok()?;
    (matches!(parsed.scheme(), "http" | "https")
        && parsed.has_host()
        && parsed.username().is_empty()
        && parsed.password().is_none())
    .then_some(parsed)
}

/// Returns `true` when `base_url` is an absolute `http://` or `https://` URL with a non-empty
/// host, no embedded userinfo, no query or fragment, no backslashes, and no whitespace or
/// control characters.
#[must_use]
pub fn valid_base_url(base_url: &str) -> bool {
    parse_base_url(base_url)
        .is_some_and(|parsed| parsed.query().is_none() && parsed.fragment().is_none())
}

/// Returns `true` when `base_url` is an absolute `http://` or `https://` URL accepted by
/// [`crate::OpenAiLlm::new`] for built-in vendors (same authority/credential rules as
/// [`valid_base_url`], while keeping query-bearing gateway URLs constructible for evidence checks).
#[must_use]
pub fn valid_builtin_base_url(base_url: &str) -> bool {
    parse_base_url(base_url).is_some_and(|parsed| parsed.fragment().is_none())
}

/// Returns `true` when `name` names an authentication or transport-owned HTTP header that custom
/// provider configurations must not override.
#[must_use]
pub fn is_forbidden_extra_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "host"
            | "content-type"
            | "content-length"
            | "accept"
            | "accept-encoding"
            | "content-encoding"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "proxy-connection"
            | "upgrade"
            | "te"
            | "expect"
            | "trailer"
            | "chatgpt-account-id"
            | "session-id"
    )
}

/// Validates custom HTTP headers against count, size, HTTP syntax, uniqueness, and forbidden-name
/// rules.
///
/// # Errors
///
/// Returns [`OpenAiError::InvalidConfig`] when any rule is violated. Header values are never
/// included in the returned error.
pub fn validate_extra_headers(headers: &[(String, String)]) -> Result<(), OpenAiError> {
    if headers.len() > MAX_EXTRA_HEADERS {
        return Err(OpenAiError::invalid_config(
            "headers",
            "at most 16 custom HTTP headers are allowed",
        ));
    }
    let mut seen = BTreeSet::new();
    for (name, value) in headers {
        if name.is_empty()
            || name.len() > MAX_HEADER_NAME_BYTES
            || reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err()
        {
            return Err(OpenAiError::invalid_config(
                "headers",
                "header name must be 1..=128 bytes of valid HTTP header syntax",
            ));
        }
        if is_forbidden_extra_header(name) {
            return Err(OpenAiError::invalid_config(
                "headers",
                "authentication and transport-owned HTTP headers cannot be set in headers",
            ));
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(OpenAiError::invalid_config(
                "headers",
                "duplicate custom HTTP header names (case-insensitive) are not allowed",
            ));
        }
        if value.len() > MAX_HEADER_VALUE_BYTES
            || !value
                .bytes()
                .all(|byte| byte == b'\t' || (0x20..=0x7e).contains(&byte))
            || reqwest::header::HeaderValue::from_str(value).is_err()
        {
            return Err(OpenAiError::invalid_config(
                "headers",
                "header value must be at most 1024 bytes of visible ASCII or tab characters",
            ));
        }
    }
    Ok(())
}

/// The spelling of a neutral effort on the wire.
///
/// `OpenAI` and z.ai name reasoning depth with the same seven words — `none`, `minimal`, `low`,
/// `medium`, `high`, `xhigh`, `max` — so the neutral step travels as written. They differ in how
/// they express *thinking off*: `OpenAI` just sends `none`, while z.ai needs the thinking switch on
/// as well, which [`crate::wire`] writes for it. Inception names its own four-step scale instead,
/// so it has [`crate::inception::effort_spelling`] rather than this one.
#[must_use]
pub const fn effort_spelling(effort: ReasoningEffort) -> &'static str {
    effort.as_str()
}

/// The `OpenAI` models whose image input passed a live run, on both official endpoints: the rows
/// of `docs/vision-evidence.md`.
///
/// `gpt-6.3-astra`, `gpt-6.2-astra`, `gpt-6.2-sol` and `gpt-6.1-terra` have candidate profiles
/// and no run, so they are not here. Adding one is the promotion, and it follows a pass of that
/// model's test in `nanus-bundle/tests/live_vision.rs` on each endpoint.
fn has_live_image_evidence(model: &str) -> bool {
    matches!(
        model,
        "gpt-6-astra"
            | "gpt-6.1-sol"
            | "gpt-6-luna"
            | "gpt-5.6-sol"
            | "gpt-5.6-terra"
            | "gpt-5.6-luna"
    )
}

/// The effort steps `OpenAI`'s `gpt-5.6` family, `gpt-6.1-terra` and `gpt-6-luna` take:
/// `none` through `max`.
const OPENAI_FULL: &[ReasoningEffort] = &[
    ReasoningEffort::None,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::XHigh,
    ReasoningEffort::Max,
];

/// The steps a model takes that has no `none`: the `gpt-6` Astra and Sol variants.
const OPENAI_NO_NONE: &[ReasoningEffort] = &[
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::XHigh,
    ReasoningEffort::Max,
];

/// The steps `gpt-5.3-codex` takes: no `none` and no `max`.
const OPENAI_CODEX: &[ReasoningEffort] = &[
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::XHigh,
];

/// The steps the previous-generation models take: `minimal` through `high`.
const OPENAI_LEGACY: &[ReasoningEffort] = &[
    ReasoningEffort::Minimal,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
];

/// The documented effort steps for one `OpenAI` model.
///
/// Read from each model's own page rather than guessed: the family splits between four and six
/// steps, and a model the table does not know falls back to the previous generation's four, which
/// every reasoning model accepts.
#[must_use]
pub fn openai_effort_levels(model: &str) -> &'static [ReasoningEffort] {
    match model {
        "gpt-6.3-astra" | "gpt-6.2-astra" | "gpt-6-astra" | "gpt-6.2-sol" | "gpt-6.1-sol" => {
            OPENAI_NO_NONE
        }
        "gpt-6.1-terra" | "gpt-6-luna" | "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" => {
            OPENAI_FULL
        }
        "gpt-5.3-codex" => OPENAI_CODEX,
        _ => OPENAI_LEGACY,
    }
}

/// The documented effort steps for one z.ai model.
///
/// GLM-5.4 and the GLM-5.3 family can no longer turn thinking off — sending a disabled switch is
/// an error — so their list starts at `low`; GLM-5.2 keeps the whole scale, `none` included.
#[must_use]
pub fn zai_effort_levels(model: &str) -> &'static [ReasoningEffort] {
    match model {
        "glm-5.2" => OPENAI_FULL,
        _ => ZAI_FORCED,
    }
}

/// The steps a z.ai model that cannot disable thinking takes.
const ZAI_FORCED: &[ReasoningEffort] = &[
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::XHigh,
    ReasoningEffort::Max,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vendor_name_round_trips() {
        assert_eq!(Vendor::parse("openai"), Some(Vendor::OpenAi));
        assert_eq!(Vendor::parse("zai"), Some(Vendor::Zai));
        // z.ai is written with a dot in prose; both spellings resolve so a
        // configuration copied from the vendor's own documentation works.
        assert_eq!(Vendor::parse("z.ai"), Some(Vendor::Zai));
        assert_eq!(Vendor::parse("inception"), Some(Vendor::Inception));
        assert_eq!(Vendor::parse("deepseek"), None);
        assert_eq!(Vendor::OpenAi.as_str(), "openai");
        assert_eq!(Vendor::Zai.to_string(), "zai");
        assert_eq!(Vendor::Inception.to_string(), "inception");
    }

    /// Each vendor's endpoint and credential are its own, so a configuration cannot
    /// send an `OpenAI` key to z.ai by accident.
    #[test]
    fn each_vendor_has_its_own_host_and_variable() {
        assert_eq!(Vendor::OpenAi.default_base_url(), OPENAI_BASE_URL);
        assert_eq!(Vendor::OpenAi.env_var(), "OPENAI_API_KEY");
        assert_eq!(Vendor::Zai.default_base_url(), ZAI_BASE_URL);
        assert_eq!(Vendor::Zai.env_var(), "ZAI_API_KEY");
        assert_eq!(Vendor::Inception.default_base_url(), INCEPTION_BASE_URL);
        assert_eq!(Vendor::Inception.env_var(), "INCEPTION_API_KEY");
        // The coding plan is a host, not a different provider.
        assert_eq!(ZAI_CODING_BASE_URL, "https://api.z.ai/api/coding/paas/v4");
        assert_ne!(ZAI_BASE_URL, ZAI_CODING_BASE_URL);
        assert_eq!(INCEPTION_BASE_URL, "https://api.inceptionlabs.ai/v1");
    }

    /// The Responses API is the first wire from the `gpt-5.6` generation on, read from the id's
    /// version so a future model is covered, and not for an id the table cannot read.
    #[test]
    fn the_responses_api_is_first_from_gpt_5_6_on() {
        for model in [
            "gpt-5.6-sol",
            "gpt-5.6",
            "gpt-5.10-sol",
            "gpt-6-astra",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.3-astra",
            "gpt-6-luna",
            "gpt-7",
            "gpt-10-pro",
        ] {
            assert!(Protocol::responses_first(model), "{model}");
        }
        for model in [
            "gpt-5",
            "gpt-5-2025-08-07",
            "gpt-5.3-codex",
            "gpt-5.5",
            "gpt-4o",
            "gpt-4.1",
            "o3",
            "chatgpt-4o-latest",
            "gpt-",
            "gpt-turbo",
            "glm-5.3",
            "",
        ] {
            assert!(!Protocol::responses_first(model), "{model}");
        }
    }

    /// The wire is chosen per request: a newer `OpenAI` model is sent to `responses`, an older one
    /// stays on the endpoint's own shape, and z.ai and Inception never leave chat completions.
    #[test]
    fn the_wire_follows_the_model_on_the_api_plan() {
        let openai = OpenAiConfig::new(Vendor::OpenAi, "gpt-5", "key");
        assert_eq!(openai.protocol_for("gpt-6.1-sol"), Protocol::Responses);
        assert_eq!(openai.protocol_for("gpt-5"), Protocol::ChatCompletions);
        let zai = OpenAiConfig::new(Vendor::Zai, "glm-5.3", "key");
        assert_eq!(zai.protocol_for("gpt-6.1-sol"), Protocol::ChatCompletions);
        let inception = OpenAiConfig::new(Vendor::Inception, "mercury-3", "key");
        assert_eq!(
            inception.protocol_for("mercury-3"),
            Protocol::ChatCompletions
        );
        assert_eq!(
            inception.protocol_for("gpt-6.1-sol"),
            Protocol::ChatCompletions
        );
        let mut subscription = OpenAiConfig::new(Vendor::OpenAi, "gpt-5.3-codex", "token");
        subscription.set_protocol(Protocol::Responses);
        assert_eq!(subscription.protocol_for("gpt-5"), Protocol::Responses);
    }

    /// A vendor that serves only chat completions refuses a Responses *fallback* too, not just
    /// an exact preference: `set_protocol` is public, and a library host can call it directly.
    #[test]
    fn a_chat_only_vendor_refuses_a_responses_fallback() {
        for (vendor, model) in [(Vendor::Zai, "glm-5.3"), (Vendor::Inception, "mercury-3")] {
            let mut config = OpenAiConfig::new(vendor, model, "key");
            config.set_protocol(Protocol::Responses);
            // The fallback is still what the unvalidated accessor reports; `resolve_protocol` is
            // the checkpoint every dispatch and capability query goes through.
            assert_eq!(config.protocol_for(model), Protocol::Responses);
            assert!(config.resolve_protocol(model).is_err(), "{vendor}");
        }
        let mut subscription = OpenAiConfig::new(Vendor::OpenAi, "gpt-5.3-codex", "token");
        subscription.set_protocol(Protocol::Responses);
        assert!(matches!(
            subscription.resolve_protocol("gpt-5.3-codex"),
            Ok(Protocol::Responses)
        ));
    }

    /// The offered models are the vendor's own, and none of them is another
    /// vendor's.
    #[test]
    fn the_offered_models_belong_to_their_vendor() {
        assert_eq!(
            Vendor::OpenAi.models(),
            [
                "gpt-6.3-astra",
                "gpt-6.2-sol",
                "gpt-6.1-terra",
                "gpt-6-luna",
                "gpt-6.2-astra",
                "gpt-6-astra",
                "gpt-6.1-sol",
                "gpt-5.6-sol",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
            ]
        );
        assert_eq!(
            Vendor::Zai.models(),
            [
                "glm-5.4",
                "glm-5.3-flashx",
                "glm-5.3-flash",
                "glm-5.3",
                "glm-5.2",
            ]
        );
        // Only chat models are offered; the editor, voice and decision models serve other
        // endpoints or arrangements and would be refused if a client selected them here.
        assert_eq!(
            Vendor::Inception.models(),
            ["mercury-3", "mercury-2.5", "mercury-2"]
        );
        for model in Vendor::OpenAi.models() {
            assert!(!model.contains("glm"), "{model}");
            assert!(!model.starts_with("mercury"), "{model}");
        }
        for model in Vendor::Inception.models() {
            assert!(model.starts_with("mercury-"), "{model}");
            assert_ne!(*model, "mercury-edit-2", "an editor is not a chat model");
            assert_ne!(
                *model, "mercury-decide",
                "a decision model is not a chat model"
            );
        }
        // The default is the first, and it stays the general model rather than the
        // coding one: the coding model is reachable by the plan that names it, and by
        // a cycle, without becoming what a configuration that names nothing gets.
        assert_eq!(
            Vendor::OpenAi.models().first().copied(),
            Some("gpt-6.3-astra")
        );
        assert_eq!(Vendor::Zai.models().first().copied(), Some("glm-5.4"));
    }

    /// The budget sent is capped at the provider's documented ceiling, because a
    /// request above it is refused rather than truncated.
    #[test]
    fn the_requested_budget_is_capped_by_the_provider() {
        // A configured 128000: OpenAI's ceiling admits it, and z.ai's fallback does
        // not, so one provider caps and the other does not.
        let mut openai = OpenAiConfig::new(Vendor::OpenAi, "gpt-5", "key");
        assert!(openai.set_max_tokens(128_000).is_ok());
        assert_eq!(openai.max_tokens(), 128_000);
        assert_eq!(openai.effective_max_tokens(), 128_000);

        let mut zai = OpenAiConfig::new(Vendor::Zai, "glm-4.5", "key");
        assert!(zai.set_max_tokens(128_000).is_ok());
        assert_eq!(zai.effective_max_tokens(), 98_304);

        // Above the ceiling, the ceiling is what is sent.
        assert!(openai.set_max_tokens(200_000).is_ok());
        assert_eq!(openai.effective_max_tokens(), 128_000);

        // Below it, the configured value is what is sent.
        assert!(zai.set_max_tokens(4_096).is_ok());
        assert_eq!(zai.effective_max_tokens(), 4_096);
    }

    /// An unset budget asks for the ceiling of the model a request names, and only an exact
    /// model on an endpoint with evidence has one above the vendor's fallback.
    #[test]
    fn an_unset_budget_follows_the_documented_ceiling_of_the_model_asked() {
        let mut zai = OpenAiConfig::new(Vendor::Zai, "glm-5.4", "key");
        assert_eq!(zai.max_tokens(), 98_304);
        zai.use_model_output_ceiling();
        assert_eq!(zai.max_tokens(), 131_072);
        assert_eq!(zai.effective_max_tokens_for("glm-5.3"), 131_072);
        assert_eq!(zai.effective_max_tokens_for("glm-5.2"), 131_072);
        assert_eq!(zai.effective_max_tokens_for("glm-next"), 98_304);
        // The Coding Plan's exact models share the API's limits; a gateway inherits nothing.
        let mut coding =
            OpenAiConfig::with_base_url(Vendor::Zai, "glm-5.4", "key", ZAI_CODING_BASE_URL);
        coding.use_model_output_ceiling();
        assert_eq!(coding.effective_max_tokens(), 131_072);
        assert_eq!(
            coding.capabilities("glm-5.4").context_window_tokens,
            Some(1_000_000)
        );
        assert_eq!(
            coding.capabilities("glm-5.4").image_input,
            nanus_ports::ImageInputSupport::Unknown,
            "the limits are shared, the image evidence is not"
        );
        assert_eq!(coding.effective_max_tokens_for("glm-next"), 98_304);
        let mut gateway = OpenAiConfig::with_base_url(Vendor::Zai, "glm-5.4", "key", "http://x");
        gateway.use_model_output_ceiling();
        assert_eq!(gateway.effective_max_tokens(), 98_304);
        // A configured budget wins below the ceiling and is capped above it.
        assert!(zai.set_max_tokens(4_096).is_ok());
        assert_eq!(zai.effective_max_tokens_for("glm-5.2"), 4_096);
        assert!(zai.set_max_tokens(200_000).is_ok());
        assert_eq!(zai.effective_max_tokens_for("glm-5.2"), 131_072);

        let mut openai = OpenAiConfig::new(Vendor::OpenAi, "gpt-6.3-astra", "key");
        openai.use_model_output_ceiling();
        assert_eq!(openai.effective_max_tokens(), 128_000);

        // Inception's exact models report their own ceilings; an unset budget follows the model
        // a request names, and the vendor fallback is the smallest offered model's ceiling, so a
        // proxy or an unknown id is never asked for more than every model accepts.
        let mut inception = OpenAiConfig::new(Vendor::Inception, "mercury-2", "key");
        assert_eq!(inception.max_tokens(), 50_000);
        assert_eq!(inception.effective_max_tokens(), 50_000);
        inception.use_model_output_ceiling();
        assert_eq!(inception.max_tokens(), 50_000);
        assert_eq!(inception.effective_max_tokens_for("mercury-3"), 131_072);
        assert_eq!(inception.effective_max_tokens_for("mercury-2.5"), 65_536);
        let gateway =
            OpenAiConfig::with_base_url(Vendor::Inception, "mercury-3", "key", "http://x");
        assert_eq!(gateway.effective_max_tokens(), 50_000);
        assert_eq!(
            gateway.capabilities("mercury-3"),
            nanus_ports::ModelCapabilities::default()
        );
    }

    #[test]
    fn latest_openai_models_report_documented_limits_and_no_image_support_without_a_live_run() {
        let openai = OpenAiConfig::new(Vendor::OpenAi, "gpt-6.3-astra", "key");
        for model in [
            "gpt-6.3-astra",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.1-terra",
        ] {
            let caps = openai.capabilities(model);
            assert_eq!(caps.context_window_tokens, Some(1_050_000), "{model}");
            assert_eq!(caps.max_input_tokens, Some(922_000), "{model}");
            assert_eq!(caps.max_output_tokens, Some(128_000), "{model}");
            // Each has a candidate profile, which prices an image and proves nothing about
            // whether the model reads one.
            assert!(
                nanus_ports::capabilities::ImageProfile::for_openai_model(model).is_some(),
                "{model}"
            );
            assert_eq!(
                caps.image_input,
                nanus_ports::ImageInputSupport::Unknown,
                "{model}"
            );
            assert_eq!(caps.image_profile, None, "{model}");
        }
        // The model that has its run keeps what the run earned.
        let proven = openai.capabilities("gpt-6-astra");
        assert_eq!(
            proven.image_input,
            nanus_ports::ImageInputSupport::Supported
        );
        assert_eq!(
            proven.require_image_profile("gpt-6-astra").unwrap().model(),
            "gpt-6-astra"
        );
    }

    /// Each vendor's ceiling field is its own, and none accepts another's.
    #[test]
    fn each_vendor_names_its_output_ceiling_its_own_way() {
        assert_eq!(Vendor::OpenAi.output_token_field(), "max_completion_tokens");
        assert_eq!(Vendor::Zai.output_token_field(), "max_tokens");
        assert_eq!(
            Vendor::Inception.output_token_field(),
            "max_completion_tokens"
        );
    }

    /// Every neutral step travels as its own name for the vendors that share the scale.
    #[test]
    fn every_effort_travels_as_its_own_name() {
        for effort in [
            ReasoningEffort::None,
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ] {
            assert_eq!(effort_spelling(effort), effort.as_str());
        }
    }

    /// The steps offered are the ones each model documents, which differ by model.
    #[test]
    fn the_offered_levels_follow_the_model() {
        // The `gpt-5.6` family takes `none` through `max`.
        assert_eq!(
            Vendor::OpenAi.effort_levels("gpt-5.6-sol"),
            [
                ReasoningEffort::None,
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
                ReasoningEffort::Max,
            ]
        );
        // The Astra and Sol flagships have no `none` of their own.
        for model in [
            "gpt-6.3-astra",
            "gpt-6.2-astra",
            "gpt-6-astra",
            "gpt-6.2-sol",
            "gpt-6.1-sol",
        ] {
            assert!(
                !Vendor::OpenAi
                    .effort_levels(model)
                    .contains(&ReasoningEffort::None),
                "{model}"
            );
        }
        for model in ["gpt-6.1-terra", "gpt-6-luna"] {
            assert!(
                Vendor::OpenAi
                    .effort_levels(model)
                    .contains(&ReasoningEffort::None),
                "{model}"
            );
        }
        // The previous generation stops at `high`.
        assert!(
            !Vendor::OpenAi
                .effort_levels("gpt-5")
                .contains(&ReasoningEffort::XHigh)
        );

        // z.ai's GLM-5.4 and GLM-5.3 models cannot turn thinking off, so `none` is not offered;
        // GLM-5.2 can.
        for model in ["glm-5.4", "glm-5.3-flashx"] {
            assert!(
                !Vendor::Zai
                    .effort_levels(model)
                    .contains(&ReasoningEffort::None),
                "{model}"
            );
        }
        assert!(
            Vendor::Zai
                .effort_levels("glm-5.2")
                .contains(&ReasoningEffort::None)
        );

        // Inception's own scale has four steps, `instant` included; the three the neutral
        // scale can name are the ones offered, for every chat model.
        for model in Vendor::Inception.models() {
            assert_eq!(
                Vendor::Inception.effort_levels(model),
                &[
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ][..],
                "{model}"
            );
        }
    }

    #[test]
    fn validate_rejects_each_empty_field() {
        let mut config = OpenAiConfig::new(Vendor::Zai, "glm-4.5", "key");
        assert!(OpenAiConfig::validate(&config).is_ok());
        assert!(config.set_max_tokens(0).is_err());

        let empty_model = OpenAiConfig::new(Vendor::Zai, "", "key");
        assert!(matches!(
            OpenAiConfig::validate(&empty_model),
            Err(OpenAiError::InvalidConfig { field: "model", .. })
        ));
        let empty_key = OpenAiConfig::new(Vendor::Zai, "glm-4.5", "");
        assert!(matches!(
            OpenAiConfig::validate(&empty_key),
            Err(OpenAiError::MissingCredential { .. })
        ));
    }

    #[test]
    fn temperature_must_be_finite_and_non_negative() {
        let mut config = OpenAiConfig::new(Vendor::OpenAi, "gpt-5", "key");
        assert!(config.set_temperature(0.0).is_ok());
        assert!(config.set_temperature(-0.1).is_err());
        assert!(config.set_temperature(f32::NAN).is_err());
        // Postcondition: the last accepted value survives the rejections.
        assert_eq!(config.temperature(), Some(0.0));
    }

    /// The `Debug` rendering reaches logs, so the key must not be recoverable from
    /// it — for any vendor.
    #[test]
    fn debug_never_renders_the_api_key() {
        for vendor in [Vendor::OpenAi, Vendor::Zai, Vendor::Inception] {
            let config = OpenAiConfig::new(vendor, "some-model", "sk-super-secret-value");
            let rendered = format!("{config:?}");
            assert!(!rendered.contains("sk-super-secret-value"), "{rendered}");
            assert!(rendered.contains("some-model"), "{rendered}");
        }
    }
}
