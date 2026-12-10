//! The serving half of the link: an agent answering on a local socket.
//!
//! ## What the agent holds
//!
//! An agent owns *sessions*, and a connection is a view of one. That is the whole of the
//! model, and it is what makes a conversation outlive the terminal it was started in:
//!
//! - A session is opened once — created by `Request::New`, or loaded by
//!   `Request::Attach` — and the agent keeps holding it after the client that opened it
//!   goes away.
//! - Every client attached to a session sees the same frames. A turn runs **once**, in
//!   its own task, and broadcasts to whoever is watching, so a second terminal can watch
//!   a long turn or pick it up where the first left off.
//! - A turn outlives the client that asked for it, because the session is the thing
//!   doing the work. Closing a terminal mid-turn no longer abandons the turn.
//!
//! ## The borrow, and why it is safe
//!
//! A turn needs `&mut Session` for its whole duration, which is many awaits long. The
//! session therefore lives in a `RefCell` that exactly one turn borrows at a time, and
//! `Held::busy` is what enforces "one at a time": a prompt to a busy session is refused
//! rather than queued. Everything a *listing* or an *attachment* needs — the title, the
//! event count, the name, whether it is busy, how many are watching — is cached beside
//! the session rather than read out of it, precisely so that no other path ever has to
//! borrow the session while a turn holds it.
//!
//! ## Why the writer is a task
//!
//! [`Progress`] is synchronous, because the agent loop must not await a client in the
//! middle of assembling a step. Writing a frame to a socket is asynchronous. So each
//! connection has a bounded queue and one task draining it into its socket. Progress
//! frames are dropped when a client falls behind — a transcript missing a delta can be
//! re-read from the store, and an interface that cannot keep up must not slow the work
//! down — while the *ending* waits for room, because a client that never learns a turn
//! finished would wait forever.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::transport::{Listener, OwnedReadHalf, Stream};
use nanus_bundle::authorize::{AUTHORIZATION_TIMEOUT, POLL_MARGIN};
use nanus_bundle::compose::new_session;
use nanus_bundle::{
    AgentRunner, Approver, BundleError, Harness, LastSelection, Progress, Provider, ProviderSwitch,
    RunOutcome, TurnHost,
};
use nanus_domain::context::managed::{
    CheckpointReceipt, ContextDecision, ContextFrontier, ContextStatus,
};
use nanus_domain::{
    ApprovalOutcome, ApprovalPolicy, ApprovalRequest, Goal, GoalPhase, Session, SessionEvent,
    SessionId, ToolCallId, ToolName, TurnEndReason, Usage,
};
use nanus_ports::{ClockHandle, StoreHandle};
use tokio::io::{AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::sleep;

use crate::error::{LinkError, LinkResult};
use crate::protocol::{
    AgentInfo, ApprovalScope, ApprovalState, BacklogSegment, ContextEnvelope, EffortState, Frame,
    GoalAction, GoalInfo, GoalState, MAX_OFFERED_MODELS, ModelEfforts, ModelInputs, PlanInfo,
    ProviderInfo, Request, SessionInfo, StreamMark, TurnEnd,
};
use crate::wire::read_request;

#[path = "server/backlog.rs"]
mod backlog;
#[path = "server/context.rs"]
mod context;
#[path = "server/maintenance.rs"]
mod maintenance;

use context::{Binding, Published, wire_frontier};

/// How many frames may be queued to one client before progress is dropped.
const FRAME_BUFFER: usize = 256;

/// How long the end of a turn waits for room in a client's queue.
///
/// Long enough for a client that is merely busy drawing, short enough that a client
/// which has stopped reading cannot hold a session busy for ever.
const ENDING_TIMEOUT: Duration = Duration::from_secs(2);

/// How many sessions an agent holds open before it lets an idle one go.
///
/// A service runs for weeks, and every session it holds is a conversation in memory.
/// The bound yields to the work rather than the other way round: a session that is busy
/// or has a client attached is never let go, even if that means holding more than this.
pub const MAX_HELD_SESSIONS: usize = 32;

/// An agent a link can serve.
///
/// The three things a served turn needs are a runner, somewhere to record what it did,
/// and a workspace to record it against; the models it offers and its tool count are what
/// the agent says about itself when a client asks. The model *in use* is not here: it lives
/// in the runner, which is the object that names it in a request, and [`Agent::model`] reads
/// it there rather than from a copy that could drift.
pub struct Agent {
    runner: Rc<AgentRunner>,
    store: StoreHandle,
    clock: ClockHandle,
    workspace: PathBuf,
    /// The model ids a client may switch between, replaced when the provider changes.
    models: RefCell<Vec<String>>,
    /// How many leading entries in `models` are configured for the active provider and must never
    /// be evicted when dynamically added free-form model ids hit [`MAX_OFFERED_MODELS`].
    configured_models: Cell<usize>,
    tools: usize,
    /// How to change provider, when this agent was composed from a harness.
    ///
    /// `None` for an agent built from parts with no composition behind it — a scripted test — which
    /// cannot change provider and says so rather than pretending.
    switch: Option<Rc<ProviderSwitch>>,
}

/// The parts an [`Agent`] is built from.
///
/// A named struct rather than a long argument list, because every field is a distinct
/// decision and a call site that gets two of them the wrong way round should be a
/// compile error rather than a silently mismatched link.
pub struct Parts {
    /// The loop that runs turns.
    pub runner: Rc<AgentRunner>,
    /// Where finished turns are recorded, and where names live.
    pub store: StoreHandle,
    /// The clock a new session is stamped from.
    pub clock: ClockHandle,
    /// The workspace the tools are confined to.
    pub workspace: PathBuf,
    /// The model ids a client may switch the runner between.
    ///
    /// The composition's list, not the adapter's: which models are offered is a decision of
    /// the deployment, and the agent is what refuses an id nobody offers. The model actually
    /// in use is read from the runner rather than carried here, because the runner is what
    /// issues the request — two copies of that string would be two answers to one question.
    pub models: Vec<String>,
    /// How many tools the runner exposes.
    pub tools: usize,
    /// How to change provider, when this agent has a composition behind it.
    ///
    /// Optional so a scripted test can build an agent with no adapters: an agent that cannot
    /// change provider refuses the request rather than pretending it worked.
    pub switch: Option<Rc<ProviderSwitch>>,
}

impl Agent {
    /// Wraps a composed harness.
    #[must_use]
    pub fn new(harness: &Harness, workspace: impl Into<PathBuf>) -> Self {
        Self::from_parts(Parts {
            runner: Rc::clone(&harness.runner),
            store: harness.store.clone(),
            clock: harness.clock.clone(),
            workspace: workspace.into(),
            models: harness.models(),
            tools: harness.tool_count(),
            switch: Some(Rc::clone(&harness.switch)),
        })
    }

    /// Builds an agent from its parts.
    ///
    /// The ordinary path is [`Agent::new`], which takes them from a harness. This exists
    /// because an agent *is* those parts and nothing more, and a test that scripts its
    /// model has no adapters to compose a harness from.
    #[must_use]
    pub fn from_parts(parts: Parts) -> Self {
        // A composition that named no models still offers the one it is using, so the first
        // switch is never one-way. Enforced here rather than at the call sites, which is what
        // makes it true of every agent however it was built.
        let mut models = parts.models;
        let current = parts.runner.model();
        if !models.contains(&current) {
            models.insert(0, current);
        }
        let configured_models = models.len();
        Self {
            runner: parts.runner,
            store: parts.store,
            clock: parts.clock,
            workspace: parts.workspace,
            models: RefCell::new(models),
            configured_models: Cell::new(configured_models),
            tools: parts.tools,
            switch: parts.switch,
        }
    }

    /// Returns the workspace sessions are created against.
    #[must_use]
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Returns the runner that executes turns.
    #[must_use]
    pub const fn runner(&self) -> &Rc<AgentRunner> {
        &self.runner
    }

    /// Returns the model id the agent's next request will name.
    ///
    /// Read from the runner rather than kept beside it: a client may switch the model, and the
    /// runner is the object that issues the request, so a copy here would be a second answer to
    /// a question that has one.
    #[must_use]
    pub fn model(&self) -> String {
        self.runner.model()
    }

    /// Returns the model ids a client may switch to, the one in use first.
    #[must_use]
    pub fn models(&self) -> Vec<String> {
        self.models.borrow().clone()
    }

    /// Returns how to change provider, when this agent has a composition behind it.
    #[must_use]
    pub fn switch(&self) -> Option<Rc<ProviderSwitch>> {
        self.switch.clone()
    }

    /// Replaces the model list, after a provider change replaced every id in it.
    pub fn set_models(&self, models: Vec<String>) {
        self.configured_models.set(models.len());
        *self.models.borrow_mut() = models;
    }

    /// Returns whether the active provider accepts free-form `/model <id>` values.
    #[must_use]
    pub fn allows_custom_models(&self) -> bool {
        self.switch
            .as_ref()
            .is_some_and(|switch| switch.allows_custom_models())
    }

    /// Remembers a validated free-form model id in the offered list without evicting configured
    /// models and while keeping the list bounded by [`MAX_OFFERED_MODELS`].
    fn remember_model(&self, model: &str) {
        let mut models = self.models.borrow_mut();
        if models.iter().any(|existing| existing == model) {
            return;
        }
        let configured = self
            .configured_models
            .get()
            .min(MAX_OFFERED_MODELS.saturating_sub(1))
            .min(models.len());
        while models.len() >= MAX_OFFERED_MODELS && configured < models.len() {
            models.remove(configured);
        }
        models.push(model.to_owned());
    }

    /// Returns the reasoning effort the agent's next request will carry.
    ///
    /// Read from the runner, which is what fills a request in, and translated into the link's
    /// vocabulary here rather than on the wire: `None` means the adapter has no notion of
    /// effort, which is reported as the absence it is.
    #[must_use]
    pub fn effort(&self) -> Option<EffortState> {
        self.runner.effort().map(wire_effort)
    }

    /// Describes the agent itself.
    fn info(&self) -> AgentInfo {
        AgentInfo {
            workspace: self.workspace.display().to_string(),
            model: self.model(),
            models: self.models(),
            effort: self.effort(),
            model_efforts: self.model_efforts(),
            model_inputs: self.model_inputs(),
            provider: self
                .switch
                .as_ref()
                .map_or_else(String::new, |switch| switch.provider()),
            plan: self
                .switch
                .as_ref()
                .map_or_else(String::new, |switch| switch.plan()),
            providers: provider_catalogue(self.switch.as_deref()),
            allow_custom_models: self.allows_custom_models(),
            configured_models: self
                .allows_custom_models()
                .then(|| self.configured_models.get()),
            tools: self.tools,
            version: crate::protocol::PROTOCOL_VERSION,
        }
    }

    /// Returns the effort steps each offered model takes, read from the runner's adapter.
    ///
    /// The adapter owns the fact — which steps a provider refuses differs between its models —
    /// and the runner is where the adapter is, so this asks it rather than keeping a second copy
    /// that could drift from the one the request will obey.
    fn model_efforts(&self) -> Vec<ModelEfforts> {
        self.models()
            .iter()
            .map(|model| ModelEfforts {
                model: model.clone(),
                efforts: self
                    .runner
                    .effort_levels(model)
                    .iter()
                    .copied()
                    .map(wire_effort)
                    .collect(),
            })
            .collect()
    }

    /// Returns whether each offered model reads images, read from the runner's adapter.
    ///
    /// Asked for the same reason [`Agent::model_efforts`] asks: the adapter is what knows, for the
    /// exact model on the endpoint and wire in force, and the runner is what refuses an image the
    /// adapter has no evidence for. A list kept here would be a second answer that could drift
    /// from the one a request obeys.
    fn model_inputs(&self) -> Vec<ModelInputs> {
        self.models()
            .iter()
            .map(|model| ModelInputs {
                model: model.clone(),
                images: wire_images(self.runner.image_input(model)),
            })
            .collect()
    }

    /// Starts a session for a new conversation.
    fn start_session(&self) -> Session {
        new_session(&self.clock, &self.workspace)
    }

    /// Records a session.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Agent`] when the store refuses the write.
    async fn record(&self, session: &Session) -> LinkResult<()> {
        self.store
            .save(session)
            .await
            .map_err(|error| LinkError::agent(error.to_string()))
    }
}

impl core::fmt::Debug for Agent {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Agent")
            .field("model", &self.model())
            .field("models", &self.models)
            .field("tools", &self.tools)
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

/// Where in a session's turns a frame was produced: the turn from zero, the step from one.
///
/// `None` for the step is the part of a turn before its first step — the prompt — and the
/// ordering of the pair is the order the frames were produced in, which is what lets a
/// checkpoint retire "everything before here" by comparison.
type Position = (Option<u64>, Option<u64>);

/// The parts of a session a listing shows.
///
/// Cached beside the session rather than read from it, because a turn borrows the session
/// for its whole duration and nothing else may borrow it while that is true.
#[derive(Clone, Debug, Default)]
struct Headline {
    /// A title derived from the first human turn.
    title: Option<String>,
    /// How many events the session holds.
    events: u64,
}

/// An approval question this session is waiting on.
///
/// The tool is kept beside the sender because an answer may be *standing*: a client that
/// says "always" is granting that tool for the session, and which tool it was is not
/// recoverable from the question's id.
struct Question {
    /// The tool the question is about.
    tool: ToolName,
    /// Why the harness is asking, in its own words.
    ///
    /// Kept because the question may be *re-sent*: a client that attaches while the turn
    /// waits on this question is shown it, and a question replayed without its reason would
    /// ask a person to decide on less than the first client was told.
    reason: Option<String>,
    /// How the answer reaches the turn.
    sender: oneshot::Sender<ApprovalOutcome>,
}

/// How far an allowing answer reaches past the call its question was about.
#[derive(Clone, Copy)]
enum Grant<'a> {
    /// The one call.
    Once,
    /// Every later call to the tool in this session.
    Session,
    /// Every later call to the tool in every session, recorded on the runner every session's
    /// turns are gated by.
    Agent(&'a AgentRunner),
}

/// What a client's answer to an approval question did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Answered {
    /// Whether the turn waiting on the question received it.
    delivered: bool,
    /// Whether it added a tool to the agent's standing approvals, which every attached client is
    /// then told.
    widened: bool,
}

/// What a session was started from, when a handoff started it.
///
/// Read from the session's `context/seed` once, when the session is held, and kept beside it so an
/// attachment can send the document without borrowing the session, which a running turn may hold.
#[derive(Clone)]
struct SeedNote {
    /// The document the session opened with.
    text: String,
    /// The session the document came from.
    source_session_id: String,
    /// The source's event count at the frontier the document was drawn from.
    source_event_count: u64,
    /// Whether the source session's log records the handoff that made this one.
    ///
    /// Read from the source's log — a `context/handoff` naming this session — whenever a client
    /// attaches, so it is the same answer whichever agent holds the session and however long ago
    /// the handoff was. `false` when the source does not record it or cannot be read: the field
    /// claims only what was seen.
    back_link_recorded: bool,
}

/// A session claimed for writing, released when the agent lets the session go.
///
/// Dropping it releases the claim, which is why it is a field of [`Held`] rather than something
/// a caller is expected to remember: every path that lets a session go — an idle eviction, a
/// failed hold, a shutdown — drops the entry, and a claim that outlived its holder would refuse
/// the next writer for as long as this process runs.
struct Claim {
    /// The store the claim lives in.
    store: StoreHandle,
    /// The session it is about.
    id: SessionId,
    /// Whether this claim is the one to release.
    ///
    /// A claim that lost a race to hold the same session is *disarmed* rather than released,
    /// because a claim is one file per session and the loser's release would remove the
    /// winner's. A claim records a process, not a claimant.
    armed: Cell<bool>,
}

impl Claim {
    /// Marks the claim as one this process no longer needs to release.
    fn disarm(&self) {
        self.armed.set(false);
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.armed.get() {
            self.store.release_lock(&self.id);
        }
    }
}

/// A session an agent is holding open.
struct Held {
    /// The store key, kept here so a listing never has to borrow the session for it.
    id: SessionId,
    /// The conversation.
    session: RefCell<Session>,
    /// The name a user gave it, if any.
    ///
    /// A cache of what the store says, not a fact: a rename is written straight to the store
    /// by a command that knows nothing about the agent holding the session, so every report
    /// the agent makes about a session refreshes this first — see [`Registry::refresh_name`].
    name: RefCell<Option<String>>,
    /// What a listing shows about it.
    headline: RefCell<Headline>,
    /// The session's current goal, cached like the headline.
    ///
    /// Cached rather than read from the session on demand for the same reason the headline
    /// is: a turn borrows the session for its whole duration, and an attachment may happen
    /// while one is running, so the goal a client is shown on attaching has to be readable
    /// without touching the session. Refreshed wherever the session is, which is after a
    /// turn and after a goal change.
    goal: RefCell<Option<GoalInfo>>,
    /// One queue per attached client, with the id that connection unsubscribes by.
    viewers: RefCell<Vec<(u64, mpsc::Sender<Frame>)>>,
    /// Whether a turn is running, or a goal change is being written. One at a time, because
    /// each of them borrows the session across an await — see [`apply_goal`].
    busy: Cell<bool>,
    /// Whether the running turn has been asked to stop.
    ///
    /// A flag the turn reads rather than a notification it waits on, because there is
    /// nothing for a queued signal to say that the flag does not: the turn looks between
    /// steps and between the tokens of a response, and either it has been asked to stop or
    /// it has not. Cleared when a turn starts, so a request that arrived a moment after the
    /// last turn ended cannot stop the next one before it begins.
    stop: Cell<bool>,
    /// Wakes whatever is waiting on [`Held::stop`]: a maintenance draft's model call, which has no
    /// steps or tokens to look between while a provider is silent.
    stop_wake: Notify,
    /// The viewer whose maintenance draft holds the session, while one does.
    ///
    /// A draft is one connection's request, so only that connection's interrupt stops it: another
    /// viewer pressing `Esc` has no draft of its own running and no reason to cancel someone
    /// else's. A turn is the session's and any viewer may stop it, so this is `None` for a turn.
    drafting: Cell<Option<u64>>,
    /// The claim this agent holds on the session, for as long as it holds the session.
    ///
    /// `None` only where no store is involved at all: the unit tests build a bare `Held` to
    /// exercise the bookkeeping of who is watching, and a `Registry` — which is the only thing
    /// that makes one — always claims first.
    claim: Option<Claim>,
    /// The frames of the turn in progress, so a client that attaches in the middle of one
    /// can be shown the whole turn rather than its tail.
    ///
    /// This is exactly the part of the turn the store does not have yet, and no more. A legacy
    /// session's log is written when a turn ends, so its backlog is the whole running turn and
    /// is cleared the moment the turn is saved; a managed session checkpoints as it runs, and
    /// each checkpoint retires the segments it covers. Every segment is tagged with the turn and
    /// step it came from, which is what a checkpoint is matched against, and with its frame id.
    /// Adjacent deltas are folded together as they arrive, which bounds this by the number of
    /// *segments* a turn has rather than by the number of tokens it streamed.
    turn: RefCell<Vec<BacklogSegment>>,
    /// This stream's identity, fixed when the session is held.
    ///
    /// Frame ids mean something only inside one epoch: they start again when a session is let go
    /// and held again, or when the agent restarts, and a client refuses a frame from another one.
    epoch: String,
    /// The last frame id this session assigned.
    ///
    /// Assigned by the session rather than per viewer, so every client watching sees the same id
    /// for the same frame, and the watermark an attachment is given is this.
    frame_seq: Cell<u64>,
    /// What the store holds: the durable frontier.
    ///
    /// Moved by a legacy session's terminal save, by an acknowledged checkpoint, and by an idle
    /// change that was recorded — always in the same no-await step that retires the backlog it
    /// covers, so an attachment never sees one moved without the other.
    frontier: RefCell<ContextFrontier>,
    /// The checkpoint and context runtime a managed body runs through, once bound.
    ///
    /// Bound after the claim is taken and kept for as long as the session is held, because the
    /// checkpoint remembers the stored identity the next commit must replace: a fresh binding per
    /// turn would forget it.
    managed: RefCell<Option<Rc<Binding>>>,
    /// The context status a turn, a read or a reset last published.
    ///
    /// What a status read during a turn is answered from: the turn holds the session, and a
    /// reader asking how its context stands has asked nothing a turn needs to refuse.
    context: RefCell<Option<Published>>,
    /// Why this session may not take another turn, when a checkpoint left it somewhere nothing
    /// should be built on.
    ///
    /// Set when an interrupted turn could not be closed, or when the outcome of a commit could
    /// not be settled; a reset that is saved clears it, and so does letting the session go.
    quarantine: RefCell<Option<String>>,
    /// Approval questions this session is waiting on, keyed by the id sent to clients.
    ///
    /// The sender is how a client's answer reaches the turn: `Request::Approve` looks the
    /// id up here and delivers the decision. Dropping the map — which happens when the
    /// session is let go, and when a turn ends with a question still open — is what makes
    /// a question nobody answers a *denial* rather than a hang: the approver's receiver
    /// ends and it reports `Unavailable`.
    approvals: RefCell<BTreeMap<String, Question>>,
    /// The usage of the newest assistant message that reported one: what the last model request
    /// cost, and how much of it the provider served from cache.
    ///
    /// Cached for the same reason as the goal: a step's status is published while the turn holds
    /// the session. Refreshed with the session, and moved by every usage record a turn reports.
    last_usage: Cell<Option<Usage>>,
    /// The event count of the session's active compaction marker, when one exists.
    ///
    /// Cached for the same reason as the headline: an attachment reads it without borrowing the
    /// session.
    compaction: Cell<Option<u64>>,
    /// The handoff this session was started from, when it was.
    seed: RefCell<Option<SeedNote>>,
    /// Tools a client has granted for this session with an *always* answer.
    ///
    /// Session state rather than agent state, because the grant was given about this
    /// conversation: a second session on the same agent is a different person's trust. It
    /// lives as long as the held session, which is what "for this session" means.
    approved: RefCell<BTreeSet<ToolName>>,
    /// The next approval question's id, so ids stay unique even across turns.
    approval_seq: Cell<u64>,
    /// When it was last used, for letting an idle session go.
    touched: Cell<u64>,
    /// How many connections have opened this session and not yet attached to it.
    ///
    /// Counted by [`Opening`]. A session between being found and being watched is idle and
    /// unwatched by every other measure, which is exactly what another connection's `hold`
    /// lets go to make room — so it has to be told apart from one nobody wants.
    opening: Cell<usize>,
}

/// A session a connection has opened and is about to attach to.
///
/// Opening awaits between finding the session and registering the viewer: the name is read
/// back from the store, and a managed body is bound to its checkpoint. During those awaits the
/// session had no viewer and no turn, so a second connection that needed room could let it go.
/// The first was then attached to a session the agent no longer held — absent from every
/// listing, loaded a second time by anyone who asked for it, the two copies writing one log —
/// and its claim went with whichever copy was dropped first. While one of these exists the
/// session is not a candidate, and it stops counting the moment it is dropped, attached or not.
struct Opening(Rc<Held>);

impl Opening {
    /// Marks `held` as being opened. Call with no await since the session was found or held.
    fn of(held: &Rc<Held>) -> Self {
        held.opening.set(held.opening.get().saturating_add(1));
        Self(Rc::clone(held))
    }

    /// The session being opened.
    const fn held(&self) -> &Rc<Held> {
        &self.0
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        let before = self.0.opening.get();
        assert!(before > 0, "an opening that is ending was counted");
        self.0.opening.set(before.saturating_sub(1));
    }
}

impl Held {
    /// Holds `session`, whose stored copy — if it has one — is exactly this.
    ///
    /// The frontier is the whole session, because every caller holds a session it has just
    /// loaded from the store or one the store does not have yet: a new session's frontier is its
    /// empty log, which a client reads as "nothing to read" rather than as a file to verify.
    fn new(
        session: Session,
        name: Option<String>,
        claim: Option<Claim>,
        epoch: String,
        touched: u64,
    ) -> Self {
        let frontier = context::frontier_of(&session);
        let seed = session.log().events().get(1).and_then(|event| match event {
            SessionEvent::ContextSeed { payload } => Some(SeedNote {
                text: payload.text.clone(),
                source_session_id: payload.source_session_id.clone(),
                source_event_count: payload.source_frontier.event_count,
                // Not known until the source is read, which `Registry::refresh_back_link` does
                // before any client is told.
                back_link_recorded: false,
            }),
            _ => None,
        });
        let held = Self {
            id: session.id().clone(),
            claim,
            headline: RefCell::new(Headline::default()),
            goal: RefCell::new(None),
            session: RefCell::new(session),
            name: RefCell::new(name),
            turn: RefCell::new(Vec::new()),
            epoch,
            frame_seq: Cell::new(0),
            frontier: RefCell::new(frontier),
            managed: RefCell::new(None),
            context: RefCell::new(None),
            quarantine: RefCell::new(None),
            viewers: RefCell::new(Vec::new()),
            busy: Cell::new(false),
            stop: Cell::new(false),
            stop_wake: Notify::new(),
            drafting: Cell::new(None),
            approvals: RefCell::new(BTreeMap::new()),
            approved: RefCell::new(BTreeSet::new()),
            approval_seq: Cell::new(0),
            compaction: Cell::new(None),
            last_usage: Cell::new(None),
            seed: RefCell::new(seed),
            touched: Cell::new(touched),
            opening: Cell::new(0),
        };
        held.refresh(&held.session.borrow());
        held
    }

    /// Describes the session for a client.
    fn info(&self) -> SessionInfo {
        let headline = self.headline.borrow();
        SessionInfo {
            session: self.id.as_str().to_owned(),
            name: self.name.borrow().clone(),
            title: headline.title.clone(),
            events: headline.events,
            busy: self.busy.get(),
            viewers: self.viewers.borrow().len(),
        }
    }

    /// Replaces the cached name.
    ///
    /// The store is the authority on what a session is called, so this is called with what
    /// the store answered rather than with what a caller believes: a name read from disk that
    /// has since been removed clears the cache, which is what makes a rename visible here.
    fn set_name(&self, name: Option<String>) {
        *self.name.borrow_mut() = name;
    }

    /// The `Seeded` frame for this session, when a handoff started it.
    fn seeded(&self) -> Option<Frame> {
        let name = self.name.borrow().clone();
        self.seed.borrow().as_ref().map(|seed| Frame::Seeded {
            name,
            text: seed.text.clone(),
            source_session_id: seed.source_session_id.clone(),
            source_event_count: seed.source_event_count,
            back_link_recorded: seed.back_link_recorded,
        })
    }

    /// Records whether the back-link to this session's handoff source was written.
    fn set_back_link(&self, recorded: bool) {
        if let Some(seed) = self.seed.borrow_mut().as_mut() {
            seed.back_link_recorded = recorded;
        }
    }

    /// The session this one was seeded from, when a handoff started it.
    fn seed_source(&self) -> Option<SessionId> {
        self.seed
            .borrow()
            .as_ref()
            .map(|seed| SessionId::new(seed.source_session_id.clone()))
    }

    /// Asks whatever is running in this session to stop, and wakes a draft waiting on a model.
    fn request_stop(&self) {
        self.stop.set(true);
        self.stop_wake.notify_waiters();
    }

    /// Answers every open approval question as unavailable, so the call it was about is denied.
    ///
    /// What an interrupt does to a turn waiting on a person: the question is not left open for a
    /// client to answer later, and nothing is decided for it either. A refused call ends the step,
    /// and the stop the interrupt set ends the turn with [`TurnEnd::Interrupted`]. Every viewer
    /// sees the question leave the way one answered elsewhere does: the frames after it are the
    /// call's denial.
    fn deny_approvals(&self) {
        let open = core::mem::take(&mut *self.approvals.borrow_mut());
        for (_, question) in open {
            // A receiver that is gone was the turn's own, and it has already moved on.
            let _ = question.sender.send(ApprovalOutcome::Unavailable);
        }
    }

    /// Returns whether `viewer` is still being sent this session's frames.
    fn is_watching(&self, viewer: u64) -> bool {
        self.viewers.borrow().iter().any(|(id, _)| *id == viewer)
    }

    /// Detaches a client.
    ///
    /// When the last one goes, any open approval question goes with it: nobody is left to
    /// answer it, and the waiting turn is denied rather than left waiting for a client that
    /// has closed the window.
    fn unview(&self, viewer: u64) {
        self.retain_viewers(|(id, _)| *id != viewer);
    }

    /// Keeps the viewers `keep` answers for and detaches the rest.
    ///
    /// The one place a viewer leaves the list, whatever the reason — a connection that ended,
    /// a queue whose reader has gone, a client that did not make room for a frame it had to
    /// see. Each of those used to remove its own way, and only the first abandoned the open
    /// questions: a session whose last viewer was dropped for falling behind kept a question
    /// open that nobody was attached to answer, and the turn waited on it for ever. Emptying
    /// the list is one fact, so it has one consequence.
    fn retain_viewers(&self, keep: impl FnMut(&(u64, mpsc::Sender<Frame>)) -> bool) {
        let emptied = {
            let mut viewers = self.viewers.borrow_mut();
            viewers.retain(keep);
            viewers.is_empty()
        };
        if emptied {
            self.abandon_approvals();
        }
    }

    /// Refreshes the cached headline and goal from the session.
    fn refresh(&self, session: &Session) {
        self.compaction.set(session.compaction_boundary());
        *self.headline.borrow_mut() = Headline {
            title: session.title(),
            events: u64::try_from(session.event_count()).unwrap_or(u64::MAX),
        };
        *self.goal.borrow_mut() = session.goal().as_ref().map(wire_goal);
        self.last_usage.set(session.last_reported_usage().copied());
    }

    /// Assigns the next frame id in this session's stream.
    fn next_frame_id(&self) -> u64 {
        let next = self.frame_seq.get().saturating_add(1);
        self.frame_seq.set(next);
        assert!(
            next > 0,
            "frame ids start at one, so zero is a watermark before any frame"
        );
        next
    }

    /// Records one frame of the turn in progress, under the id it was assigned.
    ///
    /// Two adjacent deltas of the same kind in the same step are one piece of text however
    /// they were divided, so they are folded here, and the segment takes the newer id: a client
    /// replays the same answer either way, and this keeps a long turn from being thousands of
    /// frames in memory. Everything else is pushed as it came, because the order of a turn is
    /// the turn.
    fn keep(&self, frame_id: u64, turn: Option<u64>, step: Option<u64>, frame: &Frame) {
        let mut kept = self.turn.borrow_mut();
        if let Some(last) = kept.last_mut()
            && last.turn == turn
            && last.step == step
        {
            let folded = match (&mut last.frame, frame) {
                (Frame::Text { delta: held }, Frame::Text { delta: more })
                | (Frame::Reasoning { delta: held }, Frame::Reasoning { delta: more }) => {
                    held.push_str(more);
                    true
                }
                _ => false,
            };
            if folded {
                assert!(
                    frame_id > last.frame_id,
                    "a folded delta is newer than its segment"
                );
                last.frame_id = frame_id;
                return;
            }
        }
        kept.push(BacklogSegment {
            frame_id,
            turn,
            step,
            frame: frame.clone(),
        });
    }

    /// Returns the segments of the turn in progress, oldest first.
    fn turn_frames(&self) -> Vec<BacklogSegment> {
        self.turn.borrow().clone()
    }

    /// Where this session's stream stands now: its epoch, its watermark, and what is durable.
    fn mark(&self) -> StreamMark {
        StreamMark {
            stream_epoch: self.epoch.clone(),
            stream_watermark: self.frame_seq.get(),
            frontier: wire_frontier(&self.frontier.borrow()),
            compaction_boundary: self.compaction.get(),
        }
    }

    /// The envelope of a context frame with id `frame_id`.
    fn envelope(&self, turn: Option<u64>, step: Option<u64>, frame_id: u64) -> ContextEnvelope {
        ContextEnvelope {
            session_id: self.id.as_str().to_owned(),
            stream_epoch: self.epoch.clone(),
            turn,
            step,
            frame_id,
            stream_watermark: frame_id,
            frontier: wire_frontier(&self.frontier.borrow()),
        }
    }

    /// Notes that the whole session has been written down, and what the store now holds.
    ///
    /// Called immediately after a *successful* save and never after a failed one: what the
    /// backlog holds is what the store does not have, so a turn the store failed to record is
    /// exactly what a later client still needs to be caught up with. The frontier moves in the
    /// same step, with no await between, so an attachment sees both or neither.
    fn saved(&self, frontier: ContextFrontier) {
        self.turn.borrow_mut().clear();
        *self.frontier.borrow_mut() = frontier;
    }

    /// Moves the durable frontier to an acknowledged checkpoint's, and retires what it covers.
    ///
    /// A checkpoint never holds an open step, and it is a checkpoint of the whole session as it
    /// was when the commit began. So everything from a step before the one in progress is
    /// covered, and the step in progress is covered exactly when it has already produced
    /// something its records hold — a delta, a call, a result, a usage report — because a step
    /// that has produced output has been opened, and a checkpoint taken while it was open would
    /// have held an open step. Before that, the step's own frames (its number, a trimmed-prompt
    /// notice, a context status) are kept: they describe a request the checkpoint precedes.
    ///
    /// One mutation, no await: the frontier and the backlog cannot be seen out of step, and a
    /// frame produced after this goes into what is left.
    fn checkpointed(&self, frontier: ContextFrontier, at: Position, produced: bool) {
        let before = self.frontier.borrow().event_count;
        if frontier.event_count < before {
            // An older receipt than the one already held moves nothing back: the store holds at
            // least what the newer one said.
            tracing::debug!(
                before,
                after = frontier.event_count,
                "a stale receipt is ignored"
            );
            return;
        }
        self.turn.borrow_mut().retain(|segment| {
            let position = (segment.turn, segment.step);
            !(position < at || (position == at && produced))
        });
        *self.frontier.borrow_mut() = frontier;
        assert!(
            self.frontier.borrow().event_count >= before,
            "the durable frontier only moves forward"
        );
    }

    /// Moves the durable frontier forward without retiring anything.
    ///
    /// For a receipt that does not cover the whole session — the last checkpoint of a turn
    /// whose tail was not saved — whose own retirement already happened as it was reported.
    fn advance(&self, frontier: ContextFrontier) {
        let mut held = self.frontier.borrow_mut();
        if frontier.event_count >= held.event_count {
            *held = frontier;
        }
    }

    /// Refuses further turns in this session, saying why.
    fn quarantine(&self, reason: String) {
        tracing::warn!(session = %self.id.as_str(), %reason, "a session is quarantined");
        *self.quarantine.borrow_mut() = Some(reason);
    }

    /// Returns a question frame for every approval this session is still waiting on.
    ///
    /// Questions are state rather than history. One that has been answered is over and must
    /// not be asked again; one that is still open is blocking the turn, so a client arriving
    /// now is shown it — and can answer it, because the answer is looked up by id here.
    fn open_questions(&self) -> Vec<Frame> {
        self.approvals
            .borrow()
            .iter()
            .map(|(call_id, question)| Frame::Approval {
                call_id: call_id.clone(),
                tool: question.tool.as_str().to_owned(),
                reason: question.reason.clone(),
            })
            .collect()
    }

    /// Opens an approval question and returns the id a client answers with.
    fn ask(
        &self,
        tool: ToolName,
        reason: Option<String>,
        sender: oneshot::Sender<ApprovalOutcome>,
    ) -> String {
        let next = self.approval_seq.get().saturating_add(1);
        self.approval_seq.set(next);
        let call_id = format!("a{next}");
        self.approvals.borrow_mut().insert(
            call_id.clone(),
            Question {
                tool,
                reason,
                sender,
            },
        );
        call_id
    }

    /// Returns whether a tool was granted for this session with an *always* answer.
    fn is_approved(&self, tool: &ToolName) -> bool {
        self.approved.borrow().contains(tool)
    }

    /// Delivers a client's answer, if the question is still open.
    ///
    /// Returns whether it was delivered: the first answer wins, and an answer to a question
    /// another client already settled — or one the turn abandoned — is dropped rather than
    /// reported, because by then there is nothing left to decide.
    ///
    /// A standing answer also records the tool, which is what makes the next call to it run
    /// without asking: for the rest of the session, or — [`Grant::Agent`] — in every session the
    /// agent holds. Recording happens before the answer is delivered, so the turn's next call
    /// already sees it, and even if the receiver is gone: the grant is about the tool, not about
    /// the one call the question named, and a turn that ended a moment before the answer arrived
    /// should still leave the agent remembering what a person granted.
    fn answer(&self, call_id: &str, allow: bool, grant: Grant<'_>) -> Answered {
        let Some(question) = self.approvals.borrow_mut().remove(call_id) else {
            return Answered::default();
        };
        let mut widened = false;
        if allow {
            match grant {
                Grant::Once => {}
                Grant::Session => {
                    self.approved.borrow_mut().insert(question.tool.clone());
                }
                Grant::Agent(runner) => match runner.approve_tool(&question.tool) {
                    Ok(added) => widened = added,
                    // The question named a tool the gate validated, so this is a registry that
                    // lost it since. The session still gets what the person granted it, which is
                    // less than they asked for and never more.
                    Err(error) => {
                        tracing::warn!(%error, "an agent-wide approval could not be recorded");
                        self.approved.borrow_mut().insert(question.tool.clone());
                    }
                },
            }
        }
        let outcome = if allow {
            ApprovalOutcome::AllowedOnce
        } else {
            ApprovalOutcome::Rejected
        };
        Answered {
            delivered: question.sender.send(outcome).is_ok(),
            widened,
        }
    }

    /// Abandons every question still open.
    ///
    /// Called when a turn ends, so a late answer cannot be mistaken for a decision about the
    /// next turn's call: the sender is dropped, the waiting approver sees `Unavailable` and
    /// the call it was about is denied.
    fn abandon_approvals(&self) {
        self.approvals.borrow_mut().clear();
    }
}

/// Every session an agent is holding, and the turns running in them.
struct Registry {
    /// The agent every session belongs to.
    agent: Rc<Agent>,
    /// What this agent calls itself in a session claim.
    ///
    /// A word for a person rather than for a program — the socket it is reachable on — because
    /// the sentence a refused writer reads has to tell them what to do next, and a pid does not.
    owner: String,
    /// The held sessions, by store key, so a listing is ordered by creation.
    held: RefCell<BTreeMap<SessionId, Rc<Held>>>,
    /// Turns still running, so a shutdown can stop them.
    turns: RefCell<JoinSet<()>>,
    /// A monotonic stamp, for least-recently-used order.
    tick: Cell<u64>,
    /// The next viewer id, which is how a connection unsubscribes.
    viewer: Cell<u64>,
    /// How many maintenance drafts this agent has issued, so each draft id is new.
    drafts: Cell<u64>,
    /// What every stream epoch this registry hands out begins with: this process, and when it
    /// started serving.
    ///
    /// A frame id is not kept across a restart, so the epoch has to differ across one even when
    /// the operating system hands the new process the old one's id.
    epoch: String,
}

impl Registry {
    /// Wraps an agent, which will claim the sessions it holds as `owner`.
    fn new(agent: Rc<Agent>, owner: String) -> Self {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        Self {
            agent,
            owner,
            held: RefCell::new(BTreeMap::new()),
            turns: RefCell::new(JoinSet::new()),
            tick: Cell::new(0),
            viewer: Cell::new(0),
            drafts: Cell::new(0),
            epoch: format!("p{}-t{started:x}", std::process::id()),
        }
    }

    /// Returns the next monotonic stamp.
    fn stamp(&self) -> u64 {
        let next = self.tick.get().saturating_add(1);
        self.tick.set(next);
        next
    }

    /// Returns a new id for a maintenance draft: short, and unique for this agent's lifetime.
    fn next_draft_id(&self) -> String {
        let next = self.drafts.get().saturating_add(1);
        self.drafts.set(next);
        format!("d{next}")
    }

    /// Returns the next viewer id.
    fn next_viewer(&self) -> u64 {
        let next = self.viewer.get().saturating_add(1);
        self.viewer.set(next);
        next
    }

    /// Holds a session open, letting idle ones go if the agent holds too many.
    ///
    /// Claiming is what makes a second agent refuse to hold the same conversation rather than
    /// overwrite it, and it happens *before* anything else here: a session this agent cannot
    /// claim must not evict an idle one on its way to failing.
    ///
    /// # Errors
    ///
    /// Returns a message when another live process is writing the session.
    async fn hold(&self, session: Session, name: Option<String>) -> Result<Rc<Held>, String> {
        let id = session.id().clone();
        // Already held: the session is this agent's, and re-claiming it would be claiming it
        // from itself. Answered before the map is touched, so the common case costs nothing.
        if let Some(existing) = self.get(&id) {
            return Ok(existing);
        }
        self.agent
            .store
            .lock(&id, &self.owner)
            .await
            .map_err(|error| error.to_string())?;
        // Room is made *before* the newcomer is in the map, so that the session being
        // opened can never be the one let go. A client would otherwise be handed a
        // conversation the agent no longer held: nothing else could attach to it, a
        // second client would load a second copy of it, and the two would overwrite each
        // other's log.
        self.evict_idle(1);
        let claim = Claim {
            store: Rc::clone(&self.agent.store),
            id: id.clone(),
            armed: Cell::new(true),
        };
        // A stamp of its own in the epoch, so a session let go and held again in this process
        // starts a stream no client can mistake for the one it had.
        let epoch = format!("{}-h{}", self.epoch, self.stamp());
        let entry = Rc::new(Held::new(session, name, Some(claim), epoch, self.stamp()));
        let mut held = self.held.borrow_mut();
        // The map is the authority, not this call. Two connections can reach here with the
        // same session — `open_reference` awaits the store between its check and its insert,
        // and both connections run on the same set — and inserting over the first would
        // leave two holders for one session: the loser's client subscribed to a session
        // nothing else can see, `busy` no longer gating either copy, and both recording the
        // same store key over each other.
        if let Some(existing) = held.get(&id) {
            // Another connection won the race to hold it: both waited on the store between the
            // check above and here. This entry is dropped rather than kept, and its claim is
            // disarmed first — the file it would remove is the *winner's* claim on the very same
            // session, because a claim records a process rather than a holder.
            if let Some(claim) = &entry.claim {
                claim.disarm();
            }
            return Ok(Rc::clone(existing));
        }
        held.insert(id, Rc::clone(&entry));
        drop(held);
        Ok(entry)
    }

    /// Returns the held session with `id`, if it is held.
    fn get(&self, id: &SessionId) -> Option<Rc<Held>> {
        self.held.borrow().get(id).map(Rc::clone)
    }

    /// Re-reads a held session's name from the store.
    ///
    /// A name is a file beside the log, and `nanus sessions name` writes it without telling
    /// the agent — there is nothing to tell it through: the command does not connect to the
    /// link. So the cached name is a *probably* rather than a fact, and everything the agent
    /// *reports* about a held session refreshes it first: a listing, and the attachment that
    /// tells a client which conversation it is in.
    ///
    /// A name that cannot be read leaves the cache alone rather than clearing it: an
    /// unreadable alias is worth a line in the log, not a session that appears nameless until
    /// the next successful read.
    async fn refresh_name(&self, held: &Rc<Held>) {
        match self.agent.store.name_of(&held.id).await {
            Ok(name) => held.set_name(name),
            Err(error) => tracing::warn!(%error, "a session's name could not be read"),
        }
    }

    /// Reads whether a seeded session's source records the handoff that made it.
    ///
    /// The source's own log is the answer: a `context/handoff` naming this session. A source this
    /// agent holds is read from memory, any other from the store; one that cannot be read leaves
    /// the answer `false`, because the frame says only what was seen.
    async fn refresh_back_link(&self, held: &Rc<Held>) {
        let Some(source) = held.seed_source() else {
            return;
        };
        let names_this = |session: &Session| {
            session.log().events().iter().any(|event| {
                matches!(event, SessionEvent::ContextHandoff { payload }
                    if payload.new_session_id == held.id.as_str())
            })
        };
        let recorded = match self.get(&source) {
            // A source running a turn has its session borrowed by that turn, so it is read only
            // when it is free; while it is busy the answer already held stands, because a turn
            // never removes a back-link.
            Some(open) => match open.session.try_borrow() {
                Ok(session) => names_this(&session),
                Err(_) => return,
            },
            None => match self.agent.store.load(&source).await {
                Ok(session) => names_this(&session),
                Err(error) => {
                    tracing::debug!(%error, "a handoff's source could not be read");
                    false
                }
            },
        };
        held.set_back_link(recorded);
    }

    /// Finds the session a reference names, loading it from the store if it is not held.
    ///
    /// A name is resolved by the store and never by matching the agent's cached copy of one:
    /// the store is where a name lives, and a cache that a rename has not reached yet would
    /// otherwise *join the wrong session* — `--resume` on a name that has moved on would open
    /// the conversation it used to belong to. An id the agent is holding is answered without
    /// the store, because an id is a store key rather than an alias.
    ///
    /// # Errors
    ///
    /// Returns a message when the store cannot be read, or nothing answers to the
    /// reference.
    async fn open_reference(&self, reference: &str) -> Result<Opening, String> {
        if let Some(found) = self.get(&SessionId::new(reference)) {
            return Ok(Opening::of(&found));
        }
        let named = match self.agent.store.resolve(reference).await {
            Ok(named) => named,
            Err(error) => return Err(error.to_string()),
        };
        let id = named.unwrap_or_else(|| SessionId::new(reference));
        if let Some(found) = self.get(&id) {
            return Ok(Opening::of(&found));
        }
        let session = self.load_claimed(&id).await?;
        // What a person calls it, so a session resumed by id still shows the name it was
        // given. A name is a convenience, so an unreadable one is worth a line rather than
        // refusing to open the conversation at all.
        let name = match self.agent.store.name_of(&id).await {
            Ok(name) => name,
            Err(error) => {
                tracing::warn!(%error, "a session's name could not be read");
                None
            }
        };
        let held = match self.hold(session, name).await {
            Ok(held) => held,
            Err(error) => {
                self.release_unheld(&id);
                return Err(elsewhere(&error));
            }
        };
        // Counted as being opened before anything else can run: `hold` returns without
        // yielding once the session is in the map, and the binding below awaits.
        let opening = Opening::of(&held);
        // A managed session is bound to its checkpoint under the claim just taken, and whatever
        // a crash left open is closed before anything can be asked of it. A session already held
        // was prepared when it was first held, and this does nothing for it.
        context::prepare(self, &held).await;
        Ok(opening)
    }

    /// Reads a session this agent is not holding, under the agent's claim on it.
    ///
    /// Claimed and *then* read. The copy an agent holds is the one every later turn is built on
    /// and saved from, so it has to be the log as it stands once nobody else can write it: read
    /// first, a writer that finished between the read and the claim had its turn overwritten by
    /// the first save from the stale copy. The read before the claim is only the question of
    /// whether the session exists — claiming creates the directory a claim lives in, and a
    /// mistyped reference should not leave one behind.
    ///
    /// A refused claim is another *agent* writing the same conversation: the reader's answer is
    /// to attach to that one rather than to start a second, so the message says so.
    ///
    /// # Errors
    ///
    /// Returns a message when the session is not there, cannot be read, or is claimed elsewhere.
    async fn load_claimed(&self, id: &SessionId) -> Result<Session, String> {
        let store = &self.agent.store;
        let _exists = store.load(id).await.map_err(|error| error.to_string())?;
        store
            .lock(id, &self.owner)
            .await
            .map_err(|error| elsewhere(&error.to_string()))?;
        match store.load(id).await {
            Ok(session) => Ok(session),
            Err(error) => {
                self.release_unheld(id);
                Err(error.to_string())
            }
        }
    }

    /// Gives back a claim taken for a session that was then not held.
    ///
    /// Only when nothing holds the session: a claim records a process rather than a holder, so
    /// another connection that opened the same session in the meantime is relying on the very
    /// claim this would release.
    fn release_unheld(&self, id: &SessionId) {
        if self.get(id).is_none() {
            self.agent.store.release_lock(id);
        }
    }

    /// Attaches a client to a session and returns the id it unsubscribes by.
    fn view(&self, held: &Rc<Held>, frames: &mpsc::Sender<Frame>) -> u64 {
        let viewer = self.next_viewer();
        held.viewers.borrow_mut().push((viewer, frames.clone()));
        held.touched.set(self.stamp());
        viewer
    }

    /// Describes every held session, most recently used first.
    ///
    /// Names are refreshed from the store first, so a listing shows what a session is called
    /// *now* rather than what it was called when the agent opened it.
    async fn listing(&self) -> Vec<SessionInfo> {
        let sessions: Vec<Rc<Held>> = self.held.borrow().values().map(Rc::clone).collect();
        for held in &sessions {
            self.refresh_name(held).await;
        }
        let mut described: Vec<(u64, SessionInfo)> = sessions
            .iter()
            .map(|entry| (entry.touched.get(), entry.info()))
            .collect();
        described.sort_by_key(|described| std::cmp::Reverse(described.0));
        described.into_iter().map(|(_, info)| info).collect()
    }

    /// Spawns a turn, keeping its handle so a shutdown can stop it.
    fn spawn_turn<F>(&self, task: F)
    where
        F: Future<Output = ()> + 'static,
    {
        let mut turns = self.turns.borrow_mut();
        // Reaped before spawning: a service that has been up for a week has run thousands of
        // turns, and a completed task nobody collects is a slot the set never gives back.
        while turns.try_join_next().is_some() {}
        turns.spawn_local(task);
    }

    /// Tells every attached client what the agent's approval state is now.
    ///
    /// The state is the agent's rather than a session's, so every session's viewers are told;
    /// a client that toggled it and a client watching another conversation then agree about
    /// what the next call will do.
    async fn broadcast_approval(&self, state: ApprovalState) {
        let held: Vec<Rc<Held>> = self.held.borrow().values().map(Rc::clone).collect();
        for entry in held {
            broadcast_agent(&entry, Frame::ApprovalChanged { state }).await;
        }
    }

    /// Tells every attached client which tools the agent now runs without asking in any session.
    ///
    /// Sent to every session's viewers for the same reason the approval state is: the set is the
    /// agent's, and a host recording it in its own configuration may be watching any session.
    async fn broadcast_approved_tools(&self) {
        let tools = approved_tool_names(self.agent.runner());
        let held: Vec<Rc<Held>> = self.held.borrow().values().map(Rc::clone).collect();
        for entry in held {
            let frame = Frame::ApprovedToolsChanged {
                tools: tools.clone(),
            };
            broadcast_agent(&entry, frame).await;
        }
    }

    /// Tells every attached client which model the agent is using now.
    ///
    /// Sent to every session's viewers for the same reason the approval state is: the model is
    /// the agent's, so a client that switched it and a client watching another conversation
    /// have to agree about it.
    async fn broadcast_model(&self, model: &str) {
        let held: Vec<Rc<Held>> = self.held.borrow().values().map(Rc::clone).collect();
        for entry in held {
            broadcast_agent(
                &entry,
                Frame::ModelChanged {
                    model: model.to_owned(),
                },
            )
            .await;
        }
    }

    /// Tells every attached client which reasoning effort the agent is asking for now.
    ///
    /// Sent to every session's viewers for the same reason the approval state and the model are:
    /// it is the agent's, so two clients watching one conversation have to agree about it.
    async fn broadcast_effort(&self, state: EffortState) {
        let held: Vec<Rc<Held>> = self.held.borrow().values().map(Rc::clone).collect();
        for entry in held {
            broadcast_agent(&entry, Frame::EffortChanged { state }).await;
        }
    }

    /// Tells every attached client which provider the agent is talking to now.
    ///
    /// Sent for the same reason the model is: the provider is the agent's, and the model list, the
    /// models' effort steps and their image input change with it, so a client that kept the old
    /// ones would offer models and steps the agent no longer has.
    async fn broadcast_provider(&self, provider: String, plan: String, models: Vec<String>) {
        let model_efforts = self.agent.model_efforts();
        let model_inputs = self.agent.model_inputs();
        let allow_custom_models = self.agent.allows_custom_models();
        let held: Vec<Rc<Held>> = self.held.borrow().values().map(Rc::clone).collect();
        for entry in held {
            broadcast_agent(
                &entry,
                Frame::ProviderChanged {
                    provider: provider.clone(),
                    plan: plan.clone(),
                    models: models.clone(),
                    model_efforts: model_efforts.clone(),
                    model_inputs: model_inputs.clone(),
                    allow_custom_models,
                },
            )
            .await;
        }
    }

    /// Lets idle sessions go until the agent is holding no more than it should.
    ///
    /// `incoming` is how many sessions the caller is about to add. Counting them before
    /// they exist is what keeps the newcomer out of the candidate set — an eviction
    /// policy that can evict the thing it was called to make room for is worse than one
    /// that overshoots its bound.
    fn evict_idle(&self, incoming: usize) {
        loop {
            if self.held.borrow().len().saturating_add(incoming) <= MAX_HELD_SESSIONS {
                return;
            }
            let candidate = {
                let held = self.held.borrow();
                held.values()
                    .filter(|entry| {
                        !entry.busy.get()
                            && entry.viewers.borrow().is_empty()
                            && entry.opening.get() == 0
                    })
                    .min_by_key(|entry| entry.touched.get())
                    .map(|entry| entry.id.clone())
            };
            let Some(id) = candidate else {
                // Everything is in use. The bound yields to the work rather than
                // interrupting a turn or dropping a client's conversation.
                return;
            };
            tracing::debug!(session = %id.as_str(), "letting an idle session go");
            self.held.borrow_mut().remove(&id);
        }
    }
}

/// Translates the domain's turn-end reason into the link's own vocabulary.
///
/// The match is exhaustive on purpose: a reason added to the domain has to be a compile
/// error here, because the alternative is a turn that ends for a reason the interface
/// cannot be told about, and an interface that cannot be told draws it as a completed
/// turn. That failure is the one this field exists to prevent.
impl From<&TurnEndReason> for TurnEnd {
    fn from(reason: &TurnEndReason) -> Self {
        match reason {
            TurnEndReason::Completed => Self::Completed,
            TurnEndReason::Aborted { reason } => Self::Aborted {
                reason: reason.clone(),
            },
            TurnEndReason::Blocked => Self::Blocked,
            TurnEndReason::Error { message } => Self::Error {
                message: message.clone(),
            },
            TurnEndReason::MaxTokens => Self::MaxTokens,
            TurnEndReason::MaxSteps => Self::MaxSteps,
            TurnEndReason::Interrupted => Self::Interrupted,
        }
    }
}

/// Renders the domain's approval policy in the link's vocabulary.
///
/// An exhaustive match, for the same reason [`From<&TurnEndReason> for TurnEnd`] is one: a
/// state the domain grows has to be a compile error here rather than a state the interface
/// silently never shows.
const fn wire_state(policy: ApprovalPolicy) -> ApprovalState {
    match policy {
        ApprovalPolicy::PerCall => ApprovalState::PerCall,
        ApprovalPolicy::Permitted => ApprovalState::Permitted,
        ApprovalPolicy::AllCalls => ApprovalState::AllCalls,
    }
}

/// Renders a reasoning effort in the link's vocabulary.
///
/// An exhaustive match, so a step the ports scale grows cannot quietly fail to cross.
const fn wire_effort(effort: nanus_ports::ReasoningEffort) -> EffortState {
    match effort {
        nanus_ports::ReasoningEffort::None => EffortState::None,
        nanus_ports::ReasoningEffort::Minimal => EffortState::Minimal,
        nanus_ports::ReasoningEffort::Low => EffortState::Low,
        nanus_ports::ReasoningEffort::Medium => EffortState::Medium,
        nanus_ports::ReasoningEffort::High => EffortState::High,
        nanus_ports::ReasoningEffort::XHigh => EffortState::XHigh,
        nanus_ports::ReasoningEffort::Max => EffortState::Max,
    }
}

/// Renders a model's image input in the link's vocabulary.
///
/// An exhaustive match, so a state the ports grow is a decision made here rather than one a
/// client is left to guess at. Unknown crosses as the absence it is, never as `false`: a model
/// with no evidence either way is not a text-only model.
const fn wire_images(support: nanus_ports::ImageInputSupport) -> Option<bool> {
    match support {
        nanus_ports::ImageInputSupport::Supported => Some(true),
        nanus_ports::ImageInputSupport::Unsupported => Some(false),
        nanus_ports::ImageInputSupport::Unknown => None,
    }
}

/// Renders a goal phase in the link's vocabulary.
///
/// An exhaustive match, so a phase the domain grows is a compile error here rather than a
/// phase the interface silently never shows — the rule [`wire_state`] and [`wire_effort`]
/// already follow.
const fn wire_phase(phase: GoalPhase) -> GoalState {
    match phase {
        GoalPhase::Active => GoalState::Active,
        GoalPhase::Paused => GoalState::Paused,
        GoalPhase::Complete => GoalState::Complete,
        GoalPhase::Abandoned => GoalState::Abandoned,
    }
}

/// Renders a domain goal in the link's vocabulary.
///
/// Only the goal itself crosses, never anything the session holds around it: an interface
/// draws an objective, its phase, and when it changed.
fn wire_goal(goal: &Goal) -> GoalInfo {
    GoalInfo {
        objective: goal.objective().to_owned(),
        state: wire_phase(goal.phase()),
        revision: goal.revision(),
        created_at_ms: goal.created_at_ms(),
        updated_at_ms: goal.updated_at_ms(),
        note: goal.note().map(str::to_owned),
    }
}

/// Reads the link's effort into the ports vocabulary.
const fn domain_effort(state: EffortState) -> nanus_ports::ReasoningEffort {
    match state {
        EffortState::None => nanus_ports::ReasoningEffort::None,
        EffortState::Minimal => nanus_ports::ReasoningEffort::Minimal,
        EffortState::Low => nanus_ports::ReasoningEffort::Low,
        EffortState::Medium => nanus_ports::ReasoningEffort::Medium,
        EffortState::High => nanus_ports::ReasoningEffort::High,
        EffortState::XHigh => nanus_ports::ReasoningEffort::XHigh,
        EffortState::Max => nanus_ports::ReasoningEffort::Max,
    }
}

/// The providers this build offers, with the plans each has.
///
/// Read from the composition's provider table so the interface offers exactly what the agent would
/// accept: a provider named in the modal is one a switch can resolve, and a plan marked refused is
/// one this build would not honour.
fn provider_catalogue(switch: Option<&ProviderSwitch>) -> Vec<ProviderInfo> {
    if let Some(switch) = switch {
        return switch
            .catalogue()
            .into_iter()
            .map(|entry| ProviderInfo {
                name: entry.name,
                credential_env: entry.credential_env,
                plans: entry
                    .plans
                    .into_iter()
                    .map(|plan| PlanInfo {
                        name: plan.name,
                        model: plan.model,
                        refused: plan.refused,
                    })
                    .collect(),
            })
            .collect();
    }
    Provider::ALL
        .iter()
        .map(|provider| ProviderInfo {
            name: provider.name().to_owned(),
            credential_env: provider.env_var().to_owned(),
            plans: provider
                .plans()
                .iter()
                .map(|plan| PlanInfo {
                    name: plan.name.to_owned(),
                    model: plan.model.map(str::to_owned),
                    refused: plan.refusal.map(str::to_owned),
                })
                .collect(),
        })
        .collect()
}

/// Names the tools the runner approves for every session, in name order, as the link sends them.
fn approved_tool_names(runner: &AgentRunner) -> Vec<String> {
    runner
        .approved_tools()
        .iter()
        .map(|tool| tool.as_str().to_owned())
        .collect()
}

/// Reads the link's approval state into the domain's vocabulary.
///
/// An exhaustive match, for the same reason [`wire_state`] is one: a state the link grows has
/// to be a compile error here rather than a state the agent silently never applies.
const fn domain_policy(state: ApprovalState) -> ApprovalPolicy {
    match state {
        ApprovalState::PerCall => ApprovalPolicy::PerCall,
        ApprovalState::Permitted => ApprovalPolicy::Permitted,
        ApprovalState::AllCalls => ApprovalPolicy::AllCalls,
    }
}

/// Asks the clients attached to a session to approve one call.
///
/// The link's answerer, and the reason the approval gate means something when a person is
/// watching: the question goes to every client attached to the session as a
/// [`Frame::Approval`], and the turn waits for the first [`Request::Approve`] that names it.
///
/// Nobody attached is [`ApprovalOutcome::Unavailable`], which the loop treats as a denial —
/// a service with no client, or a turn nobody is watching, fails closed rather than
/// proceeding on an answer that never came.
struct LinkApprover<'a> {
    /// The session whose viewers are asked.
    held: &'a Held,
}

