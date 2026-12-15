//! Assembling a running harness from a configuration.
//!
//! Everything below the kernel is a plugin, and this module is where the shipped set
//! is named. It is deliberately the *only* place that knows which concrete adapters
//! exist: the loop depends on the `llm` service, the tools depend on `fs` and
//! `shell`, and nothing depends on `DeepSeekLlm` or `LocalFs`.
//!
//! ## Why composition is a function that returns a context
//!
//! The kernel resolves dependencies, so this function does not order anything. It
//! mounts the adapters and the loop, and the runtime activates each as its
//! requirements appear. That is what makes a different filesystem or a different
//! model a one-line change here rather than a refactor.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use nanus_adapter_anthropic::{AnthropicConfig, AnthropicLlm};
use nanus_adapter_config::NanusConfig;
use nanus_adapter_deepseek::{DeepSeekConfig, DeepSeekLlm};
use nanus_adapter_local::{LocalFs, LocalShell, SystemClock};
use nanus_adapter_openai::{OpenAiConfig, OpenAiLlm, Protocol, Vendor, oauth};
use nanus_adapter_secret::Secrets;
use nanus_adapter_store::JsonlStore;
use nanus_domain::{AgentConfig, Origin, Session, ToolName};
use nanus_kernel::{Context, Kernel, MountContext, Plugin, PluginId};
use nanus_ports::{
    ClockHandle, FsHandle, LlmEvent, LlmHandle, LlmPort, LlmStream, ReasoningEffort, SandboxPolicy,
    Secret, SecretHandle, SecretPort, ShellHandle, StoreHandle,
};

#[path = "compose/audit.rs"]
mod audit;

pub use audit::{StockAuditRoutes, audit_routes};

use crate::ToolRegistryHandle;
use crate::agent_loop::AgentRunner;
use crate::error::BundleError;
use crate::provider::{DEFAULT_PLAN, Provider, ProviderEntry, ProviderId, Selection};
use crate::renewal::{REFRESH_MARGIN, RenewingGrant, renew_and_store};
use crate::selection::LastSelection;

/// The default system prompt.
///
/// Short on purpose. Every sentence here is a sentence the model reads on every
/// request, and a prompt that describes a tool's behaviour in prose duplicates what
/// the tool's own description already says.
pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are nanus, a coding agent working in a single workspace.

Use the tools available to you: read and search the workspace to understand it \
before changing it, edit files rather than rewriting them, and run commands to \
verify your work. Prefer finding out to assuming.

Your working directory is the workspace root. A non-zero exit code from `bash` is \
a result, not a failure of the tool: read the output and decide what to do next.";

/// The model adapter a composition falls back to when no provider credential is available.
///
/// It is not a provider and it never answers: every request fails with the sentence that says
/// how to configure one. It exists so an agent can *start* without a credential, so the
/// interface opens and the reader can run `/provider` — the failure then arrives where it can
/// be acted on, rather than as a refusal to open the program at all.
///
/// The model id it reports is the one the configuration resolved to, so the title bar still
/// names what *would* answer once a credential is supplied.
struct UnconfiguredLlm {
    /// The model id the resolved selection named.
    model: String,
    /// How to configure a provider, in the words the reader needs.
    reason: String,
}

impl LlmPort for UnconfiguredLlm {
    fn model(&self) -> &str {
        &self.model
    }

    fn stream_chat(&self, _request: nanus_ports::ChatRequest) -> LlmStream {
        // A stream that fails once, rather than a panic: the loop reads it like any other
        // model failure and reports it to whoever asked. Nothing is surfaced until a request
        // is made, which is what lets the agent start and the interface open first.
        let error = LlmEvent::Error(self.reason.clone());
        Box::pin(futures::stream::once(async move { error }))
    }
}

/// A composed harness: the kernel context, the runner, and the service handles.
///
/// The handles are kept so a caller can reach the store (to list sessions) or the
/// clock (to timestamp a new session) without resolving them from the context.
pub struct Harness {
    /// The running composition.
    pub context: Context,
    /// The loop, ready to run turns.
    pub runner: Rc<AgentRunner>,
    /// The session store.
    pub store: StoreHandle,
    /// The clock.
    pub clock: ClockHandle,
    /// What provider the harness is talking to, and how to change it.
    ///
    /// Replaces a bare adapter handle: the switch owns the model adapter the runner issues requests
    /// through, so a provider change reaches the loop rather than being a fact kept beside it.
    pub switch: Rc<ProviderSwitch>,
    /// Whether a provider credential was found, and therefore whether a request can run.
    ///
    /// `false` is the unconfigured agent: it started, and the interface it serves can configure
    /// a provider with `/provider`. The adapter in force is the placeholder that reports the
    /// missing credential on the first request.
    configured: bool,
    /// The shell the tools run programs through, kept so shutdown can end what is running.
    shell: ShellHandle,
    /// What a session created here is being run under.
    ///
    /// Kept on the harness rather than passed to [`Harness::new_session`], so a session is
    /// stamped by the composition that will actually run it: a caller cannot forget to
    /// pass it, and cannot pass a different one than the runner is using.
    origin: Origin,
}

impl core::fmt::Debug for Harness {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Harness")
            .field("model", &self.switch.model())
            .field("steps", &self.context.stats())
            .finish_non_exhaustive()
    }
}

impl Harness {
    /// Returns the number of tools the harness exposes to the model.
    ///
    /// Read from the runner, which is what assembles the schemas a request carries: the
    /// registered toolset plus the goal tools the loop dispatches itself. Asking the published
    /// registry would count only its half, and the count an agent advertises in its handshake
    /// would then disagree with what the model is offered.
    #[must_use]
    pub fn tool_count(&self) -> usize {
        self.runner.tool_count()
    }

    /// Returns the model ids a client may switch this harness between.
    #[must_use]
    pub fn models(&self) -> Vec<String> {
        self.switch.models()
    }

    /// Returns the model adapter in force, for its model id.
    ///
    /// Read through the runner rather than kept beside it: a client may switch providers, which
    /// replaces the adapter, and a copy here would be a second answer to a question that has one.
    #[must_use]
    pub fn llm(&self) -> LlmHandle {
        self.runner.llm()
    }

    /// Returns whether a provider credential was found when this harness was built.
    ///
    /// `false` means the agent started unconfigured: it can be told to switch to a provider whose
    /// credential is stored, and until it is, every request fails with the sentence that says so.
    #[must_use]
    pub const fn configured(&self) -> bool {
        self.configured
    }

    /// Starts a new session.
    ///
    /// The session records what this composition is configured to do, so a transcript can
    /// say which model and which permission state produced it. A session loaded from the
    /// store keeps whatever it recorded when it was created: resuming does not restamp it,
    /// because the earlier part of the conversation really was produced by the earlier
    /// configuration and rewriting that would be a lie about the past.
    #[must_use]
    pub fn new_session(&self, workspace: &Path) -> Session {
        new_session(&self.clock, workspace).with_origin(self.origin.clone())
    }

    /// Tears the composition down, reverting every plugin's effects.
    ///
    /// Every process group a tool call started and has not finished is killed first. A turn
    /// that was interrupted has dropped its call and ended its group already; this is for
    /// the call still in flight when the agent is told to stop, whose task the runtime has
    /// not dropped yet and whose programs would otherwise outlive the agent that ran them.
    ///
    /// # Errors
    ///
    /// Returns the first revert failure. Remaining plugins still revert, because a
    /// partially unwound context is more useful than one abandoned halfway.
    pub fn shutdown(&self) -> Result<(), BundleError> {
        use futures::FutureExt as _;
        // This runs outside the runtime, so the port is polled once rather than awaited: the
        // local shell signals synchronously, and one that would have to wait is not waited
        // for by a process that is leaving.
        match self.shell.kill_all().now_or_never() {
            Some(Ok(0)) => {}
            Some(Ok(killed)) => tracing::debug!(killed, "process groups ended at shutdown"),
            Some(Err(error)) => tracing::warn!(%error, "process groups could not be ended"),
            None => tracing::warn!("the shell did not end its process groups in time"),
        }
        self.context
            .shutdown()
            .map_err(|error| BundleError::Kernel(error.to_string()))
    }
}

/// A harness whose adapters are built but whose composition is not yet mounted.
///
/// This exists to keep two things apart that must not be mixed:
///
/// 1. **Async bootstrap.** Opening the session store awaits, and so does the agent
///    loop, so both must run while the caller is inside a runtime.
/// 2. **Synchronous composition.** The kernel drives its plugin hooks with its own
///    `block_on`, and `block_on` cannot be called from inside a runtime: doing so
///    panics with "cannot start a runtime from within a runtime".
///
/// So [`compose`] awaits everything that needs awaiting and returns this, and
/// [`Pending::start`] mounts the kernel after the caller has left the runtime. The
/// type is the seam that makes the ordering a compile-time fact rather than a
/// convention someone has to remember.
pub struct Pending {
    config: NanusConfig,
    workspace: PathBuf,
    /// What the configuration resolved to: the provider, plan, model, and endpoint.
    selection: Selection,
    /// Whether a credential was found for the selected provider.
    ///
    /// Carried from [`compose`] to [`Pending::start`], where it decides whether the harness
    /// reports itself configured.
    configured: bool,
    /// The credential stores, as the chain this composition consults.
    secrets: SecretHandle,
    fs: FsHandle,
    shell: ShellHandle,
    clock: ClockHandle,
    store: StoreHandle,
    llm: LlmHandle,
    /// The effort a remembered selection asked for, if any.
    ///
    /// Carried rather than folded into the configuration because the configuration's field has
    /// four steps and a model's scale can have seven: an effort of `none` or `max` is a step the
    /// interface can choose and the configuration cannot name. Applied in [`Pending::start`],
    /// where the runner it belongs to exists.
    remembered_effort: Option<ReasoningEffort>,
    /// Where the selection was read from and where a change will be written, or `None` when the
    /// configuration keeps no record. Handed to the [`ProviderSwitch`], which is what an agent
    /// serving a link reaches when a client changes the selection.
    selection_file: Option<PathBuf>,
    /// The one tool registry this composition has: the runner's and the published service's.
    /// The broker the runner hands archive leases to the `bash` tool through.
    capture: crate::CaptureBroker,
    tools: ToolRegistryHandle,
    /// The host's tool installers, in the order they were queued; run by [`Pending::start`].
    installers: Vec<crate::host_tools::ToolInstaller>,
}

impl core::fmt::Debug for Pending {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Pending")
            .field("model", &self.llm.model())
            .field("tools", &self.tools.borrow().len())
            .field("installers", &self.installers.len())
            .finish_non_exhaustive()
    }
}

impl Pending {
    /// Queues an installer for a host's own tools, run when the harness starts.
    ///
    /// The installer is handed a [`HostTools`](crate::host_tools::HostTools): the registry, and
    /// the composition's filesystem, shell, clock, workspace and provider switch to build tools
    /// over. It runs inside [`Pending::start`] after the stock tools and any configured optional
    /// tool are registered and before the harness is returned, so what it registers is in the
    /// count the link handshake advertises and in the first request's schemas. Installers run
    /// in the order they were queued.
    ///
    /// ```no_run
    /// # use nanus_adapter_config::NanusConfig;
    /// # use nanus_bundle::compose::compose;
    /// # use nanus_domain::{Destructive, ToolAccess, ToolCall, ToolDefinition, ToolExecutor,
    /// #     ToolFuture, ToolName, ToolResult, ToolSchema};
    /// struct Clock;
    /// impl ToolExecutor for Clock {
    ///     fn execute(&self, call: ToolCall) -> ToolFuture {
    ///         Box::pin(async move { ToolResult::success(call.id, serde_json::json!("noon")) })
    ///     }
    /// }
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let pending = nanus_kernel::runtime::block_on(compose(&NanusConfig::default()))?
    ///     .with_tools(|host| {
    ///         let schema = ToolSchema {
    ///             name: ToolName::new("host_time").map_err(|e| {
    ///                 nanus_bundle::BundleError::config(e.to_string())
    ///             })?,
    ///             description: "Return the host's wall-clock time.".to_owned(),
    ///             parameters: serde_json::json!({ "type": "object", "properties": {} }),
    ///         };
    ///         host.register(
    ///             ToolDefinition::new(schema, Clock)
    ///                 .with_access(ToolAccess::Read)
    ///                 .with_destructive(Destructive::Never),
    ///         )
    ///     });
    /// let harness = pending.start()?;
    /// assert_eq!(harness.tool_count(), 13);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_tools(
        mut self,
        install: impl FnOnce(&mut crate::host_tools::HostTools<'_>) -> Result<(), BundleError> + 'static,
    ) -> Self {
        self.installers.push(Box::new(install));
        self
    }

