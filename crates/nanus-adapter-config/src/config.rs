//! The one configuration schema, its defaults, its precedence, and its migrations.
//!
//! The schema is flat top-level keys plus optional `[providers.<name>]` tables for
//! user-defined `openai-chat-completions` instances: a partial file works because
//! every field defaults, and the file is the *only* durable configuration state.
//! A credential is not part of it and never will be: it lives in the secret store
//! `nanus auth` writes to, and this type has no field that could hold one.
//!
//! ## What is absent, and why absent is not defaulted
//!
//! The provider, the plan, the endpoint, and the model are all optional strings
//! rather than enums and rather than defaulted values. Absent means "the provider's
//! own answer applies": the composition resolves it, and the provider table is the
//! one place that knows the names. A schema that named a provider would be a second
//! place to change when one is added, and a `model` defaulted to the default
//! provider's id would be a model that cannot be run whenever another provider is
//! selected — so the default is `None`, which is the truth rather than a plausible
//! value. The one thing that *is* checked here is the shape: a provider named in
//! the file must be a name the composition can build, or the failure is a sentence
//! naming the ones it can.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use nanus_domain::{ApprovalPolicy, SandboxMode};
use nanus_kernel::{Migration, run_startup_migrations};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ConfigError;

/// The configuration schema version this build reads and writes.
pub const CONFIG_VERSION: u32 = 1;

/// The environment variable that names an explicit configuration file.
pub const CONFIG_ENV: &str = "NANUS_CONFIG";

/// The step budget for one turn used when the configuration names none.
///
/// The number exists to bound a *runaway* loop, and every value it has had was chosen to
/// stop it bounding the task instead. It began at thirty-two and was measured against real
/// work within a day: the first non-trivial task this harness was given — add three
/// counters to the interface, touching two crates — spent twenty-seven of its thirty-two
/// steps reading before it made a single edit, and the turn closed mid-change. Five
/// hundred and twelve is headroom for the work that actually takes a long time: a
/// refactor across several crates, or a task whose build and test cycle runs a dozen times,
/// is hundreds of steps of honest work rather than a loop that will not stop. A runaway is
/// still stopped — just later than a long task ends.
pub const DEFAULT_MAX_STEPS_PER_TURN: u32 = 512;

/// The tool-concurrency budget used when the configuration names none.
pub const DEFAULT_MAX_PARALLEL_TOOLS: u32 = 4;

/// How much reasoning the model is asked to spend.
///
/// The spellings and the variant set mirror [`nanus_ports::ReasoningEffort`],
/// which is the boundary vocabulary the model adapter consumes. This type exists
/// separately only because configuration must be `serde`-able, defaulted, and
/// versioned, and the port's type is deliberately none of those; [`to_port`](Self::to_port)
/// is the bridge, so the two can never drift into different spellings.
///
/// The field is an enum rather than a string so an unknown spelling is a startup
/// error, not a silent default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// Spend as little as possible.
    Minimal,
    /// Spend a little.
    Low,
    /// Spend the default amount.
    #[default]
    Medium,
    /// Spend as much as the provider allows.
    High,
}

impl ReasoningEffort {
    /// Returns the spelling the provider expects.
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Converts to the port vocabulary the model adapter consumes.
    #[must_use]
    pub const fn to_port(self) -> nanus_ports::ReasoningEffort {
        match self {
            Self::Minimal => nanus_ports::ReasoningEffort::Minimal,
            Self::Low => nanus_ports::ReasoningEffort::Low,
            Self::Medium => nanus_ports::ReasoningEffort::Medium,
            Self::High => nanus_ports::ReasoningEffort::High,
        }
    }
}

impl core::fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_wire())
    }
}

/// How much of a tool call and a thinking segment the interface shows.
///
/// The interface draws the parts of a turn that are *about* the work rather than the work
/// itself as one line each — which tool is called and what it is doing, and the newest
/// line of the model's thinking — because a transcript that spells out every argument
/// block and every paragraph of reasoning buries the answer a reader came for. This
/// setting asks for the whole of them instead.
///
/// One setting rather than two, and named for both halves deliberately: they are the same
/// preference about the same thing, and a user who wants the argument blocks wants the
/// reasoning paragraphs too. Someone who wants neither still has the interface's own
/// `Ctrl+T` and `Ctrl+R`, which fold runs of them away entirely.
///
/// An enum rather than a string so an unknown spelling is a startup error rather than a
/// silent default, exactly as the reasoning effort is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TuiDetail {
    /// One line per tool call, and the newest line of a thinking segment.
    #[default]
    Compact,
    /// The whole tool call, its arguments included, and the whole thinking segment.
    Full,
}