impl Approver for LinkApprover<'_> {
    fn decide(&self, request: ApprovalRequest) -> nanus_ports::LocalBoxFuture<'_, ApprovalOutcome> {
        Box::pin(async move {
            // A tool already granted for this session is not a question any more: an
            // "always" answer recorded it, and asking again would be asking a person the
            // same thing they have already answered once.
            if self.held.is_approved(&request.tool) {
                return ApprovalOutcome::AllowedOnce;
            }
            // Asked before the question is queued, so a turn with nobody watching does not
            // put a frame nowhere and wait for an answer that cannot arrive.
            if self.held.viewers.borrow().is_empty() {
                return ApprovalOutcome::Unavailable;
            }
            let (sender, receiver) = oneshot::channel();
            let call_id = self
                .held
                .ask(request.tool.clone(), request.reason.clone(), sender);
            broadcast_awaited(
                self.held,
                Frame::Approval {
                    call_id: call_id.clone(),
                    tool: request.tool.as_str().to_owned(),
                    reason: request.reason.clone(),
                },
                None,
            )
            .await;
            // A question that reached nobody is one that cannot be answered, and without
            // this check the turn would wait for a client the broadcast just detached.
            if self.held.viewers.borrow().is_empty() {
                self.held.approvals.borrow_mut().remove(&call_id);
                return ApprovalOutcome::Unavailable;
            }
            // A closed receiver means the sender was dropped: the session was let go, or
            // the turn abandoned its questions. Either way nobody decided.
            let outcome = receiver.await.unwrap_or(ApprovalOutcome::Unavailable);
            self.held.approvals.borrow_mut().remove(&call_id);
            outcome
        })
    }
}

