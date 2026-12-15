//! The providers this build can talk to, and what a configuration resolves to.
//!
//! ## Why a table rather than a `match` at the call site
//!
//! Everything a caller needs to know about a provider — its name, its credential
//! variable, its endpoint, its plans, the models it offers, and the ceiling the
//! provider refuses to exceed — is a fact, so it lives in a table. Adding a provider
//! is a row here plus one arm in the composition that builds an adapter for it;
//! nothing else in the harness changes, and nothing outside this module needs to
//! know that one provider speaks the Messages API and the others speak chat
//! completions.
//!
//! ## What a plan is
//!
//! A plan is what a provider calls a tier of service: z.ai's coding subscription is the
//! same protocol and a different key at a different host, and `OpenAI`'s subscription is
//! a `ChatGPT` account authorized in a browser and reached through a second wire. So a
//! plan is an endpoint plus a default model, the shape that endpoint serves, and the
//! credential it takes, plus — where this build cannot honour it — a sentence saying why
//! not.
//!
//! A plan this build cannot use is *listed and refused by name* rather than absent:
//! "unknown plan" tells a reader nothing, while "the Responses API, which this build does
//! not encode" tells them what would have to change. No shipped plan is refused today, and
//! the mechanism stays for the next one that has to be.
//!
//! ## Absent means the provider's answer
//!
//! The configuration names a provider, a plan, an endpoint, and a model, and every
//! one of them may be absent. Resolution fills each gap from the layer above it, so
//! a file that names nothing gets the shipped default and a file that names a
//! provider gets that provider's host and model. This is where "which model" is
//! decided, and the one place a configuration's meaning is written down.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use nanus_adapter_config::{CustomProviderConfig, NanusConfig};
use nanus_adapter_deepseek::{
    self as deepseek, DEFAULT_MAX_OUTPUT_TOKENS as DEEPSEEK_MAX_OUTPUT_TOKENS,
};
use nanus_adapter_openai::{Protocol, Vendor};
use nanus_adapter_secret::EnvBackend;

use crate::error::BundleError;

/// The plan every provider offers, under this name.
pub const DEFAULT_PLAN: &str = "api";

/// The provider the composition uses when a configuration names none.
pub const DEFAULT_PROVIDER: Provider = Provider::DeepSeek;

/// Maximum byte length of a custom `[providers.<name>]` key.
pub const MAX_CUSTOM_PROVIDER_NAME_BYTES: usize = 64;

/// Maximum number of configured model ids under `[providers.<name>].models`.
pub const MAX_CONFIGURED_MODELS: usize = 32;

/// Maximum byte length of a model identifier.
pub const MAX_MODEL_ID_BYTES: usize = 256;

/// One provider this build can talk to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    /// `DeepSeek`, over its own `OpenAI`-compatible endpoint.
    DeepSeek,
    /// z.ai's GLM API, pay-as-you-go and coding plans alike.
    Zai,
    /// Anthropic's Messages API.
    Anthropic,
    /// `OpenAI`'s own API.
    OpenAi,
    /// Inception Labs' Mercury API.
    Inception,
}

/// The credential a plan takes, when it does not share the provider's own.
///
/// Two kinds, because they are obtained in different ways: a *key* is typed by the user and filed
/// under an account, and an *authorization* is completed in a browser and the resulting token set
/// is filed instead. z.ai's coding subscription is the first kind; `OpenAI`'s `ChatGPT` subscription
/// is the second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanCredential {
    /// A key the user types, filed under `account` and falling back to `env`.
    Key {
        /// The account the credential is filed under.
        account: &'static str,
        /// The environment variable it falls back to.
        env: &'static str,
    },
    /// An OAuth authorization the user completes elsewhere, stored as a token set.
    Oauth {
        /// The account the token set is filed under.
        account: &'static str,
    },
}

impl PlanCredential {
    /// Returns the account this credential is filed under.
    #[must_use]
    pub const fn account(self) -> &'static str {
        match self {
            Self::Key { account, .. } | Self::Oauth { account } => account,
        }
    }

    /// Returns the environment variable it falls back to, when it has one.
    ///
    /// An authorization has none: a token set is not a key that can be exported into a shell, and
    /// advertising a variable for it would suggest one could.
    #[must_use]
    pub const fn env(self) -> Option<&'static str> {
        match self {
            Self::Key { env, .. } => Some(env),
            Self::Oauth { .. } => None,
        }
    }

    /// Returns `true` when this credential is an authorization rather than a typed key.
    #[must_use]
    pub const fn is_oauth(self) -> bool {
        matches!(self, Self::Oauth { .. })
    }
}

/// One tier of a provider's service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The name a configuration writes.
    pub name: &'static str,
    /// The endpoint the plan sends to.
    pub endpoint: &'static str,
    /// The model used when the configuration names none.
    pub model: Option<&'static str>,
    /// Why this build cannot use the plan, when it cannot.
    pub refusal: Option<&'static str>,
    /// The credential this plan takes, when it does not share the provider's own.
    ///
    /// `None` means the provider's own account and variable — one key for every plan.
    pub credential: Option<PlanCredential>,
    /// Which shape this endpoint serves, for the providers whose adapters speak both.
    ///
    /// A fact of the *endpoint*, recorded beside the endpoint rather than inferred from how the
    /// credential was obtained: `OpenAI`'s `ChatGPT` backend serves the Responses API and every
    /// other endpoint here serves chat completions, and a plan says which of the two it is even
    /// when a `base_url` moves where the request goes. `None` for a provider whose adapter has one
    /// shape of its own — Anthropic's Messages API — where the field would be a guess.
    pub protocol: Option<Protocol>,
    /// The reasoning effort this plan starts at when the configuration names none.
    ///
    /// `None` leaves the adapter's own default. It is a default and not a setting: a
    /// configuration that names a step, or a remembered selection, wins over it.
    pub effort: Option<nanus_ports::ReasoningEffort>,
}

/// `DeepSeek`'s plans: one endpoint, no tiers.
static DEEPSEEK_PLANS: [Plan; 1] = [Plan {
    name: DEFAULT_PLAN,
    endpoint: deepseek::DEFAULT_BASE_URL,
    model: Some(deepseek::MODEL_FLASH),
    refusal: None,
    credential: None,
    protocol: Some(Protocol::ChatCompletions),
    effort: None,
}];

/// z.ai's plans: the API and the coding subscription, the same protocol at two hosts and two keys.
///
/// Both default to `glm-5.4`. The coding subscription takes a coding-plan key rather than the
/// pay-as-you-go API key, so it is filed under its own account: a reader who set one for the API is
/// asked for one for the coding plan rather than having the API key quietly sent to the coding host.
static ZAI_PLANS: [Plan; 2] = [
    Plan {
        name: DEFAULT_PLAN,
        endpoint: nanus_adapter_openai::ZAI_BASE_URL,
        model: Some("glm-5.4"),
        refusal: None,
        credential: None,
        protocol: Some(Protocol::ChatCompletions),
        effort: Some(nanus_ports::ReasoningEffort::Max),
    },
    Plan {
        name: "coding",
        endpoint: nanus_adapter_openai::ZAI_CODING_BASE_URL,
        // The coding host serves the same models, so the plan changes where a
        // request goes and which key it carries, and nothing else.
        model: Some("glm-5.4"),
        refusal: None,
        credential: Some(PlanCredential::Key {
            account: "zai:coding",
            env: "ZAI_CODING_API_KEY",
        }),
        protocol: Some(Protocol::ChatCompletions),
        effort: None,
    },
];

/// Anthropic's plans: the API only, which is what this build implements.
static ANTHROPIC_PLANS: [Plan; 1] = [Plan {
    name: DEFAULT_PLAN,
    endpoint: nanus_adapter_anthropic::DEFAULT_BASE_URL,
    model: Some("claude-sonnet-5-5"),
    refusal: None,
    credential: None,
    // The Messages API is not chat completions, and the adapter that speaks it has one shape: there
    // is nothing here for a plan to choose between.
    protocol: None,
    effort: None,
}];

/// `OpenAI`'s plans: the API, and the `ChatGPT` subscription reached with an OAuth authorization.
///
/// The subscription is not a different host for the same key: it is a `ChatGPT` account, authorized
/// in a browser, whose token is filed under its own account, and it serves the Responses API rather
/// than chat completions. There is no third plan — the coding models are served by the API with the
/// same key, so they are models of the `api` plan rather than a plan of their own.
static OPENAI_PLANS: [Plan; 2] = [
    Plan {
        name: DEFAULT_PLAN,
        endpoint: nanus_adapter_openai::OPENAI_BASE_URL,
        model: Some("gpt-6.3-astra"),
        refusal: None,
        credential: None,
        protocol: Some(Protocol::ChatCompletions),
        effort: None,
    },
    Plan {
        name: "subscription",
        endpoint: nanus_adapter_openai::OPENAI_SUBSCRIPTION_BASE_URL,
        model: Some("gpt-6.2-sol"),
        refusal: None,
        credential: Some(PlanCredential::Oauth {
            account: "openai:subscription",
        }),
        protocol: Some(Protocol::Responses),
        effort: Some(nanus_ports::ReasoningEffort::High),
    },
];