    /// Returns whether a provider credential was found for the selected provider.
    ///
    /// `false` is the unconfigured agent: it will mount, and every request through it fails
    /// with the sentence naming the command that stores a credential.
    #[must_use]
    pub const fn configured(&self) -> bool {
        self.configured
    }

    /// Mounts the composition and returns the running harness.
    ///
    /// Must be called **outside** any async runtime, because the kernel drives plugin
    /// hooks with its own `block_on`. [`compose`] followed by [`Pending::start`] from
    /// a synchronous context is the intended shape:
    ///
    /// ```no_run
    /// # use nanus_adapter_config::NanusConfig;
    /// # use nanus_bundle::compose::{compose, Pending};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let config = NanusConfig::default();
    /// // Await the adapters, then leave the runtime before mounting.
    /// let pending = nanus_kernel::runtime::block_on(compose(&config))?;
    /// let harness = pending.start()?;
    /// # let _ = harness;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::Kernel`] when a plugin fails to mount, an installer's own error when
    /// one fails, and [`BundleError::Config`] when `approved_tools` names a tool the started agent
    /// does not offer.
    pub fn start(self) -> Result<Harness, BundleError> {
        let context = mount(&self)?;
        let runner = build_runner(
            &self.llm,
            &self.tools,
            &self.config,
            &self.selection,
            &self.workspace,
            &self.clock,
        )?
        .with_capture(self.capture.clone());
        // The effort a remembered selection asked for is put on the runner rather than into the
        // configuration, because it can name a step the configuration's field cannot. It goes on
        // before the origin is built, so the record says what the requests will carry rather
        // than what the configuration happened to say — and only when the active model accepts
        // effort steps, so removing `reasoning_effort` from a custom instance clears stale state.
        if let Some(effort) = self.remembered_effort
            && !runner.effort_levels(self.selection.model()).is_empty()
        {
            runner.set_effort(Some(effort));
        }
        // Built before the adapters are moved into the harness, and from the same
        // selection the runner was built from, so the record cannot disagree with what
        // the run will do.
        let origin = origin_of(&self.config, &self.selection, runner.effort());
        // Postconditions: the request model is the resolved one, and the registry the
        // runner dispatches from is the one the context published. The second is the
        // property this whole construction exists to hold — a runner over a *copy* of the
        // toolset would advertise tools it could not dispatch.
        assert_eq!(runner.config().model, self.selection.model());
        assert!(Rc::ptr_eq(
            &self.tools.0,
            &context
                .get(crate::tools_key())
                .map_err(|error| BundleError::Kernel(error.to_string()))?
                .0
        ));
        let runner = Rc::new(runner);
        let switch = Rc::new(ProviderSwitch {
            config: self.config.clone(),
            secrets: self.secrets.clone(),
            runner: Rc::clone(&runner),
            selection: core::cell::RefCell::new(self.selection),
            outgoing: core::cell::RefCell::new(None),
            selection_file: self.selection_file,
        });
        // Optional tools go on after the switch exists, because the one there is routes
        // through it. The stock seven are already registered and are not touched.
        if self.config.read_video {
            crate::video::install(&switch, &self.config, Rc::clone(&self.fs))?;
        }
        // A host's tools go on last, so a name a stock or optional tool holds is refused rather
        // than taken. A failed installer fails the start: a harness without a tool its host
        // asked for would offer the model less than the host promised it.
        let mut host = crate::host_tools::HostTools {
            tools: switch.runner_tools(),
            fs: &self.fs,
            shell: &self.shell,
            clock: &self.clock,
            workspace: &self.workspace,
            switch: &switch,
        };
        for install in self.installers {
            install(&mut host)?;
        }
        // The standing approvals go on after every tool is in, because which names exist is only
        // known now: a host's tool may be approved, and `read_video` only when it is offered.
        approve_configured(&runner, &self.config.approved_tools)?;
        Ok(Harness {
            context,
            runner,
            store: self.store,
            clock: self.clock,
            switch,
            configured: self.configured,
            shell: self.shell,
            origin,
        })
    }
}

/// Puts the configuration's standing approvals on the runner.
///
/// Refused rather than warned about, a name at a time: an approval that names no tool grants
/// nothing, so the agent is no less safe for running with it, but its author believes something is
/// in force that is not, and a warning in a log nobody reads is how that belief survives. The start
/// fails with the name, and the tools the agent does offer, instead.
///
/// # Errors
///
/// Returns [`BundleError::Config`] for a name that is not a tool name, or that no registered tool
/// has — a tool turned off, a misspelling, or one the loop runs itself.
fn approve_configured(runner: &AgentRunner, names: &[String]) -> Result<(), BundleError> {
    for name in names {
        let tool = ToolName::new(name.as_str()).map_err(|error| {
            BundleError::config(format!(
                "approved_tools: `{name}` is not a tool name: {error}"
            ))
        })?;
        runner
            .approve_tool(&tool)
            .map_err(|error| BundleError::config(format!("approved_tools: {error}")))?;
    }
    assert!(
        runner.approved_tools().len() <= names.len(),
        "nothing is approved that the configuration did not name"
    );
    Ok(())
}

/// The provider a harness is talking to, and how to change it.
///
/// A provider change is a *recomposition* of one plugin: the model adapter is rebuilt from the
/// configuration, the credential store, and the provider table, and the runner is pointed at the
/// replacement. Nothing else moves — the tools, the store, the sessions, and the system prompt are
/// the same objects they were — which is what lets a conversation survive a switch.
///
/// The configuration is kept rather than only its resolution: a switch names a provider and a plan,
/// and everything else (the workspace, the ceilings, the sandbox) has to be resolved again from the
/// same file the startup used.
pub struct ProviderSwitch {
    config: NanusConfig,
    secrets: SecretHandle,
    runner: Rc<AgentRunner>,
    selection: core::cell::RefCell<Selection>,
    /// The adapter a step is still sending through, and the selection it was built from, while
    /// a switch waits behind that step.
    ///
    /// A runner that holds its selection across a step queues a new adapter until the step
    /// ends, but `selection` above is what the reader *chose* and changes at once. Between the
    /// two, anything that asks "which provider is this conversation on" has to be answered from
    /// the adapter actually in use, so the selection being left is kept beside that adapter
    /// until the runner lets go of it.
    outgoing: core::cell::RefCell<Option<(LlmHandle, Selection)>>,
    /// Where a change of selection is remembered, or `None` when it is not.
    selection_file: Option<PathBuf>,
}

impl ProviderSwitch {
    /// Returns where a change of provider, model, or effort is remembered for the next start.
    ///
    /// The same file this composition read its starting selection from — see
    /// [`LastSelection::location`] — so a writer that asks here cannot record a default the next
    /// start will not read. `None` means the configuration turned remembering off, and a change
    /// is in force for this agent's life only.
    #[must_use]
    pub fn selection_file(&self) -> Option<&Path> {
        self.selection_file.as_deref()
    }

    /// Returns the name of the provider in force.
    #[must_use]
    pub fn provider(&self) -> String {
        self.selection.borrow().provider_name().to_owned()
    }

    /// Returns the plan in force.
    #[must_use]
    pub fn plan(&self) -> String {
        self.selection.borrow().plan_name().to_owned()
    }

    /// Returns every provider (built-in and configured custom instances) this agent offers.
    #[must_use]
    pub fn catalogue(&self) -> Vec<ProviderEntry> {
        crate::provider::catalogue_for(&self.config.providers)
    }

    /// Returns `true` when `name` names a built-in provider or a configured `[providers.<name>]`.
    #[must_use]
    pub fn has_provider(&self, name: &str) -> bool {
        Provider::parse(name).is_some() || self.config.providers.contains_key(name)
    }

    /// Returns `true` when the active provider accepts free-form `/model <id>` values.
    #[must_use]
    pub fn allows_custom_models(&self) -> bool {
        self.selection.borrow().allows_custom_models()
    }

    /// Returns `true` when `provider` requires a stored or environment credential.
    #[must_use]
    pub fn requires_credential(&self, provider: &str, _plan: Option<&str>) -> bool {
        Provider::parse(provider).is_some()
    }

    /// Returns `true` when `provider`'s `plan` is reached with an OAuth authorization.
    #[must_use]
    pub fn credential_is_oauth(&self, provider: &str, plan: Option<&str>) -> bool {
        Provider::parse(provider).is_some_and(|builtin| builtin.credential_is_oauth(plan))
    }

    /// Returns the environment variable fallback for `provider`'s `plan`, when it has one.
    #[must_use]
    pub fn credential_env(&self, provider: &str, plan: Option<&str>) -> Option<String> {
        if let Some(builtin) = Provider::parse(provider) {
            return builtin.credential_env(plan).map(str::to_owned);
        }
        self.config
            .providers
            .contains_key(provider)
            .then(|| nanus_adapter_secret::EnvBackend::variable(provider))
    }

    /// Resolves the secret-store account name for `provider` and `plan`.
    fn account_for(&self, provider: &str, plan: Option<&str>) -> Result<String, BundleError> {
        if let Some(builtin) = Provider::parse(provider) {
            return Ok(builtin.credential_account(plan).to_owned());
        }
        if self.config.providers.contains_key(provider) {
            let plan_name = plan.unwrap_or(DEFAULT_PLAN);
            if plan_name != DEFAULT_PLAN {
                return Err(BundleError::config(format!(
                    "unknown plan {plan_name:?} for {provider}: it offers {DEFAULT_PLAN}"
                )));
            }
            return Ok(provider.to_owned());
        }
        Err(BundleError::config(format!(
            "unknown provider {provider:?}"
        )))
    }

    /// Returns the model the current provider will name in its next request.
    #[must_use]
    pub fn model(&self) -> String {
        self.selection.borrow().model().to_owned()
    }

    /// Returns the model ids the provider in force offers, the one in use first.
    #[must_use]
    pub fn models(&self) -> Vec<String> {
        let selection = self.selection.borrow();
        let current = selection.model().to_owned();
        let mut models: Vec<String> = selection.models().to_vec();
        if !models.contains(&current) {
            models.insert(0, current);
        }
        models
    }

    /// Whether the model in force has verified image input on the adapter in force.
    ///
    /// Read from the runner at the moment of the question, not remembered: a switch of model or
    /// provider changes the answer between two calls, and `read_video` must follow it.
    pub(crate) fn main_model_sees_images(&self) -> bool {
        let model = self.runner.model();
        let capabilities = self.runner.llm().capabilities(&model);
        capabilities.image_input == nanus_ports::ImageInputSupport::Supported
            && capabilities.require_image_profile(&model).is_ok()
    }

    /// The registry the runner dispatches from, for registering an optional tool.
    pub(crate) fn runner_tools(&self) -> &ToolRegistryHandle {
        self.runner.tools()
    }

    /// The selection the runner's adapter in force was built from, copied out.
    ///
    /// The chosen selection, except while a switch is queued behind a step that holds the
    /// previous adapter: then it is the selection being left, because that is the provider the
    /// step's requests are still going to. Asked by identity of the adapter rather than by a
    /// flag, so nothing has to tell this type when the runner's hold ends.
    pub(crate) fn selection_in_force(&self) -> Selection {
        let in_use = self.runner.llm();
        let mut outgoing = self.outgoing.borrow_mut();
        match outgoing.as_ref() {
            Some((adapter, selection)) if Rc::ptr_eq(adapter, &in_use) => selection.clone(),
            _ => {
                // The step that held the previous adapter is over, so it is let go of too.
                *outgoing = None;
                self.selection.borrow().clone()
            }
        }
    }