/// Runs one turn in a held session and tells everyone watching.
///
/// The session is borrowed for the whole turn, which is why exactly one turn may run at a
/// time in it and why everything a listing shows is cached outside.
///
/// Two paths, chosen by the body the session is written as. A legacy body runs the turn as it
/// always has and is recorded once it ends. A managed body runs through the checkpoint bound to
/// it, which saves *while the turn runs*, and is never saved here: the runner says how far its
/// checkpoints got, and the ending is decided from that and from nothing else.
// The borrow is the design rather than an oversight: a turn needs `&mut`, and `Held::busy`
// is what keeps a second one from starting while it holds. Everything a listing or an
// attachment needs is cached outside the borrow, so no other path can reach it.
#[allow(clippy::await_holding_refcell_ref)]
async fn run_turn(agent: &Agent, held: &Rc<Held>, text: String, turn: u64) {
    let mut session = held.session.borrow_mut();
    let managed = session
        .is_managed_body()
        .then(|| held.managed.borrow().clone());
    let ending = match managed {
        None => {
            let outcome = {
                // Scoped rather than dropped: the bridge borrows the session only for as long
                // as the turn runs, so a frame it queues cannot overtake the ending.
                let mut progress = Broadcast::new(held, turn);
                // The approver borrows the session too — for its viewers rather than its log —
                // so it is built here and lives exactly as long as the turn that may ask
                // through it.
                let approver = LinkApprover { held };
                agent
                    .runner()
                    .run_turn(&mut session, &text, &mut progress, Some(&approver))
                    .await
            };
            // A question still open when the turn ended belongs to a turn that is over.
            // Abandoning it drops the sender, so a late answer cannot be read as a decision
            // about the next turn's call.
            held.abandon_approvals();
            legacy_ending(agent, held, &session, outcome).await
        }
        Some(Some(binding)) => {
            let run = {
                let mut progress = Broadcast::new(held, turn);
                let approver = LinkApprover { held };
                let host = TurnHost {
                    approver: Some(&approver),
                    control: None,
                    runtime: binding.runtime(),
                };
                agent
                    .runner()
                    .run_turn_with_runtime(&mut session, &text, &mut progress, host)
                    .await
            };
            held.abandon_approvals();
            context::managed_ending(held, &session, run, &binding).await
        }
        // Refused before the turn starts, so this is a race the reservation already closed —
        // but a managed body must never fall back to the legacy save, so it is answered here
        // rather than assumed away.
        Some(None) => Frame::Failed {
            message: String::from(
                "this session's managed context is not bound to its store; nothing was run",
            ),
        },
    };

    // Settled before the ending goes out, so a client that sees the ending and then asks
    // what is running is told the truth. A goal the model changed is not announced here: it
    // went out as it happened, through the progress bridge, between the call that made it and
    // that call's result.
    held.refresh(&session);
    drop(session);
    held.busy.set(false);
    broadcast_end(held, ending).await;
}

/// Records a legacy turn and decides how it ends: exactly the path every session had before
/// managed context.
async fn legacy_ending(
    agent: &Agent,
    held: &Held,
    session: &Session,
    outcome: Result<RunOutcome, BundleError>,
) -> Frame {
    match outcome {
        // The reason travels with the ending. A turn that closed at its step budget is
        // not a completed turn, and only the reason says so: without it the interface
        // draws the last thing the model happened to say as though it were an answer.
        Ok(result) => match agent.record(session).await {
            // Cleared with no await in between, so the backlog and the log cannot both be
            // behind or ahead: a client attaching at any instant sees the turn either in the
            // store or in the backlog, and never in both and never in neither.
            Ok(()) => {
                held.saved(context::frontier_of(session));
                Frame::Done {
                    answer: result.answer,
                    reason: TurnEnd::from(&result.reason),
                }
            }
            Err(error) => Frame::Failed {
                message: format!("the session could not be recorded: {error}"),
            },
        },
        // A turn that failed is still worth recording: what the model said before it
        // failed is what the next attempt has to work from, and a conversation that
        // silently forgot its own failure would repeat it.
        Err(error) => {
            match agent.record(session).await {
                // Cleared here for the same reason and in the same place: a turn that failed
                // is still written down, and once it is, the log has it.
                Ok(()) => held.saved(context::frontier_of(session)),
                Err(recorded) => tracing::warn!(%recorded, "a failed turn could not be recorded"),
            }
            Frame::Failed {
                message: error.to_string(),
            }
        }
    }
}

/// Forwards the loop's progress to every client attached to a session.
struct Broadcast<'a> {
    /// The session whose viewers are watching.
    held: &'a Held,
    /// When the step now running issued its request, if one is in flight.
    ///
    /// The loop reports a step starting and then a usage record when the request
    /// finishes, and the difference is the request's *active* time: tool calls run after
    /// usage is reported, and the idle between turns never enters it. The instant is
    /// taken here rather than in the loop because the frame that carries the duration is
    /// produced here, which keeps the loop's [`Progress`] contract about what happened
    /// rather than about how long it took.
    started: Option<Instant>,
    /// When the server began answering this step's request, if it announced that it had.
    ///
    /// The far side of the split a reader's wait can be divided at: everything before this is
    /// reaching the server and being answered at all, and everything after it is the server's own
    /// work. `None` from a provider that does not report it, which is a blank rather than a
    /// measurement of no time.
    head: Option<Instant>,
    /// When this step's first generated delta arrived, if any did.
    ///
    /// Taken from every delta callback rather than only from the two that carry something a
    /// reader sees, because a step that answers with a tool call and no prose generates
    /// without calling either of them — and in a coding session that is the ordinary step,
    /// not the exceptional one. Timing only the visible kinds would report the speed of the
    /// steps that happened to talk, which are the long ones.
    first_token: Option<Instant>,
    /// When this step's most recent generated delta arrived.
    ///
    /// The other end of the generation window, and the reason a rate is no longer divided by
    /// the whole request: between the first token and this one the model was generating, and
    /// outside them it was not.
    last_token: Option<Instant>,
    /// The turn this bridge reports, counting from zero.
    turn: u64,
    /// The step the loop last started, or `None` before the first.
    step: Option<u64>,
    /// Whether the step in progress has produced something its records will hold.
    ///
    /// What decides whether a checkpoint covers that step: see [`Held::checkpointed`]. True
    /// before the first step, whose only frame is the prompt, which the loop records before any
    /// checkpoint of the turn can be taken.
    produced: bool,
}

/// Milliseconds between two instants, saturating rather than failing.
///
/// `as_millis` is a `u128`; a request that ran for longer than a `u64` of milliseconds did
/// not happen, so the conversion saturates rather than failing the frame. The subtraction
/// saturates too, because these instants are taken in an order the callbacks imply but that
/// no signature enforces, and a clock read backwards should report a duration of zero rather
/// than a number near `u64::MAX`.
fn millis_between(from: Instant, to: Instant) -> u64 {
    u64::try_from(to.saturating_duration_since(from).as_millis()).unwrap_or(u64::MAX)
}

impl<'a> Broadcast<'a> {
    /// A bridge for turn `turn` of `held`, before its first step.
    const fn new(held: &'a Held, turn: u64) -> Self {
        Self {
            held,
            started: None,
            head: None,
            first_token: None,
            last_token: None,
            turn,
            step: None,
            produced: true,
        }
    }

    /// Where the turn is now.
    const fn position(&self) -> Position {
        (Some(self.turn), self.step)
    }

    /// Records a frame of the turn under a fresh id and queues it for every attached client.
    ///
    /// A client that has gone is dropped here, and one that has fallen behind loses the
    /// frame: the store holds the conversation, so a missing delta costs a re-read rather
    /// than a fact.
    fn push(&self, frame: &Frame) {
        let id = self.held.next_frame_id();
        self.keep_and_send(id, frame);
    }

    /// Records a frame that already carries its id, and queues it for every attached client.
    fn keep_and_send(&self, id: u64, frame: &Frame) {
        // Recorded before it is queued, so the backlog holds every frame any viewer was
        // sent: a client that attaches after this one goes out is caught up with it.
        let (turn, step) = self.position();
        self.held.keep(id, turn, step, frame);
        self.send(frame);
    }

    /// Queues a frame for every attached client without keeping it in the backlog.
    fn send(&self, frame: &Frame) {
        self.held.retain_viewers(|(_, sender)| {
            !matches!(
                sender.try_send(frame.clone()),
                Err(mpsc::error::TrySendError::Closed(_))
            )
        });
    }

    /// Records that the model generated something, whatever it was.
    ///
    /// The three delta callbacks are one event to a clock: what arrived changes what a reader
    /// sees and nothing about when it arrived. Both ends of the window are written here so
    /// that a step either has a measurable generation window or has none, and never half of
    /// one.
    fn note_token(&mut self) {
        // Anything generated is held by the step's records once the step settles.
        self.produced = true;
        let now = Instant::now();
        if self.first_token.is_none() {
            self.first_token = Some(now);
        }
        self.last_token = Some(now);
    }

    /// Starts the clock for the request a step is about to issue.
    ///
    /// All three instants are cleared together rather than only the one the last usage record
    /// consumed. A request that generated nothing leaves its first and last token unread, and
    /// clearing only `started` would let the next step inherit them and report a generation
    /// window belonging to the step before it — which is a wrong number presented as a
    /// measurement rather than as an absence.
    fn start_request(&mut self) {
        self.started = Some(Instant::now());
        self.head = None;
        self.first_token = None;
        self.last_token = None;
    }
}

