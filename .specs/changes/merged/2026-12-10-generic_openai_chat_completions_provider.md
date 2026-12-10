# Change: Generic OpenAI-compatible provider (`openai-chat-completions`)

**Status:** Merged · **Date:** 2026-12-10 · **Merged:** 2026-12-10 · **Owner:** Ant Stanley · **Target:** `nanus-adapter-config`, `nanus-adapter-openai`, `nanus-bundle`, `nanus-link`, `nanus-tui`, `nanus-cli`

Add a single generic provider type, `openai-chat-completions`, that users instantiate under one or more custom names in `config.toml` (`[providers.<name>]`). Each named instance speaks OpenAI Chat Completions (`/chat/completions`), defaults to `max_tokens` (omitted when unset), omits `reasoning_effort` unless explicitly configured, allows opting out of `stream_options` (`stream_usage = false`), accepts bounded non-secret custom HTTP headers (`[providers.<name>.headers]`), allows free-form `/model <any-id>` switching, treats credentials as optional (sending `Authorization: Bearer` when present and omitting the header when absent), and follows nanus's existing strict capability policy (legacy context everywhere; managed context and image input stay unsupported without exact evidence). Nothing in `nanus-domain`, `nanus-ports`, `nanus-kernel`, or `nanus-adapter-secret` changes, and neither `CONFIG_VERSION`, `SESSION_FORMAT_VERSION`, nor `PROTOCOL_VERSION` moves.

---

## Motivation

Today `nanus` supports five compiled-in providers (`deepseek`, `zai`, `anthropic`, `openai`, `inception`), each with a fixed endpoint, fixed model list, required credential, and vendor-specific wire rules. Reaching an OpenAI-compatible local server (Ollama, LM Studio, llama.cpp, vLLM) or hosted gateway/aggregator (OpenRouter, Groq, Together, Fireworks, corporate proxies) currently requires overriding `base_url` on `provider = "openai"`, which fails in five ways:

1. **One slot for all custom endpoints.** Top-level `base_url` holds a single URL and cannot define multiple selectable endpoints (for example, local `ollama` beside hosted `openrouter`) or switch between them with `/provider`.
2. **Mandatory credentials.** Every built-in provider requires a stored secret or environment variable, so keyless local servers fail composition unless given a dummy key.
3. **OpenAI-specific wire assumptions.** `Vendor::OpenAi` sends `max_completion_tokens`, always emits `reasoning_effort`, always sends `stream_options`, routes `gpt-5.6+` ids to `/responses`, and sets `strict: false` on tools. Compatible servers expect Chat Completions (`/chat/completions`), `max_tokens`, no unsolicited `reasoning_effort`, optional opt-out of `stream_options`, and sometimes attribution or routing headers (such as OpenRouter's `HTTP-Referer` and `X-Title`).
4. **Closed model lists.** Built-in providers restrict `/model` to a compiled-in list, whereas aggregators and local servers serve arbitrary model ids that change continuously.
5. **Shared secret account.** Piggybacking on `provider = "openai"` shares the `openai` credential account (`OPENAI_API_KEY`) instead of isolating each named endpoint under its own account.

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`docs/features.md`](../../../docs/features.md#model-providers) | Update five-provider and missing-credential statements; add named `[providers.<name>]` instances of type `openai-chat-completions`, wire defaults, `stream_usage`, custom headers, free-form `/model`, and strict capability boundaries. |
| [`docs/features.md`](../../../docs/features.md#credentials) | Update env-var list and account rules for optional custom-instance credentials (`<name>` / `<NAME>_API_KEY`). |
| [`docs/features.md`](../../../docs/features.md#configuration) | Update "flat TOML" phrasing, `provider` values, `max_tokens`/`reasoning_effort` defaults, and env-var table; add `[providers.<name>]` fields (including `stream_usage` and `headers`). |
| [`docs/features.md`](../../../docs/features.md#the-interface) | Update `/provider` summary to narrow the missing-credential key prompt to built-in providers (custom instances switch directly). |
| [`docs/tui.md`](../../../docs/tui.md#switching-models) | Update `/model <id>` refusal rule to allow free-form ids on providers with `allow_custom_models`. |
| [`docs/tui.md`](../../../docs/tui.md#switching-providers) | Update missing-credential rule so optional-credential custom instances switch directly without prompting for a key. |
| [`docs/status.md`](../../../docs/status.md#known-limits) | Update the providers bullet to record custom `openai-chat-completions` instances and their Chat-only, legacy-context-only limits. |
| [`SAFETY.md`](../../../SAFETY.md#secrets) | Update env-var bullet; add custom-instance credential isolation, omitted `Authorization` when unauthenticated, forbidden auth/transport headers, and redacted custom header values in diagnostics. |
| [`AGENTS.md`](../../../AGENTS.md#configuration-and-environment) | Update config-file phrasing from "flat TOML" to note nested `[providers.<name>]` tables, and add `<NAME>_API_KEY` to `<PROVIDER>_API_KEY`. |
| [`AGENTS.md`](../../../AGENTS.md#invariants-that-are-enforced-by-tests) | Add custom-provider invariants (optional credentials, Chat-only wire, strict capability refusal, header-value redaction). |
| [`AGENTS.md`](../../../AGENTS.md#how-to-make-common-changes) | Update "Add a model provider" to note `Vendor::Compatible`, `ProviderId`, and `[providers.<name>]`. |

---

## Proposed changes

### System shape

```text
config.toml
  provider = "ollama"
  [providers.ollama]
    type = "openai-chat-completions"
    base_url = "http://127.0.0.1:11434/v1"
    model = "qwen3-coder"
    models = ["qwen3-coder", "deepseek-r1:32b"]
    stream_usage = false
  [providers.openrouter]
    type = "openai-chat-completions"
    base_url = "https://openrouter.ai/api/v1"
    model = "qwen/qwen3-coder"
    max_tokens = 16384
    [providers.openrouter.headers]
      HTTP-Referer = "https://example.com"
      X-Title = "nanus"
       │
       ▼
nanus-bundle::provider
  ProviderId::{Builtin(Provider), Custom(String)}
  Selection::resolve(&config)
       │
       ├──▶ SecretPort::get("<name>") ──▶ Some(key) => Authorization: Bearer <key>
       │                                  None      => no Authorization header
       │                                  Err(e)    => BundleError::Credential(e)
       │                                               (UnconfiguredLlm in compose();
       │                                                Frame::Refused in switch())
       │
       ├──▶ nanus-link / nanus-tui
       │      AgentInfo / ProviderChanged carry allow_custom_models (default false)
       │      /model <any-id> accepted when allow_custom_models == true
       │
       └──▶ nanus-adapter-openai (Vendor::Compatible)
              POST <base_url>/chat/completions
              headers:          validated non-auth/non-transport extra headers
              stream_options:   sent when stream_usage == true (omitted when false)
              max_tokens:       sent only if configured (omitted otherwise)
              reasoning_effort: sent only if configured (omitted otherwise)
              capabilities:     ModelCapabilities::default() (Unknown / None)
              managed_support:  ManagedSupport::Unsupported
```

---

### C1. Configuration schema (`nanus-adapter-config`)

Keep `CONFIG_VERSION = 1`. Add two public types and one defaulted map field on `NanusConfig`:

```rust
/// The generic provider type a named `[providers.<name>]` entry speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CustomProviderKind {
    /// Generic OpenAI-compatible `/chat/completions` endpoint.
    #[serde(rename = "openai-chat-completions")]
    OpenAiChatCompletions,
}

/// One user-defined provider instance under `[providers.<name>]`.
///
/// `Debug` is implemented by hand so `headers` prints header names only and never header values,
/// keeping `NanusConfig`'s `Debug` output free of sensitive values and the `"secret"` substring.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomProviderConfig {
    /// Provider type. Required; currently only `"openai-chat-completions"`.
    #[serde(rename = "type")]
    pub kind: CustomProviderKind,
    /// Absolute `http://` or `https://` endpoint base URL (`/chat/completions` is appended).
    pub base_url: String,
    /// Default model id for this instance when top-level `model` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Model ids offered for `/model` and `Alt+P` switching on this instance (at most 32).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Optional per-instance output token limit sent as `max_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Optional per-instance prompt budget in estimated tokens (legacy whole-turn fitting).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_budget: Option<u32>,
    /// Optional per-instance reasoning effort sent as `reasoning_effort`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Whether requests include `stream_options: { "include_usage": true }`. Defaults to `true`.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub stream_usage: bool,
    /// Static non-secret HTTP headers added to every request for this instance (at most 16).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}
```

On `NanusConfig`:

```rust
    /// Named user-defined provider instances (`[providers.<name>]`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, CustomProviderConfig>,
```

Rules for `CustomProviderConfig`:

- **No credential field and redacted header values in `Debug`.** Neither `CustomProviderConfig` nor `NanusConfig` holds an API key, unknown keys inside `[providers.<name>]` (such as an accidental `api_key`) are ignored by serde rather than retained, no type or field name contains `"secret"`, and `CustomProviderConfig`'s manual `Debug` formats `headers` as sorted header names only (for example `["HTTP-Referer", "X-Title"]`), never values.
- **Deterministic order.** `BTreeMap` orders both custom instances and custom headers alphabetically in `nanus auth status`, `/provider` catalogues, HTTP requests, and error messages.
- **Zero-impact default.** `NanusConfig::default().providers` is empty and skipped during serialization, so existing `config.toml` files and serialized defaults remain byte-identical.

---

### C2. Generic vendor in `nanus-adapter-openai`

Add `Vendor::Compatible` to `Vendor` in `crates/nanus-adapter-openai/src/config.rs`:

| Method / behavior | `Vendor::Compatible` contract |
|---|---|
| `Vendor::as_str()` | `"openai-chat-completions"` |
| `Vendor::parse("openai-chat-completions")` | `Some(Vendor::Compatible)` |
| `Vendor::env_var()` | `"OPENAI_CHAT_COMPLETIONS_API_KEY"` (matches `EnvBackend::variable`) |
| `Vendor::default_base_url()` | `""` (no built-in host; caller must supply an absolute `http://` or `https://` URL) |
| `Vendor::models()` | `&[]` |
| `Vendor::output_token_field()` | `"max_tokens"` |
| `Vendor::effort_levels(_model)` | `&[]` |
| `Vendor::max_output_tokens()` | `u32::MAX` (no vendor-imposed output ceiling; `wire_max_tokens_for` omits `max_tokens` when unset and never clamps an explicit `set_max_tokens`) |

Changes to `OpenAiConfig`, `OpenAiLlm`, `wire`, `tool_support`, `managed`, `error`, and `response`:

1. **Optional `api_key` and `Authorization` header.**
   - `OpenAiConfig::validate` allows empty `api_key` when `vendor == Vendor::Compatible`. It continues to return `OpenAiError::MissingCredential` for `OpenAi`, `Zai`, and `Inception`.
   - `OpenAiConfig::validate` and `OpenAiLlm::new` require `base_url` to be non-empty and start with `"http://"` or `"https://"` followed by a non-empty host (no leading/trailing whitespace, no empty authority such as `"http:///v1"`), returning `OpenAiError::InvalidConfig { field: "base_url", .. }` before any HTTP call.
   - In `send()` (`crates/nanus-adapter-openai/src/lib.rs`), `.bearer_auth(&token)` is attached only when `!token.trim().is_empty()`. When empty, no `Authorization` header is sent. `nanus_ports::redact_failure` already treats an empty secret as a no-op.
2. **Optional `stream_options` (`stream_usage`).**
   - Add `stream_usage: bool` (default `true`) on `OpenAiConfig`, with `set_stream_usage(&mut self, enabled: bool)` and `stream_usage(&self) -> bool`.
   - In `wire::build_request`: insert `"stream_options": { "include_usage": true }` only when `config.stream_usage()` is `true`. When `false`, omit `"stream_options"` completely.
   - Built-in vendors leave `stream_usage` at `true` (byte-identical wire output).
3. **Bounded custom HTTP headers (`extra_headers`).**
   - Define bounds: `MAX_EXTRA_HEADERS: usize = 16`, `MAX_HEADER_NAME_BYTES: usize = 128`, `MAX_HEADER_VALUE_BYTES: usize = 1024`.
   - Add `extra_headers: Vec<(String, String)>` (default empty) on `OpenAiConfig`, with `set_extra_headers(&mut self, headers: impl IntoIterator<Item = (String, String)>) -> Result<(), OpenAiError>` and `extra_headers(&self) -> &[(String, String)]`.
   - `set_extra_headers` and `OpenAiConfig::validate` enforce:
     - Only `Vendor::Compatible` accepts non-empty `extra_headers` (built-in vendors refuse with `OpenAiError::InvalidConfig { field: "headers", .. }`).
     - Count `<= MAX_EXTRA_HEADERS`.
     - Each name is `1..=MAX_HEADER_NAME_BYTES` bytes and parses as `reqwest::header::HeaderName`.
     - Each value is `<= MAX_HEADER_VALUE_BYTES` bytes and parses as `reqwest::header::HeaderValue` (rejecting CR, LF, NUL, and control characters).
     - No case-insensitive duplicate header names.
     - No forbidden auth or transport-owned header names (case-insensitive): `authorization`, `proxy-authorization`, `cookie`, `host`, `content-type`, `content-length`, `accept`, `transfer-encoding`, `connection`, `chatgpt-account-id`, `session-id`.
   - `Debug` on `OpenAiConfig` renders only the header names (never their values), so even if a user places a sensitive token in a non-standard header, it never leaks into `tracing` logs.
   - In `send()` (`crates/nanus-adapter-openai/src/lib.rs`), attach each `(name, value)` to the `reqwest::RequestBuilder` before `.send()`. Because redirects remain disabled (`Policy::none()`), custom headers are never forwarded to another host.
4. **Optional `max_tokens` on the wire.**
   - `OpenAiConfig::new(Vendor::Compatible, model, api_key)` initializes `max_tokens` to `None`.
   - `OpenAiConfig::output_ceiling(model)` returns `u32::MAX` for `Vendor::Compatible` (from `Vendor::Compatible.max_output_tokens()`), so `effective_max_tokens_for(model)` never clamps an explicit `set_max_tokens(n)`.
   - Add `OpenAiConfig::wire_max_tokens_for(&self, model: &str) -> Option<u32>`:
     - For `Vendor::Compatible`: returns `self.max_tokens` (`None` when unset, `Some(n)` when explicitly configured via `set_max_tokens`).
     - For `Vendor::OpenAi | Vendor::Zai | Vendor::Inception`: returns `Some(self.effective_max_tokens_for(model))` (unchanged).
   - In `wire::build_request`: insert `config.vendor().output_token_field()` only when `request.max_tokens.or_else(|| config.wire_max_tokens_for(&request.model))` is `Some(tokens)`. When `None`, omit `max_tokens` from the JSON body.
5. **Optional `reasoning_effort` on the wire.**
   - Store `reasoning_effort: Option<ReasoningEffort>` inside `OpenAiConfig`:
     - `OpenAiConfig::new(Vendor::Compatible, ...)` initializes it to `None`.
     - `OpenAiConfig::with_base_url` (`config.rs:656–666`) guards the `crate::zai::default_effort(&config)` assignment with `if vendor != Vendor::Compatible` so `with_base_url(Vendor::Compatible, ...)` preserves `reasoning_effort: None`.
     - `OpenAiConfig::new` and `with_base_url` for `OpenAi`, `Zai`, and `Inception` continue to initialize `reasoning_effort` to `Some(crate::zai::default_effort(&config))` (unchanged).
   - Add `OpenAiConfig::configured_reasoning_effort(&self) -> Option<ReasoningEffort>` and `OpenAiConfig::clear_reasoning_effort(&mut self)`. Keep `OpenAiConfig::reasoning_effort(&self) -> ReasoningEffort` returning `unwrap_or(ReasoningEffort::Medium)` for backward compatibility with existing callers.
   - In `wire::build_request`:
     - For `Vendor::Compatible`, compute `let effort = request.reasoning_effort.or_else(|| config.configured_reasoning_effort());`. Insert `"reasoning_effort": effort.as_str()` only when `Some(effort)`; omit the key completely when `None`.
     - For `OpenAi`, `Zai`, and `Inception`, behavior is unchanged.
   - In `LlmPort` for `OpenAiLlm` when `vendor == Vendor::Compatible`:
     - `reasoning_effort(&self, _model)` returns `self.config.configured_reasoning_effort()` (`None` when unset, so sessions record `effort: None`).
     - `effort_levels(&self, _model)` returns `&[]` when `self.config.configured_reasoning_effort().is_none()`, and `&[ReasoningEffort::Minimal, ReasoningEffort::Low, ReasoningEffort::Medium, ReasoningEffort::High]` when explicitly configured.
6. **Chat Completions only.**
   - `protocol_for`: `Vendor::Compatible` never triggers `Protocol::responses_first(model)` even if the model name begins with `gpt-5.6` or `gpt-6`.
   - `check_protocol_preference` (`config.rs:527–552`): refuses `ProtocolPreference::Exact(Protocol::Responses)` for `Vendor::Compatible` with `LlmError::Unsupported { feature: "exact protocol is unsupported by the configured vendor/endpoint" }` (same arm as `Vendor::Zai | Vendor::Inception`).
   - `resolve_protocol` (`config.rs:515–525`): refuses a `Protocol::Responses` fallback (`set_protocol(Protocol::Responses)`) for `Vendor::Compatible` with `LlmError::Unsupported { feature: "openai-chat-completions has no Responses API" }` (same arm as `Vendor::Zai | Vendor::Inception`).
   - `cache_path`: `(Vendor::Compatible, Protocol::ChatCompletions)` uses `SystemCarrier::System`, `TailCarrier::Appended`, `system_breakpoint: false`, `head_breakpoint: false`, `cache_key: false`, `session_header: false`.
7. **Strict capability and function-schema policy.**
   - `OpenAiConfig::capabilities(&self, _model)` returns `ModelCapabilities::default()` (all limits `None`, `image_input: ImageInputSupport::Unknown`, `image_profile: None`).
   - `tool_support::support` returns `ToolCallSupport::Unknown`.
   - `managed::support` returns `ManagedSupport::Unsupported`.
   - `function_policy::validate` continues to refuse any explicit `function_strictness` when `vendor != Vendor::OpenAi`, so `tools` are encoded without a `strict` field.
   - `OpenAiLlm::new` continues to refuse `stateless_responses == true` when `vendor != Vendor::OpenAi`.
8. **Instance label in HTTP status errors.**
   - Add `provider_label: Option<String>` on `OpenAiConfig` with `set_provider_label(&mut self, label: impl Into<String>)` and `provider_label(&self) -> &str` (falling back to `self.vendor.as_str()`).
   - Change `OpenAiError::Status.provider` from `&'static str` to `std::borrow::Cow<'static, str>` and pass `config.provider_label()` into `Transport` and `response::decode`, so HTTP failures report `openrouter returned HTTP 429: ...` or `ollama returned HTTP 404: ...` while built-in vendors stay static and identically formatted.

---

### C3. Provider identity, catalogue types, validation, and resolution (`nanus-bundle::provider`)

Keep `pub enum Provider` (`Copy`, `Provider::ALL: [Provider; 5]`) unchanged for the five compiled-in providers. Introduce three public types:

```rust
/// Identifies any selectable provider: compiled-in or configured under `[providers.<name>]`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProviderId {
    /// One of the five compiled-in providers.
    Builtin(Provider),
    /// A named instance defined under `[providers.<name>]`.
    Custom(String),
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
```

Implement `Display`, `ProviderId::name(&self) -> &str`, `ProviderId::as_builtin(&self) -> Option<Provider>`, `ProviderId::is_custom(&self) -> bool`, and `PartialEq<Provider> for ProviderId`.

#### Custom instance name and definition validation

Define `MAX_CONFIGURED_MODELS: usize = 32` and `MAX_MODEL_ID_BYTES: usize = 256`. Add `validate_custom_providers(providers: &BTreeMap<String, CustomProviderConfig>) -> Result<(), BundleError>`, called at the start of `Selection::resolve`, `compose`, `nanus config`, and `nanus auth`:

| Check | Rule | Refusal |
|---|---|---|
| Name grammar | Length `1..=64`; starts with ASCII lowercase letter or digit (`a-z`, `0-9`); remaining bytes in `a-z`, `0-9`, `-`, `_`. Rejects `:`, `.`, `/`, `\`, whitespace, uppercase. | `BundleError::Config` naming the invalid provider key. |
| Built-in name collision | Name must not equal any `Provider::ALL` name (`deepseek`, `zai`, `anthropic`, `openai`, `inception`). | `BundleError::Config` stating built-in provider names cannot be redefined. |
| Environment variable collision | `EnvBackend::variable(name)` must not collide with any built-in provider or plan env var (`DEEPSEEK_API_KEY`, `ZAI_API_KEY`, `ZAI_CODING_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `INCEPTION_API_KEY`) or with another configured custom instance's derived env var (for example `my-vllm` beside `my_vllm`). | `BundleError::Config` naming both colliding providers and the shared env var. |
| `base_url` | Must match `http://<host>...` or `https://<host>...` with non-empty host and no leading/trailing whitespace or control characters. | `BundleError::Config` naming `providers.<name>.base_url`. |
| `model` | When `Some(m)`, `m == m.trim()`, non-empty, `<= 256` bytes, no control characters. | `BundleError::Config` naming `providers.<name>.model`. |
| `models` | Length `<= MAX_CONFIGURED_MODELS` (32); every entry passes the `model` rule above. | `BundleError::Config` naming `providers.<name>.models`. |
| `max_tokens` | When `Some(0)`, refused. | `BundleError::Config` naming `providers.<name>.max_tokens`. |
| `context_budget` | When `Some(0)`, refused. | `BundleError::Config` naming `providers.<name>.context_budget`. |
| `headers` | Passes C2's header bounds (`<= 16`, name `<= 128` B, value `<= 1024` B), HTTP name/value syntax, case-insensitive uniqueness, and forbidden-header checks. | `BundleError::Config` naming `providers.<name>.headers` and the offending header name (never its value). |

#### Selection resolution and API

Update `Selection` accessors to support both built-ins and custom instances uniformly:

- `provider(&self) -> &ProviderId`
- `provider_name(&self) -> &str`
- `plan_name(&self) -> &str` (returns `"api"` for custom instances, `plan.name` for built-ins)
- `builtin_plan(&self) -> Option<&Plan>` (replaces `plan(&self) -> &Plan`, because `Plan` carries `&'static str` endpoint/model fields that cannot hold dynamic custom values)
- `model(&self) -> &str`, `models(&self) -> &[String]`
- `allows_custom_models(&self) -> bool` (`true` for custom instances, `false` for built-ins)
- `endpoint(&self) -> &str`, `protocol(&self) -> Protocol`
- `credential_account(&self) -> &str`, `credential_env(&self) -> Option<Cow<'static, str>>`, `credential_is_oauth(&self) -> bool`, `requires_credential(&self) -> bool`
- `max_output_tokens(&self) -> Option<u32>` (`Some(ceiling)` for built-ins, `None` for custom instances)
- `configured_max_tokens(&self, top_level: Option<u32>) -> Option<u32>` (`instance.max_tokens.or(top_level)` for custom instances, `top_level` for built-ins)
- `instance_context_budget(&self) -> Option<u32>` (`instance.context_budget` for custom instances, `None` for built-ins)
- `optional_effort(&self, top_level: Option<nanus_adapter_config::ReasoningEffort>) -> Option<nanus_ports::ReasoningEffort>` (for custom instances: `instance.reasoning_effort.or(top_level).map(to_port)`)
- `stream_usage(&self) -> bool` (`instance.stream_usage` for custom instances, `true` for built-ins)
- `headers(&self) -> &BTreeMap<String, String>` (empty for built-ins)

Resolution rules when `config.provider` names a key in `config.providers`:

| Field | Resolution rule |
|---|---|
| `provider` | `ProviderId::Custom(name)` |
| `plan_name` | Only `"api"` (`DEFAULT_PLAN`) or `None`. Any other plan refuses with `"unknown plan {plan:?} for {name}: it offers api"`. |
| `endpoint` | Top-level `config.base_url` if `Some`, else `instance.base_url`. Must pass the absolute `http://` / `https://` non-empty-host check. |
| `model` | Top-level `config.model` if `Some`, else `instance.model`, else `instance.models.first()`. Must pass the model-id check; if absent, refuses with `BundleError::Config` naming `providers.<name>`. |
| `models` | `[instance.model (if Some), ..instance.models]`, deduplicated preserving first occurrence. (`ProviderSwitch::models` prepends active `selection.model()` if absent.) |
| `credential_account` | `name` (the instance name itself). |
| `credential_env` | `Some(Cow::Owned(nanus_adapter_secret::EnvBackend::variable(&name)))`. |
| `requires_credential` | `false` (`true` for all built-in providers). |
| `protocol` | `Protocol::ChatCompletions`. |

When `config.provider` matches neither `Provider::ALL` nor `config.providers`, `Selection::resolve` returns `BundleError::Config` listing both the built-in names and all configured custom instance names.

---

### C4. Composition, held-step runner budget, switching, `read_video`, and cache audit (`nanus-bundle`)

1. **Optional credential resolution (`compose.rs`).**
   - `resolve_credential` returns `Result<Option<Secret>, BundleError>`:
     - When `selection.requires_credential()` is `true` (all built-ins): identical to today — missing/blank returns `Err(BundleError::Credential(...))`, present returns `Ok(Some(secret))` (with OAuth renewal when `credential_is_oauth()`).
     - When `selection.requires_credential()` is `false` (`openai-chat-completions` instances):
       - `secrets.get(account)` returns `Ok(Some(secret))` (non-blank) -> `Ok(Some(secret))`.
       - `secrets.get(account)` returns `Ok(None)` or blank -> `Ok(None)`. `compose()` succeeds with `configured() == true`; no `UnconfiguredLlm` placeholder is installed.
       - `secrets.get(account)` returns `Err(error)` (for example, a locked keychain or unreadable file) -> `resolve_credential` returns `Err(BundleError::Credential(...))` naming the store error and account so an unreadable key is never silently dropped. Consistent with built-ins (`compose.rs:791–800`), `compose()` converts `Err(BundleError::Credential)` into `Ok(Pending)` with `configured() == false` and an `UnconfiguredLlm` placeholder that surfaces the store error on the first request (`nanus run` fails on that request; `nanus tui` opens so the user can diagnose or switch), while `ProviderSwitch::switch` returns `Err(BundleError::Credential)` directly (`Frame::Refused`).
2. **Building `Vendor::Compatible` (`compose::build_llm`).**
   - Change `build_llm` signature to take `key: Option<&Secret>` (asserting `key.is_some()` / returning `BundleError::Credential` for built-ins).
   - For `ProviderId::Custom`:
     - Build `OpenAiConfig::with_base_url(Vendor::Compatible, selection.model(), key.map_or("", Secret::expose), selection.endpoint())`.
     - Call `adapter.set_provider_label(selection.provider_name())`, `adapter.set_protocol(Protocol::ChatCompletions)`, `adapter.set_stream_usage(selection.stream_usage())`, and `adapter.set_extra_headers(selection.headers().iter().map(|(k, v)| (k.clone(), v.clone())))?`.
     - Do not set `function_strictness`.
     - If `selection.configured_max_tokens(config.max_tokens)` is `Some(n)`, call `adapter.set_max_tokens(n)`. Otherwise leave unset so `max_tokens` is omitted on the wire.
     - If `selection.optional_effort(config.reasoning_effort)` is `Some(effort)`, call `adapter.set_reasoning_effort(effort)`. Otherwise leave unset (`None`) so `reasoning_effort` is omitted on the wire.
   - In `Pending::start` (`compose.rs:367–369`), apply `self.remembered_effort` only when `!runner.effort_levels(self.selection.model()).is_empty()`, so removing `reasoning_effort` from a custom instance in `config.toml` cannot leave a stale remembered effort pinned on the runner with no effort steps to clear it.
3. **Per-instance `context_budget` with held-step queueing (`agent_loop.rs`, `agent_loop/selection.rs`, `compose.rs`).**
   - Add `context_budget_override: Cell<Option<u32>>` on `AgentRunner` and a queued `context_budget: Option<Option<u32>>` slot inside `agent_loop::selection::Selection` (`crates/nanus-bundle/src/agent_loop/selection.rs:10`).
   - Add `AgentRunner::set_context_budget(&self, budget: Option<u32>)`: if `!self.selection.context_budget(budget)`, update `self.context_budget_override.set(budget)` immediately; otherwise queue it behind the active step hold and apply it atomically when the last hold drops (alongside queued `llm`, `model`, and `effort`).
   - In `AgentRunner::context_budget(&self)` and `AgentRunner::prompt_budget(&self)`: when `self.context_budget_override.get()` is `Some(budget)`, return `budget`; otherwise preserve the existing `model_limits()` / `self.config.context_budget` behavior.
   - In `build_runner`: if top-level `config.context_budget` is `None`, still enable `with_model_context_budget()` so switching later to a built-in provider uses its documented window; apply `runner.set_context_budget(selection.instance_context_budget())`.
   - In `ProviderSwitch::switch`: after `set_llm`, `set_model`, and `set_effort(None)`, call `self.runner.set_context_budget(selection.instance_context_budget())`.
4. **Generalizing `ProviderSwitch` (`compose.rs`).**
   - Expose string-addressed provider operations:
     - `catalogue(&self) -> Vec<ProviderEntry>` returning all 5 built-in providers followed by all configured custom instances in `BTreeMap` order.
     - `has_provider(&self, name: &str) -> bool`.
     - `allows_custom_models(&self) -> bool`.
     - `requires_credential(&self, provider: &str, plan: Option<&str>) -> bool`.
     - `credential_is_oauth(&self, provider: &str, plan: Option<&str>) -> bool`.
     - `credential_env(&self, provider: &str, plan: Option<&str>) -> Option<String>`.
     - `has_credential(&self, provider: &str, plan: Option<&str>) -> bool`.
     - `set_credential(&self, provider: &str, plan: Option<&str>, key: &str) -> Result<(), BundleError>`.
     - `switch(&self, provider: &str, plan: Option<&str>) -> Result<Vec<String>, BundleError>`.
   - `switched_config` preserves `startup.providers` unchanged, clears top-level `base_url` whenever `!LastSelection::same_route(startup, provider, plan)`, clears top-level `model`, and sets `provider` and `plan`.
   - Update `ProviderSwitch::adapter_for` (`compose.rs:580–588`) for `Option<Secret>`.
5. **`read_video` (`video.rs`).**
   - `analysis_model(&ProviderId::Custom(_))` returns `None` (no verified image evidence; refuses with the existing guidance naming `anthropic`, `openai`, or `deepseek`).
   - `protocol_of(&ProviderId::Custom(_), ..)` returns `"chat-completions"`.
   - Update `video.rs:101` for `Selection::max_output_tokens() -> Option<u32>` (`if let Some(ceiling) = selection.max_output_tokens()`).
6. **Cache audit (`compose/audit.rs`).**
   - `keyless_llm` handles `ProviderId::Custom(_)` using `Vendor::Compatible` with `None` key and the instance's configuration (`base_url`, `stream_usage`, `headers`, `max_tokens`, `reasoning_effort`).
   - `StockAuditRoutes::route_configs` keeps custom instances' own endpoint rather than clearing `base_url` to `None` when the route is the custom instance.
   - `StockAuditRoutes::managed` resolves custom provider names from `self.config.providers` (and notes managed context is unsupported for them); `StockAuditRoutes::legacy` matches models offered by configured custom instances as well as built-ins (and falls back to the configured custom provider when a free-form model id was recorded). Update the `audit.rs:398` test helper for `Option<&Secret>`.

---

### C5. Link protocol, link server, and TUI (`nanus-link`, `nanus-tui`)

#### Protocol (`nanus-link/src/protocol.rs`)

No `PROTOCOL_VERSION` bump. Add one defaulted boolean field to both `AgentInfo` and `Frame::ProviderChanged`:

```rust
    /// Whether the active provider accepts free-form model ids beyond `models`.
    ///
    /// Defaulted to `false` on the way in and omitted when `false`, so an older peer's frames
    /// decode identically and built-in providers keep byte-identical frames.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub allow_custom_models: bool,
```

#### Link server (`nanus-link/src/server.rs`)

- Define `MAX_OFFERED_MODELS: usize = 64` (strictly greater than `MAX_CONFIGURED_MODELS = 32` plus at most two distinct configured/top-level default model ids, leaving at least 30 slots for dynamic free-form models). Track `configured_models: Cell<usize>` on `Agent` (set on construction and whenever `set_models` runs on a provider switch).
- `Agent::info()` builds `AgentInfo.providers` from `self.switch.as_ref().map_or_else(builtin_catalogue, |switch| switch.catalogue())`, emitting one `ProviderInfo` per configured custom instance after the five built-in providers:
  - `name`: instance name (for example `"ollama"`).
  - `credential_env`: `EnvBackend::variable(&name)` (for example `"OLLAMA_API_KEY"`).
  - `plans`: `[PlanInfo { name: "api", model: instance.default_model(), refused: None }]`.
- `Agent::info()` and `Registry::broadcast_provider` populate `allow_custom_models` from `switch.allows_custom_models()` (`false` when no switch or on a built-in provider; `true` on a custom `openai-chat-completions` instance).
- `set_provider` and `set_credential`:
  - When `registry.agent.switch()` is `None`, still validate `Provider::parse(provider)` first so the existing refusal for an unknown provider on a switch-less agent is preserved (`"unknown provider: ..."`) before `"this agent cannot change provider"`.
  - When a switch is present, resolve `provider` via `switch.has_provider(provider)`.
  - When `switch.requires_credential(provider, plan)` is `false`, skip the `has_credential` / `Frame::NoCredential` check and call `switch.switch(provider, plan)` directly. OAuth authorization (`authorize(&switch, frames, builtin, plan)` at `server.rs:3001`) remains gated on `Provider::parse(provider)` (custom instances are never OAuth).
  - If `switch.switch` fails (for example, missing default model or unreadable secret store), return `Frame::Refused` with the error message.
- `set_model`:
  - When `registry.agent.allow_custom_models()` is `false`: unchanged — refuses any id not in `registry.agent.models()`.
  - When `registry.agent.allow_custom_models()` is `true`: accepts any valid free-form model id (`!model.is_empty() && model.trim() == model && model.len() <= 256 && !model.chars().any(char::is_control)`). Refuses blank, padded, control-character, or oversized ids with `Frame::Refused`.
  - When a new free-form model id is accepted and not already in `registry.agent.models()`, appends it to `registry.agent.models`; if `len == MAX_OFFERED_MODELS`, removes the oldest dynamic entry at index `configured_models` (never evicting configured entries) before appending.
  - Broadcasts `Frame::ModelChanged`, broadcasts `Frame::EffortChanged` when effort applies, and persists the model to `selection.toml`.

#### Interface (`nanus-tui`)

- `ViewState` (`crates/nanus-tui/src/view.rs`): add `pub allow_custom_models: bool` (default `false`) and `pub configured_models: usize` (default `0`, pure view state compatible with `--no-default-features`).
- `SessionSource` and `Remote` (`crates/nanus-tui/src/runtime.rs`): expose `fn allow_custom_models(&self) -> bool` (default `false`), read from `AgentInfo.allow_custom_models` on connect and applied to `view.allow_custom_models` (with `view.configured_models = view.models.len()`).
- `apply` (`crates/nanus-tui/src/runtime.rs`): destructure `allow_custom_models` in `Frame::ProviderChanged` and update `view.allow_custom_models` and `view.configured_models = models.len()` inside `apply_provider_changed`.
- `switch_model(Some(named), ...)` (`crates/nanus-tui/src/runtime.rs:2087`):
  - When `view.allow_custom_models` is `false`: unchanged — refuses any id not in `view.models`.
  - When `view.allow_custom_models` is `true`: accepts any valid non-empty trimmed id (`<= 256` bytes, no control characters) even if absent from `view.models`, updates `view.model`, and sends `Request::SetModel { model: named }`. `Alt+P` (`switch_model(None, ...)`) continues to cycle `view.models`.
- `apply_model_changed(model, view)` (`crates/nanus-tui/src/runtime.rs:5193`):
  - When `view.allow_custom_models` is `true`: if `!view.models.contains(&model)`, append `model` to `view.models` using the same bounded eviction rule as the server (evicting index `view.configured_models` when `view.models.len() >= 64` and `view.configured_models < view.models.len()`), and if `!view.model_efforts.contains_key(&model)`, inherit the active instance's effort steps from an existing entry in `view.model_efforts` (if any) before calling `view.refresh_effort_levels()`.
- Because `ProviderInfo.plans.len() == 1`, `provider_choices` already renders each custom instance as a single row labelled `<name>` in `/provider`.

---

### C6. CLI (`nanus-cli`)

- `nanus auth set <provider>`, `nanus auth clear <provider>`, `nanus auth login <provider>`, and `nanus auth status` validate `config.providers` from the loaded `NanusConfig` and resolve custom instance names alongside built-in providers:
  - `nanus auth set <custom>` (or `<custom>:api`) stores a key under account `<custom>`.
  - `nanus auth clear <custom>` removes the stored key under `<custom>`; when none is stored (`cli.rs:1782`), falls back to `EnvBackend::variable(account)` for custom accounts so the shell-unset message names `<NAME>_API_KEY` instead of an empty string.
  - `nanus auth login <custom>` refuses with `<custom> is reached with an optional key, not an authorization: run nanus auth set <custom>`.
  - `nanus auth status` lists every built-in account first, then every configured custom instance in alphabetical order:
    `  <name>: <set|not set|not readable (...)>  (optional; fallback <NAME>_API_KEY)`.
- `nanus config` renders custom instances accurately:
  - `provider: <name> (plan api, type openai-chat-completions)`
  - `max tokens`: `<n> (no declared provider ceiling)` when configured (instance or top-level), or `unset (provider default; not sent)` when unset.
  - `context budget` (`cli.rs:2138`): consults `selection.instance_context_budget().or(config.context_budget)` before falling back to `context_window_tokens()` / `DEFAULT_CONTEXT_BUDGET`.
  - `reasoning effort`: for custom instances, apply `remembered_effort` only when `selection.optional_effort(config.reasoning_effort).is_some()` (matching `Pending::start` in C4.2): print `<step>` when explicitly configured (or remembered over an instance that has effort steps), and `unset (not sent to <name>)` when `reasoning_effort` is unset even if `selection.toml` holds a stale effort.
  - `stream usage`: printed for custom instances: `on` or `off (stream_options omitted)`.
  - `headers`: printed for custom instances when non-empty as header **names only** (never values), for example `headers: HTTP-Referer, X-Title`.
  - `credential`: `<state> for <name> (optional; fallback <NAME>_API_KEY)`.

---

### Canonical documentation deltas

#### `docs/features.md` → `## Model providers` (Modify)

Replace lines 264–266 ("Five providers, selected with `provider`…") with:

> Five built-in providers plus any number of named `openai-chat-completions` instances defined under `[providers.<name>]`, selected with `provider` in the configuration. Each is an adapter that implements `LlmPort`, and nothing in the tools, the domain, or the loop knows which one is in use.

Replace lines 426–431 ("An agent whose provider has no credential still starts…") with:

> - **An agent whose built-in provider has no credential still starts.** The composition substitutes a placeholder adapter that names the model that would answer and reports the missing credential on the first request, so the interface opens and the reader can configure a provider with `/provider` rather than being refused the program. Custom `openai-chat-completions` instances treat credentials as optional: when no credential is stored they compose ready and omit the `Authorization` header, and only a secret-store read error falls back to the placeholder. Every other failure to compose still refuses. See [switching providers](tui.md#switching-providers).

Add under `## Model providers`:

> - **Generic `openai-chat-completions` instances (`[providers.<name>]`).** A configuration may define multiple named instances of `type = "openai-chat-completions"`, each with its own `base_url`, optional `model` and `models` list (up to 32), optional `max_tokens`, `context_budget`, and `reasoning_effort`, optional `stream_usage = false` to omit `stream_options`, and up to 16 validated non-secret static HTTP headers under `[providers.<name>.headers]`. Every instance speaks Chat Completions (`/chat/completions`) only and never routes to the Responses API. `max_tokens` and `reasoning_effort` are omitted on the wire unless explicitly configured, `/model <id>` accepts free-form model ids while `Alt+P` cycles the offered list, and credentials are optional (`<name>` / `<NAME>_API_KEY`). Custom instances carry no declared model limits, image profile, or managed-context evidence, so legacy context fitting applies while managed context, `read_image`, and `read_video` analysis refuse before HTTP.

#### `docs/features.md` → `## Credentials` (Modify)

Replace lines 477–481 ("A chain of stores…") and lines 485–487 ("The account names what the key is for…") with:

> - **A chain of stores**, tried in order: the macOS keychain, a `0600` file under `<nanus home>/secrets/`, then the provider's environment variable (`DEEPSEEK_API_KEY`, `ZAI_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `INCEPTION_API_KEY`, or `<NAME>_API_KEY` for a configured `[providers.<name>]` instance). The first store holding a value answers, and a store that cannot answer — a locked keychain on a detached service — does not hide a value another store holds.
> - **The account names what the key is for**: the provider's name, a custom instance's name (`<name>` under `[providers.<name>]`), or the provider and plan joined for a plan with a key of its own (`zai:coding`), so a key stored for one provider, plan, or custom instance can never be sent to another. Custom `openai-chat-completions` instances treat credentials as optional and send no `Authorization` header when none is stored.

#### `docs/features.md` → `## Configuration` (Modify)

Replace lines 547–550 ("A flat TOML file…") with:

> A TOML file at `<platform config dir>/nanus/config.toml` — flat top-level keys plus optional `[providers.<name>]` tables for named custom instances — every field defaulted, with a real `config_version` migration chain. Unknown keys are ignored, and there is no field that can hold a credential. See [configuration](../crates/nanus-adapter-config).

Update the `provider`, `max_tokens`, and `reasoning_effort` rows (lines 560, 564–565) and append the `[providers.<name>]` rows in the configuration table (`| Field | Default | Values |`):

> | Field | Default | Values |
> |---|---|---|
> | `provider` | `deepseek` | `deepseek`, `zai`, `anthropic`, `openai`, `inception`, or any `<name>` defined under `[providers.<name>]` |
> | `max_tokens` | the model's output ceiling (omitted for custom instances) | per-response budget, capped at the model's ceiling for built-ins |
> | `reasoning_effort` | the plan's default, then `medium` (omitted for custom instances) | `minimal`, `low`, `medium`, `high` |
> | `providers.<name>.type` | required | `"openai-chat-completions"` |
> | `providers.<name>.base_url` | required | absolute `http://` or `https://` base URL (`/chat/completions` is appended) |
> | `providers.<name>.model` | none | default model id for `<name>` when top-level `model` is absent |
> | `providers.<name>.models` | `[]` | up to 32 model ids offered for `Alt+P` and `/model`; `/model <any-id>` also accepts free-form ids |
> | `providers.<name>.max_tokens` | none | output token cap sent as `max_tokens`; overrides top-level `max_tokens` (omitted when neither is set) |
> | `providers.<name>.context_budget` | none | prompt budget in estimated tokens for legacy fitting; overrides top-level `context_budget` |
> | `providers.<name>.reasoning_effort` | none | `minimal`, `low`, `medium`, `high`; overrides top-level `reasoning_effort` (omitted when neither is set) |
> | `providers.<name>.stream_usage` | `true` | `true` sends `stream_options: { "include_usage": true }`; `false` omits `stream_options` |
> | `providers.<name>.headers` | `{}` | up to 16 static non-secret HTTP headers (`name = "value"`); auth and transport-owned headers are refused |

Add one row to the environment variables table (after `INCEPTION_API_KEY`, line 603):

> | `<NAME>_API_KEY` | Optional credential for a configured `[providers.<name>]` instance (non-alphanumeric characters become `_`, uppercased). |

#### `docs/features.md` → `## The interface` (Modify)

Replace lines 739–742 ("Switching provider at runtime…") with:

> - **Switching provider at runtime** (`/provider`): a chooser over the providers and plans the agent offered, or a named one. A built-in provider with no credential is answered with the question of whether to store a key, and the key is filed by the agent, which owns the store; custom `openai-chat-completions` instances treat credentials as optional and switch directly without prompting. A change rebuilds only the model adapter, so the conversation survives it.

#### `docs/tui.md` → `### Switching models` (Modify)

Replace lines 766–770 ("because which models exist is a decision of the composition…") with:

> from the agent's handshake rather than from the interface, because which models exist is a decision of the composition — an interface that cycled a list of its own would offer models the agent refuses. For built-in providers the agent refuses an id it does not offer with a sentence naming the ones it does; for custom `openai-chat-completions` instances (`allow_custom_models = true`), `/model <id>` accepts any valid model id directly while `Alt+P` and `/model` cycle the offered list. A session that offers nothing to switch to, which is every recording, says so rather than drawing a list nobody would honour.

#### `docs/tui.md` → `### Switching providers` (Modify)

Replace lines 810–815 ("A provider with no credential asks before it refuses…") with:

> **A built-in provider with no credential asks before it refuses.** Choosing a built-in provider whose key is not configured answers with a question rather than an error: store a key now? `y` or `Enter` opens a masked field, the key is typed and `Enter` stores it, and the switch is retried. The key travels the local socket to the agent, which owns the credential store, and is written there — it is never echoed back, never drawn, and never kept in the interface once it has been sent. `n` or `Esc` cancels, and the provider stays what it was. Custom `openai-chat-completions` instances treat credentials as optional and switch directly without prompting; when an endpoint requires a key, store it with `nanus auth set <name>` or `<NAME>_API_KEY`.

#### `docs/status.md` → `## Known limits` (Modify)

Replace lines 110–117 ("Five providers, every plan they ship usable…") with:

> - **Five built-in providers, every plan they ship usable, plus named `openai-chat-completions` instances.** `deepseek`, `zai` (its API and a coding plan with a key of its own), `anthropic`, `openai` (its API and a `ChatGPT` subscription authorized over OAuth, which speaks the Responses API through an encoder of its own) and `inception` (Mercury's OpenAI-compatible chat models, text-only) all run; on the API plan, `gpt-5.6` and later models are sent to the Responses API too, chosen per request. The subscription backend refuses an output ceiling, so none is sent there, and its plan starts on `gpt-6.1-sol` at `high`. Opus/Sonnet 5.5 and Fable 5.1 request adaptive thinking; Opus/Sonnet 5.5 preserve signed blocks for unchanged-prefix replay. User-defined `[providers.<name>]` instances of type `openai-chat-completions` speak Chat Completions only, treat credentials as optional, omit `max_tokens` and `reasoning_effort` unless configured, support `stream_usage = false`, custom non-secret headers, and free-form `/model <id>`, and stay legacy-context-only with `Unknown` image/tool metadata and no managed-context support.

#### `SAFETY.md` → `## Secrets` (Modify)

Replace lines 201–206 ("The stores are tried in order…") with:

> - The stores are tried in order: **the macOS keychain**, then **a `0600` file** under `<nanus home>/secrets/` (its directory is `0700`), then **the provider's environment variable** (`DEEPSEEK_API_KEY`, `ZAI_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `INCEPTION_API_KEY`, or `<NAME>_API_KEY` for a configured `[providers.<name>]` instance). The first store holding a value answers. A store that cannot answer — a locked keychain on a detached service — does not hide a value another store holds, which is the case a service actually runs in.

Add under `## Secrets`:

> - **Named custom provider instances (`[providers.<name>]`)** follow the same credential separation as built-in providers: no key field exists in `config.toml`, each instance reads only its own account (`<name>`, falling back to `<NAME>_API_KEY`), and instance names cannot collide with built-in providers, normalize to another provider's environment variable, or contain `:`, `.`, or path separators. Credentials for `openai-chat-completions` instances are optional: when no credential is stored, requests carry no `Authorization` header; when a store refuses a read rather than reporting absence, the failure is surfaced rather than silently dropping authentication.
> - **Per-instance custom HTTP headers (`[providers.<name>.headers]`)** exist for non-secret metadata and routing headers (such as `HTTP-Referer` or `X-Title`) and must never carry credentials. `Authorization`, `Proxy-Authorization`, `Cookie`, and transport-owned headers (`Host`, `Content-Type`, `Content-Length`, `Accept`, `Transfer-Encoding`, `Connection`, `ChatGPT-Account-Id`, `Session-Id`) are refused before composition. As defense in depth, `CustomProviderConfig` and `OpenAiConfig` `Debug` output and `nanus config` render custom header names only, never their values, and HTTP redirects remain disabled so headers are never forwarded to another host.

#### `AGENTS.md` → `## Configuration and environment` (Modify)

Replace lines 212–213 ("Config file: `<platform config dir>/nanus/config.toml` (flat TOML, every field defaulted, `config_version` for migrations).") with:

> - Config file: `<platform config dir>/nanus/config.toml` (flat top-level TOML keys plus optional `[providers.<name>]` tables for named `openai-chat-completions` instances, every field defaulted, `config_version` for migrations).

Replace lines 235–240 ("`<PROVIDER>_API_KEY`…") with:

> - `<PROVIDER>_API_KEY` (`DEEPSEEK_API_KEY`, `ZAI_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `INCEPTION_API_KEY`, or `<NAME>_API_KEY` for a configured `[providers.<name>]` instance) — provider credentials, and the *last* store in the chain (optional for `openai-chat-completions` custom instances). A key is normally stored with `nanus auth set <provider>` (the macOS keychain, then a `0600` file under `<nanus home>/secrets/`). It is **never** stored in `NanusConfig`, serialised, or rendered by `Debug`.

#### `AGENTS.md` → `## Invariants that are enforced by tests` (Add)

> - **Custom `openai-chat-completions` instances are Chat-only, optional-auth, and carry no fabricated capability evidence.** `[providers.<name>]` instances run through `Vendor::Compatible`: `base_url` is required and absolute, `Protocol::Responses` is refused, `max_tokens` and `reasoning_effort` are omitted on the wire unless configured, `stream_options` is omitted when `stream_usage = false`, absent credentials omit the `Authorization` header (while store read errors are surfaced), custom header names cannot include auth/transport headers and header values are never rendered by `Debug` or `nanus config`, and `ModelCapabilities::default()` / `ManagedSupport::Unsupported` hold unconditionally.

#### `AGENTS.md` → `## How to make common changes` (Modify)

Replace lines 582–590 ("**Add a model provider.**…") with:

> **Add a model provider.** Implement `nanus_ports::LlmPort` in a new adapter crate. If the provider speaks OpenAI's chat-completions shape, add a `Vendor` entry to `nanus-adapter-openai` and an exact-evidence module beside `zai.rs` instead of a crate of its own (user-configured generic endpoints already use `Vendor::Compatible` via `[providers.<name>]` without code changes). For a compiled-in provider, add a row to `Provider` in `nanus-bundle/src/provider.rs` (name, credential variable, plans, models, output ceiling, whether the effort knob reaches it), and add the arm that builds it in `compose::build_llm`. Nothing under `nanus-domain` or the tools should change — if it does, the seam is being crossed.

---

## Type changes

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$comment": "Fragment for 2026-12-10-generic_openai_chat_completions_provider. Covers config, bundle provider catalogue, and link protocol deltas.",
  "$defs": {
    "CustomProviderName": {
      "type": "string",
      "minLength": 1,
      "maxLength": 64,
      "pattern": "^[a-z0-9][a-z0-9_-]*$",
      "not": {
        "enum": ["deepseek", "zai", "anthropic", "openai", "inception"]
      },
      "description": "Valid key under [providers.<name>] and secret-store account name. Derived env var must not collide with any built-in or sibling custom provider."
    },
    "CustomProviderKind": {
      "type": "string",
      "enum": ["openai-chat-completions"],
      "description": "Generic provider protocol implementation."
    },
    "CustomProviderHeaders": {
      "type": "object",
      "maxProperties": 16,
      "propertyNames": {
        "type": "string",
        "minLength": 1,
        "maxLength": 128,
        "pattern": "^[!#$%&'*+\\-.^_`|~0-9A-Za-z]+$"
      },
      "additionalProperties": {
        "type": "string",
        "maxLength": 1024,
        "pattern": "^[\\t\\x20-\\x7e]*$"
      },
      "description": "Static non-secret HTTP headers. Auth/transport header names (case-insensitive) and case-insensitive duplicate keys are refused during validation."
    },
    "ModelId": {
      "type": "string",
      "minLength": 1,
      "maxLength": 256,
      "pattern": "^[^\\s\\x00-\\x1f\\x7f]([^\\x00-\\x1f\\x7f]*[^\\s\\x00-\\x1f\\x7f])?$",
      "description": "Trimmed non-empty model identifier without ASCII control characters."
    },
    "CustomProviderConfig": {
      "type": "object",
      "required": ["type", "base_url"],
      "properties": {
        "type": { "$ref": "#/$defs/CustomProviderKind" },
        "base_url": {
          "type": "string",
          "pattern": "^https?://[^/\\s\\x00-\\x1f\\x7f]+(/[^\\s\\x00-\\x1f\\x7f]*)?$",
          "description": "Absolute HTTP(S) base URL with non-empty host; /chat/completions is appended."
        },
        "model": { "$ref": "#/$defs/ModelId" },
        "models": {
          "type": "array",
          "maxItems": 32,
          "items": { "$ref": "#/$defs/ModelId" },
          "default": [],
          "description": "Model ids offered for switching on this instance."
        },
        "max_tokens": {
          "type": "integer",
          "minimum": 1,
          "description": "Optional per-instance max_tokens sent on the wire."
        },
        "context_budget": {
          "type": "integer",
          "minimum": 1,
          "description": "Optional per-instance legacy prompt budget in estimated tokens."
        },
        "reasoning_effort": {
          "type": "string",
          "enum": ["minimal", "low", "medium", "high"],
          "description": "Optional per-instance reasoning_effort sent on the wire."
        },
        "stream_usage": {
          "type": "boolean",
          "default": true,
          "description": "Whether to send stream_options.include_usage on streaming requests."
        },
        "headers": {
          "$ref": "#/$defs/CustomProviderHeaders",
          "default": {}
        }
      }
    },
    "NanusConfig": {
      "type": "object",
      "description": "Modified base entity (CONFIG_VERSION = 1): adds defaulted `providers` map beside all existing NanusConfig fields.",
      "properties": {
        "providers": {
          "type": "object",
          "propertyNames": { "$ref": "#/$defs/CustomProviderName" },
          "additionalProperties": { "$ref": "#/$defs/CustomProviderConfig" },
          "default": {}
        }
      }
    },
    "ProviderId": {
      "oneOf": [
        {
          "type": "string",
          "enum": ["deepseek", "zai", "anthropic", "openai", "inception"],
          "description": "ProviderId::Builtin(Provider)"
        },
        {
          "$ref": "#/$defs/CustomProviderName",
          "description": "ProviderId::Custom(String)"
        }
      ]
    },
    "PlanEntry": {
      "type": "object",
      "required": ["name"],
      "additionalProperties": false,
      "properties": {
        "name": { "type": "string", "minLength": 1 },
        "model": { "type": ["string", "null"] },
        "refused": { "type": ["string", "null"] }
      }
    },
    "ProviderEntry": {
      "type": "object",
      "required": ["name", "credential_env", "plans"],
      "additionalProperties": false,
      "properties": {
        "name": { "$ref": "#/$defs/ProviderId" },
        "credential_env": { "type": "string" },
        "plans": {
          "type": "array",
          "minItems": 1,
          "items": { "$ref": "#/$defs/PlanEntry" }
        }
      }
    },
    "AgentInfo": {
      "type": "object",
      "description": "Modified link handshake entity (PROTOCOL_VERSION unchanged): adds defaulted `allow_custom_models` beside existing AgentInfo fields.",
      "properties": {
        "allow_custom_models": {
          "type": "boolean",
          "default": false
        }
      }
    },
    "ProviderChangedFrame": {
      "type": "object",
      "description": "Modified Frame::ProviderChanged payload (PROTOCOL_VERSION unchanged): adds defaulted `allow_custom_models` beside existing fields.",
      "properties": {
        "frame": { "const": "provider_changed" },
        "allow_custom_models": {
          "type": "boolean",
          "default": false
        }
      }
    }
  }
}
```

---

## Compatibility

- **Configuration files.** `CONFIG_VERSION` stays `1`. Existing `config.toml` files without `[providers.*]` parse and serialize identically.
- **Session logs.** `SESSION_FORMAT_VERSION` does not move. Session origins record `model` and `effort` (`None` when omitted), as before.
- **Link protocol.** `PROTOCOL_VERSION` does not move. `allow_custom_models` on `AgentInfo` and `Frame::ProviderChanged` is `#[serde(default, skip_serializing_if = "core::ops::Not::not")]`, so older peers decode cleanly (`false`) and built-in provider frames are byte-identical.
- **Rust API changes (workspace-internal crates; `examples/embedded` unaffected):**
  - `Provider` (`Copy`, `Provider::ALL`, `Provider::parse`) and `Vendor::max_output_tokens(self) -> u32` are preserved unchanged.
  - `Selection` in `nanus-bundle`:
    - `provider(&self)` changes from `Provider` to `&ProviderId` (with `PartialEq<Provider>` and `as_builtin()`).
    - `plan(&self) -> &Plan` is replaced by `plan_name(&self) -> &str` and `builtin_plan(&self) -> Option<&Plan>`.
    - `models(&self)` changes from `const fn -> &'static [&'static str]` to `&[String]`.
    - `credential_account(&self)` changes from `&'static str` to `&str`.
    - `credential_env(&self)` changes from `Option<&'static str>` to `Option<Cow<'static, str>>`.
    - `max_output_tokens(&self)` changes from `u32` to `Option<u32>`.
  - `ProviderSwitch` in `nanus-bundle`: `has_credential`, `set_credential`, and `switch` change their first parameter from `Provider` to `&str`.
  - `OpenAiError::Status.provider` widens from `&'static str` to `Cow<'static, str>` (`OpenAiError` is `#[non_exhaustive]`).
  - `OpenAiConfig::new`, `OpenAiLlm`, and wire bytes for `Vendor::OpenAi`, `Vendor::Zai`, and `Vendor::Inception` are unchanged.
- **Feature boundaries.** `nanus-bundle --no-default-features`, `nanus-tui --no-default-features`, and `examples/embedded` (default and `--features providers`) remain clean.

---

## Implementation notes

Implement in inward-to-outward crate order:

1. **`nanus-adapter-config`** (`crates/nanus-adapter-config/src/config.rs`, `lib.rs`):
   - Add `CustomProviderKind`, `CustomProviderConfig` (with `stream_usage: bool` defaulting to `true`, `headers: BTreeMap<String, String>`, and manual `Debug` printing header names only), and `NanusConfig.providers: BTreeMap<String, CustomProviderConfig>` (around `config.rs:395` and `Default` at `config.rs:432`). Re-export both types from `lib.rs`.
   - Keep unknown keys ignored inside `CustomProviderConfig` so `the_debug_rendering_holds_no_secret_and_no_key_field` (`tests/config.rs:529`) holds for `[providers.<name>]` as well.
2. **`nanus-adapter-openai`**:
   - `src/config.rs`: add `Vendor::Compatible` (`max_output_tokens() => u32::MAX`); change `OpenAiConfig.reasoning_effort` to `Option<ReasoningEffort>` (keep `reasoning_effort()` + add `configured_reasoning_effort()` and `clear_reasoning_effort()`); guard `OpenAiConfig::with_base_url` (`config.rs:664`) so `Vendor::Compatible` keeps `reasoning_effort: None`; add `provider_label: Option<String>`, `stream_usage: bool` (default `true`), and `extra_headers: Vec<(String, String)>` with validated `set_extra_headers` (redacting header values in `Debug`); add `wire_max_tokens_for(&self, model: &str) -> Option<u32>`; allow empty `api_key` and require absolute `http://`/`https://` non-empty-host `base_url` in `validate`; route `Compatible` exclusively to `Protocol::ChatCompletions`, refuse `Protocol::Responses` in `check_protocol_preference` (`config.rs:535`) and `resolve_protocol` (`config.rs:518`), return `System`/`Appended` with no cache keys in `cache_path`, and return `ModelCapabilities::default()` in `capabilities`.
   - `src/wire.rs`: emit `stream_options` only when `config.stream_usage()` is `true`; emit output token field only when `request.max_tokens.or_else(|| config.wire_max_tokens_for(&request.model))` is `Some`; emit `reasoning_effort` for `Vendor::Compatible` only when `request.reasoning_effort.or_else(|| config.configured_reasoning_effort())` is `Some`.
   - `src/error.rs` & `src/response.rs`: widen `OpenAiError::Status.provider` to `Cow<'static, str>` and pass the instance label from `Transport`.
   - `src/lib.rs`: validate `base_url` and `extra_headers` in `OpenAiLlm::new`; in `send()` (`lib.rs:562`), attach `.bearer_auth(&token)` only when `!token.trim().is_empty()` and apply `extra_headers`; update `LlmPort::reasoning_effort` and `LlmPort::effort_levels` for `Vendor::Compatible`.
   - `src/tool_support.rs` (`support` at line 13) & `src/managed.rs` (`support` at line 81): add explicit `Vendor::Compatible` arms returning `ToolCallSupport::Unknown` and `ManagedSupport::Unsupported`.
3. **`nanus-bundle`**:
   - `src/provider.rs`: add `ProviderId`, `PlanEntry`, `ProviderEntry`, `MAX_CONFIGURED_MODELS`, `MAX_MODEL_ID_BYTES`, `valid_custom_provider_name`, `validate_custom_providers` (including env-var collision and header validation), and update `Selection` with the C3 accessors.
   - `src/agent_loop/selection.rs` (`selection.rs:10`) & `src/agent_loop.rs`: add queued `context_budget` to `agent_loop::selection::Selection` and `context_budget_override: Cell<Option<u32>>` + `set_context_budget(&self, Option<u32>)` on `AgentRunner`, consulted first in `context_budget()` (`agent_loop.rs:624`) and `prompt_budget()` (`agent_loop.rs:642`).
   - `src/compose.rs`: update `resolve_credential` (`compose.rs:867`) to return `Result<Option<Secret>, BundleError>`; update `build_llm` (`compose.rs:1070`), `compatible_config` (`compose.rs:1193`), and `ProviderSwitch::adapter_for` (`compose.rs:580–588`) for `ProviderId::Custom` and `Option<&Secret>` (wiring `stream_usage` and `extra_headers`); guard `self.remembered_effort` in `Pending::start` (`compose.rs:367`) on `!runner.effort_levels(self.selection.model()).is_empty()`; apply `selection.instance_context_budget()` in `build_runner` and `ProviderSwitch::switch`; generalize `ProviderSwitch` (`compose.rs:469`) to resolve built-ins + `config.providers` and expose `catalogue()` and `allows_custom_models()`.
   - `src/video.rs`: update `analysis_model`, `protocol_of`, and `selection.max_output_tokens()` (`video.rs:101`) for `&ProviderId` / `Option<u32>`.
   - `src/compose/audit.rs`: handle `ProviderId::Custom` in `keyless_llm`, `StockAuditRoutes`, and test helper (`audit.rs:398`).
4. **`nanus-link`** (`crates/nanus-link/src/protocol.rs`, `server.rs`):
   - `protocol.rs`: add `#[serde(default, skip_serializing_if = "core::ops::Not::not")] pub allow_custom_models: bool` to `AgentInfo` (`protocol.rs:1333`) and `Frame::ProviderChanged` (`protocol.rs:858`), with round-trip and legacy-decode tests.
   - `server.rs`: track `configured_models: Cell<usize>` on `Agent`; populate `allow_custom_models` in `Agent::info()` (`server.rs:240`) and `broadcast_provider` (`server.rs:1390`); update `provider_catalogue` (`server.rs:1559`) to read from `switch.catalogue()`; update `set_provider` (`server.rs:2965`) and `set_credential` (`server.rs:3063`) to keep `"unknown provider"` ordering on switch-less agents (`server.rs:2971, 3070`), resolve custom instances through `switch`, keep `authorize` (`server.rs:3001`) built-in-only, and skip `Frame::NoCredential` when `!switch.requires_credential(provider, plan)`; update `set_model` (`server.rs:2685`) to allow validated free-form model ids when `allow_custom_models` is `true` and maintain the bounded offered list (`MAX_OFFERED_MODELS = 64`).
5. **`nanus-tui`** (`crates/nanus-tui/src/view.rs`, `runtime.rs`):
   - `view.rs`: add `pub allow_custom_models: bool` and `pub configured_models: usize` to `ViewState`.
   - `runtime.rs`: expose `allow_custom_models` on `SessionSource` and `Remote`; wire in startup sync and `apply` (`Frame::ProviderChanged` -> `apply_provider_changed` at `runtime.rs:5207`); relax `switch_model` (`runtime.rs:2087`) when `view.allow_custom_models` is `true`; update `apply_model_changed` (`runtime.rs:5193`) so newly switched free-form models join `view.models` using the same bounded eviction rule and inherit the active instance's effort steps.
6. **`nanus-cli`** (`crates/nanus-cli/src/cli.rs`):
   - Update `prepare_auth` (`cli.rs:1711`), `AuthAction::Clear` fallback env lookup (`cli.rs:1782`), and `provider_account` / `key_account` / `authorization_target` (`cli.rs:1827-1907`) to accept configured custom instances from `config.providers` and print them in `AuthAction::Status`.
   - Update `show_config` (`cli.rs:1951`), `max_tokens_display` (`cli.rs:2120`), `context_budget_display` (`cli.rs:2138`), and custom-instance lines (`stream usage`, header names only, credential, effort).
7. **Quality gates** (all required clean before completion):
   - `cargo fmt --all --check`
   - `cargo clippy --workspace --all-targets --all-features`
   - `cargo nextest run --workspace --all-features`
   - `cargo test --workspace --doc`
   - `cargo clippy -p nanus-tui --no-default-features --all-targets` and `cargo test -p nanus-tui --no-default-features`
   - `cargo clippy -p nanus-bundle --no-default-features --all-targets`, `cargo nextest run -p nanus-bundle --no-default-features`, and `cargo test -p nanus-bundle --no-default-features --doc`
   - `cargo test --manifest-path examples/embedded/Cargo.toml --locked` and `--features providers`

---

## Acceptance criteria

Every capability is verified in both directions (working path and refusal path):

1. **Config parsing and redaction (`nanus-adapter-config`).**
   - Multiple `[providers.<name>]` entries parse with `type = "openai-chat-completions"`, `stream_usage` defaults to `true`, `stream_usage = false` and `[providers.<name>.headers]` round-trip through TOML.
   - Missing `type`, unknown `type` (for example `"responses"`), or missing `base_url` fails deserialization with `ConfigError::Invalid`.
   - Unknown keys inside `[providers.<name>]` (including `api_key = "sk-secret"`) are ignored; `Debug` on `NanusConfig` and `CustomProviderConfig` prints header names only (never header values, even when a value contains `"secret"`) and never contains `"secret"`.
2. **Adapter wire, headers, and transport (`nanus-adapter-openai`).**
   - `Vendor::Compatible` posts to `<base_url>/chat/completions` (tolerating trailing `/`).
   - Empty `api_key` passes `OpenAiConfig::validate` and sends **no** `Authorization` header (verified against a local TCP listener); non-empty `api_key` sends `Authorization: Bearer <key>` and redacts it from HTTP error bodies.
   - Empty, relative, or empty-host `base_url` (for example `"http:///v1"`, `"http:// "`) is refused by `OpenAiConfig::validate` and `OpenAiLlm::new`.
   - `OpenAiConfig::with_base_url(Vendor::Compatible, ...)` preserves `configured_reasoning_effort() == None` and omits `"reasoning_effort"` on the wire.
   - `stream_usage == true` sends `stream_options: { "include_usage": true }`; `stream_usage == false` omits `stream_options` completely.
   - Valid `extra_headers` (for example `HTTP-Referer`, `X-Title`) are transmitted on every HTTP request; `Debug` on `OpenAiConfig` prints header names only and never header values.
   - `set_extra_headers` refuses: built-in vendors (`OpenAi`, `Zai`, `Inception`), more than 16 headers, oversized names (>128 B) or values (>1024 B), invalid header names/values (including CR/LF), case-insensitive duplicate names, and every forbidden auth/transport header (`Authorization`, `Proxy-Authorization`, `Cookie`, `Host`, `Content-Type`, `Content-Length`, `Accept`, `Transfer-Encoding`, `Connection`, `ChatGPT-Account-Id`, `Session-Id`).
   - Unset `max_tokens` omits `"max_tokens"` and `"max_completion_tokens"` from the request JSON; `set_max_tokens(4096)` emits `"max_tokens": 4096` uncapped (`Vendor::Compatible.max_output_tokens() == u32::MAX`).
   - Unset `reasoning_effort` omits `"reasoning_effort"`, reports `LlmPort::reasoning_effort(_) == None`, and reports `LlmPort::effort_levels(_) == &[]`; explicit `set_reasoning_effort(High)` emits `"reasoning_effort": "high"`, reports `Some(High)`, and reports the four neutral steps.
   - Models named `"gpt-6-astra"` or `"gpt-5.6-sol"` on `Vendor::Compatible` stay on `/chat/completions` and never route to `/responses`; `Exact(Protocol::Responses)` is refused by `check_protocol_preference` and `set_protocol(Protocol::Responses)` is refused by `resolve_protocol` before HTTP.
   - `capabilities` returns `ModelCapabilities::default()`; image inputs are refused before HTTP; `tool_call_support` returns `Unknown`; `managed_support` returns `Unsupported`; `prepare_managed` refuses with `unsupported_mode`; `set_function_strictness(Some(false))` is refused; `tools` carry no `strict` field.
   - `cache_path` uses `SystemCarrier::System` and `TailCarrier::Appended` with no `prompt_cache_key` or `session-id` header, and passes prefix-stability checks.
   - Non-2xx status uses the configured `provider_label` (for example `ollama returned HTTP 500: ...`).
   - Built-in vendors (`OpenAi`, `Zai`, `Inception`) keep byte-identical request encoding and still reject empty `api_key`.
3. **Provider validation, selection, held-step budget, and composition (`nanus-bundle`).**
   - Multiple named instances (`ollama`, `openrouter`) resolve independently; switching between them via `ProviderSwitch::switch` swaps endpoint, model list, `max_tokens`, `context_budget`, `reasoning_effort`, `stream_usage`, `headers`, and credential account without leaking one instance's `base_url`, headers, or key to another.
   - Switching to or from a custom instance with `context_budget` while a step hold (`with_tool_admission`) is active queues `context_budget_override` alongside `llm`/`model`/`effort` and applies all four atomically when the hold drops.
   - Invalid instance names (uppercase, `:`, `.`, `/`, empty, >64 bytes, or colliding with `deepseek`, `zai`, `anthropic`, `openai`, `inception`), env-var collisions (`zai-coding` colliding with `ZAI_CODING_API_KEY`, or `my-vllm` beside `my_vllm`), relative or empty-host `base_url`, blank/padded/control-char/oversized `model`/`models` entries, `models.len() > 32`, zero `max_tokens`, zero `context_budget`, invalid/forbidden `headers`, unknown plans (`plan = "coding"`), and instances with no resolvable model are all refused with `BundleError::Config`.
   - Composing a custom instance with no stored key succeeds (`configured() == true`), runs a scripted end-to-end turn against a local TCP server asserting no `Authorization` header, custom headers present, and omitted `stream_options` when `stream_usage = false`, and records `origin.effort == None` when effort is unset.
   - Composing a custom instance with a stored key under `<name>` or `<NAME>_API_KEY` sends `Authorization: Bearer <key>`.
   - When the secret backend returns a read error (`Err(...)`) for a custom instance, `resolve_credential` and `ProviderSwitch::switch` return `Err(BundleError::Credential)`, and `compose()` installs `UnconfiguredLlm` with `configured() == false` (failing the first request with the store error rather than silently sending an unauthenticated request).
   - A remembered `effort` in `selection.toml` is ignored on startup when the active custom instance has no effort steps (`reasoning_effort` unset), and applied when effort is configured.
   - `LastSelection` round-trips a custom provider name and free-form model through `selection.toml`, drops top-level `base_url` when switching away, and refuses cleanly if the remembered instance is later removed from `config.toml`.
   - `read_video` refuses frame analysis on a custom provider with the expected message; `cache_audit` resolves legacy sessions recorded on a custom provider.
4. **Link protocol, link server, and TUI (`nanus-link`, `nanus-tui`).**
   - `AgentInfo` and `Frame::ProviderChanged` round-trip `allow_custom_models`; legacy JSON without `allow_custom_models` decodes as `false`; `allow_custom_models == false` is omitted from serialized JSON.
   - `AgentInfo.providers` lists configured custom instances after built-ins with single `"api"` plan and derived `<NAME>_API_KEY`.
   - `Request::SetProvider` switches to a keyless custom instance without emitting `Frame::NoCredential`, broadcasts `ProviderChanged` (with `allow_custom_models: true`) and `ModelChanged`, and updates `selection.toml`.
   - `Request::SetModel` accepts a valid free-form model id when `allow_custom_models == true`, preserves all configured models while bounding total entries at `MAX_OFFERED_MODELS = 64`, persists the model to `selection.toml`, and refuses blank/padded/control-char/oversized ids; on built-in providers (`allow_custom_models == false`) unknown model ids stay refused.
   - `Request::SetCredential` stores a key for a configured custom instance and refuses an unknown provider name.
   - In `nanus-tui`, `/model <freeform-id>` succeeds on a custom provider (sending `Request::SetModel`, updating `view.model`, preserving configured effort steps, and keeping `Alt+P` working), while `/model <unknown>` on a built-in provider still refuses locally.
5. **CLI (`nanus-cli`).**
   - `nanus auth set <custom>`, `nanus auth clear <custom>` (including naming `<NAME>_API_KEY` when no stored credential exists), and `nanus auth status` work for configured custom instances; `nanus auth login <custom>` is refused with guidance to use `nanus auth set`; unknown names are refused listing both built-ins and configured custom instances.
   - `nanus config` prints custom instance provider/type, endpoint, model, omitted/configured `max_tokens`, per-instance `context_budget`, omitted/configured `reasoning_effort`, `stream_usage`, custom header names only (never values), and optional credential state.

---

## Merge plan

Once the implementation passes all quality gates and acceptance criteria:

1. Apply every block under `Proposed changes → Canonical documentation deltas` to `docs/features.md` (`#model-providers`, `#credentials`, `#configuration`, `#the-interface`), `docs/tui.md` (`#switching-models`, `#switching-providers`), `docs/status.md` (`#known-limits`), `SAFETY.md` (`#secrets`), and `AGENTS.md` (`#configuration-and-environment`, `#invariants-that-are-enforced-by-tests`, `#how-to-make-common-changes`).
2. Flip this file's `**Status:**` to `Merged`, add `**Merged:** YYYY-MM-DD`, and move it to `.specs/changes/merged/2026-12-10-generic_openai_chat_completions_provider.md`.
3. Update `.specs/README.md` to move the entry out of pending proposals and record the merged path.

---

## Assumptions and open questions

**Assumptions**

- Target OpenAI-compatible servers implement `/chat/completions` with SSE streaming (`stream: true`, `data:` JSON frames, `[DONE]` or EOF termination) and standard `choices[0].delta.{content,reasoning_content,reasoning,tool_calls}`.
- `nanus-adapter-secret::EnvBackend::variable(account)` remains the sole convention mapping account names to environment variables (`openrouter` -> `OPENROUTER_API_KEY`, `my-vllm` -> `MY_VLLM_API_KEY`).

**Decisions**

- *Instance model.* **One generic provider type (`openai-chat-completions`) backing multiple named `[providers.<name>]` instances in `config.toml`.** Owner decision (2026-12-10). Supports local servers and hosted gateways side by side with isolated secret accounts, endpoints, model lists, and budgets, while leaving the schema extensible to future generic types.
- *Credential policy.* **Optional Bearer authentication (send header when a credential is present, omit when absent; surface store read errors via `BundleError::Credential`).** Owner decision (2026-12-10). Local servers such as Ollama, llama.cpp, and vLLM work without dummy keys, while hosted gateways authenticate via `nanus auth set <name>` or `<NAME>_API_KEY` and never silently lose auth when a secret store refuses a read.
- *Wire compatibility defaults.* **Chat Completions only; `max_tokens` omitted unless configured; `reasoning_effort` omitted unless configured; `stream_usage = true` with per-instance `stream_usage = false` opt-out.** Owner decision (2026-12-10). Avoids HTTP 400 rejections from servers that do not implement Responses, `max_completion_tokens`, `reasoning_effort`, or `stream_options`, or that run models with small context windows.
- *Free-form model switching.* **Allow `/model <any-id>` on custom instances via defaulted `allow_custom_models` on `AgentInfo` and `Frame::ProviderChanged`.** Owner decision (2026-12-10). Lets users switch across arbitrary aggregator or local model ids without editing `config.toml`, without bumping `PROTOCOL_VERSION`, and without weakening strict model-id validation on built-in providers.
- *Custom HTTP headers.* **Allow up to 16 validated static headers under `[providers.<name>.headers]`, refusing auth and transport-owned header names and redacting values in `Debug` and `nanus config`.** Owner decision (2026-12-10). Supports gateway metadata/routing headers (such as OpenRouter's `HTTP-Referer` and `X-Title`) while preserving the `SAFETY.md` invariant that credentials never live in `config.toml` or logs.
- *Capability policy.* **Strict evidence boundary preserved (`ModelCapabilities::default()`, `ManagedSupport::Unsupported`, `ImageInputSupport::Unknown`).** Owner decision (2026-12-10). Keeps nanus's invariant that capability and image evidence is never guessed from an arbitrary endpoint or model label; legacy mode works everywhere using configured `context_budget` or the 64,000-token fallback.
- *Built-in `Provider` enum.* **Keep `Provider` (`Copy`) for the five built-ins and add `ProviderId::{Builtin, Custom}`.** Avoids breaking `Provider::ALL`, `const fn` tables, and OAuth-only APIs while giving `Selection`, `ProviderSwitch`, `nanus-link`, and `nanus-cli` uniform string-addressed provider handling.
- *No `NoCredential` prompt on `/provider <custom>` switch.* **Switch directly without opening the masked key modal.** Because credentials are optional, prompting for a key would block keyless local endpoints; an endpoint that requires a key answers HTTP 401 naming the instance, and the user stores a key with `nanus auth set <name>` or `<NAME>_API_KEY`.
- *Keep `NanusConfig` unknown-key ignoring on `CustomProviderConfig`.* **Do not add `#[serde(deny_unknown_fields)]`.** Preserves the security invariant that an accidental `api_key` in `config.toml` is ignored and never stored or rendered by `Debug`, and keeps `CONFIG_VERSION = 1` forward-compatible.
- *Refuse derived env-var collisions.* **Reject custom instance names whose `EnvBackend::variable` matches a built-in env var or another custom instance's env var.** Prevents `[providers.zai-coding]` from reading `ZAI_CODING_API_KEY` or `[providers.my-vllm]` and `[providers.my_vllm]` from sharing `MY_VLLM_API_KEY`.

**Open questions**

- *Keyless local servers under a locked macOS keychain.* On a detached macOS `nanus service` whose login keychain is locked and where no file or env secret exists, `KeychainBackend::get` returns `SecretError::Refused`, which surfaces as `BundleError::Credential` rather than unauthenticated operation. Should a later change add an explicit per-instance `auth = "none"` opt-out that skips `SecretPort::get` completely for local servers on detached macOS services?
- *Explicit `max_completion_tokens` override.* If a user points a custom instance at a proxy backed by an OpenAI reasoning model that rejects `max_tokens` when `max_tokens` is configured, should a per-instance `output_token_field` knob be considered later, or is leaving `max_tokens` unset (or using `provider = "openai"` + `base_url`) sufficient?
- *Live `/v1/models` discovery.* Should a later change add optional `GET <base_url>/models` discovery to populate the `/model` selector, or are configured `models` plus free-form `/model <id>` sufficient?