    /// Builds an adapter for `model` on the provider, plan, endpoint and credential in force.
    ///
    /// The one way a helper model is reached: the provider, plan, endpoint and credential account
    /// all come from the selection in force, so a helper can never be a different provider or be
    /// sent a key stored for another plan. Only the model id differs. "In force" is the adapter
    /// the runner is sending through now ([`Self::selection_in_force`]), not a switch still
    /// waiting for the step that asks to end.
    pub(crate) async fn adapter_for(
        &self,
        model: &str,
    ) -> Result<(LlmHandle, Selection), BundleError> {
        let current = self.selection_in_force();
        let mut config = self.config.clone();
        config.provider = Some(current.provider_name().to_owned());
        config.plan = Some(current.plan_name().to_owned());
        config.base_url = Some(current.endpoint().to_owned());
        config.model = Some(model.to_owned());
        let selection = Selection::resolve(&config)?;
        let credential = resolve_credential(&self.secrets, &selection).await?;
        let llm = build_llm(&config, &selection, credential.as_ref(), &self.secrets)?;
        Ok((llm, selection))
    }

    /// Returns whether a credential is configured for `provider`'s `plan`.
    ///
    /// Asked of the store rather than remembered, because a key set from another terminal between
    /// two attempts has to be seen: the answer is what decides whether a switch can go ahead. The
    /// plan matters — z.ai's coding subscription has an account of its own, so an API key already
    /// stored is not one for it.
    pub async fn has_credential(&self, provider: &str, plan: Option<&str>) -> bool {
        let Ok(account) = self.account_for(provider, plan) else {
            return false;
        };
        matches!(
            self.secrets.get(&account).await,
            Ok(Some(ref secret)) if !secret.is_blank()
        )
    }

    /// Files a credential for `provider`'s `plan`.
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::Config`] when the provider or plan is unknown or when the store
    /// refuses the write, so a key that could not be saved is a sentence rather than a switch
    /// that silently cannot happen.
    pub async fn set_credential(
        &self,
        provider: &str,
        plan: Option<&str>,
        key: &str,
    ) -> Result<(), BundleError> {
        if key.trim().is_empty() {
            return Err(BundleError::config("a credential is not empty"));
        }
        let account = self.account_for(provider, plan)?;
        self.secrets
            .set(&account, key)
            .await
            .map_err(|error| BundleError::config(format!("{account}: {error}")))
    }

    /// Starts an authorization for `provider`'s `plan`.
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::Config`] when the plan is reached with a key rather than an
    /// authorization, or when the authorization service cannot be reached.
    pub async fn begin_authorization(
        &self,
        provider: Provider,
        plan: Option<&str>,
    ) -> Result<crate::authorize::PendingAuth, BundleError> {
        crate::authorize::begin_for(provider, plan).await
    }

    /// Polls an authorization once, filing the token set when the user has finished.
    ///
    /// `false` means still waiting. The caller decides how long to keep asking; the service's own
    /// code expires on its own.
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::Config`] when the service cannot be reached or refuses the poll, and
    /// when the store refuses the write.
    pub async fn poll_authorization(
        &self,
        pending: &crate::authorize::PendingAuth,
    ) -> Result<bool, BundleError> {
        crate::authorize::poll(&self.secrets, pending).await
    }

    /// Rebuilds the model adapter for `provider` and `plan`, and points the runner at it.
    ///
    /// Returns the model ids the new provider offers. The startup configuration's other fields are
    /// carried over, and its provider, plan, and model are overwritten: a switch names a provider,
    /// not a whole configuration, so everything else has to stay what the file said. Its endpoint
    /// stays with the provider and plan it was written for, and goes with neither of them.
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::Config`] when the provider or plan is unknown, the plan is one this
    /// build refuses, or no credential is configured — the same resolutions composition performs, so
    /// a switch cannot land on a provider a fresh run would refuse.
    pub async fn switch(
        &self,
        provider: &str,
        plan: Option<&str>,
    ) -> Result<Vec<String>, BundleError> {
        let config = switched_config(&self.config, provider, plan);
        let selection = Selection::resolve(&config)?;
        let credential = resolve_credential(&self.secrets, &selection).await?;
        let llm = build_llm(&config, &selection, credential.as_ref(), &self.secrets)?;
        // Read before the switch: what is being left, and the adapter it was sending through.
        let leaving = self.selection_in_force();
        let in_use = self.runner.llm();
        self.runner.set_llm(llm);
        // A runner that still answers with the same adapter has queued the new one behind a
        // held step, and that step's helper requests belong to the provider being left.
        let queued = Rc::ptr_eq(&self.runner.llm(), &in_use);
        *self.outgoing.borrow_mut() = queued.then_some((in_use, leaving));
        self.runner.set_model(selection.model());
        // The effort in force was chosen for the model being left, and the steps a model takes
        // differ, so it goes back to the adapter's own default rather than naming a step the new
        // model may not accept.
        self.runner.set_effort(None);
        // Per-instance prompt budget follows the provider switch, queued behind held steps.
        self.runner.set_context_budget(
            selection
                .instance_context_budget()
                .and_then(core::num::NonZeroU32::new),
        );
        *self.selection.borrow_mut() = selection;
        Ok(self.models())
    }
}

/// Returns the configuration a switch to `provider` and `plan` is resolved from.
///
/// The model belongs to the provider being left, so it is dropped and resolved afresh: a
/// `DeepSeek` id sent to `OpenAI` is a refused request, not a substitution.
///
/// The endpoint the configuration names is where *its* provider and plan are reached, so it is
/// kept only for a switch that lands on that same pair — choosing the provider already in force,
/// or coming back to it — and dropped for any other, where it would carry the new provider's key
/// to the old one's gateway. Dropping it for the same pair was the mirror of that mistake: a key
/// issued by a gateway went to the provider's own host.
fn switched_config(startup: &NanusConfig, provider: &str, plan: Option<&str>) -> NanusConfig {
    let mut config = startup.clone();
    // Asked before the fields it compares are overwritten.
    if !LastSelection::same_route(startup, provider, plan) {
        config.base_url = None;
    }
    config.provider = Some(provider.to_owned());
    config.plan = plan.map(str::to_owned);
    config.model = None;
    config
}

/// Builds the record of what a session created here is being run under.
///
/// Read from the same selection the runner and the prompt are built from, so the
/// recorded facts are the ones in force rather than ones a caller restated. The effort is
/// the runner's own answer — the chosen step when a caller chose one, and otherwise what the
/// adapter applies to a request naming the model in force that sets none, which is the only
/// place that answer exists. It is left absent when the model in force takes no step: an
/// Anthropic model that predates the parameter is recorded as having no effort, which is an
/// absence rather than a default.
fn origin_of(
    config: &NanusConfig,
    selection: &Selection,
    effort: Option<ReasoningEffort>,
) -> Origin {
    Origin {
        model: Some(selection.model().to_owned()),
        effort: effort.map(|effort| effort.as_str().to_owned()),
        sandbox: Some(config.sandbox_mode.as_str().to_owned()),
        approval: Some(config.approval_policy.as_str().to_owned()),
        harness: Some(format!("nanus/{}", env!("CARGO_PKG_VERSION"))),
    }
}

/// Overlays the selection a previous change left behind onto a configuration.
///
/// The record is written when an interface changes the provider, model, or effort of a running
/// agent (see [`LastSelection`]); this is the read that makes the next start begin there. A
/// configuration is complete without it, so an absent or unreadable record changes nothing, and
/// so does `file` being `None` — the configuration's own `remember_selection = false`, which
/// [`LastSelection::location`] answers.
///
/// Returns the remembered effort, which is *not* folded into the configuration: the
/// configuration's field has four steps and a model's scale can have seven, so `none` and `max`
/// have nowhere to go. The caller puts it on the runner instead.
pub fn apply_remembered(config: &mut NanusConfig, file: Option<&Path>) -> Option<ReasoningEffort> {
    let remembered = file.and_then(LastSelection::load_from).unwrap_or_default();
    remembered.apply(config);
    remembered.effort()
}

/// Builds the adapters a harness needs, leaving the kernel unmounted.
///
/// The caller awaits this, then leaves the runtime and calls [`Pending::start`]. See
/// [`Pending`] for why the two steps cannot be one.
///
/// # Errors
///
/// Returns [`BundleError::Config`] when the configuration or the API key is unusable,
/// and [`BundleError::Session`] when the session store cannot be opened.
pub async fn compose(config: &NanusConfig) -> Result<Pending, BundleError> {
    compose_with_secrets(config, None).await
}

/// Shared implementation of [`compose`], allowing tests to inject a [`SecretHandle`] directly.
async fn compose_with_secrets(
    config: &NanusConfig,
    injected_secrets: Option<SecretHandle>,
) -> Result<Pending, BundleError> {
    // Everything this composition keeps — sessions, file-backed secrets, the archive, the
    // remembered selection by default — is under one home, and the configuration decides which:
    // see [`store_home`]. Resolved once, so no two of them can disagree.
    let home = store_home(config)?;
    // The default this start begins from is the selection the last *change* left behind, when
    // there is one: the configuration resolves everything else, and resolves all of it when
    // nothing was recorded or the configuration keeps no record. Read before the selection is
    // resolved because that is the one place a provider, plan, or model is decided. Where the
    // record is was decided by the configuration, and the same answer goes to the switch, which
    // is where a change is written: the sessions stay in the home either way.
    let selection_file = LastSelection::location(config, &home)?;
    let mut config = config.clone();
    let remembered_effort = apply_remembered(&mut config, selection_file.as_deref());
    let workspace = workspace_root(&config)?;
    // Which provider, plan, model, and endpoint this run uses is decided before
    // anything is built, because a configuration that cannot resolve is a sentence
    // rather than a partly assembled harness.
    let selection = Selection::resolve(&config)?;
    // The secret stores are consulted by *account*, which is the provider's name, so
    // a key stored for one provider can never be sent to another.
    let secrets = match injected_secrets {
        Some(secrets) => secrets,
        None => secrets_in(&config, &home)?.handle(),
    };
    // A missing credential is the one failure an agent may start *through*: the interface opens
    // so the reader can supply one with `/provider`, and the placeholder reports it on the first
    // request. Every other failure still refuses to compose.
    let (llm, configured) = match build_adapter(&config, &selection, &secrets).await {
        Ok(llm) => (llm, true),
        Err(BundleError::Credential(reason)) => {
            let placeholder: LlmHandle = Rc::new(Box::new(UnconfiguredLlm {
                model: selection.model().to_owned(),
                reason,
            }));
            (placeholder, false)
        }
        Err(other) => return Err(other),
    };

    // The adapters are built before the kernel mounts them, because several need to
    // await (opening a store) and a plugin's `mount` hook should not block on I/O that
    // could have failed earlier. Building them here also means a failure to open the
    // store is reported before anything is mounted, so there is nothing to unwind.
    let fs = LocalFs::new(workspace.clone())
        .map_err(|error| BundleError::config(error.to_string()))?
        .handle();
    let policy = SandboxPolicy::new(config.sandbox_mode, workspace.clone());
    let shell = LocalShell::new(policy).handle();
    let clock = SystemClock::new().handle();
    let store = JsonlStore::new(home)
        .await
        .map_err(|error| BundleError::session(error.to_string()))?
        .handle();
    let capture = crate::CaptureBroker::new();
    let tools = build_tools(&fs, &shell, &capture)?;

    Ok(Pending {
        config,
        workspace,
        selection,
        configured,
        secrets,
        fs,
        shell,
        clock,
        store,
        llm,
        remembered_effort,
        selection_file,
        capture,
        tools,
        installers: Vec::new(),
    })
}

/// Builds the adapter for a resolved selection, reading the credential it needs.
///
/// The one place a selection becomes a runnable adapter.
///
/// # Errors
///
/// Returns [`BundleError::Credential`] when no store holds a credential for the provider, and
/// [`BundleError::Config`] when the adapter rejects the configuration.
async fn build_adapter(
    config: &NanusConfig,
    selection: &Selection,
    secrets: &SecretHandle,
) -> Result<LlmHandle, BundleError> {
    let credential = resolve_credential(secrets, selection).await?;
    build_llm(config, selection, credential.as_ref(), secrets)
}