impl Progress for Broadcast<'_> {
    fn text(&mut self, delta: &str) {
        self.note_token();
        self.push(&Frame::Text {
            delta: delta.to_owned(),
        });
    }

    fn reasoning(&mut self, delta: &str) {
        self.note_token();
        self.push(&Frame::Reasoning {
            delta: delta.to_owned(),
        });
    }

    fn tool_call(&mut self, _delta: &str) {
        // The delta is the loop's to assemble and nothing here forwards it: a reader is told
        // about a call as a call, once the step has decided to run it. What this observer
        // wants is only that the model generated, which for a tool-call step is the only
        // evidence there is.
        self.note_token();
    }

    fn step_started(&mut self, step: u32) {
        self.start_request();
        // A new step has produced nothing yet, so a checkpoint taken before its request — the
        // intent a managed request is saved with — leaves its frames in the backlog.
        self.step = Some(u64::from(step));
        self.produced = false;
        self.push(&Frame::Step { step });
    }

    fn response_head(&mut self) {
        // Taken once. A provider that repeated the announcement would otherwise move the
        // boundary later and quietly shorten the part of the wait it is meant to measure.
        if self.head.is_none() {
            self.head = Some(Instant::now());
        }
    }

    fn tool_started(
        &mut self,
        call_id: &ToolCallId,
        name: &ToolName,
        arguments: &serde_json::Value,
    ) {
        // The id travels with the frame so a watcher can pair the call with the `ToolDone`
        // that answers it: the frames of a step's calls all go out before its results, and
        // the results go out in the order the tools finished rather than the order they
        // were asked for.
        self.produced = true;
        self.push(&Frame::Tool {
            call_id: Some(call_id.as_str().to_owned()),
            name: name.as_str().to_owned(),
            arguments: arguments.clone(),
        });
    }

    fn tool_finished(&mut self, call_id: &ToolCallId, name: &ToolName, is_error: bool) {
        self.produced = true;
        self.push(&Frame::ToolDone {
            call_id: Some(call_id.as_str().to_owned()),
            name: name.as_str().to_owned(),
            error: is_error,
        });
    }

    fn cancelled(&self) -> bool {
        self.held.stop.get()
    }

    /// Tells every viewer the model changed the goal, where in the turn it did.
    ///
    /// Pushed like the tool frames it sits between, and recorded in the backlog with them, so a
    /// client that attaches later in the turn reads it in the same place a replay of the log
    /// puts it. The cache is moved too: it is what an attachment and a status read are answered
    /// from, and a cache that waited for the turn to end would answer both with the goal the
    /// backlog it came with had already replaced.
    fn goal_changed(&mut self, goal: Option<&Goal>) {
        let goal = goal.map(wire_goal);
        self.held.goal.borrow_mut().clone_from(&goal);
        self.produced = true;
        self.push(&Frame::Goal { goal });
    }

    /// Publishes the status a managed step's request was prepared under, and tells every viewer.
    ///
    /// Kept as the session's published snapshot — what a status read during the turn is
    /// answered from — and in the backlog, as part of the step it describes.
    fn context_status(&mut self, status: &ContextStatus) {
        let (turn, step) = self.position();
        *self.held.context.borrow_mut() = Some(Published {
            status: status.clone(),
            turn,
            step,
        });
        let id = self.held.next_frame_id();
        let frame = Frame::ContextStatus {
            envelope: self.held.envelope(turn, step, id),
            payload: Box::new(context::wire_status(
                status,
                self.held.last_usage.get().as_ref(),
            )),
        };
        self.keep_and_send(id, &frame);
    }

    /// Tells every viewer a context decision settled.
    ///
    /// A decision is written into the log as a record, so it belongs to the step it settled in
    /// and is retired with it.
    fn context_decision(&mut self, decision: &ContextDecision) {
        self.produced = true;
        let (turn, step) = self.position();
        let id = self.held.next_frame_id();
        let frame = Frame::ContextDecision {
            envelope: self.held.envelope(turn, step, id),
            payload: context::wire_decision(decision),
        };
        self.keep_and_send(id, &frame);
    }

    /// Moves the durable frontier, retires what the checkpoint covers, and tells every viewer.
    ///
    /// The retirement and the frontier move together, synchronously, before the loop can report
    /// anything else; the frame that follows is not kept, because a client attaching later is
    /// given the newer frontier directly and reads what it covers from the store.
    fn checkpointed(&mut self, receipt: &CheckpointReceipt) {
        let at = self.position();
        self.held
            .checkpointed(receipt.frontier.clone(), at, self.produced);
        let id = self.held.next_frame_id();
        let frame = Frame::Checkpoint {
            envelope: self.held.envelope(at.0, at.1, id),
            payload: context::wire_receipt(receipt),
        };
        self.send(&frame);
    }

    /// Reports that this step's prompt had part of the conversation dropped.
    ///
    /// Pushed like progress rather than queued like a control frame, and recorded in the backlog
    /// with it: a client that attached after the trim was made is watching the same partial
    /// conversation, so the notice belongs to the turn it happened in.
    fn elided(&mut self, elision: &nanus_domain::Elision) {
        self.push(&Frame::Elided {
            dropped_messages: elision.dropped_messages,
            dropped_turns: elision.dropped_turns,
        });
    }

    fn usage(&mut self, usage: &Usage) {
        // The usage is held by the step's assistant record, so it is the newest one reported. It
        // is cached as it streams, before that record exists: a step that fails after reporting
        // usage still cost what it reports, and the next refresh from the session replaces it
        // with what the log holds.
        self.held.last_usage.set(Some(*usage));
        self.produced = true;
        let now = Instant::now();
        let started = self.started.take();
        let head = self.head.take();
        let first = self.first_token.take();
        let last = self.last_token.take();
        // Both ends of the window are written together or not at all, so one present without
        // the other would mean a callback took a clock reading this code does not take.
        assert!(
            first.is_some() == last.is_some(),
            "a generation window with only one end is not one this observer records"
        );
        // The request ends at its usage record — except when a generated delta arrived after
        // it, which a provider is free to do and which must not make the request end before
        // its own last token. Taking the later of the two is what keeps the three durations
        // addable.
        let end = last.map_or(now, |last| last.max(now));
        // A usage record with no step before it cannot be timed, and reports zero rather than
        // a duration measured from some other request's start.
        let duration_ms = started.map_or(0, |at| millis_between(at, end));
        // Measured from the step's own start, not from the request: the wait is part of what
        // the reader waits for even though it is not part of generation.
        let (ttft_ms, decode_ms) = match (started, first, last) {
            (Some(at), Some(first), Some(last)) => {
                (millis_between(at, first), millis_between(first, last))
            }
            _ => (0, 0),
        };
        // The part of the wait spent reaching the server and being answered at all, before its
        // own work started. Zero when it was not reported, which is the same "not measured" the
        // other durations use: a response head takes longer than a millisecond to cross a
        // network, so a measured zero is not a thing that happens.
        let head_ms = started
            .zip(head)
            .map_or(0, |(at, head)| millis_between(at, head));
        // A step that generated nothing can still have been answered, so the head is not
        // required to sit inside a first-token wait that never happened — but where both exist,
        // the head precedes the token it is measured against.
        assert!(
            first.is_none() || head_ms <= ttft_ms,
            "a response head {head_ms}ms cannot follow the first token at {ttft_ms}ms"
        );
        // The wait, the generation, and whatever followed the last token are disjoint and
        // cover the request, so they cannot exceed it. Asserted rather than clamped because a
        // rate now divides by one of the parts, and parts that could add up to more than the
        // whole would make the rate a claim about arithmetic instead of about the model.
        assert!(
            ttft_ms.saturating_add(decode_ms) <= duration_ms,
            "a request's {ttft_ms}ms wait plus {decode_ms}ms generation exceeds its {duration_ms}ms"
        );
        self.push(&Frame::Usage {
            tokens: usage.total_tokens(),
            completion_tokens: usage.completion_tokens,
            cache_hit_tokens: usage.cache_hit_tokens,
            cache_miss_tokens: usage.cache_miss_tokens,
            duration_ms,
            reasoning_tokens: usage.reasoning_tokens,
            ttft_ms,
            decode_ms,
            head_ms,
        });
    }
}

/// Sends the end of a turn to every attached client, waiting for room.
///
/// The one frame that is not allowed to be dropped: a client that never learns a turn
/// finished would show it running for ever. A client that does not make room within
/// [`ENDING_TIMEOUT`] is detached instead, because a queue that is not being read is not
/// a client any more.
async fn broadcast_end(held: &Held, frame: Frame) {
    broadcast_awaited(held, frame, None).await;
}

/// Sends a frame every attached client must see, waiting for room.
///
/// The two frames with this treatment are the ending and the prompt that opened the turn.
/// Both are facts a watcher cannot infer from anything else it receives: a client that
/// never learns a turn finished shows it running for ever, and one that never sees the
/// prompt watches an answer to a question it never heard. Progress — deltas, steps, tool
/// names — stays on the droppable path, where a missed frame costs a re-read.
///
/// A client that does not make room within [`ENDING_TIMEOUT`] is detached, and the next
/// request it makes is refused rather than acted on.
///
/// The list of viewers is read once, but every send is awaited, so by the time a later viewer's
/// turn comes the list may be out of date by as many timeouts as there are slow clients ahead of
/// it. In that time a connection can let this session go and attach to another, and its queue is
/// the same queue either way: a frame sent from the stale list would arrive after the other
/// session's `Attached` and be read as part of that session — a turn ending there that never
/// ran, or one that is still running. So each viewer is asked about again at the last moment,
/// and that moment is *after* the room is reserved rather than before the wait for it: the
/// check and the queueing are then one synchronous step, and an attachment, which registers and
/// queues its reply in one synchronous step too, is either wholly before this frame or wholly
/// after it. A viewer that left while its room was being waited for hands the room back.
async fn broadcast_awaited(held: &Held, frame: Frame, except: Option<u64>) {
    broadcast_scoped(held, frame, except, Scope::Session).await;
}

/// Sends a frame about the agent to a session's viewers, waiting for room as
/// [`broadcast_awaited`] does.
///
/// The approval state, the model, the effort and the provider are the agent's, so they are as
/// true in the session a connection moved to as in the one it left, and are sent to every
/// viewer the list was read with. Asking again would be worse rather than safer: the agent's
/// broadcasts walk the held sessions one after another, and a connection that moved to one
/// already told would then be told by neither — and nothing else sends it the provider.
async fn broadcast_agent(held: &Held, frame: Frame) {
    broadcast_scoped(held, frame, None, Scope::Agent).await;
}

/// Whose fact a frame sent to a session's viewers is, which decides whether a viewer that let
/// the session go while the frame was on its way is still sent it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    /// The session's: a prompt, an ending, a question, a checkpoint. A connection's queue is
    /// one queue whatever it watches, so a viewer that left would read it as the next session's.
    Session,
    /// The agent's, and true whichever session the connection is watching now.
    Agent,
}

/// The loop behind [`broadcast_awaited`] and [`broadcast_agent`].
async fn broadcast_scoped(held: &Held, frame: Frame, except: Option<u64>, scope: Scope) {
    let viewers: Vec<(u64, mpsc::Sender<Frame>)> = held.viewers.borrow().clone();
    let mut stale: Vec<u64> = Vec::new();
    let addressed = |viewer: u64| scope == Scope::Agent || held.is_watching(viewer);
    for (viewer, sender) in &viewers {
        if Some(*viewer) == except || !addressed(*viewer) {
            continue;
        }
        match tokio::time::timeout(ENDING_TIMEOUT, sender.reserve()).await {
            Ok(Ok(permit)) => {
                // Asked again with the room in hand and queued with no await in between, so an
                // attachment elsewhere is wholly before this frame or wholly after it.
                if addressed(*viewer) {
                    permit.send(frame.clone());
                }
            }
            Ok(Err(_)) => stale.push(*viewer),
            Err(_) => {
                tracing::warn!(viewer, "a client did not make room for the end of a turn");
                stale.push(*viewer);
            }
        }
    }
    if !stale.is_empty() {
        held.retain_viewers(|(viewer, _)| !stale.contains(viewer));
    }
}

pub use crate::transport::bind;

/// How long [`serve`] waits after a failed accept before trying again.
pub const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

/// The longest [`serve`] waits between accepts while they keep failing.
pub const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(2);

/// Serves connections until `stop` resolves or a client asks the agent to stop.
///
/// Must be driven inside a local task set: the sessions, the turns, and the connections
/// are all local tasks, because the agent's state is `Rc`-shared and its futures are
/// therefore not `Send`.
///
/// A failed accept is one lost connection, not the agent's end: it is logged, the loop backs
/// off for [`ACCEPT_BACKOFF`] (doubling to [`ACCEPT_BACKOFF_MAX`] while failures continue), and
/// accepting resumes. Before this, one refused accept — which another account can provoke on
/// Windows by holding every pipe instance — returned from here, aborting the turns in flight and
/// losing the sessions they were writing.
///
/// # Errors
///
/// None at present; the `Result` is kept for the callers' sake and for a failure that does
/// warrant stopping.
pub async fn serve(
    listener: impl Into<Listener>,
    agent: Rc<Agent>,
    stop: impl Future<Output = ()>,
) -> LinkResult<()> {
    // What this agent calls itself in the claim it takes on each session it holds: the socket it
    // answers on, because the sentence a refused writer reads should say *where* the conversation
    // is being written and what to do about it, and a pid does not.
    let mut listener = listener.into();
    let owner = listener.endpoint().map_or_else(
        || format!("a nanus agent (pid {})", std::process::id()),
        |endpoint| format!("nanus at {}", endpoint.display()),
    );
    // A person at an interface may pause between turns for longer than the short retention, so
    // a served agent's requests ask for the long one: a one-hour entry pays for itself on its
    // third read, and a turn after a coffee is a read rather than a rewrite.
    agent
        .runner()
        .set_prompt_cache(nanus_ports::PromptCacheRetention::Long);
    let registry = Rc::new(Registry::new(agent, owner));
    let shutdown = Rc::new(Notify::new());
    let mut connections: JoinSet<()> = JoinSet::new();
    let mut backoff = ACCEPT_BACKOFF;
    tokio::pin!(stop);
    loop {
        tokio::select! {
            () = &mut stop => break,
            () = shutdown.notified() => break,
            joined = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = joined {
                    tracing::debug!(%error, "a link connection task ended abnormally");
                }
            }
            accepted = listener.accept() => {
                let accepted = match accepted {
                    Ok(accepted) => {
                        backoff = ACCEPT_BACKOFF;
                        accepted
                    }
                    Err(error) => {
                        tracing::warn!(%error, ?backoff, "a link connection could not be accepted");
                        // Slept inside the select so a stop still ends the loop at once.
                        tokio::select! {
                            () = &mut stop => break,
                            () = shutdown.notified() => break,
                            () = sleep(backoff) => {}
                        }
                        backoff = backoff.saturating_mul(2).min(ACCEPT_BACKOFF_MAX);
                        continue;
                    }
                };
                let registry = Rc::clone(&registry);
                let shutdown = Rc::clone(&shutdown);
                connections.spawn_local(async move {
                    // Verified here, in the connection's own task: a peer that never proves
                    // itself holds up its own connection rather than every accept after it.
                    let stream = match accepted.verify().await {
                        Ok(stream) => stream,
                        Err(error) => {
                            tracing::warn!(%error, "a link connection was refused");
                            return;
                        }
                    };
                    let served = Box::pin(serve_connection(stream, registry, &shutdown)).await;
                    if let Err(error) = served {
                        // A client that hung up mid-frame is ordinary; anything else is
                        // worth a line, and neither is worth stopping the agent for.
                        tracing::debug!(%error, "a link connection ended");
                    }
                });
            }
        }
    }
    // Aborted rather than awaited: a connection part way through a request would
    // otherwise hold the shutdown open.
    tracing::debug!("stopping link connections");
    connections.shutdown().await;
    tracing::debug!("link connections have stopped");
    // Turns are the agent's own work rather than a client's, so they are stopped by the
    // agent going away, and stopping means the session they were writing is not recorded.
    let mut turns = std::mem::take(&mut *registry.turns.borrow_mut());
    turns.shutdown().await;
    tracing::debug!("link turns have stopped");
    Ok(())
}

/// A refused claim's sentence, with what to do about it.
fn elsewhere(refusal: &str) -> String {
    format!("{refusal}; attach to it with `nanus tui --connect`, or stop the agent that holds it")
}

/// Subscribes this connection to a session it asked to open, or says why it could not.
///
/// The two ways a connection acquires a session — `new` and `attach` — differ only in how
/// the session is found, and everything after that is the same: send the attachment, or
/// send the reason it did not happen.
async fn watch_opened(
    registry: &Rc<Registry>,
    frames: &mpsc::Sender<Frame>,
    opened: Result<Opening, String>,
) -> Option<(u64, Rc<Held>)> {
    let attached = match opened {
        // Counted as being opened until the attachment has registered its viewer or given up,
        // so the session cannot be let go as idle in between.
        Ok(opening) => attach(registry, opening.held(), frames).await,
        Err(message) => Err(message),
    };
    match attached {
        Ok(watching) => Some(watching),
        Err(message) => {
            // Queued on the awaiting path rather than the droppable one: a refusal is the
            // answer to the request, and the client is reading for it.
            send(frames, Frame::Failed { message }).await;
            None
        }
    }
}

/// Tells a connection the session stopped serving that it is no longer following it.
///
/// A connection detached for falling behind is no longer sent frames, so a request from it
/// must not act on the session: a prompt whose every answer goes nowhere, or an interrupt
/// aimed at a turn it cannot see. Saying so is the honest answer, and the connection stays
/// open so that re-attaching is what recovers — see [`forget_if_detached`], which is what lets
/// the re-attachment through.
///
/// Returns whether the refusal was sent, which is what the caller acts on.
async fn refuse_if_detached(
    frames: &mpsc::Sender<Frame>,
    watching: Option<&(u64, Rc<Held>)>,
) -> bool {
    let Some((viewer, held)) = watching else {
        return false;
    };
    if held.is_watching(*viewer) {
        return false;
    }
    let message = String::from(
        "this connection fell behind and is no longer following the session; attach again",
    );
    send(frames, Frame::Failed { message }).await;
    true
}

/// Lets go of a session this connection was detached from, and says whether `request` may
/// still be acted on.
///
/// The refusal tells the client to attach again, so attaching again has to work. It did not:
/// the check ran ahead of every request and never forgot the session, so the `attach` it asked
/// for was refused with the same sentence, and so was everything after it, for as long as the
/// connection lasted. Now a detached connection is told once, on the first request that is not
/// a way back in, and is then simply unattached — a `new` or an `attach` is acted on, and
/// anything else that needs a session is answered as a connection without one is.
///
/// Returns `false` when the request was answered with the refusal and must not be acted on.
async fn forget_if_detached(
    frames: &mpsc::Sender<Frame>,
    watching: &mut Option<(u64, Rc<Held>)>,
    drafts: &maintenance::SharedDrafts,
    request: &Request,
) -> bool {
    let detached = watching
        .as_ref()
        .is_some_and(|(viewer, held)| !held.is_watching(*viewer));
    if !detached {
        return true;
    }
    let reattaching = matches!(request, Request::New { .. } | Request::Attach { .. });
    if !reattaching {
        let refused = refuse_if_detached(frames, watching.as_ref()).await;
        assert!(refused, "a detached connection is told that it is");
    }
    // Already out of the session's list, which is what detached means; what is left is this
    // connection's own memory of it, and the drafts made over it.
    *watching = None;
    drafts.borrow_mut().clear();
    reattaching
}

/// Serves one client for as long as its connection lasts.
///
/// The session it watches is let go however the connection ends. A connection that ended on a
/// line that was not a request — or on a read the operating system failed — used to return
/// before it unsubscribed, and left a viewer nobody was behind: the session counted it as
/// attached, so it could never be let go as idle, and a turn that reached an approval asked a
/// question of nobody and waited for the answer.
///
/// # Errors
///
/// Returns an error when the connection cannot be read or its frames cannot be written.
async fn serve_connection(
    stream: Stream,
    registry: Rc<Registry>,
    shutdown: &Rc<Notify>,
) -> LinkResult<()> {
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let (frames, queued) = mpsc::channel::<Frame>(FRAME_BUFFER);
    let mut writer = tokio::task::spawn_local(write_frames(write_half, queued));

    send(&frames, Frame::Ready(registry.agent.info())).await;

    // Which session this connection is watching, and the id it watches under.
    let mut watching: Option<(u64, Rc<Held>)> = None;
    let served = serve_requests(&mut reader, &registry, &frames, &mut watching, shutdown).await;

    // Unsubscribed before the queue is dropped, so the session stops holding a sender
    // that can no longer be read — on every way out of the loop above, not only the clean one.
    release(&mut watching);
    if let Err(error) = served {
        // The reason, if there is room for it, and then the connection is closed rather than
        // drained at the peer's pace: a peer that sent something unreadable may not be reading
        // either, and the writer must not outlive the connection waiting for it to.
        let _queued = queue_now(
            &frames,
            Frame::Failed {
                message: format!("the connection is closed: {error}"),
            },
        );
        drop(frames);
        if tokio::time::timeout(ENDING_TIMEOUT, &mut writer)
            .await
            .is_err()
        {
            writer.abort();
        }
        return Err(error);
    }
    drop(frames);
    match writer.await {
        Ok(outcome) => outcome,
        Err(error) => Err(LinkError::agent(format!(
            "the link writer did not finish: {error}"
        ))),
    }
}

/// Reads and answers one connection's requests until it closes, asks the agent to stop, or
/// sends something that cannot be read.
///
/// # Errors
///
/// Returns an error when a request cannot be read. The caller lets go of `watching` either way.
// One flat match over the protocol's requests is the whole vocabulary in one place, and splitting
// it into a helper per arm would hide that; the complexity is the protocol's, not the logic's. The
// maintenance requests are the one group that is a helper, so the arms that remain are one line
// each.
#[allow(clippy::cognitive_complexity, clippy::too_many_lines)]
async fn serve_requests(
    reader: &mut BufReader<OwnedReadHalf>,
    registry: &Rc<Registry>,
    frames: &mpsc::Sender<Frame>,
    watching: &mut Option<(u64, Rc<Held>)>,
    shutdown: &Rc<Notify>,
) -> LinkResult<()> {
    // The maintenance drafts this connection holds, shared with the drafts it has running.
    // Discarded when it lets go of its session.
    let drafts: maintenance::SharedDrafts = Rc::default();
    while let Some(request) = read_request(reader).await? {
        if !forget_if_detached(frames, watching, &drafts, &request).await {
            continue;
        }
        match request {
            Request::New { name } => {
                release(watching);
                drafts.borrow_mut().clear();
                let opened = new_session_of(registry, name).await;
                *watching = watch_opened(registry, frames, opened).await;
            }
            Request::Attach { session } => {
                release(watching);
                drafts.borrow_mut().clear();
                let opened = registry.open_reference(&session).await;
                *watching = watch_opened(registry, frames, opened).await;
            }
            Request::Prompt { text } => {
                if let Some((viewer, held)) = watching.as_ref() {
                    start_turn(registry, held, text, frames, *viewer).await;
                } else {
                    refuse_unattached(frames).await;
                }
            }
            Request::Interrupt => {
                if let Some((viewer, held)) = watching.as_ref() {
                    interrupt(held, *viewer);
                } else {
                    refuse_unattached(frames).await;
                }
            }
            Request::Sessions => list_sessions(registry, frames).await,
            request @ (Request::HandoffDraft { .. }
            | Request::HandoffCommit { .. }
            | Request::CompactDraft
            | Request::CompactCommit { .. }) => {
                Box::pin(answer_maintenance(
                    registry, frames, watching, &drafts, request,
                ))
                .await;
            }
            Request::Approve {
                call_id,
                allow,
                always,
                scope,
            } => {
                let grant = match (always, scope) {
                    (false, _) => Grant::Once,
                    (true, ApprovalScope::Session) => Grant::Session,
                    (true, ApprovalScope::Agent) => Grant::Agent(registry.agent.runner()),
                };
                answer_approval(registry, watching.as_ref(), &call_id, allow, grant).await;
            }
            Request::SetApproval { state } => {
                // The state belongs to the agent rather than to the session: the runner the
                // gate consults is one object shared by every session the agent holds, and a
                // per-session state would need the gate to be handed one on every call.
                // Every viewer is told, not only the connection that changed it, so two
                // views of the same agent cannot disagree about what the next call will do.
                registry.agent.runner().set_approval(domain_policy(state));
                registry.broadcast_approval(state).await;
            }
            Request::SetModel { model } => set_model(registry, frames, model).await,
            Request::SetEffort { state } => {
                registry
                    .agent
                    .runner()
                    .set_effort(Some(domain_effort(state)));
                registry.broadcast_effort(state).await;
                remember_selection(registry);
            }
            Request::SetProvider { provider, plan } => {
                set_provider(registry, frames, &provider, plan.as_deref()).await;
            }
            Request::SetCredential {
                provider,
                plan,
                key,
            } => {
                set_credential(registry, frames, &provider, plan.as_deref(), &key).await;
            }
            Request::Goal { action } => match watching.as_ref() {
                Some((_, held)) => apply_goal(registry, frames, held, action).await,
                None => refuse_unattached(frames).await,
            },
            Request::Context { action } => match watching.as_ref() {
                Some((_, held)) => context::answer(registry, frames, held, action).await,
                None => refuse_unattached(frames).await,
            },
            Request::Status => send(frames, Frame::Status(registry.agent.info())).await,
            Request::Shutdown => {
                shutdown.notify_one();
                send(frames, Frame::Bye).await;
                break;
            }
        }
    }
    Ok(())
}

