//! Adapter configuration: endpoint, model, credential, and the version header.
//!
//! Anthropic's API is not OpenAI-compatible, so this crate carries its own numbers
//! rather than sharing the `OpenAI` adapter's table: the host is `api.anthropic.com`
//! with a required `/v1`, the credential travels in `x-api-key` rather than as a
//! bearer token, and every request must name the API version it was written against.

use crate::error::AnthropicError;
use nanus_ports::ReasoningEffort;

/// The provider name the harness knows this adapter by.
pub const PROVIDER: &str = "anthropic";

/// Anthropic's API host, in the form its documentation uses.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";

/// The environment variable the API key is read from.
pub const API_KEY_ENV: &str = "ANTHROPIC_API_KEY";

/// Whether `model` is one of the current-generation adaptive models with documented 1M context,
/// 128K output, adaptive thinking, exact tool-calling metadata and managed-context support.
///
/// Checked 2026-12-15 against <https://platform.claude.com/docs/en/models/overview>.
pub fn is_adaptive_model(model: &str) -> bool {
    matches!(
        model,
        "claude-opus-5-5"
            | "claude-sonnet-5-5"
            | "claude-haiku-5-5"
            | "claude-fable-5-2"
            | "claude-fable-5-1"
    )
}

/// The effort steps the models this build offers take, in increasing order.
///
/// Anthropic's `output_config.effort` parameter is only accepted by the 5-series models here;
/// Haiku 4.5 and the previous generation do not take it, so they offer nothing and the adapter
/// sends no `output_config` for them.
#[must_use]
pub fn effort_levels(model: &str) -> &'static [ReasoningEffort] {
    if is_adaptive_model(model) || matches!(model, "claude-sonnet-5" | "claude-opus-5") {
        &[
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ]
    } else {
        &[]
    }
}

/// The effort a model sends on the wire, or `None` when it takes no effort parameter.
///
/// The neutral scale is wider than Anthropic's five steps and starts lower: its lowest step is
/// `low`, so `none` and `minimal` collapse onto it rather than being sent as values the API does
/// not accept.
#[must_use]
pub fn effort_spelling(model: &str, effort: ReasoningEffort) -> Option<&'static str> {
    if is_adaptive_model(model) || matches!(model, "claude-sonnet-5" | "claude-opus-5") {
        Some(match effort {
            ReasoningEffort::None | ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::XHigh => "xhigh",
            ReasoningEffort::Max => "max",
        })
    } else {
        None
    }
}

/// The API version every request declares.
///
/// Anthropic versions its wire contract by date and requires the header on every
/// request; there is no "latest", which is what makes a client's expectations
/// explicit rather than implied.
pub const API_VERSION: &str = "2023-06-01";

/// The models offered, in cycling order.
///
/// Pinned snapshots rather than aliases, because an alias that resolves to a different
/// model next month would make two runs silently incomparable: the 4.x ids are dated
/// snapshots, and from the 4.6 generation on Anthropic's dateless ids are themselves
/// pinned, so both forms name one immutable model.
///
/// The current lineup comes first, so the fallback default is one of them, and the
/// legacy-but-available models stay behind it rather than being dropped: a session
/// resumed against one can still cycle back to it. The dated Claude 4 snapshots are not
/// offered: Anthropic's models overview no longer lists them. `claude-mythos-5-2` is
/// deliberately omitted: access is restricted to vetted Cyber and Life Sciences Verification
/// Programs rather than general API keys.
static MODELS: [&str; 8] = [
    "claude-sonnet-5-5",
    "claude-opus-5-5",
    "claude-fable-5-2",
    "claude-haiku-5-5",
    "claude-fable-5-1",
    "claude-haiku-4-5-20251001",
    "claude-sonnet-5",
    "claude-opus-5",
];

/// The documented maximum output tokens the adapter will send.
///
/// A request above a model's ceiling is refused rather than truncated, so the adapter
/// sends the smaller of the configured budget and this. It is the *smallest* ceiling of
/// the offered models — Claude Haiku 4.5 caps at 64K while the 5-series caps at 128K —
/// because one value has to hold for whichever model a configuration names. It is a
/// provider fact and therefore lives here rather than in the ports crate.
pub const MAX_OUTPUT_TOKENS: u32 = 64_000;