/// Resolves the credential the selected provider needs.
///
/// One call covers every store: the chain is the platform keychain, then the private
/// file, then the environment — so a keychain entry, a `nanus auth set` file, and a
/// variable a CI job exports are all answered here, and the first one that has a value
/// wins.
///
/// Returns `Ok(None)` when the selection treats credentials as optional (`openai-chat-completions`
/// custom instances) and no store holds a value. Store read failures are still surfaced as
/// [`BundleError::Credential`] so an unreadable store never silently drops authentication.
///
/// # Errors
///
/// Returns [`BundleError::Credential`] when a required credential is missing or when a store
/// refuses to answer.
pub(crate) async fn resolve_credential(
    secrets: &SecretHandle,
    selection: &Selection,
) -> Result<Option<Secret>, BundleError> {
    let account = selection.credential_account();
    // A plan reached with an authorization has no variable to name and nothing to type: it is
    // completed in a browser, whichever door the reader came through, so the sentence names the two
    // commands that start it rather than a shell variable that does not exist.
    let hint = selection.credential_env().map_or_else(
        || {
            format!(
                "run `nanus auth login {account}` or choose it in the interface to authorize it"
            )
        },
        |env| format!("run `nanus auth set {account}`, or set {env}"),
    );
    match secrets.get(account).await {
        Ok(Some(secret)) if !secret.is_blank() => {
            // An authorization is a grant rather than a key, so an expired one is renewed here
            // rather than sent and refused.
            if selection.credential_is_oauth() {
                renew(secrets, selection, secret).await.map(Some)
            } else {
                Ok(Some(secret))
            }
        }
        Ok(_) if !selection.requires_credential() => Ok(None),
        Ok(_) => Err(BundleError::credential(format!(
            "no credential for {account}: {hint}"
        ))),
        // An unavailable platform store (for example a missing keychain binary) is not a
        // refusal when credentials are optional and no fallback held a value.
        Err(error) if !selection.requires_credential() && error.is_unavailable() => Ok(None),
        // The store failed rather than answering, so its own sentence is kept: a
        // locked keychain is a different problem from an unset key, and the fix is
        // different too.
        Err(error) => Err(BundleError::credential(format!(
            "no credential for {account}: {error}; {hint}"
        ))),
    }
}

/// Renews an authorization whose access token is at or past expiry, storing the new set.
///
/// A grant is a long-lived refresh token and a short-lived access token, so an authorization older
/// than its access token is renewed here rather than sent and refused. This is the check made when
/// an adapter is built; the adapter then asks a [`RenewingGrant`] as each request leaves, which
/// is what keeps the grant good for an agent that outlives it.
async fn renew(
    secrets: &SecretHandle,
    selection: &Selection,
    stored: Secret,
) -> Result<Secret, BundleError> {
    let account = selection.credential_account();
    let tokens = oauth::Tokens::decode(stored.expose())
        .map_err(|error| BundleError::config(format!("{account}: {error}")))?;
    if !tokens.is_expired(REFRESH_MARGIN) {
        return Ok(stored);
    }
    let renewed = renew_and_store(secrets, account, oauth::ISSUER, &tokens).await?;
    let encoded = renewed
        .encode()
        .map_err(|error| BundleError::config(format!("{account}: {error}")))?;
    Ok(Secret::new(encoded))
}

/// Opens the credential stores without composing a harness.
///
/// `nanus auth` needs the stores and nothing else — no model, no tools, no session
/// store — and demanding a credential in order to *store* one would be a circle. The
/// chain is the same one [`compose`] builds from the same configuration — its home's file
/// store and its service name in the platform store — so a key written here is found there,
/// and a host can ask whether one is present without composing.
///
/// # Errors
///
/// Returns [`BundleError::Session`] when no home directory can be determined, which is
/// where the private file store lives, and [`BundleError::Config`] when the configuration's
/// `home` or `credential_service` is refused.
pub fn open_secrets(config: &NanusConfig) -> Result<SecretHandle, BundleError> {
    let home = store_home(config)?;
    Ok(secrets_in(config, &home)?.handle())
}

/// Returns the name a configuration files credentials under in the platform store.
///
/// The configuration's `credential_service`, or `nanus` when it names none. The one place the
/// field is read, so a composition, [`open_secrets`], and a report of either cannot name two
/// different services. Whether the name is usable is decided where the chain is built.
#[must_use]
pub fn credential_service(config: &NanusConfig) -> &str {
    config
        .credential_service
        .as_deref()
        .unwrap_or(nanus_adapter_secret::DEFAULT_SERVICE)
}

/// Builds the credential chain a configuration asks for, in `home`.
///
/// # Errors
///
/// Returns [`BundleError::Config`] naming `credential_service` when the name is not usable.
fn secrets_in(config: &NanusConfig, home: &Path) -> Result<Secrets, BundleError> {
    let service = credential_service(config);
    Secrets::new_in(home, service).map_err(|error| {
        BundleError::config(format!(
            "`credential_service`: {error}; remove it to file credentials under `{}`",
            nanus_adapter_secret::DEFAULT_SERVICE
        ))
    })
}

/// Opens the session store without composing a harness.
///
/// Listing sessions needs no model and no tools, and demanding an API key to read one's
/// own transcripts would be a barrier with no purpose. This is the smallest composition
/// that answers "what have I run". The store is the one [`compose`] opens for the same
/// configuration, so the sessions listed are the sessions a run records.
///
/// # Errors
///
/// Returns [`BundleError::Session`] when the store cannot be opened, and
/// [`BundleError::Config`] when the configuration's `home` is refused.
pub async fn open_store(config: &NanusConfig) -> Result<StoreHandle, BundleError> {
    let store = JsonlStore::new(store_home(config)?)
        .await
        .map_err(|error| BundleError::session(error.to_string()))?;
    Ok(store.handle())
}

/// Starts a session against `workspace`: a fresh id, the current time, and where it
/// belongs.
///
/// A free function rather than only a method on [`Harness`], because the three facts it
/// needs are not the harness's alone. An agent served over a link starts sessions too,
/// and it must start them the same way: a transcript that depended on which door a
/// session came through would not be a transcript of the agent.
#[must_use]
pub fn new_session(clock: &ClockHandle, workspace: &Path) -> Session {
    Session::new(
        nanus_adapter_store::new_session_id(),
        clock.now_ms(),
        workspace.display().to_string(),
    )
}

/// Returns the workspace root a run is confined to.
///
/// # Errors
///
/// Returns [`BundleError::Config`] when the configured root does not exist.
pub fn workspace_root(config: &NanusConfig) -> Result<PathBuf, BundleError> {
    let root = match &config.workspace_root {
        Some(configured) => configured.clone(),
        None => std::env::current_dir()
            .map_err(|error| BundleError::config(format!("no working directory: {error}")))?,
    };
    if !root.is_dir() {
        return Err(BundleError::config(format!(
            "the workspace root {} is not a directory",
            root.display()
        )));
    }
    // Canonicalised, so that everything downstream holds the same absolute path this check
    // just accepted. A relative `workspace_root` in the configuration file used to reach the
    // sandbox policy as written, and `ensure_within` asserts that a root is absolute — a
    // panic in the shell tool, from a configuration the file's own documentation allows.
    // (The filesystem adapter canonicalised all along; this is the shell agreeing with it.)
    std::fs::canonicalize(&root)
        .map_err(|error| BundleError::config(format!("the workspace root is unusable: {error}")))
}

/// Returns the nanus home a configuration runs in.
///
/// The configuration's `home` when it names one, then `$NANUS_HOME`, then the platform's
/// `<config dir>/nanus` (see [`nanus_adapter_store::resolve_home`]). The configuration wins
/// because it is the one answer an embedding host can give without touching its process's
/// environment — which takes `unsafe` in this edition — and because the variable is inherited
/// by everything a shell starts, so a host launched from a terminal would otherwise share that
/// terminal's sessions. Everything that lives under a home asks this: the session store, the
/// file-backed secrets, the default selection file, and the run directory and log a service
/// uses.
///
/// # Errors
///
/// Returns [`BundleError::Config`] naming `home` when the configuration's home is empty or
/// relative, and [`BundleError::Session`] when no home directory can be determined.
pub fn store_home(config: &NanusConfig) -> Result<PathBuf, BundleError> {
    let explicit = config.home.as_deref();
    let home = nanus_adapter_store::resolve_home(explicit).map_err(|error| {
        if explicit.is_some() {
            BundleError::config(format!("`home`: {error}"))
        } else {
            BundleError::session(error.to_string())
        }
    })?;
    assert!(
        explicit.is_none_or(|named| named == home),
        "a home the configuration names is the home"
    );
    Ok(home)
}

/// Builds the model adapter the selection calls for.
///
/// This is the one place that maps a provider to an adapter, which is what keeps every
/// other crate ignorant of which vendor speaks which protocol.
pub(crate) fn build_llm(
    config: &NanusConfig,
    selection: &Selection,
    key: Option<&Secret>,
    secrets: &SecretHandle,
) -> Result<LlmHandle, BundleError> {
    let port: Box<dyn LlmPort> = match selection.provider() {
        ProviderId::Custom(_) => Box::new(build_custom_compatible(config, selection, key)?),
        ProviderId::Builtin(builtin) => {
            let key = key.ok_or_else(|| {
                BundleError::credential(format!(
                    "no credential for {}",
                    selection.credential_account()
                ))
            })?;
            match builtin {
                Provider::DeepSeek => Box::new(build_deepseek(config, selection, key)?),
                Provider::Zai => Box::new(build_compatible(Vendor::Zai, config, selection, key)?),
                // Which wire an `OpenAI` request takes is the *plan's* fact, not the credential's:
                // the `ChatGPT` backend serves the Responses API because that is the endpoint it
                // is, and the subscription plan names it. The credential decides only how the
                // request authenticates.
                Provider::OpenAi if matches!(selection.protocol(), Protocol::Responses) => {
                    Box::new(renewing(
                        build_responses(config, selection, key)?,
                        selection,
                        key,
                        secrets,
                    )?)
                }
                Provider::OpenAi => {
                    Box::new(build_compatible(Vendor::OpenAi, config, selection, key)?)
                }
                Provider::Inception => {
                    Box::new(build_compatible(Vendor::Inception, config, selection, key)?)
                }
                Provider::Anthropic => Box::new(build_anthropic(config, selection, key)?),
            }
        }
    };
    Ok(Rc::new(port))
}

/// Builds the adapter for a user-configured `[providers.<name>]` (`openai-chat-completions`)
/// instance.
fn build_custom_compatible(
    config: &NanusConfig,
    selection: &Selection,
    key: Option<&Secret>,
) -> Result<OpenAiLlm, BundleError> {
    let api_key = key.map_or("", Secret::expose);
    let mut adapter = OpenAiConfig::with_base_url(
        Vendor::Compatible,
        selection.model(),
        api_key,
        selection.endpoint(),
    );
    adapter
        .set_provider_label(selection.provider_name())
        .map_err(|error| BundleError::config(error.to_string()))?;
    adapter.set_protocol(Protocol::ChatCompletions);
    adapter.set_http_version(selection.http_version());
    adapter.set_stream_usage(selection.stream_usage());
    adapter
        .set_extra_headers(
            selection
                .headers()
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        )
        .map_err(|error| BundleError::config(error.to_string()))?;
    if let Some(max_tokens) = selection.configured_max_tokens(config.max_tokens) {
        adapter
            .set_max_tokens(max_tokens)
            .map_err(|error| BundleError::config(error.to_string()))?;
    }
    if let Some(effort) = selection.optional_effort(config.reasoning_effort) {
        adapter.set_reasoning_effort(effort);
    }
    OpenAiLlm::new(adapter).map_err(|error| BundleError::config(error.to_string()))
}

/// Builds the Responses adapter a `ChatGPT` subscription is reached through.
///
/// The credential is the stored token set rather than a key, so the access token becomes the bearer
/// and the `ChatGPT` account the token names is sent in its own header: those two are what the
/// subscription backend authorizes a request with.
///
/// # Errors
///
/// Returns [`BundleError::Config`] when the stored credential is not a token set — which is a
/// credential filed by something else, not a subscription — or when the adapter cannot be built.
/// Builds the client an OAuth-authorized `OpenAI` plan needs: the grant's access token as the
/// bearer, and the `ChatGPT` account named in its own header.
///
/// The wire is not set here — it comes from the plan, as it does for a keyed request — so the only
/// thing this adds is where the credential comes from: a token set rather than a key.
fn build_responses(
    config: &NanusConfig,
    selection: &Selection,
    key: &Secret,
) -> Result<OpenAiLlm, BundleError> {
    let tokens = oauth::Tokens::decode(key.expose())
        .map_err(|error| BundleError::config(error.to_string()))?;
    let mut adapter = compatible_config(Vendor::OpenAi, config, selection, &tokens.access_token)?;
    if let Some(account_id) = tokens.account_id {
        adapter.set_account_id(account_id);
    }
    OpenAiLlm::new(adapter).map_err(|error| BundleError::config(error.to_string()))
}