/// Delivers an approval answer to the question it names.
///
/// Only against the session this connection is watching: an answer is about a question that
/// session asked, and a connection that is not attached has not been asked anything. An id
/// nobody is waiting on is dropped rather than refused — the first answer has already settled
/// it, or the turn ended — and saying so would only be noise on a client's screen.
///
/// An answer that approved its tool for every session is told to every attached client, whether or
/// not the turn was still waiting: the approval stands either way.
async fn answer_approval(
    registry: &Registry,
    watching: Option<&(u64, Rc<Held>)>,
    call_id: &str,
    allow: bool,
    grant: Grant<'_>,
) {
    let answered = watching.map_or_else(Answered::default, |(_, held)| {
        held.answer(call_id, allow, grant)
    });
    if !answered.delivered {
        tracing::debug!(call = %call_id, "an approval answer matched no open question");
    }
    if answered.widened {
        registry.broadcast_approved_tools().await;
    }
}

/// Asks what is running in a session to stop, on behalf of `viewer`.
///
/// Only what is running is asked, and only if something is: an interrupt with nothing to
/// interrupt is not an error, it is a client that pressed the key a moment after the turn ended.
/// A turn is the session's, so any viewer may stop it, and a turn waiting on an approval is
/// answered as unavailable too, so the wait ends with the turn. A maintenance draft is the request
/// of one connection, so only that connection stops it; it has no approvals to answer.
fn interrupt(held: &Held, viewer: u64) {
    if !held.busy.get() {
        return;
    }
    match held.drafting.get() {
        Some(owner) if owner != viewer => {
            tracing::debug!(
                viewer,
                owner,
                "an interrupt for another viewer's draft is ignored"
            );
        }
        Some(_) => held.request_stop(),
        None => {
            held.request_stop();
            held.deny_approvals();
        }
    }
}

/// Answers a listing of the sessions the agent is holding.
///
/// A function rather than a few lines in the request loop, because reading the names back from
/// the store is an await and the loop is already at its complexity ceiling: the refreshing
/// belongs to the listing anyway, and a listing is one thing to answer.
async fn list_sessions(registry: &Rc<Registry>, frames: &mpsc::Sender<Frame>) {
    let held = registry.listing().await;
    send(frames, Frame::Sessions { held }).await;
}

/// Refuses a request that needs a session on a connection that has not attached to one.
///
/// Both requests that need a session say the same sentence, because it is the same mistake:
/// a client that prompts or interrupts before `new` or `attach` has asked about a conversation
/// it has not chosen yet.
async fn refuse_unattached(frames: &mpsc::Sender<Frame>) {
    let message =
        String::from("this connection is not attached to a session; send `new` or `attach` first");
    send(frames, Frame::Failed { message }).await;
}

/// Replaces the agent's model, or refuses an id it does not offer.
///
/// Validated here rather than accepted and forwarded: a retired or mistyped id would reach the
/// provider as a request rather than as a diagnosis, and the client would have been told
/// nothing it can act on. The refusal names the ids that do exist, the way an unknown slash
/// command names the commands that do.
async fn set_model(registry: &Rc<Registry>, frames: &mpsc::Sender<Frame>, model: String) {
    if !registry.agent.models().contains(&model) {
        if registry.agent.allows_custom_models() {
            if !nanus_bundle::valid_model_id(&model) {
                let message = format!(
                    "invalid model id: {model:?} — model ids must be non-empty, trimmed, at most \
                     {} bytes, and contain no control characters",
                    nanus_bundle::MAX_MODEL_ID_BYTES
                );
                send(
                    frames,
                    Frame::Refused {
                        message,
                        code: None,
                    },
                )
                .await;
                return;
            }
            registry.agent.remember_model(&model);
        } else {
            let message = format!(
                "no such model: {model} — this agent offers {}",
                registry.agent.models().join(", ")
            );
            send(
                frames,
                Frame::Refused {
                    message,
                    code: None,
                },
            )
            .await;
            return;
        }
    }
    // The model belongs to the agent rather than to the session, exactly as the approval state
    // does: one runner serves every session the agent holds. Every viewer is told, not only the
    // connection that asked, so two views of one agent cannot disagree about which model is
    // answering.
    let changed = registry.agent.model() != model;
    registry.agent.runner().set_model(&model);
    if changed {
        // The effort in force was chosen for the model being left, whose steps may differ, so it
        // goes back to the adapter's default rather than naming a step the new model refuses. This
        // is the same reconciliation a provider change makes.
        registry.agent.runner().set_effort(None);
    }
    registry.broadcast_model(&model).await;
    if changed && let Some(effort) = registry.agent.effort() {
        // The step the adapter now applies, so every client's effort agrees with the new model.
        registry.broadcast_effort(effort).await;
    }
    remember_selection(registry);
}

/// Writes a selection to the memory file at `file`.
///
/// Split from [`remember_selection`] so what a remembered default *says* can be asserted
/// without a composed agent behind it; the caller below is the part that reads the agent.
fn write_selection(
    file: &Path,
    provider: &str,
    plan: Option<&str>,
    model: &str,
    effort: Option<nanus_ports::ReasoningEffort>,
) -> std::io::Result<PathBuf> {
    LastSelection {
        provider: Some(provider.to_owned()),
        plan: plan.map(str::to_owned),
        model: Some(model.to_owned()),
        effort: effort.map(|effort| effort.as_str().to_owned()),
    }
    .save_to(file)
}

/// Remembers the agent's selection, so the next start begins where this one left off.
///
/// Written when a client *changes* the model, the effort, or the provider — the moments the
/// default changes — and never on startup, so a configuration is not overridden by a run that
/// asked for nothing different. The file is described by [`LastSelection`].
///
/// The file is the one the composition read its starting selection from, asked of the switch
/// rather than of the store: the store's home is where the *sessions* live, and a configuration
/// may keep the selection elsewhere — or nowhere, in which case nothing is written and the change
/// lasts as long as this agent does.
///
/// A failure to write is logged rather than reported: the change is already in force, and a
/// preference that could not be saved is not a reason to refuse the change that was made.
fn remember_selection(registry: &Registry) {
    let Some(switch) = registry.agent.switch() else {
        // An agent with no composition behind it — a scripted test — has no provider to record.
        return;
    };
    let Some(file) = switch.selection_file() else {
        tracing::debug!("remembering the selection is off; the change is not recorded");
        return;
    };
    let effort = registry.agent.runner().effort();
    // The model is the runner's, not the switch's: a `/model` change points the runner at another
    // id and leaves the provider's resolved selection where the start or the last provider change
    // put it, so the switch's answer would record the model being left.
    let written = write_selection(
        file,
        &switch.provider(),
        Some(&switch.plan()),
        &registry.agent.model(),
        effort,
    );
    if let Err(error) = written {
        tracing::warn!(%error, "the remembered selection could not be written");
    }
}

/// Applies a goal action to the session this connection is watching, or says why it could not.
///
/// The goal is durable session state, so a change is a `goal/change` record written into the
/// session log through the same store every turn is recorded through. The action's own output is
/// not a prompt and never reaches the model, exactly as the record it writes does not.
async fn apply_goal(
    registry: &Rc<Registry>,
    frames: &mpsc::Sender<Frame>,
    held: &Rc<Held>,
    action: GoalAction,
) {
    // A read is answered from the cache, which is what the cache is for: a turn borrows the
    // session for its whole duration, and a reader asking what the goal is has asked nothing a
    // running turn needs to refuse. Refusing it did worse than inconvenience — an interface reads
    // a `Failed` as the end of the turn in front of it, so a status read typed during the
    // reader's own turn dismissed an open approval and sent the next queued prompt into a busy
    // session. The cache moves with every change, the model's mid-turn ones included, so a read
    // answered from it is the goal as the log has it.
    if action == GoalAction::Status {
        let goal = held.goal.borrow().clone();
        send(frames, Frame::Goal { goal }).await;
        return;
    }
    // A change is written into the session log, and a turn holds the session for its whole
    // duration — so a change waits for an idle session rather than fighting the borrow. The
    // refusal is a sentence rather than a queue, the same answer a prompt to a busy session gets.
    //
    // The session is *reserved*, not merely checked: the record below is an await, and a prompt
    // from another viewer that arrived during it used to find the session idle, start a turn that
    // borrowed it, and meet this change's write-back as a second mutable borrow — a panic, which
    // the release profile turns into the agent aborting. Two changes at once were the same race
    // resolved silently, both built on one goal and the last write winning.
    if held.busy.replace(true) {
        send(
            frames,
            Frame::Refused {
                message: String::from(
                    "a turn is running in this session; the goal can be changed when it is idle",
                ),
                code: None,
            },
        )
        .await;
        return;
    }
    let answer = {
        let _reserved = Reserved(&held.busy);
        change_goal(registry, held, action).await
    };
    match answer {
        // The change reaches every client watching the session, not only the one that asked, so
        // two views of one conversation agree about its objective — the rule the model and the
        // approval state already follow, here at the granularity of a session.
        GoalAnswer::Changed(goal) => broadcast_awaited(held, Frame::Goal { goal }, None).await,
        GoalAnswer::Unchanged(goal) => send(frames, Frame::Goal { goal }).await,
        GoalAnswer::Refused(message) => {
            send(
                frames,
                Frame::Refused {
                    message,
                    code: None,
                },
            )
            .await;
        }
    }
}

/// Releases a session reserved for a goal change, however the change ended.
///
/// A guard rather than a closing assignment, so a change whose future is dropped part-way — the
/// connection that asked going away mid-write — cannot leave the session reserved for ever and
/// every later prompt refused as though a turn were running.
struct Reserved<'a>(&'a Cell<bool>);

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// What a goal change came to, for [`apply_goal`] to tell the right clients.
enum GoalAnswer {
    /// The change is on disk and in the held session; every viewer is told.
    Changed(Option<GoalInfo>),
    /// The action left the goal as it was — pausing a goal already paused — so there is nothing
    /// to record and nothing for another viewer to learn; the client that asked is answered.
    Unchanged(Option<GoalInfo>),
    /// The sentence saying why the action could not be applied.
    Refused(String),
}

/// Computes, records, and applies a goal change in a session reserved for it.
///
/// The caller holds the reservation, so no turn can be borrowing the session while this reads it
/// or writes it back.
async fn change_goal(registry: &Rc<Registry>, held: &Rc<Held>, action: GoalAction) -> GoalAnswer {
    assert!(held.busy.get(), "a goal change runs in a reserved session");
    let current = held.session.borrow().goal();
    let now = registry.agent.clock.now_ms();
    let next = match next_goal(current.as_ref(), action, now) {
        Ok(next) => next,
        Err(message) => return GoalAnswer::Refused(message),
    };
    // An action that changes nothing is answered without writing a record: the revision did not
    // move, so there is nothing to record and nothing to broadcast to a watcher.
    if next == current {
        return GoalAnswer::Unchanged(next.as_ref().map(wire_goal));
    }
    // The updated session is built and saved *before* the held copy is replaced: a store that
    // refused the write leaves the in-memory session as it was, so the change is either durable
    // or absent, never applied in memory and lost.
    let updated = {
        let session = held.session.borrow();
        let mut updated = session.clone();
        updated.append(SessionEvent::GoalChange { goal: next.clone() });
        updated
    };
    // A managed body is saved through its checkpoint and nothing else, so the stored identity
    // the next commit expects is the one this write leaves; a legacy body is recorded as it
    // always was. Either way the frontier moves only once the store has the change.
    if let Err(message) = context::record_idle(registry, held, &updated).await {
        return GoalAnswer::Refused(format!("the goal could not be recorded: {message}"));
    }
    held.refresh(&updated);
    *held.session.borrow_mut() = updated;
    GoalAnswer::Changed(next.as_ref().map(wire_goal))
}

/// Computes the goal an action leaves behind, or the sentence saying why it cannot.
///
/// Pure and separate from the session, so the lifecycle is testable without a store or a borrow:
/// the caller writes the result into the log. `current` is the session's goal, `None` before one
/// is set and after one is cleared.
///
/// # Errors
///
/// Returns the sentence to show when an action needs a goal and none exists, or when the domain
/// refuses the transition — pausing a completed goal, or a blank or oversized objective.
fn next_goal(
    current: Option<&Goal>,
    action: GoalAction,
    now_ms: u64,
) -> Result<Option<Goal>, String> {
    match action {
        GoalAction::Status => Ok(current.cloned()),
        GoalAction::Set { objective } => {
            let goal = match current {
                Some(existing) => existing.with_objective(objective, now_ms),
                None => Goal::new(objective, now_ms),
            };
            transition(goal)
        }
        GoalAction::Pause => {
            transition(require(current, "there is no goal to pause")?.paused(None, now_ms))
        }
        GoalAction::Resume => {
            transition(require(current, "there is no goal to resume")?.resumed(now_ms))
        }
        GoalAction::Complete { note } => {
            transition(require(current, "there is no goal to complete")?.completed(note, now_ms))
        }
        GoalAction::Abandon { note } => {
            transition(require(current, "there is no goal to abandon")?.abandoned(note, now_ms))
        }
        GoalAction::Clear => Ok(None),
    }
}

/// Returns the goal an action needs, or the sentence saying there is none.
fn require<'a>(current: Option<&'a Goal>, absent: &str) -> Result<&'a Goal, String> {
    current.ok_or_else(|| String::from(absent))
}

/// Lifts a goal transition into the shape [`next_goal`] returns.
fn transition(outcome: Result<Goal, nanus_domain::DomainError>) -> Result<Option<Goal>, String> {
    outcome.map(Some).map_err(|error| error.to_string())
}

/// Ensures a required credential is present before switching providers, or sends the refusal /
/// prompt frame and returns `false`.
async fn ensure_provider_credential(
    switch: &Rc<ProviderSwitch>,
    frames: &mpsc::Sender<Frame>,
    provider: &str,
    plan: Option<&str>,
) -> bool {
    if !switch.requires_credential(provider, plan) || switch.has_credential(provider, plan).await {
        return true;
    }
    if let Some(builtin) = Provider::parse(provider)
        && builtin.credential_is_oauth(plan)
    {
        if let Err(message) = authorize(switch, frames, builtin, plan).await {
            send(
                frames,
                Frame::Refused {
                    message,
                    code: None,
                },
            )
            .await;
            return false;
        }
        return true;
    }
    send(
        frames,
        Frame::NoCredential {
            provider: provider.to_owned(),
            plan: plan.map(str::to_owned),
            env: switch.credential_env(provider, plan).unwrap_or_default(),
        },
    )
    .await;
    false
}

/// Rebuilds the agent's model adapter for another provider, or says why it could not.
///
/// Three refusals, each named: a provider this build does not offer, an agent with no composition
/// behind it, and a provider with no credential. A missing *key* is [`Frame::NoCredential`] rather
/// than a [`Frame::Refused`] because it is the one refusal a reader can act on, and the interface
/// turns it into the question of whether to store a key; a missing *authorization* starts the flow
/// instead, since there is nothing for the reader to type until the service hands back a token.
/// Custom `openai-chat-completions` instances treat credentials as optional and switch directly.
async fn set_provider(
    registry: &Rc<Registry>,
    frames: &mpsc::Sender<Frame>,
    provider: &str,
    plan: Option<&str>,
) {
    let Some(switch) = registry.agent.switch() else {
        let message = if Provider::parse(provider).is_none() {
            format!(
                "unknown provider: {provider} — this build offers {}",
                Provider::names().join(", ")
            )
        } else {
            String::from("this agent cannot change provider")
        };
        send(
            frames,
            Frame::Refused {
                message,
                code: None,
            },
        )
        .await;
        return;
    };
    if !switch.has_provider(provider) {
        let offered: Vec<String> = switch
            .catalogue()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        send(
            frames,
            Frame::Refused {
                message: format!(
                    "unknown provider: {provider} — this build offers {}",
                    offered.join(", ")
                ),
                code: None,
            },
        )
        .await;
        return;
    }
    if !ensure_provider_credential(&switch, frames, provider, plan).await {
        return;
    }
    match switch.switch(provider, plan).await {
        Ok(models) => {
            registry.agent.set_models(models.clone());
            let provider = switch.provider();
            let plan = switch.plan();
            // The lists first, then the two facts that changed with them. A provider change replaces
            // the model and the effort in force, so the frames that say so follow — otherwise a
            // client would keep the old provider's model, and look the new models' steps up under
            // the old id and find none.
            registry.broadcast_provider(provider, plan, models).await;
            registry.broadcast_model(&switch.model()).await;
            if let Some(effort) = registry.agent.effort() {
                registry.broadcast_effort(effort).await;
            }
            remember_selection(registry);
        }
        Err(error) => {
            send(
                frames,
                Frame::Refused {
                    message: error.to_string(),
                    code: None,
                },
            )
            .await;
        }
    }
}

/// Files a credential for a provider's plan.
///
/// The key is written and never echoed: neither the acknowledgement nor any frame carries it back.
/// A failure is a [`Frame::Refused`] naming the provider, and success is silent because the
/// interface's next move is to try the switch again, whose own answer is the one that matters.
async fn set_credential(
    registry: &Rc<Registry>,
    frames: &mpsc::Sender<Frame>,
    provider: &str,
    plan: Option<&str>,
    key: &str,
) {
    let Some(switch) = registry.agent.switch() else {
        let message = if Provider::parse(provider).is_none() {
            format!("unknown provider: {provider}")
        } else {
            String::from("this agent cannot store a credential")
        };
        send(
            frames,
            Frame::Refused {
                message,
                code: None,
            },
        )
        .await;
        return;
    };
    if !switch.has_provider(provider) {
        send(
            frames,
            Frame::Refused {
                message: format!("unknown provider: {provider}"),
                code: None,
            },
        )
        .await;
        return;
    }
    if let Err(error) = switch.set_credential(provider, plan, key).await {
        send(
            frames,
            Frame::Refused {
                message: error.to_string(),
                code: None,
            },
        )
        .await;
    }
}

/// Runs the authorization a plan needs: shows the user the page and the code, and files the token
/// set when they finish.
///
/// Returns the sentence to show when the flow cannot start, cannot finish, or is not completed
/// within [`AUTHORIZATION_TIMEOUT`], so the caller sends one refusal rather than knowing the flow's
/// shape. It blocks this connection's request loop for the wait — which is what a modal wants: the
/// reader is completing the authorization, not sending prompts, and every other connection is
/// unaffected.
async fn authorize(
    switch: &Rc<ProviderSwitch>,
    frames: &mpsc::Sender<Frame>,
    provider: Provider,
    plan: Option<&str>,
) -> Result<(), String> {
    let pending = switch
        .begin_authorization(provider, plan)
        .await
        .map_err(|error| error.to_string())?;
    send(
        frames,
        Frame::AuthPrompt {
            provider: provider.name().to_owned(),
            plan: plan.map(str::to_owned),
            url: pending.url().to_owned(),
            code: pending.code().to_owned(),
        },
    )
    .await;
    // A moment past the service's own interval, so a poll that arrives a touch early is not counted
    // as the user having not authorized.
    let wait = pending.interval().saturating_add(POLL_MARGIN);
    let deadline = Instant::now()
        .checked_add(AUTHORIZATION_TIMEOUT)
        .unwrap_or_else(Instant::now);
    loop {
        sleep(wait).await;
        if switch
            .poll_authorization(&pending)
            .await
            .map_err(|error| error.to_string())?
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the authorization for {} was not completed in time",
                provider.name()
            ));
        }
    }
}

/// Detaches a connection from the session it was watching.
///
/// Called both when the connection ends and *before* it attaches to another session, and
/// the second call site is the one that is easy to forget. Letting a stale viewer stand
/// does two wrong things at once: the session being left keeps queueing its frames into a
/// client that is now watching something else — which would put one conversation's words
/// in another's transcript — and it can never be let go while that viewer counts as
/// attached, so an idle session is pinned in memory for the life of the agent.
fn release(watching: &mut Option<(u64, Rc<Held>)>) {
    if let Some((viewer, held)) = watching.take() {
        held.unview(viewer);
    }
}

/// Answers the four requests that draft or commit a maintenance request over the held session.
///
/// A commit of a handoff moves the connection: the source is left and the session the handoff
/// created is attached, so `watching` is replaced once the commit has returned.
async fn answer_maintenance(
    registry: &Rc<Registry>,
    frames: &mpsc::Sender<Frame>,
    watching: &mut Option<(u64, Rc<Held>)>,
    drafts: &maintenance::SharedDrafts,
    request: Request,
) {
    let Some((viewer, held)) = watching
        .as_ref()
        .map(|(viewer, held)| (*viewer, Rc::clone(held)))
    else {
        let handoff = matches!(
            request,
            Request::HandoffDraft { .. } | Request::HandoffCommit { .. }
        );
        send(frames, maintenance::unattached(handoff)).await;
        return;
    };
    let draft = |request| maintenance::Asked {
        frames,
        held: &held,
        viewer,
        drafts,
        request,
    };
    match request {
        // A draft runs in its own task, so this connection's interrupt is read while it does.
        Request::HandoffDraft { name } => {
            let request = maintenance::DraftRequest::Handoff { name };
            maintenance::spawn_draft(registry, draft(request)).await;
        }
        Request::CompactDraft => {
            maintenance::spawn_draft(registry, draft(maintenance::DraftRequest::Compact)).await;
        }
        Request::CompactCommit { draft_id } => {
            Box::pin(maintenance::compact_commit(
                registry, frames, &held, drafts, &draft_id,
            ))
            .await;
        }
        Request::HandoffCommit { draft_id } => {
            let committed = Box::pin(maintenance::handoff_commit(
                registry, &held, viewer, drafts, &draft_id,
            ))
            .await;
            match committed {
                Ok(seeded) => {
                    // The connection moves to the session it created, after the back-link was
                    // written in the source it leaves, and lets go of every draft of that source.
                    // The new session stays reserved until this connection is watching it, so it
                    // cannot be let go as idle and unwatched in between.
                    release(watching);
                    drafts.borrow_mut().clear();
                    let opened = Ok(Opening::of(seeded.held()));
                    *watching = watch_opened(registry, frames, opened).await;
                    drop(seeded);
                }
                Err(refusal) => send(frames, *refusal).await,
            }
        }
        _ => {}
    }
}