impl TuiDetail {
    /// Returns the spelling the configuration file uses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Full => "full",
        }
    }
}

impl core::fmt::Display for TuiDetail {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The interface's complete colour preference, independent of provider or session policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TuiTheme {
    /// Ordinary text inherits the terminal's foreground and background; roles use ANSI accents.
    #[default]
    Terminal,
    /// Dark text and accents on an explicit white background.
    Light,
    /// Light text and accents on an explicit near-black background.
    Dark,
    /// Terminal colours only, with no dimming; focus is marked with reversal and bold.
    HighContrast,
}

impl TuiTheme {
    /// The spelling used in the configuration file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Light => "light",
            Self::Dark => "dark",
            Self::HighContrast => "high_contrast",
        }
    }
}

impl core::fmt::Display for TuiTheme {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The default tokens `read_video` may spend on analysis over one agent's life.
pub const DEFAULT_VIDEO_ANALYSIS_BUDGET: u64 = 200_000;

/// Which HTTP transport version outbound model requests use.
///
/// Mirrors [`nanus_ports::HttpVersion`] in serde-able configuration form; [`to_port`](Self::to_port)
/// converts to the boundary enum so spellings cannot drift.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpVersion {
    /// Automatic: HTTP/1.1 or HTTP/2 initially, upgrading same-origin `https://` endpoints on
    /// `Alt-Svc: h3` with pre-dispatch fallback.
    #[default]
    Auto,
    /// Prefer HTTP/3 over QUIC immediately on `https://` endpoints, falling back to HTTP/2 or
    /// HTTP/1.1 if the QUIC/HTTP/3 handshake fails before sending.
    Http3,
    /// Require HTTP/3 over QUIC exclusively; refuse non-`https://` endpoints and never fall back.
    Http3Only,
}

impl HttpVersion {
    /// Returns the configuration spelling of this HTTP transport policy.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Http3 => "http3",
            Self::Http3Only => "http3_only",
        }
    }

    /// Converts to the port vocabulary the model adapters consume.
    #[must_use]
    pub const fn to_port(self) -> nanus_ports::HttpVersion {
        match self {
            Self::Auto => nanus_ports::HttpVersion::Auto,
            Self::Http3 => nanus_ports::HttpVersion::Http3,
            Self::Http3Only => nanus_ports::HttpVersion::Http3Only,
        }
    }
}

impl core::fmt::Display for HttpVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The protocol kind a named user-defined provider (`[providers.<name>]`) speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CustomProviderKind {
    /// Generic `OpenAI`-compatible `/chat/completions` endpoint.
    #[serde(rename = "openai-chat-completions")]
    OpenAiChatCompletions,
}

impl CustomProviderKind {
    /// Returns the configuration spelling of this generic provider type.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChatCompletions => "openai-chat-completions",
        }
    }
}

impl core::fmt::Display for CustomProviderKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Default value for [`CustomProviderConfig::stream_usage`].
const fn default_true() -> bool {
    true
}

/// Predicate for skipping the default `stream_usage = true` during serialisation.
// `serde`'s `skip_serializing_if` always passes `&T` even for `bool`.
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_true(value: &bool) -> bool {
    *value
}

/// One user-defined provider instance under `[providers.<name>]`.
///
/// `Debug` is implemented by hand so `headers` prints header names only and never header values,
/// keeping `NanusConfig`'s `Debug` rendering free of sensitive values.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomProviderConfig {
    /// Generic provider type. Required; currently only `"openai-chat-completions"`.
    #[serde(rename = "type")]
    pub kind: CustomProviderKind,
    /// Absolute `http://` or `https://` endpoint base URL (`/chat/completions` is appended).
    pub base_url: String,
    /// Default model id for this instance when top-level `model` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Model ids offered for `/model` and `Alt+P` switching on this instance.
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
    /// Whether streaming requests include `stream_options: { "include_usage": true }`.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub stream_usage: bool,
    /// Static non-credential HTTP headers added to every request for this instance.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Optional per-instance HTTP transport policy (`auto`, `http3`, or `http3_only`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_version: Option<HttpVersion>,
}

