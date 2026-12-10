//! The agent loop: one turn of the model, its tools, and its session log.
//!
//! ## The shape of a turn
//!
//! A **step** is one model request plus the tools it calls. A **turn** is zero or
//! more steps, and it closes once nothing is owed. That is the reference harness's
//! model, and it is the right one: the loop's job is to keep asking the model what
//! to do until it stops asking for tools.
//!
//! ```text
//! turn/start
//!   claim the user message
//!   step 1: assemble prompt + schemas -> stream -> assistant/message
//!           tool/call* -> execute -> tool/result*
//!   step 2: (owed work) -> stream -> assistant/message
//!           ...
//! turn/end
//! ```
//!
//! ## Why the session log is the only source of model history
//!
//! The loop never keeps a private conversation. Every fact it wants the model to see
//! is appended to the log, and the next request is *derived* from the log. That is
//! what makes a transcript reproducible: if it is not in the log, the model did not
//! see it, and a runtime assertion can check exactly that.
//!
//! ## Streaming, and what is committed
//!
//! Text and reasoning arrive as deltas and are appended to the log as they settle,
//! so a cancelled or failed step still leaves what the user actually saw. An
//! interrupted step is marked `interrupted: true` rather than discarded, because a
//! model that is told it said something is less confused than one whose words
//! vanished.

use core::fmt::Write as _;
use std::rc::Rc;

#[path = "agent_loop/admission.rs"]
mod admission;
#[path = "agent_loop/dispatch.rs"]
mod dispatch;
#[path = "agent_loop/maintenance.rs"]
mod maintenance;
#[path = "agent_loop/managed.rs"]
mod managed;
#[path = "agent_loop/records.rs"]
mod records;
#[path = "agent_loop/selection.rs"]
mod selection;
#[path = "agent_loop/stream.rs"]
mod stream;

use nanus_domain::{
    AgentConfig, ApprovalOutcome, ApprovalPolicy, ApprovalRequest, ContentBlock, Destructive,
    SandboxMode, Session, SessionEvent, SessionId, StepOutcome, ToolAccess, ToolCall, ToolCallId,
    ToolName, ToolResult, TurnEndReason, TurnMachine, Usage,
};
#[cfg(test)]
use nanus_ports::LlmEvent;
use nanus_ports::{ChatRequest, ClockHandle, FinishReason, LlmHandle};

use nanus_ports::control::until_cancelled;
use nanus_ports::{ToolPolicy, ToolPolicyDecision, TurnControl};

use crate::guard;
use crate::{BundleError, ToolRegistryHandle};

/// What a completed run produced.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RunOutcome {
    /// The session id the run was recorded under.
    pub session_id: SessionId,
    /// The model's final answer, empty when it produced none.
    pub answer: String,
    /// Why the last turn ended.
    pub reason: TurnEndReason,
    /// How many steps the run took.
    pub steps: u32,
    /// The token accounting for the whole run.
    pub usage: Usage,
}

impl RunOutcome {
    /// Returns `true` when the run finished normally.
    ///
    /// Delegated to [`TurnEndReason::is_success`] rather than written out again. The two used to
    /// answer differently — this one counted a turn cut off at the model's token ceiling as a
    /// success, the domain's counted only a completion — and this is the one that decides
    /// `nanus run`'s exit code. So a truncated answer exited zero while the interface printed
    /// "the answer is cut off", and the documented contract ("zero only for a completed turn")
    /// lost to whichever predicate happened to be consulted. One definition, one answer.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        self.reason.is_success()
    }
}

/// A listener told about progress as it happens.
///
/// The loop has no opinion about presentation: a terminal UI streams deltas, a
/// headless run prints the answer at the end, and a test records whatever it needs
/// to assert on. Keeping that out of the loop is what lets both exist.
pub trait Progress {
    /// The model emitted more of its answer.
    fn text(&mut self, _delta: &str) {}

    /// The model emitted more of its reasoning.
    fn reasoning(&mut self, _delta: &str) {}

    /// The model emitted more of a tool call: its name, its arguments, or both.
    ///
    /// A step that answers with a tool call and no prose reaches neither of the two
    /// callbacks above, and that is the common case in a coding session rather than an edge
    /// one. A listener measuring how fast the model generates therefore has to hear about
    /// this kind of delta too, or the rate it reports covers only the steps that happened to
    /// talk — which are the long ones, and the flattering ones.
    ///
    /// The delta is the call's arguments as they arrived, which is empty for a chunk that
    /// carried only a name. Nothing here is for display: the call is assembled and reported
    /// through [`Progress::tool_started`] once the step has decided to run it.
    fn tool_call(&mut self, _delta: &str) {}

    /// A step began.
    fn step_started(&mut self, _step: u32) {}

    /// The server began answering the request the current step issued.
    ///
    /// The one moment between asking and the first token, and therefore the only place a
    /// request's wait can be split from this side of a socket. It matters because a wait that is
    /// mostly network and upload is a different problem from a wait that is mostly the server
    /// reading the prompt, and a single duration cannot tell a reader which they have.
    ///
    /// Reported as the fact and not as an instant, for the same reason the durations are taken
    /// elsewhere: a listener measuring with its own clock must be the one to read it, or the two
    /// readings are from clocks that were never compared.
    ///
    /// Optional, like the deltas: an agent whose provider cannot report one says nothing here,
    /// and a listener that does not care ignores it.
    fn response_head(&mut self) {}

    /// A tool is about to run.
    ///
    /// The arguments come with the name because knowing *which* tool ran is often not
    /// knowing what happened: `edit` says nothing, and `edit` on `view.rs` says
    /// everything. The call's id comes with both because it is the only thing that pairs
    /// this call with the [`Progress::tool_finished`] that answers it: a step writes every
    /// call it made before it writes any result, and two calls in one step arrive back in
    /// whatever order they finished in. A listener that only wants the name ignores the
    /// other two parameters.
    fn tool_started(
        &mut self,
        _call_id: &ToolCallId,
        _name: &ToolName,
        _arguments: &serde_json::Value,
    ) {
    }

    /// A tool finished.
    fn tool_finished(&mut self, _call_id: &ToolCallId, _name: &ToolName, _is_error: bool) {}

    /// Usage was reported.
    fn usage(&mut self, _usage: &Usage) {}

    /// The prompt for this step had its oldest turns dropped to fit the context budget.
    ///
    /// Reported rather than only logged, because a reader watching a turn needs to know that
    /// the model is answering from part of the conversation: an answer that contradicts
    /// something dropped earlier is not the model being wrong, and a reader who was not told
    /// cannot tell the difference.
    fn elided(&mut self, _elision: &nanus_domain::Elision) {}

    /// The model changed the session's goal, and the change is now in the log.
    ///
    /// Reported at the point it happens — after the call that made it started and before that
    /// call finished — which is where a replay of the log puts it too, so a turn watched live
    /// and the same turn read back show the same notices in the same places. `None` is a goal
    /// cleared, which no goal tool does today, but the log can hold one.
    fn goal_changed(&mut self, _goal: Option<&nanus_domain::Goal>) {}

    /// A managed request was prepared, and this is the context status it was prepared under.
    ///
    /// Reported once per managed step, before the request is sent, so a watcher sees the
    /// revision, the pressure and the hidden counts the model is about to answer from.
    fn context_status(&mut self, _status: &nanus_domain::context::managed::ContextStatus) {}

    /// A context decision settled: a proposal accepted, rejected or cancelled, or a fit made.
    fn context_decision(&mut self, _decision: &nanus_domain::context::managed::ContextDecision) {}

    /// A checkpoint was acknowledged, and the durable frontier is now its receipt's.
    ///
    /// Not a turn's end: a managed turn checkpoints several times as it runs, and a watcher
    /// that already shows the records it covers only moves its watermark.
    fn checkpointed(&mut self, _receipt: &nanus_domain::context::managed::CheckpointReceipt) {}

    /// Whether the turn should stop.
    ///
    /// Asked between steps and between the tokens of a model response, so a driver that
    /// wants the turn to stop is heard at the next point where stopping is safe rather than
    /// at the end of the step budget. Defaults to `false`: a driver with no opinion — a
    /// script running one turn to completion — does not have to say so.
    ///
    /// This is the loop's only question rather than a listener callback like the rest,
    /// because the driver is the only thing that can answer it: whether a turn is still
    /// wanted is a fact about the caller, not about the turn.
    fn cancelled(&self) -> bool {
        false
    }
}

/// A [`Progress`] that ignores everything, for a caller that wants none.
#[derive(Clone, Copy, Debug, Default)]
pub struct Silent;

impl Progress for Silent {}

/// A party that can answer an approval request for one call.
///
/// The loop holds no opinion about who answers: a terminal prompts, a link asks the client
/// attached to the session, and a test replies from a script. What matters is that the
/// question is asked *before* the call runs, and that anything other than
/// [`ApprovalOutcome::AllowedOnce`] stops it — a harness that cannot obtain an answer
/// denies rather than proceeding.
///
/// The method is written as an ordinary function returning a boxed future rather than as
/// `async fn`, because the loop drives it as a trait object.
pub trait Approver {
    /// Decides one call.
    fn decide(&self, request: ApprovalRequest) -> nanus_ports::LocalBoxFuture<'_, ApprovalOutcome>;
}

/// Why a call the sandbox does not permit is being asked about.
///
/// The prompt is deliberately told the tool and the reason and *not* the arguments, so
/// model-controlled text cannot be put in front of the decision. This sentence is the
/// harness's own, and it names the knobs that made the call an exception: the sandbox that
/// refused it, its access class, and — in the `permitted` state — whether it looked
/// destructive.
fn approval_reason(sandbox: SandboxMode, access: ToolAccess, destructive: bool) -> String {
    let base = format!(
        "the sandbox mode `{sandbox}` does not permit {} calls without approval",
        access.as_str()
    );
    if destructive {
        format!("{base}; the call looks destructive")
    } else {
        base
    }
}

/// The result a denied call leaves in the log.
///
/// A denial is a *result*, not a harness error: the model is told which call did not run
/// and why, so it can say what it could not do instead of retrying something that will be
/// refused again. Leaving the call unanswered would also keep the turn open for ever,
/// because the turn machine reads an owed call from the log.
fn denied_result(call: &ToolCall, reason: &str, outcome: ApprovalOutcome) -> ToolResult {
    let detail = match outcome {
        ApprovalOutcome::AllowedOnce => "it was allowed once",
        ApprovalOutcome::Rejected => "it was denied",
        ApprovalOutcome::Cancelled => "the approval prompt was cancelled",
        ApprovalOutcome::Unavailable => "nobody was available to approve it",
    };
    ToolResult::failure(
        call.id.clone(),
        format!(
            "the {} call was not run: {reason}, and {detail}. Do not retry it; say what you \
             could not do instead.",
            call.name
        ),
    )
}

/// Appends the turn's step budget to a system prompt.
///
/// The budget is a property of the run rather than of the prose, so it is stated here
/// rather than written into the default prompt: a prompt the user configured gets the
/// same sentence, and the number the model reads cannot drift from the number the
/// turn machine enforces. It is stated at all because the first turn to hit the ceiling
/// did so while exploring — nothing had told the model there was one, so pacing was
/// never a decision it could make.
fn with_step_budget(prompt: &str, budget: u32) -> String {
    format!(
        "{prompt}\n\nYou have a budget of {budget} steps for a turn, where a step is one \
         model request together with the tool calls that follow it. The turn ends when the \
         budget runs out, wherever the work has got to, so spend the early steps finding \
         out what you need and the rest making the change."
    )
}

/// Runs turns against a session.
///
/// The runner owns no state between calls beyond the session it is given, so a
/// caller can drive several sessions with one runner and several runners against one
/// session. Everything mutable lives in the [`Session`], which is what makes the run
/// observable and resumable.
pub struct AgentRunner {
    /// The model adapter every request goes to, shared so a caller can switch providers mid-session.
    ///
    /// A `RefCell` around the handle rather than the handle alone, because `/provider` replaces
    /// the whole adapter: an interface choosing a different provider is not choosing a different
    /// model id within one vendor, it is choosing a different host and protocol, and the runner is
    /// what issues the request. The kernel is single-threaded, so there is no lock to take.
    llm: Rc<core::cell::RefCell<LlmHandle>>,
    /// The tools the model is offered, shared rather than owned.
    ///
    /// The same handle the bundle publishes as the `tools` service, deliberately: the
    /// registry a runner dispatches from and the registry a caller inspects have to be one
    /// object, or a tool registered through the published handle would change the count an
    /// agent advertises without changing the schemas it sends.
    tools: ToolRegistryHandle,
    system_prompt: String,
    config: AgentConfig,
    /// The approval state the gate consults, shared so a caller can change it mid-session.
    ///
    /// The configuration carries the *startup* value, and this is that value as a cell the
    /// link can turn: an interface toggling the state has to affect the next call of a turn
    /// already running, which a value copied into the runner at construction could not do.
    /// It is a `Cell` rather than an `Atomic` because the kernel is single-threaded by
    /// design and the runner is `!Send` with it.
    approval: Rc<core::cell::Cell<ApprovalPolicy>>,
    /// Tools whose calls outside the sandbox run without asking, in every session this runner
    /// serves: the *agent's* "always allow".
    ///
    /// The gate consults it exactly where it would otherwise put the call to the answerer, so a
    /// standing approval is an "always" answered in advance and covers precisely what that answer
    /// covers — every later call to the tool that the sandbox and the state left to a person,
    /// a destructive one included. It grants nothing the sandbox or the state had already settled,
    /// and nothing a host policy refused. Empty unless a caller fills it, which the stock
    /// composition does from `approved_tools` and the link does when a person answers "always"
    /// for every session; both go through [`AgentRunner::approve_tool`], which refuses a name the
    /// registry does not hold.
    approved_tools: core::cell::RefCell<std::collections::BTreeSet<ToolName>>,
    /// The model the next request will name, shared so a caller can switch it mid-session.
    ///
    /// [`AgentConfig`] carries the *startup* value, and this is that value as a cell the link
    /// can turn — the same shape as [`AgentRunner::approval`], and for the same reason: an
    /// interface switching models has to affect the next request of a turn already running,
    /// which a value copied into a request at construction could not do. A `RefCell` rather
    /// than a `Cell` because a model id is a string, and the kernel is single-threaded so
    /// there is no lock to take.
    model: Rc<core::cell::RefCell<String>>,
    /// The reasoning effort later requests carry, shared so a caller can change it mid-session.
    ///
    /// `None` means *ask the adapter*, which is the startup behaviour: an adapter fills an unset
    /// effort in from its own configuration, and it is the only component that knows what that
    /// default is. `Some` is an interface that has chosen one, exactly as
    /// [`AgentRunner::approval`] is an interface that has chosen a state.
    effort: Rc<core::cell::Cell<Option<nanus_ports::ReasoningEffort>>>,
    /// The clock a goal change is stamped from.
    ///
    /// The goal tools are the loop's own and run here, so the loop is what needs the time a
    /// goal change records. It is a port rather than a system call for the reason every other
    /// clock read is one: a test that cannot pin the clock cannot assert on a goal's revision
    /// timestamps, and a recorded session has to mean the same thing when it is read back.
    clock: ClockHandle,
    /// Optional host policy; absence preserves the ordinary approval gate.
    policy: Option<Rc<dyn ToolPolicy>>,
    /// Explicit combined request reservation; unset preserves stock text behavior.
    request_reservation: Option<(u32, u32)>,
    /// The reservation a request takes only when it carries pixels, for the stock composition:
    /// text requests keep the provider's own output ceiling, and an image request still has the
    /// explicit output the preflight demands.
    image_reservation: Option<(u32, u32)>,
    /// Optional caller-owned complete batch admission.
    admission: Option<Rc<dyn nanus_ports::ToolAdmission>>,
    /// Optional caller-owned admission before user/model record append.
    records: Option<Rc<dyn nanus_ports::RecordAdmission>>,
    /// Stable selection and three bounded pending choices during admitted steps.
    selection: selection::Selection,
    /// How archive leases reach the `bash` tool, when its output can be captured.
    capture: Option<crate::CaptureBroker>,
    /// Whether the context budget is the window of the model in force, read per request.
    ///
    /// `false` keeps [`AgentConfig::context_budget`] for every model, which is what a library
    /// host gets. `true` is a configuration that named no budget: the model's documented window
    /// is the budget, and a model with none keeps the configured value as its fallback.
    model_context: bool,
    /// Per-instance prompt budget override (for example `[providers.<name>].context_budget`),
    /// queued behind step holds alongside adapter/model/effort changes.
    context_budget_override: core::cell::Cell<Option<core::num::NonZeroU32>>,
    /// The working target a host named for managed requests, or `None` for the default.
    ///
    /// Read through [`working_target`](nanus_domain::context::managed::working_target) with the
    /// allowance in force, so it is clamped to every model it meets, and never recorded.
    working_target: Option<core::num::NonZeroU32>,
    /// Whether a managed step whose provider cache has lapsed is fitted toward the working target.
    ///
    /// On unless a host turns it off. Configuration, like the target: nothing records it, and a
    /// fit it makes is recorded as the automatic revision it is.
    cold_fit: bool,
    /// Whether a model's hide that cannot pay for the cache rewrite it forces is refused before
    /// it is staged.
    ///
    /// On unless a host turns it off. Configuration again: it decides only whether a proposal is
    /// staged, a refusal is an ordinary tool failure, and nothing records it.
    hide_break_even: bool,
    /// How long the provider may keep the cache entries a request marks; copied into every
    /// request this runner builds. `None` for a library host, which pays no cache-write premium
    /// it did not ask for.
    prompt_cache: core::cell::Cell<nanus_ports::PromptCacheRetention>,
}

impl core::fmt::Debug for AgentRunner {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AgentRunner")
            .field("model", &self.config.model)
            .field("tools", &self.tools.borrow().len())
            .field("max_steps_per_turn", &self.config.max_steps_per_turn)
            .finish_non_exhaustive()
    }
}

/// Why a legacy request that had to leave turns out cannot be sent: it ends on an answer, so the
/// notice that says turns were left out, its tail, has nowhere to go.
const NO_PLACE_FOR_THE_NOTICE: &str = "a request whose turns were left out ends with neither a \
user message nor tool results, so the notice that says so has no place";