/// Exact standard-output ceilings; legacy selections retain their existing clamp.
#[must_use]
pub fn model_max_output_tokens(model: &str) -> u32 {
    if is_adaptive_model(model) {
        128_000
    } else {
        MAX_OUTPUT_TOKENS
    }
}

/// Whether a signed thinking block survives the removal of the tail it was produced under.
///
/// A step's tail is gone from the next request, so a reply's signed blocks are replayed on the
/// next step only when the provider does not bind them to it. Whether it does is not documented,
/// and a wrong guess turns every managed step after the first into a refusal, so it is `false` for
/// every model until a live case (`nanus-bundle/tests/live_cache.rs`) records an acceptance for
/// that model. Until then the replay fingerprint includes the tail, and such a reply is sent in its
/// neutral form — text and tool calls, without its thinking.
///
/// Anthropic's preserved-thinking rules for these models bind a block to every message before it
/// and name a removed per-request reminder as an edit that invalidates it, so no acceptance is
/// expected while the tail is removed from the next request.
#[must_use]
pub const fn replay_across_tail(model: &str) -> bool {
    let _ = model;
    false
}

/// The adapter's settings.
///
/// `Debug` is implemented by hand so the API key cannot leak into a log line; this
/// is the type that reaches `tracing` output, so it is the place to enforce that.
#[derive(Clone)]
pub struct AnthropicConfig {
    model: String,
    api_key: String,
    base_url: String,
    /// The output budget a request that names none asks for; `None` is the model's ceiling.
    max_tokens: Option<u32>,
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
}

impl core::fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AnthropicConfig")
            .field("model", &self.model)
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .field("response_limits", &self.response_limits)
            .field("timeouts", &self.timeouts)
            .field("http_version", &self.http_version)
            .field(
                "http3_root_certificates",
                &self.http3_root_certificates.len(),
            )
            .field("http3_resolve", &self.http3_resolve)
            .finish()
    }
}

impl AnthropicConfig {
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