impl core::fmt::Debug for CustomProviderConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let header_names: Vec<&str> = self.headers.keys().map(String::as_str).collect();
        f.debug_struct("CustomProviderConfig")
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("models", &self.models)
            .field("max_tokens", &self.max_tokens)
            .field("context_budget", &self.context_budget)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("stream_usage", &self.stream_usage)
            .field("headers", &header_names)
            .field("http_version", &self.http_version)
            .finish()
    }
}

/// The whole of nanus's durable configuration.
///
/// `#[serde(default)]` is at the *struct* level, so a file that sets one field
/// gets [`NanusConfig::default`] for every other field. A missing file is not an
/// error at all: it yields the defaults.
///
/// There is no API-key field. A file that contains one is not rejected — unknown
/// keys are ignored, which is what makes "a config file cannot smuggle a secret
/// into the logs" true rather than merely intended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NanusConfig {
    /// The schema version the file was written with.
    pub config_version: u32,
    /// The provider to talk to, when the file names one.
    ///
    /// Absent means the provider the composition defaults to. An unknown name is
    /// refused by the composition, which is the crate that knows the names, rather
    /// than by this schema, which deliberately does not.
    pub provider: Option<String>,
    /// The provider plan to use, when the file names one.
    ///
    /// A plan is what a provider calls the endpoint and default model a subscription
    /// or a coding tier gets, so `zai`'s `coding` plan is a different host and
    /// `openai`'s is a different default model. Absent means the provider's default
    /// plan.
    pub plan: Option<String>,
    /// An override for the provider's endpoint, when the file names one.
    ///
    /// For a proxy, a gateway, or a plan the provider documents but this build does
    /// not know by name. Absent means the plan's own endpoint.
    pub base_url: Option<String>,
    /// Which HTTP transport version outbound model requests use (`auto`, `http3`, `http3_only`).
    ///
    /// Defaults to `auto` (HTTP/1.1 or HTTP/2 with same-origin `Alt-Svc: h3` upgrade and
    /// pre-dispatch fallback).
    pub http_version: HttpVersion,
    /// The model id to send requests to, when the file names one.
    ///
    /// Absent means the provider's (or the plan's) default model.
    pub model: Option<String>,
    /// The per-response token budget, when the file names one.
    ///
    /// Absent means the selected model's own documented output ceiling, resolved for each
    /// request, so it follows a model switch. A value above the ceiling is capped at it by the
    /// adapters that cap, and refused before HTTP by the one that refuses. Absent is not the
    /// same as any number: a file that writes the old `128000` default keeps it.
    pub max_tokens: Option<u32>,
    /// How much reasoning to ask for, when the file names a step.
    ///
    /// Absent means the plan's own default effort, and where the plan has none,
    /// [`ReasoningEffort::default`]. Absent is not the same as `medium`: a plan may default higher,
    /// and a file that writes `medium` must keep it.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Whether a tool call needs a human decision.
    pub approval_policy: ApprovalPolicy,
    /// Tools approved for every session: the agent's standing "always allow", by tool name.
    ///
    /// A call to one of these that the sandbox does not permit and `approval_policy` does not
    /// grant runs without anyone being asked, exactly as if a person had already answered
    /// "always" for it in every session. It does not change the state, and it grants nothing the
    /// sandbox or the state had already settled. Empty by default, so a file that names none
    /// asks as it always has.
    ///
    /// Names, not a shape this schema checks: which tools exist is decided when the agent starts,
    /// after its optional and host tools are installed, so a name no tool has is refused there —
    /// the start fails with a sentence naming it — rather than here or silently. The agent reads
    /// this field and never writes it: a host that wants an approval given live to outlive the
    /// agent records it in its own configuration.
    pub approved_tools: Vec<String>,
    /// What a tool call may touch.
    pub sandbox_mode: SandboxMode,
    /// How many model steps one turn may take.
    pub max_steps_per_turn: u32,
    /// The prompt budget in estimated tokens, for one request, when the file names one.
    ///
    /// Absent means the selected model's own documented context window, resolved for each
    /// request. The ordinary path fits the conversation into that window less the model's output
    /// ceiling, with room left for the estimate's error; a model whose window this build has no
    /// evidence for keeps the conservative default of 64000. A conversation longer than the
    /// budget has its oldest turns dropped — with a notice the model reads — rather than being
    /// sent to a provider that would refuse it, and a turn whose *newest* part does not fit is
    /// refused with a sentence naming this field.
    pub context_budget: Option<u32>,
    /// The working target of a managed session, in estimated tokens, when the file names one.
    ///
    /// Managed sessions only; a legacy session never reads it. It is the size the model is asked
    /// to keep the request near: the context notice states the estimate as a percentage of it,
    /// and asks the model to hide resolved work once that passes three quarters. It moves no hard
    /// limit — while the provider's cache is warm the harness hides work itself only past the
    /// model's allowance, as before; see `context_cold_fit` for when it is not — and it is clamped
    /// to that allowance, so a target above a small window is the window. Absent means 200000.
    /// Zero is refused when the agent starts. Not recorded in a session.
    pub context_working_target: Option<u32>,
    /// Whether a managed session is fitted toward its working target once its provider's cache
    /// has lapsed.
    ///
    /// Managed sessions only. Hiding history rewrites the provider's cached prefix, so while the
    /// cache is warm the harness hides nothing of its own below the model's allowance. Once the
    /// time since the session's last request passes how long the provider keeps a prefix — five
    /// minutes or an hour on Anthropic, as asked, and an hour wherever the provider does not say —
    /// the next request is read uncached anyway, and the oldest resolved work is hidden toward
    /// 60 % of the working target first, recoverably. On by default; `false` fits only over the
    /// allowance. Not recorded in a session.
    pub context_cold_fit: bool,
    /// Whether a managed session's model is refused a hide that cannot pay for the cache rewrite
    /// it forces.
    ///
    /// Managed sessions only. A hide makes the provider re-read the next request uncached from the
    /// earliest fragment it changes, and each later step saves only the hidden tokens' cache-read
    /// price, about a tenth of the input price. So a proposal that hides less than a fifth of what
    /// it forces to be re-read is refused before it is staged, with the numbers, unless the request
    /// is at three quarters of the working target or the provider's cache has lapsed. A proposal
    /// that hides nothing is never refused for this. On by default; `false` stages every valid
    /// proposal. Not recorded in a session.
    pub context_hide_break_even: bool,
    /// How many tool calls may run at once.
    pub max_parallel_tools: u32,
    /// How much of a tool call and a thinking segment the interface draws.
    pub tui_detail: TuiDetail,
    /// Colours for the whole interface. Non-empty `NO_COLOR` overrides every palette.
    pub tui_theme: TuiTheme,
    /// Whether the interface captures the mouse; false preserves native terminal selection.
    pub tui_mouse: bool,
    /// Whether the interface renders the model's answers as markdown.
    ///
    /// On by default: the model writes markdown, and a transcript that shows the source
    /// shows the scaffolding. Setting it false draws every answer exactly as it arrived.
    /// Only the model's *answer* is ever parsed — reasoning and tool output are not, so
    /// this cannot turn a diff into a bulleted list.
    pub markdown: bool,
    /// Whether the interface draws a `mermaid` fence as a diagram.
    ///
    /// A diagram that cannot be parsed falls back to the fence's source whether this is
    /// set or not; the setting is for a reader who would rather always see the source.
    pub mermaid: bool,
    /// Whether the agent offers the optional `read_video` tool.
    ///
    /// Off by default: the tool runs `FFmpeg`, which most machines do not have, and it adds a
    /// description to every request. When on, the agent refuses to start if `FFmpeg` is missing
    /// or lacks WebM/Matroska demuxing, AV1 decoding, or another mandatory component, rather than
    /// offering a tool that would fail on first use. See `docs/features.md`.
    pub read_video: bool,
    /// The directory holding `ffmpeg` and `ffprobe`, when they are not on `PATH`.
    ///
    /// Read only when `read_video` is on. The two executables are always taken from the same
    /// place, so a mismatched pair cannot be assembled from two installations.
    pub ffmpeg_dir: Option<PathBuf>,
    /// Tokens `read_video` may spend on analysis requests over the life of one agent.
    ///
    /// An analysis is a second, paid call to a vision model that the conversation's own budgets do
    /// not count. Each is reserved against this before it is sent and settled from the usage the
    /// provider reports; a request that fails, reports nothing or is cancelled keeps its whole
    /// reservation. Read only when `read_video` is on. Zero refuses every analysis.
    pub video_analysis_budget: u64,
    /// An override for the built-in system prompt.
    pub system_prompt: Option<String>,
    /// An override for the workspace root the tools are confined to.
    pub workspace_root: Option<PathBuf>,
    /// The socket a `nanus service` listens on.
    ///
    /// Defaults to `<nanus home>/run/agent.sock`, which is also the path a client
    /// computes, so a service and the interface that talks to it never have to exchange
    /// it. Setting it is for running two services on one machine.
    pub service_socket: Option<PathBuf>,
    /// Where a detached `nanus service` writes its output.
    ///
    /// A detached process has no terminal, so without this its diagnostics go nowhere at
    /// all. Defaults to `<nanus home>/nanus-service.log`.
    pub service_log: Option<PathBuf>,
    /// Whether a change of provider, model, or effort is remembered for the next start.
    ///
    /// On by default: the interface changes the selection of a running agent, and the record of
    /// that change is what the next start begins from. `false` means no selection file is read
    /// or written at all, so this configuration is the whole answer at every start — for an
    /// embedding host that keeps its own default, or a deployment that wants this file to be
    /// the only durable state.
    pub remember_selection: bool,
    /// Where the remembered selection is read from and written to.
    ///
    /// Defaults to `<nanus home>/selection.toml`. Read only when `remember_selection` is on. A
    /// relative path is taken inside the nanus home, not the working directory, so a service and
    /// a terminal started in different directories still agree on one file. Setting it gives an
    /// embedding host a default of its own while its sessions stay in the shared home.
    pub selection_file: Option<PathBuf>,
    /// The nanus home: where sessions, file-backed secrets, the archive, and the run directory
    /// live, and what every `<nanus home>` default in this file is relative to.
    ///
    /// Unset, the home is `$NANUS_HOME` when that is set and `<config dir>/nanus` otherwise, which
    /// is what every configuration written before this field existed still gets. Set, it wins over
    /// both: a value written into a configuration is a decision about *this* agent, while the
    /// variable is inherited by every process a shell starts. It must be an absolute path — a
    /// relative one would name a different home in every working directory, so a service and a
    /// terminal would disagree about which sessions exist — and a relative or empty one is
    /// refused rather than resolved. Setting it gives an embedding host a home of its own,
    /// without `NANUS_HOME`, which a process can only set for itself with `unsafe`.
    pub home: Option<PathBuf>,
    /// The service name a credential is filed under, in the platform's own store and the file
    /// store.
    ///
    /// Defaults to `nanus`. The platform store is shared by every program the user runs, so two
    /// agents with separate homes still read and write the same keychain items unless they file
    /// them under different names: an embedding host that keeps its own credentials sets this
    /// beside `home`. The file store keeps any other name's keys in a directory of their own
    /// (`<nanus home>/service-secrets/<name>`), so two agents sharing a home but not a name
    /// never read each other's either; the environment is the process's, and is read under any
    /// name. A name is lowercase ASCII letters, digits, `-`, `_` and `.`, starting with a letter
    /// or digit; anything else — an empty one included — is refused rather than read as the
    /// default. Named for credentials rather than secrets because the configuration holds none:
    /// nothing in its rendering or its file is spelled "secret", which a test asserts.
    pub credential_service: Option<String>,
    /// Named user-defined provider instances (`[providers.<name>]`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, CustomProviderConfig>,
}

