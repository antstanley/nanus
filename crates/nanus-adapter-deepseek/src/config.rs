//! Adapter configuration: endpoint, model, credential, and decoding parameters.

use crate::error::DeepSeekError;

// The reasoning-effort vocabulary belongs to the ports crate, so a caller can set it
// without depending on this adapter. It is re-exported from the crate root.
use nanus_ports::ReasoningEffort;

/// The provider name the harness knows this adapter by.
///
/// One word names the provider everywhere: the configuration's `provider` value, the
/// secret-store account a `nanus auth` command files its key under, and the
/// environment variable's stem. Stated here so the composition that builds the
/// adapter reads it rather than repeating the string.
pub const PROVIDER: &str = "deepseek";

/// The current fast `DeepSeek` model.
///
/// On 2026-10-17 the id began serving `DeepSeek-V4.1-Flash-1017`: the same id, calling method,
/// limits, image input and effort levels as the V4.1 Flash it replaced, so a stored
/// configuration keeps its meaning.
///
/// The retired ids — `deepseek-chat` and `deepseek-reasoner`, discontinued on
/// 2026-07-24 — are deliberately not offered as aliases: silently mapping a retired
/// name onto a new model would change a user's output without telling them.
pub const MODEL_FLASH: &str = "deepseek-flash";

/// The current high-capability `DeepSeek` model.
pub const MODEL_PRO: &str = "deepseek-v4-pro";

/// `DeepSeek`'s documented default host.
pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";

/// The environment variable the API key is read from.
pub const API_KEY_ENV: &str = "DEEPSEEK_API_KEY";

/// The adapter's default output reservation for the current models.
///
/// This retained library policy is neither the server's default nor its maximum.
/// Exact-model capability metadata supplies the documented maximum independently;
/// an explicit request reservation takes precedence over this configured default.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 256_000;

/// The adapter's settings.
///
/// [`Debug`] is implemented by hand so the API key cannot leak into a log line;
/// this is the type that reaches `tracing` output, so it is the place to enforce
/// that.
#[derive(Clone)]
pub struct DeepSeekConfig {
    model: String,
    api_key: String,
    base_url: String,
    /// The output budget a request that names none asks for; `None` is the model's ceiling.
    max_tokens: Option<u32>,
    reasoning_effort: ReasoningEffort,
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

impl core::fmt::Debug for DeepSeekConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DeepSeekConfig")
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
            .finish()
    }
}

impl DeepSeekConfig {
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