    /// Builds a configuration for `model` at the documented endpoint.
    #[must_use]
    pub fn new(model: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.to_owned(),
            max_tokens: Some(MAX_OUTPUT_TOKENS),
            temperature: None,
            response_limits: None,
            timeouts: nanus_ports::HttpTimeouts::default(),
            http_version: nanus_ports::HttpVersion::default(),
            http3_root_certificates: Vec::new(),
            http3_resolve: None,
        }
    }

    /// Builds a configuration pointing at a different endpoint.
    #[must_use]
    pub fn with_base_url(
        model: impl Into<String>,
        api_key: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        let mut config = Self::new(model, api_key);
        config.base_url = base_url.into();
        config
    }

    /// Builds a configuration for `model`, reading the key from the environment.
    ///
    /// # Errors
    ///
    /// Returns [`AnthropicError::MissingCredential`] when the variable is unset or
    /// empty.
    pub fn from_env(model: impl Into<String>) -> Result<Self, AnthropicError> {
        let key = std::env::var(API_KEY_ENV).unwrap_or_default();
        let config = Self::new(model, key);
        Self::validate(&config)?;
        Ok(config)
    }

    /// Checks that the configuration can issue a request.
    ///
    /// # Errors
    ///
    /// Returns [`AnthropicError::MissingCredential`] for an empty key, and
    /// [`AnthropicError::InvalidConfig`] for an empty model or base URL.
    pub fn validate(config: &Self) -> Result<(), AnthropicError> {
        if config.model.trim().is_empty() {
            return Err(AnthropicError::invalid_config("model", "must not be empty"));
        }
        if config.base_url.trim().is_empty() {
            return Err(AnthropicError::invalid_config(
                "base_url",
                "must not be empty",
            ));
        }
        if config.api_key.trim().is_empty() {
            return Err(AnthropicError::missing_credential(API_KEY_ENV));
        }
        Ok(())
    }

    /// Returns the models this adapter offers.
    #[must_use]
    pub const fn models() -> &'static [&'static str] {
        &MODELS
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
    /// ceiling is applied.
    #[must_use]
    pub fn max_tokens(&self) -> u32 {
        self.max_tokens_for(&self.model)
    }

    /// Returns the requested maximum output tokens for `model`, before the ceiling is applied.
    ///
    /// The configured budget when one is set, and otherwise `model`'s own ceiling. Read per
    /// request, because a runner switches models by naming another id without rebuilding the
    /// adapter, and Haiku's ceiling is half the 5-series'.
    #[must_use]
    pub fn max_tokens_for(&self, model: &str) -> u32 {
        self.max_tokens
            .unwrap_or_else(|| model_max_output_tokens(model))
    }

    /// Returns the maximum output tokens a request may actually ask for.
    #[must_use]
    pub fn effective_max_tokens(&self) -> u32 {
        self.max_tokens().min(model_max_output_tokens(&self.model))
    }

    /// Returns the documented limits and image support for `model` on this endpoint.
    ///
    /// Known only for exact models on the documented endpoint; a proxy or another id inherits
    /// nothing, and an unknown limit is `None` rather than a plausible number.
    #[must_use]
    pub fn capabilities(&self, model: &str) -> nanus_ports::ModelCapabilities {
        if self.base_url.trim_end_matches('/') != DEFAULT_BASE_URL {
            return nanus_ports::ModelCapabilities::default();
        }
        if is_adaptive_model(model) {
            let image_profile = match model {
                "claude-opus-5-5" => {
                    Some(nanus_ports::capabilities::ImageProfile::AnthropicOpus55HighPatch28V1)
                }
                "claude-sonnet-5-5" => {
                    Some(nanus_ports::capabilities::ImageProfile::AnthropicSonnet55HighPatch28V1)
                }
                "claude-fable-5-2" => {
                    Some(nanus_ports::capabilities::ImageProfile::AnthropicFable52HighPatch28V1)
                }
                "claude-haiku-5-5" => {
                    Some(nanus_ports::capabilities::ImageProfile::AnthropicHaiku55HighPatch28V1)
                }
                _ => None,
            };
            let image_input = if image_profile.is_some() {
                nanus_ports::ImageInputSupport::Supported
            } else {
                nanus_ports::ImageInputSupport::Unknown
            };
            nanus_ports::ModelCapabilities {
                image_input,
                image_profile,
                context_window_tokens: Some(1_000_000),
                max_input_tokens: Some(1_000_000),
                max_output_tokens: Some(model_max_output_tokens(model)),
            }
        } else {
            nanus_ports::ModelCapabilities::default()
        }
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
    /// Returns [`AnthropicError::InvalidConfig`] when `max_tokens` is zero.
    pub fn set_max_tokens(&mut self, max_tokens: u32) -> Result<(), AnthropicError> {
        if max_tokens == 0 {
            return Err(AnthropicError::invalid_config(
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

    /// Sets the sampling temperature.
    ///
    /// # Errors
    ///
    /// Returns [`AnthropicError::InvalidConfig`] when `temperature` is outside the
    /// range Anthropic accepts, which is `0.0` to `1.0` inclusive. The bound is the
    /// provider's rather than the harness's: sending `1.5` is a request the API
    /// refuses, so it is refused here with a clearer sentence.
    pub fn set_temperature(&mut self, temperature: f32) -> Result<(), AnthropicError> {
        if !temperature.is_finite() || !(0.0..=1.0).contains(&temperature) {
            return Err(AnthropicError::invalid_config(
                "temperature",
                "Anthropic accepts 0.0 to 1.0",
            ));
        }
        self.temperature = Some(temperature);
        Ok(())
    }

    /// Sets the base URL.
    ///
    /// # Errors
    ///
    /// Returns [`AnthropicError::InvalidConfig`] when `base_url` is empty.
    pub fn set_base_url(&mut self, base_url: impl Into<String>) -> Result<(), AnthropicError> {
        let base_url = base_url.into();
        if base_url.trim().is_empty() {
            return Err(AnthropicError::invalid_config(
                "base_url",
                "must not be empty",
            ));
        }
        self.base_url = base_url;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_documented_numbers_are_what_the_api_expects() {
        assert_eq!(DEFAULT_BASE_URL, "https://api.anthropic.com/v1");
        assert_eq!(API_KEY_ENV, "ANTHROPIC_API_KEY");
        assert_eq!(API_VERSION, "2023-06-01");
        // The offered ids are pinned snapshots, which is what the API accepts.
        assert_eq!(
            AnthropicConfig::models(),
            [
                "claude-sonnet-5-5",
                "claude-opus-5-5",
                "claude-fable-5-2",
                "claude-haiku-5-5",
                "claude-fable-5-1",
                "claude-haiku-4-5-20251001",
                "claude-sonnet-5",
                "claude-opus-5",
            ]
        );
    }

    /// The budget sent is capped, because a request above the model's ceiling is
    /// refused rather than truncated.
    #[test]
    fn the_requested_budget_is_capped() {
        let mut config = AnthropicConfig::new("claude-sonnet-4-20250514", "key");
        // The shared configuration default is above the ceiling, so the cap is what
        // makes a default configuration usable at all.
        assert!(config.set_max_tokens(128_000).is_ok());
        assert_eq!(config.max_tokens(), 128_000);
        assert_eq!(config.effective_max_tokens(), MAX_OUTPUT_TOKENS);

        assert!(config.set_max_tokens(4_096).is_ok());
        assert_eq!(config.effective_max_tokens(), 4_096);
        assert!(config.set_max_tokens(0).is_err());
    }

    /// Anthropic's own temperature bound, not the harness's.
    #[test]
    fn temperature_must_be_inside_the_providers_range() {
        let mut config = AnthropicConfig::new("claude-sonnet-4-20250514", "key");
        assert!(config.set_temperature(0.0).is_ok());
        assert!(config.set_temperature(1.0).is_ok());
        // 1.5 is a value DeepSeek accepts and Anthropic refuses, which is why the
        // bound belongs to the adapter.
        assert!(config.set_temperature(1.5).is_err());
        assert!(config.set_temperature(-0.1).is_err());
        assert!(config.set_temperature(f32::NAN).is_err());
        assert_eq!(config.temperature(), Some(1.0));
    }

    #[test]
    fn validate_rejects_each_empty_field() {
        assert!(AnthropicConfig::validate(&AnthropicConfig::new("m", "key")).is_ok());
        assert!(matches!(
            AnthropicConfig::validate(&AnthropicConfig::new("", "key")),
            Err(AnthropicError::InvalidConfig { field: "model", .. })
        ));
        assert!(matches!(
            AnthropicConfig::validate(&AnthropicConfig::new("m", "  ")),
            Err(AnthropicError::MissingCredential { .. })
        ));
    }

    #[test]
    fn debug_never_renders_the_api_key() {
        let config = AnthropicConfig::new("claude-sonnet-4-20250514", "sk-ant-secret");
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("sk-ant-secret"), "{rendered}");
        assert!(rendered.contains("claude-sonnet-4"), "{rendered}");
    }
    #[test]
    fn each_five_point_five_model_has_its_own_standard_output_ceiling() {
        for model in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-fable-5-1",
        ] {
            let mut config = AnthropicConfig::new(model, "fixture-key");
            config.set_max_tokens(128_000).unwrap();
            assert_eq!(config.effective_max_tokens(), 128_000);
            assert_eq!(model_max_output_tokens(model), 128_000);
            assert!(effort_levels(model).contains(&ReasoningEffort::Max));
            let caps = config.capabilities(model);
            assert_eq!(caps.context_window_tokens, Some(1_000_000));
            assert_eq!(caps.max_output_tokens, Some(128_000));
            let expected_image = if model == "claude-fable-5-1" {
                nanus_ports::ImageInputSupport::Unknown
            } else {
                nanus_ports::ImageInputSupport::Supported
            };
            assert_eq!(caps.image_input, expected_image, "{model}");
        }
        assert_eq!(model_max_output_tokens("claude-haiku-4-5-20251001"), 64_000);
    }

    #[test]
    fn an_unset_budget_follows_the_ceiling_of_the_model_asked() {
        let mut config = AnthropicConfig::new("claude-haiku-4-5-20251001", "fixture-key");
        assert_eq!(config.max_tokens_for("claude-opus-5-5"), MAX_OUTPUT_TOKENS);
        config.use_model_output_ceiling();
        assert_eq!(config.max_tokens(), 64_000);
        assert_eq!(config.effective_max_tokens(), 64_000);
        // A switch to a 5-series model is a request naming it, and its ceiling is twice Haiku's.
        assert_eq!(config.max_tokens_for("claude-opus-5-5"), 128_000);
        assert!(config.set_max_tokens(4_096).is_ok());
        assert_eq!(config.max_tokens_for("claude-opus-5-5"), 4_096);
    }
}