/// The model ids `DeepSeek` offers, in cycling order.
static DEEPSEEK_MODELS: [&str; 2] = [deepseek::MODEL_FLASH, deepseek::MODEL_PRO];

/// Inception Labs' plans: the API, under the vendor's own key.
///
/// Mercury has no second tier of its own: `mercury-voice` is an enterprise arrangement reached
/// through the same endpoint, and the editor and decision models serve other endpoints, so they
/// are not plans or offered models here. `mercury-3` is the current flagship and the default.
static INCEPTION_PLANS: [Plan; 1] = [Plan {
    name: DEFAULT_PLAN,
    endpoint: nanus_adapter_openai::INCEPTION_BASE_URL,
    model: Some("mercury-3"),
    refusal: None,
    credential: None,
    protocol: Some(Protocol::ChatCompletions),
    effort: None,
}];

impl Provider {
    /// Every provider this build offers, in the order a listing shows them.
    pub const ALL: [Self; 5] = [
        Self::DeepSeek,
        Self::Zai,
        Self::Anthropic,
        Self::OpenAi,
        Self::Inception,
    ];

    /// Returns the name a configuration writes.
    ///
    /// The same word is the secret-store account a `nanus auth` command files a key
    /// under and the stem of the credential variable, so one spelling names a
    /// provider everywhere it appears.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::DeepSeek => deepseek::PROVIDER,
            Self::Zai => Vendor::Zai.as_str(),
            Self::Anthropic => nanus_adapter_anthropic::PROVIDER,
            Self::OpenAi => Vendor::OpenAi.as_str(),
            Self::Inception => Vendor::Inception.as_str(),
        }
    }

    /// Returns the provider a name names, when it names one.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|provider| provider.name() == raw)
    }

    /// Returns every provider's name, for an error that lists what is offered.
    #[must_use]
    pub fn names() -> Vec<&'static str> {
        Self::ALL.iter().map(|provider| provider.name()).collect()
    }

    /// Returns the environment variable the credential falls back to.
    #[must_use]
    pub const fn env_var(self) -> &'static str {
        match self {
            Self::DeepSeek => deepseek::API_KEY_ENV,
            Self::Zai => nanus_adapter_openai::ZAI_API_KEY_ENV,
            Self::Anthropic => nanus_adapter_anthropic::API_KEY_ENV,
            Self::OpenAi => nanus_adapter_openai::OPENAI_API_KEY_ENV,
            Self::Inception => nanus_adapter_openai::INCEPTION_API_KEY_ENV,
        }
    }

    /// Returns the provider's plans.
    #[must_use]
    pub const fn plans(self) -> &'static [Plan] {
        match self {
            Self::DeepSeek => &DEEPSEEK_PLANS,
            Self::Zai => &ZAI_PLANS,
            Self::Anthropic => &ANTHROPIC_PLANS,
            Self::OpenAi => &OPENAI_PLANS,
            Self::Inception => &INCEPTION_PLANS,
        }
    }

    /// Returns the plan a configuration gets when it names none.
    ///
    /// Every provider offers [`DEFAULT_PLAN`], which is what makes "a plan" something
    /// a configuration may omit. The fallback keeps the function total for a provider
    /// with no plans, which a test forbids a shipped one from having.
    #[must_use]
    pub fn default_plan(self) -> &'static Plan {
        self.plans()
            .iter()
            .find(|plan| plan.name == DEFAULT_PLAN)
            .unwrap_or(&DEEPSEEK_PLANS[0])
    }

    /// Returns the plan a name names, when this provider offers it.
    #[must_use]
    pub fn plan(self, name: &str) -> Option<&'static Plan> {
        self.plans().iter().find(|plan| plan.name == name)
    }

    /// Returns the account a credential for `plan` is filed under.
    ///
    /// The provider's own account unless the plan takes a credential of its own — which is what
    /// makes z.ai's coding subscription ask for a key even when the API key is stored. An unknown
    /// plan answers the provider's account, because resolving it is [`Selection`]'s job and a
    /// refusal there names the plans that do exist.
    #[must_use]
    pub fn credential_account(self, plan: Option<&str>) -> &'static str {
        self.credential(plan)
            .map_or_else(|| self.name(), PlanCredential::account)
    }

    /// Returns the environment variable a credential for `plan` falls back to.
    ///
    /// `None` for an authorization, which is completed in a browser and has no variable to export.
    #[must_use]
    pub fn credential_env(self, plan: Option<&str>) -> Option<&'static str> {
        self.credential(plan)
            .map_or_else(|| Some(self.env_var()), PlanCredential::env)
    }

    /// Returns `true` when `plan` is reached with an authorization rather than a typed key.
    #[must_use]
    pub fn credential_is_oauth(self, plan: Option<&str>) -> bool {
        self.credential(plan).is_some_and(PlanCredential::is_oauth)
    }

    /// Returns the credential `plan` takes of its own, when it takes one.
    fn credential(self, plan: Option<&str>) -> Option<PlanCredential> {
        self.plan(plan.unwrap_or(DEFAULT_PLAN))
            .and_then(|plan| plan.credential)
    }

    /// Returns every account a credential for this provider may be filed under, with the variable
    /// each falls back to (none, for an authorization).
    ///
    /// The provider's own account first, then each plan that takes a credential of its own: what
    /// `nanus auth status` lists, so a reader sees the account a coding plan or a subscription is
    /// asked for rather than having to guess its name.
    #[must_use]
    pub fn accounts(self) -> Vec<(&'static str, Option<&'static str>)> {
        let mut accounts = vec![(self.name(), Some(self.env_var()))];
        for plan in self.plans() {
            if let Some(credential) = plan.credential {
                accounts.push((credential.account(), credential.env()));
            }
        }
        accounts
    }

    /// Returns the models a client may switch between, in cycling order.
    #[must_use]
    pub const fn models(self) -> &'static [&'static str] {
        match self {
            Self::DeepSeek => &DEEPSEEK_MODELS,
            Self::Zai => Vendor::Zai.models(),
            // Taken from the adapter rather than restated: the ids are the provider's
            // fact, and a second copy could only drift from the one the adapter uses to
            // validate a plan.
            Self::Anthropic => nanus_adapter_anthropic::AnthropicConfig::models(),
            Self::OpenAi => Vendor::OpenAi.models(),
            Self::Inception => Vendor::Inception.models(),
        }
    }

    /// Returns the model used when neither a plan nor a configuration names one.
    #[must_use]
    pub fn default_model(self) -> &'static str {
        let mut models = self.models().iter();
        models.next().copied().unwrap_or(deepseek::MODEL_FLASH)
    }

    /// Returns the output ceiling the provider applies when no exact-model evidence exists.
    ///
    /// Read from the adapter that talks to it rather than restated here: the number
    /// is a provider fact and the adapter is the crate that owns provider facts, so
    /// two copies could only drift. [`Selection::max_output_tokens`] is the exact model's
    /// ceiling where its adapter has evidence, which is what a run actually sends.
    #[must_use]
    pub const fn max_output_tokens(self) -> u32 {
        match self {
            Self::DeepSeek => DEEPSEEK_MAX_OUTPUT_TOKENS,
            Self::Zai => Vendor::Zai.max_output_tokens(),
            Self::Anthropic => nanus_adapter_anthropic::MAX_OUTPUT_TOKENS,
            Self::OpenAi => Vendor::OpenAi.max_output_tokens(),
            Self::Inception => Vendor::Inception.max_output_tokens(),
        }
    }

    /// Returns `true` when `reasoning_effort` reaches the provider.
    ///
    /// False for Anthropic, which expresses thinking as a token budget and needs the
    /// signed thinking blocks of the previous turn replayed — something the message
    /// model has no place for, so the adapter does not ask. Reported by
    /// `nanus config` so an inert knob is visible rather than silent.
    #[must_use]
    pub const fn effort_applies(self) -> bool {
        !matches!(self, Self::Anthropic)
    }
}

impl core::fmt::Display for Provider {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.name())
    }
}