/// Attaches a connection to a session and tells it which one it got.
///
/// The order matters twice over, and both halves rest on the same fact — finding a
/// session the agent is already holding does not await, so the executor cannot run a turn
/// between these statements:
///
/// 1. The viewer is registered *before* the reply is queued, so a turn that is already
///    running cannot have a frame queued past a viewer that is not there yet.
/// 2. The reply is queued before the connection task can yield, so no frame of that turn
///    can arrive ahead of the attachment that explains it.
///
/// # Errors
///
/// Returns a message when the connection cannot be told what it was attached to. The two
/// frames of an attachment are queued without waiting, because a wait inside the region would
/// let a live frame in ahead of them — but a client whose queue is already full has not been
/// reading, and the registration is taken back rather than left standing: a viewer that is
/// registered and unanswered would receive the turn while waiting for a reply that was
/// dropped, which is a hang with no diagnosis. The refusal travels the awaiting path, which
/// the client's own reading makes room for.
async fn attach(
    registry: &Rc<Registry>,
    held: &Rc<Held>,
    frames: &mpsc::Sender<Frame>,
) -> Result<(u64, Rc<Held>), String> {
    // A name another process may have changed since this session was opened, read before the
    // region below rather than inside it. Awaiting *here* is safe for catching up — a frame
    // produced during it is recorded in the backlog and this viewer is not registered yet, so
    // it is caught up with rather than missed — but an await inside the region would not be.
    registry.refresh_name(held).await;
    registry.refresh_back_link(held).await;
    // One synchronous region: the backlog is snapshotted, the reply that explains it and the
    // batch itself are queued, and the viewer is registered — with no await anywhere in
    // between. That is what makes catching up exact rather than nearly exact:
    //
    //   * every frame the turn produced before this instant is in the backlog,
    //   * every frame it produces after goes to the registered viewer,
    //   * and the batch is queued before any live frame can be, so the turn is drawn in
    //     order rather than from its middle.
    //
    // An await in here would open a window where a live frame could be queued ahead of the
    // backlog — the newest delta drawn before the text it continues.
    //
    // The mark is taken in the same region: the frontier and the watermark it carries are the
    // ones the backlog was cut against, so a client reads the store through exactly the prefix
    // the backlog continues from, and every frame after the watermark reaches it live.
    let backlog = held.turn_frames();
    let stream = held.mark();
    let viewer = registry.view(held, frames);
    let attached = Frame::Attached {
        session: held.info(),
        stream: stream.clone(),
    };
    if !queue_now(frames, attached) {
        held.unview(viewer);
        return Err(String::from(
            "this connection has fallen too far behind to be attached; reconnect and attach again",
        ));
    }
    // As many frames as it takes for each to be one a client will read, queued back to back
    // in this region so they are still one batch as far as any live frame is concerned.
    for segments in backlog::batches(backlog, backlog::BACKLOG_FRAME_BYTES) {
        let caught_up = Frame::Backlog {
            stream: stream.clone(),
            segments,
        };
        if !queue_now(frames, caught_up) {
            held.unview(viewer);
            return Err(String::from(
                "this connection has fallen too far behind to catch up with the running turn; \
                 reconnect and attach again",
            ));
        }
    }
    // A session a handoff started is shown its opening document after the backlog, on every
    // attachment, so a reader always sees what the session was started with.
    if let Some(seeded) = held.seeded() {
        send(frames, seeded).await;
    }
    // A question the turn is waiting on is state rather than history: a client that arrived
    // after it went out is shown it here, and can answer it, because the answer is matched
    // by id against the session's open questions.
    for question in held.open_questions() {
        send(frames, question).await;
    }
    // The state follows the attachment, so an interface knows what the toggle is showing
    // before a reader can press the key. Sent after `Attached` and not before, because the
    // client reads frames until the attachment and would discard one that arrived first.
    let state = wire_state(registry.agent.runner().approval());
    send(frames, Frame::ApprovalChanged { state }).await;
    // The agent's standing approvals follow the state they qualify, and only when there are
    // some: an empty set is what a client that has been told nothing already assumes.
    let tools = approved_tool_names(registry.agent.runner());
    if !tools.is_empty() {
        send(frames, Frame::ApprovedToolsChanged { tools }).await;
    }
    // The model follows for the same reason: it is the agent's rather than the session's, it
    // can be switched by any client, and a reader should see which one is answering before
    // they type rather than after the first answer.
    let model = registry.agent.model();
    send(frames, Frame::ModelChanged { model }).await;
    // The effort follows, and only when the adapter has one: a frame carrying "no notion of
    // effort" would need a second shape to say so, and the handshake already said it.
    if let Some(state) = registry.agent.effort() {
        send(frames, Frame::EffortChanged { state }).await;
    }
    // The goal follows, and only when the session has one: it is the conversation's own durable
    // objective, so a reader attaching mid-conversation knows what is being worked on. A frame
    // announcing the absence of a goal nobody asked about would be noise on every attachment, so
    // an idle session with no goal says nothing here. Read out of the cache first, because the
    // queue send below awaits and the cache is a `RefCell`.
    let goal = held.goal.borrow().clone();
    if let Some(goal) = goal {
        send(frames, Frame::Goal { goal: Some(goal) }).await;
    }
    Ok((viewer, Rc::clone(held)))
}

/// Starts a session for a client, named if it was asked for by name.
///
/// The caller attaches; this only creates, and it creates *nothing* when the name is
/// unusable or taken, so a refused name cannot leave an orphan conversation behind.
async fn new_session_of(registry: &Rc<Registry>, name: Option<String>) -> Result<Opening, String> {
    // A name that is unusable or taken is refused *before* a session exists, so a refused
    // name cannot leave an orphan conversation behind. Usable first: the store answers "nobody
    // holds it" for a name it could never record, which reads as free, and the session was then
    // written down before the naming failed.
    if let Some(asked) = &name {
        if let Some(problem) = nanus_ports::session_name_problem(asked.trim()) {
            return Err(format!("{asked:?} is not a usable session name: {problem}"));
        }
        let holder = registry.agent.store.resolve(asked).await;
        if let Some(existing) = holder.map_err(|error| error.to_string())? {
            return Err(format!(
                "the name {asked:?} already belongs to session {}",
                existing.as_str()
            ));
        }
    }
    let session = registry.agent.start_session();
    let id = session.id().clone();
    if name.is_some() {
        // A named session is written down immediately, and *before* it is held, because
        // the name is a promise about a session that has to exist for the promise to mean
        // anything — and because saving the session a turn will later borrow is simpler
        // than saving it through that borrow.
        if let Err(error) = registry.agent.record(&session).await {
            return Err(error.to_string());
        }
    }
    let held = registry.hold(session, name.clone()).await?;
    // Counted as being opened from here, with no await since it was held: the naming below
    // awaits the store, and so does the attachment the caller goes on to make.
    let opening = Opening::of(&held);
    if let Some(asked) = name
        && let Err(error) = registry.agent.store.name(&id, &asked).await
    {
        // The name was free when it was asked about and is not now: another connection took
        // it while this session was being written. The session exists only to carry the name,
        // so it goes with the refusal — let go first, because a deletion takes the claim.
        registry.held.borrow_mut().remove(&id);
        drop(opening);
        drop(held);
        if let Err(removed) = registry.agent.store.delete(&id).await {
            tracing::warn!(%removed, "a session whose name was refused could not be removed");
        }
        return Err(error.to_string());
    }
    Ok(opening)
}

/// Starts a turn in a session, refusing a second one at the same time.
///
/// The turn runs as its own task so that it belongs to the session rather than to the
/// client that asked: a conversation the agent is holding should not stop halfway
/// because a terminal closed.
async fn start_turn(
    registry: &Rc<Registry>,
    held: &Rc<Held>,
    text: String,
    frames: &mpsc::Sender<Frame>,
    viewer: u64,
) {
    // A managed body that has not been bound yet is bound — and anything a crash left open is
    // closed — before a turn is admitted. Ordinarily that happened when it was loaded.
    context::prepare(registry, held).await;
    if held.busy.replace(true) {
        let message = String::from(
            "a turn is already running in this session; wait for it to finish or start another session",
        );
        send(frames, Frame::Failed { message }).await;
        return;
    }
    // A session a checkpoint left in a state nothing should be built on takes no new turn: the
    // reason says what happened and what would let it continue.
    let quarantined = held.quarantine.borrow().clone();
    if let Some(reason) = quarantined {
        held.busy.set(false);
        send(frames, Frame::Failed { message: reason }).await;
        return;
    }
    // The index the loop will give this turn, read while the session is reserved and idle.
    let turn = u64::from(held.session.borrow().turn_count());
    // Cleared only once this call is the one running the turn, and after the refusal above
    // has returned. Clearing it first — which is what this did — meant that a prompt to a
    // busy session *cancelled the interrupt aimed at the turn it was refused by*: press
    // Esc and then Enter in the same terminal and the turn carries on regardless.
    held.stop.set(false);
    // Everyone else is told what was asked, before the turn can queue anything. The
    // client that asked already has its own words on screen and is skipped, which is
    // what keeps the prompt from appearing twice in its transcript.
    // Waited for rather than dropped on a full queue: a watcher that misses the prompt
    // reads an answer to a question it never saw, which the protocol promises cannot
    // happen.
    let asked = Frame::User { text: text.clone() };
    // The prompt is part of the turn, so a client that arrives after it goes out is shown
    // it too: an answer to a question a reader never saw is the conversation unreadable.
    let id = held.next_frame_id();
    held.keep(id, Some(turn), None, &asked);
    broadcast_awaited(held, asked, Some(viewer)).await;
    held.touched.set(registry.stamp());
    // Two handles: one for the task to own, one to hand the task to. Building the future
    // before borrowing the task set is what keeps the move of the first out of the
    // borrow of the second.
    let owner = Rc::clone(registry);
    let held = Rc::clone(held);
    let task = async move { run_turn(&owner.agent, &held, text, turn).await };
    registry.spawn_turn(task);
}

/// Queues one frame without waiting.
///
/// For the two frames of an attachment, which must be queued in a region that cannot yield:
/// the reply that explains the attachment and the batch that follows it. A full queue means a
/// client that has stopped reading, which is not a client any more — and the caller takes the
/// attachment back rather than leaving it half delivered, so the reply is a refusal the client
/// can read rather than a stream it cannot be caught up with.
///
/// Returns whether the frame was queued.
fn queue_now(frames: &mpsc::Sender<Frame>, frame: Frame) -> bool {
    match frames.try_send(frame) {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(%error, "a frame could not be queued without waiting");
            false
        }
    }
}

/// Queues one frame, waiting rather than dropping when the queue is full.
///
/// Used for control frames and the end of a turn, which must arrive; progress uses
/// [`Broadcast`], which drops instead.
async fn send(frames: &mpsc::Sender<Frame>, frame: Frame) {
    if frames.send(frame).await.is_err() {
        // The writer is gone, which means the client left.
        tracing::trace!("dropping a frame for a client that has gone");
    }
}

/// How many bytes of queued frames the writer gathers into one write.
///
/// Enough that a burst of deltas is one write, and small enough that the gathering is never
/// what a reader waits on.
const WRITE_BATCH_BYTES: usize = 64 * 1024;

/// Drains a connection's frames into its socket.
///
/// One write for everything that is already queued, rather than one per frame. A model
/// streams in bursts, each delta is a frame, and each frame used to be a write of its own on
/// every viewer's socket — a system call per token per client. Only what is *already* waiting
/// is gathered, so a frame that arrives alone is written at once and nothing is held back to
/// make a batch: the stream moves exactly as it did, in fewer writes.
async fn write_frames<W>(mut writer: W, mut queued: mpsc::Receiver<Frame>) -> LinkResult<()>
where
    W: AsyncWrite + Unpin,
{
    let mut lines = String::new();
    while let Some(frame) = queued.recv().await {
        lines.clear();
        append_line(&mut lines, &frame)?;
        while lines.len() < WRITE_BATCH_BYTES {
            let Ok(next) = queued.try_recv() else {
                break;
            };
            append_line(&mut lines, &next)?;
        }
        writer.write_all(lines.as_bytes()).await?;
        writer.flush().await?;
    }
    Ok(())
}