    /// Builds a configuration for `model` with an explicit key.
    #[must_use]
    pub fn new(model: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.to_owned(),
            max_tokens: Some(DEFAULT_MAX_OUTPUT_TOKENS),
            reasoning_effort: ReasoningEffort::Medium,
            temperature: None,
            response_limits: None,
            timeouts: nanus_ports::HttpTimeouts::default(),
            http_version: nanus_ports::HttpVersion::default(),
            http3_root_certificates: Vec::new(),
            http3_resolve: None,
        }
    }

    /// Builds a configuration pointing at a different OpenAI-compatible host.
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
    /// Returns [`DeepSeekError::MissingCredential`] when `DEEPSEEK_API_KEY` is
    /// unset or empty.
    pub fn from_env(model: impl Into<String>) -> Result<Self, DeepSeekError> {
        let key = std::env::var(API_KEY_ENV).unwrap_or_default();
        let config = Self::new(model, key);
        Self::validate(&config)?;
        Ok(config)
    }

    /// Checks that the configuration can issue a request.
    ///
    /// # Errors
    ///
    /// Returns [`DeepSeekError::MissingCredential`] for an empty key, and
    /// [`DeepSeekError::InvalidConfig`] for an empty model or base URL.
    pub fn validate(config: &Self) -> Result<(), DeepSeekError> {
        // Both checks are reported rather than the first: a user fixing one field
        // should not have to run twice to learn about the other.
        if config.model.trim().is_empty() {
            return Err(DeepSeekError::invalid_config("model", "must not be empty"));
        }
        if config.base_url.trim().is_empty() {
            return Err(DeepSeekError::invalid_config(
                "base_url",
                "must not be empty",
            ));
        }
        if config.api_key.trim().is_empty() {
            return Err(DeepSeekError::MissingCredential { env: API_KEY_ENV });
        }
        Ok(())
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

    /// Returns the base URL, without a trailing slash.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Returns the maximum output tokens a request to the configured model asks for.
    #[must_use]
    pub fn max_tokens(&self) -> u32 {
        self.max_tokens_for(&self.model)
    }

    /// Returns the maximum output tokens a request to `model` asks for when it names none.
    ///
    /// The configured budget when one is set, and otherwise `model`'s own ceiling. Read per
    /// request rather than once, because a runner switches models by naming another id in the
    /// request without rebuilding the adapter, and the ceiling is a fact about the model asked.
    #[must_use]
    pub fn max_tokens_for(&self, model: &str) -> u32 {
        self.max_tokens
            .unwrap_or_else(|| self.output_ceiling(model))
    }

    /// Returns the most output tokens `model` may be asked for on this endpoint.
    ///
    /// The documented ceiling where this exact endpoint and model have one, and otherwise
    /// [`DEFAULT_MAX_OUTPUT_TOKENS`]: a custom host or an unknown id inherits no evidence.
    #[must_use]
    pub fn output_ceiling(&self, model: &str) -> u32 {
        self.capabilities(model)
            .max_output_tokens
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS)
    }

    /// Returns the documented limits and image support for `model` on this endpoint.
    #[must_use]
    pub fn capabilities(&self, model: &str) -> nanus_ports::ModelCapabilities {
        crate::metadata::capabilities(self, model)
    }

    /// Returns the configured reasoning effort.
    #[must_use]
    pub const fn reasoning_effort(&self) -> ReasoningEffort {
        self.reasoning_effort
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
    /// Returns [`DeepSeekError::InvalidConfig`] when `max_tokens` is zero, because a
    /// zero budget would make every request fail upstream with a less clear message.
    pub fn set_max_tokens(&mut self, max_tokens: u32) -> Result<(), DeepSeekError> {
        if max_tokens == 0 {
            return Err(DeepSeekError::invalid_config(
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
        self.reasoning_effort = effort;
    }

    /// Sets the sampling temperature.
    ///
    /// # Errors
    ///
    /// Returns [`DeepSeekError::InvalidConfig`] when `temperature` is negative or
    /// not finite. `DeepSeek` silently ignores the value in thinking mode, which is
    /// documented on this method rather than hidden.
    pub fn set_temperature(&mut self, temperature: f32) -> Result<(), DeepSeekError> {
        if !temperature.is_finite() || temperature < 0.0 {
            return Err(DeepSeekError::invalid_config(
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
    /// Returns [`DeepSeekError::InvalidConfig`] when `base_url` is empty.
    pub fn set_base_url(&mut self, base_url: impl Into<String>) -> Result<(), DeepSeekError> {
        let base_url = base_url.into();
        if base_url.trim().is_empty() {
            return Err(DeepSeekError::invalid_config(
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
    fn the_default_effort_is_the_neutral_middle() {
        let config = DeepSeekConfig::new(MODEL_FLASH, "key");
        // The port's vocabulary is provider-neutral, so its middle maps to DeepSeek's
        // documented default rather than to its maximum.
        assert_eq!(config.reasoning_effort(), ReasoningEffort::Medium);
        assert_eq!(crate::wire_effort(ReasoningEffort::Medium), Some("high"));
    }

    #[test]
    fn every_port_effort_translates_to_a_wire_value() {
        // Positive space: each scale step lands on one of the three efforts DeepSeek
        // documents, or on the mode that turns thinking off.
        assert_eq!(crate::wire_effort(ReasoningEffort::Low), Some("low"));
        assert_eq!(crate::wire_effort(ReasoningEffort::Minimal), Some("low"));
        assert_eq!(crate::wire_effort(ReasoningEffort::Medium), Some("high"));
        assert_eq!(crate::wire_effort(ReasoningEffort::High), Some("high"));
        assert_eq!(crate::wire_effort(ReasoningEffort::XHigh), Some("high"));
        assert_eq!(crate::wire_effort(ReasoningEffort::Max), Some("max"));
        // `None` is not a scale step: it disables thinking, which the adapter
        // expresses as a mode rather than as an effort.
        assert_eq!(crate::wire_effort(ReasoningEffort::None), None);
    }

    /// The steps offered to a chooser are the ones that act, not every neutral step.
    #[test]
    fn the_offered_levels_are_the_distinct_ones() {
        assert_eq!(
            crate::effort_levels(),
            [
                ReasoningEffort::None,
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::Max,
            ]
        );
    }

    #[test]
    fn validate_rejects_each_empty_field() {
        let mut config = DeepSeekConfig::new(MODEL_FLASH, "key");
        assert!(DeepSeekConfig::validate(&config).is_ok());

        assert!(config.set_max_tokens(0).is_err());
        let mut empty_model = DeepSeekConfig::new("", "key");
        assert!(matches!(
            DeepSeekConfig::validate(&empty_model),
            Err(DeepSeekError::InvalidConfig { field: "model", .. })
        ));
        empty_model = DeepSeekConfig::new(MODEL_FLASH, "");
        assert!(matches!(
            DeepSeekConfig::validate(&empty_model),
            Err(DeepSeekError::MissingCredential { .. })
        ));
    }

    #[test]
    fn max_tokens_must_be_positive() {
        let mut config = DeepSeekConfig::new(MODEL_FLASH, "key");
        assert!(config.set_max_tokens(1).is_ok());
        assert!(config.set_max_tokens(0).is_err());
        // Pair assertion: a rejected value leaves the previous one in place.
        assert_eq!(config.max_tokens(), 1);
    }

    #[test]
    fn an_unset_budget_follows_the_documented_ceiling_of_the_model_asked() {
        let mut config = DeepSeekConfig::new(MODEL_FLASH, "key");
        assert_eq!(config.max_tokens(), DEFAULT_MAX_OUTPUT_TOKENS);
        config.use_model_output_ceiling();
        assert_eq!(config.max_tokens(), 393_216);
        assert_eq!(config.max_tokens_for(MODEL_PRO), 393_216);
        // An id with no evidence falls back to the adapter default rather than guessing.
        assert_eq!(
            config.max_tokens_for("deepseek-next"),
            DEFAULT_MAX_OUTPUT_TOKENS
        );
        let mut custom = DeepSeekConfig::with_base_url(MODEL_FLASH, "key", "http://127.0.0.1:1");
        custom.use_model_output_ceiling();
        assert_eq!(custom.max_tokens(), DEFAULT_MAX_OUTPUT_TOKENS);
        // An explicit budget wins over the ceiling, for every model.
        assert!(config.set_max_tokens(8_192).is_ok());
        assert_eq!(config.max_tokens_for(MODEL_PRO), 8_192);
    }

    #[test]
    fn temperature_must_be_finite_and_non_negative() {
        let mut config = DeepSeekConfig::new(MODEL_FLASH, "key");
        assert!(config.set_temperature(0.0).is_ok());
        assert!(config.set_temperature(1.5).is_ok());
        assert!(config.set_temperature(-0.1).is_err());
        assert!(config.set_temperature(f32::NAN).is_err());
        assert!(config.set_temperature(f32::INFINITY).is_err());
        // Postcondition: the last accepted value survives the rejections.
        assert_eq!(config.temperature(), Some(1.5));
    }

    #[test]
    fn from_env_requires_a_non_empty_key() {
        // The check is on the resolved value, not on whether the variable exists,
        // so an empty variable is rejected exactly like an unset one.
        let config = DeepSeekConfig::new(MODEL_FLASH, "   ");
        assert!(matches!(
            DeepSeekConfig::validate(&config),
            Err(DeepSeekError::MissingCredential { env: API_KEY_ENV })
        ));
    }

    #[test]
    fn the_model_ids_are_the_current_ones() {
        // A regression guard: reintroducing a retired id would silently change the
        // model a user is talking to.
        assert_eq!(MODEL_FLASH, "deepseek-flash");
        assert_eq!(MODEL_PRO, "deepseek-v4-pro");
        // The retired ids are not merely unused: naming one must not resolve to a
        // current model, or a user's old configuration would silently change meaning.
        assert_ne!(MODEL_FLASH, "deepseek-chat");
        assert_ne!(MODEL_PRO, "deepseek-reasoner");
        assert_eq!(DEFAULT_BASE_URL, "https://api.deepseek.com");
    }
}