/// Identifies any selectable provider: compiled-in or configured under `[providers.<name>]`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProviderId {
    /// One of the five compiled-in providers.
    Builtin(Provider),
    /// A named instance defined under `[providers.<name>]`.
    Custom(String),
}

impl ProviderId {
    /// Returns the provider's name as written in `config.toml` and `/provider`.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Builtin(provider) => provider.name(),
            Self::Custom(name) => name.as_str(),
        }
    }

    /// Returns the compiled-in [`Provider`] when this id names one.
    #[must_use]
    pub const fn as_builtin(&self) -> Option<Provider> {
        match self {
            Self::Builtin(provider) => Some(*provider),
            Self::Custom(_) => None,
        }
    }

    /// Returns `true` when this id names a configured `[providers.<name>]` instance.
    #[must_use]
    pub const fn is_custom(&self) -> bool {
        matches!(self, Self::Custom(_))
    }
}

impl PartialEq<Provider> for ProviderId {
    fn eq(&self, other: &Provider) -> bool {
        matches!(self, Self::Builtin(builtin) if builtin == other)
    }
}

impl core::fmt::Display for ProviderId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.name())
    }
}

/// One plan of a selectable provider, as exposed to the link catalogue and CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanEntry {
    /// Plan name (for example `"api"`, `"coding"`, `"subscription"`).
    pub name: String,
    /// Default model id for this plan, when one is defined.
    pub model: Option<String>,
    /// Reason this build refuses the plan, when refused.
    pub refused: Option<String>,
}

/// One selectable provider (built-in or configured custom instance) in the catalogue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderEntry {
    /// Provider name as written in `config.toml` and `/provider`.
    pub name: String,
    /// Derived or built-in environment variable fallback (for example `"OLLAMA_API_KEY"`).
    pub credential_env: String,
    /// Plans offered by this provider, default first.
    pub plans: Vec<PlanEntry>,
}

/// Returns `true` when `name` is usable as a `[providers.<name>]` key and does not collide with a
/// compiled-in provider name.
#[must_use]
pub fn valid_custom_provider_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_CUSTOM_PROVIDER_NAME_BYTES {
        return false;
    }
    let starts = name
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    let allowed = name.bytes().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
    });
    starts && allowed && Provider::parse(name).is_none()
}

/// Returns the environment variable fallback derived for a custom provider account name
/// (`openrouter` -> `OPENROUTER_API_KEY`, `my-vllm` -> `MY_VLLM_API_KEY`).
#[must_use]
pub fn custom_credential_env(account: &str) -> String {
    EnvBackend::variable(account)
}

/// Returns `true` when `id` is a trimmed, non-empty model id within [`MAX_MODEL_ID_BYTES`] and
/// free of control characters.
#[must_use]
pub fn valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && id == id.trim()
        && id.len() <= MAX_MODEL_ID_BYTES
        && !id.chars().any(char::is_control)
}

/// Validates every configured `[providers.<name>]` definition before resolution or composition.
///
/// # Errors
///
/// Returns [`BundleError::Config`] when an instance name is invalid or collides with a built-in
/// provider, when a derived environment variable collides with a built-in or sibling custom
/// provider, or when `base_url`, `model`, `models`, `max_tokens`, `context_budget`, or `headers`
/// fails validation.
pub fn validate_custom_providers(
    providers: &BTreeMap<String, CustomProviderConfig>,
) -> Result<(), BundleError> {
    let mut builtin_envs: BTreeMap<String, &'static str> = BTreeMap::new();
    for provider in Provider::ALL {
        for (account, env) in provider.accounts() {
            // `EnvBackend` derives a variable for every account, including OAuth plans such as
            // `openai:subscription`, so reserve both the derived and explicit spellings.
            builtin_envs.insert(EnvBackend::variable(account), account);
            if let Some(var) = env {
                builtin_envs.insert(var.to_owned(), account);
            }
        }
    }
    let mut custom_envs: BTreeMap<String, &str> = BTreeMap::new();
    for (name, instance) in providers {
        validate_custom_name(name, &builtin_envs, &mut custom_envs)?;
        validate_custom_instance(name, instance)?;
    }
    Ok(())
}

/// Validates one custom provider name and checks its derived environment variable for collisions.
fn validate_custom_name<'a>(
    name: &'a str,
    builtin_envs: &BTreeMap<String, &'static str>,
    custom_envs: &mut BTreeMap<String, &'a str>,
) -> Result<(), BundleError> {
    if Provider::parse(name).is_some() {
        return Err(BundleError::config(format!(
            "providers.{name}: built-in provider name {name:?} cannot be redefined"
        )));
    }
    if !valid_custom_provider_name(name) {
        return Err(BundleError::config(format!(
            "providers.{name}: invalid provider name {name:?}; use \
             1..={MAX_CUSTOM_PROVIDER_NAME_BYTES} lowercase ASCII letters, digits, `-` or `_`, \
             starting with a letter or digit"
        )));
    }
    let env = EnvBackend::variable(name);
    if let Some(account) = builtin_envs.get(env.as_str()) {
        return Err(BundleError::config(format!(
            "providers.{name}: derived credential variable {env} collides with \
             built-in account {account:?}"
        )));
    }
    if let Some(other) = custom_envs.insert(env.clone(), name) {
        return Err(BundleError::config(format!(
            "providers.{name}: derived credential variable {env} collides with providers.{other}"
        )));
    }
    Ok(())
}

/// Validates the fields of one `[providers.<name>]` entry.
fn validate_custom_instance(
    name: &str,
    instance: &CustomProviderConfig,
) -> Result<(), BundleError> {
    if !nanus_adapter_openai::valid_base_url(&instance.base_url) {
        return Err(BundleError::config(format!(
            "providers.{name}.base_url: {:?} must be an absolute http:// or https:// URL with a non-empty host",
            instance.base_url
        )));
    }
    if let Some(model) = instance.model.as_deref()
        && !valid_model_id(model)
    {
        return Err(BundleError::config(format!(
            "providers.{name}.model: {model:?} must be trimmed, non-empty, at most \
             {MAX_MODEL_ID_BYTES} bytes, and contain no control characters"
        )));
    }
    if instance.models.len() > MAX_CONFIGURED_MODELS {
        return Err(BundleError::config(format!(
            "providers.{name}.models: at most {MAX_CONFIGURED_MODELS} models may be configured"
        )));
    }
    for model in &instance.models {
        if !valid_model_id(model) {
            return Err(BundleError::config(format!(
                "providers.{name}.models: {model:?} must be trimmed, non-empty, at most \
                 {MAX_MODEL_ID_BYTES} bytes, and contain no control characters"
            )));
        }
    }
    if instance.max_tokens == Some(0) {
        return Err(BundleError::config(format!(
            "providers.{name}.max_tokens: must be greater than zero"
        )));
    }
    if instance.context_budget == Some(0) {
        return Err(BundleError::config(format!(
            "providers.{name}.context_budget: must be greater than zero"
        )));
    }
    validate_custom_headers(name, &instance.headers)?;
    Ok(())
}

/// Validates one instance's `headers`, naming the header a refusal is about and never its value.
///
/// The adapter's refusal says which rule was broken and deliberately carries no header. A reader
/// with sixteen of them still has to be told which one, so the header is found here: the first
/// that is refused on its own, and failing that the second spelling of a name that differs only
/// in case. A refusal about the set as a whole — too many — has no header to name.
fn validate_custom_headers(
    name: &str,
    headers: &BTreeMap<String, String>,
) -> Result<(), BundleError> {
    let pairs: Vec<(String, String)> = headers
        .iter()
        .map(|(header, value)| (header.clone(), value.clone()))
        .collect();
    let Err(error) = nanus_adapter_openai::validate_extra_headers(&pairs) else {
        return Ok(());
    };
    if pairs.len() > nanus_adapter_openai::MAX_EXTRA_HEADERS {
        return Err(BundleError::config(format!(
            "providers.{name}.headers: {error}"
        )));
    }
    let mut seen = BTreeSet::new();
    let offending = pairs.iter().find_map(|pair| {
        let (header, _) = pair;
        let invalid_alone =
            nanus_adapter_openai::validate_extra_headers(core::slice::from_ref(pair)).is_err();
        if invalid_alone || !seen.insert(header.to_ascii_lowercase()) {
            Some(header)
        } else {
            None
        }
    });
    Err(BundleError::config(offending.map_or_else(
        || format!("providers.{name}.headers: {error}"),
        |header| format!("providers.{name}.headers: {header:?}: {error}"),
    )))
}