/// Appends one frame to `lines` as the line the wire carries it as.
fn append_line(lines: &mut String, frame: &Frame) -> LinkResult<()> {
    lines.push_str(&crate::protocol::encode(frame)?);
    lines.push('\n');
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanus_adapter_local::SystemClock;
    use nanus_adapter_store::JsonlStore;
    use nanus_bundle::AgentRunner;
    use nanus_domain::{AgentConfig, ToolRegistry};
    use nanus_ports::{ChatRequest, LlmPort, LlmStream};

    /// A model that is never asked: these tests drive the server's own bookkeeping.
    struct SilentLlm;

    impl LlmPort for SilentLlm {
        fn model(&self) -> &'static str {
            "silent"
        }

        fn stream_chat(&self, _request: ChatRequest) -> LlmStream {
            Box::pin(futures::stream::empty())
        }
    }

    /// The provider catalogue is the composition's table: every provider this build offers, each
    /// with its plans, and a plan it refuses carrying its reason.
    #[test]
    fn the_provider_catalogue_lists_every_provider_and_plan() {
        let catalogue = provider_catalogue(None);
        let names: Vec<&str> = catalogue
            .iter()
            .map(|provider| provider.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["deepseek", "zai", "anthropic", "openai", "inception"]
        );
        for provider in &catalogue {
            assert!(!provider.credential_env.is_empty(), "{}", provider.name);
            assert!(!provider.plans.is_empty(), "{}", provider.name);
        }
        // z.ai offers two hosts; OpenAI offers the API and the subscription, and neither is refused.
        let zai = catalogue
            .iter()
            .find(|provider| provider.name == "zai")
            .expect("zai is offered");
        let plans: Vec<&str> = zai.plans.iter().map(|plan| plan.name.as_str()).collect();
        assert_eq!(plans, vec!["api", "coding"]);
        let openai = catalogue
            .iter()
            .find(|provider| provider.name == "openai")
            .expect("openai is offered");
        let plans: Vec<&str> = openai.plans.iter().map(|plan| plan.name.as_str()).collect();
        assert_eq!(plans, vec!["api", "subscription"]);
        for plan in &openai.plans {
            assert!(plan.refused.is_none(), "{} is offered", plan.name);
        }
    }

    /// What a client changes is what the next start remembers.
    ///
    /// The write half of the remembered default: a change to the model, the effort, or the
    /// provider is what the file records, and it records the agent's whole selection — not only
    /// the field that moved — because a model without the provider it belongs to is not a
    /// default anything could resolve.
    /// Every goal action that needs a goal is refused without one, and every transition the
    /// domain refuses is refused here with its sentence — never applied, never a panic. The other
    /// direction: the same actions on a goal that can take them are applied.
    #[test]
    fn a_goal_action_is_refused_by_name_when_it_cannot_apply() {
        for (action, expected) in [
            (GoalAction::Pause, "no goal to pause"),
            (GoalAction::Resume, "no goal to resume"),
            (GoalAction::Complete { note: None }, "no goal to complete"),
            (GoalAction::Abandon { note: None }, "no goal to abandon"),
        ] {
            let refused = next_goal(None, action, 2_000).expect_err("nothing to act on");
            assert!(refused.contains(expected), "{refused}");
        }
        let blank = GoalAction::Set {
            objective: String::from("   "),
        };
        assert!(next_goal(None, blank, 2_000).is_err(), "a blank objective");
        let oversized = GoalAction::Set {
            objective: "x".repeat(nanus_domain::GOAL_OBJECTIVE_MAX_CHARS.saturating_add(1)),
        };
        assert!(
            next_goal(None, oversized, 2_000).is_err(),
            "an oversized one"
        );

        let active = Goal::new("ship the notes", 1_000).expect("a goal");
        let done = active.completed(None, 1_500).expect("completes");
        assert!(
            next_goal(Some(&done), GoalAction::Pause, 2_000).is_err(),
            "a completed goal cannot be paused"
        );

        let paused = next_goal(Some(&active), GoalAction::Pause, 2_000)
            .expect("an active goal pauses")
            .expect("and is still a goal");
        assert_eq!(paused.phase(), GoalPhase::Paused);
        assert_eq!(
            next_goal(Some(&paused), GoalAction::Pause, 3_000),
            Ok(Some(paused.clone())),
            "pausing a paused goal is the same goal, which the caller does not record"
        );
        assert_eq!(next_goal(Some(&paused), GoalAction::Clear, 3_000), Ok(None));
    }

    #[test]
    fn a_remembered_selection_names_the_whole_choice_it_was_left_in() {
        let dir = tempfile::tempdir().expect("temp dir");
        let written = write_selection(
            &dir.path().join("selection.toml"),
            "openai",
            Some("subscription"),
            "gpt-5.3-codex",
            Some(nanus_ports::ReasoningEffort::XHigh),
        );
        assert!(written.is_ok(), "the record is written: {written:?}");

        let read = LastSelection::load_from(&dir.path().join("selection.toml"))
            .expect("the record reads back");
        assert_eq!(read.provider.as_deref(), Some("openai"));
        assert_eq!(read.plan.as_deref(), Some("subscription"));
        assert_eq!(read.model.as_deref(), Some("gpt-5.3-codex"));
        // In the port's spelling, because `xhigh` is a step the configuration cannot name.
        assert_eq!(read.effort.as_deref(), Some("xhigh"));
    }

    /// A held session with nobody attached.
    ///
    /// Built here rather than through `Registry::hold` because none of these tests needs a
    /// store: what is under test is who a session is talking to, which is `Held` alone.
    fn held(id: &str) -> Rc<Held> {
        let session = Session::new(SessionId::new(id), 0, "/work");
        // No claim: these tests exercise who a session is talking to, and a `Registry` — the
        // only thing that produces a `Held` in service — always claims first.
        Rc::new(Held::new(session, None, None, format!("test-{id}"), 0))
    }

    /// Records a frame as the bridge would, under a fresh id, at `step` of turn zero.
    fn seen(held: &Held, step: Option<u64>, frame: &Frame) -> u64 {
        let id = held.next_frame_id();
        held.keep(id, Some(0), step, frame);
        id
    }

    /// The frames of a backlog, without their tags.
    fn frames_of(held: &Held) -> Vec<Frame> {
        held.turn_frames()
            .into_iter()
            .map(|segment| segment.frame)
            .collect()
    }

    /// Builds a registry over a store in `dir`, with a model no turn ever reaches.
    async fn registry_over(dir: &Path) -> Rc<Registry> {
        let store = JsonlStore::new(dir.to_path_buf())
            .await
            .expect("the store opens")
            .handle();
        let config = AgentConfig::new(4, 1, "silent", 4096).expect("a valid config");
        let runner = AgentRunner::new(
            Rc::new(Box::new(SilentLlm)),
            nanus_bundle::ToolRegistryHandle::new(ToolRegistry::new()),
            "a test",
            config,
            SystemClock::new().handle(),
        )
        .expect("a valid runner");
        Rc::new(Registry::new(
            Rc::new(Agent::from_parts(Parts {
                runner: Rc::new(runner),
                store,
                clock: SystemClock::new().handle(),
                workspace: dir.to_path_buf(),
                models: vec![String::from("silent")],
                tools: 0,
                switch: None,
            })),
            String::from("a test agent"),
        ))
    }

    /// A session a connection has opened and not yet attached to is idle and unwatched, and is
    /// still not let go when another connection needs room: the first connection is about to be
    /// attached to it. Every other session is in use, which is what makes it the only candidate.
    #[tokio::test]
    async fn a_session_being_opened_is_not_let_go_to_make_room() {
        let dir = tempfile::tempdir().expect("temp dir");
        let registry = registry_over(dir.path()).await;
        let mut watched = Vec::new();
        for _ in 0..MAX_HELD_SESSIONS {
            let opening = new_session_of(&registry, None).await.expect("a session");
            let (frames, queue) = mpsc::channel(FRAME_BUFFER);
            registry.view(opening.held(), &frames);
            watched.push((frames, queue));
        }

        assert_eq!(
            watched.len(),
            MAX_HELD_SESSIONS,
            "every one of them is in use"
        );

        // Opened, and between being held and being watched — where an attachment awaits.
        let opening = new_session_of(&registry, None).await.expect("a session");
        let id = opening.held().id.clone();
        let other = new_session_of(&registry, None)
            .await
            .expect("another session");
        assert!(
            registry.get(&id).is_some(),
            "the session being opened is still the agent's"
        );
        assert!(
            Rc::ptr_eq(&registry.get(&id).expect("held"), opening.held()),
            "and it is the same one the connection was given"
        );

        // The other direction: an opening that was given up is an idle session like any other,
        // and is what makes room next.
        drop(opening);
        let third = new_session_of(&registry, None)
            .await
            .expect("a third session");
        assert!(
            registry.get(&id).is_none(),
            "a session nobody is opening or watching is let go"
        );
        assert!(registry.get(&other.held().id).is_some());
        assert!(registry.get(&third.held().id).is_some());
    }

    /// A writer that counts the writes it is given, and keeps what they carried.
    #[derive(Default)]
    struct CountingWriter {
        writes: Rc<Cell<usize>>,
        written: Rc<RefCell<Vec<u8>>>,
    }

    impl AsyncWrite for CountingWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.writes.set(self.writes.get().saturating_add(1));
            self.written.borrow_mut().extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// The frames `bytes` carries, one per line, as a client would read them.
    fn frames_in(bytes: &[u8]) -> Vec<Frame> {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(|line| crate::protocol::decode::<Frame>(line).expect("a frame"))
            .collect()
    }

    /// A burst that is already queued is one write, not one per frame — and it is the same
    /// frames, whole and in order, one to a line.
    #[tokio::test]
    async fn a_burst_of_queued_frames_is_written_at_once_and_in_order() {
        let (frames, queued) = mpsc::channel(FRAME_BUFFER);
        let burst: Vec<Frame> = (0..100)
            .map(|index| Frame::Text {
                delta: format!("token {index}\nwith a newline"),
            })
            .collect();
        for frame in &burst {
            frames.try_send(frame.clone()).expect("room in the queue");
        }
        drop(frames);
        let sink = CountingWriter::default();
        let (count, bytes) = (Rc::clone(&sink.writes), Rc::clone(&sink.written));

        write_frames(sink, queued).await.expect("written");

        assert_eq!(count.get(), 1, "a hundred waiting frames are one write");
        assert_eq!(frames_in(&bytes.borrow()), burst);
    }

    /// The other direction: a frame that arrives alone is written when it arrives. Nothing is
    /// held back in the hope of a batch, so a slow stream moves frame by frame as it did.
    #[tokio::test]
    async fn a_frame_that_arrives_alone_is_written_without_waiting_for_more() {
        let (frames, queued) = mpsc::channel(FRAME_BUFFER);
        let sink = CountingWriter::default();
        let (count, bytes) = (Rc::clone(&sink.writes), Rc::clone(&sink.written));
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let writing = tokio::task::spawn_local(write_frames(sink, queued));
                for step in 1..=3_u32 {
                    frames.send(Frame::Step { step }).await.expect("queued");
                    // The writer runs when this task yields; the queue stays open throughout.
                    tokio::task::yield_now().await;
                    assert_eq!(
                        frames_in(&bytes.borrow()).last(),
                        Some(&Frame::Step { step }),
                        "written as it arrived"
                    );
                }
                assert_eq!(
                    count.get(),
                    3,
                    "one write each: there was never a second waiting"
                );
                drop(frames);
                writing.await.expect("joined").expect("written");
            })
            .await;
    }

    /// A burst larger than one batch is still every frame, in order, in more than one write.
    #[tokio::test]
    async fn a_burst_past_one_batch_is_split_between_writes_and_loses_nothing() {
        let (frames, queued) = mpsc::channel(FRAME_BUFFER);
        let burst: Vec<Frame> = (0..8)
            .map(|index| Frame::Text {
                delta: format!("{index}").repeat(WRITE_BATCH_BYTES >> 2),
            })
            .collect();
        for frame in &burst {
            frames.try_send(frame.clone()).expect("room in the queue");
        }
        drop(frames);
        let sink = CountingWriter::default();
        let (count, bytes) = (Rc::clone(&sink.writes), Rc::clone(&sink.written));

        write_frames(sink, queued).await.expect("written");

        assert!(
            (2..8).contains(&count.get()),
            "{} writes: gathered, and bounded",
            count.get()
        );
        assert_eq!(frames_in(&bytes.borrow()), burst);
    }

    /// The backlog is the turn in progress: everything a late client needs, in order, folded
    /// where folding changes nothing, and emptied when the store has the turn instead.
    #[test]
    fn the_turn_in_progress_is_kept_for_a_client_that_has_not_arrived_yet() {
        let session = held("catch-up");
        seen(
            &session,
            None,
            &Frame::User {
                text: "do it".to_owned(),
            },
        );
        seen(&session, Some(1), &Frame::Step { step: 1 });
        let text = |delta: &str| Frame::Text {
            delta: delta.to_owned(),
        };
        let reasoning = |delta: &str| Frame::Reasoning {
            delta: delta.to_owned(),
        };
        for frame in [
            text("Hel"),
            text("lo"),
            reasoning("hmm"),
            reasoning(" more"),
            text("!"),
        ] {
            seen(&session, Some(1), &frame);
        }

        let segments = session.turn_frames();
        // Ids are the session's, and a folded segment carries the id of the newest delta in it,
        // so the last segment's id is the watermark.
        let ids: Vec<u64> = segments.iter().map(|segment| segment.frame_id).collect();
        assert_eq!(ids, vec![1, 2, 4, 6, 7], "{segments:?}");
        assert_eq!(session.mark().stream_watermark, 7);
        let frames = frames_of(&session);
        // Five, not seven: two adjacent deltas of one kind are one piece of text either way,
        // and a non-delta frame between them keeps them apart.
        assert_eq!(frames.len(), 5, "{frames:?}");
        assert!(
            matches!(frames.first(), Some(Frame::User { text }) if text == "do it"),
            "the prompt comes first: {frames:?}"
        );
        assert!(matches!(frames.get(1), Some(Frame::Step { step: 1 })));
        assert!(matches!(frames.get(2), Some(Frame::Text { delta }) if delta == "Hello"));
        assert!(matches!(frames.get(3), Some(Frame::Reasoning { delta }) if delta == "hmm more"));
        assert!(matches!(frames.get(4), Some(Frame::Text { delta }) if delta == "!"));

        // Written down, there is nothing left that the store does not have, and the frontier is
        // what the store now holds.
        let mut written = session.session.borrow().clone();
        written.append(SessionEvent::UserMessage {
            text: "do it".to_owned(),
            content_blocks: None,
        });
        session.saved(context::frontier_of(&written));
        assert!(session.turn_frames().is_empty());
        assert_eq!(session.mark().frontier.event_count, 1);
    }

    /// A question the turn is waiting on is state, so a client arriving now is shown it — with
    /// the words the first client was given — and can answer it, once.
    #[test]
    fn an_open_question_is_shown_to_a_client_that_arrives_later() {
        let session = held("question");
        let (sender, _receiver) = oneshot::channel();
        let bash = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let reason = String::from("the sandbox mode `read_only` does not permit execute");
        let call_id = session.ask(bash, Some(reason.clone()), sender);
        let questions = session.open_questions();
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(
            matches!(
                questions.first(),
                Some(Frame::Approval { call_id: asked, tool, reason: Some(why) })
                    if asked == &call_id && tool == "bash" && why == &reason
            ),
            "{questions:?}"
        );
        // Answered, it is over, and it must not be asked a second time.
        assert!(session.answer(&call_id, true, Grant::Once).delivered);
        assert!(session.open_questions().is_empty());
    }

    /// What a client shows: the stored prefix it read, then its backlog, then its live frames.
    ///
    /// Folded the way a transcript folds them — a run of deltas is one answer, broken by
    /// anything else — so "exactly one copy of everything" is an equality on this list.
    fn visible(prefix: &Session, backlog: &[Frame], live: &[Frame]) -> Vec<String> {
        let mut shown: Vec<String> = Vec::new();
        for event in prefix.log().events() {
            match event {
                SessionEvent::UserMessage { text, .. } => shown.push(format!("user:{text}")),
                SessionEvent::AssistantMessage {
                    text: Some(text), ..
                } => shown.push(format!("answer:{text}")),
                _ => {}
            }
        }
        let mut answering = false;
        for frame in backlog.iter().chain(live) {
            match frame {
                Frame::User { text } => {
                    shown.push(format!("user:{text}"));
                    answering = false;
                }
                Frame::Text { delta } => {
                    match shown.last_mut() {
                        Some(last) if answering => last.push_str(delta),
                        _ => shown.push(format!("answer:{delta}")),
                    }
                    answering = true;
                }
                // A checkpoint only moves the watermark, and the rest of what a turn sends is
                // not text; either way, a run of deltas ends.
                _ => answering = false,
            }
        }
        shown
    }

    /// Reads the store as a client must: only through the advertised frontier, verified.
    fn read_through(stored: &Session, mark: &StreamMark) -> Result<Session, String> {
        let prefix = stored
            .prefix(mark.frontier.event_count)
            .map_err(|error| format!("shorter than the frontier: {error}"))?;
        let digest = prefix
            .prefix_digest(mark.frontier.event_count)
            .map_err(|error| error.to_string())?;
        if digest.as_str() == mark.frontier.prefix_blake3 {
            Ok(prefix)
        } else {
            Err(String::from("the stored prefix is not the advertised one"))
        }
    }

    /// One attached client: what the attachment said, what it was caught up with, and what came.
    struct Watcher {
        mark: StreamMark,
        backlog: Vec<Frame>,
        live: Vec<Frame>,
        queue: mpsc::Receiver<Frame>,
    }

    /// Attaches a watcher at this instant, through the real attachment barrier.
    async fn watch(registry: &Rc<Registry>, held: &Rc<Held>) -> Watcher {
        let (frames, mut queue) = mpsc::channel(FRAME_BUFFER);
        let attached = attach(registry, held, &frames).await;
        assert!(
            attached.is_ok(),
            "the barrier attaches: {:?}",
            attached.err()
        );
        let Ok(Frame::Attached { stream: mark, .. }) = queue.try_recv() else {
            panic!("the attachment comes first");
        };
        let mut backlog = Vec::new();
        let mut live = Vec::new();
        while let Ok(frame) = queue.try_recv() {
            match frame {
                Frame::Backlog { stream, segments } => {
                    assert_eq!(stream, mark, "the backlog is the attachment's own snapshot");
                    assert!(
                        segments
                            .iter()
                            .all(|segment| segment.frame_id <= mark.stream_watermark),
                        "a backlog holds nothing past its watermark"
                    );
                    backlog = segments.into_iter().map(|segment| segment.frame).collect();
                }
                // The attachment's own state frames: the approval state and the model.
                Frame::ApprovalChanged { .. } | Frame::ModelChanged { .. } => {}
                other => live.push(other),
            }
        }
        // Kept for the frames the turn sends after the barrier.
        drop(frames);
        Watcher {
            mark,
            backlog,
            live,
            queue,
        }
    }

    impl Watcher {
        /// Takes everything sent since, checking every context frame is new to this attachment.
        fn drain(&mut self) {
            while let Ok(frame) = self.queue.try_recv() {
                if let Frame::Checkpoint { envelope, .. } = &frame {
                    assert_eq!(envelope.stream_epoch, self.mark.stream_epoch);
                    assert!(
                        envelope.frame_id > self.mark.stream_watermark,
                        "a live frame is newer than the attachment"
                    );
                }
                self.live.push(frame);
            }
        }
    }

    /// The runner's side of a checkpoint: the store gets the session, the bridge the receipt.
    async fn checkpoint(registry: &Registry, progress: &mut Broadcast<'_>, session: &Session) {
        let saved = registry.agent.store.save(session).await;
        assert!(saved.is_ok(), "{saved:?}");
        progress.checkpointed(&CheckpointReceipt {
            frontier: context::frontier_of(session),
            body_digest: session.body_digest(),
            durability: nanus_domain::context::managed::Durability::ProcessCrash,
        });
    }

    /// T13: clients attach while the disk is being checkpointed under them, while a backlog is
    /// being delivered, and before and after each checkpoint — and every one of them shows every
    /// message exactly once.
    ///
    /// The turn is driven through the real progress bridge and the real attachment barrier, with
    /// the store written at each checkpoint the way a managed runner writes it. Each client then
    /// reads the store *after* the turn has moved it past every frontier any of them was given,
    /// which is the race: a client that read the file to its end would show the checkpointed part
    /// of the turn twice, once from the disk and once from the backlog or the live frames.
    #[test]
    fn attaching_while_checkpoints_race_the_disk_and_the_backlog_shows_everything_once() {
        let dir = tempfile::tempdir().expect("temp dir");
        nanus_kernel::runtime::block_on_local(async move {
            let registry = registry_over(dir.path()).await;
            let mut session = Session::new(SessionId::new("raced"), 1, "/work");
            session.upgrade_to_managed_body();
            session.append(SessionEvent::UserMessage {
                text: "earlier".to_owned(),
                content_blocks: None,
            });
            session.append(assistant("before"));
            let saved = registry.agent.store.save(&session).await;
            assert!(saved.is_ok(), "{saved:?}");
            let held = registry.hold(session.clone(), None).await.expect("held");

            let mut watchers = vec![watch(&registry, &held).await];
            let mut progress = Broadcast::new(&held, 0);
            progress.push(&Frame::User {
                text: "go".to_owned(),
            });
            progress.step_started(1);
            // The intent checkpoint before the first request: the prompt is in it, the step is
            // not, so the step's own frame stays in the backlog.
            session.append(SessionEvent::TurnStart { turn: 0 });
            session.append(SessionEvent::UserMessage {
                text: "go".to_owned(),
                content_blocks: None,
            });
            checkpoint(&registry, &mut progress, &session).await;
            progress.text("Hel");
            progress.text("lo");
            watchers.push(watch(&registry, &held).await);
            // The first step settles and is checkpointed.
            session.append(SessionEvent::StepStart { turn: 0, step: 0 });
            session.append(assistant("Hello"));
            session.append(SessionEvent::StepEnd { turn: 0, step: 0 });
            checkpoint(&registry, &mut progress, &session).await;
            watchers.push(watch(&registry, &held).await);
            progress.step_started(2);
            progress.text("more");
            watchers.push(watch(&registry, &held).await);
            session.append(SessionEvent::StepStart { turn: 0, step: 1 });
            session.append(assistant("more"));
            session.append(SessionEvent::StepEnd { turn: 0, step: 1 });
            session.append(SessionEvent::TurnEnd {
                turn: 0,
                reason: TurnEndReason::Completed,
            });
            checkpoint(&registry, &mut progress, &session).await;

            let frontiers: Vec<u64> = watchers
                .iter()
                .map(|watcher| watcher.mark.frontier.event_count)
                .collect();
            assert_eq!(
                frontiers,
                vec![2, 4, 7, 7],
                "each barrier saw the frontier of its time"
            );
            assert!(
                held.turn_frames().is_empty(),
                "the last checkpoint covered the turn"
            );

            // Every client reads the disk now, long after its own barrier.
            let stored = registry.agent.store.load(&SessionId::new("raced")).await;
            let stored = stored.expect("the store holds the turn");
            assert_eq!(stored.event_count(), 11);
            for (index, watcher) in watchers.iter_mut().enumerate() {
                watcher.drain();
                let prefix = read_through(&stored, &watcher.mark).expect("the prefix verifies");
                assert_eq!(
                    visible(&prefix, &watcher.backlog, &watcher.live),
                    vec![
                        "user:earlier",
                        "answer:before",
                        "user:go",
                        "answer:Hello",
                        "answer:more"
                    ],
                    "client {index} shows every message exactly once"
                );
            }

            // And the two ways a disk read must be refused rather than trusted: a file shorter
            // than the frontier, and one whose prefix is not the one advertised.
            let late = &watchers[3].mark;
            let shorter = stored.prefix(5).expect("a prefix");
            assert!(
                read_through(&shorter, late).is_err(),
                "a shorter file is refused"
            );
            let mut forged = Session::new(SessionId::new("raced"), 1, "/work");
            forged.upgrade_to_managed_body();
            for event in stored.log().events().iter().skip(1) {
                forged.append(event.clone());
            }
            forged.append(SessionEvent::UserMessage {
                text: "padding".to_owned(),
                content_blocks: None,
            });
            assert!(
                read_through(&forged, late).is_err(),
                "a different prefix is refused"
            );
        });
    }

    /// An assistant message with only text, as a settled step records one.
    fn assistant(text: &str) -> SessionEvent {
        SessionEvent::AssistantMessage {
            replay: None,
            text: Some(text.to_owned()),
            reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
            interrupted: false,
            model: None,
            effort: None,
        }
    }

    /// A checkpoint before a step's request keeps that step's frames, one after the step has
    /// produced output retires them, and an older receipt moves nothing back.
    #[test]
    fn a_checkpoint_retires_exactly_the_segments_it_covers() {
        let session = held("retire");
        let mut progress = Broadcast::new(&session, 3);
        progress.push(&Frame::User {
            text: "go".to_owned(),
        });
        progress.step_started(1);
        let frontier = |count: u64| ContextFrontier {
            session_id: String::from("retire"),
            event_count: count,
            prefix_blake3: nanus_domain::context::managed::Digest::of(&count.to_le_bytes()),
            projection_revision: 0,
        };
        let receipt = |count: u64| CheckpointReceipt {
            frontier: frontier(count),
            body_digest: nanus_domain::context::managed::Digest::empty(),
            durability: nanus_domain::context::managed::Durability::ProcessCrash,
        };
        progress.checkpointed(&receipt(2));
        assert_eq!(frames_of(&session), vec![Frame::Step { step: 1 }]);
        progress.reasoning("hmm");
        progress.checkpointed(&receipt(5));
        assert!(
            frames_of(&session).is_empty(),
            "the settled step is on disk"
        );
        progress.step_started(2);
        progress.text("next");
        // A stale receipt: the frontier and the backlog stay where they are.
        progress.checkpointed(&receipt(4));
        assert_eq!(session.frontier.borrow().event_count, 5);
        assert_eq!(frames_of(&session).len(), 2, "{:?}", session.turn_frames());
        let tags: Vec<(Option<u64>, Option<u64>)> = session
            .turn_frames()
            .iter()
            .map(|segment| (segment.turn, segment.step))
            .collect();
        assert_eq!(tags, vec![(Some(3), Some(2)), (Some(3), Some(2))]);
    }

    /// The status a step publishes reaches every viewer as a context frame of its own, with the
    /// turn, the step and a fresh id, and a status read during the turn is answered from that
    /// snapshot — while the turn holds the session, which the read must never borrow.
    // The borrow held across the read is the point: it is what a running turn does, and a read
    // that borrowed the session would panic here.
    #[allow(clippy::await_holding_refcell_ref)]
    #[test]
    fn a_published_status_reaches_viewers_and_answers_a_read_during_the_turn() {
        let dir = tempfile::tempdir().expect("temp dir");
        nanus_kernel::runtime::block_on_local(async move {
            let registry = registry_over(dir.path()).await;
            let session = held("status");
            let (frames, mut queue) = mpsc::channel(FRAME_BUFFER);
            session.viewers.borrow_mut().push((1, frames.clone()));
            let status = hand_built_status(&session);
            let mut progress = Broadcast::new(&session, 2);
            progress.step_started(1);
            progress.context_status(&status);
            let _step = queue.try_recv();
            let Ok(Frame::ContextStatus { envelope, payload }) = queue.try_recv() else {
                panic!("the status is its own frame");
            };
            assert_eq!(envelope.turn, Some(2));
            assert_eq!(envelope.step, Some(1));
            assert_eq!(envelope.frame_id, 2);
            assert_eq!(envelope.stream_epoch, session.epoch);
            assert_eq!(payload.revision, 4);
            assert_eq!(payload.mode, crate::protocol::ContextModeState::Managed);

            // A read while the turn runs: the session is mutably borrowed, exactly as a turn
            // borrows it, and the read is answered from the snapshot without touching it.
            session.busy.set(true);
            let borrowed = session.session.borrow_mut();
            let (asker, mut answers) = mpsc::channel(FRAME_BUFFER);
            context::answer(
                &registry,
                &asker,
                &session,
                crate::protocol::ContextAction::Status,
            )
            .await;
            drop(borrowed);
            let Ok(Frame::ContextStatus { envelope, payload }) = answers.try_recv() else {
                panic!("a read during the turn is answered from the snapshot");
            };
            assert_eq!(payload.revision, 4);
            assert_eq!((envelope.turn, envelope.step), (Some(2), Some(1)));
            assert!(envelope.frame_id > 2, "the answer takes a fresh id");

            // And a reset while the turn runs is refused, changing nothing.
            context::answer(
                &registry,
                &asker,
                &session,
                crate::protocol::ContextAction::Reset,
            )
            .await;
            assert!(
                matches!(answers.try_recv(), Ok(Frame::Refused { ref message, .. })
                    if message.contains("turn is running")),
                "a reset of a busy session is refused"
            );
            assert!(session.busy.get(), "the turn still holds the session");
        });
    }

    /// A status read on an idle legacy session asks the runner, never a snapshot, and a status
    /// the runner cannot give is a refusal with its reason rather than a frame with a guess.
    #[test]
    fn an_idle_legacy_status_is_read_from_the_runner() {
        let dir = tempfile::tempdir().expect("temp dir");
        nanus_kernel::runtime::block_on_local(async move {
            let registry = registry_over(dir.path()).await;
            let session = held("idle");
            let (asker, mut answers) = mpsc::channel(FRAME_BUFFER);
            context::answer(
                &registry,
                &asker,
                &session,
                crate::protocol::ContextAction::Status,
            )
            .await;
            match answers.try_recv() {
                Ok(Frame::ContextStatus { envelope, payload }) => {
                    assert_eq!(payload.mode, crate::protocol::ContextModeState::Legacy);
                    assert_eq!((envelope.turn, envelope.step), (None, None));
                }
                Ok(Frame::Refused { message, .. }) => {
                    assert!(message.contains("context status"), "{message}");
                }
                other => panic!("expected a status or its refusal, got {other:?}"),
            }
        });
    }

    /// F20: a quarantined session reports that it cannot run, whatever its selection could do.
    #[test]
    fn a_quarantined_session_reports_itself_unready() {
        let dir = tempfile::tempdir().expect("temp dir");
        nanus_kernel::runtime::block_on_local(async move {
            let registry = registry_over(dir.path()).await;
            let session = held("quarantined");
            session.quarantine(String::from("an uncertain commit could not be reconciled"));
            let (asker, mut answers) = mpsc::channel(FRAME_BUFFER);
            context::answer(
                &registry,
                &asker,
                &session,
                crate::protocol::ContextAction::Status,
            )
            .await;
            match answers.try_recv() {
                Ok(Frame::ContextStatus { payload, .. }) => {
                    assert!(!payload.managed_ready);
                    assert_eq!(
                        payload.unavailable_reason.as_deref(),
                        Some("checkpoint_unknown")
                    );
                }
                other => panic!("expected a status, got {other:?}"),
            }
        });
    }

    /// A context status built by hand, as a managed step would publish it.
    fn hand_built_status(held: &Held) -> ContextStatus {
        ContextStatus {
            mode: nanus_domain::context::managed::ContextMode::Managed,
            revision: 4,
            frontier: held.frontier.borrow().clone(),
            estimate_input_tokens: Some(1_000),
            estimate_protected_tokens: None,
            output_reserve_tokens: 4_096,
            estimator: String::from("bytes/4"),
            hidden_fragments: 1,
            protected_fragments: 2,
            goal_revision: None,
            goal_data_available: false,
            recall_available: true,
            archive_available: false,
            last_decision: None,
            profile_digest: nanus_domain::context::managed::Digest::of(b"profile"),
            managed_ready: true,
            unavailable_reason: None,
        }
    }

    /// A step whose prompt was trimmed tells every client watching, and the notice is part of
    /// the turn they would be caught up with.
    #[tokio::test]
    async fn a_trimmed_prompt_reaches_every_viewer_and_the_backlog() {
        let session = held("trimmed");
        let (frames, mut queued) = mpsc::channel(FRAME_BUFFER);
        session.viewers.borrow_mut().push((1, frames));

        let elision = nanus_domain::Elision {
            dropped_messages: 12,
            dropped_turns: 2,
            kept_tokens: 100,
            budget: 200,
        };
        Broadcast::new(&session, 0).elided(&elision);

        match queued.try_recv() {
            Ok(Frame::Elided {
                dropped_messages,
                dropped_turns,
            }) => {
                assert_eq!(dropped_messages, 12);
                assert_eq!(dropped_turns, 2);
            }
            other => panic!("expected a notice, got {other:?}"),
        }
        // And a client that attaches after the trim is caught up with it: the notice belongs to
        // the turn it happened in.
        assert!(
            matches!(frames_of(&session).first(), Some(Frame::Elided { .. })),
            "{:?}",
            session.turn_frames()
        );
    }

    /// A connection with no room for the reply is refused rather than half attached.
    ///
    /// The attachment's own two frames are queued without waiting, because a wait there would
    /// let a live frame in ahead of them. A client that cannot take them has stopped reading,
    /// and it is *unregistered* rather than left subscribed: a viewer registered and unanswered
    /// would receive the turn while waiting for a reply that was dropped, which is a hang with
    /// nothing to read. The refusal goes out on the awaiting path instead, which the client's
    /// own reading makes room for.
    #[test]
    fn a_connection_with_no_room_for_the_reply_is_refused_rather_than_attached() {
        let dir = tempfile::tempdir().expect("temp dir");
        nanus_kernel::runtime::block_on_local(async move {
            let registry = registry_over(dir.path()).await;
            let session = held("no-room");
            // Room for one frame, already taken: what a client that has fallen behind looks
            // like. The receiver is held rather than drained, so the queue is still full when
            // the attachment tries to answer.
            let (frames, _queued) = mpsc::channel(1);
            frames.try_send(Frame::Bye).expect("the one slot");

            // The refusal must not wait for the room it cannot have: it is returned here, and the
            // reply it becomes travels the awaiting path in `watch_opened`, which the client's
            // own reading makes room for — the path a refused claim already takes, asserted end
            // to end in `nanus-link`'s socket tests.
            let Err(message) = attach(&registry, &session, &frames).await else {
                panic!("a connection with no room cannot be attached");
            };
            assert!(message.contains("too far behind"), "{message}");
            assert!(
                session.viewers.borrow().is_empty(),
                "the registration is taken back rather than left standing"
            );
        });
    }

    #[tokio::test]
    async fn a_request_from_a_viewer_that_was_detached_is_refused() {
        let session = held("refused");
        let (frames, mut queued) = mpsc::channel(FRAME_BUFFER);
        let viewer = 7;
        session.viewers.borrow_mut().push((viewer, frames.clone()));

        // While the viewer is attached a request is acted on, and nothing is said to it.
        assert!(
            !refuse_if_detached(&frames, Some(&(viewer, Rc::clone(&session)))).await,
            "an attached viewer is not refused"
        );
        assert!(
            queued.try_recv().is_err(),
            "an accepted request says nothing"
        );

        // Detached, which is what falling behind the ending does to a connection: the same
        // request must not act on the session, and the client has to be told why rather
        // than watching nothing happen.
        session.unview(viewer);
        assert!(
            refuse_if_detached(&frames, Some(&(viewer, Rc::clone(&session)))).await,
            "a detached viewer is refused"
        );
        match queued.try_recv() {
            Ok(Frame::Failed { message }) => assert!(
                message.contains("attach again"),
                "the refusal says how to recover: {message}"
            ),
            other => panic!("expected a refusal, got {other:?}"),
        }

        // A connection that never attached is not detached, it is unattached: prompting it
        // is a different mistake with a different message.
        assert!(
            !refuse_if_detached(&frames, None).await,
            "a connection with no session is left to the caller"
        );
    }

    /// The ending is the one frame a client cannot be allowed to miss, so a viewer that
    /// never makes room is dropped rather than waited for.
    // Paused time so the test does not wait the real timeout out; the timeout is still the
    // production constant, and it is still what ends the send.
    #[tokio::test(start_paused = true)]
    async fn a_viewer_that_cannot_make_room_for_an_ending_is_detached() {
        let session = held("ending");
        let ending = Frame::Done {
            answer: "done".to_owned(),
            reason: TurnEnd::Completed,
        };

        let (roomy, mut roomy_queue) = mpsc::channel(FRAME_BUFFER);
        session.viewers.borrow_mut().push((1, roomy));

        // A viewer whose connection, and therefore whose writer task, has gone.
        let (gone, receiver) = mpsc::channel(FRAME_BUFFER);
        session.viewers.borrow_mut().push((2, gone));
        drop(receiver);

        // A viewer that is still connected but not reading, with its queue already full.
        let (stalled, _unread) = mpsc::channel(1);
        stalled
            .try_send(Frame::Bye)
            .expect("one frame fits in a queue of one");
        session.viewers.borrow_mut().push((3, stalled));

        broadcast_end(&session, ending).await;

        assert!(
            session.is_watching(1),
            "a viewer that made room stays attached"
        );
        assert!(
            matches!(roomy_queue.try_recv(), Ok(Frame::Done { .. })),
            "and it received the ending"
        );
        assert!(
            !session.is_watching(2),
            "a viewer whose client left is gone"
        );
        assert!(
            !session.is_watching(3),
            "a viewer that never made room is detached"
        );
    }

    /// A prompt is the other frame a watcher cannot be allowed to miss: an answer to a
    /// question it never saw is a conversation that cannot be read. It waits for room, and
    /// the client that asked is skipped because its own words are already on its screen.
    // Paused time, as above: the timeout is the production constant and still fires.
    #[tokio::test(start_paused = true)]
    async fn a_prompt_reaches_every_watcher_or_that_watcher_is_detached() {
        let session = held("prompt");
        let (asker, mut asker_queue) = mpsc::channel(FRAME_BUFFER);
        let (watcher, mut watcher_queue) = mpsc::channel(FRAME_BUFFER);
        let (stalled, _unread) = mpsc::channel(1);
        stalled
            .try_send(Frame::Bye)
            .expect("one frame fits in a queue of one");
        session.viewers.borrow_mut().push((1, asker));
        session.viewers.borrow_mut().push((2, watcher));
        session.viewers.borrow_mut().push((3, stalled));

        broadcast_awaited(
            &session,
            Frame::User {
                text: "hello".to_owned(),
            },
            Some(1),
        )
        .await;

        assert!(
            asker_queue.try_recv().is_err(),
            "the asker is not sent its own prompt back"
        );
        assert!(
            matches!(watcher_queue.try_recv(), Ok(Frame::User { text }) if text == "hello"),
            "a watcher is told what was asked"
        );
        assert!(
            !session.is_watching(3),
            "a watcher that could not be told is detached rather than left guessing"
        );
    }

    /// Three connections watching one session while its turn ends: the first has a full queue
    /// that nobody is reading, the second is about to move to another session, and the third
    /// stays where it is.
    struct Crowd {
        registry: Rc<Registry>,
        left: Rc<Held>,
        joined: Rc<Held>,
        stalled: u64,
        stalled_queue: mpsc::Receiver<Frame>,
        mover: mpsc::Sender<Frame>,
        mover_queue: mpsc::Receiver<Frame>,
        watching: Option<(u64, Rc<Held>)>,
        stayer: u64,
        stayer_queue: mpsc::Receiver<Frame>,
    }

    impl Crowd {
        /// Attaches the three through the paths a connection takes, and empties what the two
        /// that were answered were told, so what is queued afterwards is the ending alone.
        async fn gather(dir: &Path) -> Self {
            let registry = registry_over(dir).await;
            let left = held("left");
            let (stalled_sender, stalled_queue) = mpsc::channel(1);
            stalled_sender
                .try_send(Frame::Bye)
                .expect("one frame fits in a queue of one");
            // Registered without an answer, because there is no room for one: what matters is
            // that it is first in the list, so the ending waits on it before the others.
            let stalled = registry.view(&left, &stalled_sender);
            let (mover, mut mover_queue) = mpsc::channel(FRAME_BUFFER);
            let watching = attach(&registry, &left, &mover).await.expect("attached");
            let (stayer_sender, mut stayer_queue) = mpsc::channel(FRAME_BUFFER);
            let (stayer, _) = attach(&registry, &left, &stayer_sender)
                .await
                .expect("attached");
            drained(&mut mover_queue);
            drained(&mut stayer_queue);
            Self {
                registry,
                left,
                joined: held("joined"),
                stalled,
                stalled_queue,
                mover,
                mover_queue,
                watching: Some(watching),
                stayer,
                stayer_queue,
            }
        }

        /// Ends the turn, and moves the second connection while the ending waits on the first.
        ///
        /// The move is what a connection does on `new` or `attach`: release the session it was
        /// watching, then attach to the other. The first connection makes room afterwards when
        /// `room` is set, and never otherwise.
        async fn end_while_moving(&mut self, ending: Frame, room: bool) {
            self.send_while_moving(ending, Scope::Session, room).await;
        }

        /// Sends `frame` the way a frame of `scope` goes out — the session's through the
        /// ending's path, the agent's through the agent's — and moves the second connection
        /// while it waits on the first, as [`Self::end_while_moving`] describes.
        async fn send_while_moving(&mut self, frame: Frame, scope: Scope, room: bool) {
            let left = Rc::clone(&self.left);
            let mut broadcast = std::pin::pin!(async move {
                match scope {
                    Scope::Session => broadcast_end(&left, frame).await,
                    Scope::Agent => broadcast_agent(&left, frame).await,
                }
            });
            assert!(
                futures::poll!(broadcast.as_mut()).is_pending(),
                "the frame waits for room in the first connection's queue"
            );
            release(&mut self.watching);
            let moved = attach(&self.registry, &self.joined, &self.mover).await;
            self.watching = Some(moved.expect("attached to the other session"));
            if room {
                assert!(matches!(self.stalled_queue.try_recv(), Ok(Frame::Bye)));
            }
            broadcast.await;
        }

        /// What the moved connection was sent, which must begin with its new attachment and
        /// must not hold the session's ending anywhere.
        fn assert_mover_saw_only_the_session_it_joined(&mut self) {
            let seen = drained(&mut self.mover_queue);
            assert!(
                matches!(seen.first(), Some(Frame::Attached { session, .. })
                    if session.session == "joined"),
                "{seen:?}"
            );
            assert!(
                !seen
                    .iter()
                    .any(|frame| matches!(frame, Frame::Done { .. } | Frame::Failed { .. })),
                "the session it left must not end a turn in the one it joined: {seen:?}"
            );
            assert!(
                self.joined
                    .is_watching(self.watching.as_ref().expect("watching").0)
            );
        }
    }

    /// Every frame queued for a connection, oldest first.
    fn drained(queue: &mut mpsc::Receiver<Frame>) -> Vec<Frame> {
        core::iter::from_fn(|| queue.try_recv().ok()).collect()
    }

    /// A connection that leaves a session while the session's ending waits on a slower viewer
    /// is not sent that ending once the wait is over — and the viewers that stayed still are.
    ///
    /// The ending is sent from a list read before the wait, and the connection's queue is the
    /// same queue in either session, so without asking again the ending would arrive after the
    /// other session's `Attached` and close a turn there that never ran.
    #[tokio::test(start_paused = true)]
    async fn an_ending_does_not_follow_a_connection_into_the_session_it_moved_to() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut crowd = Crowd::gather(dir.path()).await;
        let ending = Frame::Done {
            answer: "done".to_owned(),
            reason: TurnEnd::Completed,
        };

        crowd.end_while_moving(ending, true).await;

        crowd.assert_mover_saw_only_the_session_it_joined();
        // The other direction: the viewers still watching were waited for and told.
        assert!(
            matches!(crowd.stalled_queue.try_recv(), Ok(Frame::Done { .. })),
            "a slow viewer that made room in time is sent the ending"
        );
        assert!(crowd.left.is_watching(crowd.stalled), "and stays attached");
        assert!(
            matches!(
                drained(&mut crowd.stayer_queue).as_slice(),
                [Frame::Done { .. }]
            ),
            "a viewer that stayed is sent the ending once"
        );
        assert!(crowd.left.is_watching(crowd.stayer));
    }

    /// A failed turn is an ending too, and a viewer that never makes room is still detached
    /// while a connection moves away behind it.
    // Paused time, as above: the timeout is the production constant and still fires.
    #[tokio::test(start_paused = true)]
    async fn a_failure_does_not_follow_a_connection_that_moved_while_a_viewer_timed_out() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut crowd = Crowd::gather(dir.path()).await;
        let ending = Frame::Failed {
            message: "the model went away".to_owned(),
        };

        crowd.end_while_moving(ending, false).await;

        crowd.assert_mover_saw_only_the_session_it_joined();
        assert!(
            !crowd.left.is_watching(crowd.stalled),
            "a viewer that never made room is detached"
        );
        assert!(
            matches!(crowd.stalled_queue.try_recv(), Ok(Frame::Bye)),
            "and was sent nothing past what already filled its queue"
        );
        assert!(crowd.stalled_queue.try_recv().is_err());
        assert!(
            matches!(
                drained(&mut crowd.stayer_queue).as_slice(),
                [Frame::Failed { .. }]
            ),
            "a viewer that stayed is sent the ending even after another timed out"
        );
        assert!(crowd.left.is_watching(crowd.stayer));
    }

    /// The agent's state is not the session's, so it does follow a connection that moved while
    /// it waited on a slower viewer: the agent tells its sessions one after another, and a
    /// connection that moved to one already told would otherwise hear it from neither.
    // Paused time, as above: the timeout is the production constant and still fires.
    #[tokio::test(start_paused = true)]
    async fn the_agents_state_follows_a_connection_into_the_session_it_moved_to() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut crowd = Crowd::gather(dir.path()).await;
        let switched = || Frame::ModelChanged {
            model: "switched".to_owned(),
        };
        let is_switched = |frame: Option<&Frame>| matches!(frame, Some(Frame::ModelChanged { model }) if model == "switched");

        crowd
            .send_while_moving(switched(), Scope::Agent, true)
            .await;

        let seen = drained(&mut crowd.mover_queue);
        assert!(
            matches!(seen.first(), Some(Frame::Attached { session, .. })
                if session.session == "joined"),
            "{seen:?}"
        );
        assert!(
            is_switched(seen.last()),
            "the moved connection is told: {seen:?}"
        );
        assert!(is_switched(crowd.stalled_queue.try_recv().ok().as_ref()));
        let stayed = drained(&mut crowd.stayer_queue);
        assert!(
            stayed.len() == 1 && is_switched(stayed.first()),
            "{stayed:?}"
        );
    }

    /// A connection whose own queue is full when the ending goes out, and which moves once it
    /// has made room, is not sent the ending in the session it moved to; one that stays is.
    ///
    /// Asking before the wait cannot catch this: the ending was already waiting on this very
    /// connection when it moved, and the room it is handed is room the move left too.
    #[tokio::test(start_paused = true)]
    async fn an_ending_waiting_on_a_connections_own_queue_does_not_follow_it_when_it_moves() {
        for moves in [true, false] {
            let dir = tempfile::tempdir().expect("temp dir");
            let registry = registry_over(dir.path()).await;
            let left = held("left");
            let (frames, mut queue) = mpsc::channel(8);
            let mut watching = Some(attach(&registry, &left, &frames).await.expect("attached"));
            drained(&mut queue);
            while frames.try_send(Frame::Bye).is_ok() {}
            let ending = Frame::Done {
                answer: "done".to_owned(),
                reason: TurnEnd::Completed,
            };
            let mut broadcast = std::pin::pin!(broadcast_end(&left, ending));
            assert!(futures::poll!(broadcast.as_mut()).is_pending());
            // The client reads its queue: the first slot freed is handed to the waiting ending,
            // and the rest are free for whatever the connection does next.
            assert!(drained(&mut queue).iter().all(|f| matches!(f, Frame::Bye)));
            if moves {
                release(&mut watching);
                let joined = held("joined");
                let moved = attach(&registry, &joined, &frames).await.expect("moved");
                assert!(joined.is_watching(moved.0));
            }
            broadcast.await;
            let seen = drained(&mut queue);
            if moves {
                assert!(
                    matches!(seen.first(), Some(Frame::Attached { session, .. })
                        if session.session == "joined"),
                    "{seen:?}"
                );
                assert!(
                    !seen.iter().any(|f| matches!(f, Frame::Done { .. })),
                    "{seen:?}"
                );
            } else {
                assert!(matches!(seen.as_slice(), [Frame::Done { .. }]), "{seen:?}");
                assert!(left.is_watching(watching.expect("still watching").0));
            }
        }
    }

    /// A question reaches every client attached to the session, and the first answer settles
    /// it: the second client is not asked again, and a later answer changes nothing.
    #[tokio::test]
    async fn a_question_reaches_the_viewers_and_the_first_answer_settles_it() {
        let session = held("approval");
        let (first, mut first_queue) = mpsc::channel(FRAME_BUFFER);
        let (second, mut second_queue) = mpsc::channel(FRAME_BUFFER);
        session.viewers.borrow_mut().push((1, first));
        session.viewers.borrow_mut().push((2, second));

        let approver = LinkApprover { held: &session };
        let name = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let request = ApprovalRequest::new(name).with_reason("a reason");
        let answering = async {
            let question = first_queue.try_recv();
            assert!(
                matches!(
                    question,
                    Ok(Frame::Approval { ref tool, ref reason, .. })
                        if tool == "bash" && reason.as_deref() == Some("a reason")
                ),
                "the first viewer is asked which tool: {question:?}"
            );
            let Ok(Frame::Approval { call_id, .. }) = question else {
                return;
            };
            assert!(
                matches!(second_queue.try_recv(), Ok(Frame::Approval { .. })),
                "and so is the second: every client sees the question"
            );
            assert!(
                session.answer(&call_id, true, Grant::Once).delivered,
                "the first answer settles the question"
            );
            // The first answer wins: a second one finds nothing to settle.
            assert!(
                !session.answer(&call_id, false, Grant::Once).delivered,
                "the question is already settled"
            );
        };
        let (outcome, ()) = tokio::join!(approver.decide(request), answering);
        assert_eq!(outcome, ApprovalOutcome::AllowedOnce);
        assert!(
            session.approvals.borrow().is_empty(),
            "no answered question is left waiting"
        );
    }

    /// An `always` answer grants the tool for the session: the next question about the same
    /// tool is not asked, and a different tool still is.
    #[tokio::test]
    async fn an_always_answer_records_the_tool_for_the_session() {
        let session = held("always");
        let (sender, _receiver) = oneshot::channel();
        let bash = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let call_id = session.ask(bash.clone(), None, sender);
        assert_eq!(
            session.answer(&call_id, true, Grant::Session),
            Answered {
                delivered: true,
                widened: false,
            },
            "the answer settles the question, and grants nothing beyond the session"
        );
        assert!(session.is_approved(&bash), "the tool is granted");
        let read = ToolName::new("read").unwrap_or_else(|_| panic!("a valid tool name"));
        assert!(
            !session.is_approved(&read),
            "a different tool was not granted by answering about bash"
        );

        // A subsequent question about the granted tool is answered without asking anyone.
        let approver = LinkApprover { held: &session };
        let outcome = approver.decide(ApprovalRequest::new(bash)).await;
        assert_eq!(outcome, ApprovalOutcome::AllowedOnce);
        assert!(
            session.approvals.borrow().is_empty(),
            "a granted tool opens no question"
        );
    }

    /// `always` on a denial grants nothing: the toggle to remember is only on an allow.
    #[tokio::test]
    async fn an_always_answer_on_a_refusal_records_nothing() {
        let session = held("refused-always");
        let (sender, _receiver) = oneshot::channel();
        let bash = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let call_id = session.ask(bash.clone(), None, sender);
        assert!(session.answer(&call_id, false, Grant::Session).delivered);
        assert!(!session.is_approved(&bash), "a refusal grants nothing");
    }

    /// A tool that is never run: the agent-wide grant only needs the registry to hold its name.
    struct NeverRun;

    impl nanus_domain::ToolExecutor for NeverRun {
        fn execute(&self, call: nanus_domain::ToolCall) -> nanus_domain::ToolFuture {
            Box::pin(async move { nanus_domain::ToolResult::failure(call.id, "never run") })
        }
    }

    /// A runner whose registry holds `bash`, which is what an agent-wide grant is recorded on.
    fn runner_with_bash() -> AgentRunner {
        let mut registry = ToolRegistry::new();
        let schema = nanus_domain::ToolSchema {
            name: ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name")),
            description: "a test tool".to_owned(),
            parameters: serde_json::json!({ "type": "object" }),
        };
        assert!(
            registry
                .register(nanus_domain::ToolDefinition::new(schema, NeverRun))
                .is_ok()
        );
        let config = AgentConfig::new(4, 1, "silent", 4096).expect("a valid config");
        AgentRunner::new(
            Rc::new(Box::new(SilentLlm)),
            nanus_bundle::ToolRegistryHandle::new(registry),
            "a test",
            config,
            SystemClock::new().handle(),
        )
        .expect("a valid runner")
    }

    /// An agent-wide answer is recorded on the runner every session is gated by, not in the
    /// session that asked, and it says it widened the set only the first time.
    #[tokio::test]
    async fn an_agent_wide_answer_records_the_tool_on_the_runner() {
        let runner = runner_with_bash();
        let session = held("agent-wide");
        let bash = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let (sender, _receiver) = oneshot::channel();
        let call_id = session.ask(bash.clone(), None, sender);
        assert_eq!(
            session.answer(&call_id, true, Grant::Agent(&runner)),
            Answered {
                delivered: true,
                widened: true,
            }
        );
        assert_eq!(runner.approved_tools(), vec![bash.clone()]);
        assert!(
            !session.is_approved(&bash),
            "the grant is the agent's, so it is not kept a second time in the session"
        );

        let (sender, _receiver) = oneshot::channel();
        let call_id = session.ask(bash, None, sender);
        assert!(
            !session
                .answer(&call_id, true, Grant::Agent(&runner))
                .widened,
            "a second agent-wide answer for the same tool changes nothing to announce"
        );
    }

    /// The other direction: a refusal, or an allow-once answer, approves nothing on the agent
    /// whatever scope it names.
    #[tokio::test]
    async fn a_refusal_or_a_one_call_answer_approves_nothing_on_the_agent() {
        let runner = runner_with_bash();
        let session = held("not-agent-wide");
        let bash = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let (sender, _receiver) = oneshot::channel();
        let call_id = session.ask(bash.clone(), None, sender);
        let refused = session.answer(&call_id, false, Grant::Agent(&runner));
        assert!(refused.delivered && !refused.widened, "{refused:?}");
        let (sender, _receiver) = oneshot::channel();
        let call_id = session.ask(bash.clone(), None, sender);
        assert!(!session.answer(&call_id, true, Grant::Once).widened);
        assert!(runner.approved_tools().is_empty());
        assert!(!session.is_approved(&bash));
    }

    /// Nobody attached means nobody to answer, and the turn is told so rather than left
    /// waiting for an answer that cannot come. This is the fail-closed direction over the
    /// link.
    #[tokio::test]
    async fn a_question_with_nobody_attached_is_unavailable() {
        let session = held("unattended");
        let approver = LinkApprover { held: &session };
        let name = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let outcome = approver.decide(ApprovalRequest::new(name)).await;
        assert_eq!(outcome, ApprovalOutcome::Unavailable);
        assert!(
            session.approvals.borrow().is_empty(),
            "no question is left open for a client that is not there"
        );
    }

    /// A viewer dropped for falling behind is as gone as one that hung up: when it was the last
    /// one, the question it was asked goes with it and the turn is denied rather than left
    /// waiting on a client nothing is being sent to.
    // Paused time, so the production timeout is what detaches the viewer without being waited out.
    #[tokio::test(start_paused = true)]
    async fn a_last_viewer_dropped_for_falling_behind_takes_the_question_with_it() {
        let session = held("stalled-asker");
        let (stalled, _unread) = mpsc::channel(1);
        session.viewers.borrow_mut().push((1, stalled));
        let name = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let (sender, mut receiver) = oneshot::channel();
        let _call_id = session.ask(name, None, sender);

        // The queue of one is full after the first frame, so the second finds no room.
        broadcast_agent(&session, Frame::Bye).await;
        assert!(session.is_watching(1), "a viewer with room stays attached");
        assert!(
            receiver.try_recv().is_err() && !session.approvals.borrow().is_empty(),
            "and its question stays open"
        );
        broadcast_agent(&session, Frame::Bye).await;

        assert!(!session.is_watching(1), "the stalled viewer is detached");
        assert!(
            session.approvals.borrow().is_empty(),
            "nobody is attached, so no question is left open"
        );
        assert!(
            matches!(
                receiver.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ),
            "the waiting turn is told nobody will answer"
        );
    }

    /// The other direction: while somebody is still attached the question stays open, because
    /// that somebody can answer it.
    #[tokio::test(start_paused = true)]
    async fn a_question_outlives_a_dropped_viewer_while_another_is_attached() {
        let session = held("one-left");
        let (stalled, _unread) = mpsc::channel(1);
        stalled
            .try_send(Frame::Bye)
            .expect("one frame fits in a queue of one");
        session.viewers.borrow_mut().push((1, stalled));
        let (reading, _queue) = mpsc::channel(FRAME_BUFFER);
        session.viewers.borrow_mut().push((2, reading));
        let name = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let (sender, mut receiver) = oneshot::channel();
        let call_id = session.ask(name, None, sender);

        broadcast_agent(&session, Frame::Bye).await;

        assert!(!session.is_watching(1) && session.is_watching(2));
        assert!(
            session.answer(&call_id, true, Grant::Once).delivered,
            "the viewer that is left can still answer"
        );
        assert_eq!(receiver.try_recv().ok(), Some(ApprovalOutcome::AllowedOnce));
    }

    /// A viewer whose queue closed under a progress frame is removed the same way, and takes
    /// the open question with it when it was the last.
    #[tokio::test]
    async fn a_last_viewer_whose_queue_closed_takes_the_question_with_it() {
        let session = held("closed-asker");
        let (gone, receiver) = mpsc::channel(FRAME_BUFFER);
        session.viewers.borrow_mut().push((1, gone));
        drop(receiver);
        let name = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let (sender, mut answer) = oneshot::channel();
        let _call_id = session.ask(name, None, sender);

        Broadcast::new(&session, 0).send(&Frame::Step { step: 1 });

        assert!(!session.is_watching(1));
        assert!(matches!(
            answer.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    /// The refusal a detached connection gets says to attach again, so attaching again is
    /// acted on: the connection forgets the session it was dropped from and is told nothing.
    #[tokio::test]
    async fn a_detached_connection_may_attach_again() {
        let session = held("fell-behind");
        let (frames, mut queued) = mpsc::channel(FRAME_BUFFER);
        let drafts = maintenance::SharedDrafts::default();
        for request in [
            Request::Attach {
                session: "fell-behind".to_owned(),
            },
            Request::New { name: None },
        ] {
            // Watching by its own account, and in nobody's list: detached.
            let mut watching = Some((7, Rc::clone(&session)));
            assert!(
                forget_if_detached(&frames, &mut watching, &drafts, &request).await,
                "{request:?} is the way back in, and is acted on"
            );
            assert!(
                watching.is_none(),
                "the session it was dropped from is let go"
            );
            assert!(queued.try_recv().is_err(), "and nothing is refused");
        }
    }

    /// The other direction: anything else from a detached connection is refused, once, with the
    /// sentence that says how to recover — and the connection is unattached from then on, so the
    /// next request is answered as any unattached connection's is rather than refused for ever.
    #[tokio::test]
    async fn a_detached_connection_is_told_once_and_is_then_unattached() {
        let session = held("told-once");
        let (frames, mut queued) = mpsc::channel(FRAME_BUFFER);
        let drafts = maintenance::SharedDrafts::default();
        let mut watching = Some((7, Rc::clone(&session)));
        let prompt = Request::Prompt {
            text: "still there?".to_owned(),
        };

        assert!(
            !forget_if_detached(&frames, &mut watching, &drafts, &prompt).await,
            "a prompt into a session it no longer follows is not acted on"
        );
        match queued.try_recv() {
            Ok(Frame::Failed { message }) => assert!(message.contains("attach again"), "{message}"),
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert!(watching.is_none());

        assert!(
            forget_if_detached(&frames, &mut watching, &drafts, &prompt).await,
            "an unattached connection is left to the request's own handling"
        );
        assert!(queued.try_recv().is_err(), "it is not told a second time");
    }

    /// A connection that is attached is neither refused nor made to forget anything.
    #[tokio::test]
    async fn an_attached_connection_keeps_its_session() {
        let session = held("attached");
        let (frames, mut queued) = mpsc::channel(FRAME_BUFFER);
        session.viewers.borrow_mut().push((7, frames.clone()));
        let drafts = maintenance::SharedDrafts::default();
        let mut watching = Some((7, Rc::clone(&session)));
        let prompt = Request::Prompt {
            text: "go on".to_owned(),
        };
        assert!(forget_if_detached(&frames, &mut watching, &drafts, &prompt).await);
        assert!(watching.is_some());
        assert!(queued.try_recv().is_err());
    }

    /// An abandoned question cannot be answered afterwards, which is what keeps a late
    /// answer from deciding the next turn's call.
    #[tokio::test]
    async fn an_abandoned_question_cannot_be_answered() {
        let session = held("abandoned");
        let (sender, receiver) = oneshot::channel();
        let name = ToolName::new("bash").unwrap_or_else(|_| panic!("a valid tool name"));
        let call_id = session.ask(name, Some(String::from("a test reason")), sender);
        assert_eq!(session.approvals.borrow().len(), 1, "the question is open");
        session.abandon_approvals();
        assert!(
            !session.answer(&call_id, true, Grant::Once).delivered,
            "the abandoned question is gone"
        );
        assert!(
            receiver.await.is_err(),
            "the waiting approver sees the question go away"
        );
    }

    #[test]
    fn a_finished_turn_is_reaped_before_the_next_one_is_spawned() {
        let dir = tempfile::tempdir().expect("temp dir");
        nanus_kernel::runtime::block_on_local(async move {
            let registry = registry_over(dir.path()).await;

            let (finished, waiter) = oneshot::channel();
            registry.spawn_turn(async move {
                let _ = finished.send(());
            });
            waiter.await.expect("the first turn ran to completion");

            // The spawn happens after the reap, so the task set holds one turn however
            // many have finished. Without the reap this is two, and a service that has
            // been up for a week has one uncollected slot per turn it ever ran.
            let (again, second) = oneshot::channel();
            registry.spawn_turn(async move {
                let _ = again.send(());
            });
            assert_eq!(
                registry.turns.borrow().len(),
                1,
                "the finished turn was reaped before the new one was spawned"
            );
            second.await.expect("the second turn ran to completion");
            assert_eq!(registry.turns.borrow().len(), 1);
        });
    }
}