impl Default for NanusConfig {
    fn default() -> Self {
        Self {
            config_version: CONFIG_VERSION,
            provider: None,
            plan: None,
            base_url: None,
            http_version: HttpVersion::default(),
            model: None,
            max_tokens: None,
            reasoning_effort: None,
            approval_policy: ApprovalPolicy::default(),
            approved_tools: Vec::new(),
            sandbox_mode: SandboxMode::default(),
            max_steps_per_turn: DEFAULT_MAX_STEPS_PER_TURN,
            context_budget: None,
            context_working_target: None,
            context_cold_fit: true,
            context_hide_break_even: true,
            max_parallel_tools: DEFAULT_MAX_PARALLEL_TOOLS,
            tui_detail: TuiDetail::default(),
            tui_theme: TuiTheme::default(),
            tui_mouse: true,
            markdown: true,
            mermaid: true,
            read_video: false,
            ffmpeg_dir: None,
            video_analysis_budget: DEFAULT_VIDEO_ANALYSIS_BUDGET,
            system_prompt: None,
            workspace_root: None,
            service_socket: None,
            service_log: None,
            remember_selection: true,
            selection_file: None,
            home: None,
            credential_service: None,
            providers: BTreeMap::new(),
        }
    }
}

/// The startup migrations this build knows how to apply, in ascending order.
///
/// The chain is data, not control flow: adding a version means adding one entry
/// here and bumping [`CONFIG_VERSION`], and the kernel applies whatever steps lie
/// between the file's version and this build's.
const MIGRATIONS: [Migration; 1] = [Migration::new(
    0,
    1,
    "rename the pre-1.0 `max_output_tokens` field to `max_tokens`",
    rename_max_output_tokens,
)];