/// A custom instance's static HTTP headers, whose `Debug` prints the names and never a value.
///
/// A [`Selection`] is a public type that derives `Debug`, and a header's value is the one part of
/// it that a reader may have put something sensitive in despite being told not to. The
/// configuration and the adapter already render names only; this keeps the selection between
/// them from being the place a value reaches a log or a failed assertion.
#[derive(Clone, Default, PartialEq, Eq)]
struct InstanceHeaders(BTreeMap<String, String>);

impl core::fmt::Debug for InstanceHeaders {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

/// Builds the full selectable provider catalogue: built-ins first, then configured custom instances.
#[must_use]
pub fn catalogue_for(providers: &BTreeMap<String, CustomProviderConfig>) -> Vec<ProviderEntry> {
    let mut entries: Vec<ProviderEntry> = Provider::ALL
        .iter()
        .map(|provider| ProviderEntry {
            name: provider.name().to_owned(),
            credential_env: provider.env_var().to_owned(),
            plans: provider
                .plans()
                .iter()
                .map(|plan| PlanEntry {
                    name: plan.name.to_owned(),
                    model: plan.model.map(str::to_owned),
                    refused: plan.refusal.map(str::to_owned),
                })
                .collect(),
        })
        .collect();
    for (name, instance) in providers {
        let default_model = instance
            .model
            .clone()
            .or_else(|| instance.models.first().cloned());
        entries.push(ProviderEntry {
            name: name.clone(),
            credential_env: EnvBackend::variable(name),
            plans: vec![PlanEntry {
                name: DEFAULT_PLAN.to_owned(),
                model: default_model,
                refused: None,
            }],
        });
    }
    entries
}

/// Collects the offered models for a custom instance, default model first, deduplicated.
fn custom_models(instance: &CustomProviderConfig) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for model in instance.model.iter().chain(instance.models.iter()) {
        if seen.insert(model.as_str()) {
            models.push(model.clone());
        }
    }
    models
}

/// What a configuration resolves to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    provider: ProviderId,
    builtin_plan: Option<Plan>,
    plan_name: String,
    model: String,
    models: Vec<String>,
    endpoint: String,
    http_version: nanus_ports::HttpVersion,
    instance_max_tokens: Option<u32>,
    instance_context_budget: Option<u32>,
    instance_effort: Option<nanus_adapter_config::ReasoningEffort>,
    stream_usage: bool,
    headers: InstanceHeaders,
}