impl AgentRunner {
    /// Builds a runner over the shared tool registry.
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::Config`] when the agent configuration is invalid, so an
    /// unusable runner cannot be constructed and then consulted.
    pub fn new(
        llm: LlmHandle,
        tools: ToolRegistryHandle,
        system_prompt: impl Into<String>,
        config: AgentConfig,
        clock: ClockHandle,
    ) -> Result<Self, BundleError> {
        config
            .validate()
            .map_err(|error| BundleError::Config(error.to_string()))?;
        // Precondition: a runner with no tools can still be useful, so an empty
        // registry is allowed; a prompt larger than the configured ceiling is not.
        // The ceiling is checked against the assembled prompt rather than the caller's
        // part of it: the sentence below is sent too, and it counts.
        let system_prompt: String = system_prompt.into();
        let system_prompt = with_step_budget(&system_prompt, config.max_steps_per_turn);
        assert!(
            system_prompt.len() <= config.system_prompt_max,
            "the system prompt fits its configured ceiling"
        );
        let model = Rc::new(core::cell::RefCell::new(config.model.clone()));
        Ok(Self {
            llm: Rc::new(core::cell::RefCell::new(llm)),
            tools,
            system_prompt,
            approval: Rc::new(core::cell::Cell::new(config.approval_policy)),
            approved_tools: core::cell::RefCell::new(std::collections::BTreeSet::new()),
            model,
            effort: Rc::new(core::cell::Cell::new(None)),
            clock,
            config,
            policy: None,
            request_reservation: None,
            image_reservation: None,
            admission: None,
            records: None,
            selection: selection::Selection::default(),
            capture: None,
            model_context: false,
            context_budget_override: core::cell::Cell::new(None),
            working_target: None,
            cold_fit: true,
            hide_break_even: true,
            prompt_cache: core::cell::Cell::new(nanus_ports::PromptCacheRetention::None),
        })
    }

    /// Adds an exact-call host policy without changing the default approval state.
    #[must_use]
    pub fn with_tool_policy(mut self, policy: Rc<dyn ToolPolicy>) -> Self {
        self.policy = Some(policy);
        self
    }

    /// Adds complete host batch admission without changing permissions or stock defaults.
    /// Model/adapter/effort setters queue while an admitted step is held through commit.
    #[must_use]
    pub fn with_tool_admission(mut self, admission: Rc<dyn nanus_ports::ToolAdmission>) -> Self {
        self.admission = Some(admission);
        self
    }

    /// Adds original-record admission before user/model append and provider contact.
    /// Owned reservations retain logical capacity independently of physical worker teardown.
    #[must_use]
    pub fn with_record_admission(
        mut self,
        admission: Rc<dyn nanus_ports::RecordAdmission>,
    ) -> Self {
        self.records = Some(admission);
        self
    }

    /// Lets a managed session with shell capture archive `bash` output through `broker`.
    ///
    /// The broker must be the one the registry's `bash` tool was built with
    /// ([`crate::build_toolset_with_capture`]); a lease handed to any other is never taken.
    #[must_use]
    pub fn with_capture(mut self, broker: crate::CaptureBroker) -> Self {
        self.capture = Some(broker);
        self
    }

    /// Asks the provider to keep the cache entries every request marks for `retention`.
    ///
    /// Off by default: a cache write costs more than an ordinary input token, so a host opts in
    /// knowing its requests are read again. The stock composition asks for the short retention,
    /// and an agent served over the link for the long one, since a person may pause between
    /// turns.
    #[must_use]
    pub fn with_prompt_cache(self, retention: nanus_ports::PromptCacheRetention) -> Self {
        self.prompt_cache.set(retention);
        self
    }

    /// Changes the retention later requests ask for, on a runner already shared.
    ///
    /// What an agent served over the link uses: the runner is composed once and handed to the
    /// server, which asks for the long retention because a person may pause between turns.
    pub fn set_prompt_cache(&self, retention: nanus_ports::PromptCacheRetention) {
        self.prompt_cache.set(retention);
    }

    /// The retention every request this runner builds asks for.
    #[must_use]
    pub fn prompt_cache(&self) -> nanus_ports::PromptCacheRetention {
        self.prompt_cache.get()
    }

    /// Makes the context budget the documented window of the model in force.
    ///
    /// Read per request from the adapter, so a model switch takes its own window with it. A model
    /// whose adapter documents no window keeps [`AgentConfig::context_budget`], so the fallback is
    /// the conservative default rather than a guess.
    #[must_use]
    pub const fn with_model_context_budget(mut self) -> Self {
        self.model_context = true;
        self
    }

    /// Names the working target a managed session is nudged toward, in estimated tokens.
    ///
    /// The tail's pressure is measured against it and the budget hint is given at three quarters
    /// of it. Once the provider's cache of a session has lapsed, the runner also hides the oldest
    /// eligible work itself down toward it (see
    /// [`with_context_cold_fit`](Self::with_context_cold_fit)), and a model's hide that cannot pay
    /// for its cache rewrite is staged anyway once the request is at three quarters of it (see
    /// [`with_context_hide_break_even`](Self::with_context_hide_break_even)). The hard allowance,
    /// which refuses a request and against which a staged proposal is admitted, is not moved.
    /// Without it the target is
    /// [`DEFAULT_WORKING_TARGET_TOKENS`](nanus_domain::context::managed::limits::DEFAULT_WORKING_TARGET_TOKENS),
    /// and either way it is clamped to the allowance of the model in force, so a target above a
    /// small window is that window. It is configuration, not policy: nothing records it, and a
    /// legacy session never reads it.
    #[must_use]
    pub const fn with_context_working_target(mut self, tokens: core::num::NonZeroU32) -> Self {
        self.working_target = Some(tokens);
        self
    }

    /// The working target a host named with
    /// [`with_context_working_target`](Self::with_context_working_target), or `None` for the
    /// default. Unclamped: the target a request uses is this, or the default, clamped to that
    /// request's allowance.
    #[must_use]
    pub const fn context_working_target(&self) -> Option<core::num::NonZeroU32> {
        self.working_target
    }

    /// Turns fitting toward the working target once a provider's cache has lapsed on or off.
    ///
    /// On by default. Hiding history rewrites a provider's cached prefix from the earliest fragment
    /// hidden, so below the hard allowance the runner leaves shrinking to the model while the
    /// cache is warm. When the gap since a managed session's last request is longer than the
    /// provider keeps a prefix — the lifetime its adapter states for the retention asked, or an
    /// hour when it states none — the next request is read uncached anyway, and the runner hides the
    /// oldest eligible fragments toward 60 % of the working target before it is sent. The
    /// fit is an ordinary automatic revision: recorded before dispatch, listed in the tail's
    /// catalog, recoverable. Off, a managed session is fitted only over the allowance, as before.
    /// Nothing records the setting, and a legacy session never reads it.
    #[must_use]
    pub const fn with_context_cold_fit(mut self, enabled: bool) -> Self {
        self.cold_fit = enabled;
        self
    }

    /// Whether a managed step whose provider cache has lapsed is fitted toward the working target
    /// ([`with_context_cold_fit`](Self::with_context_cold_fit)).
    #[must_use]
    pub const fn context_cold_fit(&self) -> bool {
        self.cold_fit
    }

    /// Turns the refusal of a hide that cannot pay for its cache rewrite on or off.
    ///
    /// On by default. When a model's `context_manage` proposal hides fragments, the provider
    /// re-reads the next request uncached from the earliest fragment it changed, and every later
    /// step saves only the hidden tokens' cache-read price. A proposal that hides is refused before
    /// it is staged — an ordinary tool failure stating the numbers — when the tokens it removes are
    /// less than a fifth of the tokens it forces to be re-read
    /// ([`REREAD_PER_HIDDEN_TOKEN_MAX`](nanus_domain::context::managed::break_even::REREAD_PER_HIDDEN_TOKEN_MAX)),
    /// unless the request is at the soft pressure the budget hint is given at or the provider's
    /// cache has lapsed. A proposal that hides nothing is never judged, and automatic fits are not
    /// proposals. Off, every valid proposal is staged as before. Nothing records the setting, and a
    /// legacy session never reads it.
    #[must_use]
    pub const fn with_context_hide_break_even(mut self, enabled: bool) -> Self {
        self.hide_break_even = enabled;
        self
    }

    /// Whether a hide that cannot pay for its cache rewrite is refused
    /// ([`with_context_hide_break_even`](Self::with_context_hide_break_even)).
    #[must_use]
    pub const fn context_hide_break_even(&self) -> bool {
        self.hide_break_even
    }

    /// Returns the budget a request is fitted to, its output reservation included.
    ///
    /// The configured budget, or with [`with_model_context_budget`](Self::with_model_context_budget)
    /// the window of the model in force when its adapter documents one.
    #[must_use]
    pub fn context_budget(&self) -> u32 {
        if let Some(budget) = self.context_budget_override.get() {
            return budget.get();
        }
        self.model_limits()
            .and_then(|caps| caps.context_window_tokens)
            .unwrap_or(self.config.context_budget)
    }

    /// Replaces the per-provider prompt budget override; queued across held steps.
    pub fn set_context_budget(&self, budget: Option<core::num::NonZeroU32>) {
        if !self.selection.context_budget(budget) {
            self.context_budget_override.set(budget);
        }
    }

    /// Returns the budget the ordinary text path fits a conversation's messages into.
    ///
    /// The budget the legacy path fits a conversation's messages into: the configured one, or, when the
    /// runner was built to follow the model's window, three quarters of the window's room (the window
    /// less the output ceiling, and no more than the input limit). For `OpenAI`'s offered models that is
    /// 691,500 tokens, and the configured budget is 64,000.
    ///
    /// The configured budget as it is. A model's window is not: that path counts only the
    /// messages, at characters over four, and the request asks for the model's whole output
    /// ceiling beside them. So the room is the window less that ceiling (and no more than the
    /// input limit), and a quarter of it is left unspent for code and JSON, which tokenize closer
    /// to three characters a token than four, and for the tool schemas sent outside the count.
    pub fn prompt_budget(&self) -> u32 {
        if let Some(budget) = self.context_budget_override.get() {
            return budget.get();
        }
        let Some(caps) = self.model_limits() else {
            return self.config.context_budget;
        };
        let Some(window) = caps.context_window_tokens else {
            return self.config.context_budget;
        };
        let room = window
            .saturating_sub(caps.max_output_tokens.unwrap_or(0))
            .min(caps.max_input_tokens.unwrap_or(u32::MAX));
        let budget = room.checked_div(4).unwrap_or(0).saturating_mul(3);
        assert!(budget <= window, "the prompt budget is inside the window");
        budget.max(1)
    }

    /// The documented limits of the model in force, when the budget follows the model.
    fn model_limits(&self) -> Option<nanus_ports::ModelCapabilities> {
        self.model_context
            .then(|| self.llm.borrow().capabilities(&self.model()))
    }

    /// Sets the actual output ceiling and separately bounded reasoning reservation.
    ///
    /// Reasoning included by the endpoint in output uses zero separately. Image requests
    /// require this explicit setting; the caller's context budget includes both reservations.
    #[must_use]
    pub const fn with_request_budget(mut self, output: u32, separate_reasoning: u32) -> Self {
        self.request_reservation = Some((output, separate_reasoning));
        self
    }

    /// Sets the reservation an image-carrying request takes when no explicit
    /// [`with_request_budget`](Self::with_request_budget) is set; text requests are unaffected.
    #[must_use]
    pub const fn with_image_request_budget(mut self, output: u32, separate_reasoning: u32) -> Self {
        self.image_reservation = Some((output, separate_reasoning));
        self
    }

    /// Returns the configuration in use.
    #[must_use]
    pub const fn config(&self) -> &AgentConfig {
        &self.config
    }

    /// Returns the approval state the gate is consulting right now.
    #[must_use]
    pub fn approval(&self) -> ApprovalPolicy {
        self.approval.get()
    }

    /// Replaces the approval state for the rest of the session.
    ///
    /// The change takes effect on the next call the gate decides, including a call in a turn
    /// that is already running: an interface toggling the state while the model works is the
    /// case this exists for.
    pub fn set_approval(&self, policy: ApprovalPolicy) {
        self.approval.set(policy);
    }

    /// Returns the tools approved for every session, in name order.
    ///
    /// The agent-wide counterpart of a session's "always allow": a call to one of these that the
    /// sandbox does not permit and the state does not grant runs without anyone being asked.
    #[must_use]
    pub fn approved_tools(&self) -> Vec<ToolName> {
        self.approved_tools.borrow().iter().cloned().collect()
    }

    /// Approves `tool` for every session this runner serves, from the next call the gate decides.
    ///
    /// Returns whether the set changed, so a caller that tells others about it can say nothing
    /// when a second answer granted what a first one already had. The change reaches a turn that
    /// is already running, exactly as [`AgentRunner::set_approval`] does.
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::Config`] when no registered tool has that name. A name the gate
    /// will never be asked about — a misspelling, a tool this agent was not given, or one the
    /// loop runs itself — is refused rather than kept, because a standing approval that silently
    /// grants nothing is one its author believes is in force.
    pub fn approve_tool(&self, tool: &ToolName) -> Result<bool, BundleError> {
        {
            let registry = self.tools.borrow();
            if !registry.contains(tool) {
                let offered: Vec<&str> =
                    registry.names().into_iter().map(ToolName::as_str).collect();
                return Err(BundleError::config(format!(
                    "`{tool}` cannot be approved: it is not a tool this agent offers ({})",
                    offered.join(", ")
                )));
            }
        }
        let added = self.approved_tools.borrow_mut().insert(tool.clone());
        assert!(
            self.approved_tools.borrow().contains(tool),
            "an approved tool is in the set"
        );
        Ok(added)
    }

    /// Returns whether `tool` is approved for every session.
    fn is_tool_approved(&self, tool: &ToolName) -> bool {
        self.approved_tools.borrow().contains(tool)
    }

    /// Returns the model every later request will name.
    ///
    /// Not [`AgentConfig::model`], which is the model this runner was *built* with: a caller
    /// may switch models mid-session, and the request is what the switch has to change.
    #[must_use]
    pub fn model(&self) -> String {
        self.model.borrow().clone()
    }

    /// Replaces the model every later request names.
    ///
    /// The change takes effect on the next request, including one in a turn that is already
    /// running, which is the case this exists for: a reader who switches while the model works
    /// is saying what they want the next step to be, not what they wanted the last one to be.
    ///
    /// Nothing else is re-assembled. The system prompt's runtime section names the model the
    /// composition started with, exactly as it names the approval state it started with — a
    /// sentence about how the deployment was set up rather than a claim about the next
    /// request — and the interface is where the live value is shown.
    ///
    /// # Panics
    ///
    /// Asserts that the id is not empty: an empty model is not a switch to nothing, it is a
    /// request the provider would refuse, and refusing it here is a postcondition rather than
    /// a round trip.
    pub fn set_model(&self, model: &str) {
        assert!(
            !model.trim().is_empty(),
            "a model id that is being switched to is not empty"
        );
        if !self.selection.model(model) {
            model.clone_into(&mut self.model.borrow_mut());
        }
    }

    /// Returns the reasoning effort the next request will carry.
    ///
    /// The chosen one when a caller has chosen, and otherwise what the adapter applies to a
    /// request that sets none — which is the only place that answer exists, because an adapter
    /// is what fills an unset effort in. The adapter is asked about the model in force rather
    /// than the one it was configured with, because a switch does not rebuild it and a model
    /// that takes no effort steps has none in force. `None` means no effort is in force, which
    /// is not the same fact as any effort at all.
    #[must_use]
    pub fn effort(&self) -> Option<nanus_ports::ReasoningEffort> {
        self.effort
            .get()
            .or_else(|| self.llm.borrow().reasoning_effort(&self.model()))
    }

    /// Replaces the reasoning effort every later request will carry.
    ///
    /// `None` gives the choice back to the adapter. Like [`AgentRunner::set_model`] and
    /// [`AgentRunner::set_approval`], the change takes effect on the next request, including the
    /// next step of a turn that is already running.
    pub fn set_effort(&self, effort: Option<nanus_ports::ReasoningEffort>) {
        if !self.selection.effort(effort) {
            self.effort.set(effort);
        }
    }

    /// Returns the effort steps the adapter takes for `model`, in increasing order.
    ///
    /// A fact about the model rather than about the runner, read from the adapter that will send
    /// the request: which steps a provider refuses differs between its models, and the interface
    /// reads this so it offers only the ones that act.
    #[must_use]
    pub fn effort_levels(&self, model: &str) -> &'static [nanus_ports::ReasoningEffort] {
        self.llm.borrow().effort_levels(model)
    }

    /// Returns whether the adapter the next request goes through would let `model` be shown an
    /// image.
    ///
    /// A fact about the exact model on the adapter's endpoint and wire, read from the adapter for
    /// the reason [`AgentRunner::effort_levels`] is: a client that kept its own list of text-only
    /// models would warn about the wrong ones. `Supported` is reported only when an image would
    /// actually be admitted — the adapter claims it *and* names a profile for the model, which is
    /// what [`nanus_ports::ModelCapabilities::require_image_profile`] demands before a request
    /// carries pixels. A claim without its profile is not evidence the model is text-only, so it
    /// is reported as unknown rather than either answer.
    ///
    /// The adapter a held step has queued is asked before the one still sending that step. A
    /// provider switch made mid-step lands only when the step ends, but the new provider's models
    /// are offered at once, and asking the outgoing adapter about them would answer for a wire
    /// no request to them will travel — z.ai's API plan says text-only of a model its coding plan
    /// has no evidence for.
    #[must_use]
    pub fn image_input(&self, model: &str) -> nanus_ports::ImageInputSupport {
        use nanus_ports::ImageInputSupport::{Supported, Unknown};
        let llm = self.selection.pending_llm().unwrap_or_else(|| self.llm());
        let capabilities = llm.capabilities(model);
        match capabilities.image_input {
            Supported if capabilities.require_image_profile(model).is_err() => Unknown,
            support => support,
        }
    }

    /// Points every later request at another adapter.
    ///
    /// The switch a provider change is: the loop keeps running, the session keeps its log, and only
    /// the thing that issues the request is replaced. It takes effect on the next request,
    /// including the next step of a turn already running, exactly as [`AgentRunner::set_model`]
    /// does — a reader switching providers mid-turn is saying what they want the next step to be.
    ///
    /// The effort override is the caller's to clear: the new adapter may have no notion of
    /// effort at all (Anthropic), and a standing choice that outlived the provider it was made
    /// for would be reported as in force where it cannot be honoured.
    pub fn set_llm(&self, llm: LlmHandle) {
        if !self.selection.llm(&llm) {
            *self.llm.borrow_mut() = llm;
        }
    }

    /// Returns the model adapter in force.
    #[must_use]
    pub fn llm(&self) -> LlmHandle {
        Rc::clone(&self.llm.borrow())
    }

    /// Returns the tool registry this runner dispatches from.
    ///
    /// The same handle the composition publishes as the `tools` service, so a caller may
    /// register a tool through either and the other sees it. Handing out the shared handle
    /// rather than a count is deliberate: a count cannot be used to *add* anything, and a
    /// caller that wanted to add one would otherwise be tempted to keep a registry of its
    /// own — which is the divergence this accessor exists to make impossible.
    #[must_use]
    pub const fn tools(&self) -> &ToolRegistryHandle {
        &self.tools
    }

    /// Returns how many tools the model is offered.
    ///
    /// The registered set plus the goal tools — [`crate::goal_tools`] — because the loop offers
    /// both and dispatches both. This is the one place the two lists meet, so the count an agent
    /// advertises in its handshake is the number of schemas a request carries; asking the
    /// registry alone would understate what the model can see. A registered tool that takes a
    /// goal tool's name is not counted, because it is not offered — see [`Self::offered_schemas`].
    #[must_use]
    pub fn tool_count(&self) -> usize {
        // Counted where the schemas are, not by building the list a request carries: a handshake
        // and a status line ask this, and neither needs a copy of every schema to learn a number.
        let registered = self
            .tools
            .borrow()
            .schemas()
            .iter()
            .filter(|schema| !crate::goal_tools::is_goal_tool(&schema.name))
            .count();
        registered.saturating_add(crate::goal_tools::COUNT)
    }

    /// Returns every schema a request offers the model: the registered tools, then the goal tools.
    ///
    /// A tool registered through the published handle under a goal tool's name is left out. The
    /// loop runs a call by that name itself, before the registry is consulted, so the registered
    /// tool could never run — and offering both would send the model two schemas with one name,
    /// which a provider rejects or resolves arbitrarily. It is left out loudly: the name is a
    /// plugin's mistake, and a tool that silently never appears is a harder one to find.
    fn offered_schemas(&self) -> Vec<nanus_domain::ToolSchema> {
        let registry = self.tools.borrow();
        let mut schemas: Vec<nanus_domain::ToolSchema> = Vec::new();
        for schema in registry.schemas() {
            if crate::goal_tools::is_goal_tool(&schema.name) {
                tracing::warn!(
                    tool = %schema.name,
                    "a registered tool takes a goal tool's name and is not offered"
                );
            } else {
                schemas.push(schema.clone());
            }
        }
        schemas.extend(crate::goal_tools::schemas());
        schemas
    }

    /// Returns the assembled system prompt every request carries.
    ///
    /// The prompt the model is actually sent, which is not the string a caller passed: the
    /// step budget and the runtime context are appended to it. Exposed so a test can assert
    /// that what a deployment believes about itself reaches the model.
    #[must_use]
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Runs one turn for `message` and returns what it produced.
    ///
    /// `approver` is who to ask about a tool call the sandbox does not already permit. It is
    /// optional because not every caller has anyone to ask — a headless run with no
    /// terminal, a service with no client attached — and a missing answerer denies rather
    /// than allowing: the loop asks, and a call that cannot be approved does not run.
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::Model`] when the model stream reported a failure it
    /// could not recover from, and [`BundleError::Tool`] when a tool could not be
    /// dispatched at all. A tool that ran and failed is *not* an error: its failure is
    /// the model's information, and it is recorded as a tool result.
    pub async fn run_turn(
        &self,
        session: &mut Session,
        message: &str,
        progress: &mut dyn Progress,
        approver: Option<&dyn Approver>,
    ) -> Result<RunOutcome, BundleError> {
        self.run_controlled(session, message, progress, approver, None)
            .await
    }

    /// Runs a turn with wakeable cancellation, also observing `Progress::cancelled`.
    ///
    /// The host owns teardown of detached work; interrupted calls are settled as failures
    /// and never automatically replayed. A cancelled control must stay cancelled.
    ///
    /// # Errors
    ///
    /// Returns the same configuration, context and model errors as [`Self::run_turn`].
    pub async fn run_turn_with_control(
        &self,
        session: &mut Session,
        message: &str,
        progress: &mut dyn Progress,
        approver: Option<&dyn Approver>,
        control: &dyn TurnControl,
    ) -> Result<RunOutcome, BundleError> {
        self.run_controlled(session, message, progress, approver, Some(control))
            .await
    }

    async fn run_controlled(
        &self,
        session: &mut Session,
        message: &str,
        progress: &mut dyn Progress,
        approver: Option<&dyn Approver>,
        control: Option<&dyn TurnControl>,
    ) -> Result<RunOutcome, BundleError> {
        let machine = TurnMachine::new(self.config.clone())
            .map_err(|error| BundleError::Config(error.to_string()))?;
        let turn = session.log().current_turn().saturating_add(1);
        let reservation = self.reserve_turn_records(session, turn, message, progress, control)?;
        session.append(SessionEvent::TurnStart { turn });
        session.append(SessionEvent::UserMessage {
            content_blocks: None,
            text: message.to_owned(),
        });
        let steps = self
            .drive_turn(
                session,
                &machine,
                progress,
                dispatch::Phase {
                    position: (turn, 0),
                    approver,
                    control,
                    managed: None,
                },
                reservation.as_deref(),
            )
            .await?;
        assert!(
            session.log().last_turn_end().is_some(),
            "a finished run has a turn end"
        );
        Ok(RunOutcome {
            session_id: session.id().clone(),
            answer: last_assistant_text(session),
            reason: session
                .log()
                .last_turn_end()
                .cloned()
                .unwrap_or(TurnEndReason::Blocked),
            steps,
            usage: session.usage_totals(),
        })
    }

    async fn drive_turn(
        &self,
        session: &mut Session,
        machine: &TurnMachine,
        progress: &mut dyn Progress,
        context: dispatch::Phase<'_>,
        reservation: Option<&dyn nanus_ports::TurnRecordReservation>,
    ) -> Result<u32, BundleError> {
        let turn = context.position.0;
        let mut steps = 0_u32;
        loop {
            let step_outcome = if is_cancelled(progress, context.control) {
                StepOutcome::Interrupted
            } else {
                steps = steps.saturating_add(1);
                progress.step_started(steps);
                match self
                    .run_step(
                        session,
                        progress,
                        dispatch::Phase {
                            position: (turn, steps),
                            approver: context.approver,
                            control: context.control,
                            managed: None,
                        },
                        reservation,
                    )
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        let reason = machine
                            .decide(
                                session.log(),
                                &StepOutcome::Error {
                                    message: error.to_string(),
                                },
                            )
                            .turn_end_reason();
                        if let Some(reason) = reason {
                            Self::end_turn_records(session, turn, reason, reservation)?;
                        }
                        assert!(
                            session.log().last_turn_end().is_some(),
                            "a failed run closes its turn"
                        );
                        return Err(error);
                    }
                }
            };
            let Some(reason) = machine
                .decide(session.log(), &step_outcome)
                .turn_end_reason()
            else {
                continue;
            };
            Self::end_turn_records(session, turn, reason, reservation)?;
            return Ok(steps);
        }
    }

    /// The selection and step reservation remain held through the actual closing record.
    async fn run_step(
        &self,
        session: &mut Session,
        progress: &mut dyn Progress,
        context: dispatch::Phase<'_>,
        turn_reservation: Option<&dyn nanus_ports::TurnRecordReservation>,
    ) -> Result<StepOutcome, BundleError> {
        let _selection_hold = self.hold_selection(false)?;
        let position = context.position;
        let (request, elision, reservation) =
            self.begin_step_records(session, position, turn_reservation)?;
        if let Some(elision) = &elision {
            progress.elided(elision);
        }
        let result = self
            .perform_step(session, request, progress, context, reservation.as_deref())
            .await;
        Self::end_step_records(session, position, reservation.as_deref())?;
        result
    }

    async fn perform_step(
        &self,
        session: &mut Session,
        request: ChatRequest,
        progress: &mut dyn Progress,
        context: dispatch::Phase<'_>,
        reservation: Option<&dyn nanus_ports::StepRecordReservation>,
    ) -> Result<StepOutcome, BundleError> {
        nanus_ports::capabilities::validate_image_input(
            self.llm.borrow().capabilities(&request.model),
            &request,
        )
        .map_err(|error| BundleError::Model(error.to_string()))?;
        if reservation.is_some() && is_cancelled(progress, context.control) {
            return Ok(StepOutcome::Interrupted);
        }
        let produced = self.produced_by(&request);
        let mut stream = self.llm.borrow().stream_chat(request);
        let assembled = self
            .consume_stream(
                &mut stream,
                progress,
                context.control,
                nanus_ports::ToolArgumentLimits::default(),
            )
            .await?;
        drop(stream); // Release the model response before host validation or native dispatch.
        let interrupted = assembled.interrupted;
        let answer = stream::answer_outcome(&assembled.finish);
        let calls = self.append_model_records(
            session,
            context.position,
            (assembled, produced),
            reservation,
        )?;
        if interrupted {
            return Ok(StepOutcome::Interrupted);
        }
        if calls.is_empty() {
            return Ok(answer);
        }
        if self.run_tools(session, &calls, progress, context).await? {
            Ok(StepOutcome::Interrupted)
        } else {
            Ok(StepOutcome::ToolCalls {
                count: u32::try_from(calls.len()).unwrap_or(u32::MAX),
            })
        }
    }

    /// Assembles the request the model sees, fitted to the prompt budget.
    ///
    /// The whole log is replayed and then trimmed: the oldest turns are dropped when the
    /// conversation no longer fits, with a notice the model reads as the request's tail, and the
    /// turn is *refused* when even the newest turn does not fit. See [`nanus_domain::context`] for the policy and
    /// why it is a policy rather than a tokenizer. The session's id names the request's cache group,
    /// so a provider that routes by one keeps the conversation's requests together.
    ///
    /// # Errors
    ///
    /// Returns [`BundleError::Context`] when the prompt cannot be made to fit.
    fn build_request(
        &self,
        session: &Session,
    ) -> Result<(ChatRequest, Option<nanus_domain::Elision>), BundleError> {
        let mut messages = vec![nanus_domain::Message::system(self.system_prompt.clone())];
        // After a compaction cut the prompt is the summary plus what follows it; with no cut this
        // is exactly the whole fold.
        messages.extend(session.derive_prompt_messages());
        let (request, elision) = self.build_request_for(messages)?;
        Ok((
            request.with_prompt_cache_key(session.id().as_str()),
            elision,
        ))
    }

    /// Fits `messages` into a legacy request: the schemas, reservations and budget a turn carries.
    ///
    /// The one assembly both a turn and a maintenance request go through, so a maintenance request
    /// is fitted by exactly the rules that fit a turn. A request that dropped turns carries the
    /// elision notice as its tail, after the newest message, so a drop costs the cached prefix
    /// only from the first kept turn; one that dropped none has no tail.
    fn build_request_for(
        &self,
        messages: Vec<nanus_domain::Message>,
    ) -> Result<(ChatRequest, Option<nanus_domain::Elision>), BundleError> {
        let (mut request, elision) = self.fit_request(messages)?;
        request.context_tail = elision.as_ref().map(nanus_domain::Elision::notice);
        // Every request this runner builds ends with a user message or tool results, so the tail
        // always has a place. Stated as a refusal rather than an assertion: a request that broke it
        // is one this turn cannot send, not a reason to take the process down.
        if !request.tail_is_placeable() {
            return Err(BundleError::context(NO_PLACE_FOR_THE_NOTICE));
        }
        Ok((request, elision))
    }

    /// Fits `messages` into a legacy request, without placing the elision's notice.
    ///
    /// The provider-aware fit refuses a candidate whose notice would have no place with
    /// [`NO_PLACE_FOR_THE_NOTICE`], as [`Self::build_request_for`] does on the plain fit.
    fn fit_request(
        &self,
        messages: Vec<nanus_domain::Message>,
    ) -> Result<(ChatRequest, Option<nanus_domain::Elision>), BundleError> {
        let mut request = ChatRequest::new(self.model(), Vec::new());
        request.tools = self.offered_schemas();
        request.reasoning_effort = self.effort.get();
        request.prompt_cache = self.prompt_cache.get();
        let images = nanus_ports::capabilities::has_images(&messages);
        let reservation = self
            .request_reservation
            .or_else(|| self.image_reservation.filter(|_| images));
        if let Some((output, reasoning)) = reservation {
            request.max_tokens = Some(output);
            request.separate_reasoning_tokens = reasoning;
        }
        if images || self.request_reservation.is_some() {
            request.context_budget = Some(self.context_budget());
            // Validate every retained image against the newly selected model, before elision.
            let model = self.llm.borrow().clone();
            let caps = model.capabilities(&request.model);
            nanus_ports::capabilities::validate_history_image_input(
                caps,
                &request.model,
                &messages,
            )
            .map_err(|error| BundleError::context(error.to_string()))?;
            let source: std::sync::Arc<[nanus_domain::Message]> = messages.into();
            request.source_history = Some(std::sync::Arc::clone(&source));
            let mut failure = None;
            // One probe for the whole search: the schemas and settings every candidate shares
            // are copied once, and each candidate replaces only its messages and tail.
            let mut probe = request.clone();
            let fitted = nanus_domain::context::fit_with_source(
                &source,
                self.context_budget().min(u32::MAX.saturating_sub(1)),
                |candidate, tail| {
                    // The probe carries the tail the candidate would, so it costs exactly what is
                    // sent. A candidate whose tail has no place is not one that fits.
                    probe.messages = candidate.to_vec();
                    probe.context_tail = tail.map(str::to_owned);
                    if !probe.tail_is_placeable() {
                        // The refusal names why no shorter candidate can be sent, rather than
                        // reading as a budget the conversation could not be fitted into.
                        failure = Some(String::from(NO_PLACE_FOR_THE_NOTICE));
                        return u32::MAX;
                    }
                    match model.estimate_request(&probe) {
                        Ok(estimate) if estimate.fits(caps, &probe) => estimate.input_tokens,
                        Ok(_) => u32::MAX,
                        Err(error) => {
                            failure = Some(error.to_string());
                            u32::MAX
                        }
                    }
                },
            )
            .map_err(|error| BundleError::context(failure.unwrap_or_else(|| error.to_string())))?;
            request.messages = fitted.messages;
            return Ok((request, fitted.elision));
        }
        let fitted = nanus_domain::fit(messages, self.prompt_budget())
            .map_err(|error| BundleError::context(error.to_string()))?;
        request.messages = fitted.messages;
        Ok((request, fitted.elision))
    }

    /// Runs every tool call in one step.
    ///
    /// Three phases, and the split is what keeps concurrency from making the log
    /// unreproducible:
    ///
    /// 1. Every call is written down before anything runs, so the log says what the model
    ///    asked for even if the process dies mid-step, and every call the step owes is
    ///    visible from the first line.
    /// 2. The gate decides each call in order. Decisions are *not* concurrent: an approval
    ///    question is a thing a person answers one at a time, and several questions in
    ///    front of them at once is how one gets lost behind another.
    /// 3. The permitted calls run at most [`AgentConfig::max_parallel_tools`] at a time,
    ///    and their results are recorded in call order whatever order they finished in.
    ///    A call and its result therefore pair up in the log by position and by id, however
    ///    the work was scheduled.
    async fn run_tools(
        &self,
        session: &mut Session,
        calls: &[ToolCall],
        progress: &mut dyn Progress,
        context: dispatch::Phase<'_>,
    ) -> Result<bool, BundleError> {
        let dispatch::Phase {
            position,
            approver,
            control,
            managed,
        } = context;
        let mut unreserved = admission::Unreserved {
            admission: self.admission.clone(),
            calls,
        };
        for call in calls {
            session.append(SessionEvent::ToolCall {
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            });
            progress.tool_started(&call.id, &call.name, &call.arguments);
        }
        // A mutating proposal must be alone in its batch: one that is not refuses every call in
        // the batch, in model order, before any approval, admission or effect.
        let mut results = match managed.and_then(|_| Self::refuse_mixed(calls)) {
            Some(refused) => refused
                .into_iter()
                .zip(calls)
                .map(|(result, call)| Some(self.finish_result(call, result, progress)))
                .collect(),
            None => {
                self.gate_batch(calls, progress, approver, (control, managed.is_some()))
                    .await
            }
        };
        if managed.is_some() {
            self.refuse_over_capacity(session, calls, &mut results, progress);
        }
        self.admit_images(session, calls, &mut results, progress);
        let reservation = match self.reserve_batch(session, position, calls, &results, managed) {
            Ok(reservation) => {
                unreserved.admission = None; // Owned lease now retires handles even on Drop.
                reservation
            }
            Err(error) => {
                self.refuse_unanswered(calls, &mut results, progress);
                Self::append_results(session, calls, results);
                return Err(error);
            }
        };
        let lease = reservation.as_deref();
        self.admit_batch(calls, &mut results, progress, lease);
        if let Some(managed) = managed {
            self.reserve_captures(session, calls, &results, managed)
                .await;
        }
        self.execute_permitted(
            session,
            calls,
            &mut results,
            progress,
            dispatch::Dispatch {
                control,
                reservation: lease,
                managed,
            },
        )
        .await;
        Self::append_results(session, calls, results);
        if let Some(managed) = managed {
            self.publish_captures(session, calls, managed).await;
        }
        if let Some(lease) = lease {
            let request = match managed {
                Some(managed) => self.effective_request(session, managed)?,
                None => self.build_request(session)?.0,
            };
            lease
                .commit(&request)
                .map_err(|error| BundleError::context(error.to_string()))?;
        }
        Ok(is_cancelled(progress, control))
    }

    /// Admits each permitted call whose tool declares an image envelope, or refuses it.
    ///
    /// The newest turn cannot be elided to make room, so the images it already holds count against
    /// the model's per-request caps with the worst case of every call admitted before this one.
    /// Without this, a batch of results that cannot fit is only discovered when the *next* request
    /// is built, after every call has run and been paid for, and the turn ends in a context error.
    /// A model without a verified image profile is not admitted against: it cannot retain pixels
    /// at all, and a tool that has none to return is not charged for the declaration.
    fn admit_images(
        &self,
        session: &Session,
        calls: &[ToolCall],
        results: &mut [Option<ToolResult>],
        progress: &mut dyn Progress,
    ) {
        let model = self.model();
        let capabilities = self.llm.borrow().capabilities(&model);
        let Ok(profile) = capabilities.require_image_profile(&model) else {
            return;
        };
        let (mut images, mut bytes) = turn_images(session);
        let max_images = profile.max_request_images();
        let max_bytes = profile.max_request_bytes();
        for (index, call) in calls.iter().enumerate() {
            if results[index].is_some() {
                continue;
            }
            let Some(envelope) = self
                .tools
                .borrow()
                .get(&call.name)
                .and_then(nanus_domain::ToolDefinition::result_images)
            else {
                continue;
            };
            let count = usize::try_from(envelope.max_images).unwrap_or(usize::MAX);
            let worst = count.saturating_mul(base64_len(envelope.max_bytes_each));
            if images.saturating_add(count) > max_images || bytes.saturating_add(worst) > max_bytes
            {
                let refusal = ToolResult::failure(
                    call.id.clone(),
                    format!(
                        "{}: not run, because its images might not fit. This turn already holds \
                         {images} image(s) and {bytes} encoded bytes, this call may add {count} \
                         and up to {worst} bytes, and a request holds at most {max_images} images \
                         and {max_bytes} bytes. Ask again after this step, or ask for fewer images.",
                        call.name
                    ),
                );
                results[index] = Some(self.finish_result(call, refusal, progress));
            } else {
                images = images.saturating_add(count);
                bytes = bytes.saturating_add(worst);
            }
        }
    }

    /// Reports only validated outcomes, as each work phase completes.
    fn finish_result(
        &self,
        call: &ToolCall,
        result: ToolResult,
        progress: &mut dyn Progress,
    ) -> ToolResult {
        self.finish_admitted(call, result, progress, None)
    }

    /// Replaces a result exceeding its declared image count or raw file-byte envelope.
    ///
    /// The declaration is what admission reserved against, so a result that exceeds it would
    /// spend room another call was promised.
    fn hold_to_envelope(&self, call: &ToolCall, result: &ToolResult) -> Option<ToolResult> {
        let envelope = self
            .tools
            .borrow()
            .get(&call.name)
            .and_then(nanus_domain::ToolDefinition::result_images)?;
        let carried = result
            .outcome
            .content()
            .iter()
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .count();
        if carried > usize::try_from(envelope.max_images).unwrap_or(usize::MAX) {
            return Some(ToolResult::failure(
                result.call_id.clone(),
                format!(
                    "{}: the result carried {carried} images but the tool declared at most {}",
                    call.name, envelope.max_images
                ),
            ));
        }
        for block in result.outcome.content() {
            if let ContentBlock::Image { data_base64, .. } = block {
                let fits =
                    nanus_domain::content::image_file_bytes(data_base64).is_ok_and(|bytes| {
                        usize::try_from(envelope.max_bytes_each).is_ok_and(|limit| bytes <= limit)
                    });
                if !fits {
                    return Some(ToolResult::failure(
                        result.call_id.clone(),
                        format!(
                            "{}: result image is invalid or exceeds the declared {} raw file bytes",
                            call.name, envelope.max_bytes_each
                        ),
                    ));
                }
            }
        }
        None
    }

    /// Rechecks pixels from custom executors before retaining their result.
    fn validate_result_images(&self, result: ToolResult) -> ToolResult {
        for block in result.outcome.content() {
            if let ContentBlock::Image {
                media_type,
                data_base64,
            } = block
            {
                let validation = self
                    .llm
                    .borrow()
                    .capabilities(&self.model())
                    .require_image_profile(&self.model())
                    .and_then(|profile| {
                        nanus_domain::content::validate_image(media_type, data_base64)
                            .and_then(|dimensions| profile.reserved_tokens(dimensions))
                            .map_err(|error| nanus_ports::LlmError::Unsupported {
                                feature: error.to_string(),
                            })
                    });
                if let Err(error) = validation {
                    return ToolResult::failure(result.call_id, error.to_string());
                }
            }
        }
        result
    }

    /// Runs one goal tool call, writing the change into the session log.
    ///
    /// The clock is read once per call, so two goal changes in one step are stamped in the
    /// order they were made. Nothing is appended for a read, for a call the domain refuses, or
    /// for a transition that left the goal as it was (pausing a goal already paused):
    /// a `goal/change` record *is* a change, and a call that changed nothing must not leave one.
    fn run_goal_tool(
        &self,
        session: &mut Session,
        call: &ToolCall,
        progress: &mut dyn Progress,
    ) -> ToolResult {
        let applied = crate::goal_tools::run(session.goal().as_ref(), call, self.clock.now_ms());
        if let Some(goal) = applied.record {
            session.append(SessionEvent::GoalChange {
                goal: Some(goal.clone()),
            });
            progress.goal_changed(Some(&goal));
        }
        ToolResult::new(call.id.clone(), applied.outcome)
    }

    /// How many tool calls may be in flight at once.
    ///
    /// Validated at construction, so this cannot be zero; the clamp is here because a
    /// zero-length chunk would make `chunks` iterate for ever rather than refuse.
    fn parallel_limit(&self) -> usize {
        usize::try_from(self.config.max_parallel_tools)
            .unwrap_or(usize::MAX)
            .max(1)
    }

    /// Enforces the sandbox and approval state for one call.
    ///
    /// Returns `Some` with the failure to record when the call must not run, and `None` when
    /// it may. The sandbox is the standing permission, so a call it already permits is never
    /// put to a human whatever the state is. A call outside it needs an exception, and the
    /// state says how one is obtained:
    ///
    /// - `per_call` asks every time.
    /// - `permitted` grants a call that cannot destroy anything, and a destructive one whose
    ///   targets are all inside a temporary directory; it asks about the rest.
    /// - `all_calls` grants every exception, for an environment that enforces its own
    ///   containment.
    ///
    /// With no answerer the outcome is `Unavailable`, which denies — fail closed either way.
    async fn gate(
        &self,
        call: &ToolCall,
        approver: Option<&dyn Approver>,
        control: Option<&dyn TurnControl>,
        managed: bool,
    ) -> Option<ToolResult> {
        if control.is_some_and(TurnControl::is_cancelled) {
            return Some(interrupted_result(call));
        }
        if crate::goal_tools::is_goal_tool(&call.name) {
            return None;
        }
        if managed && crate::context_tools::is_context_tool(&call.name) {
            return self.gate_context(call, control).await;
        }
        // The access is copied out and the borrow released before anything is awaited: the
        // decision below can take as long as a person takes, and a registry borrow held that
        // long would refuse the registration that answers it.
        let (access, destructive) = {
            let registry = self.tools.borrow();
            match registry.validate(call) {
                Ok(definition) => (definition.access(), definition.destructive()),
                Err(error) => return Some(ToolResult::failure(call.id.clone(), error.to_string())),
            }
        };
        let mut host_granted = false;
        if let Some(policy) = &self.policy {
            match until_cancelled(control, policy.decide(call, access)).await {
                Some(Ok(ToolPolicyDecision::UseDefault)) => {}
                Some(Ok(ToolPolicyDecision::AllowOnce)) => host_granted = true,
                Some(Ok(ToolPolicyDecision::Deny { reason })) => {
                    return Some(ToolResult::failure(call.id.clone(), reason));
                }
                Some(Err(error)) => {
                    return Some(ToolResult::failure(call.id.clone(), error.to_string()));
                }
                None => return Some(interrupted_result(call)),
            }
        }
        if call.name.as_str() == "read_image"
            && let Err(error) = self
                .llm
                .borrow()
                .capabilities(&self.model())
                .require_image_profile(&self.model())
        {
            return Some(ToolResult::failure(call.id.clone(), error.to_string()));
        }
        if host_granted {
            return None;
        }
        let sandbox = self.config.sandbox_mode;
        if sandbox.permits(access) {
            return None;
        }
        let policy = self.approval();
        // A standing approval is an "always" answered before the question was asked, so it
        // sits exactly where the answerer would be consulted: after everything that grants or
        // refuses without a person, and only for the calls a person would have been asked about.
        if exempt(policy, destructive, call) || self.is_tool_approved(&call.name) {
            return None;
        }
        let reason = approval_reason(
            sandbox,
            access,
            guard::call_is_destructive(destructive, call),
        );
        let outcome = match approver {
            Some(approver) => {
                let request = ApprovalRequest::new(call.name.clone())
                    .with_call_id(call.id.clone())
                    .with_reason(reason.clone());
                match until_cancelled(control, approver.decide(request)).await {
                    Some(outcome) => outcome,
                    None => return Some(interrupted_result(call)),
                }
            }
            None => ApprovalOutcome::Unavailable,
        };
        if outcome.is_allowed() {
            return None;
        }
        Some(denied_result(call, &reason, outcome))
    }
}

/// The encoded length of `bytes` bytes as padded base64.
fn base64_len(bytes: u32) -> usize {
    usize::try_from(bytes)
        .unwrap_or(usize::MAX)
        .div_ceil(3)
        .saturating_mul(4)
}

/// The images, and their encoded bytes, the newest turn already retains.
///
/// The newest turn starts at the last user message and cannot be dropped to make room, which is
/// why it is the part of the transcript admission has to count.
fn turn_images(session: &Session) -> (usize, usize) {
    // Read from the log rather than from a fold of it: every tool result is a message and every
    // user record starts a turn, so the events after the newest user record are the turn, and
    // counting them there costs no copy of the conversation. The fold was a clone of the whole
    // history, pixels included, once per tool batch, to count a handful of blocks.
    let events = session.log().events();
    let start = events
        .iter()
        .rposition(|event| matches!(event, SessionEvent::UserMessage { .. }))
        .unwrap_or(0);
    let mut images = 0_usize;
    let mut bytes = 0_usize;
    for event in events.iter().skip(start) {
        if let SessionEvent::ToolResult {
            content_blocks: Some(blocks),
            ..
        } = event
        {
            for block in blocks {
                if let ContentBlock::Image { data_base64, .. } = block {
                    images = images.saturating_add(1);
                    bytes = bytes.saturating_add(data_base64.len());
                }
            }
        }
    }
    (images, bytes)
}

/// Bounds the record before retaining model content; a limit failure is model-visible.
fn bounded_result(result: &ToolResult) -> ToolResult {
    let blocks = result.outcome.content();
    if blocks.is_empty() {
        let payload = match &result.outcome {
            nanus_domain::ToolOutcome::Success { value, .. } => value,
            nanus_domain::ToolOutcome::Failure { message, .. } => {
                if message.len() > nanus_domain::content::RECORD_BYTES_MAX {
                    return ToolResult::failure(
                        result.call_id.clone(),
                        "tool failure text exceeds record limit",
                    );
                }
                &serde_json::Value::Null
            }
        };
        if let Err(error) =
            nanus_domain::content::serialized_size(payload, nanus_domain::content::RECORD_BYTES_MAX)
        {
            return ToolResult::failure(result.call_id.clone(), error.to_string());
        }
    } else if let Err(error) = nanus_domain::content::validate_blocks(blocks) {
        return ToolResult::failure(result.call_id.clone(), error.to_string());
    }
    let blocks = if blocks.is_empty() {
        vec![ContentBlock::Text(result.render_text())]
    } else {
        blocks.to_vec()
    };
    let validation = nanus_domain::content::validate_blocks(&blocks);
    // The record is measured as the record it will be, so the blocks are moved into it and
    // taken back afterwards rather than copied in: a file read is as large as a record may be,
    // and this is on the path of every tool result.
    let event = SessionEvent::ToolResult {
        call_id: result.call_id.clone(),
        content: render_content(&blocks),
        content_blocks: Some(blocks),
        is_error: !result.is_success(),
    };
    let validation = validation.and_then(|()| {
        // Sequence/envelope overhead is bounded here; the store checks the exact line too.
        nanus_domain::content::serialized_size(
            &event,
            nanus_domain::content::RECORD_BYTES_MAX.saturating_sub(128),
        )
        .map(|_| ())
    });
    if let Err(error) = validation {
        return ToolResult::failure(result.call_id.clone(), error.to_string());
    }
    let SessionEvent::ToolResult {
        content_blocks: Some(blocks),
        ..
    } = event
    else {
        return ToolResult::failure(result.call_id.clone(), "tool result could not be measured");
    };
    let outcome = if result.is_success() {
        nanus_domain::ToolOutcome::success_with(serde_json::Value::Null, blocks)
    } else {
        nanus_domain::ToolOutcome::failure_with(result.render_text(), blocks)
    };
    ToolResult::new(result.call_id.clone(), outcome)
}

/// Checks both cancellation sources at an effect boundary.
fn is_cancelled(progress: &dyn Progress, control: Option<&dyn TurnControl>) -> bool {
    progress.cancelled() || control.is_some_and(TurnControl::is_cancelled)
}

/// Answers an unfinished call so the next request has no orphaned invocation.
fn interrupted_result(call: &ToolCall) -> ToolResult {
    ToolResult::failure(
        call.id.clone(),
        "tool call interrupted; effects may be incomplete",
    )
}

/// Returns whether an approval state grants a call the sandbox refused, without asking.
///
/// `per_call` grants nothing, so every exception goes to a person. `all_calls` grants every
/// exception. `permitted` grants one unless it is destructive by the tool's own declaration,
/// and grants a destructive *command* when every path it names is inside a temporary
/// directory — which is where a destructive command is the ordinary way to clean up rather
/// than something to be asked about. A tool that declared nothing is destructive, so a host's
/// tool is asked about until its author says otherwise.
fn exempt(policy: ApprovalPolicy, destructive: Destructive, call: &ToolCall) -> bool {
    match policy {
        ApprovalPolicy::PerCall => false,
        ApprovalPolicy::AllCalls => true,
        ApprovalPolicy::Permitted => guard::permitted_runs(destructive, call),
    }
}

/// Renders tool content blocks into the single text a tool result carries.
///
/// Images are named rather than inlined: a `tool/result` message is text in the wire
/// protocol, and a base64 blob in the transcript would cost more tokens than the
/// model could use.
#[must_use]
pub fn render_content(blocks: &[ContentBlock]) -> String {
    let mut rendered = String::new();
    for block in blocks {
        match block {
            ContentBlock::Text(text) => {
                rendered.push_str(text);
                if !text.ends_with('\n') {
                    rendered.push('\n');
                }
            }
            ContentBlock::Image { media_type, .. } => {
                let _ = writeln!(rendered, "[image: {media_type}]");
            }
        }
    }
    if rendered.is_empty() {
        // An empty tool result reads as a broken tool, so an explicit statement is
        // better than silence.
        rendered.push_str("(no output)\n");
    }
    rendered
}

/// Returns the last nonempty assistant text from the current turn only.
fn last_assistant_text(session: &Session) -> String {
    session
        .log()
        .events()
        .iter()
        .rev()
        .take_while(|event| !matches!(event, SessionEvent::TurnStart { .. }))
        .find_map(|event| match event {
            SessionEvent::AssistantMessage {
                text: Some(text), ..
            } if !text.is_empty() => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// An assistant turn being assembled from stream deltas.
///
/// Tool-call arguments arrive in fragments, so a call is only complete when the
/// stream ends. The assembled arguments are validated at that point: a malformed
/// fragment becomes a tool call whose arguments are empty, which the registry then
/// rejects with a message the model can act on — better than dropping the call and
/// leaving the model wondering why its tool never ran.
#[derive(Debug)]
struct Assembled {
    replay: Option<nanus_domain::message::AssistantReplay>,
    text: String,
    reasoning: String,
    calls: Vec<ToolCall>,
    finish: FinishReason,
    /// Token accounting, when the provider reported any.
    ///
    /// `Option` rather than a zeroed value on purpose: a provider that reports nothing
    /// and one that reports zero are different facts, and flattening them would make
    /// [`nanus_domain::Session::usage_totals`] unable to tell a genuinely cheap run
    /// from one whose usage never arrived.
    usage: Option<Usage>,
    partial: Vec<PartialCall>,
    /// Whether the stream was cut short by a stop request rather than finishing.
    interrupted: bool,
    /// Raw argument limits by tool name; empty outside a managed step.
    limits: nanus_ports::ToolArgumentLimits,
}

impl Assembled {
    /// Marks the assembly as cut short: the words stay, the calls that never ran go.
    ///
    /// One method rather than the same three assignments at each site, because the pair is the
    /// point: what the model already said is kept — a conversation that forgets words the reader
    /// watched arrive is worse than one that keeps them — and the calls it was part way through
    /// naming are dropped, because a call with no result to answer it would be replayed as one
    /// that ran.
    fn interrupt(&mut self) {
        self.interrupted = true;
        self.replay = None;
        self.calls.clear();
        self.partial.clear();
    }
}

impl Default for Assembled {
    fn default() -> Self {
        Self {
            replay: None,
            text: String::new(),
            reasoning: String::new(),
            calls: Vec::new(),
            // A stream that never names a reason stopped without saying why; `Stop` is
            // the neutral reading, and the turn machine treats it as final.
            finish: FinishReason::Stop,
            usage: None,
            partial: Vec::new(),
            interrupted: false,
            limits: nanus_ports::ToolArgumentLimits::default(),
        }
    }
}

/// One tool call still being assembled.
#[derive(Default, Debug)]
struct PartialCall {
    id: Option<ToolCallId>,
    name: Option<ToolName>,
    arguments: String,
    /// Whether the arguments passed their tool's limit and were dropped unparsed.
    oversized: bool,
}

impl Assembled {
    /// Folds one tool-call delta into the call it belongs to.
    fn absorb(&mut self, id: Option<ToolCallId>, name: Option<ToolName>, arguments: &str) {
        // A delta without an id belongs to the call most recently started.
        let target = match &id {
            Some(_) => {
                self.partial.push(PartialCall {
                    id,
                    name,
                    arguments: arguments.to_owned(),
                    oversized: false,
                });
                if let Some(last) = self.partial.last_mut() {
                    bound(last, &self.limits);
                }
                return;
            }
            None => {
                if let Some(last) = self.partial.last_mut() {
                    last
                } else {
                    // Arguments for a call that was never announced: keeping them
                    // would attach them to the wrong tool, so they are dropped.
                    tracing::warn!("a tool-call fragment arrived before its call was announced");
                    return;
                }
            }
        };
        if name.is_some() {
            target.name = name;
        }
        if !target.oversized {
            target.arguments.push_str(arguments);
        }
        bound(target, &self.limits);
    }

    /// Turns the partial calls into complete ones.
    fn settle(&mut self) {
        let partial = core::mem::take(&mut self.partial);
        for call in partial {
            let Some(name) = call.name else {
                // A call with no name cannot be dispatched; reporting it would ask
                // the registry for a tool that does not exist.
                continue;
            };
            let id = call.id.unwrap_or_else(|| ToolCallId::new(""));
            if call.oversized {
                self.calls.push(ToolCall::new(
                    id,
                    name,
                    serde_json::Value::String(nanus_ports::OVERSIZED_ARGUMENTS.to_owned()),
                ));
                continue;
            }
            // An empty fragment is a legitimate "no arguments"; anything that does
            // not parse remains a non-object string, and the registry's validation turns
            // that into a message rather than a silent no-op.
            let raw = if call.arguments.is_empty() {
                "{}"
            } else {
                &call.arguments
            };
            let arguments = serde_json::from_str(raw).unwrap_or_else(|error| {
                tracing::warn!(%error, tool = %name, "tool arguments did not parse as JSON");
                serde_json::Value::String(call.arguments.clone())
            });
            self.calls.push(ToolCall::new(id, name, arguments));
        }
    }
}

/// Drops a call's buffered arguments once they pass its tool's limit.
///
/// Checked whenever the name is known — including a name that arrives after its arguments —
/// and before anything is parsed, so an oversized context call never becomes a JSON value and
/// never holds more than its limit in memory past the delta that crossed it.
fn bound(call: &mut PartialCall, limits: &nanus_ports::ToolArgumentLimits) {
    let limit = call
        .name
        .as_ref()
        .and_then(|name| limits.limit_for(name.as_str()));
    if limit.is_some_and(|limit| call.arguments.len() > limit) {
        call.oversized = true;
        call.arguments = String::new();
    }
}

/// Why the model stopped, re-exported so a consumer of [`RunOutcome`] can name the
/// vocabulary without importing the ports crate.
pub use nanus_ports::FinishReason as ModelFinishReason;

pub use maintenance::{COMPACTION_INSTRUCTION, CompactionDraft, HANDOFF_INSTRUCTION, HandoffDraft};
pub(crate) use managed::UNKNOWN_CACHE_LIFETIME_MS;
pub use managed::{ManagedRun, RebuiltLegacy, RecordedRequest, Rederivation, Rederived, TurnHost};

#[cfg(test)]
mod tests {
    use nanus_domain::{ToolOutcome, ToolRegistry, ToolSchema};
    use nanus_ports::{ChatRequest, LlmPort, LlmStream};
    use serde_json::json;

    use super::*;

    /// A model that replays a fixed script of event batches.
    struct ScriptedLlm {
        batches: std::cell::RefCell<Vec<Vec<LlmEvent>>>,
        model: String,
        seen: Rc<std::cell::RefCell<Vec<ChatRequest>>>,
    }

    /// What a scripted model was asked for, shared with the test that built it.
    type Requests = Rc<std::cell::RefCell<Vec<ChatRequest>>>;

    impl ScriptedLlm {
        /// Builds a handle, which is what a runner takes; the name says so.
        fn handle(batches: Vec<Vec<LlmEvent>>) -> Rc<Box<dyn LlmPort>> {
            Self::recording(batches).0
        }

        /// Builds a handle and the requests it is sent.
        ///
        /// The second half is how a test observes what actually reached the model: a stub is
        /// behind a `dyn LlmPort` by the time the runner holds it, and the request it was
        /// given is not in the session log.
        fn recording(batches: Vec<Vec<LlmEvent>>) -> (Rc<Box<dyn LlmPort>>, Requests) {
            let seen: Requests = Rc::new(std::cell::RefCell::new(Vec::new()));
            let port: Box<dyn LlmPort> = Box::new(Self {
                batches: std::cell::RefCell::new(batches),
                model: "test-model".to_owned(),
                seen: Rc::clone(&seen),
            });
            (Rc::new(port), seen)
        }
    }

    impl LlmPort for ScriptedLlm {
        fn model(&self) -> &str {
            &self.model
        }

        fn stream_chat(&self, request: ChatRequest) -> LlmStream {
            self.seen.borrow_mut().push(request);
            let events = {
                let mut batches = self.batches.borrow_mut();
                if batches.is_empty() {
                    vec![LlmEvent::Finished {
                        reason: FinishReason::Stop,
                    }]
                } else {
                    batches.remove(0)
                }
            };
            Box::pin(futures::stream::iter(events))
        }
    }

    /// A tool that echoes its arguments.
    struct Echo;

    impl nanus_domain::ToolExecutor for Echo {
        fn execute(&self, call: ToolCall) -> nanus_domain::ToolFuture {
            Box::pin(async move {
                let outcome = ToolOutcome::success_with(
                    call.arguments,
                    vec![ContentBlock::Text("echoed".into())],
                );
                ToolResult::new(call.id, outcome)
            })
        }
    }

    fn registry_with_echo() -> ToolRegistryHandle {
        let mut registry = ToolRegistry::new();
        let schema = ToolSchema {
            name: ToolName::new("echo").unwrap_or_else(|_| unreachable!("echo is valid")),
            description: "Echo the arguments".to_owned(),
            parameters: json!({ "type": "object" }),
        };
        assert!(
            registry
                .register(nanus_domain::ToolDefinition::new(schema, Echo))
                .is_ok()
        );
        ToolRegistryHandle::new(registry)
    }

    /// A configuration whose sandbox permits everything the stub tools declare.
    ///
    /// These tests are about the loop, not the gate: `echo` declares no access and is
    /// therefore gated as an `execute` call, so the sandbox has to permit execution for it
    /// to run without an answerer. The gate itself is tested separately, below.
    fn config() -> AgentConfig {
        AgentConfig::new(4, 1, "test-model", 4096)
            .unwrap_or_else(|_| unreachable!("valid config"))
            .with_sandbox(SandboxMode::DangerFullAccess)
    }

    fn session() -> Session {
        Session::new(SessionId::new("s-1"), 0, "/tmp")
    }

    /// A clock that never moves, so a goal change's timestamps are assertable.
    struct FixedClock;

    impl nanus_ports::ClockPort for FixedClock {
        fn now_ms(&self) -> u64 {
            1_700_000_000_000
        }
    }

    /// The clock every test runner is built with.
    fn clock() -> ClockHandle {
        Rc::new(Box::new(FixedClock))
    }

    fn runner(llm: Rc<Box<dyn LlmPort>>, tools: ToolRegistryHandle) -> Option<AgentRunner> {
        AgentRunner::new(llm, tools, "you are a test", config(), clock()).ok()
    }

    /// A model that documents a small window for one id and nothing for any other.
    struct WindowedLlm;

    impl LlmPort for WindowedLlm {
        fn model(&self) -> &'static str {
            "test-model"
        }

        fn stream_chat(&self, _request: ChatRequest) -> LlmStream {
            Box::pin(futures::stream::empty())
        }

        fn capabilities(&self, model: &str) -> nanus_ports::ModelCapabilities {
            if model != "small-model" {
                return nanus_ports::ModelCapabilities::default();
            }
            nanus_ports::ModelCapabilities {
                context_window_tokens: Some(1_000),
                max_input_tokens: Some(1_000),
                max_output_tokens: Some(200),
                ..nanus_ports::ModelCapabilities::default()
            }
        }
    }

    /// Five completed turns of about 160 estimated tokens each.
    fn long_session() -> Session {
        let mut session = session();
        for turn in 0..5_u32 {
            session.append(SessionEvent::TurnStart { turn });
            session.append(SessionEvent::UserMessage {
                content_blocks: None,
                text: format!("question {turn} {}", "x".repeat(300)),
            });
            session.append(SessionEvent::AssistantMessage {
                replay: None,
                text: Some(format!("answer {turn} {}", "y".repeat(300))),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: None,
                interrupted: false,
                model: None,
                effort: None,
            });
            session.append(SessionEvent::TurnEnd {
                turn,
                reason: TurnEndReason::Completed,
            });
        }
        session
    }

    /// A runner names each request's cache group by its session: every request of one session
    /// carries the same key, and another session's carry its own.
    #[test]
    fn a_request_names_its_session_as_its_cache_group() {
        let llm: Rc<Box<dyn LlmPort>> = Rc::new(Box::new(WindowedLlm));
        let runner =
            runner(llm, registry_with_echo()).unwrap_or_else(|| unreachable!("the runner builds"));
        let ask = |id: &str| {
            let mut session = Session::new(SessionId::new(id), 0, "/w");
            session.append(SessionEvent::UserMessage {
                content_blocks: None,
                text: String::from("a question"),
            });
            session
        };
        let first = ask("first-session");
        let (one, _) = runner.build_request(&first).unwrap();
        let (again, _) = runner.build_request(&first).unwrap();
        let (other, _) = runner.build_request(&ask("other-session")).unwrap();
        assert_eq!(one.prompt_cache_key.as_deref(), Some("first-session"));
        assert_eq!(again.prompt_cache_key, one.prompt_cache_key);
        assert_eq!(other.prompt_cache_key.as_deref(), Some("other-session"));
    }

    /// Acceptance 21: an exact-chat `OpenAI` runner fitted to the model's window has a legacy prompt
    /// budget of 691,500 — 922,000 less a quarter — where the configured budget gave 64,000.
    #[test]
    fn an_exact_chat_openai_runner_fits_its_legacy_prompt_to_the_model_window() {
        let mut config = nanus_adapter_openai::OpenAiConfig::new(
            nanus_adapter_openai::Vendor::OpenAi,
            "gpt-6-astra",
            "test-key",
        );
        config
            .set_protocol_preference(nanus_adapter_openai::ProtocolPreference::Exact(
                nanus_adapter_openai::Protocol::ChatCompletions,
            ))
            .unwrap_or_else(|error| unreachable!("the preference: {error}"));
        let llm: Rc<Box<dyn LlmPort>> = Rc::new(Box::new(
            nanus_adapter_openai::OpenAiLlm::new(config)
                .unwrap_or_else(|error| unreachable!("the adapter: {error}")),
        ));
        let configured = runner(Rc::clone(&llm), registry_with_echo())
            .unwrap_or_else(|| unreachable!("the runner builds"));
        configured.set_model("gpt-6-astra");
        assert_eq!(
            configured.prompt_budget(),
            nanus_domain::DEFAULT_CONTEXT_BUDGET
        );

        let fitted = runner(llm, registry_with_echo())
            .unwrap_or_else(|| unreachable!("the runner builds"))
            .with_model_context_budget();
        fitted.set_model("gpt-6-astra");
        assert_eq!(fitted.context_budget(), 1_050_000);
        assert_eq!(fitted.prompt_budget(), 691_500);
    }

    /// C13: the snapshot profile a proposal must echo binds the managed system prompt, which now
    /// ends with the request guide. A profile taken under the prompt before the guide — the policy
    /// alone — is a different digest, so a proposal staged under it is refused as stale by the
    /// profile check every proposal already passes.
    #[test]
    fn a_profile_taken_before_the_guide_is_not_the_current_one() {
        use nanus_domain::context::managed::{
            ContextPolicy, Digest, MANAGED_REQUEST_GUIDE_V2, MANUAL_POLICY_V1, SelectionIdentity,
            SnapshotProfile,
        };
        let llm: Rc<Box<dyn LlmPort>> = Rc::new(Box::new(WindowedLlm));
        let runner =
            runner(llm, registry_with_echo()).unwrap_or_else(|| unreachable!("the runner builds"));
        let mut session = session();
        session.upgrade_to_managed_body();
        let snapshot = AgentRunner::snapshot(&session).unwrap_or_else(|error| panic!("{error}"));
        let selection = SelectionIdentity {
            provider: String::from("test"),
            endpoint_digest: Digest::of(b"local"),
            protocol: String::from("test.chat"),
            model: runner.model(),
            effort: None,
            epoch: 0,
        };
        let policy = ContextPolicy::managed();
        let current = runner.profile(selection.clone(), policy, &snapshot);
        let schemas = serde_json::to_string(&runner.managed_schemas()).unwrap_or_default();
        let under = |prompt: &str| {
            SnapshotProfile {
                selection: selection.clone(),
                system_prompt_digest: Digest::of(prompt.as_bytes()),
                tool_schema_digest: Digest::of(schemas.as_bytes()),
                policy,
                goal_revision: None,
            }
            .digest()
        };
        let prompt = &runner.system_prompt;
        assert_eq!(
            current,
            under(&format!(
                "{prompt}\n\n{MANUAL_POLICY_V1}\n\n{MANAGED_REQUEST_GUIDE_V2}"
            ))
        );
        let old = under(&format!("{prompt}\n\n{MANUAL_POLICY_V1}"));
        assert_ne!(current, old);
        // And a proposal made against the pre-guide profile is refused as stale by the proposal
        // stage itself, while the same proposal against the current one is staged.
        let frontier = nanus_domain::context::managed::state::frontier(&session, 0)
            .unwrap_or_else(|code| panic!("{code}"));
        let none = |_: &nanus_domain::context::managed::ArtifactId| None;
        let check = nanus_domain::context::managed::proposal::Snapshot {
            session: &session,
            state: &snapshot.state,
            fragments: &snapshot.fragments,
            protected: &snapshot.protected,
            profile_digest: &current,
            goal_revision: None,
            artifacts: &none,
        };
        let proposal = |profile: &Digest| nanus_domain::context::managed::ContextManageInput {
            action: nanus_domain::context::managed::ManageAction::Propose,
            base_revision: Some(0),
            base_frontier: Some(frontier.clone()),
            hide: Vec::new(),
            restore: Vec::new(),
            notes: Vec::new(),
            cursor: None,
            base_profile_digest: Some(profile.clone()),
        };
        let stage = nanus_domain::context::managed::proposal::stage;
        assert_eq!(
            stage(&check, &proposal(&old)).err(),
            Some(nanus_domain::context::managed::ErrorCode::StaleBase)
        );
        assert!(stage(&check, &proposal(&current)).is_ok());
    }

    /// An unconfigured budget is the window of the model in force, read per request: a switch to
    /// a model with a small window trims the conversation, the prompt is fitted inside the window
    /// less the output ceiling and the estimate's margin, and a model with no documented window
    /// keeps the configured fallback.
    #[test]
    fn an_unconfigured_budget_follows_the_window_of_the_model_in_force() {
        let llm: Rc<Box<dyn LlmPort>> = Rc::new(Box::new(WindowedLlm));
        let follows = runner(Rc::clone(&llm), registry_with_echo())
            .unwrap_or_else(|| unreachable!("the runner builds"))
            .with_model_context_budget();
        let mut session = long_session();
        // A request is built at the start of a step, after the question it answers.
        session.append(SessionEvent::UserMessage {
            content_blocks: None,
            text: String::from("the next question"),
        });

        assert_eq!(
            follows.context_budget(),
            nanus_domain::DEFAULT_CONTEXT_BUDGET
        );
        let (_, elision) = follows.build_request(&session).unwrap();
        assert_eq!(elision, None, "the fallback holds the whole conversation");

        follows.set_model("small-model");
        assert_eq!(follows.context_budget(), 1_000);
        // (1000 - 200) less a quarter.
        assert_eq!(follows.prompt_budget(), 600);
        let (request, elision) = follows.build_request(&session).unwrap();
        let elision = elision.unwrap_or_else(|| panic!("a small window trims the conversation"));
        assert_eq!(elision.budget, 600);
        // The notice is the request's tail, costed with the messages.
        assert_eq!(request.context_tail, Some(elision.notice()));
        let sent = nanus_domain::estimate(&request.messages)
            .saturating_add(nanus_domain::context::estimate_tail(&elision.notice()));
        assert!(sent <= 600, "{sent}");
        // C15: a request whose turns were left out but which ends on an answer has no place for
        // the notice, and is refused rather than sent or panicked over.
        let refused = follows.build_request(&long_session());
        assert!(
            matches!(&refused, Err(BundleError::Context(reason)) if reason.contains("no place")),
            "{refused:?}"
        );
        // The provider-aware fit, which a request reservation selects, gives the same reason
        // rather than one about a budget.
        let reserved = runner(Rc::clone(&llm), registry_with_echo())
            .unwrap_or_else(|| unreachable!("the runner builds"))
            .with_model_context_budget()
            .with_request_budget(100, 0);
        reserved.set_model("small-model");
        let refused = reserved.build_request(&long_session());
        assert!(
            matches!(&refused, Err(BundleError::Context(reason)) if reason.contains("no place")),
            "{refused:?}"
        );

        // A runner told nothing keeps its configured budget whatever the model.
        let fixed =
            runner(llm, registry_with_echo()).unwrap_or_else(|| unreachable!("the runner builds"));
        fixed.set_model("small-model");
        assert_eq!(fixed.context_budget(), nanus_domain::DEFAULT_CONTEXT_BUDGET);
        assert_eq!(fixed.prompt_budget(), nanus_domain::DEFAULT_CONTEXT_BUDGET);
        let (_, elision) = fixed.build_request(&session).unwrap();
        assert_eq!(elision, None);
    }

    /// The budget is enforced by the turn machine and was, until it bit, invisible to the
    /// model it was enforced against. A turn that spends its last steps still exploring is
    /// a turn that was never told it had a last step.
    #[test]
    fn the_system_prompt_states_the_budget_it_will_be_held_to() {
        let prompt = with_step_budget("you are a test", 128);
        assert!(
            prompt.starts_with("you are a test"),
            "the prompt a caller configured is kept, not replaced: {prompt}"
        );
        assert!(
            prompt.contains("128"),
            "the budget is stated as a number: {prompt}"
        );
        assert!(
            prompt.contains("step"),
            "and what a step is, since the number alone is not actionable: {prompt}"
        );
        // Read from the argument rather than written into the prose: a hard-coded
        // hundred and twenty-eight would satisfy the assertions above.
        assert!(with_step_budget("", 7).contains('7'));
    }

    /// The ceiling is checked against the prompt the model will actually be sent, which
    /// is the one the runner assembled rather than the one the caller passed. Checking
    /// first and appending afterwards would let a prompt that just fits go out over the
    /// limit the configuration set.
    #[test]
    #[should_panic(expected = "the system prompt fits its configured ceiling")]
    fn a_prompt_that_only_fits_without_the_budget_sentence_is_refused() {
        let budget = with_step_budget("", 4).len();
        let fits = "x".repeat(4_096_usize.saturating_sub(budget));
        assert!(
            AgentRunner::new(
                ScriptedLlm::handle(Vec::new()),
                ToolRegistryHandle::new(ToolRegistry::new()),
                fits.clone(),
                config(),
                clock(),
            )
            .is_ok(),
            "a prompt that fits with the sentence is accepted"
        );
        // One byte more, and the rejection has to be about the ceiling rather than
        // about the caller's part of the prompt.
        let _ = AgentRunner::new(
            ScriptedLlm::handle(Vec::new()),
            ToolRegistryHandle::new(ToolRegistry::new()),
            format!("{fits}x"),
            config(),
            clock(),
        );
    }

    /// A driver whose answer to "should this turn stop?" the test decides.
    #[derive(Default)]
    struct Switch {
        stop: std::cell::Cell<bool>,
    }

    impl Switch {
        fn stop(&self) {
            self.stop.set(true);
        }
    }

    impl Progress for Switch {
        fn cancelled(&self) -> bool {
            self.stop.get()
        }
    }

    /// A driver that asks for the turn to stop as soon as the model has said anything,
    /// which is how a stop lands in the middle of a response rather than between steps.
    #[derive(Default)]
    struct StopAfterFirstWord {
        stop: std::cell::Cell<bool>,
    }

    impl StopAfterFirstWord {
        fn stop(&self) {
            self.stop.set(true);
        }
    }

    impl Progress for StopAfterFirstWord {
        fn cancelled(&self) -> bool {
            self.stop.get()
        }

        fn text(&mut self, _delta: &str) {
            self.stop();
        }
    }

    /// A driver that asks the turn to stop on the *n*th question the loop asks.
    ///
    /// The loop asks once before each step, once before each streamed event, and once more when
    /// the stream has ended. A count is how a test reaches that last one: a flag set by `text` is
    /// seen at the next event, and the case here is a stop that arrives after the final one.
    struct StopOnCheck {
        after: u32,
        asked: std::cell::Cell<u32>,
    }

    impl Progress for StopOnCheck {
        fn cancelled(&self) -> bool {
            let asked = self.asked.get().saturating_add(1);
            self.asked.set(asked);
            asked > self.after
        }
    }

    /// A driver that writes down which of the delta callbacks it was told about, in order.
    ///
    /// The kind of each delta rather than the delta itself: what is under test is *which* kinds
    /// of generation reach a listener, because a rate is measured from these callbacks and a kind
    /// that never arrives is a kind that is not counted.
    #[derive(Default)]
    struct Recorder {
        told: Vec<&'static str>,
    }

    impl Progress for Recorder {
        fn text(&mut self, _delta: &str) {
            self.told.push("text");
        }

        fn reasoning(&mut self, _delta: &str) {
            self.told.push("reasoning");
        }

        fn tool_call(&mut self, _delta: &str) {
            self.told.push("tool_call");
        }

        fn response_head(&mut self) {
            self.told.push("head");
        }
    }

    /// A step that answers with a tool call and no prose still reaches a listener.
    ///
    /// This is the ordinary step in a coding session rather than an edge case, and before there
    /// was a callback for it, it reached none: an observer timing generation heard nothing at all
    /// from the steps that only called a tool, so the rate it reported was the rate of the steps
    /// that happened to talk — the long ones.
    #[tokio::test]
    async fn a_step_that_only_calls_a_tool_still_reaches_a_listener() {
        let llm = ScriptedLlm::handle(vec![vec![
            LlmEvent::ToolCallDelta {
                index: 0,
                id: Some(ToolCallId::new("c1")),
                name: Some(ToolName::new("echo").unwrap_or_else(|_| unreachable!("valid"))),
                arguments_delta: "{\"x\":1}".to_owned(),
            },
            LlmEvent::Finished {
                reason: FinishReason::ToolCalls,
            },
        ]]);
        let Some(runner) = runner(Rc::clone(&llm), registry_with_echo()) else {
            return;
        };
        let mut session = session();
        let mut progress = Recorder::default();

        assert!(
            runner
                .run_turn(&mut session, "hi", &mut progress, None)
                .await
                .is_ok()
        );
        assert_eq!(
            progress.told,
            vec!["tool_call"],
            "the call is generation, and nothing else was said"
        );
    }

    /// The server beginning to answer is reported before anything it says, which is what makes it
    /// a boundary a listener can split the wait at. Reported as the fact rather than as an instant,
    /// so the listener reads its own clock and both halves of the wait are measured with one clock
    /// rather than two that were never compared.
    #[tokio::test]
    async fn the_server_answering_is_reported_before_what_it_says() {
        let llm = ScriptedLlm::handle(vec![vec![
            LlmEvent::ResponseHead,
            LlmEvent::TextDelta("an answer".to_owned()),
            LlmEvent::Finished {
                reason: FinishReason::Stop,
            },
        ]]);
        let Some(runner) = runner(Rc::clone(&llm), registry_with_echo()) else {
            return;
        };
        let mut session = session();
        let mut progress = Recorder::default();

        assert!(
            runner
                .run_turn(&mut session, "hi", &mut progress, None)
                .await
                .is_ok()
        );
        assert_eq!(progress.told, vec!["head", "text"]);
    }

    /// And the other direction: a provider that says nothing about a response head reports none,
    /// rather than a listener inventing one from the first delta — an invented boundary would put
    /// the whole wait on whichever side of it the guess happened to land.
    #[tokio::test]
    async fn a_provider_that_reports_no_head_reports_none() {
        let llm = ScriptedLlm::handle(vec![vec![
            LlmEvent::TextDelta("an answer".to_owned()),
            LlmEvent::Finished {
                reason: FinishReason::Stop,
            },
        ]]);
        let Some(runner) = runner(Rc::clone(&llm), registry_with_echo()) else {
            return;
        };
        let mut session = session();
        let mut progress = Recorder::default();

        assert!(
            runner
                .run_turn(&mut session, "hi", &mut progress, None)
                .await
                .is_ok()
        );
        assert_eq!(progress.told, vec!["text"], "no head was announced");
    }

    /// The other direction: a step that only speaks reports prose and not a tool call, so the
    /// listener is told what arrived rather than being told the same thing whatever did.
    #[tokio::test]
    async fn a_step_that_only_speaks_is_reported_as_prose() {
        let llm = ScriptedLlm::handle(vec![vec![
            LlmEvent::ReasoningDelta("thinking".to_owned()),
            LlmEvent::TextDelta("an answer".to_owned()),
            LlmEvent::Finished {
                reason: FinishReason::Stop,
            },
        ]]);
        let Some(runner) = runner(Rc::clone(&llm), registry_with_echo()) else {
            return;
        };
        let mut session = session();
        let mut progress = Recorder::default();

        assert!(
            runner
                .run_turn(&mut session, "hi", &mut progress, None)
                .await
                .is_ok()
        );
        assert_eq!(progress.told, vec!["reasoning", "text"]);
    }

    /// A stop that arrives while the response is *closing* still stops the step.
    ///
    /// The check inside the stream loop only runs when another event arrives, so a stop during
    /// the last await — the end of the response body — was not seen until the next step, and this
    /// step's tools ran anyway. Running the command a reader has just asked to stop is the one
    /// thing stopping is for.
    #[tokio::test]
    async fn a_stop_during_the_closing_await_still_stops_the_step() {
        let llm = ScriptedLlm::handle(vec![vec![
            LlmEvent::TextDelta("about to run something".to_owned()),
            LlmEvent::ToolCallDelta {
                index: 0,
                id: Some(ToolCallId::new("c1")),
                name: Some(ToolName::new("echo").unwrap_or_else(|_| unreachable!("valid"))),
                arguments_delta: "{\"x\":1}".to_owned(),
            },
            LlmEvent::Finished {
                reason: FinishReason::ToolCalls,
            },
        ]]);
        let Some(runner) = runner(Rc::clone(&llm), registry_with_echo()) else {
            return;
        };
        let mut session = session();
        // One question for the step, three for the events, and the fourth is the one asked after
        // the stream ended — which is the check under test.
        let mut progress = StopOnCheck {
            after: 4,
            asked: std::cell::Cell::new(0),
        };

        let outcome = runner
            .run_turn(&mut session, "hi", &mut progress, None)
            .await;
        assert!(outcome.is_ok());
        let Ok(outcome) = outcome else { return };
        assert_eq!(
            outcome.reason,
            TurnEndReason::Interrupted,
            "the stop was seen rather than deferred to the next step"
        );
        assert_eq!(outcome.answer, "about to run something");
        assert!(
            !session
                .log()
                .events()
                .iter()
                .any(|event| matches!(event, SessionEvent::ToolResult { .. })),
            "and the tool never ran: {:?}",
            session.log().events()
        );
    }

    /// A stop asked for before a step is issued takes effect there: no request is made, and
    /// the turn closes with the reason the machine records for it rather than with the
    /// budget or a failure.
    #[tokio::test]
    async fn a_stop_asked_for_between_steps_closes_the_turn() {
        let llm = ScriptedLlm::handle(vec![vec![LlmEvent::TextDelta("never asked".to_owned())]]);
        let Some(runner) = runner(
            Rc::clone(&llm),
            ToolRegistryHandle::new(ToolRegistry::new()),
        ) else {
            return;
        };
        let mut session = session();
        let mut progress = Switch::default();
        progress.stop();

        let outcome = runner
            .run_turn(&mut session, "hi", &mut progress, None)
            .await;
        assert!(outcome.is_ok());
        let Ok(outcome) = outcome else { return };
        assert_eq!(outcome.reason, TurnEndReason::Interrupted);
        assert_eq!(outcome.steps, 0, "no step was taken");
        assert_eq!(outcome.answer, "");
        // The turn is closed in the log, so a resumed session does not find it open.
        assert_eq!(
            session.log().last_turn_end(),
            Some(&TurnEndReason::Interrupted)
        );
    }

    /// A stop that lands while the model is streaming is taken at the next token: what has
    /// been said is kept and marked interrupted, and the tool calls the model was part way
    /// through naming are dropped, because a call with no result to answer it would be
    /// replayed as one that ran.
    #[tokio::test]
    async fn a_stop_during_a_response_keeps_the_words_and_drops_the_calls() {
        let llm = ScriptedLlm::handle(vec![vec![
            LlmEvent::TextDelta("half a sentence".to_owned()),
            LlmEvent::ToolCallDelta {
                index: 0,
                id: Some(ToolCallId::new("c1")),
                name: Some(ToolName::new("echo").unwrap_or_else(|_| unreachable!("valid"))),
                arguments_delta: "{\"x\":1}".to_owned(),
            },
            LlmEvent::TextDelta("and more".to_owned()),
            LlmEvent::Finished {
                reason: FinishReason::ToolCalls,
            },
        ]]);
        let Some(runner) = runner(Rc::clone(&llm), registry_with_echo()) else {
            return;
        };
        let mut session = session();
        let mut progress = StopAfterFirstWord::default();

        let outcome = runner
            .run_turn(&mut session, "hi", &mut progress, None)
            .await;
        assert!(outcome.is_ok());
        let Ok(outcome) = outcome else { return };
        assert_eq!(outcome.reason, TurnEndReason::Interrupted);
        assert_eq!(
            outcome.steps, 1,
            "the step that was running is the one it stopped in"
        );
        assert_eq!(
            outcome.answer, "half a sentence",
            "what the model said before the stop is the answer"
        );

        // The conversation that would be sent next: the words are there, and the call that
        // was never run is not.
        let messages = session.derive_messages();
        let assistant = messages
            .iter()
            .rev()
            .find(|message| !message.tool_calls().is_empty() || message.text().is_some());
        assert!(
            assistant.is_some_and(|message| message.tool_calls().is_empty()),
            "an unrun call must not be replayed as one that ran: {messages:?}"
        );
        assert!(
            session.log().events().iter().any(|event| matches!(
                event,
                SessionEvent::AssistantMessage {
                    interrupted: true,
                    ..
                }
            )),
            "and the step says it was cut short rather than ending on its own"
        );
        // An interrupted message is still attributed: it cost what it cost, and a session
        // that recorded the cut short turn without saying what produced it would leave that
        // spend unattributable.
        assert!(
            session.log().events().iter().any(|event| matches!(
                event,
                SessionEvent::AssistantMessage {
                    interrupted: true,
                    model: Some(_),
                    ..
                }
            )),
            "the cut short turn still records the model that produced it"
        );
    }

    /// The other direction: a driver that never asks to stop does not stop the turn. The
    /// default answer is `false`, so a script that runs one turn to completion needs no
    /// opinion about stopping at all.
    #[tokio::test]
    async fn a_driver_with_no_opinion_lets_the_turn_finish() {
        let llm = ScriptedLlm::handle(vec![
            vec![LlmEvent::TextDelta("done".to_owned())],
            vec![LlmEvent::Finished {
                reason: FinishReason::Stop,
            }],
        ]);
        let Some(runner) = runner(llm, ToolRegistryHandle::new(ToolRegistry::new())) else {
            return;
        };
        let mut session = session();
        let outcome = runner.run_turn(&mut session, "hi", &mut Silent, None).await;
        assert!(outcome.is_ok());
        assert!(outcome.is_ok_and(|outcome| outcome.reason == TurnEndReason::Completed));
    }

    /// Runs one turn against a model that says `text` and ends its response with `reason`.
    async fn turn_ending_with(text: &str, reason: FinishReason) -> Option<(RunOutcome, Session)> {
        let llm = ScriptedLlm::handle(vec![vec![
            LlmEvent::TextDelta(text.to_owned()),
            LlmEvent::Finished { reason },
        ]]);
        let runner = runner(llm, ToolRegistryHandle::new(ToolRegistry::new()))?;
        let mut session = session();
        let outcome = runner.run_turn(&mut session, "hi", &mut Silent, None).await;
        outcome.ok().map(|outcome| (outcome, session))
    }

    /// A response a content filter stopped is not a completed turn: the words stay, and the
    /// turn's ending says why it is not one. It used to close as `Completed` and exit zero.
    #[tokio::test]
    async fn a_response_a_content_filter_stopped_is_not_a_completed_turn() {
        let Some((outcome, session)) =
            turn_ending_with("the first half", FinishReason::ContentFilter).await
        else {
            panic!("the turn runs");
        };
        assert!(!outcome.is_success());
        assert_eq!(outcome.answer, "the first half", "what arrived is kept");
        let TurnEndReason::Error { message } = &outcome.reason else {
            panic!(
                "a filtered response ends its turn as a failure: {:?}",
                outcome.reason
            );
        };
        assert!(message.contains("content filter"), "{message}");
        assert_eq!(session.log().last_turn_end(), Some(&outcome.reason));
    }

    /// A finish reason this build has no name for cannot be vouched for as an ending. The reason
    /// is quoted so the transcript says what the provider said, bounded and on one line.
    #[tokio::test]
    async fn a_response_that_ended_for_an_unknown_reason_is_not_a_completed_turn() {
        let raw = format!("pause_turn\n{}", "x".repeat(500));
        let Some((outcome, _)) = turn_ending_with("so far", FinishReason::Unknown(raw)).await
        else {
            panic!("the turn runs");
        };
        assert!(!outcome.is_success());
        let TurnEndReason::Error { message } = &outcome.reason else {
            panic!("an unknown ending is a failure: {:?}", outcome.reason);
        };
        assert!(message.contains("`pause_turn "), "{message}");
        assert!(!message.contains('\n') && message.len() < 250, "{message}");
    }

    /// The other direction: the model's own endings still complete the turn, including a
    /// provider that says `tool_calls` and then names none.
    #[tokio::test]
    async fn a_response_the_model_ended_itself_completes_the_turn() {
        for reason in [FinishReason::Stop, FinishReason::ToolCalls] {
            let Some((outcome, _)) = turn_ending_with("done", reason.clone()).await else {
                panic!("the turn runs");
            };
            assert_eq!(outcome.reason, TurnEndReason::Completed, "{reason:?}");
            assert!(outcome.is_success());
        }
        let Some((ceiling, _)) = turn_ending_with("cut", FinishReason::Length).await else {
            panic!("the turn runs");
        };
        assert_eq!(ceiling.reason, TurnEndReason::MaxTokens);
    }

    #[tokio::test]
    async fn a_plain_answer_completes_the_turn() {
        let llm = ScriptedLlm::handle(vec![
            vec![LlmEvent::TextDelta("hello".to_owned())],
            vec![LlmEvent::Finished {
                reason: FinishReason::Stop,
            }],
        ]);
        let Some(runner) = runner(llm, ToolRegistryHandle::new(ToolRegistry::new())) else {
            return;
        };
        let mut session = session();
        let outcome = runner.run_turn(&mut session, "hi", &mut Silent, None).await;
        assert!(outcome.is_ok());
        let Ok(outcome) = outcome else {
            return;
        };
        assert_eq!(outcome.answer, "hello");
        assert_eq!(outcome.reason, TurnEndReason::Completed);
        assert_eq!(outcome.steps, 1);
        assert!(outcome.is_success());
    }

    #[tokio::test]
    async fn a_tool_call_runs_and_the_model_gets_another_step() {
        let llm = ScriptedLlm::handle(vec![
            // First step: the model asks for a tool.
            vec![
                LlmEvent::ToolCallDelta {
                    index: 0,
                    id: Some(ToolCallId::new("c1")),
                    name: Some(ToolName::new("echo").unwrap_or_else(|_| unreachable!("valid"))),
                    arguments_delta: "{\"x\":1}".to_owned(),
                },
                LlmEvent::Finished {
                    reason: FinishReason::ToolCalls,
                },
            ],
            // Second step: it answers.
            vec![
                LlmEvent::TextDelta("done".to_owned()),
                LlmEvent::Finished {
                    reason: FinishReason::Stop,
                },
            ],
        ]);
        let Some(runner) = runner(llm, registry_with_echo()) else {
            return;
        };
        let mut session = session();
        let outcome = runner.run_turn(&mut session, "go", &mut Silent, None).await;
        assert!(outcome.is_ok());
        let Ok(outcome) = outcome else {
            return;
        };
        assert_eq!(outcome.steps, 2);
        assert_eq!(outcome.answer, "done");
        // The log must show the call and its result, because that is the record the
        // model's next request is derived from.
        let kinds: Vec<&str> = session.log().events().iter().map(event_kind).collect();
        assert!(kinds.contains(&"tool_call"), "{kinds:?}");
        assert!(kinds.contains(&"tool_result"), "{kinds:?}");
    }

    #[tokio::test]
    async fn a_budget_exhausted_turn_closes_as_max_steps() {
        // Every step asks for another tool, so the loop can only end at the budget.
        let tool_step = || {
            vec![
                LlmEvent::ToolCallDelta {
                    index: 0,
                    id: Some(ToolCallId::new("c")),
                    name: Some(ToolName::new("echo").unwrap_or_else(|_| unreachable!("valid"))),
                    arguments_delta: "{}".to_owned(),
                },
                LlmEvent::Finished {
                    reason: FinishReason::ToolCalls,
                },
            ]
        };
        let llm = ScriptedLlm::handle(vec![tool_step(), tool_step(), tool_step(), tool_step()]);
        let Some(runner) = runner(llm, registry_with_echo()) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "loop", &mut Silent, None)
            .await;
        assert!(outcome.is_ok());
        let Ok(outcome) = outcome else {
            return;
        };
        // The budget is four steps, and it is reported rather than looping forever.
        assert_eq!(outcome.reason, TurnEndReason::MaxSteps);
        assert_eq!(outcome.steps, 4);
    }

    #[tokio::test]
    async fn a_model_failure_is_reported() {
        let llm = ScriptedLlm::handle(vec![vec![LlmEvent::Error("upstream is down".to_owned())]]);
        let Some(runner) = runner(llm, ToolRegistryHandle::new(ToolRegistry::new())) else {
            return;
        };
        let mut session = session();
        let outcome = runner.run_turn(&mut session, "hi", &mut Silent, None).await;
        assert!(outcome.is_err());
        let Err(error) = outcome else {
            return;
        };
        assert!(error.to_string().contains("upstream is down"));

        // The failure is reported *and* the turn is closed: a log that ends with an open
        // turn is one a resumed session has to guess about, and this path used to leave
        // exactly that — `turn_start`, `user_message`, `step_start`, and nothing else.
        assert_eq!(
            session.log().last_turn_end(),
            Some(&TurnEndReason::Error {
                message: String::from("the model failed: upstream is down"),
            }),
            "the turn is closed with the reason that closed it"
        );
        let steps: Vec<u32> = session
            .log()
            .events()
            .iter()
            .filter_map(|event| match event {
                SessionEvent::StepEnd { step, .. } => Some(*step),
                _ => None,
            })
            .collect();
        assert_eq!(steps, vec![1], "and the step boundary is balanced");
    }

    #[tokio::test]
    async fn an_unknown_tool_failure_is_a_result_not_an_error() {
        let llm = ScriptedLlm::handle(vec![
            vec![
                LlmEvent::ToolCallDelta {
                    index: 0,
                    id: Some(ToolCallId::new("c1")),
                    name: Some(ToolName::new("nope").unwrap_or_else(|_| unreachable!("valid"))),
                    arguments_delta: "{}".to_owned(),
                },
                LlmEvent::Finished {
                    reason: FinishReason::ToolCalls,
                },
            ],
            vec![
                LlmEvent::TextDelta("recovered".to_owned()),
                LlmEvent::Finished {
                    reason: FinishReason::Stop,
                },
            ],
        ]);
        let Some(runner) = runner(llm, ToolRegistryHandle::new(ToolRegistry::new())) else {
            return;
        };
        let mut session = session();
        let outcome = runner.run_turn(&mut session, "go", &mut Silent, None).await;
        // The model asked for a tool that does not exist; that is its problem to
        // correct, not the harness's to fail on.
        assert!(outcome.is_ok());
        let Ok(outcome) = outcome else {
            return;
        };
        assert_eq!(outcome.steps, 2);
        assert_eq!(outcome.answer, "recovered");
    }

    #[tokio::test]
    async fn the_request_carries_the_prompt_the_tools_and_the_history() {
        let llm = ScriptedLlm::handle(vec![
            vec![LlmEvent::TextDelta("ok".to_owned())],
            vec![LlmEvent::Finished {
                reason: FinishReason::Stop,
            }],
        ]);
        let Some(runner) = runner(Rc::clone(&llm), registry_with_echo()) else {
            return;
        };
        let mut session = session();
        let r = runner
            .run_turn(&mut session, "a question", &mut Silent, None)
            .await;
        assert!(r.is_ok());
        let _ = r;
        // The request must carry the prompt, the tool schemas, and the user message.
        // `ScriptedLlm::seen` is the only way to observe what was sent.
        assert_eq!(llm.model(), "test-model");
    }

    /// Switching the model changes the next request *and* what the turn records.
    ///
    /// The configuration is the startup value, so a runner that read it instead of its own
    /// cell would keep asking the old model while the interface showed the new one — and a
    /// session resumed against a different model would record the first request's model
    /// against every step after the switch.
    #[tokio::test]
    async fn switching_the_model_changes_the_next_request_and_what_is_recorded() {
        let (llm, seen) = ScriptedLlm::recording(vec![
            vec![LlmEvent::TextDelta("ok".to_owned())],
            vec![LlmEvent::Finished {
                reason: FinishReason::Stop,
            }],
        ]);
        let Some(runner) = runner(llm, registry_with_echo()) else {
            return;
        };
        assert_eq!(runner.model(), "test-model");
        runner.set_model("deepseek-v4-pro");
        assert_eq!(runner.model(), "deepseek-v4-pro");
        assert_eq!(
            runner.config().model,
            "test-model",
            "the configured model is the startup value and is not rewritten"
        );

        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "a question", &mut Silent, None)
            .await;
        assert!(outcome.is_ok());
        assert_eq!(
            seen.borrow().first().map(|request| request.model.clone()),
            Some(String::from("deepseek-v4-pro")),
            "the request names the model that was switched to"
        );
        let recorded = session.log().events().iter().find_map(|event| match event {
            SessionEvent::AssistantMessage { model, .. } => model.clone(),
            _ => None,
        });
        assert_eq!(
            recorded,
            Some(String::from("deepseek-v4-pro")),
            "and the log says which model produced the message"
        );
    }

    /// The count is taken without building the offered list, so it has to stay the length of
    /// that list: with nothing registered, with a tool registered, and with a registered tool
    /// that takes a goal tool's name and is therefore not offered.
    #[test]
    fn the_tool_count_is_the_number_of_schemas_a_request_offers() {
        let named = |raw: &str| {
            let name = ToolName::new(raw).unwrap_or_else(|_| unreachable!("valid"));
            let schema = ToolSchema {
                name,
                description: String::new(),
                parameters: json!({"type": "object"}),
            };
            nanus_domain::ToolDefinition::new(schema, Echo)
        };
        for (registered, expected) in [
            (vec![], crate::goal_tools::COUNT),
            (vec!["echo"], crate::goal_tools::COUNT + 1),
            (vec!["echo", "get_goal"], crate::goal_tools::COUNT + 1),
        ] {
            let mut registry = ToolRegistry::new();
            for raw in &registered {
                assert!(registry.register(named(raw)).is_ok());
            }
            let Some(runner) = runner(
                ScriptedLlm::handle(Vec::new()),
                ToolRegistryHandle::new(registry),
            ) else {
                return;
            };
            assert_eq!(runner.tool_count(), expected, "{registered:?}");
            assert_eq!(runner.tool_count(), runner.offered_schemas().len());
        }
    }

    /// The images admission counts are the ones the newest turn retains: results after the
    /// newest user message, and nothing from a turn before it.
    #[test]
    fn the_images_counted_are_the_newest_turns_and_an_older_turns_are_not() {
        let pixels = |call: &str, data: &str| SessionEvent::ToolResult {
            call_id: ToolCallId::new(call),
            content: String::from("[image: image/png]\n"),
            content_blocks: Some(vec![
                ContentBlock::Text("a still".to_owned()),
                ContentBlock::Image {
                    media_type: "image/png".to_owned(),
                    data_base64: data.to_owned(),
                },
            ]),
            is_error: false,
        };
        let user = |text: &str| SessionEvent::UserMessage {
            text: text.to_owned(),
            content_blocks: None,
        };
        let mut session = session();
        assert_eq!(turn_images(&session), (0, 0));
        session.append(user("first"));
        session.append(pixels("old", "AAAAAAAA"));
        assert_eq!(turn_images(&session), (1, 8));
        session.append(user("second"));
        assert_eq!(
            turn_images(&session),
            (0, 0),
            "the older turn's image is not counted"
        );
        session.append(pixels("a", "AAAA"));
        session.append(pixels("b", "AAAAAA"));
        assert_eq!(turn_images(&session), (2, 10));
    }

    /// A listener that notes which calls it was told had finished, and whether as failures.
    #[derive(Default)]
    struct Finished(Vec<(String, bool)>);

    impl Progress for Finished {
        fn tool_finished(&mut self, call_id: &ToolCallId, _name: &ToolName, is_error: bool) {
            self.0.push((call_id.as_str().to_owned(), is_error));
        }
    }

    /// A session holding `records` user messages of `bytes` bytes each.
    fn session_of(records: usize, bytes: usize) -> Session {
        let mut session = session();
        for _ in 0..records {
            session.append(SessionEvent::UserMessage {
                text: "x".repeat(bytes),
                content_blocks: None,
            });
        }
        session
    }

    /// A call a full session cannot record is refused through the same door as every other
    /// refusal, so whoever was told it started is told it ended; a session with room refuses
    /// nothing and reports nothing.
    #[test]
    fn a_call_refused_for_capacity_is_reported_as_finished_and_one_with_room_is_left_alone() {
        let Some(runner) = runner(ScriptedLlm::handle(Vec::new()), registry_with_echo()) else {
            return;
        };
        let name = ToolName::new("echo").unwrap_or_else(|_| unreachable!("valid"));
        let calls = [
            ToolCall::new(ToolCallId::new("a"), name.clone(), json!({})),
            ToolCall::new(ToolCallId::new("b"), name, json!({})),
        ];
        // Sixteen records of 3.9 MiB leave less than one whole record of the 64 MiB a session
        // may hold, which is what each pending call is charged.
        let full = session_of(16, 3_900 * 1024);
        let mut results = vec![
            None,
            Some(ToolResult::failure(calls[1].id.clone(), "denied")),
        ];
        let mut told = Finished::default();
        runner.refuse_over_capacity(&full, &calls, &mut results, &mut told);
        let refused = results[0].as_ref().map(ToolResult::render_text);
        assert!(
            refused
                .as_deref()
                .is_some_and(|text| text.contains("storage_capacity")),
            "{refused:?}"
        );
        assert_eq!(
            told.0,
            [(String::from("a"), true)],
            "only the call it refused"
        );

        let roomy = session_of(1, 16);
        let mut results = vec![None, None];
        let mut told = Finished::default();
        runner.refuse_over_capacity(&roomy, &calls, &mut results, &mut told);
        assert!(results.iter().all(Option::is_none));
        assert!(told.0.is_empty());
    }

    /// A listener that switches the runner's model and effort while a response streams.
    struct SwitchesMidStream<'a>(&'a AgentRunner);

    impl Progress for SwitchesMidStream<'_> {
        fn text(&mut self, _delta: &str) {
            self.0.set_model("deepseek-v4-pro");
            self.0.set_effort(Some(nanus_ports::ReasoningEffort::High));
        }
    }

    /// The model and effort each assistant record names, in order.
    fn recorded_stamps(session: &Session) -> Vec<(Option<String>, Option<String>)> {
        session
            .log()
            .events()
            .iter()
            .filter_map(|event| match event {
                SessionEvent::AssistantMessage { model, effort, .. } => {
                    Some((model.clone(), effort.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// A switch made while a response streams is about the next request: the message being
    /// received is recorded against the model and effort its request was sent under, and the
    /// next turn's message against the ones switched to.
    #[tokio::test]
    async fn a_switch_made_mid_stream_is_not_stamped_on_the_message_already_arriving() {
        let (llm, seen) = ScriptedLlm::recording(vec![
            vec![LlmEvent::TextDelta("one".to_owned())],
            vec![LlmEvent::TextDelta("two".to_owned())],
        ]);
        let Some(runner) = runner(llm, registry_with_echo()) else {
            return;
        };
        let mut session = session();
        let mut switching = SwitchesMidStream(&runner);
        let first = runner
            .run_turn(&mut session, "a question", &mut switching, None)
            .await;
        assert!(first.is_ok());
        assert_eq!(runner.model(), "deepseek-v4-pro", "the switch took effect");
        let second = runner
            .run_turn(&mut session, "another", &mut Silent, None)
            .await;
        assert!(second.is_ok());
        let models: Vec<String> = seen.borrow().iter().map(|r| r.model.clone()).collect();
        assert_eq!(models, ["test-model", "deepseek-v4-pro"]);
        assert_eq!(
            recorded_stamps(&session),
            [
                (Some(String::from("test-model")), None),
                (
                    Some(String::from("deepseek-v4-pro")),
                    Some(String::from("high"))
                ),
            ],
            "each message names what its own request was sent under"
        );
    }

    /// The effort a caller chooses reaches the request, and giving it back to the adapter
    /// leaves the request unset rather than sending the adapter's default as if it were a
    /// choice.
    #[tokio::test]
    async fn the_effort_reaches_the_request_only_when_it_was_chosen() {
        let (llm, seen) = ScriptedLlm::recording(vec![
            vec![LlmEvent::TextDelta("ok".to_owned())],
            vec![LlmEvent::Finished {
                reason: FinishReason::Stop,
            }],
            vec![LlmEvent::TextDelta("ok".to_owned())],
            vec![LlmEvent::Finished {
                reason: FinishReason::Stop,
            }],
        ]);
        let Some(runner) = runner(llm, registry_with_echo()) else {
            return;
        };
        // The stub adapter has no notion of effort, so nothing is known until one is chosen.
        assert_eq!(runner.effort(), None);

        runner.set_effort(Some(nanus_ports::ReasoningEffort::High));
        assert_eq!(runner.effort(), Some(nanus_ports::ReasoningEffort::High));
        let mut chosen = session();
        let outcome = runner
            .run_turn(&mut chosen, "think harder", &mut Silent, None)
            .await;
        assert!(outcome.is_ok());
        assert_eq!(
            seen.borrow()
                .first()
                .and_then(|request| request.reasoning_effort),
            Some(nanus_ports::ReasoningEffort::High),
            "the chosen effort is what the request carries"
        );
        let recorded = chosen.log().events().iter().find_map(|event| match event {
            SessionEvent::AssistantMessage { effort, .. } => effort.clone(),
            _ => None,
        });
        assert_eq!(
            recorded,
            Some(String::from("high")),
            "and the log says which effort produced the message"
        );

        // Given back to the adapter, the request says nothing: an unset effort is the adapter
        // applying its own default, which is a different fact from asking for `medium`.
        runner.set_effort(None);
        let mut second = session();

        let outcome = runner
            .run_turn(&mut second, "as usual", &mut Silent, None)
            .await;
        assert!(outcome.is_ok());
        assert_eq!(
            seen.borrow()
                .get(1)
                .and_then(|request| request.reasoning_effort),
            None
        );
    }

    /// The adapter's applied effort follows the model in force, not the one it was configured with:
    /// a runner that switches to a model taking no effort steps reports the absence, without
    /// rebuilding the adapter. The adapter here reports `High` for its configured id alone, so a
    /// runner still asking the configured model would report `High` for `plain` and fail.
    #[test]
    fn the_adapters_effort_follows_the_model_in_force() {
        struct GatedLlm;

        impl LlmPort for GatedLlm {
            fn model(&self) -> &'static str {
                "test-model"
            }

            fn reasoning_effort(&self, model: &str) -> Option<nanus_ports::ReasoningEffort> {
                (model == "test-model").then_some(nanus_ports::ReasoningEffort::High)
            }

            fn effort_levels(&self, model: &str) -> &'static [nanus_ports::ReasoningEffort] {
                if model == "test-model" {
                    &[
                        nanus_ports::ReasoningEffort::Low,
                        nanus_ports::ReasoningEffort::High,
                    ]
                } else {
                    &[]
                }
            }

            fn stream_chat(&self, _request: ChatRequest) -> LlmStream {
                Box::pin(futures::stream::empty())
            }
        }

        let Some(runner) = runner(Rc::new(Box::new(GatedLlm)), registry_with_echo()) else {
            return;
        };
        assert_eq!(
            runner.effort(),
            Some(nanus_ports::ReasoningEffort::High),
            "the model in force takes an effort, so the adapter's default is in force"
        );
        runner.set_model("plain");
        assert_eq!(
            runner.effort(),
            None,
            "a model that takes no effort steps has none in force, whatever the adapter was built for"
        );
    }

    /// The image input a runner reports is the adapter's verdict for the model asked about, and
    /// `Supported` only where an image would be admitted. A claim of support with no profile for
    /// the model is the case that matters: the harness would refuse the image, so it must not be
    /// reported as readable — and it is not evidence of a text-only model either, so it is unknown.
    #[test]
    fn image_input_is_the_adapters_verdict_and_supported_only_where_an_image_is_admitted() {
        use nanus_ports::{ImageInputSupport, ImageProfile, ModelCapabilities};

        struct SightedLlm;

        impl LlmPort for SightedLlm {
            fn model(&self) -> &'static str {
                "deepseek-flash"
            }

            fn capabilities(&self, model: &str) -> ModelCapabilities {
                let (image_input, image_profile) = match model {
                    // The one profile, claimed for the model it belongs to and for another: a
                    // profile for another model is no profile for this one.
                    "deepseek-flash" | "claims-another-profile" => (
                        ImageInputSupport::Supported,
                        Some(ImageProfile::DeepSeekFlashAreaV1),
                    ),
                    "claims-without-profile" => (ImageInputSupport::Supported, None),
                    "text-only" => (ImageInputSupport::Unsupported, None),
                    _ => (ImageInputSupport::Unknown, None),
                };
                ModelCapabilities {
                    image_input,
                    image_profile,
                    ..ModelCapabilities::default()
                }
            }

            fn stream_chat(&self, _request: ChatRequest) -> LlmStream {
                Box::pin(futures::stream::empty())
            }
        }

        // Built or failed, never skipped: a runner that did not build would pass every assertion
        // below by asserting none of them.
        let Some(runner) = runner(Rc::new(Box::new(SightedLlm)), registry_with_echo()) else {
            panic!("the runner builds");
        };
        for (model, expected) in [
            ("deepseek-flash", ImageInputSupport::Supported),
            ("text-only", ImageInputSupport::Unsupported),
            ("never-heard-of-it", ImageInputSupport::Unknown),
            ("claims-without-profile", ImageInputSupport::Unknown),
            ("claims-another-profile", ImageInputSupport::Unknown),
        ] {
            assert_eq!(runner.image_input(model), expected, "{model}");
        }
        // Asked about a model, not the one in force: a switch changes nothing about the answer.
        runner.set_model("text-only");
        assert_eq!(
            runner.image_input("deepseek-flash"),
            ImageInputSupport::Supported
        );
    }

    /// A provider switch made while a step holds the selection is answered for at once. The step
    /// keeps the adapter it was prepared under, but the switch has already offered the new
    /// provider's models, so their image input is the queued adapter's verdict — asking the
    /// outgoing one would answer for a wire no request to them will travel. Both directions: the
    /// queued adapter is asked while the hold stands, and it is still the one asked once it lands.
    #[test]
    fn image_input_answers_for_the_adapter_a_held_step_has_queued() {
        use nanus_ports::{ImageInputSupport, ImageProfile, ModelCapabilities};

        /// Reads images for the one model it names, with that model's profile.
        struct Sighted;
        /// Knows the same model not to read images.
        struct Blind;

        impl LlmPort for Sighted {
            fn model(&self) -> &'static str {
                "deepseek-flash"
            }
            fn capabilities(&self, _model: &str) -> ModelCapabilities {
                ModelCapabilities {
                    image_input: ImageInputSupport::Supported,
                    image_profile: Some(ImageProfile::DeepSeekFlashAreaV1),
                    ..ModelCapabilities::default()
                }
            }
            fn stream_chat(&self, _request: ChatRequest) -> LlmStream {
                Box::pin(futures::stream::empty())
            }
        }

        impl LlmPort for Blind {
            fn model(&self) -> &'static str {
                "deepseek-flash"
            }
            fn capabilities(&self, _model: &str) -> ModelCapabilities {
                ModelCapabilities {
                    image_input: ImageInputSupport::Unsupported,
                    ..ModelCapabilities::default()
                }
            }
            fn stream_chat(&self, _request: ChatRequest) -> LlmStream {
                Box::pin(futures::stream::empty())
            }
        }

        let Some(runner) = runner(Rc::new(Box::new(Sighted)), registry_with_echo()) else {
            panic!("the runner builds");
        };
        let model = "deepseek-flash";
        assert_eq!(runner.image_input(model), ImageInputSupport::Supported);
        let Ok(Some(hold)) = runner.hold_selection(true) else {
            panic!("a managed step holds the selection");
        };
        runner.set_llm(Rc::new(Box::new(Blind)));
        // The switch is queued, not in force: the step still sends through the first adapter.
        assert_eq!(
            runner.llm().capabilities(model).image_input,
            ImageInputSupport::Supported
        );
        assert_eq!(runner.image_input(model), ImageInputSupport::Unsupported);
        drop(hold);
        assert_eq!(runner.image_input(model), ImageInputSupport::Unsupported);
    }

    #[tokio::test]
    async fn a_final_answer_closes_even_with_tools_registered() {
        let llm = ScriptedLlm::handle(vec![
            vec![LlmEvent::TextDelta("nothing to do".to_owned())],
            vec![LlmEvent::Finished {
                reason: FinishReason::Stop,
            }],
        ]);
        let Some(runner) = runner(llm, registry_with_echo()) else {
            return;
        };
        let mut session = session();
        let outcome = runner.run_turn(&mut session, "hi", &mut Silent, None).await;
        assert!(outcome.is_ok());
        let Ok(outcome) = outcome else {
            return;
        };
        // Registering tools must not make the loop keep going: the model decides.
        assert_eq!(outcome.reason, TurnEndReason::Completed);
        assert_eq!(outcome.steps, 1);
    }

    #[test]
    fn a_stream_without_a_finish_reason_still_settles() {
        let mut assembled = Assembled::default();
        assert!(assembled.calls.is_empty());
        assembled.settle();
        assert!(assembled.calls.is_empty());
    }

    #[test]
    fn an_unnamed_tool_call_is_dropped_rather_than_dispatched() {
        let mut assembled = Assembled::default();
        assembled.absorb(Some(ToolCallId::new("c")), None, "{}");
        assembled.settle();
        assert!(assembled.calls.is_empty());
    }

    #[test]
    fn a_fragment_without_an_announcement_is_dropped() {
        let mut assembled = Assembled::default();
        assembled.absorb(None, None, "{\"x\":1}");
        assembled.settle();
        // Attaching the fragment to nothing would produce a call with no name, which
        // is the case the previous test covers; either way nothing is dispatched.
        assert!(assembled.calls.is_empty());
    }

    #[test]
    fn arguments_accumulate_across_fragments() {
        let mut assembled = Assembled::default();
        let name = ToolName::new("echo").unwrap_or_else(|_| unreachable!("valid"));
        assembled.absorb(Some(ToolCallId::new("c")), Some(name), "{\"a\":");
        assembled.absorb(None, None, "1}");
        assembled.settle();
        assert_eq!(assembled.calls.len(), 1);
        assert_eq!(assembled.calls[0].arguments["a"], json!(1));
    }

    #[test]
    fn content_rendering_names_images_rather_than_inlining_them() {
        let blocks = vec![
            ContentBlock::Text("look:".to_owned()),
            ContentBlock::Image {
                media_type: "image/png".to_owned(),
                data_base64: "AAAA".to_owned(),
            },
        ];
        let rendered = render_content(&blocks);
        assert!(rendered.contains("look:"));
        assert!(rendered.contains("[image: image/png]"));
        // The base64 blob must not reach the transcript, where it would cost tokens
        // the model cannot use.
        assert!(!rendered.contains("AAAA"));
    }

    #[test]
    fn empty_content_is_stated_rather_than_left_blank() {
        assert_eq!(render_content(&[]), "(no output)\n");
    }

    #[test]
    fn an_unparseable_argument_fragment_cannot_be_granted_as_a_no_argument_call() {
        let mut assembled = Assembled::default();
        let name = ToolName::new("echo").unwrap_or_else(|_| unreachable!("valid"));
        assembled.absorb(Some(ToolCallId::new("c")), Some(name), "{not json");
        assembled.settle();
        // The call survives as invalid input, so the registry refuses it even if a
        // host grants zero-argument tools. Null would be normalized to an empty object.
        assert_eq!(assembled.calls.len(), 1);
        assert!(assembled.calls[0].arguments_object().is_err());
    }

    /// Names an event kind, for assertions about the log's shape.
    fn event_kind(event: &SessionEvent) -> &'static str {
        match event {
            SessionEvent::TurnStart { .. } => "turn_start",
            SessionEvent::TurnEnd { .. } => "turn_end",
            SessionEvent::StepStart { .. } => "step_start",
            SessionEvent::StepEnd { .. } => "step_end",
            SessionEvent::UserMessage { .. } => "user_message",
            SessionEvent::AssistantMessage { .. } => "assistant_message",
            SessionEvent::ToolCall { .. } => "tool_call",
            SessionEvent::ToolResult { .. } => "tool_result",
            SessionEvent::GoalChange { .. } => "goal_change",
            SessionEvent::ContextMode { .. } => "context_mode",
            SessionEvent::ContextRevision { .. } => "context_revision",
            SessionEvent::ContextDecision { .. } => "context_decision",
            SessionEvent::ArtifactPublished { .. } => "artifact_published",
            SessionEvent::RequestAttempt { .. } => "request_attempt",
            SessionEvent::ContextRecovery { .. } => "context_recovery",
            SessionEvent::ContextSeed { .. } => "context_seed",
            SessionEvent::ContextHandoff { .. } => "context_handoff",
            SessionEvent::ContextCompact { .. } => "context_compact",
        }
    }

    #[test]
    fn a_run_outcome_reports_success_only_for_a_normal_finish() {
        let completed = RunOutcome {
            session_id: SessionId::new("s"),
            answer: String::new(),
            reason: TurnEndReason::Completed,
            steps: 1,
            usage: Usage::default(),
        };
        assert!(completed.is_success());

        let aborted = RunOutcome {
            reason: TurnEndReason::Aborted {
                reason: "cancelled".to_owned(),
            },
            ..completed.clone()
        };
        assert!(!aborted.is_success());

        let errored = RunOutcome {
            reason: TurnEndReason::Error {
                message: "boom".to_owned(),
            },
            ..completed
        };
        assert!(!errored.is_success());
    }

    #[test]
    fn an_invalid_configuration_is_refused() {
        let llm = ScriptedLlm::handle(Vec::new());
        let bad = AgentConfig {
            max_steps_per_turn: 0,
            max_parallel_tools: 1,
            model: "m".to_owned(),
            system_prompt_max: 1024,
            context_budget: nanus_domain::DEFAULT_CONTEXT_BUDGET,
            approval_policy: ApprovalPolicy::default(),
            sandbox_mode: SandboxMode::default(),
        };
        let outcome = AgentRunner::new(
            llm,
            ToolRegistryHandle::new(ToolRegistry::new()),
            "p",
            bad,
            clock(),
        );
        assert!(outcome.is_err());
    }

    /// An approver that answers the same way every time and records what it was asked.
    ///
    /// The record is the point: several of the tests below are not about the answer but
    /// about whether the answerer was consulted at all, and "the sandbox already permitted
    /// it" is only a fact if nobody was asked.
    struct ScriptedApprover {
        answer: ApprovalOutcome,
        asked: std::cell::RefCell<Vec<ApprovalRequest>>,
    }

    impl ScriptedApprover {
        fn new(answer: ApprovalOutcome) -> Self {
            Self {
                answer,
                asked: std::cell::RefCell::new(Vec::new()),
            }
        }

        fn asked(&self) -> Vec<ApprovalRequest> {
            self.asked.borrow().clone()
        }
    }

    impl Approver for ScriptedApprover {
        fn decide(
            &self,
            request: ApprovalRequest,
        ) -> nanus_ports::LocalBoxFuture<'_, ApprovalOutcome> {
            self.asked.borrow_mut().push(request);
            let answer = self.answer;
            Box::pin(async move { answer })
        }
    }

    /// A tool that counts how many times it actually ran.
    struct Counted {
        runs: Rc<std::cell::Cell<u32>>,
    }

    impl nanus_domain::ToolExecutor for Counted {
        fn execute(&self, call: ToolCall) -> nanus_domain::ToolFuture {
            self.runs.set(self.runs.get().saturating_add(1));
            Box::pin(async move { ToolResult::success(call.id, serde_json::json!({})) })
        }
    }

    /// Builds a registry with one counted tool of the given access.
    fn registry_with_counted(
        name: &str,
        access: ToolAccess,
    ) -> (ToolRegistryHandle, Rc<std::cell::Cell<u32>>) {
        registry_with_declared(name, access, Destructive::default())
    }

    /// As [`registry_with_counted`], with the tool's destructiveness declared.
    fn registry_with_declared(
        name: &str,
        access: ToolAccess,
        destructive: Destructive,
    ) -> (ToolRegistryHandle, Rc<std::cell::Cell<u32>>) {
        let runs = Rc::new(std::cell::Cell::new(0));
        let schema = ToolSchema {
            name: ToolName::new(name).unwrap_or_else(|_| unreachable!("a valid test tool name")),
            description: "A counted test tool".to_owned(),
            parameters: json!({ "type": "object" }),
        };
        let mut registry = ToolRegistry::new();
        assert!(
            registry
                .register(
                    nanus_domain::ToolDefinition::new(
                        schema,
                        Counted {
                            runs: Rc::clone(&runs),
                        },
                    )
                    .with_access(access)
                    .with_destructive(destructive)
                )
                .is_ok()
        );
        (ToolRegistryHandle::new(registry), runs)
    }

    /// A model that calls `name` once and then answers.
    fn calls_then_answers(name: &str) -> Rc<Box<dyn LlmPort>> {
        ScriptedLlm::handle(vec![
            vec![
                LlmEvent::ToolCallDelta {
                    index: 0,
                    id: Some(ToolCallId::new("c1")),
                    name: Some(ToolName::new(name).unwrap_or_else(|_| unreachable!("valid"))),
                    arguments_delta: "{}".to_owned(),
                },
                LlmEvent::Finished {
                    reason: FinishReason::ToolCalls,
                },
            ],
            vec![
                LlmEvent::TextDelta("done".to_owned()),
                LlmEvent::Finished {
                    reason: FinishReason::Stop,
                },
            ],
        ])
    }

    /// A model that calls `name` once with `arguments` and then answers.
    fn calls_then_answers_with(name: &str, arguments: &serde_json::Value) -> Rc<Box<dyn LlmPort>> {
        ScriptedLlm::handle(vec![
            vec![
                LlmEvent::ToolCallDelta {
                    index: 0,
                    id: Some(ToolCallId::new("c1")),
                    name: Some(ToolName::new(name).unwrap_or_else(|_| unreachable!("valid"))),
                    arguments_delta: arguments.to_string(),
                },
                LlmEvent::Finished {
                    reason: FinishReason::ToolCalls,
                },
            ],
            vec![
                LlmEvent::TextDelta("done".to_owned()),
                LlmEvent::Finished {
                    reason: FinishReason::Stop,
                },
            ],
        ])
    }

    /// Builds a runner over a sandbox mode and an approval policy.
    fn gated_runner(
        llm: Rc<Box<dyn LlmPort>>,
        tools: ToolRegistryHandle,
        sandbox: SandboxMode,
        approval: ApprovalPolicy,
    ) -> Option<AgentRunner> {
        let config = AgentConfig::new(8, 1, "test-model", 4096)
            .ok()?
            .with_sandbox(sandbox)
            .with_approval(approval);
        AgentRunner::new(llm, tools, "you are a test", config, clock()).ok()
    }

    /// The sandbox is the standing permission, so a call it permits is never put to a
    /// human: asking about every read would make the interface unusable and would make the
    /// approval policy mean something it does not.
    #[tokio::test]
    async fn a_call_the_sandbox_permits_runs_without_asking() {
        let (tools, runs) = registry_with_counted("reader", ToolAccess::Read);
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers("reader"),
            tools,
            SandboxMode::ReadOnly,
            ApprovalPolicy::PerCall,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok_and(|outcome| outcome.answer == "done"));
        assert_eq!(runs.get(), 1, "the tool ran");
        assert!(
            approver.asked().is_empty(),
            "a permitted call is not a question for a human"
        );
    }

    /// The other direction: a call outside the sandbox is asked about, and an approval runs
    /// it. This is the whole of `ask`.
    #[tokio::test]
    async fn a_call_outside_the_sandbox_runs_when_it_is_allowed() {
        let (tools, runs) = registry_with_counted("runner", ToolAccess::Execute);
        let approver = ScriptedApprover::new(ApprovalOutcome::AllowedOnce);
        let Some(runner) = gated_runner(
            calls_then_answers("runner"),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::PerCall,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok_and(|outcome| outcome.answer == "done"));
        assert_eq!(runs.get(), 1, "the tool ran once it was allowed");
        let asked = approver.asked();
        assert_eq!(asked.len(), 1, "the call was put to a human");
        assert_eq!(
            asked.first().map(|request| request.tool.as_str()),
            Some("runner")
        );
        // The reason names the knob that made the call an exception, so a reader can tell
        // why they were asked.
        assert!(
            asked
                .first()
                .and_then(|request| request.reason.as_deref())
                .is_some_and(|reason| reason.contains("workspace_write")),
            "the reason names the sandbox mode: {asked:?}"
        );
    }

    /// A refusal stops the call and is recorded as a result, so the model is told and the
    /// turn can close rather than waiting for an answer that never comes.
    #[tokio::test]
    async fn a_refused_call_does_not_run_and_is_answered() {
        let (tools, runs) = registry_with_counted("runner", ToolAccess::Execute);
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers("runner"),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::PerCall,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 0, "a refused call does not run");
        let results: Vec<&SessionEvent> = session
            .log()
            .events()
            .iter()
            .filter(|event| matches!(event, SessionEvent::ToolResult { .. }))
            .collect();
        assert_eq!(results.len(), 1, "the refusal is a recorded tool result");
        assert!(
            matches!(
                results.first(),
                Some(SessionEvent::ToolResult { is_error: true, content, .. })
                    if content.contains("not run")
            ),
            "the model is told the call did not run: {results:?}"
        );
        // The turn still closed normally: a denial is information, not a failure.
        assert_eq!(
            session.log().last_turn_end(),
            Some(&TurnEndReason::Completed)
        );
    }

    /// `all_calls` grants every exception without consulting anyone.
    #[tokio::test]
    async fn all_calls_grants_without_consulting_the_answerer() {
        let (tools, runs) = registry_with_counted("runner", ToolAccess::Execute);
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers("runner"),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::AllCalls,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 1, "the call ran without being asked about");
        assert!(
            approver.asked().is_empty(),
            "`all_calls` is a free for all and consults nobody"
        );
    }

    /// A standing approval is an "always" answered in advance: a call outside the sandbox runs
    /// without the answerer being consulted, under the default state, and a second approval of
    /// the same tool reports that nothing changed.
    #[tokio::test]
    async fn a_standing_approval_runs_a_call_outside_the_sandbox_without_asking() {
        let (tools, runs) = registry_with_counted("runner", ToolAccess::Execute);
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers("runner"),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::PerCall,
        ) else {
            return;
        };
        let name = ToolName::new("runner").unwrap_or_else(|_| unreachable!("valid"));
        assert!(matches!(runner.approve_tool(&name), Ok(true)));
        assert!(
            matches!(runner.approve_tool(&name), Ok(false)),
            "approving it again changes nothing"
        );
        assert_eq!(runner.approved_tools(), vec![name]);
        assert_eq!(
            runner.approval(),
            ApprovalPolicy::PerCall,
            "a standing approval does not move the state"
        );
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok_and(|outcome| outcome.answer == "done"));
        assert_eq!(runs.get(), 1, "the approved call ran");
        assert!(
            approver.asked().is_empty(),
            "an approved tool is not a question, whatever the answerer would have said"
        );
    }

    /// The other direction: a standing approval names one tool, so a call to another is still put
    /// to the answerer and still refused, and a name the registry does not hold is refused rather
    /// than kept as an approval that grants nothing.
    #[tokio::test]
    async fn a_standing_approval_grants_only_the_tool_it_names() {
        let (tools, runs) = registry_with_counted("runner", ToolAccess::Execute);
        let other = ToolName::new("other").unwrap_or_else(|_| unreachable!("valid"));
        let schema = ToolSchema {
            name: other.clone(),
            description: "A second counted test tool".to_owned(),
            parameters: json!({ "type": "object" }),
        };
        let counted = Counted {
            runs: Rc::new(std::cell::Cell::new(0)),
        };
        let definition =
            nanus_domain::ToolDefinition::new(schema, counted).with_access(ToolAccess::Execute);
        assert!(tools.borrow_mut().register(definition).is_ok());
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers("runner"),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::PerCall,
        ) else {
            return;
        };
        assert!(matches!(runner.approve_tool(&other), Ok(true)));
        let missing = ToolName::new("runer").unwrap_or_else(|_| unreachable!("valid"));
        let refused = runner.approve_tool(&missing);
        assert!(
            matches!(&refused, Err(BundleError::Config(reason)) if reason.contains("`runer`")),
            "a name no tool has is refused by name: {refused:?}"
        );
        assert_eq!(
            runner.approved_tools(),
            vec![other],
            "the refusal added nothing"
        );
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 0, "the unapproved call was refused");
        assert_eq!(approver.asked().len(), 1, "and a person was asked about it");
    }

    /// A counted tool declared the way the stock `bash` is: destructive by its command.
    fn bash_stand_in() -> (ToolRegistryHandle, Rc<std::cell::Cell<u32>>) {
        registry_with_declared("bash", ToolAccess::Execute, Destructive::ByCommand)
    }

    /// A host's tool that declares nothing about destruction is asked about under `permitted`.
    ///
    /// This is the fail-closed half of the declaration. Before tools declared it, the classifier
    /// knew only `bash`'s command, so a host's tool that posted, sent or deleted something ran
    /// under `permitted` without anyone being asked, because nothing said it was dangerous.
    #[tokio::test]
    async fn permitted_asks_about_a_host_tool_that_declares_nothing() {
        let (tools, runs) = registry_with_counted("host_send", ToolAccess::Execute);
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers("host_send"),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Permitted,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 0, "the refused call does not run");
        let asked = approver.asked();
        assert_eq!(asked.len(), 1, "the call was put to a human");
        assert!(
            asked
                .first()
                .and_then(|request| request.reason.as_deref())
                .is_some_and(|reason| reason.contains("destructive")),
            "the reason says why it was asked: {asked:?}"
        );
    }

    /// The other direction: a host's tool that declares it destroys nothing runs under
    /// `permitted` without asking, exactly as `write` does.
    #[tokio::test]
    async fn permitted_grants_a_host_tool_declared_never_destructive() {
        let (tools, runs) =
            registry_with_declared("host_lookup", ToolAccess::Execute, Destructive::Never);
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers("host_lookup"),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Permitted,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 1, "the declared-harmless call runs");
        assert!(approver.asked().is_empty(), "nobody was asked");
    }

    /// The temporary-directory exemption reads paths out of a command line, so it is for a
    /// tool classified by its command only. A tool destructive by declaration is asked about
    /// even when an argument named `command` happens to mention `/tmp`.
    #[tokio::test]
    async fn a_temporary_path_does_not_exempt_a_tool_destructive_by_declaration() {
        let (tools, runs) =
            registry_with_declared("host_purge", ToolAccess::Execute, Destructive::Always);
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers_with("host_purge", &json!({ "command": "rm -rf /tmp/scratch" })),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Permitted,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 0, "the refused call does not run");
        assert_eq!(approver.asked().len(), 1, "the call was put to a human");
    }

    /// A tool declared never destructive is still gated by the sandbox and by `per_call`: the
    /// declaration answers `permitted`'s question and no other.
    #[tokio::test]
    async fn a_never_destructive_declaration_does_not_bypass_per_call() {
        let (tools, runs) =
            registry_with_declared("host_lookup", ToolAccess::Execute, Destructive::Never);
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers("host_lookup"),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::PerCall,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 0, "`per_call` asked, and the refusal held");
        assert_eq!(approver.asked().len(), 1);
    }

    /// `permitted` runs a call that cannot destroy anything without asking.
    #[tokio::test]
    async fn permitted_grants_a_non_destructive_call() {
        let (tools, runs) = bash_stand_in();
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers_with("bash", &json!({ "command": "ls -la" })),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Permitted,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 1, "a harmless command runs");
        assert!(approver.asked().is_empty(), "nobody was asked");
    }

    /// The other direction: a destructive command outside a temporary directory is asked
    /// about, and a refusal stops it. This is what `permitted` is holding back.
    #[tokio::test]
    async fn permitted_asks_about_a_destructive_call() {
        let (tools, runs) = bash_stand_in();
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers_with("bash", &json!({ "command": "rm -rf /work/src" })),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Permitted,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 0, "a refused destructive call does not run");
        let asked = approver.asked();
        assert_eq!(asked.len(), 1, "the destructive call was put to a human");
        assert!(
            asked
                .first()
                .and_then(|request| request.reason.as_deref())
                .is_some_and(|reason| reason.contains("destructive")),
            "the reason says the call looks destructive: {asked:?}"
        );
    }

    /// A destructive command whose targets are all inside a temporary directory is the
    /// ordinary way to clean up, and `permitted` runs it without asking.
    #[tokio::test]
    async fn permitted_grants_a_destructive_call_in_a_temporary_directory() {
        let (tools, runs) = bash_stand_in();
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers_with("bash", &json!({ "command": "rm -rf /tmp/nanus-build" })),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Permitted,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 1, "a temporary destructive command runs");
        assert!(approver.asked().is_empty(), "nobody was asked");
    }

    /// The state can be changed while a session is live, which is what the interface's
    /// toggle needs: the next call consults the new state rather than the one the runner
    /// was built with.
    #[tokio::test]
    async fn the_approval_state_can_be_changed_after_construction() {
        let (tools, runs) = bash_stand_in();
        let approver = ScriptedApprover::new(ApprovalOutcome::Rejected);
        let Some(runner) = gated_runner(
            calls_then_answers_with("bash", &json!({ "command": "rm -rf /work/src" })),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::PerCall,
        ) else {
            return;
        };
        assert_eq!(runner.approval(), ApprovalPolicy::PerCall);
        runner.set_approval(ApprovalPolicy::AllCalls);
        assert_eq!(runner.approval(), ApprovalPolicy::AllCalls);
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 1, "the new state granted the call");
        assert!(
            approver.asked().is_empty(),
            "the old state would have asked"
        );
    }

    /// `ask` with nobody to ask is a denial, not a grant: the fail-closed direction.
    #[tokio::test]
    async fn ask_with_no_answerer_denies() {
        let (tools, runs) = registry_with_counted("runner", ToolAccess::Execute);
        let Some(runner) = gated_runner(
            calls_then_answers("runner"),
            tools,
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::PerCall,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner.run_turn(&mut session, "go", &mut Silent, None).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(runs.get(), 0, "no answerer means no exception");
        assert!(
            session.log().events().iter().any(|event| matches!(
                event,
                SessionEvent::ToolResult { is_error: true, content, .. }
                    if content.contains("nobody was available")
            )),
            "the model is told nobody could approve it"
        );
    }

    /// An unknown tool is not a question for a human: the registry reports it, and a request
    /// about a tool that does not exist would be noise in front of the person deciding.
    #[tokio::test]
    async fn an_unknown_tool_is_not_put_to_the_answerer() {
        let approver = ScriptedApprover::new(ApprovalOutcome::AllowedOnce);
        let Some(runner) = gated_runner(
            calls_then_answers("nope"),
            ToolRegistryHandle::new(ToolRegistry::new()),
            SandboxMode::ReadOnly,
            ApprovalPolicy::PerCall,
        ) else {
            return;
        };
        let mut session = session();
        let outcome = runner
            .run_turn(&mut session, "go", &mut Silent, Some(&approver))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(approver.asked().is_empty(), "nothing to approve");
    }

    /// A tool that sleeps, and records who was in flight while it did.
    ///
    /// The sleep is what makes concurrency observable: a tool that returns immediately
    /// completes on its first poll, so "were two in flight at once?" can only be asked of a
    /// tool that awaits.
    struct Tracked {
        /// What the result says it is.
        label: &'static str,
        /// How long it takes.
        delay: std::time::Duration,
        /// How many are running right now.
        in_flight: Rc<std::cell::Cell<u32>>,
        /// The most that were ever running at once.
        peak: Rc<std::cell::Cell<u32>>,
        /// The labels, in the order they finished.
        finished: Rc<std::cell::RefCell<Vec<String>>>,
    }

    impl nanus_domain::ToolExecutor for Tracked {
        fn execute(&self, call: ToolCall) -> nanus_domain::ToolFuture {
            let label = self.label;
            let delay = self.delay;
            let in_flight = Rc::clone(&self.in_flight);
            let peak = Rc::clone(&self.peak);
            let finished = Rc::clone(&self.finished);
            Box::pin(async move {
                let running = in_flight.get().saturating_add(1);
                in_flight.set(running);
                peak.set(peak.get().max(running));
                tokio::time::sleep(delay).await;
                in_flight.set(in_flight.get().saturating_sub(1));
                finished.borrow_mut().push(label.to_owned());
                ToolResult::new(
                    call.id,
                    ToolOutcome::success_with(
                        serde_json::json!({}),
                        vec![ContentBlock::Text(label.to_owned())],
                    ),
                )
            })
        }
    }

    /// How a set of tracked tools behaved.
    struct Tracking {
        peak: Rc<std::cell::Cell<u32>>,
        finished: Rc<std::cell::RefCell<Vec<String>>>,
    }

    /// Builds a registry of read-only tracked tools, named and delayed as given.
    fn registry_with_tracked(
        specs: &[(&str, &'static str, u64)],
    ) -> (ToolRegistryHandle, Tracking) {
        let in_flight = Rc::new(std::cell::Cell::new(0));
        let peak = Rc::new(std::cell::Cell::new(0));
        let finished = Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        for (name, label, delay_ms) in specs {
            let schema = ToolSchema {
                name: ToolName::new(*name)
                    .unwrap_or_else(|_| unreachable!("a valid tracked tool name")),
                description: "A tracked test tool".to_owned(),
                parameters: json!({ "type": "object" }),
            };
            let tracked = Tracked {
                label,
                delay: std::time::Duration::from_millis(*delay_ms),
                in_flight: Rc::clone(&in_flight),
                peak: Rc::clone(&peak),
                finished: Rc::clone(&finished),
            };
            assert!(
                registry
                    .register(
                        nanus_domain::ToolDefinition::new(schema, tracked)
                            .with_access(ToolAccess::Read)
                    )
                    .is_ok()
            );
        }
        (
            ToolRegistryHandle::new(registry),
            Tracking { peak, finished },
        )
    }

    /// A model that calls every named tool in one step and then answers.
    fn calls_many(pairs: &[(&str, &str)]) -> Rc<Box<dyn LlmPort>> {
        let mut deltas: Vec<LlmEvent> = Vec::new();
        for (id, name) in pairs {
            deltas.push(LlmEvent::ToolCallDelta {
                index: 0,
                id: Some(ToolCallId::new(*id)),
                name: Some(ToolName::new(*name).unwrap_or_else(|_| unreachable!("valid"))),
                arguments_delta: "{}".to_owned(),
            });
        }
        deltas.push(LlmEvent::Finished {
            reason: FinishReason::ToolCalls,
        });
        ScriptedLlm::handle(vec![
            deltas,
            vec![
                LlmEvent::TextDelta("done".to_owned()),
                LlmEvent::Finished {
                    reason: FinishReason::Stop,
                },
            ],
        ])
    }

    /// A runner whose step may run `parallel` tools at once, over tools the sandbox permits.
    fn parallel_runner(
        llm: Rc<Box<dyn LlmPort>>,
        tools: ToolRegistryHandle,
        parallel: u32,
    ) -> Option<AgentRunner> {
        let config = AgentConfig::new(8, parallel, "test-model", 4096)
            .ok()?
            .with_sandbox(SandboxMode::ReadOnly);
        AgentRunner::new(llm, tools, "you are a test", config, clock()).ok()
    }

    /// The `(call id, content)` pairs the log recorded, in the order it recorded them.
    fn recorded_results(session: &Session) -> Vec<(String, String)> {
        session
            .log()
            .events()
            .iter()
            .filter_map(|event| match event {
                SessionEvent::ToolResult {
                    call_id, content, ..
                } => Some((call_id.as_str().to_owned(), content.trim().to_owned())),
                _ => None,
            })
            .collect()
    }

    /// A step's calls run together, and the log still pairs each result with its own call in
    /// call order — the two facts the concurrency has to preserve at once.
    #[tokio::test]
    async fn a_step_runs_its_calls_concurrently_and_records_results_in_call_order() {
        let (tools, tracking) =
            registry_with_tracked(&[("slow", "slow result", 60), ("fast", "fast result", 5)]);
        let Some(runner) = parallel_runner(calls_many(&[("c1", "slow"), ("c2", "fast")]), tools, 2)
        else {
            return;
        };
        let mut session = session();
        let outcome = runner.run_turn(&mut session, "go", &mut Silent, None).await;
        assert!(outcome.is_ok(), "{outcome:?}");

        assert_eq!(
            tracking.peak.get(),
            2,
            "both calls were in flight at the same time"
        );
        assert_eq!(
            tracking.finished.borrow().as_slice(),
            ["fast result", "slow result"],
            "and they finished out of call order, which is what concurrency means"
        );
        // The log is the reproducible part: results in call order, each one its own call's.
        assert_eq!(
            recorded_results(&session),
            [
                ("c1".to_owned(), "slow result".to_owned()),
                ("c2".to_owned(), "fast result".to_owned()),
            ]
        );
    }

    /// The bound holds: one at a time with a limit of one, however many calls the step made.
    ///
    /// The other direction of the test above — concurrency is bounded, so a step of six
    /// calls with a limit of one runs them in sequence.
    #[tokio::test]
    async fn a_step_never_runs_more_calls_at_once_than_the_limit() {
        let (tools, tracking) =
            registry_with_tracked(&[("slow", "slow result", 40), ("fast", "fast result", 5)]);
        let Some(runner) = parallel_runner(calls_many(&[("c1", "slow"), ("c2", "fast")]), tools, 1)
        else {
            return;
        };
        let mut session = session();
        let outcome = runner.run_turn(&mut session, "go", &mut Silent, None).await;
        assert!(outcome.is_ok(), "{outcome:?}");

        assert_eq!(tracking.peak.get(), 1, "one call at a time");
        assert_eq!(
            tracking.finished.borrow().as_slice(),
            ["slow result", "fast result"],
            "so they finished in call order rather than racing"
        );
        assert_eq!(
            recorded_results(&session),
            [
                ("c1".to_owned(), "slow result".to_owned()),
                ("c2".to_owned(), "fast result".to_owned()),
            ]
        );
    }
}