/// Renames the pre-1.0 `max_output_tokens` field to `max_tokens`.
///
/// A migration reads and writes raw JSON rather than the typed config, because
/// the typed struct cannot represent the *old* shape — that is the whole reason
/// migrations exist.
fn rename_max_output_tokens(document: &mut Value) -> Result<(), nanus_kernel::Error> {
    let Some(table) = document.as_object_mut() else {
        return Err(nanus_kernel::Error::Config(String::from(
            "the configuration document is not a table",
        )));
    };
    if let Some(legacy) = table.remove("max_output_tokens") {
        table.entry("max_tokens").or_insert(legacy);
    }
    Ok(())
}

/// Reads the version a document declares: zero when it declares none.
///
/// An absent version is the pre-1.0 shape and is migrated from the start. A version that is
/// *present* and not a whole number — `"2"`, `1.5`, `-1` — used to be read as absent too, so a
/// file a newer build wrote with its version quoted was migrated as though it were the oldest
/// shape and then stamped with this build's version, instead of being refused. It is a document
/// that does not fit the schema, and it is reported as one.
fn declared_version(document: &Value, path: &Path) -> Result<u32, ConfigError> {
    let Some(declared) = document.get("config_version") else {
        return Ok(0);
    };
    if let Some(whole) = declared.as_u64() {
        // A number too large for the field is newer than anything this build could know.
        return Ok(u32::try_from(whole).unwrap_or(u32::MAX));
    }
    // Decoded only for its error, which says what was found and what was expected.
    serde_json::from_value::<u32>(declared.clone()).map_err(|source| ConfigError::Invalid {
        path: path.to_path_buf(),
        source,
    })
}