impl Selection {
    /// Resolves a configuration into the provider, plan, model, and endpoint a run
    /// will use.
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::Config`] for invalid custom provider definitions, for a provider or
    /// plan this build does not offer, for a plan it cannot use, for a missing model, and for an
    /// endpoint that is not absolute.
    pub fn resolve(config: &NanusConfig) -> Result<Self, BundleError> {
        validate_custom_providers(&config.providers)?;
        let Some(name) = config.provider.as_deref() else {
            return Self::resolve_builtin(config, DEFAULT_PROVIDER);
        };
        if let Some(provider) = Provider::parse(name) {
            return Self::resolve_builtin(config, provider);
        }
        if let Some(instance) = config.providers.get(name) {
            return Self::resolve_custom(config, name, instance);
        }
        let mut offered = Provider::names();
        offered.extend(config.providers.keys().map(String::as_str));
        Err(BundleError::config(format!(
            "unknown provider {name:?}: this build offers {}",
            offered.join(", ")
        )))
    }

    /// Resolves one of the five compiled-in providers.
    fn resolve_builtin(config: &NanusConfig, provider: Provider) -> Result<Self, BundleError> {
        let plan = Self::resolve_plan(config, provider)?;
        let endpoint = config
            .base_url
            .clone()
            .unwrap_or_else(|| plan.endpoint.to_owned());
        if !nanus_adapter_openai::valid_base_url(&endpoint) {
            return Err(BundleError::config(format!(
                "the endpoint {endpoint:?} is not an absolute http:// or https:// URL"
            )));
        }
        let model = config
            .model
            .clone()
            .or_else(|| plan.model.map(str::to_owned))
            .unwrap_or_else(|| provider.default_model().to_owned());
        if model.trim().is_empty() {
            return Err(BundleError::config(String::from("no model is configured")));
        }
        Ok(Self {
            provider: ProviderId::Builtin(provider),
            builtin_plan: Some(plan),
            plan_name: plan.name.to_owned(),
            model,
            models: provider
                .models()
                .iter()
                .map(|id| (*id).to_owned())
                .collect(),
            endpoint,
            http_version: config.http_version.to_port(),
            instance_max_tokens: None,
            instance_context_budget: None,
            instance_effort: None,
            stream_usage: true,
            headers: InstanceHeaders::default(),
        })
    }

    /// Resolves a configured `[providers.<name>]` instance.
    fn resolve_custom(
        config: &NanusConfig,
        name: &str,
        instance: &CustomProviderConfig,
    ) -> Result<Self, BundleError> {
        let plan = config.plan.as_deref().unwrap_or(DEFAULT_PLAN);
        if plan != DEFAULT_PLAN {
            return Err(BundleError::config(format!(
                "unknown plan {plan:?} for {name}: it offers {DEFAULT_PLAN}"
            )));
        }
        let endpoint = config
            .base_url
            .clone()
            .unwrap_or_else(|| instance.base_url.clone());
        if !nanus_adapter_openai::valid_base_url(&endpoint) {
            return Err(BundleError::config(format!(
                "the endpoint {endpoint:?} is not an absolute http:// or https:// URL"
            )));
        }
        let model = config
            .model
            .clone()
            .or_else(|| instance.model.clone())
            .or_else(|| instance.models.first().cloned())
            .ok_or_else(|| {
                BundleError::config(format!(
                    "no model is configured for provider {name:?}: set `model` or `models` under [providers.{name}]"
                ))
            })?;
        if !valid_model_id(&model) {
            return Err(BundleError::config(format!(
                "invalid model {model:?} for provider {name:?}"
            )));
        }
        Ok(Self {
            provider: ProviderId::Custom(name.to_owned()),
            builtin_plan: None,
            plan_name: DEFAULT_PLAN.to_owned(),
            model,
            models: custom_models(instance),
            endpoint,
            http_version: instance
                .http_version
                .unwrap_or(config.http_version)
                .to_port(),
            instance_max_tokens: instance.max_tokens,
            instance_context_budget: instance.context_budget,
            instance_effort: instance.reasoning_effort,
            stream_usage: instance.stream_usage,
            headers: InstanceHeaders(instance.headers.clone()),
        })
    }

    /// Resolves which plan is selected, refusing one this build cannot use.
    fn resolve_plan(config: &NanusConfig, provider: Provider) -> Result<Plan, BundleError> {
        let name = config.plan.as_deref().unwrap_or(DEFAULT_PLAN);
        let plan = provider.plan(name).ok_or_else(|| {
            let offered: Vec<&str> = provider.plans().iter().map(|plan| plan.name).collect();
            BundleError::config(format!(
                "unknown plan {name:?} for {provider}: it offers {}",
                offered.join(", ")
            ))
        })?;
        if let Some(refusal) = plan.refusal {
            return Err(BundleError::config(format!(
                "the {name:?} plan for {provider} is not usable by this build: {refusal}"
            )));
        }
        Ok(*plan)
    }

    /// Returns the default resolution, for a caller that has no configuration.
    #[must_use]
    pub fn default_for(provider: Provider) -> Self {
        let plan = *provider.default_plan();
        Self {
            provider: ProviderId::Builtin(provider),
            builtin_plan: Some(plan),
            plan_name: plan.name.to_owned(),
            model: plan
                .model
                .map_or_else(|| provider.default_model().to_owned(), str::to_owned),
            models: provider
                .models()
                .iter()
                .map(|id| (*id).to_owned())
                .collect(),
            endpoint: plan.endpoint.to_owned(),
            http_version: nanus_ports::HttpVersion::default(),
            instance_max_tokens: None,
            instance_context_budget: None,
            instance_effort: None,
            stream_usage: true,
            headers: InstanceHeaders::default(),
        }
    }

    /// Returns the selected provider identifier (built-in or custom instance).
    #[must_use]
    pub const fn provider(&self) -> &ProviderId {
        &self.provider
    }

    /// Returns the selected provider's name.
    #[must_use]
    pub fn provider_name(&self) -> &str {
        self.provider.name()
    }

    /// Returns the resolved HTTP transport version policy for this selection.
    #[must_use]
    pub const fn http_version(&self) -> nanus_ports::HttpVersion {
        self.http_version
    }

    /// Returns the plan name in force (`"api"` for custom instances).
    #[must_use]
    pub fn plan_name(&self) -> &str {
        &self.plan_name
    }

    /// Returns the compiled-in [`Plan`] when this selection is for a built-in provider.
    #[must_use]
    pub const fn builtin_plan(&self) -> Option<&Plan> {
        self.builtin_plan.as_ref()
    }

    /// Returns the model a request will name.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns the endpoint a request is posted to.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Returns whether this selection's provider accepts free-form `/model <id>` values.
    #[must_use]
    pub const fn allows_custom_models(&self) -> bool {
        self.provider.is_custom()
    }

    /// Returns the shape that endpoint serves, for the adapters that speak both.
    #[must_use]
    pub const fn protocol(&self) -> Protocol {
        match self.builtin_plan {
            Some(Plan {
                protocol: Some(protocol),
                ..
            }) => protocol,
            _ => Protocol::ChatCompletions,
        }
    }

    /// Returns the effort to start at for a built-in provider: the configuration's step when it
    /// names one, then the plan's own default, then the neutral default.
    #[must_use]
    pub fn effort(
        &self,
        configured: Option<nanus_adapter_config::ReasoningEffort>,
    ) -> nanus_ports::ReasoningEffort {
        let plan_effort = if self.provider == Provider::Zai
            && self.plan_name == DEFAULT_PLAN
            && (self.endpoint.trim_end_matches('/') != nanus_adapter_openai::ZAI_BASE_URL
                || !matches!(
                    self.model.as_str(),
                    "glm-5.4" | "glm-5.3-flashx" | "glm-5.3-flash" | "glm-5.3" | "glm-5.2"
                )) {
            None
        } else {
            self.builtin_plan.and_then(|plan| plan.effort)
        };
        configured
            .map(nanus_adapter_config::ReasoningEffort::to_port)
            .or(plan_effort)
            .unwrap_or_else(|| nanus_adapter_config::ReasoningEffort::default().to_port())
    }

    /// Returns the reasoning effort for a custom instance when explicitly configured (per-instance
    /// or top-level), or `None` when omitted. For built-in providers, returns `Some(self.effort)`.
    #[must_use]
    pub fn optional_effort(
        &self,
        configured: Option<nanus_adapter_config::ReasoningEffort>,
    ) -> Option<nanus_ports::ReasoningEffort> {
        if self.provider.is_custom() {
            self.instance_effort
                .or(configured)
                .map(nanus_adapter_config::ReasoningEffort::to_port)
        } else {
            Some(self.effort(configured))
        }
    }

    /// Returns `true` when `reasoning_effort` reaches this selection's provider.
    #[must_use]
    pub fn effort_applies(
        &self,
        configured: Option<nanus_adapter_config::ReasoningEffort>,
    ) -> bool {
        match self.provider {
            ProviderId::Builtin(provider) => provider.effort_applies(),
            ProviderId::Custom(_) => self.optional_effort(configured).is_some(),
        }
    }

    /// Returns the models a client may switch this run between.
    #[must_use]
    pub fn models(&self) -> &[String] {
        &self.models
    }

    /// Returns the account a credential is filed under.
    #[must_use]
    pub fn credential_account(&self) -> &str {
        self.builtin_plan
            .and_then(|plan| plan.credential)
            .map_or_else(|| self.provider.name(), |credential| credential.account())
    }

    /// Returns the environment variable a credential falls back to, when it has one.
    #[must_use]
    pub fn credential_env(&self) -> Option<Cow<'static, str>> {
        match &self.provider {
            ProviderId::Builtin(provider) => self
                .builtin_plan
                .and_then(|plan| plan.credential)
                .map_or_else(
                    || Some(Cow::Borrowed(provider.env_var())),
                    |credential| credential.env().map(Cow::Borrowed),
                ),
            ProviderId::Custom(name) => Some(Cow::Owned(EnvBackend::variable(name))),
        }
    }

    /// Returns `true` when this plan is reached with an authorization rather than a typed key.
    #[must_use]
    pub fn credential_is_oauth(&self) -> bool {
        self.builtin_plan
            .and_then(|plan| plan.credential)
            .is_some_and(PlanCredential::is_oauth)
    }

    /// Returns `true` when this selection requires a credential before issuing requests.
    ///
    /// All built-in providers require a credential; generic `openai-chat-completions` custom
    /// instances treat credentials as optional.
    #[must_use]
    pub const fn requires_credential(&self) -> bool {
        !self.provider.is_custom()
    }

    /// Returns the effective configured `max_tokens` for a request: per-instance override first,
    /// then top-level configuration.
    #[must_use]
    pub fn configured_max_tokens(&self, top_level: Option<u32>) -> Option<u32> {
        self.instance_max_tokens.or(top_level)
    }

    /// Returns the per-instance `context_budget` override, when set on `[providers.<name>]`.
    #[must_use]
    pub const fn instance_context_budget(&self) -> Option<u32> {
        self.instance_context_budget
    }

    /// Returns whether streaming requests send `stream_options.include_usage`.
    #[must_use]
    pub const fn stream_usage(&self) -> bool {
        self.stream_usage
    }

    /// Returns the validated custom HTTP headers configured for this instance.
    #[must_use]
    pub const fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers.0
    }

    /// Returns the selected model's documented maximum output tokens, or `None` for custom
    /// instances that have no declared provider ceiling.
    #[must_use]
    pub fn max_output_tokens(&self) -> Option<u32> {
        match self.provider {
            ProviderId::Builtin(Provider::DeepSeek) => {
                Some(self.deepseek_config().output_ceiling(&self.model))
            }
            ProviderId::Builtin(Provider::Anthropic) => Some(
                nanus_adapter_anthropic::model_max_output_tokens(&self.model),
            ),
            ProviderId::Builtin(Provider::Zai) => Some(
                self.compatible_config(Vendor::Zai)
                    .output_ceiling(&self.model),
            ),
            ProviderId::Builtin(Provider::OpenAi) => Some(
                self.compatible_config(Vendor::OpenAi)
                    .output_ceiling(&self.model),
            ),
            ProviderId::Builtin(Provider::Inception) => Some(
                self.compatible_config(Vendor::Inception)
                    .output_ceiling(&self.model),
            ),
            ProviderId::Custom(_) => None,
        }
    }

    /// Returns the selected model's documented context window, when its adapter has one.
    #[must_use]
    pub fn context_window_tokens(&self) -> Option<u32> {
        self.capabilities().context_window_tokens
    }

    /// Returns the selected model's documented limits, as the adapter that talks to it records them.
    #[must_use]
    pub fn capabilities(&self) -> nanus_ports::ModelCapabilities {
        match self.provider {
            ProviderId::Builtin(Provider::DeepSeek) => {
                self.deepseek_config().capabilities(&self.model)
            }
            ProviderId::Builtin(Provider::Anthropic) => {
                nanus_adapter_anthropic::AnthropicConfig::with_base_url(
                    &self.model,
                    "",
                    &self.endpoint,
                )
                .capabilities(&self.model)
            }
            ProviderId::Builtin(Provider::Zai) => self
                .compatible_config(Vendor::Zai)
                .capabilities(&self.model),
            ProviderId::Builtin(Provider::OpenAi) => self
                .compatible_config(Vendor::OpenAi)
                .capabilities(&self.model),
            ProviderId::Builtin(Provider::Inception) => self
                .compatible_config(Vendor::Inception)
                .capabilities(&self.model),
            ProviderId::Custom(_) => nanus_ports::ModelCapabilities::default(),
        }
    }

    /// A keyless `DeepSeek` configuration for this selection, for reading its facts.
    fn deepseek_config(&self) -> nanus_adapter_deepseek::DeepSeekConfig {
        nanus_adapter_deepseek::DeepSeekConfig::with_base_url(&self.model, "", &self.endpoint)
    }

    /// A keyless `OpenAI`-compatible configuration for this selection, on the plan's own wire.
    fn compatible_config(&self, vendor: Vendor) -> nanus_adapter_openai::OpenAiConfig {
        let mut config = nanus_adapter_openai::OpenAiConfig::with_base_url(
            vendor,
            &self.model,
            "",
            &self.endpoint,
        );
        config.set_protocol(self.protocol());
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> NanusConfig {
        NanusConfig::default()
    }

    /// Resolves a selection for `provider`, `plan` and `model`, which are expected to resolve.
    fn selected(provider: &str, plan: Option<&str>, model: &str) -> Selection {
        let config = NanusConfig {
            provider: Some(provider.to_owned()),
            plan: plan.map(str::to_owned),
            model: Some(model.to_owned()),
            ..config()
        };
        Selection::resolve(&config).unwrap_or_else(|error| panic!("{provider}: {error}"))
    }

    /// The limits an unset budget resolves to are the exact model's, as its adapter documents
    /// them, and a model, plan or endpoint with no evidence falls back rather than guessing.
    #[test]
    fn each_selected_model_reports_its_own_documented_limits() {
        let cases = [
            ("deepseek", None, "deepseek-flash", 393_216, Some(1_048_576)),
            (
                "deepseek",
                None,
                "deepseek-v4-pro",
                393_216,
                Some(1_048_576),
            ),
            (
                "anthropic",
                None,
                "claude-opus-5-5",
                128_000,
                Some(1_000_000),
            ),
            (
                "anthropic",
                None,
                "claude-fable-5-2",
                128_000,
                Some(1_000_000),
            ),
            (
                "anthropic",
                None,
                "claude-haiku-5-5",
                128_000,
                Some(1_000_000),
            ),
            ("anthropic", None, "claude-haiku-4-5-20251001", 64_000, None),
            ("zai", None, "glm-5.4", 131_072, Some(1_000_000)),
            ("zai", Some("coding"), "glm-5.4", 131_072, Some(1_000_000)),
            ("zai", None, "glm-5.3", 131_072, Some(1_000_000)),
            ("zai", Some("coding"), "glm-5.3", 131_072, Some(1_000_000)),
            ("openai", None, "gpt-6.3-astra", 128_000, Some(1_050_000)),
            ("openai", None, "gpt-6.2-sol", 128_000, Some(1_050_000)),
            ("openai", None, "gpt-6.1-terra", 128_000, Some(1_050_000)),
            ("openai", None, "gpt-6-astra", 128_000, Some(1_050_000)),
            ("inception", None, "mercury-3", 131_072, Some(1_000_000)),
            ("inception", None, "mercury-2.5", 65_536, Some(260_000)),
            ("inception", None, "mercury-2", 50_000, Some(128_000)),
        ];
        for (provider, plan, model, output, window) in cases {
            let selection = selected(provider, plan, model);
            assert_eq!(
                selection.max_output_tokens(),
                Some(output),
                "{provider} {model}"
            );
            assert_eq!(
                selection.context_window_tokens(),
                window,
                "{provider} {model}"
            );
        }
        // A proxy inherits no evidence, so it is the provider's fallback ceiling and no window.
        let proxy = Selection::resolve(&NanusConfig {
            base_url: Some(String::from("http://127.0.0.1:9")),
            ..config()
        })
        .unwrap_or_else(|error| panic!("a proxy resolves: {error}"));
        assert_eq!(proxy.max_output_tokens(), Some(DEEPSEEK_MAX_OUTPUT_TOKENS));
        assert_eq!(proxy.context_window_tokens(), None);
    }

    #[test]
    fn zai_api_defaults_to_native_max_without_changing_explicit_effort_or_coding() {
        let mut config = NanusConfig {
            provider: Some("zai".into()),
            ..config()
        };
        let selection = Selection::resolve(&config).expect("API selection");
        assert_eq!(selection.endpoint(), nanus_adapter_openai::ZAI_BASE_URL);
        assert_eq!(selection.effort(None), nanus_ports::ReasoningEffort::Max);
        assert_eq!(
            selection.effort(Some(nanus_adapter_config::ReasoningEffort::Medium)),
            nanus_ports::ReasoningEffort::Medium
        );
        config.plan = Some("coding".into());
        let selection = Selection::resolve(&config).expect("Coding selection");
        assert_eq!(
            selection.endpoint(),
            nanus_adapter_openai::ZAI_CODING_BASE_URL
        );
        assert_eq!(selection.effort(None), nanus_ports::ReasoningEffort::Medium);
        config.plan = None;
        config.base_url = Some("https://gateway.invalid/api/paas/v4".into());
        assert_eq!(
            Selection::resolve(&config).expect("gateway").effort(None),
            nanus_ports::ReasoningEffort::Medium
        );
        config.base_url = None;
        config.model = Some("glm-future".into());
        assert_eq!(
            Selection::resolve(&config)
                .expect("unknown model")
                .effort(None),
            nanus_ports::ReasoningEffort::Medium
        );
    }

    /// A configuration that names nothing runs the shipped default, and the model is
    /// the provider's own rather than a value the schema guessed.
    #[test]
    fn an_empty_configuration_resolves_to_the_default_provider() {
        let selection = Selection::resolve(&config()).expect("the default resolves");
        assert_eq!(*selection.provider(), Provider::DeepSeek);
        assert_eq!(selection.plan_name(), DEFAULT_PLAN);
        assert_eq!(selection.model(), "deepseek-flash");
        assert_eq!(selection.endpoint(), "https://api.deepseek.com");
        // The retired ids do not sneak back in through a default.
        assert_ne!(selection.model(), "deepseek-chat");
        assert_ne!(selection.model(), "deepseek-reasoner");
        assert_eq!(selection.credential_account(), "deepseek");
    }

    /// Naming a provider fills the host and the model from that provider, which is
    /// the whole reason a model is optional in the schema.
    #[test]
    fn naming_a_provider_supplies_its_host_and_model() {
        let openai = NanusConfig {
            provider: Some(String::from("openai")),
            ..config()
        };
        let selection = Selection::resolve(&openai).expect("openai resolves");
        assert_eq!(*selection.provider(), Provider::OpenAi);
        assert_eq!(selection.endpoint(), "https://api.openai.com/v1");
        assert_eq!(selection.model(), "gpt-6.3-astra");
        assert_eq!(
            selection.credential_env().as_deref(),
            Some("OPENAI_API_KEY")
        );

        let zai = NanusConfig {
            provider: Some(String::from("zai")),
            ..config()
        };
        let selection = Selection::resolve(&zai).expect("zai resolves");
        assert_eq!(*selection.provider(), Provider::Zai);
        assert_eq!(selection.model(), "glm-5.4");
        assert_eq!(selection.endpoint(), "https://api.z.ai/api/paas/v4");

        let anthropic = NanusConfig {
            provider: Some(String::from("anthropic")),
            ..config()
        };
        let selection = Selection::resolve(&anthropic).expect("anthropic resolves");
        assert_eq!(selection.model(), "claude-sonnet-5-5");
        assert_eq!(selection.endpoint(), "https://api.anthropic.com/v1");
        // And a provider that does not use the effort knob says so.
        assert!(!selection.effort_applies(None));

        let inception = NanusConfig {
            provider: Some(String::from("inception")),
            ..config()
        };
        let selection = Selection::resolve(&inception).expect("inception resolves");
        assert_eq!(*selection.provider(), Provider::Inception);
        assert_eq!(selection.endpoint(), "https://api.inceptionlabs.ai/v1");
        assert_eq!(selection.model(), "mercury-3");
        assert_eq!(selection.credential_account(), "inception");
        assert_eq!(
            selection.credential_env().as_deref(),
            Some("INCEPTION_API_KEY")
        );
        assert_eq!(selection.protocol(), Protocol::ChatCompletions);
        assert_eq!(selection.effort(None), nanus_ports::ReasoningEffort::Medium);
    }

    /// A plan changes the endpoint (z.ai's coding plan, `OpenAI`'s subscription) or the default
    /// model (`OpenAI`'s coding models), because that is what a plan is.
    #[test]
    fn a_plan_changes_the_endpoint_or_the_model() {
        let zai_coding = NanusConfig {
            provider: Some(String::from("zai")),
            plan: Some(String::from("coding")),
            ..config()
        };
        let selection = Selection::resolve(&zai_coding).expect("the coding plan resolves");
        assert_eq!(selection.endpoint(), "https://api.z.ai/api/coding/paas/v4");

        let zai_api = NanusConfig {
            provider: Some(String::from("zai")),
            ..config()
        };
        let selection = Selection::resolve(&zai_api).expect("the api plan resolves");
        assert_eq!(selection.endpoint(), "https://api.z.ai/api/paas/v4");

        // The subscription is a different host *and* a different credential.
        let openai_subscription = NanusConfig {
            provider: Some(String::from("openai")),
            plan: Some(String::from("subscription")),
            ..config()
        };
        let selection =
            Selection::resolve(&openai_subscription).expect("the subscription plan resolves");
        assert_eq!(
            selection.endpoint(),
            "https://chatgpt.com/backend-api/codex"
        );
        assert!(
            selection.credential_is_oauth(),
            "reached with an authorization"
        );
    }

    /// The subscription plan starts on `gpt-6.2-sol` at `high`; a step the configuration names
    /// wins, and the API plan keeps the neutral default.
    #[test]
    fn the_subscription_plan_defaults_to_sol_on_high_unless_a_step_is_named() {
        use nanus_adapter_config::ReasoningEffort as Configured;
        let subscription = NanusConfig {
            provider: Some(String::from("openai")),
            plan: Some(String::from("subscription")),
            ..config()
        };
        let selection = Selection::resolve(&subscription).expect("the plan resolves");
        assert_eq!(selection.model(), "gpt-6.2-sol");
        assert_eq!(selection.effort(None), nanus_ports::ReasoningEffort::High);
        // An explicit `medium` is a choice, not an absence, and it must survive.
        assert_eq!(
            selection.effort(Some(Configured::Medium)),
            nanus_ports::ReasoningEffort::Medium
        );
        let api = NanusConfig {
            provider: Some(String::from("openai")),
            ..config()
        };
        let selection = Selection::resolve(&api).expect("the api plan resolves");
        assert_eq!(selection.effort(None), nanus_ports::ReasoningEffort::Medium);
    }

    /// An explicit model or endpoint wins over the plan's, because the more specific
    /// instruction is the one a person typed.
    #[test]
    fn an_explicit_model_and_endpoint_win() {
        let config = NanusConfig {
            provider: Some(String::from("openai")),
            model: Some(String::from("gpt-5.6-luna")),
            base_url: Some(String::from("https://gateway.internal/v1")),
            ..config()
        };
        let selection = Selection::resolve(&config).expect("an override resolves");
        assert_eq!(selection.model(), "gpt-5.6-luna");
        assert_eq!(selection.endpoint(), "https://gateway.internal/v1");
    }

    /// Every failure names what is offered, because an error that lists the
    /// alternatives is one a reader can act on.
    #[test]
    fn an_unknown_provider_or_plan_is_refused_by_name() {
        let unknown = NanusConfig {
            provider: Some(String::from("gemini")),
            ..config()
        };
        let error = Selection::resolve(&unknown).expect_err("an unknown provider is refused");
        let rendered = error.to_string();
        assert!(rendered.contains("gemini"), "{rendered}");
        for name in Provider::names() {
            assert!(rendered.contains(name), "{rendered} omits {name}");
        }

        let unknown_plan = NanusConfig {
            provider: Some(String::from("anthropic")),
            plan: Some(String::from("coding")),
            ..config()
        };
        let error = Selection::resolve(&unknown_plan).expect_err("an unknown plan is refused");
        let rendered = error.to_string();
        assert!(rendered.contains("coding"), "{rendered}");
        assert!(rendered.contains("api"), "{rendered}");
    }

    /// The subscription is a usable plan now, and what it takes is an authorization
    /// rather than a key.
    #[test]
    fn the_subscription_resolves_and_authorizes() {
        let config = NanusConfig {
            provider: Some(String::from("openai")),
            plan: Some(String::from("subscription")),
            ..config()
        };
        let selection = Selection::resolve(&config).expect("the subscription plan resolves");
        assert_eq!(selection.plan_name(), "subscription");
        assert_eq!(
            selection.endpoint(),
            "https://chatgpt.com/backend-api/codex"
        );
        assert!(selection.credential_is_oauth());
        assert_eq!(selection.credential_account(), "openai:subscription");
        assert_eq!(selection.credential_env(), None);
        // The wire is the plan's, in the same row as the endpoint it belongs to.
        assert_eq!(selection.protocol(), Protocol::Responses);
    }

    /// Which wire a request takes is the plan's fact, not the credential's.
    ///
    /// The two travel together in the shipped table — the subscription is the endpoint that serves
    /// the Responses API *and* the plan that authorizes — so the point of reading the wire from the
    /// plan is that one cannot make the other's decision: an endpoint that serves one shape is
    /// described as such even when a `base_url` moves where it goes, and a plan that takes a key is
    /// not turned into a subscription by one.
    #[test]
    fn the_wire_comes_from_the_plan() {
        for provider in Provider::ALL {
            for plan in provider.plans() {
                let selection = Selection::resolve(&NanusConfig {
                    provider: Some(provider.name().to_owned()),
                    plan: Some(plan.name.to_owned()),
                    ..config()
                })
                .expect("every shipped plan resolves");
                assert_eq!(selection.plan_name(), plan.name);
                assert_eq!(
                    selection.protocol(),
                    plan.protocol.unwrap_or(Protocol::ChatCompletions),
                    "{} · {} resolves its own wire",
                    provider,
                    plan.name
                );
            }
        }
        let subscription = Selection::resolve(&NanusConfig {
            provider: Some(String::from("openai")),
            plan: Some(String::from("subscription")),
            // Pointed somewhere else, the plan still says which shape the request is: what a
            // `base_url` moves is where it goes, not what it is.
            base_url: Some(String::from("https://gateway.internal/v1")),
            ..config()
        })
        .expect("the subscription resolves through a gateway");
        assert_eq!(subscription.protocol(), Protocol::Responses);
        assert!(subscription.credential_is_oauth());

        let api = Selection::resolve(&NanusConfig {
            provider: Some(String::from("openai")),
            ..config()
        })
        .expect("the api plan resolves");
        assert_eq!(api.protocol(), Protocol::ChatCompletions);
        assert!(!api.credential_is_oauth());
        // A provider whose adapter has one shape of its own states none, rather than claiming the
        // `OpenAI` vocabulary for Anthropic's Messages API.
        assert_eq!(Provider::Anthropic.default_plan().protocol, None);
    }

    /// A relative endpoint would fail as a confusing transport error later, so it is
    /// refused where it is configured.
    #[test]
    fn a_relative_endpoint_is_refused() {
        let config = NanusConfig {
            base_url: Some(String::from("api.example.com")),
            ..config()
        };
        let outcome = Selection::resolve(&config);
        assert!(matches!(outcome, Err(BundleError::Config(_))));
    }

    /// Every provider names a distinct account and offers a plan, models, and a
    /// ceiling, so a key cannot be sent to the wrong place and a listing cannot be
    /// empty.
    #[test]
    fn every_provider_has_its_own_credential_and_models() {
        let mut accounts: Vec<&str> = Vec::new();
        for provider in Provider::ALL {
            assert!(!provider.models().is_empty(), "{provider} offers models");
            assert!(
                provider
                    .plans()
                    .iter()
                    .any(|plan| plan.name == DEFAULT_PLAN),
                "{provider} offers the default plan"
            );
            assert_eq!(provider.default_plan().name, DEFAULT_PLAN, "{provider}");
            assert!(provider.max_output_tokens() > 0, "{provider}");
            assert!(!accounts.contains(&provider.name()), "{provider} is unique");
            accounts.push(provider.name());
            for model in provider.models() {
                assert!(!model.is_empty(), "{provider} lists a real model");
            }
            // Every plan's own default model has to be one the agent offers, or a run under
            // that plan starts on an id a client cannot name and `SetModel` would refuse — and
            // the cycle, which treats an unknown current model as a fresh start, could leave it
            // and never return. A plan with no model of its own is a refusal, checked elsewhere.
            for plan in provider.plans() {
                if let Some(model) = plan.model {
                    assert!(
                        provider.models().contains(&model),
                        "{provider}'s {:?} plan resolves to {model}, which it does not offer",
                        plan.name
                    );
                }
            }
        }
        assert_eq!(accounts, Provider::names());
    }

    /// A part-named provider still answers what its default is, which is what a
    /// caller with no configuration relies on.
    #[test]
    fn a_default_selection_needs_no_configuration() {
        for provider in Provider::ALL {
            let selection = Selection::default_for(provider);
            assert_eq!(*selection.provider(), provider);
            assert_eq!(selection.model(), provider.default_model());
            assert!(!selection.endpoint().is_empty());
            assert!(
                selection.models().iter().any(|m| m == selection.model()),
                "{provider}'s default model is one it offers"
            );
        }
    }

    /// A plan may carry a credential of its own — a key or an authorization — and one that does not
    /// shares the provider's.
    #[test]
    fn a_plan_may_carry_its_own_credential() {
        // z.ai's coding subscription is a different key on a different host.
        assert_eq!(
            Provider::Zai.credential_account(Some("coding")),
            "zai:coding"
        );
        assert_eq!(
            Provider::Zai.credential_env(Some("coding")),
            Some("ZAI_CODING_API_KEY")
        );
        assert!(!Provider::Zai.credential_is_oauth(Some("coding")));
        // The API plan is the provider's own account, and so is an unset plan.
        assert_eq!(Provider::Zai.credential_account(Some("api")), "zai");
        assert_eq!(Provider::Zai.credential_account(None), "zai");
        assert_eq!(Provider::Zai.credential_env(None), Some("ZAI_API_KEY"));

        // OpenAI's subscription is an authorization: an account of its own, and no variable to name
        // because it is completed in a browser. The API plan shares the provider's key.
        assert_eq!(
            Provider::OpenAi.credential_account(Some("subscription")),
            "openai:subscription"
        );
        assert!(Provider::OpenAi.credential_is_oauth(Some("subscription")));
        assert_eq!(Provider::OpenAi.credential_env(Some("subscription")), None);
        assert_eq!(Provider::OpenAi.credential_account(Some("api")), "openai");
        assert!(!Provider::OpenAi.credential_is_oauth(Some("api")));

        // The account a selection resolves to follows the plan, so composition reads the right one.
        let subscription = Selection::resolve(&NanusConfig {
            provider: Some(String::from("openai")),
            plan: Some(String::from("subscription")),
            ..NanusConfig::default()
        })
        .expect("the subscription plan resolves");
        assert_eq!(subscription.credential_account(), "openai:subscription");
        assert_eq!(subscription.credential_env(), None);
        assert!(subscription.credential_is_oauth());

        // Every account a provider may be filed under is one the credential store accepts.
        for provider in Provider::ALL {
            for (account, _) in provider.accounts() {
                assert!(
                    nanus_adapter_secret::valid_account(account),
                    "{account} is a usable account name"
                );
            }
        }
        // And a listing shows them, so the name a plan is asked for is visible.
        let zai: Vec<&str> = Provider::Zai
            .accounts()
            .iter()
            .map(|(account, _)| *account)
            .collect();
        assert_eq!(zai, vec!["zai", "zai:coding"]);
        let openai: Vec<&str> = Provider::OpenAi
            .accounts()
            .iter()
            .map(|(account, _)| *account)
            .collect();
        assert_eq!(openai, vec!["openai", "openai:subscription"]);
    }
    /// A configuration selecting a custom instance that carries `headers`.
    fn with_headers(headers: &[(&str, &str)]) -> NanusConfig {
        let mut config = NanusConfig {
            provider: Some(String::from("gateway")),
            ..config()
        };
        config.providers.insert(
            String::from("gateway"),
            CustomProviderConfig {
                kind: nanus_adapter_config::CustomProviderKind::OpenAiChatCompletions,
                base_url: String::from("https://gateway.example/v1"),
                model: Some(String::from("some/model")),
                models: Vec::new(),
                max_tokens: None,
                context_budget: None,
                reasoning_effort: None,
                stream_usage: true,
                headers: headers
                    .iter()
                    .map(|(header, value)| ((*header).to_owned(), (*value).to_owned()))
                    .collect(),
                http_version: None,
            },
        );
        config
    }

    /// A selection is a public type that derives `Debug`, so its rendering is held to the rule
    /// the configuration and the adapter follow: a header is named and its value is not shown.
    #[test]
    fn a_selections_debug_names_custom_headers_and_never_their_values() {
        let config = with_headers(&[("X-Title", "value-that-must-stay-out"), ("X-Route", "eu")]);
        let selection = Selection::resolve(&config).expect("the instance resolves");
        let rendered = format!("{selection:?}");
        assert!(rendered.contains("X-Title"), "{rendered}");
        assert!(rendered.contains("X-Route"), "{rendered}");
        assert!(!rendered.contains("value-that-must-stay-out"), "{rendered}");
        // The other direction: the request still carries the value the rendering leaves out.
        assert_eq!(
            selection.headers().get("X-Title").map(String::as_str),
            Some("value-that-must-stay-out")
        );
        // And a built-in selection has none to show.
        let builtin = format!("{:?}", Selection::default_for(Provider::DeepSeek));
        assert!(builtin.contains("headers: []"), "{builtin}");
    }

    /// A refused header is named, so a reader with several knows which to fix, and its value is
    /// never part of the sentence.
    #[test]
    fn a_refused_header_is_named_and_its_value_is_never_shown() {
        // Each case is the headers configured and the name the refusal has to carry.
        type Headers = &'static [(&'static str, &'static str)];
        let cases: [(Headers, &str); 3] = [
            // An authentication header among acceptable ones.
            (
                &[("Authorization", "Bearer hidden-value"), ("X-Title", "ok")],
                "\"Authorization\"",
            ),
            // A value that is not HTTP header syntax.
            (
                &[("X-Title", "ok"), ("X-Trace", "hidden-value\nInjected: 1")],
                "\"X-Trace\"",
            ),
            // Two spellings of one name: the second is the one reported.
            (
                &[("X-Title", "hidden-value"), ("x-title", "hidden-value")],
                "\"x-title\"",
            ),
        ];
        for (headers, named) in cases {
            let error = Selection::resolve(&with_headers(headers))
                .expect_err("the header is refused")
                .to_string();
            assert!(error.contains("providers.gateway.headers"), "{error}");
            assert!(error.contains(named), "{error}");
            assert!(!error.contains("hidden-value"), "{error}");
        }

        // Too many is a refusal about the set, which has no one header to name.
        let many: Vec<(String, String)> = (0..=nanus_adapter_openai::MAX_EXTRA_HEADERS)
            .map(|index| (format!("X-Header-{index}"), String::from("hidden-value")))
            .collect();
        let many: Vec<(&str, &str)> = many
            .iter()
            .map(|(header, value)| (header.as_str(), value.as_str()))
            .collect();
        let error = Selection::resolve(&with_headers(&many))
            .expect_err("too many headers are refused")
            .to_string();
        assert!(error.contains("providers.gateway.headers"), "{error}");
        assert!(!error.contains("X-Header-0"), "{error}");
        assert!(!error.contains("hidden-value"), "{error}");

        // And headers that break no rule resolve.
        let accepted = with_headers(&[("HTTP-Referer", "https://example.com"), ("X-Title", "n")]);
        assert!(Selection::resolve(&accepted).is_ok());

        // Multi-fault: > 16 headers plus a forbidden header still reports a set-level refusal
        // without misattributing it to the forbidden header.
        let mut many_with_bad: Vec<(String, String)> = (0..nanus_adapter_openai::MAX_EXTRA_HEADERS)
            .map(|index| (format!("X-Header-{index}"), String::from("ok")))
            .collect();
        many_with_bad.push((String::from("Authorization"), String::from("Bearer hidden")));
        let many_refs: Vec<(&str, &str)> = many_with_bad
            .iter()
            .map(|(header, value)| (header.as_str(), value.as_str()))
            .collect();
        let error = Selection::resolve(&with_headers(&many_refs))
            .expect_err("too many headers with bad entry refused")
            .to_string();
        assert!(error.contains("at most 16"), "{error}");
        assert!(!error.contains("Authorization"), "{error}");
        assert!(!error.contains("hidden"), "{error}");

        // Multi-fault: a case-duplicate preceding an individually invalid header blames the
        // duplicate header, not the later invalid one.
        let dup_before_bad = with_headers(&[
            ("X-Alpha", "1"),
            ("x-alpha", "2"),
            ("z-bad", "bad\nhidden-val"),
        ]);
        let error = Selection::resolve(&dup_before_bad)
            .expect_err("duplicate before bad entry refused")
            .to_string();
        assert!(error.contains("duplicate"), "{error}");
        assert!(error.contains("\"x-alpha\""), "{error}");
        assert!(!error.contains("z-bad"), "{error}");
        assert!(!error.contains("hidden-val"), "{error}");
    }

    #[test]
    fn custom_provider_cannot_collide_with_oauth_derived_env_var_and_builtin_base_url_is_strict() {
        for name in ["openai-subscription", "openai_subscription"] {
            let mut config = NanusConfig {
                provider: Some(name.to_owned()),
                ..NanusConfig::default()
            };
            config.providers.insert(
                name.to_owned(),
                CustomProviderConfig {
                    kind: nanus_adapter_config::CustomProviderKind::OpenAiChatCompletions,
                    base_url: String::from("http://127.0.0.1:11434/v1"),
                    model: Some(String::from("qwen3")),
                    models: Vec::new(),
                    max_tokens: None,
                    context_budget: None,
                    reasoning_effort: None,
                    stream_usage: true,
                    headers: BTreeMap::new(),
                    http_version: None,
                },
            );
            let error = Selection::resolve(&config)
                .expect_err("OAuth derived env var collision must be refused")
                .to_string();
            assert!(error.contains("OPENAI_SUBSCRIPTION_API_KEY"), "{error}");
            assert!(error.contains("openai:subscription"), "{error}");
        }

        // Built-in base_url override uses the same strict URL check.
        for bad_url in [
            "http:///v1",
            "https://user:pass@api.openai.com/v1",
            "https://api.openai.com/v1?x=1",
        ] {
            let config = NanusConfig {
                provider: Some(String::from("openai")),
                base_url: Some(bad_url.to_owned()),
                ..NanusConfig::default()
            };
            assert!(
                Selection::resolve(&config).is_err(),
                "built-in base_url {bad_url:?} must be refused"
            );
        }
    }
}