/// Has a subscription's adapter ask for its bearer as each request leaves.
///
/// The token set the adapter was built from is good now and will not stay so: an agent that
/// serves for longer than an access token lasts would otherwise send the one it started with
/// until it was restarted. The grant renews it, files the new set where `key` came from, and
/// never sends one it knows has run out.
///
/// # Errors
///
/// Returns [`BundleError::Config`] when the stored credential is not a token set.
fn renewing(
    adapter: OpenAiLlm,
    selection: &Selection,
    key: &Secret,
    secrets: &SecretHandle,
) -> Result<OpenAiLlm, BundleError> {
    let Some(account) = selection
        .builtin_plan()
        .and_then(|plan| plan.credential)
        .map(crate::provider::PlanCredential::account)
    else {
        return Err(BundleError::config(format!(
            "provider `{}` plan `{}` does not use an OAuth grant",
            selection.provider().name(),
            selection.plan_name()
        )));
    };
    let tokens = oauth::Tokens::decode(key.expose())
        .map_err(|error| BundleError::config(error.to_string()))?;
    let grant = RenewingGrant::new(Rc::clone(secrets), account, tokens);
    Ok(adapter.with_bearer_source(Rc::new(grant)))
}

/// Builds the `DeepSeek` adapter.
fn build_deepseek(
    config: &NanusConfig,
    selection: &Selection,
    key: &Secret,
) -> Result<DeepSeekLlm, BundleError> {
    let mut adapter =
        DeepSeekConfig::with_base_url(selection.model(), key.expose(), selection.endpoint());
    adapter.set_http_version(selection.http_version());
    match config.max_tokens {
        Some(max_tokens) => adapter
            .set_max_tokens(max_tokens)
            .map_err(|error| BundleError::config(error.to_string()))?,
        None => adapter.use_model_output_ceiling(),
    }
    // The configuration carries its own spelling of the effort so a TOML file can
    // name it; the adapter speaks the ports vocabulary.
    adapter.set_reasoning_effort(selection.effort(config.reasoning_effort));
    DeepSeekLlm::new(adapter).map_err(|error| BundleError::config(error.to_string()))
}

/// Builds an adapter for an `OpenAI`-compatible vendor.
fn build_compatible(
    vendor: Vendor,
    config: &NanusConfig,
    selection: &Selection,
    key: &Secret,
) -> Result<OpenAiLlm, BundleError> {
    let adapter = compatible_config(vendor, config, selection, key.expose())?;
    OpenAiLlm::new(adapter).map_err(|error| BundleError::config(error.to_string()))
}

/// Builds the configuration an `OpenAI`-compatible request is made from.
///
/// Shared by the two builders here, so the facts a plan carries — the endpoint, the wire it serves,
/// the output ceiling, the effort — are applied once, whichever way the request authenticates. The
/// wire is the plan's and not the credential's: an API endpoint serves `chat/completions` and the
/// `ChatGPT` backend serves `responses`, and a subscription is that backend whether the grant
/// arrives as a key or as a token set.
///
/// # Errors
///
/// Returns [`BundleError::Config`] when the configuration asks for more output than the adapter's
/// ceiling permits.
fn compatible_config(
    vendor: Vendor,
    config: &NanusConfig,
    selection: &Selection,
    key: &str,
) -> Result<OpenAiConfig, BundleError> {
    let mut adapter =
        OpenAiConfig::with_base_url(vendor, selection.model(), key, selection.endpoint());
    adapter.set_http_version(selection.http_version());
    adapter.set_protocol(selection.protocol());
    // Stock tools have optional arguments, and `read`'s line and byte windows are mutually
    // exclusive. Responses normalizes an omitted strictness policy to make every field
    // required, forcing the model to combine both windows before the tool can read a file.
    // Keep the schemas' optional fields optional on both OpenAI wires, including after a
    // model switch. Library callers retain their own policy; z.ai accepts no explicit one.
    if vendor == Vendor::OpenAi {
        adapter.set_function_strictness(Some(false));
    }
    match config.max_tokens {
        Some(max_tokens) => adapter
            .set_max_tokens(max_tokens)
            .map_err(|error| BundleError::config(error.to_string()))?,
        None => adapter.use_model_output_ceiling(),
    }
    adapter.set_reasoning_effort(selection.effort(config.reasoning_effort));
    Ok(adapter)
}

/// Builds the `Anthropic` adapter.
///
/// The file's `reasoning_effort` is deliberately **not** applied here: its scale is neutral
/// and the models that take an effort take a wider one, so a step reaches Anthropic only when a
/// reader chooses it, per request, as `output_config.effort`. Adaptive thinking and the signed
/// blocks it needs replayed are the adapter's own business — see its crate documentation.
fn build_anthropic(
    config: &NanusConfig,
    selection: &Selection,
    key: &Secret,
) -> Result<AnthropicLlm, BundleError> {
    let mut adapter =
        AnthropicConfig::with_base_url(selection.model(), key.expose(), selection.endpoint());
    adapter.set_http_version(selection.http_version());
    match config.max_tokens {
        Some(max_tokens) => adapter
            .set_max_tokens(max_tokens)
            .map_err(|error| BundleError::config(error.to_string()))?,
        None => adapter.use_model_output_ceiling(),
    }
    AnthropicLlm::new(adapter).map_err(|error| BundleError::config(error.to_string()))
}

/// Builds the tool registry this composition shares.
///
/// Built once, here, and handed to both the runner and the plugin that publishes it: the
/// registry the model is offered and the registry an agent advertises have to be one object
/// or the two can disagree.
///
/// `bash` is built with the composition's capture broker. With no lease in it — every legacy
/// session, and every managed one without capture — `bash` runs and renders exactly as before.
fn build_tools(
    fs: &FsHandle,
    shell: &ShellHandle,
    capture: &crate::CaptureBroker,
) -> Result<ToolRegistryHandle, BundleError> {
    crate::build_toolset_with_capture(fs, shell, capture)
        .map(ToolRegistryHandle::new)
        .map_err(|error| BundleError::config(format!("the toolset could not be built: {error}")))
}

/// Builds the agent runner.
///
/// The runtime context is appended here rather than written into [`DEFAULT_SYSTEM_PROMPT`],
/// for the same reason the step budget is appended by the runner: it describes *this*
/// deployment — where the tools are rooted, which model answers, and what the two
/// permission knobs are — and a user-supplied prompt must receive it too. A model that does
/// not know it is writing under `read_only` cannot pace its work against that, and one that
/// does not know the approval policy cannot tell a refusal it can ask about from one it
/// cannot.
fn build_runner(
    llm: &LlmHandle,
    tools: &ToolRegistryHandle,
    config: &NanusConfig,
    selection: &Selection,
    workspace: &Path,
    clock: &ClockHandle,
) -> Result<AgentRunner, BundleError> {
    let prompt = config
        .system_prompt
        .clone()
        .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_owned());
    let runtime = nanus_domain::runtime_context(
        &workspace.display().to_string(),
        selection.model(),
        config.approval_policy,
        config.sandbox_mode,
    );
    let agent = AgentConfig::new(
        config.max_steps_per_turn,
        config.max_parallel_tools,
        selection.model().to_owned(),
        AGENT_SYSTEM_PROMPT_MAX,
    )
    .map_err(|error| BundleError::config(error.to_string()))?
    .with_approval(config.approval_policy)
    .with_sandbox(config.sandbox_mode);
    let agent = match config.context_budget {
        Some(budget) => agent
            .with_context_budget(budget)
            .map_err(|error| BundleError::config(error.to_string()))?,
        None => agent,
    };
    // The runner is given the same handle the context publishes, so registering a tool
    // later is visible on the next request rather than requiring a rebuild.
    let runner = AgentRunner::new(
        Rc::clone(llm),
        tools.clone(),
        format!("{prompt}\n\n{runtime}"),
        agent,
        clock.clone(),
    )?;
    // The stock runner asks providers to cache what its requests mark: a `nanus run` reads its
    // own prefix again on every step within minutes, so the short retention pays for itself on
    // its second read. An agent served over the link asks for the long one instead (`serve`).
    let runner = runner.with_prompt_cache(nanus_ports::PromptCacheRetention::Short);
    // An unset budget is the model's own window, resolved per request so it follows a switch;
    // a model without a documented window keeps the domain's conservative default.
    let runner = if config.context_budget.is_none() {
        runner.with_model_context_budget()
    } else {
        runner
    };
    if let Some(budget) = selection
        .instance_context_budget()
        .and_then(core::num::NonZeroU32::new)
    {
        runner.set_context_budget(Some(budget));
    }
    let runner = with_working_target(runner, config)?
        .with_context_cold_fit(config.context_cold_fit)
        .with_context_hide_break_even(config.context_hide_break_even);
    // A request that carries pixels needs an explicit output reservation, and a model's whole
    // output ceiling would not fit a small budget beside any input. A quarter of a configured
    // budget is reserved, capped at 16K — below every offered model's own ceiling, so it holds
    // after a model switch — and only for those requests. Both vendors count reasoning inside
    // the output.
    let image_output = config
        .max_tokens
        .unwrap_or(IMAGE_OUTPUT_RESERVATION_MAX)
        .min(
            config
                .context_budget
                .map_or(IMAGE_OUTPUT_RESERVATION_MAX, |budget| {
                    budget.checked_div(4).unwrap_or(0)
                }),
        )
        .min(IMAGE_OUTPUT_RESERVATION_MAX);
    Ok(runner.with_image_request_budget(image_output, 0))
}

/// Gives the runner the configuration's working target for managed sessions, when it names one.
///
/// Where a managed session's model is nudged, never where fitting acts, so it is the runner's
/// rather than the agent configuration's: nothing records it, and a legacy request never reads it.
///
/// # Errors
///
/// Returns [`BundleError::Config`] for a target of zero, which would ask the model to reduce on
/// every request rather than name a size.
fn with_working_target(
    runner: AgentRunner,
    config: &NanusConfig,
) -> Result<AgentRunner, BundleError> {
    let Some(tokens) = config.context_working_target else {
        return Ok(runner);
    };
    let tokens = core::num::NonZeroU32::new(tokens)
        .ok_or_else(|| BundleError::config("context_working_target must be greater than zero"))?;
    Ok(runner.with_context_working_target(tokens))
}

/// The most output tokens an image-carrying request reserves in the stock composition.
const IMAGE_OUTPUT_RESERVATION_MAX: u32 = 16_000;

/// Mounts the adapters and the tool provider on a kernel.
///
/// Synchronous on purpose: the kernel's activation sweep calls `block_on`, which would
/// panic if this ran inside a runtime. [`Pending::start`] is the only caller, and it is
/// documented as synchronous.
fn mount(pending: &Pending) -> Result<Context, BundleError> {
    let kernel = Kernel::new()
        .with_plugin(plugin_id("clock"), clock_provider(&pending.clock))
        .with_plugin(plugin_id("fs"), fs_provider(&pending.fs))
        .with_plugin(plugin_id("shell"), shell_provider(&pending.shell))
        .with_plugin(plugin_id("store"), store_provider(&pending.store))
        .with_plugin(plugin_id("llm"), llm_provider(&pending.llm))
        .with_plugin(plugin_id("secrets"), secret_provider(&pending.secrets))
        .with_plugin(
            plugin_id("tools"),
            crate::tools_plugin(pending.tools.clone()),
        );
    kernel
        .start()
        .map_err(|error| BundleError::Kernel(error.to_string()))
}

/// Builds a plugin id, with the panic reserved for a literal that cannot be invalid.
fn plugin_id(raw: &'static str) -> PluginId {
    PluginId::new(raw).unwrap_or_else(|_| unreachable!("a shipped plugin id is valid"))
}

/// A plugin that publishes one already-built port handle.
///
/// The adapters are constructed before the kernel mounts them, so each one arrives
/// as a ready handle rather than as something whose `mount` hook has to await. The
/// key comes from the ports crate, so a provider and its consumer cannot disagree
/// about a name.
// The published value is an `Rc` of the handle, and the handle is itself an `Rc`, so
// the field is an `Rc<Rc<T>>`. That is the kernel's registry shape, not an accident:
// `ServiceKey<T>` publishes an `Rc<T>`, and for a port `T` is the shared handle.
#[allow(clippy::redundant_allocation)] // see the note below
struct PortProvider<T: 'static> {
    name: &'static str,
    key: nanus_kernel::ServiceKey<Rc<T>>,
    value: Rc<Rc<T>>,
}