impl NanusConfig {
    /// Loads the configuration using the documented precedence.
    ///
    /// A path that does not exist yields [`NanusConfig::default`]; a path that
    /// exists but is malformed is an error. Silence is for absence, never for
    /// damage.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when the file cannot be read, is not TOML, does
    /// not fit the schema, or was written by a newer build.
    pub fn load(explicit: Option<&Path>) -> Result<Self, ConfigError> {
        let path = Self::source_path(explicit)?;
        if !path.exists() {
            tracing::debug!(path = %path.display(), "no configuration file; using defaults");
            return Ok(Self::default());
        }
        Self::load_from(&path)
    }

    /// Loads the configuration from exactly `path`.
    ///
    /// # Errors
    ///
    /// As [`NanusConfig::load`], minus the precedence.
    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        assert!(
            !path.as_os_str().is_empty(),
            "a configuration path is named"
        );
        let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml(&text, path)
    }

    /// Parses and migrates a configuration document.
    ///
    /// The migration runs on the raw document *before* deserialisation, because
    /// the typed struct cannot represent a pre-migration shape and because the
    /// struct's `Default` would otherwise hide a missing `config_version`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Malformed`] for invalid TOML,
    /// [`ConfigError::UnsupportedVersion`] for a newer file,
    /// [`ConfigError::Migration`] when a step fails, and
    /// [`ConfigError::Invalid`] when the migrated document does not fit.
    pub fn from_toml(text: &str, path: &Path) -> Result<Self, ConfigError> {
        assert!(
            !text.is_empty() || path.exists(),
            "an empty document came from a file"
        );
        let parsed: toml::Value =
            toml::from_str(text).map_err(|source| ConfigError::Malformed {
                path: path.to_path_buf(),
                source,
            })?;
        let document = serde_json::to_value(parsed).map_err(|source| ConfigError::Invalid {
            path: path.to_path_buf(),
            source,
        })?;
        let config = Self::migrate_from(document, path)?;
        tracing::debug!(path = %path.display(), version = config.config_version, "loaded configuration");
        Ok(config)
    }

    /// Runs the migration chain over a raw document and deserialises the result.
    ///
    /// # Errors
    ///
    /// As [`NanusConfig::from_toml`] for the version and migration failures.
    pub fn migrate(document: Value) -> Result<Self, ConfigError> {
        Self::migrate_from(document, Path::new("<migrated document>"))
    }

    /// [`NanusConfig::migrate`], for a document read from `path`, which a failure then names.
    fn migrate_from(mut document: Value, path: &Path) -> Result<Self, ConfigError> {
        let found = declared_version(&document, path)?;
        if found > CONFIG_VERSION {
            return Err(ConfigError::UnsupportedVersion {
                found,
                supported: CONFIG_VERSION,
            });
        }
        let applied = run_startup_migrations(&mut document, found, CONFIG_VERSION, &MIGRATIONS)?;
        assert_eq!(
            applied, CONFIG_VERSION,
            "the migration chain reaches this build's version"
        );
        if let Some(table) = document.as_object_mut() {
            table.insert(String::from("config_version"), Value::from(applied));
        }
        serde_json::from_value(document).map_err(|source| ConfigError::Invalid {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Returns the path the configuration would be read from, by precedence.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::NoConfigDirectory`] when neither an explicit path,
    /// nor [`CONFIG_ENV`], nor a platform configuration directory is available.
    pub fn source_path(explicit: Option<&Path>) -> Result<PathBuf, ConfigError> {
        if let Some(path) = explicit {
            assert!(
                !path.as_os_str().is_empty(),
                "an explicit configuration path is not empty"
            );
            return Ok(path.to_path_buf());
        }
        if let Some(raw) = std::env::var_os(CONFIG_ENV)
            && !raw.is_empty()
        {
            return Ok(PathBuf::from(raw));
        }
        Self::default_path()
    }

    /// Returns the platform configuration path: `<config dir>/nanus/config.toml`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::NoConfigDirectory`] when the platform lookup fails.
    pub fn default_path() -> Result<PathBuf, ConfigError> {
        use etcetera::BaseStrategy as _;
        let strategy =
            etcetera::choose_base_strategy().map_err(|error| ConfigError::NoConfigDirectory {
                reason: error.to_string(),
            })?;
        let path = strategy.config_dir().join("nanus").join("config.toml");
        assert!(path.is_absolute(), "a platform config path is absolute");
        Ok(path)
    }

    /// Writes the configuration to the precedence-resolved path.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when the path cannot be resolved or written.
    pub fn save(&self, explicit: Option<&Path>) -> Result<PathBuf, ConfigError> {
        let path = Self::source_path(explicit)?;
        self.save_to(&path)?;
        Ok(path)
    }

    /// Writes the configuration to exactly `path`, atomically.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Serialize`] when the document cannot be encoded and
    /// [`ConfigError::Io`] when the write, sync, or rename fails.
    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        assert!(
            !path.as_os_str().is_empty(),
            "a configuration path is named"
        );
        let body =
            toml::to_string_pretty(self).map_err(|source| ConfigError::Serialize { source })?;
        write_atomic(path, &body)
    }
}

/// Writes `body` to `path` atomically: a temp file in the same directory, then a
/// rename, so a reader never observes a half-written configuration.
fn write_atomic(path: &Path, body: &str) -> Result<(), ConfigError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let temp = temp_path(path);
    let io = |source: std::io::Error, at: &Path| ConfigError::Io {
        path: at.to_path_buf(),
        source,
    };
    {
        let mut file = fs::File::create(&temp).map_err(|source| io(source, &temp))?;
        file.write_all(body.as_bytes())
            .map_err(|source| io(source, &temp))?;
        // fsync before the rename is what makes the rename a commit rather than a
        // hope: without it a crash can leave a zero-length file under the real name.
        file.sync_all().map_err(|source| io(source, &temp))?;
    }
    if let Err(source) = fs::rename(&temp, path) {
        if fs::remove_file(&temp).is_ok() {
            tracing::debug!(temp = %temp.display(), "discarded the temporary file");
        }
        return Err(io(source, path));
    }
    Ok(())
}

/// Builds a unique sibling temp path for `path`.
fn temp_path(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = path.file_name().and_then(OsStr::to_str).map_or_else(
        || format!(".nanus.{pid}.{seq}.tmp"),
        |name| format!(".{name}.{pid}.{seq}.tmp"),
    );
    path.with_file_name(name)
}