impl<T: 'static> PortProvider<T> {
    /// Builds a provider for `key`.
    fn new(name: &'static str, key: nanus_kernel::ServiceKey<Rc<T>>, value: Rc<T>) -> Self {
        Self {
            name,
            key,
            value: Rc::new(value),
        }
    }
}

impl<T: 'static> Plugin for PortProvider<T> {
    fn id(&self) -> PluginId {
        plugin_id(self.name)
    }

    fn description(&self) -> &'static str {
        "publishes a pre-built port handle"
    }

    fn init(&mut self, _cx: &Context) -> nanus_kernel::PluginFuture {
        Box::pin(async { Ok(()) })
    }

    fn mount(&mut self, cx: &mut MountContext<'_>) -> nanus_kernel::PluginFuture {
        // The registration is an effect, so it is recorded synchronously and only the
        // outcome is carried into the future. Awaiting nothing keeps the hook honest
        // about what it does. The kernel publishes an `Rc` of the handle, so the
        // stored value is the handle itself.
        let outcome = cx.provide(self.key, self.value.clone());
        Box::pin(async move { outcome })
    }

    fn unmount(&mut self, _cx: &Context) -> nanus_kernel::PluginFuture {
        Box::pin(async { Ok(()) })
    }
}

/// Builds the plugin that publishes the clock.
fn clock_provider(clock: &ClockHandle) -> PortProvider<Box<dyn nanus_ports::ClockPort>> {
    PortProvider::new("clock", nanus_ports::clock_key(), clock.clone())
}

/// Builds the plugin that publishes the filesystem.
fn fs_provider(fs: &FsHandle) -> PortProvider<Box<dyn nanus_ports::FsPort>> {
    PortProvider::new("fs", nanus_ports::fs_key(), fs.clone())
}

/// Builds the plugin that publishes the shell.
fn shell_provider(shell: &ShellHandle) -> PortProvider<Box<dyn nanus_ports::ShellPort>> {
    PortProvider::new("shell", nanus_ports::shell_key(), shell.clone())
}

/// Builds the plugin that publishes the session store.
fn store_provider(store: &StoreHandle) -> PortProvider<Box<dyn nanus_ports::StorePort>> {
    PortProvider::new("store", nanus_ports::store_key(), store.clone())
}

/// Builds the plugin that publishes the model adapter.
///
/// The published handle is the adapter the composition *started* with. A `/provider` replaces the
/// one the runner issues requests through (see [`AgentRunner::set_llm`]), and the runner is the
/// authority for everything about a request — so this service is a description of the deployment
/// rather than a live view of the adapter in force, and nothing mounted reads it. It is published
/// so a future plugin finds the capability by key rather than by being handed it.
fn llm_provider(llm: &LlmHandle) -> PortProvider<Box<dyn LlmPort>> {
    PortProvider::new("llm", nanus_ports::llm_key(), llm.clone())
}

/// Builds the plugin that publishes the credential stores.
///
/// Published like every other port so the capability is a service rather than a value
/// a caller has to be handed: nothing mounted today requires it — the composition
/// resolves the credential before the kernel starts — but a plugin that later needs to
/// read or write one finds it by key rather than by being passed it.
fn secret_provider(secrets: &SecretHandle) -> PortProvider<Box<dyn SecretPort>> {
    PortProvider::new("secrets", nanus_ports::secret_key(), secrets.clone())
}

/// Maximum size of an assembled system prompt.
const AGENT_SYSTEM_PROMPT_MAX: usize = 32_768;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_prompt_names_the_workspace_and_the_exit_code_rule() {
        // A prompt that omits the exit-code rule leads a model to treat `grep`
        // finding nothing as a broken tool.
        assert!(DEFAULT_SYSTEM_PROMPT.contains("exit code"));
        assert!(DEFAULT_SYSTEM_PROMPT.contains("workspace"));
    }

    #[test]
    fn a_workspace_that_is_not_a_directory_is_refused() {
        let config = NanusConfig {
            workspace_root: Some(PathBuf::from("/definitely/not/a/directory/here")),
            ..NanusConfig::default()
        };
        let outcome = workspace_root(&config);
        assert!(matches!(outcome, Err(BundleError::Config(_))));
    }

    /// A relative configured root is made absolute, so nothing downstream meets a path the
    /// sandbox policy asserts is absolute. The shell adapter resolves a `workdir` against the
    /// policy root and `ensure_within` asserts that root is absolute, so a relative
    /// `workspace_root` in the configuration file used to panic the shell tool.
    #[test]
    fn a_relative_workspace_root_is_made_absolute() {
        let config = NanusConfig {
            workspace_root: Some(PathBuf::from(".")),
            ..NanusConfig::default()
        };
        let root = workspace_root(&config).expect("the current directory is a directory");
        assert!(
            root.is_absolute(),
            "the root everything is confined to is absolute: {}",
            root.display()
        );
    }

    /// A configuration that sends `openai` through a gateway, as a proxy or an aggregator is used.
    fn through_a_gateway() -> NanusConfig {
        NanusConfig {
            provider: Some(String::from("openai")),
            base_url: Some(String::from("https://gateway.invalid/v1")),
            ..NanusConfig::default()
        }
    }

    /// The whole path a start takes: the record a provider change left is read, and the endpoint
    /// that comes out is the remembered provider's own — not the gateway the file wrote for a
    /// different one, which is where that provider's key would otherwise be posted.
    #[test]
    fn a_start_from_a_remembered_provider_does_not_post_to_the_files_gateway() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("selection.toml");
        LastSelection {
            provider: Some(String::from("anthropic")),
            plan: Some(String::from("api")),
            model: Some(String::from("claude-sonnet-5-5")),
            effort: None,
        }
        .save_to(&file)
        .expect("the record is written");

        let mut config = through_a_gateway();
        let _effort = apply_remembered(&mut config, Some(&file));
        let selection = Selection::resolve(&config).expect("resolves");
        assert_eq!(*selection.provider(), Provider::Anthropic);
        assert_eq!(selection.credential_account(), "anthropic");
        assert_eq!(
            selection.endpoint(),
            nanus_adapter_anthropic::DEFAULT_BASE_URL,
            "the key filed under `anthropic` goes to Anthropic"
        );

        // The pair: with no record the file is the whole answer, gateway included.
        let mut untouched = through_a_gateway();
        let _effort = apply_remembered(&mut untouched, None);
        let selection = Selection::resolve(&untouched).expect("resolves");
        assert_eq!(selection.endpoint(), "https://gateway.invalid/v1");
    }

    /// A live switch follows the same rule in both directions: away from the file's provider the
    /// gateway is left behind, and onto it — choosing it again, or coming back — the gateway is
    /// still where its key goes, rather than the provider's own host.
    #[test]
    fn a_switch_keeps_the_gateway_only_for_the_provider_and_plan_it_was_written_for() {
        let startup = through_a_gateway();

        let away = switched_config(&startup, "anthropic", None);
        let selection = Selection::resolve(&away).expect("resolves");
        assert_eq!(
            selection.endpoint(),
            nanus_adapter_anthropic::DEFAULT_BASE_URL
        );

        let other_plan = switched_config(&startup, "openai", Some("subscription"));
        let selection = Selection::resolve(&other_plan).expect("resolves");
        assert_eq!(
            selection.endpoint(),
            nanus_adapter_openai::OPENAI_SUBSCRIPTION_BASE_URL
        );

        for plan in [None, Some("api")] {
            let same = switched_config(&startup, "openai", plan);
            let selection = Selection::resolve(&same).expect("resolves");
            assert_eq!(
                selection.endpoint(),
                "https://gateway.invalid/v1",
                "{plan:?}"
            );
            assert_eq!(same.model, None, "the model is still resolved afresh");
        }
    }

    #[test]
    fn the_current_directory_is_the_default_workspace() {
        let config = NanusConfig::default();
        let outcome = workspace_root(&config);
        assert!(outcome.is_ok());
    }

    /// The placeholder an unconfigured agent talks through: it names the model that would answer
    /// and reports the missing credential on the first request rather than panicking or hanging.
    ///
    /// Polling the stream is what a turn does, so this is the path a reader's first prompt takes.
    #[test]
    fn an_unconfigured_adapter_reports_the_missing_credential_when_asked() {
        use futures::StreamExt as _;
        let adapter = UnconfiguredLlm {
            model: String::from("deepseek-flash"),
            reason: String::from("no credential for deepseek: run `nanus auth set deepseek`"),
        };
        // Nothing is surfaced until a request is made: the model is named, so an interface has
        // something to draw, and no failure has happened yet.
        assert_eq!(adapter.model(), "deepseek-flash");
        let request = nanus_ports::ChatRequest::new("deepseek-flash", Vec::new());
        let collected: Vec<LlmEvent> =
            nanus_kernel::runtime::block_on(adapter.stream_chat(request).collect());
        assert!(
            matches!(collected.as_slice(), [LlmEvent::Error(message)]
                if message.contains("nanus auth set deepseek")),
            "{collected:?}"
        );
    }

    /// An unset `max_tokens` asks each request for the ceiling of the model it names, which is
    /// what makes a switch from Haiku to a 5-series model get the larger one; a configured value
    /// is what every model is asked for.
    #[test]
    fn an_unset_output_budget_is_the_ceiling_of_the_model_each_request_names() {
        let key = Secret::new("fixture-key");
        let sent = |config: &NanusConfig, model: &str| {
            let selection = Selection::resolve(config).unwrap();
            let request =
                nanus_ports::ChatRequest::new(model, vec![nanus_domain::Message::user("hi")]);
            match selection.provider() {
                ProviderId::Builtin(Provider::Anthropic) => {
                    build_anthropic(config, &selection, &key)
                        .unwrap()
                        .encode(&request)["max_tokens"]
                        .clone()
                }
                _ => build_deepseek(config, &selection, &key)
                    .unwrap()
                    .encode(&request)["max_tokens"]
                    .clone(),
            }
        };
        let mut anthropic = NanusConfig {
            provider: Some(String::from("anthropic")),
            model: Some(String::from("claude-haiku-4-5-20251001")),
            ..NanusConfig::default()
        };
        assert_eq!(sent(&anthropic, "claude-haiku-4-5-20251001"), 64_000);
        assert_eq!(sent(&anthropic, "claude-opus-5-5"), 128_000);
        let deepseek = NanusConfig::default();
        assert_eq!(sent(&deepseek, "deepseek-flash"), 393_216);

        anthropic.max_tokens = Some(4_096);
        assert_eq!(sent(&anthropic, "claude-haiku-4-5-20251001"), 4_096);
        assert_eq!(sent(&anthropic, "claude-opus-5-5"), 4_096);
    }

    /// Uses the stock builders without touching a credential store. The subscription builder
    /// needs a stored token set, whereas the API builder needs a plain key.
    fn fictional_openai(plan: &str) -> OpenAiLlm {
        let config = NanusConfig {
            provider: Some(String::from("openai")),
            plan: Some(plan.to_owned()),
            model: Some(String::from("gpt-6.1-sol")),
            ..NanusConfig::default()
        };
        let selection = Selection::resolve(&config).unwrap();
        if plan == "subscription" {
            let tokens = serde_json::json!({
                "access_token": "fictional-access",
                "refresh_token": "fictional-refresh",
                "account_id": "fictional-account",
            });
            build_responses(&config, &selection, &Secret::new(tokens.to_string())).unwrap()
        } else {
            build_compatible(
                Vendor::OpenAi,
                &config,
                &selection,
                &Secret::new("fictional-key"),
            )
            .unwrap()
        }
    }

    /// Real schemas, including `read`'s mutually exclusive optional windows: a fabricated
    /// all-required schema cannot expose the Responses normalization that broke stock reads.
    fn stock_tool_request(model: &str) -> nanus_ports::ChatRequest {
        let fs: FsHandle = Rc::new(Box::new(crate::tests_support::UnusedFs));
        let shell: ShellHandle = Rc::new(Box::new(crate::tests_support::UnusedShell));
        let tools = crate::build_toolset(&fs, &shell).unwrap();
        let mut schemas: Vec<_> = tools.schemas().into_iter().cloned().collect();
        schemas.extend(crate::goal_tools::schemas());
        nanus_ports::ChatRequest::new(model, vec![nanus_domain::Message::user("read a file")])
            .with_tools(schemas)
    }

    #[test]
    fn stock_openai_functions_keep_read_windows_optional_on_both_plans() {
        let request = stock_tool_request("gpt-6.1-sol");
        for plan in ["api", "subscription"] {
            let adapter = fictional_openai(plan);
            let body = adapter.encode(&request);
            assert!(body.get("input").is_some(), "{plan} uses Responses");
            for schema in &request.tools {
                let tool = body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|tool| tool["name"] == schema.name.as_str())
                    .unwrap();
                assert_eq!(tool["parameters"], schema.parameters);
                assert_eq!(
                    tool["strict"], false,
                    "{plan}: Responses must not make {}'s optional fields mandatory",
                    schema.name
                );
                if schema.name.as_str() == "read" {
                    assert_eq!(
                        tool["parameters"]["required"],
                        serde_json::json!(["file_path"])
                    );
                    assert_eq!(
                        tool["parameters"]["properties"]["offset"]["type"],
                        "integer"
                    );
                    assert_eq!(
                        tool["parameters"]["properties"]["byte_offset"]["type"],
                        "integer"
                    );
                }
            }
            let estimate = adapter.estimate_request(&request).unwrap();
            assert_eq!(
                estimate.request_bytes,
                serde_json::to_vec(&body).unwrap().len()
            );
        }
    }

    #[test]
    fn inception_composes_on_its_chat_endpoint_with_its_own_ceiling() {
        let config = NanusConfig {
            provider: Some(String::from("inception")),
            ..NanusConfig::default()
        };
        let selection = Selection::resolve(&config).unwrap();
        let adapter = build_compatible(
            Vendor::Inception,
            &config,
            &selection,
            &Secret::new("fictional-key"),
        )
        .unwrap();
        assert_eq!(adapter.vendor(), Vendor::Inception);
        assert_eq!(
            adapter.config().base_url(),
            "https://api.inceptionlabs.ai/v1"
        );
        assert_eq!(
            adapter.endpoint(),
            "https://api.inceptionlabs.ai/v1/chat/completions"
        );
        assert_eq!(
            adapter.config().effective_max_tokens_for("mercury-3"),
            131_072
        );
        assert_eq!(
            adapter.config().effective_max_tokens_for("mercury-2"),
            50_000
        );
        // Like z.ai and unlike OpenAI, no explicit function-schema policy is sent: the
        // provider's own default is the non-strict schema the stock tools expect.
        assert_eq!(adapter.config().function_strictness(), None);
        let body = adapter.encode(&stock_tool_request("mercury-3"));
        assert!(body.get("messages").is_some());
        assert_eq!(body["max_completion_tokens"], 131_072);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn stock_openai_function_policy_follows_model_switches_but_does_not_reach_zai() {
        let adapter = fictional_openai("api");
        let request = stock_tool_request("gpt-5");
        let body = adapter.encode(&request);
        assert!(body.get("messages").is_some(), "an older model uses Chat");
        for (tool, schema) in body["tools"].as_array().unwrap().iter().zip(&request.tools) {
            assert_eq!(tool["function"]["strict"], false);
            assert_eq!(tool["function"]["parameters"], schema.parameters);
        }
        let config = NanusConfig {
            provider: Some(String::from("zai")),
            ..NanusConfig::default()
        };
        let selection = Selection::resolve(&config).unwrap();
        let config = compatible_config(Vendor::Zai, &config, &selection, "fictional-key").unwrap();
        assert_eq!(config.function_strictness(), None);
        let adapter = OpenAiLlm::new(config).unwrap();
        let request = stock_tool_request(selection.model());
        let body = adapter.encode(&request);
        for (tool, schema) in body["tools"].as_array().unwrap().iter().zip(&request.tools) {
            assert!(tool["function"].get("strict").is_none());
            assert_eq!(tool["function"]["parameters"], schema.parameters);
        }
    }

    /// A `SecretPort` holding nothing, so the unconfigured case does not depend on whether the
    /// machine running the test happens to have a key in its keychain or environment.
    struct NoSecrets;

    impl SecretPort for NoSecrets {
        fn get<'a>(
            &'a self,
            _account: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<Option<Secret>>> {
            Box::pin(async { Ok(None) })
        }

        fn set<'a>(
            &'a self,
            _account: &'a str,
            _secret: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn clear<'a>(
            &'a self,
            _account: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn backend(&self) -> &'static str {
            "none"
        }
    }

    /// A `SecretPort` that holds a key for every account.
    struct EverySecret;

    impl SecretPort for EverySecret {
        fn get<'a>(
            &'a self,
            _account: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<Option<Secret>>> {
            Box::pin(async { Ok(Some(Secret::new("a-key"))) })
        }

        fn set<'a>(
            &'a self,
            _account: &'a str,
            _secret: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn clear<'a>(
            &'a self,
            _account: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn backend(&self) -> &'static str {
            "every"
        }
    }

    /// A switch over the default configuration, with a credential for whatever is asked.
    async fn switch_with_every_credential() -> ProviderSwitch {
        let config = NanusConfig::default();
        let selection = Selection::resolve(&config).expect("the default resolves");
        let secrets: SecretHandle = Rc::new(Box::new(EverySecret));
        let llm = build_adapter(&config, &selection, &secrets)
            .await
            .expect("an adapter");
        let tools = ToolRegistryHandle::new(nanus_domain::ToolRegistry::new());
        let clock = SystemClock::new().handle();
        let runner = build_runner(&llm, &tools, &config, &selection, Path::new("/"), &clock)
            .expect("a runner");
        ProviderSwitch {
            config,
            secrets,
            runner: Rc::new(runner),
            selection: core::cell::RefCell::new(selection),
            outgoing: core::cell::RefCell::new(None),
            selection_file: None,
        }
    }

    /// The stock runner `config` composes, over every credential.
    async fn stock_runner(config: NanusConfig) -> Result<AgentRunner, BundleError> {
        let selection = Selection::resolve(&config).expect("the default resolves");
        let secrets: SecretHandle = Rc::new(Box::new(EverySecret));
        let llm = build_adapter(&config, &selection, &secrets)
            .await
            .expect("an adapter");
        let tools = ToolRegistryHandle::new(nanus_domain::ToolRegistry::new());
        let clock = SystemClock::new().handle();
        build_runner(&llm, &tools, &config, &selection, Path::new("/"), &clock)
    }

    /// The configuration's switch for fitting a lapsed cache toward the target reaches the runner,
    /// on by default and off when the file says so.
    #[test]
    fn a_configured_cold_fit_reaches_the_runner_on_by_default() {
        nanus_kernel::runtime::block_on(async {
            let on = stock_runner(NanusConfig::default())
                .await
                .expect("a runner");
            assert!(on.context_cold_fit());
            let off = stock_runner(NanusConfig {
                context_cold_fit: false,
                ..NanusConfig::default()
            })
            .await
            .expect("a runner");
            assert!(!off.context_cold_fit());
        });
    }

    /// The configuration's switch for refusing a hide that cannot pay for its cache rewrite reaches
    /// the runner, on by default and off when the file says so.
    #[test]
    fn a_configured_hide_break_even_reaches_the_runner_on_by_default() {
        nanus_kernel::runtime::block_on(async {
            let on = stock_runner(NanusConfig::default())
                .await
                .expect("a runner");
            assert!(on.context_hide_break_even());
            let off = stock_runner(NanusConfig {
                context_hide_break_even: false,
                ..NanusConfig::default()
            })
            .await
            .expect("a runner");
            assert!(!off.context_hide_break_even());
        });
    }

    /// The configuration's working target reaches the runner, and a zero one stops the start
    /// rather than asking the model to reduce on every request.
    #[test]
    fn a_configured_working_target_reaches_the_runner_and_zero_is_refused() {
        nanus_kernel::runtime::block_on(async {
            let build = |target: Option<u32>| {
                stock_runner(NanusConfig {
                    context_working_target: target,
                    ..NanusConfig::default()
                })
            };
            let named = build(Some(120_000)).await.expect("a runner");
            assert_eq!(
                named
                    .context_working_target()
                    .map(core::num::NonZeroU32::get),
                Some(120_000)
            );
            let unset = build(None).await.expect("a runner");
            assert_eq!(
                unset.context_working_target(),
                None,
                "the default is the domain's"
            );
            let zero = build(Some(0)).await.expect_err("a zero target is refused");
            assert!(
                zero.to_string().contains("context_working_target"),
                "{zero}"
            );
        });
    }

    /// A helper model is reached on the provider the step in progress is sending to. A switch
    /// made while the runner holds its selection is what the reader chose, and is reported as
    /// chosen at once, but it is not in force until that step ends — and with nothing held it
    /// is in force immediately.
    #[test]
    fn a_switch_queued_behind_a_held_step_does_not_move_the_helper_route_until_the_step_ends() {
        nanus_kernel::runtime::block_on(async {
            let switch = switch_with_every_credential().await;
            let started = switch.selection_in_force().provider().clone();
            assert_ne!(started, Provider::Anthropic);
            let held = switch.runner.hold_selection(true).expect("a hold");
            switch.switch("anthropic", None).await.expect("a switch");
            assert_eq!(switch.provider(), "anthropic", "the choice is reported");
            assert_eq!(*switch.selection_in_force().provider(), started);
            let (_, helper) = switch.adapter_for("a-helper-model").await.expect("a route");
            assert_eq!(
                *helper.provider(),
                started,
                "the helper stays with the step"
            );
            drop(held);
            assert_eq!(*switch.selection_in_force().provider(), Provider::Anthropic);
            let (_, helper) = switch.adapter_for("a-helper-model").await.expect("a route");
            assert_eq!(*helper.provider(), Provider::Anthropic);

            // The other direction: with no step holding the selection, a switch is in force at
            // once.
            let unheld = switch_with_every_credential().await;
            unheld.switch("anthropic", None).await.expect("a switch");
            assert_eq!(*unheld.selection_in_force().provider(), Provider::Anthropic);
        });
    }

    /// A missing credential is the one configuration failure the composition distinguishes: it is
    /// reported as [`BundleError::Credential`], which is what lets [`compose`] start unconfigured
    /// instead of refusing. The sentence names the command that stores one.
    #[test]
    fn a_missing_credential_is_reported_as_a_credential_error() {
        let selection = Selection::resolve(&NanusConfig::default()).expect("the default resolves");
        let secrets: SecretHandle = Rc::new(Box::new(NoSecrets));
        let outcome = nanus_kernel::runtime::block_on(resolve_credential(&secrets, &selection));
        let Err(BundleError::Credential(message)) = outcome else {
            panic!("a missing credential is reported as a credential error");
        };
        assert!(message.contains("nanus auth set"), "{message}");
    }

    /// A `SecretPort` that fails every read, simulating a locked keychain or unreadable file.
    struct FailingSecrets;

    impl SecretPort for FailingSecrets {
        fn get<'a>(
            &'a self,
            account: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<Option<Secret>>> {
            let account = account.to_owned();
            let message = format!("keychain locked for {account}");
            Box::pin(async move {
                Err(nanus_ports::SecretError::refused(
                    "failing", "read", &account, message,
                ))
            })
        }

        fn set<'a>(
            &'a self,
            _account: &'a str,
            _secret: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn clear<'a>(
            &'a self,
            _account: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn backend(&self) -> &'static str {
            "failing"
        }
    }

    /// A `SecretPort` reporting `Unavailable` (for example a missing platform keychain binary).
    struct UnavailableSecrets;

    impl SecretPort for UnavailableSecrets {
        fn get<'a>(
            &'a self,
            _account: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<Option<Secret>>> {
            Box::pin(async {
                Err(nanus_ports::SecretError::unavailable(
                    "keychain",
                    "security binary not found",
                ))
            })
        }

        fn set<'a>(
            &'a self,
            _account: &'a str,
            _secret: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn clear<'a>(
            &'a self,
            _account: &'a str,
        ) -> nanus_ports::LocalBoxFuture<'a, nanus_ports::SecretResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn backend(&self) -> &'static str {
            "unavailable"
        }
    }

    /// Helper building a custom `openai-chat-completions` instance definition.
    fn custom_instance(base_url: &str, model: &str) -> nanus_adapter_config::CustomProviderConfig {
        nanus_adapter_config::CustomProviderConfig {
            kind: nanus_adapter_config::CustomProviderKind::OpenAiChatCompletions,
            base_url: base_url.to_owned(),
            model: Some(model.to_owned()),
            models: Vec::new(),
            max_tokens: None,
            context_budget: None,
            reasoning_effort: None,
            stream_usage: true,
            headers: std::collections::BTreeMap::new(),
            http_version: None,
        }
    }

    #[test]
    fn switching_between_custom_instances_swaps_all_instance_settings_and_queues_budget_on_hold() {
        nanus_kernel::runtime::block_on(async {
            let mut ollama = custom_instance("http://127.0.0.1:11434/v1", "qwen2.5-coder:32b");
            ollama.models = vec![
                String::from("qwen2.5-coder:32b"),
                String::from("llama3.3:70b"),
            ];
            ollama.context_budget = Some(32_000);
            ollama.stream_usage = false;
            ollama
                .headers
                .insert(String::from("X-Local"), String::from("ollama"));

            let mut openrouter = custom_instance("https://openrouter.ai/api/v1", "openai/gpt-4o");
            openrouter.max_tokens = Some(4096);
            openrouter.context_budget = Some(128_000);
            openrouter.reasoning_effort = Some(nanus_adapter_config::ReasoningEffort::High);
            openrouter.stream_usage = true;
            openrouter
                .headers
                .insert(String::from("X-Title"), String::from("nanus"));

            let mut config = NanusConfig {
                provider: Some(String::from("ollama")),
                ..NanusConfig::default()
            };
            config.providers.insert(String::from("ollama"), ollama);
            config
                .providers
                .insert(String::from("openrouter"), openrouter);

            let selection = Selection::resolve(&config).expect("ollama resolves");
            let secrets: SecretHandle = Rc::new(Box::new(NoSecrets));
            let llm = build_adapter(&config, &selection, &secrets)
                .await
                .expect("keyless ollama builds");
            let tools = ToolRegistryHandle::new(nanus_domain::ToolRegistry::new());
            let clock = SystemClock::new().handle();
            let runner = build_runner(&llm, &tools, &config, &selection, Path::new("/"), &clock)
                .expect("a runner");
            let switch = ProviderSwitch {
                config,
                secrets,
                runner: Rc::new(runner),
                selection: core::cell::RefCell::new(selection),
                outgoing: core::cell::RefCell::new(None),
                selection_file: None,
            };

            assert_eq!(switch.runner.context_budget(), 32_000);
            assert_eq!(switch.runner.effort_levels("qwen2.5-coder:32b"), &[]);
            assert!(switch.allows_custom_models());
            assert!(!switch.requires_credential("ollama", None));

            // Hold the selection, then switch to openrouter: the runner keeps ollama's adapter,
            // model, effort, and 32k budget until the hold drops.
            let held = switch.runner.hold_selection(true).expect("a hold");
            let models = switch
                .switch("openrouter", None)
                .await
                .expect("switch to openrouter");
            assert_eq!(models, vec![String::from("openai/gpt-4o")]);
            assert_eq!(switch.runner.model(), "qwen2.5-coder:32b");
            assert_eq!(switch.runner.context_budget(), 32_000);
            assert_eq!(switch.selection_in_force().provider_name(), "ollama");
            assert_eq!(
                switch.selection_in_force().headers().get("X-Local"),
                Some(&String::from("ollama"))
            );

            drop(held);
            assert_eq!(switch.runner.model(), "openai/gpt-4o");
            assert_eq!(switch.runner.context_budget(), 128_000);
            assert_eq!(
                switch.runner.effort(),
                Some(ReasoningEffort::High),
                "openrouter configured effort takes effect"
            );
            assert_eq!(switch.selection_in_force().provider_name(), "openrouter");
            assert_eq!(
                switch.selection_in_force().endpoint(),
                "https://openrouter.ai/api/v1"
            );
            assert!(
                switch
                    .selection_in_force()
                    .headers()
                    .get("X-Local")
                    .is_none()
            );
            assert_eq!(
                switch.selection_in_force().headers().get("X-Title"),
                Some(&String::from("nanus"))
            );
            assert!(switch.selection_in_force().stream_usage());
            assert_eq!(
                switch.selection_in_force().configured_max_tokens(None),
                Some(4096)
            );
        });
    }

    #[test]
    fn failed_switch_preserves_state_and_double_switch_on_hold_lands_on_final_budget() {
        nanus_kernel::runtime::block_on(async {
            let mut ollama = custom_instance("http://127.0.0.1:11434/v1", "qwen2.5-coder:32b");
            ollama.context_budget = Some(32_000);
            let mut openrouter = custom_instance("https://openrouter.ai/api/v1", "openai/gpt-4o");
            openrouter.context_budget = Some(128_000);
            let unbounded = custom_instance("http://127.0.0.1:8000/v1", "llama3");

            let mut config = NanusConfig {
                provider: Some(String::from("openrouter")),
                ..NanusConfig::default()
            };
            config.providers.insert(String::from("ollama"), ollama);
            config
                .providers
                .insert(String::from("openrouter"), openrouter);
            config
                .providers
                .insert(String::from("unbounded"), unbounded);

            let selection = Selection::resolve(&config).expect("openrouter resolves");
            let secrets: SecretHandle = Rc::new(Box::new(NoSecrets));
            let llm = build_adapter(&config, &selection, &secrets)
                .await
                .expect("openrouter llm");
            let tools = ToolRegistryHandle::new(nanus_domain::ToolRegistry::new());
            let clock = SystemClock::new().handle();
            let runner = build_runner(&llm, &tools, &config, &selection, Path::new("/"), &clock)
                .expect("runner");
            let switch = ProviderSwitch {
                config,
                secrets,
                runner: Rc::new(runner),
                selection: core::cell::RefCell::new(selection),
                outgoing: core::cell::RefCell::new(None),
                selection_file: None,
            };
            assert_eq!(switch.runner.context_budget(), 128_000);

            // A failed switch leaves the runner and selection untouched.
            assert!(switch.switch("openrouter", Some("coding")).await.is_err());
            assert_eq!(switch.selection_in_force().provider_name(), "openrouter");
            assert_eq!(switch.runner.context_budget(), 128_000);

            // Double-switching during a single hold (Some(32_000) -> None) lands on the final
            // state atomically once the hold drops.
            let held = switch.runner.hold_selection(true).expect("hold");
            switch.switch("ollama", None).await.expect("queue ollama");
            switch
                .switch("unbounded", None)
                .await
                .expect("queue unbounded");
            assert_eq!(switch.runner.context_budget(), 128_000);
            drop(held);
            assert_eq!(switch.selection_in_force().provider_name(), "unbounded");
            assert_eq!(
                switch.runner.context_budget(),
                nanus_domain::DEFAULT_CONTEXT_BUDGET
            );
        });
    }

    #[test]
    fn a_secret_store_read_error_surfaces_for_custom_instances_and_marks_compose_unconfigured() {
        use futures::StreamExt as _;

        let scratch = std::env::temp_dir().join(format!(
            "nanus-custom-failing-secrets-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        let workspace = scratch.join("workspace");
        let home = scratch.join("home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&home).expect("home");

        let mut config = NanusConfig {
            provider: Some(String::from("ollama")),
            workspace_root: Some(workspace),
            home: Some(home),
            remember_selection: false,
            ..NanusConfig::default()
        };
        config.providers.insert(
            String::from("ollama"),
            custom_instance("http://127.0.0.1:11434/v1", "qwen2.5-coder:32b"),
        );

        let selection = Selection::resolve(&config).expect("ollama resolves");
        let failing: SecretHandle = Rc::new(Box::new(FailingSecrets));

        // 1. resolve_credential returns Err(BundleError::Credential).
        let direct = nanus_kernel::runtime::block_on(resolve_credential(&failing, &selection));
        let Err(BundleError::Credential(message)) = direct else {
            panic!("store read error must surface as BundleError::Credential");
        };
        assert!(message.contains("keychain locked for ollama"), "{message}");

        // 2. compose_with_secrets installs UnconfiguredLlm with configured() == false.
        let pending = nanus_kernel::runtime::block_on(compose_with_secrets(
            &config,
            Some(Rc::clone(&failing)),
        ))
        .expect("compose starts unconfigured rather than silently sending keyless HTTP");
        assert!(!pending.configured());
        let harness = pending.start().expect("unconfigured harness mounts");
        assert!(!harness.configured());

        // 3. The first request fails with the store error rather than hitting the network.
        let llm = harness.runner.llm();
        let req = nanus_ports::ChatRequest::new(
            "qwen2.5-coder:32b",
            vec![nanus_domain::Message::user("hi")],
        );
        let first = nanus_kernel::runtime::block_on(async { llm.stream_chat(req).next().await });
        assert!(
            matches!(
                first,
                Some(LlmEvent::Error(ref msg)) if msg.contains("keychain locked for ollama")
            ),
            "{first:?}"
        );

        // 4. ProviderSwitch::switch also returns Err(BundleError::Credential).
        let switched = nanus_kernel::runtime::block_on(harness.switch.switch("ollama", None));
        assert!(
            matches!(
                switched,
                Err(BundleError::Credential(ref msg)) if msg.contains("keychain locked for ollama")
            ),
            "{switched:?}"
        );

        harness.shutdown().expect("shutdown");

        // 5. Contrast: SecretError::Unavailable (missing platform store binary, not a refusal)
        // lets an optional-credential custom provider compose keyless while still failing a
        // built-in provider that requires credentials.
        let unavailable: SecretHandle = Rc::new(Box::new(UnavailableSecrets));
        let optional =
            nanus_kernel::runtime::block_on(resolve_credential(&unavailable, &selection));
        assert!(matches!(optional, Ok(None)), "{optional:?}");
        let builtin = Selection::default_for(Provider::DeepSeek);
        let required = nanus_kernel::runtime::block_on(resolve_credential(&unavailable, &builtin));
        assert!(
            matches!(required, Err(BundleError::Credential(_))),
            "{required:?}"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn remembered_effort_is_ignored_when_custom_instance_has_no_effort_steps_and_applied_when_set()
    {
        let scratch = std::env::temp_dir().join(format!(
            "nanus-custom-remembered-effort-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        let workspace = scratch.join("workspace");
        let home = scratch.join("home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&home).expect("home");

        LastSelection {
            provider: Some(String::from("ollama")),
            plan: Some(String::from("api")),
            model: Some(String::from("qwen2.5-coder:32b")),
            effort: Some(String::from("high")),
        }
        .save(&home)
        .expect("save selection");

        // Case 1: reasoning_effort unset -> stale remembered effort ignored.
        let mut config = NanusConfig {
            workspace_root: Some(workspace),
            home: Some(home),
            ..NanusConfig::default()
        };
        config.providers.insert(
            String::from("ollama"),
            custom_instance("http://127.0.0.1:11434/v1", "qwen2.5-coder:32b"),
        );
        let no_secrets: SecretHandle = Rc::new(Box::new(NoSecrets));
        let pending = nanus_kernel::runtime::block_on(compose_with_secrets(
            &config,
            Some(Rc::clone(&no_secrets)),
        ))
        .expect("compose");
        let harness = pending.start().expect("start");
        assert_eq!(harness.runner.effort(), None);
        assert_eq!(harness.origin.effort, None);
        harness.shutdown().expect("shutdown");

        // Case 2: reasoning_effort configured -> remembered effort applied.
        let mut configured_ollama =
            custom_instance("http://127.0.0.1:11434/v1", "qwen2.5-coder:32b");
        configured_ollama.reasoning_effort = Some(nanus_adapter_config::ReasoningEffort::Low);
        config
            .providers
            .insert(String::from("ollama"), configured_ollama);
        let pending =
            nanus_kernel::runtime::block_on(compose_with_secrets(&config, Some(no_secrets)))
                .expect("compose");
        let harness = pending.start().expect("start");
        assert_eq!(harness.runner.effort(), Some(ReasoningEffort::High));
        assert_eq!(harness.origin.effort.as_deref(), Some("high"));
        harness.shutdown().expect("shutdown");

        let _ = std::fs::remove_dir_all(&scratch);
    }
}
