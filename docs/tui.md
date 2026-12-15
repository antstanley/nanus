# The interface

The interface is its own program. `nanus tui` starts an agent for the shell it was run
in and then runs `nanus-tui` against it; `nanus-tui` on its own connects to whatever
`nanus service` is running. Either way the interface is a client, and the agent can be a
process beside it or one that has been up since boot.

![nanus tui showing a recorded conversation](images/tui-session.png)

*Real output, captured from the binary with `tmux capture-pane` — not a mock-up. The
conversation is a recorded session, which is why it can be shown without a key.*

## Starting it

```sh
cargo build --release --workspace # builds both binaries

# Talk to a model in the current directory. The key comes from the secret store
# (`nanus auth set deepseek`), or from the environment as the last fallback.
#   export DEEPSEEK_API_KEY=...
./target/release/nanus
```

A bare `nanus` **is** `nanus tui` when there is a terminal. `nanus tui` and `nanus ui` are
the explicit spellings, for when you want to be sure or when the default would be
ambiguous.

That command composes an agent, binds a socket only your user can reach, and runs the
interface as a child process with the terminal inherited. When the interface exits, the
agent is torn down and the socket removed — so an agent started this way lives exactly as
long as the interface does, and a tool it started never outlives the screen it was
started from.

Without a terminal — piped, redirected, in a script — a bare `nanus` prints its usage
instead. It does not try to draw on something that is not a screen, and it does not fail:
nothing was asked for, and it answered.

## Where the agent is

| Command | The agent |
|---|---|
| `nanus` / `nanus tui` | Started by `nanus`, for this shell. Exits with the interface. |
| `nanus tui --connect` | Already running: whatever `nanus service` started. |
| `nanus-tui` (bare) | The same service socket as `--connect`. |
| `nanus-tui --link PATH` | Whatever is listening at `PATH`, which is how `nanus tui` hands one over. |
| `nanus tui --session` | None. A recording is a file, and reading it needs no agent. |

And which conversation it opens:

| Flag | What it opens |
|---|---|
| `--name X` | A new session recorded under `X`. |
| `--resume X` | An existing session, by name or id — the live one if the agent is holding it. |
| neither | A new, unnamed session. |

`--approval` takes `per_call`, `permitted`, or `all_calls` and is the state the interface
opens in — and, for a live conversation, the state it asks the agent to use. The status
line always names the state in force, and `Shift+Tab` opens the dialog that chooses it.

The session's name is shown in the title bar, because two terminals can be attached to two
different conversations and a reader should be able to tell which is which. See
[sessions](sessions.md) for what resuming and attaching mean.

The two binaries are installed together and the core looks for the interface *beside
itself*, never on `PATH`: a `PATH` lookup would happily run one version's interface
against another version's protocol. `NANUS_TUI` overrides the path for a build layout
neither can predict.

## The link

A Unix domain socket in `<nanus home>/run/`. One frame per line of JSON, both directions.

It is a socket rather than shared memory because **there is no safe in-process channel
between two processes**: sharing memory across a `fork` needs `mmap` and `unsafe`, and
this workspace forbids `unsafe` everywhere. The socket is the local equivalent — the
kernel copies bytes between two file descriptors and no packet reaches a network
interface. There is no port and nothing listening on an address, the run directory is
`0700` and the socket `0600`, and the reachable set is therefore "processes already
running as you", which can read the workspace and the session log anyway. Both ends also ask
the kernel which user the other end runs as and refuse anyone else, so that stays true of a
socket somebody chose to put in a directory that is not private.

The protocol is deliberately tiny. A client says what it wants — start a session, attach
to one, list the ones the agent is holding, ask a question, send a prompt, stop, answer an
approval question — and the agent answers with its handshake, the attachment, and then the
same progress callbacks the agent loop already reports: text, reasoning, a step boundary, a
tool starting and its arguments, a tool finishing, usage, and the ending. Nothing an
interface *might* want is in it; anything else an interface needs about a conversation, the
session log already holds.

The tool frame carries the arguments because a name is not enough to draw a call. `read`
says nothing a reader can use and `read` of one file says everything, and the half of the
turn that says *what the agent is doing* cannot be recovered anywhere else while a turn is
running: the session log has the arguments, but a client watching a turn is not reading the
log as it is written.

Both tool frames also carry the call's **id**, which is what pairs a call with its result.
Position cannot: a step sends every call it made and only then every result, and a step's
results go out in the order the tools finished rather than the order they were asked for —
so two calls to one tool in one step are indistinguishable on screen without it, and the
transcript would show the wrong one as having failed. The field is optional, and a client
reading a frame without one falls back to pairing by name and then by order, which is exact
for a step whose calls all name different tools. Adding it changed no frame's meaning, so
the protocol version stands.

**A turn can be stopped by a client, because the turn is not the client's.** It runs in a
task the agent owns, in a session the agent holds, so that closing a terminal does not
abandon a turn — and the same design is why a client cannot simply *drop* one. The client
sends an `interrupt` request and the agent asks the turn to stop, which is the only party
that can: the agent is what holds the `&mut Session` the turn is writing. Nothing is sent
back, because a turn that stops ends with the ending frame it always ends with, and a client
that asked to stop a session which was not busy has asked for something already true.

**The handshake carries a protocol version.** The two binaries ship together — `nanus tui`
runs the interface from beside the core and never looks on `PATH` — but nothing stops a
stale `nanus-tui` from sitting next to a rebuilt `nanus`, and without a version the first
frame whose shape changed is a decode error naming a field halfway through a turn. The
handshake says which version the agent speaks, a client refuses anything else with a
sentence naming both, and a build too old to send a version reads as version zero — refused
rather than assumed compatible. `nanus service status` prints the version the running agent
reported.

**The handshake says what each offered model can read.** Beside the models and their effort
steps, `model_inputs` has one entry per offered model saying whether it reads images: `true` when
the agent would put an image in front of it, `false` when the adapter knows it does not, and `null`
when nobody has said. The adapter answers for the exact model on the endpoint and wire in force —
the verdict `read_image` itself obeys — so a client can warn before a reader attaches an image the
model cannot read, without a list of model names of its own that would go stale the first time a
provider changed one. **Unknown is not text-only**: a model is reported as reading images only on
recorded evidence, and one with no evidence either way is unknown, so a client that warned on
unknown would warn about every model nobody has measured. A missing list, a missing entry, and
`null` all read as unknown, which is what an agent that predates the field amounts to. A provider
change carries the new provider's list with its models. The list is a defaulted sibling of the
effort steps rather than a field inside their entries, so an older peer reads nothing different and
the protocol version stands. This interface draws nothing from it: [a pasted
image](#pasting-an-image) is a path the model is asked to read, and `read_image` refuses it for a
model that cannot.

**A refusal is not an ending.** `failed` ends the turn a client is showing — the turn failed,
the prompt it sent was refused, or the connection stopped following the session — and the
interface closes its view of the turn on it, taking an open approval with it and letting the
queue go. A request that is *not* a prompt — a model, provider, credential, or goal change the
agent will not make, and a handoff or compaction request it refuses — is answered with `refused`
instead: a sentence, and, when the refusal has one, the stable code beside it.
Before protocol version 9 both were `failed`, so a model switch refused mid-turn dismissed the
turn's approval dialog and sent the next queued prompt into a session that was still busy.

**A tool call outside the sandbox is decided by whoever is watching.** When the loop
reaches a call the sandbox does not already permit and the state does not grant it — `per
call` grants nothing, and `permitted calls` grants the non-destructive ones — the agent
sends an `approval` frame to every client attached to the session and the turn waits. The
frame carries the tool and the harness's own reason and deliberately *not* the call's
arguments: the domain's approval request carries none, so model-controlled text cannot be
placed in front of the person deciding, and the transcript already shows what the call is.
A client answers with an `approve` request naming the question; the first answer wins, and
denying is the safe reading of everything else. An answer may be standing: the "always
allow" option records the tool for the session, so the same question is not asked again.
An `approve` request's `scope` can widen that to the agent — `agent` approves the tool in every
session it holds, as `approved_tools` in the configuration does from the start — and the agent
then sends every attached client `approved_tools_changed` with the whole set, which is also sent
on attaching whenever the set is not empty. The agent keeps the set in memory and never writes the
configuration: a host offering "always allow, every session" records the set in its own. This
interface offers only the session's answer, and draws a notice when the agent-wide set changes.
The scope and the frame moved the protocol to version 13, because an older agent would read an
agent-wide answer as a session's and grant less than the person chose without saying so.
Nobody attached, or a last client that detaches while a question is open, is an unavailable
answerer — the call is denied rather than left waiting for a decision that cannot arrive. That
holds however the client leaves: hanging up, sending a line that is not a request, or being
dropped for not reading. A client dropped for falling behind is told so on its next request and
may attach again on the same connection.
`all calls` never reaches the link at all: it grants every exception without asking.

**The ending says why the turn ended, not only that it did.** A turn can stop for reasons
that are not the model finishing — it can run out of steps, hit its token ceiling, be
interrupted, be refused by a policy, or fail — and one frame covers all of them because
the interface has to show what the model said *and* say what happened. It did not always:
the ending meant "the turn is over", so a turn that closed at its step budget arrived
looking exactly like a completed one, the last thing the model had said was drawn as its
conclusion, and the reader was left to work out from the silence that the work had been
cut off. `nanus run` had always called that a failed run and exited non-zero; the link is
where the same fact reaches a person watching, and it now carries it. The reason is the
link's own vocabulary rather than the domain's, because a bare client does not link the
domain — see the `server` feature in
[the manifest](../crates/nanus-link/Cargo.toml) — and the server's translation is an
exhaustive match, so a reason the domain grows cannot quietly fail to cross.

**A connection is a view of a session, not a session.** The agent owns the conversation,
so it survives the connection that opened it, and a client joins one with `--resume`.
Several clients can be attached at once and all see the same frames, which is what makes
watching a running conversation possible. One turn runs at a time, because a turn owns the
log — a prompt to a busy session is refused rather than queued. That is the agent's rule,
and the interface answers it without making the reader wait: a prompt typed during a turn
is held and sent when the agent is ready, which is [queuing a prompt](#queuing-a-prompt).
[Sessions](sessions.md) is the whole of it.

**Nothing about the conversation travels twice.** The link carries what *happened*; the
history a client shows comes from the store, where it is already durable. A socket that
also carried the log would be a second source of truth for something that has one.

**A trimmed prompt is drawn where the gap is.** A conversation longer than the context budget
has its oldest turns dropped before the request goes out, and the interface is sent an `elided`
frame saying how much: it becomes a notice in the transcript rather than a status line, because
a reader who scrolls back should find it where the missing part would have been. An answer that
contradicts something dropped is not the model being wrong, and a reader who was not told cannot
tell the difference.

The one exception is the turn that is *running*, because the log does not have it yet: the
store is written when a turn ends, so a client that attaches in the middle of one has
nothing to read. The agent sends that client a `backlog` frame — the frames of the turn so
far, in order, folded where folding changes nothing — and the interface replays them through
the same rendering the live frames use, so a reader who joins mid-turn sees the whole turn
rather than a transcript beginning halfway through it. The batch is queued whole,
before the client can be sent anything live, so no live frame can slip inside it and reorder
the turn, and it empties the instant the turn reaches the log. A turn that has grown past what
one frame may hold — a client refuses a line over four mebibytes — is sent as several `backlog`
frames back to back, each with the same mark; an interface applies each as it arrives, which is
what it always did with one, so a long turn can be joined like a short one. A reader's copy of the log and that batch are read at
two different instants — the agent takes the batch when it answers the attachment, and the
interface reads the log a moment later — so the attachment carries the log's position at that
instant, and an interface whose log has moved past it drops the batch rather than drawing the
turn twice.

**The session is recorded before the ending is sent.** A client that has seen the answer
is holding one whose transcript is already on disk, which is the same contract `nanus run`
keeps with its own stdout.

## Or read a conversation you already had

Reading a transcript needs no credential at all, because it is already written down.
Every run persists its session, so the interface doubles as a browser for them.

```sh
nanus sessions                    # list what is available
nanus tui --session               # read the most recent one
nanus tui --session <id>          # read a particular one
nanus tui --session --scroll 50   # open fifty rows back from the end
```

`--scroll` matters more than it sounds. A conversation opens at its end, where the answer
is; the middle is where the reasoning and the tool calls are, and that is usually what you
want to look at when asking *why* the agent did something. The count is in display rows,
which is what the viewport is measured in — a line that wraps occupies several rows, so a
count in lines would put the end of a long conversation out of reach.

**A row is what the view draws, counts, and scrolls by.** Text drawn as itself — a prompt, a
tool's output, a notice — is one line per source line, and a source line may be wider than the
terminal. The view breaks it into rows itself (`crates/nanus-tui/src/rows.rs`) before it is
measured, with the drawing library's own word wrap, so the rows on screen are the ones the
library would have made. It used to leave the break to the library and *predict* the height, by
counting characters and dropping the spaces a break fell among: a line of wide characters, or of
aligned columns, came up short, and rows that are not counted cannot be scrolled to. A line was
also drawn from its top or not at all, so a paragraph taller than the viewport never showed its
end and, at the bottom of a conversation, drew nothing. Now every line the layout holds is one
row; a long paragraph scrolls through like anything else. The one place the rows differ from the
library's is a character two cells wide that would start in a row's last column: the library
lets it overhang, and here it begins the next row.

In a recorded session the composer still works, and submitting tells you to start `nanus`
without `--session` rather than silently discarding what you typed. Adding a turn to a
finished transcript would need an agent this mode deliberately does not have.

A recording also opens with a header naming the session — title, directory, event count —
because a reader who was not there needs to know what they are looking at. A live
conversation gets no such header: the person is already in it.

## Keys

The bindings follow [Claude Code's interactive mode][cc-keys] where this interface has the
machinery to honour them, so that a reader arriving from there does not have to learn a
second set. Where it does not, the divergence is named rather than papered over.

| Key | Effect |
|---|---|
| `y` | while an approval dialog is up: allow the call once |
| `a` | while an approval dialog is up: review a standing grant; after a pause, `y` grants it for the session and any other key withdraws it |
| `Tab` / arrows, then `Enter` | while an approval dialog is up: choose an answer, initially Deny |
| any key but `Esc`, within half a second of other typing | while an approval dialog is up: nothing — see below |
| `PageUp` / `PageDown` | while a dialog is up: read its full explanations without changing the decision |
| `n` (or `Esc`) | while an approval dialog is up: deny it |
| `Shift+Tab` | open permissions from the composer or an approval; navigate backward inside other choosers |
| `Enter` | submit |
| `\` + `Enter` | newline — the escape hatch that needs no terminal cooperation |
| `Alt+Enter` / `Shift+Enter` / `Ctrl+J` | newline |
| `Shift` + arrows, `Home` / `End` | select text in the transcript |
| `Ctrl+C` | copy what is highlighted, wherever it is — transcript, dialogue, composer, title |
| `F6` / `Ctrl+Shift+C` | copy the complete active dialog, including off-screen text; otherwise copy the visible screen |
| `F7` / `Ctrl+Shift+U` | copy the authorization URL, including after hiding the note (the chord only where the terminal reports it — see below) |
| `F8` / `Ctrl+Shift+Y` | copy the authorization code, including after hiding the note (likewise) |
| `Esc` | clear the selection; then stop the running turn, then cancel the prompt, then quit |
| `Ctrl+Q` / `F9` | quit from every dialog |
| `Ctrl+D` | quit |
| `Ctrl+R` | reverse-search submitted prompts |
| `Ctrl+P` | open the queue of prompts waiting for the turn to end (and close it) |
| `Ctrl+O` | switch between the one-line form and the whole of a tool call |
| `Ctrl+T` | summarise runs of tool calls |
| `Ctrl+E` | summarise runs of reasoning |
| `Ctrl+K` | delete to the end of the line |
| `Ctrl+U` | delete the line |
| `Ctrl+Y` | put back what `Ctrl+K` or `Ctrl+U` deleted |
| `Ctrl+W` | delete the previous word |
| `Alt+B` / `Alt+F` | move the cursor a word back / forward |
| `Ctrl+L` | clear the transcript |
| `?` | show the key list, when the prompt is empty |
| `Alt+P` | switch to the next model the agent offers |
| `Alt+T` | ask for the next step of reasoning effort |
| `Ctrl+V` | paste an image from the clipboard, as a path |
| `@` | name a file; the menu completes it with `Tab` |
| `!command` | run a shell command here, without the model |
| `Up` / `Down` | move between lines, then browse submitted prompts |
| `PageUp` / `PageDown` | scroll back and forward through the conversation |
| `Left` / `Right`, `Home` / `End` | move the cursor |

**`?` opens the key list**, which is this table drawn on the screen: a reader who does not
know a binding exists has no way to find it, and documentation they are not looking at is
not a list. The gate is the composer: `?` opens the list only when there is nothing being
typed, because a prompt needs `?` to be a `?` — `why?` is a question, not a command. Nothing
being typed means nothing but whitespace, so a prompt holding only spaces still gives the
key to the list. The overlay owns the keyboard while it is up — `Esc`, `Enter`, `q`, or `?`
again closes it, `Up` and `Down` scroll it, and every other key does nothing rather than
typing into the composer behind it — and the list scrolls rather than being cut, because a
binding that fell off the bottom of a short terminal would be exactly the one a reader
opened the list to find. The one key it does not own is `Ctrl+C`, which is the copy key
wherever the reader is: the text of the list is exactly the kind of thing somebody wants to
take out of this interface, and the highlight can be drawn over it while it is up.

**An approval question owns the keyboard and the visible dialog.** `y` allows once, `n` or
`Esc` denies, and `a` opens a standing-grant warning. Only `y` confirms that grant, and every
other key withdraws it and returns to the question — repeated `a`, Enter, a stray letter. `Tab` and
arrows choose an answer and Enter applies it, with Deny selected for every new question. A chord
never counts as consent, whichever modifier makes it one: `Ctrl+Y`, `Alt+Y` and `Super+Y` are not
`y`, and a modified Enter — `Shift+Enter`, the composer's newline, included — decides nothing.

**A question takes no answer until the keyboard has been quiet for half a second with it on
screen.** It opens whenever the agent asks, which is usually over a composer somebody is typing in,
and its answers are letters of ordinary prose: without this, `okay` typed as a question arrived was
a standing grant, and the mention gesture — `Tab`, then `Enter` — allowed the call. So a key that
reaches a question sooner than `APPROVAL_SETTLE` after it appeared, or after the previous keystroke
wherever that one went, is ignored, and the status line says so; a burst of typing or a paste holds
the dialog shut for as long as it lasts. The quiet is asked for again whenever the question changes
— a new one arrives, the standing-grant warning opens or is withdrawn — and whenever a key that
means nothing to the dialog shows the reader is still typing. Once it has been given, choosing and
deciding are as quick as the reader likes. `Esc` is never held back, because it only refuses. The
interface has no timer: the clock is read when a key or a frame arrives, and again when a frame
has been drawn, and handed to the view, which stays a pure function of its state. "On screen" is
meant literally: a question is stamped when its frame is applied and stamped again by the first
draw that shows it, because the two can be far apart — a burst of frames applied ahead of it, a
slow draw, a masked key field above it — and a quiet measured from the arrival was used up
before the reader had seen anything, leaving the first key waiting in the terminal to answer. This narrows the hazard and does not close it — a reader
who pauses and then types `y` without looking has allowed one call — which is the limit of
answering with a letter, and why the standing grant takes two keys with a pause between them.

**The call a question is about is the line the reader decides from, so it is kept readable.** The
dialog carries the tool's name and the harness's reason and nothing the model wrote — the
arguments stay out of it on purpose — which makes the call's own line in the transcript the one
place a reader sees *what* is being asked about. Two things used to get in its way. A dialog
centred on a short terminal sits on the newest rows, which is where that call is: at 80x24 the
question was drawn over the line it was about. And a call's line is clipped from the front, so a
command longer than the terminal showed its end — whatever the model put last, a trailing comment
if it chose — and only its first line. While a question is open, then:

- the dialog moves off the call's rows: directly above them when it fits there, below when it
  fits there, into the taller side when it fits neither, and it stays put only when neither side
  has room for a dialog at all;
- the call's line is clipped from the *end*, keeping the start of the command, measured in the
  cells it is drawn in so it stays one row, with every line of the argument on it — a `⏎` where
  each line break was — and no control characters;
- a run of tool calls collapsed to a summary leaves that call out of the summary.

Answered, the call is a line like any other again. This is still only the head of a long command
on one row; the whole of it is the full detail's (`Ctrl+O`, or `tui_detail = "full"`), and a
reader who has scrolled away from the newest output is not scrolled back to it by a question.

The harness's reason is drawn as it was written — runs of spaces and indentation included — and
wraps and scrolls with PageUp/PageDown and Home/End; the
choices and exit instructions stay in a fixed footer when the screen can hold it. Choosing an answer
or resizing the terminal keeps the reader's place in a long reason; only a different dialog starts
from its top. On exceptionally tiny terminals, all text, including the footer, remains scrollable
rather than discarded. A provider or authorization dialog waiting behind an approval retains its
state but cannot receive hidden input. The masked key field is the exception in the other
direction: a provider can be changed while a turn runs, so a question can arrive while a key is
being typed or pasted, and the field keeps the keyboard until it is closed — the status line says a
decision is waiting — because a secret's characters must never be read as answers. Permissions can
still be opened with Shift+Tab, above the question; closing them returns to it.
`Ctrl+Q`, `Ctrl+D`, and `F9` quit from every dialog. `Ctrl+C` copies a selection without answering.

**`Ctrl+R` searches the history** rather than toggling anything, because that is what it is
in every interface that has one — including the one these bindings are modelled on, where
the same key does the same thing. The thinking summary moved to `Ctrl+E` to make room. The
search takes over the composer and the status line: what you type narrows the query rather
than editing the prompt, the composer shows the match, and the status line says
`(reverse-i-search)\`query'`. `Ctrl+R` again walks to older matches and stops at the oldest
one rather than emptying the screen; `Tab` or `Esc` takes the match and leaves it to be
edited; `Enter` takes it and sends it; `Backspace` past the start of the query abandons the
search and gives back whatever was being typed. Matching ignores case, because a prompt is
prose and a search that could not see `Refactor` when asked for `refactor` reads as broken
rather than strict. `Ctrl+C` copies here as it does everywhere else, and does not abandon the
search — it is the copy key, and a mode does not get to claim it.

**`Esc` stops what is happening, in the order a reader means it.** A turn in flight is
stopped first, because that is the thing happening now and the thing a reader pressing "stop"
is looking at. With nothing running the key reaches the prompt, and only an empty prompt
leaves — a key that means "stop" should not be able to lose a prompt somebody is halfway
through writing. It is `Esc` alone that does this: `Ctrl+C` is the copy key, so the key a
terminal user reaches for to copy an answer is not also the key that throws the turn away.

Stopping a turn is a *request*, not a keystroke. The turn belongs to the session rather
than to the terminal: it runs in a task the agent owns, so that closing a window does not
abandon it — and the same design means a window cannot end it either. The interface sends
`interrupt` and says `stopping` until the agent answers; the turn then closes with the
reason it always closes with, `interrupted`, and the transcript says so. The turn stops at
the next point where stopping is safe, which is between steps and between the tokens of a
model response — so what the model has already said is kept, while a tool call it was part
way through naming is dropped rather than recorded as one that ran. A tool that is *already
executing* finishes first: the tool contract has no way to cancel one, and a `bash` command
that would not stop is a process to kill rather than a turn to interrupt.

**`Ctrl+O` is the same choice `tui_detail` makes**, reachable without editing a file and
restarting, because which form a reader wants depends on what they are doing at that moment
rather than on how they started.

[cc-keys]: https://code.claude.com/docs/en/interactive-mode

### Queuing a prompt

A turn owns the session's log, so the agent serves one turn at a time and refuses a second
prompt rather than interleaving it. The interface turns that refusal into a queue: a prompt
typed while a turn is running is held and sent as soon as the agent is ready for it — one
per turn end, in the order it was typed. Typing ahead is therefore ordinary rather than
refused, and the agent is still asked for one turn at a time exactly as a person would be.

The same holds when the session is already busy as the interface opens — attaching to a
turn another client started — because a client that joins late has missed the prompt that
began it. The status line says a turn is already running, and the reader's first prompt
queues behind it rather than being sent to an agent that cannot take it.

Queued prompts are listed above the composer, oldest first, because the oldest is the one
that runs next: the list is a schedule rather than a history. The status line counts them,
and the list is bounded — past three entries the rest are counted — so a queue can never
push the conversation off the screen. A queued prompt is *not* in the transcript yet: it
has not been sent and the model has not seen it, so it appears as an ordinary prompt only
when the turn before it ends. The queue is the interface's and not the session's, so it is
deliberately not written into the log: it dies with the terminal that typed it rather than
being replayed to the next client that attaches.

`Ctrl+P` opens the overlay, which is where a queue is read and changed, and it owns the
keyboard while it is up:

| Key | Effect |
|---|---|
| `Up` / `Down` (or `k` / `j`) | move the selection |
| `Enter` (or `e`) | pull the selected prompt into the composer to edit it |
| `d` / `Delete` | remove the selected prompt |
| `Esc` (or `q`) | close the overlay |

**Editing takes the prompt out of the queue and into the composer**, so a turn that ends
mid-edit cannot send the half-read text. `Enter` saves it back at the position it came
from; `Esc` cancels and gives back both the original prompt and whatever draft
was in the composer before the edit began. Deleting every character and saving removes the
entry, because an empty prompt is not one worth sending. The one place this differs from
every other mode is `Enter`: everywhere else it sends, and here it keeps the edit — which
is what the status line says while the composer is holding a queued prompt.

`Ctrl+Q` is not the overlay's key and does not close it: it leaves the interface, as it does
from anywhere else. `Ctrl+C` copies, as it does everywhere.

### Mouse

The mouse navigates as well as the keyboard. The wheel scrolls the conversation three rows
a notch, in the same direction and with the same follow rule as `PageUp`/`PageDown`, and a
left click in the composer puts the caret on the character it landed on, so a long prompt
can be corrected without arrow keys. A *drag* anywhere else selects what is drawn there —
see [selecting and copying](#selecting-and-copying) — and a click that does not drag takes
the selection off.

With a dialog open, the wheel reads that dialog instead of moving the hidden conversation.
Otherwise the wheel is taken wherever the pointer is rather than only over the conversation. A reader
reaching for it without looking should not have to find a band first, and the conversation
is the only thing here there is to scroll. Mouse reporting is asked for when the interface
starts (unless `tui_mouse = false`) and given back when it leaves, and while it is on the terminal's own
click-and-drag selection needs whatever modifier that terminal uses for it — usually
`Shift`. That is the cost of a program that draws its own screen, and it is the cost every
full-screen terminal program pays.

### What is deliberately missing

Claude Code's mode has more bindings than this interface has things to bind them to, and
inventing a purpose for a key would be worse than leaving it alone:

- **The sandbox mode** is set in configuration rather than from the keyboard: `Shift+Tab`
  chooses the approval state, but `sandbox_mode` is a standing decision about what the tools
  may touch, and changing it mid-turn would make the prompt the model was sent a lie. The
  dialog says so where a reader is choosing, rather than leaving the difference to be found
  in a document.
- **Background tasks** (`Ctrl+B`) — there are none to background. A `!` command is not one: it
  runs as a task so the interface keeps drawing, but it is not a job this interface can list,
  wait on, or kill, and inventing a list for one command at a time would be a task model rather
  than a key.

### Commands

A line whose first word opens with `/` is a command, and the interface answers it rather
than sending it to the model.

| Command | Effect |
|---|---|
| `/exit` | leave the interface |
| `/quit` | the same command under its other name |
| `/stats` | write the session's model figures into the transcript |
| `/help` | draw the key list, the same one `?` opens |
| `/clear` | stop the conversation and start a new one, after a `y`; in a recording, empty the transcript |
| `/handoff [name]` | draft a handoff from a managed session into a new one, read it, and start it after a `y` |
| `/compact` | summarise a legacy conversation and cut the prompt to the summary, after reading it and a `y` |
| `/model [id]` | open the model selector, or switch to the one named |
| `/effort [step]` | open the effort chooser, or switch to the step named |
| `/provider [name]` | open the provider chooser, or switch to the provider named |
| `/goal [objective\|status\|pause\|resume\|done[: reason]\|abandon[: reason]\|clear]` | read, set, or move the session's goal |
| `/context [status\|legacy\|managed\|reset]` | open the context-mode chooser, read status, or review a named mode change/reset |
| `/copy` | put the newest answer on the clipboard |

`/stats` exists because the row under the composer cannot hold everything. Four readings fit
on a glanceable line and the session has more than four: the report adds the totals, the
prompt broken into cached and read, how much of what was generated was thinking, and prompt
tokens per second while waiting. It is a notice rather than prose — the model did not say it,
the interface did — and it reports the session rather than the last request, so it is worth
reading after a few turns and not before the first.

`/model` opens the model selector, and `/model <id>` switches to the id named directly. The
selector is the command's plain form rather than the cycle `Alt+P` still is: a reader who wants
a particular model should be able to read the ids the agent offers and choose one, and the
argument is there for when the id is already known. See [switching models](#switching-models).

`/help` is the screen's business and is answered in a recorded session too: it needs no agent, and
a reader browsing a transcript still has a keyboard. `/help` opens the same overlay `?` does rather
than a second list that says almost the same thing.

`/clear` means two things, chosen by whether the interface is attached to a live session. In a live
session it is the session-level control described under [clear, handoff and
compaction](#clear-handoff-and-compaction): it stops the conversation and starts a new one, and the
old one is kept. In a recording there is no session to stop, so it empties the transcript, as it
always did, and leaves the draft and the two summary toggles alone. `Ctrl+L` is unchanged
everywhere: it is the screen erasure, and it never stops anything.

`/goal` is the one command that has to reach the agent rather than being answered on the
screen. A goal is *session state* — a durable objective the conversation carries — and a
session belongs to the agent, so the interface cannot change it: the command sends a
`goal` request and the agent answers with a `goal` frame, which the interface writes into the
transcript as its own notice. A bare `/goal` (or `/goal status`) reads the current objective,
`/goal pause`, `/goal resume`, `/goal done` (or `complete`), `/goal abandon`, and `/goal clear`
move its lifecycle, and anything else is an objective to set — `/goal reduce p95 latency below
120 ms`. A reason for finishing or giving up follows a colon: `/goal done: the benchmark is
green`, `/goal abandon: the fixture cannot be fixed`. A lifecycle word acts only when it is the
whole argument or the colon follows it, so `/goal clear out the flaky tests` sets that objective
rather than clearing the goal; only an objective that is exactly one of the words has to be
phrased as a sentence. A goal change is refused while a turn is running — by the interface
itself, so the refusal cannot be mistaken for the turn ending — and in a recording, which has no
agent. A status read is answered during a turn, with the goal as of the last change or turn. The objective is trusted no further than any other text a
person types: it is data the session remembers, not an instruction the model is given.

The *model* can read and move the same goal, through five tools the loop runs itself:
`get_goal`, `create_goal`, `update_goal`, `pause_goal`, and `abandon_goal`. The goal is not
put into the prompt, so a change a reader makes with `/goal` reaches the model the next time
it reads the goal; a change the model makes appears in the transcript as the same notice, at
the point in the turn it was made — between the call that made it and that call's result,
which is where a replay of the log draws it too. Two things the model may not do: clear
the goal (that is `/goal clear`), and complete one without saying what it checked — the
`evidence` argument is required. See [the toolset](features.md#the-goal-tools).

`/context` opens a per-session chooser for legacy, managed and reset. `Enter` opens a scrollable
impact warning, and only `y` confirms it; repeated Enter cannot accidentally switch modes. `Esc`
cancels. `/context legacy`, `/context managed` and `/context reset` go directly to that warning.
Mode changes require an idle live session. The prompt queue waits while the chooser is open and
while a confirmed change awaits acknowledgement, and the mode is not updated optimistically.

The warnings explain how switching changes the history the model sees and may affect continuity,
token use, cost, prompt caches and reasoning replay. Legacy may omit whole old user turns;
managed keeps user messages but selects among assistant/tool fragments and adds working notes.
Disabling managed preserves its saved selection and notes for re-enabling, whereas reset clears
them. Raw transcript records and existing archives survive either action. The stored body cannot
be downgraded after enabling managed. Shell capture is never enabled implicitly, and disabling
stops new capture. Managed remains opt-in, without live-provider or quality/cost validation;
unsupported model paths are refused by the agent.

`/context status` reaches the agent and draws a `context:` notice — the mode, revision, hidden
and protected counts, and whether managed requests can be prepared, with the reason when they
cannot. The `context:` line ends with `cache N%` when the newest assistant message reported usage:
the share of its prompt the provider served from cache. When no usage has been reported, the line
leaves it out. `0%` is drawn as reported, and includes a provider that reports no cache counter.
The share does not make a step's status a new line: like the estimates, it moves with every step. The agent persists mode changes and resets before acknowledging them to every viewer.
A managed turn sends its own status when a step's request is prepared, drawn only when something
changed, and each accepted or rejected proposal in the replay's words. See
[managed context](context-management.md) for the policy and supported provider paths.

Nothing else is a command yet, and an unrecognised one is not sent to the model: it is
named in the transcript along with the commands that do exist, because a typo should say so
rather than spend tokens answering a question nobody asked. The cost of the convention is
that a prompt opening with a path — `/etc/hosts is wrong` — is read as a command attempt
and named as one. That is the trade every interface with this convention makes.

**Leaving takes the agent with it, unless the agent is a service.** `nanus tui` starts an
agent whose lifetime is the interface's: the core serves until the interface exits and then
shuts the composition down, which is what "scoped to the shell session" means. A bare
`nanus-tui` attached to a `nanus service` is a *client* of something with its own lifetime,
so leaving it stops nothing but the interface — which is the difference between closing a
window and stopping a server. A turn still running when the interface leaves is abandoned
rather than finished: the agent aborts it, and an aborted turn is not recorded.

**The session is summarised on the way out.** Leaving prints a table of what the session did
and what it spent, on the screen the shell carries on from — the terminal is already back to
its normal mode and off the alternate screen by the time it is written, so the figures stay
where a reader can scroll back to them rather than disappearing with the interface.

It is two tables because the figures have two scopes. The first is the session's: the model
and the permission state it ran under, the turns, steps and requests, the prompt split into
cached and read, the generated tokens and how many of them were thinking, a row per model
when a session used more than one, and why the last turn ended. All of it is read from the
log — a live session is re-read from the store as the interface leaves, because the copy a
client holds is the one it attached with and the store is where the turns it watched were
written — so it covers the whole conversation, and a session that was resumed includes the
turns that ran before this interface existed.

The second is the run's: the same rates and waits the row under the composer reports, as
`last` and `average` side by side. Only the process that watched the responses arrive can know
them, which is why they are not in the log beside the totals — and why the table is absent
entirely when the interface watched nothing. Reading a recording with `--session` prints the
first table and no second one, because nothing was measured; a table of dashes would say
something had been measured and came back empty.

A reading nobody took is a dash rather than a zero, and a session recorded before the
configuration was written down says so once rather than showing five dashed rows.

`Shift+Enter` needs a word, because how it reaches a program is not what you would expect.
**It is not one key.** Two different things can happen when you press it:
- **The terminal types a character.** A line feed, `0x0A`. This is what
  [Ghostty](https://ghostty.org) does by default: `shift+enter` is bound to "send a
  newline" rather than reported as a key, so nothing about key protocols is involved — the
  terminal is typing at you. In raw mode a line feed *is* `Ctrl+J`, so the interface treats
  `Ctrl+J` as a newline. That is what it has meant since readline, so it is one binding
  rather than a special case.
- **The terminal reports a key**, if it speaks the
  [kitty keyboard protocol](https://sw.kovidgoyal.net/kitty/keyboard-protocol/) and the
  interface asks for it. The interface asks when the terminal answers that it speaks it,
  and does not ask when it does not — a terminal that does not understand the request may
  print the escape sequence instead. Then `Shift+Enter` arrives as itself.

`Alt+Enter` is the spelling that works regardless, which is why it is documented first.

A related hazard worth knowing before adding a binding of your own: **a terminal that
reports modifiers attaches `SHIFT` to the characters those modifiers produce.** `?` arrives
as `Char('?')` *with* `SHIFT`, not as a bare `?`. A binding that compares whole key events
therefore fails for exactly the keys a person tests by pressing them — `!`, `?`, `#` —
while `Shift-?` works, which is [ratatui/templates#26][shift-issue]. This interface reads
the key *code* and ignores the modifiers when inserting text, so typing is unaffected; a
new binding should do the same, and there is a test that fails if it does not.

[shift-issue]: https://github.com/ratatui/templates/issues/26

### Clear, handoff and compaction

These three act on the conversation rather than the screen, so each one asks before it changes
anything and names what it leaves behind. None is automatic, and each one calls the agent, which
does the work and says whether it was done.

**`/clear`** opens a warning that names the conversation a clear would stop, by its id and by its
name only when it has one, and says that it is stopped, not deleted, and can be resumed by its id.
`y` confirms it; any other key leaves the warning open, except `Esc` or `n`, which keep the
conversation. If a turn is running, the warning says the turn will be stopped first. A confirmed
clear with no turn running starts the new conversation at once. With a turn running, the interface
sends the stop and shows *stopping…*. It asks for the new conversation only when the turn's own
ending arrives, so the new session never races a turn that is still writing. `Esc` during that wait
abandons the clear: the conversation stays attached, and nothing is created. The transcript then
becomes the new conversation's, with a notice that names the one it left behind. Prompts queued for
the conversation being left are dropped, with a notice that says how many: they were written for
that conversation, and sending them as the new one's first words would start the clean session with
someone else's question. A committed handoff drops them the same way, with the same notice. If a
turn starts while the warning is open, the warning changes to say the turn will be stopped, and asks
for the keyboard's quiet again before it takes a `y`.

What belongs to a session follows the attachment, not the screen: the title becomes the new
session's name (or its short id), the token count, goal and context lines are emptied, and the
context mode is the new session's — managed after a handoff, and after a clear the agent's own
answer, which the interface asks for at once and shows as a context-status notice. If the agent
cannot start the new conversation, or cannot attach the session a handoff created, the interface
exits non-zero. The agent let go of the old conversation before it tried, so the connection follows
none, and a screen that talks to nothing is not a state to leave a reader in. The error on stderr
gives the agent's reason, the old id, and the `nanus tui --resume` that opens it again (for a
handoff, `nanus sessions` lists the created session). For a clear this is rare: with no name to
refuse, `New` fails only when the store cannot claim the new session or the connection has fallen
too far behind. The agent keeps running, because its other sessions' turns are not this
connection's to end. A prompt typed while a draft is being made or a new
conversation is being attached is queued rather than sent, because the session is reserved by the
draft, and a prompt sent into the conversation being left would be stopped or dropped. `/clear`,
`/handoff` and `/compact` are each refused with a notice while another of them is under way.

The warning and both previews below take nothing but `Esc` until the keyboard has been quiet for
`APPROVAL_SETTLE` with the dialog on screen, exactly as an approval does, and a stray key starts the
quiet again. A preview arrives seconds after it was asked for, while the reader may still be typing,
and a `y` typed into the composer must not start a new session or cut one.

**`/handoff [name]`** asks the agent for a draft, and the status line says the handoff is being
drafted until it arrives. The name is one word: `/handoff a b` is refused with a sentence and
nothing is drafted. The draft opens as a read-only preview: the warning that the new session gets
this document as generated data, not as the reader's words, and then the whole document. The arrow
keys, page keys and Home and End scroll it. `y` starts the new session; `Esc` cancels, and nothing
is created. A name asked for is carried through; the agent checks it against the store's name rules
before it drafts, and again when the session is created. A handoff is refused in a recording, and in
a legacy session, with a sentence that says why and the `handoff_unavailable` code (a recording's
`/compact` likewise names `compact_unavailable`).

When the new session is attached, its transcript is the new session's. The document it opened with
is drawn once, as a block labelled as the handoff it was drafted from — once whether it came from
the replayed log or from the agent's `Seeded` frame, which every attachment to a seeded session is
sent. It is generated data, so it is drawn as the harness and never as the reader's message, and it
collapses with `Ctrl+T` like a long run of tool calls. Two notices can follow it. If the old
session's log does not record the handoff — its back-link could not be written — the notice says so;
the new session is complete either way. If the name the reader asked for did not stick, the notice
says the session was created but not named, and what it holds.

**`/compact`** asks the agent for a draft of the legacy conversation's summary. The preview shows
the summary, the warning that earlier content leaves the model's reach and that a legacy session
cannot read it back, the event the cut falls at (or that it is unknown, when the agent sent no
count), the usage the summary request cost, and, only when the request had to leave some turns out,
a sentence that the summary covers only the most recent turns the model could see. `y` cuts the
session; `Esc` cancels and changes nothing. A committed cut is drawn in the transcript as a divider:
the earlier conversation stays above it, and the summary the model now reads sits beneath it. It
follows `Ctrl+T` as well. The divider appears for every viewer of the session, and a client that
opens the session later gets it too, because its transcript is replayed from the log, where the cut
is.

While either draft is being made, `Esc` asks the agent to stop it, the way it stops a turn: the
agent runs a draft in a task of its own, so the request reaches it while the model is still
answering, and the answer is the refusal that says the draft was interrupted. Nothing is drafted,
and the session is free at once. An interrupted compaction draft has written nothing; an interrupted
handoff draft keeps the two attempt records its model call made, the second recorded `cancelled`,
as the accounting of a call that was made.

A refusal from the agent shows its sentence, and the stable code it was refused with when it has
one, in parentheses; the agent sends the two apart, so the code is never said twice. A `stale_draft`
means the conversation moved after the draft was made, so the draft is stale; the reader asks again.

### Choosing the permission state

`Shift+Tab` opens a dialog listing the three approval states with what each one means. The key
opens from the composer or an approval question, because a reader who wants to
stop being asked must not have to answer a question first — and it opens on the state the old
binding moved to, so `Shift+Tab` then `Enter` is the cycle it always was, with the chance to read
what it grants before granting it. That reading is the whole point: `permitted calls` and `all
calls` are two words apart and nothing alike in what they allow, and a status line can only name
one of them at a time.

Inside the dialog, `Up`/`Down` (or `k`/`j`) move, `Tab` walks forward and `Shift+Tab` backward, the digits
`1`–`3` select directly, `Enter` applies and `Esc` cancels. Every other key does nothing rather
than typing into the composer behind the dialog.

**The dialog moves one of the two knobs a preset bundles.** The approval state is what happens to
a call the sandbox refused, and it is the agent's to change mid-session. The sandbox mode — what
the tools may touch — is not: it is a standing decision the model was told about in the prompt it
was sent, and the dialog says so rather than offering a switch that would make that sentence a
lie. `PermissionPreset` and its three names are in
[design](design.md#approval-is-a-three-state-axis-fail-closed-at-the-default).

### Switching models

A model is chosen by configuration and can be changed without restarting: `Alt+P` moves to the
next one the agent offers, `/model` opens a selector listing every id the agent offers, and
`/model <id>` names one directly. The title bar says which model is answering. The list comes
from the agent's handshake rather than from the interface, because which models exist is a decision of the composition — an interface that cycled a list of its own would offer models the agent refuses. For built-in providers the agent refuses an id it does not offer with a sentence naming the ones it does; for custom `openai-chat-completions` instances (`allow_custom_models = true`), `/model <id>` accepts any valid model id directly while `Alt+P` cycles the offered list and `/model` opens the selector. A session that offers nothing to switch to, which is every recording, says so rather than drawing a list nobody would honour.

**The selector is where the ids are read.** `Alt+P` cycles blind — a reader presses it until the
title bar happens to name what they wanted — so `/model` opens a dialog instead: one row per
model the agent offers, the answering model marked `current`, and the selection starting on that
model so `Enter` on it is a no-op rather than a surprise move. `Up`/`Down` (or `k`/`j`) move,
`Tab` walks forward and `Shift+Tab` backward, the digits `1`–`9` select directly, `Enter` switches and
`Esc` cancels. Every other key does nothing rather than typing into the composer behind the
dialog, the same rule the permission dialog and the key list follow.

**The switch is the agent's, and it reaches every client.** The model belongs to the agent's
runner rather than to a session, exactly as the approval state does: one runner serves every
conversation it holds, and a client that switches tells every watcher, so two terminals attached
to one session cannot disagree about which model is answering. It takes effect on the next
request, including the next step of a turn that is already running, because what a reader
switching mid-turn is saying is what they want the *next* step to be.

**The system prompt names the model the composition started with**, exactly as it names the
startup approval state, and a switch does not rewrite it. The model does not need to be told its
own name, and the alternative — rebuilding the prompt on every switch — would mean the
conversation the model is being sent no longer matches the one recorded against it. The live
value is the one in the title bar; the recorded one is what the session says produced it, and the
two are the same thing until somebody switches.

### Switching providers

`/provider` opens a chooser over the providers (and plans) the agent offered in its handshake, and
`/provider <name>` switches to the named one directly. A provider change is a *recomposition of one
plugin*: the agent rebuilds its model adapter from the configuration, the credential store, and the
provider table, and points the loop at the replacement and at the new provider's default model.
Nothing else moves — the tools, the sessions, the system prompt, and the log are the same objects
they were — so a conversation survives the switch and the next request goes to the new provider.

**A row is a provider and one of its plans.** A provider with a single plan is one row named for it;
one with several is one row per plan, labelled `provider · plan`. Flattening them means one keypress
chooses both, which matters because a plan is what a request actually goes to: z.ai's `api` and
`coding` are two hosts, and `OpenAI`'s `subscription` is another host, another wire, and a
credential of its own. A plan this build cannot honour would be a row that says why rather than a
row that is missing.

**A built-in provider with no credential asks before it refuses.** Choosing a built-in provider whose key is not configured answers with a question rather than an error: store a key now? `y` or `Enter` opens a masked field, the key is typed and `Enter` stores it, and the switch is retried. The key travels the local socket to the agent, which owns the credential store, and is written there — it is never echoed back, never drawn, and never kept in the interface once it has been sent. `n` or `Esc` cancels, and the provider stays what it was. Custom `openai-chat-completions` instances treat credentials as optional and switch directly without prompting; when an endpoint requires a key, store it with `nanus auth set <name>` or `<NAME>_API_KEY`.

**A plan may take a key of its own, and the question names it.** z.ai's coding subscription is a
coding-plan key on a different host, not something a pay-as-you-go API key can replace, so its
credential is filed under `zai:coding` (falling back to `ZAI_CODING_API_KEY`) rather than the API
account `zai`. Choosing `zai · coding` with only the API key stored therefore asks for the coding
key, and the two plans keep two keys. A plan that shares the provider's key is filed under the
provider's own account, so it never asks twice. The same names work from the shell:
`nanus auth set zai:coding` stores one, and `nanus auth status` lists every account a provider may be
filed under.

**A plan reached with OAuth is authorized instead of keyed.** `OpenAI`'s `subscription` is a
`ChatGPT` account rather than an API key, so choosing it starts OpenAI's device flow: the interface
shows a page and a code, the reader authorizes on any machine, and the agent — which is the one
polling — files the token set under `openai:subscription` and switches when the service confirms.
`Esc` hides the note and leaves the flow running, because the authorization is the service's to
confirm and may finish after the reader looks away; the page and the code are kept, in the status
line and in the transcript, so hiding the note is not the same as losing the code. The same flow runs
from the shell as `nanus auth login openai:subscription`, which prints the page and the code and
waits. The grant is a token set with a refresh token and the instant its access token expires, so an
expiry is the agent's to renew — from the refresh token, before the token is sent — rather than the
reader's to re-enter.

**The switch is the agent's, and it reaches every client**, exactly as the model and the approval
state do: one runner serves every session, so a client that switches tells every watcher. The
provider and its model-and-step lists arrive first, then the model the new provider resolved and the
effort its adapter applies — because a provider change replaces all of those, and a client that kept
the old model would look the new models' steps up under it and find none. It takes effect on the
next request, including the next step of a turn already running, and the effort in force goes back
to the new adapter's default rather than naming a step the new model may not accept.

### What the next start begins from

A change is remembered. `Alt+P`, `/model`, `Alt+T`, `/effort`, and `/provider` all end by writing
the provider, plan, model, and effort in force to `<nanus home>/selection.toml` — through the agent,
which owns them — so the next start of any mode begins where the reader left off rather than at the
configuration's default. That is the interface's way of changing the default: there is no second
command to set one, because the switch *is* the setting.

Nothing is written unless something is **changed**. Opening the interface and quitting leaves the
configuration exactly as it was, which is what keeps a file edited later from being overridden by a
run that asked for nothing different. Deleting `selection.toml` makes the configuration the whole
answer again. The configuration can put the record elsewhere (`selection_file`) or keep none
(`remember_selection = false`); see [features](features.md#what-the-next-start-begins-from).

The stored effort is the step in force rather than the configuration's own field, so a step the
configuration cannot name — `none`, `max` — is remembered as itself rather than rounded to a
neighbour.

### Selecting and copying

Text can be taken out of the transcript and put on the clipboard, which is what a reader
wants when they paste an answer into an editor, an issue, or a message.

**With the mouse**, drag over the text. The press starts a selection, the drag draws it, and
letting go leaves it standing; a click that never moved is not a selection, and it takes any
selection off, so the pointer is never left holding a highlight nobody meant.

**With the keyboard**, `Shift` with any movement key selects the transcript — while no overlay
is up, since an overlay owns the keys it uses, exactly as it does everywhere else: `Shift+Up`
and `Shift+Down` take a row at a time, `Shift+PageUp`/`Shift+PageDown` the same jump
`PageUp`/`PageDown` make, and `Shift+Home`/`Shift+End` to the end of the row the selection is
on. The first press selects the line the reader is looking at — the newest text, not the blank
row after it — and each press after that takes one more row in the direction being pressed.
The transcript has no cursor of its own, so a selection is what those keys move; without
`Shift` they are the composer's keys, exactly as before. The keyboard selects the transcript
rather than the screen: a dialogue is read with the pointer, and its own arrow keys already
mean something else.

**A drag is not confined to the transcript.** Over the transcript it selects the rendered
rows, which keep their meaning while an answer streams; anywhere else — a dialogue, the
composer, the title, the status line — it selects the *cells* the pointer crossed, and what
is copied is what is drawn there. That is what makes the key list, a model list, an
authorization code, or the prompt being written all copyable: the highlight is painted on
the finished frame, so it covers whatever is on top rather than whatever is hidden beneath
it. A screen selection is dropped when the terminal changes size or when a dialogue opens or
closes, because the cells it named are then showing something else; and a press in the composer
is still a caret rather than a selection, because that is what a click there has always meant.

**`Ctrl+C` copies whatever is highlighted, and nothing else.** It does not stop a turn, does
not cancel a prompt, does not close a dialogue, and never quits — a reader who has drawn a
box around something is asking for that text, and a copy key that did something else would be
the one place they could not get it. With nothing highlighted it says so on the status line
and the state is left exactly as it was. A copy that worked takes the selection off; a copy
that failed — no clipboard tool and a terminal that did not take the write — leaves the
selection standing so the reader can try again. The status line says what happened: how many
lines went, or which failure it was. `Esc` is the key that leaves a mode, and it takes the
selection off before it stops anything, which is what makes it safe to press when a highlight
is in the way.

**`/copy` is the same thing for the commonest case**: the newest answer, selected and copied
without having to point at it. It takes the last thing the *model* wrote rather than whatever
came last, because a tool line after an answer is not what a reader means by it — and it takes that
answer's own lines and no more, so the `──` line the view draws above it, which is a label rather
than something the model wrote, is not in the copy either.

A transcript selection is a range of *rendered* rows, which has a consequence worth knowing:
anything *you* do that re-renders the transcript drops it, rather than leaving a highlight over text
nobody chose. A resize re-wraps every paragraph; `Ctrl+L` takes the lines away altogether, and so do a
confirmed `/clear` and a committed handoff, which replace the transcript (and in a recording so does
`/clear`); and the two summary toggles (`Ctrl+T`, `Ctrl+E`) and `Ctrl+O` change
what the lines *are*. Making a selection after the toggle rather than before is the whole cost, and
it is cheaper than a highlight that says one thing and copies another. Text still streaming is the
one thing that moves the rows under a highlight rather than dropping it — the answer grows and
re-wraps as it arrives — and there the highlight is what a copy follows, so what a reader sees
selected is what they get. And a line the *drawer* has to wrap — one wider than the terminal that
the renderer did not wrap itself — is selected whole, because which character a wrapped row begins
with is the drawing library's business and it does not report it. Every line a model's answer is
made of is wrapped by the renderer, so this is rare, and it errs towards copying too much rather
than too little.

A *screen* selection is the other way round, and deliberately so: it names cells, so a dialogue
whose rows move under it copies what is drawn in those cells now. That is the honest answer for
a surface this interface rebuilds on every keystroke — what a reader sees reversed is what goes
to the clipboard — and the two checks that drop it are what stop it surviving a change the cells
cannot follow: a resize, and a dialogue opening or closing over them.

**The clipboard is the platform's own tool, or the terminal's.** `pbcopy` on macOS, `wl-copy`
or `xclip` elsewhere; when none of those exists — a server reached over ssh, a session with no
window system — the interface asks the terminal with `OSC 52`, which is a request nothing can
confirm. The status line says which of the two happened, because "copied" and "asked the
terminal to" are different claims.

**That is a different thing from your terminal's own selection.** Mouse reporting is on, so
holding `Shift` (or whatever modifier your terminal uses) and dragging gives you the terminal's
selection instead, with all its own features. This interface's selection is for when you would
rather not hold a modifier, and for the keyboard.

### Running a command yourself with `!`

A prompt that opens with `!` is a shell command rather than a prompt. The interface echoes it,
runs it, and draws its output in the transcript as a notice, and the composer's mark changes from
`›` to `$` while the draft is one — so which `Enter` you are about to press is visible before you
press it.

**It is your command, not the agent's.** It runs with your environment and your privileges in the
directory the interface was started in, it is not sandboxed, it is not approved (there is nobody to
ask), and *nothing about it is recorded*: the model is never shown it, and the session log — the
model's history — does not have it. A command you want the model to see, or want confined to the
workspace, is one you should ask it to run: that is the `bash` tool, and it goes through the gate.
[SAFETY.md](../SAFETY.md#your-own-commands-the--escape) is where that argument is written out in
full, because it is a safety decision rather than a feature.

The command runs as a task rather than in the interface's own step, so a slow command does not stop
the agent's frames being read — a turn that is running keeps arriving while `!find .` works. Its
output is bounded to a few dozen lines and a few thousand characters, with a count of what was left
and a `[exit N]` line when the exit status was not zero. It is echoed once, when it starts, and what
came back is drawn under that echo: a command that printed nothing and succeeded is the one line, not
a second empty one.

It is given no standard input — the terminal's keystrokes belong to the composer, so a command that
read them would be taking characters out of the prompt you are typing, and there is no `Ctrl+D` to
give it that is not the interface's own key. A command that wants input reads a file or a pipe, and
one that reads anyway gets an end of input rather than a wait. And a command you leave running when
you quit keeps running: there is no key that kills it and nothing here that reaps it, which
[SAFETY.md](../SAFETY.md#your-own-commands-the--escape) says in full.

### Naming a file with `@`

`@` starts a mention: a word in the prompt that names a file, completed from the workspace. Type
`@ma`, and a menu appears over the composer listing the files that answer it — `src/main.rs` before
`docs/maintenance.md`, because the file's own name counts for more than the directory it is in.
`Tab` completes the selected one, `Up`/`Down` choose (with or without `Shift`: the arrows are the
menu's while it is up, as an overlay's keys are), `Esc` closes the menu and leaves the word alone,
and typing another character narrows the list. A click that moves the caret out of the word closes
it too, for the same reason a keystroke does: the menu answers for the word the caret is in, not for
one it has left. Every other key still belongs to the
composer: a mention is a word being typed, not a mode, so `Enter` sends the sentence it is part of
rather than accepting the completion.

The menu is drawn above the composer and yields its rows to it on a short terminal, like the
queue. It lists at most six files and offers at most thirty-two, because this runs on a keystroke:
the walk of the workspace is bounded, it skips `.git`, `target`, and `node_modules`, and it is
remade whenever a mention *starts* rather than kept for the session — which is what offers a file
the agent wrote a minute ago. It does not read `.gitignore`: a file a reader has deliberately
ignored is still a file they may want to name.

**A mention expands to the path, not the file.** Inlining contents would put a file the model never
asked for into the request, spend the context on it, and make the prompt a thing the reader cannot
see all of. The model already has `read`; a mention is how it is told *which* file to read, and the
path is the whole of what is inserted.

### Pasting an image

`Ctrl+V` reads an image off the clipboard, writes it into the workspace under `.nanus/pasted/`,
and puts the path in the composer. Press Enter and the model is shown the path; it calls
`read_image` on it like any other file.

It is a path rather than bytes because that is what the wire has. `read_image` is how an image
reaches a model — a tool result with a content block — and the link has no request that carries
bytes a client produced; adding one would mean a frame whose payload is arbitrary binary. So the
file lands in the reader's own directory, where the tools can reach it, and it stays there: a
paste is not cleaned up, and a reader who does not want it keeps it or deletes it. A temporary
directory would not do, because the tools are rooted at the workspace and a path outside it is
refused.

The clipboard is read by the platform's own tool — `pbpaste` on macOS, `wl-paste` or `xclip`
elsewhere — because a terminal has no clipboard API and the crates that provide one pull in a
windowing system this program never opens. What comes back is checked by its magic number rather
than trusted: a reader that answered with the clipboard's *text* has not provided an image, and the
path inserted is never a `.png` full of prose. Nothing to paste says so on the status line, in the
three cases that are all the same to a reader: no reader installed, nothing on the clipboard, or
something on it that is not an image.

**A terminal may claim `Ctrl+V` for itself**, and most do: one that handles paste never sends the
key, and pastes *text* into the composer instead, which is what that key does everywhere else. This
binding is for the terminals that pass it through, and there is no way to ask which kind you have
other than to press it.

### Pasting text

**A paste is text, and never a command.** The interface asks the terminal for *bracketed* paste,
so pasted text arrives as one event rather than as the keys that would have typed it. That
distinction is the whole of it. A terminal that is not asked types a paste, and a line break is
typed as `Enter` — which here sends. A pasted paragraph was a prompt per line, a pasted line
beginning with `/` was a command, and one beginning with `!` was run in the shell the moment its
line break arrived, by someone who had only meant to paste.

So a paste goes into the composer as it is — its own line breaks (`\r\n`, `\r` and `\n` alike),
a tab as four spaces, every other control character dropped, and without the line breaks it ends
on — and is not sent, whatever it holds. Sending is `Enter`, pressed by the reader, on a draft
they can see. Elsewhere:

- **The masked key field** takes a paste as the key, without its line breaks, and does not store
  it: that is still `Enter`. A clipboard that begins with a line break used to close the field
  empty and type the key into the composer in clear.
- **An approval question, a preview, and the `/clear` warning** refuse it, say so, and start their
  quiet again: they are answered with a key, and a pasted `y` is not one.
- **Every other dialog** refuses it and says so; nothing is typed behind a dialog.
- **A history search** takes the paste's first line into its query.

A terminal that does not know bracketed paste ignores the request and goes on typing its pastes;
nothing can be done about that from here, and there is no way to ask which kind of terminal it
is. The mode is given back on every way out, before the screen is restored.

### How hard the model is asked to think

`Alt+T` steps the reasoning effort, and the title bar names the step in force. The neutral scale is
seven steps — `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` — but **only the steps the
current model takes are offered**: which steps a provider refuses differs between its models, so
the key cycles the model's own list and `/effort` opens a chooser over it. `/effort <step>` names
one directly, and a step the model does not take is refused in the status line rather than sent for
the provider to refuse. The key cycles rather than toggles, because the bottom of the scale is how
a provider says "do not think" and the rest are degrees of thinking, so a toggle would have to
invent what "on" means for a reader who had already chosen `low`.

The steps each model takes travel with the handshake, beside the models, because the adapter is
what knows them: OpenAI's `gpt-5.6` family, `gpt-6.1-terra` and `gpt-6-luna` take `none` through `max`, the `gpt-6` Astra and Sol models
start at `low`, and an id the table does not know takes the previous generation's `minimal` through `high`, Anthropic's 5-series takes `low` through `max`
while Haiku 4.5 and the previous generation take no effort parameter at all, and z.ai's GLM-5.4
and GLM-5.3 models cannot turn thinking off, so `none` is not offered for them. Inception's own scale has
`instant`, `low`, `medium` and `high`; the three steps the neutral scale shares are offered, and
`minimal` reaches `instant` through the adapter's own spelling.

Like the model, the effort belongs to the agent's runner and reaches every watcher, and it takes
effect on the next request rather than the next turn. **A model change reconciles it**: the agent
drops the chosen step to the new model's default, because the steps a model takes differ and a step
the new model refuses must never reach the provider — the same rule a provider change follows. An
adapter with no notion of effort says so by the absence: nothing is drawn beside the model,
`/effort` says the current model has no effort to choose, and a change is a request the adapter
ignores rather than an error.

## Scrolling back

The conversation follows the newest output until you scroll away from it, and follows
again when you scroll back to the bottom. There is no key to press to resume and none to
remember: `PageUp` — or the wheel — means "I am reading something", and coming back down
means "carry on".

That rule exists because the alternative is unusable. Every streamed token used to pull the
view to the bottom, so a reader who scrolled up during a turn was dragged back down on the
next one — and from the bottom of a live conversation, where the view always sits, `PageUp`
was also adding to an offset that counts rows skipped from the *top*, so it clamped and
appeared to do nothing at all. Both are fixed, and both directions are pinned by tests.

## The composer

`Enter` sends and `Alt+Enter` — or `Shift+Enter`, where the terminal reports it — starts a
new line, so a prompt can be a paragraph rather than a sentence. `Up` and `Down` move
between those lines, and only from the top line do they browse submitted prompts, which is
what keeps the single-line case behaving exactly as it did.

What used to be a box is now a prompt between two rules. The sides and the `message` title
were more frame than a line of prose needs, and the rules still separate it from the
transcript above and the figures below. It is inset from the terminal's edges so the prompt
does not sit against them, and on a terminal too short for that padding the blank rows are
the first thing given up — the row being typed on is the last.

The composer grows with the prompt up to five rows and then scrolls to keep the line being
typed on screen, so a long prompt stays editable without squeezing the conversation out
of the terminal.

The caret is a **style on the cell it is over**, not a glyph in a cell of its own.
The real terminal cursor is positioned at the same insertion point for terminal cursor tracking;
it is not placed behind a modal. While the interface is up it is asked to be a steady bar, and the
reader's own shape is restored on the way out: a terminal that colours a block cursor from the cell
it is over draws it by reversing that cell, and a reversed caret reversed again is ordinary text —
the caret would vanish exactly where it is. A terminal that does not know the request keeps its
shape. Drawn as
a glyph the caret took a column of its own, so every character after it slid one place to the right
whenever the cursor moved — which reads as the cursor displacing the text it is moving
across, and is worst exactly where a caret is most useful: in the middle of a word being
corrected. Moving the cursor through `corvid` now leaves the word drawn identically at every
position, with only the reversed cell moving. Past the last character there is nothing to
reverse, so the caret becomes one cell: a block where the next keystroke will land.

A row that is exactly full has no column past its last character either, and the caret used
to have no cell to reverse anywhere — it vanished for the keystroke in which a prompt crossed
a row boundary. A terminal moves the cursor onto the next line there, and so does this: the
caret becomes the first cell of the following row, which is the continuation indent when
there is more text below, and a new row when the caret was already on the last one. That is
the cell the next character will occupy, because a character typed at the end of a full row
wraps onto a row of its own — so the block is drawn where the text will appear, not merely
somewhere visible.

The reversal is a *modifier*, which matters because of `NO_COLOR`. The backend sets a cell's
colours in one command covering foreground and background, and when crossterm is suppressing
colour that command degenerates to a bare `ESC[;m` — not "no colour" but a full SGR reset,
which clears the modifiers set for the same cell immediately before it. Under the colour
theme the caret was therefore invisible whenever it landed on a coloured prompt prefix, while
staying visible over the text beside it. A terminal that sets `NO_COLOR` (to anything
non-empty) now gets `Theme::monochrome`, which is the colour theme with the colours taken
out and the modifiers kept, so there is no colour command left to degenerate. The decision
belongs where the environment is read, in the runtime, rather than in the view: a view that
consulted the environment would render differently in whichever test inherited the variable.

Its wrapping is done here rather than left to the drawing library, and that is deliberate.
The row a character lands on is what decides whether the composer has to scroll, and a
word-boundary wrapper moves a word that does not fit onto a new row instead of filling
the one before it. Counting characters cannot see that, so the caret came out one row
below the window on exactly the prompts long enough to need the scroll. Owning the wrap
makes the caret's row a fact the interface knows rather than an estimate it hopes is
right.

## Summarising what is not the answer

Two toggles fold the parts of a turn that are *about* the work rather than the work itself:

| Key | Folds |
|---|---|
| `Ctrl+T` | runs of consecutive tool calls into `── 2 tool calls · bash, read` |
| `Ctrl+R` | runs of reasoning into `── thinking · 1 part · 822 characters` |

Two things make this useful rather than lossy. **A run is summarised, not each entry**: six
tool calls in a row are one thought the model had, and six collapsed lines would be as noisy
as the six lines they replaced — while two tool calls with an answer between them are two
runs, because they are two thoughts. And **the summary keeps what a reader scanning for a
problem needs**: how many calls, which tools, and whether any failed. The status line names
what is folded, so a toggle is never a mystery about why the transcript looks short.

The document a handoff starts from and the summary a compaction leaves beneath its divider are long
blocks of the same kind, so `Ctrl+T` folds them to a line as well: the seed to its source and its
length, and the summary to its length.

## One line for the machinery, by default

The two parts of a turn that are *about* the work rather than the work itself are drawn as
one line each:

```text
── thinking · the glob is anchored to the wrong directory, so let me check the caller
✓ Read File · crates/nanus-bundle/src/tools/glob.rs
  <the file, first few lines and a count>
```

**A tool call is one line, naming the tool, what it is acting on, and how it went.** The
line is marked `⚙` while the call is running, `✓` when it finished and `✗` when it reported
a failure, so the outcome is on the call rather than on a second line under it. `✓ Read File
· crates/nanus-bundle/src/tools/glob.rs` says what `⚙ read({"file_path":…})` said, in words,
without the argument block. The argument the line reports is the one the tool acts on — the
file for `read`, `write`, `edit` and `read_image`, the pattern for `glob` and `grep`, the
command for `bash` — and a tool the interface has not been told about keeps its own name
rather than being shown under a guess. A multi-line command shows its first line and says
so. Nothing is invented: every field comes from the arguments the model sent, which is why
the link's `Tool` frame carries them.

**The outcome is on the call's line because there is nowhere else for it to go.** A live
transcript draws one line per call and no output — the frame that ends a call says only that
it is over and whether it failed, because a tool's output is in the session log — so the
call and its mark have to be the same row. A replayed transcript draws the same line and then
the output beneath it, summarised to its first few lines and a count.

**A thinking segment is one line, and it is the newest one.** As the model writes, the line
either grows or is replaced, so what a reader sees is the sentence the model is in the
middle of — and a cursor sits at its end while the segment is still arriving. Its earlier
paragraphs are not drawn at all; `Ctrl+E` is not a substitute for that, because it folds a
whole run into a count rather than showing the live end of it.

**Neither line wraps, and neither carries a blank row of its own.** A line too long for the
terminal is clipped from the front, keeping its label and the *end* of what it is acting on —
`✓ Read File · …tools/glob.rs` — because the newest words are the ones that say what is
happening now. The one exception is a call a question is open about, which keeps its *start*
instead: see the approval question, above. And a tool's call sits directly against its result: no `── tool` heading
repeating what the line already said, and no row for the result's own name, which the call's
line has already carried along with its outcome. What still separates one piece of tool
activity from the next is the blank row every *other* entry is followed by — that row belongs
to the prose above it, not to the call below it.

**`Ctrl+O`, or `tui_detail = "full"`, is the way back.** The setting in the
[configuration file](../crates/nanus-adapter-config) — `compact` by default, `full` for the
whole argument block and the whole thinking segment — is read by the interface itself, from
the same file the core reads, so `nanus tui`, a bare `nanus-tui` against a service, and
`nanus tui --session` all draw the same transcript. The file holds the standing preference
and `Ctrl+O` toggles it for the session, because which of the two a reader wants depends on
what they are doing at that moment as much as on how they started; the two `Ctrl` summary
toggles remain the way to fold runs away entirely.

## What it shows, and why

**The answer uses the terminal's ordinary text colours by default.** Reasoning is italic,
roles have labels, and tool outcomes have distinct symbols; essential instructions are not dimmed.
All transcript, title, status, menu, dialog and markdown styles share one theme. There is no second
set of hard-coded dialog colours that can escape `NO_COLOR`.

### Display accessibility preferences

```toml
tui_theme = "terminal" # terminal (default), light, dark, high_contrast
tui_mouse = true       # false preserves native terminal selection instead of capturing the mouse
```

`light` and `dark` paint an explicit foreground/background pair. Their text and accent colours
are tested for at least 4.5:1 contrast, including instructions and menu states. `high_contrast`
uses the terminal's own foreground/background, no dimming, and bold/reversal for focus. Its actual
contrast, like the default terminal palette's, depends on the terminal settings. A non-empty
`NO_COLOR` removes every colour from whichever theme was chosen, preserving emphasis and focus.

Dialogs are contained within the terminal, long names and explanations wrap literally — no space
is collapsed — and PageUp/PageDown read the complete text. Selection changes and resizes reveal the
selected item without otherwise moving the page. Help descriptions are not truncated to a two-column
table. The composer edits and wraps whole graphemes, including combining characters and joined
emoji, measures wide characters by display columns — for wrapping, for the caret, and for the cell a
click or a drag lands on — and positions the real terminal cursor at its insertion point when no
modal is open.

`F6` copies the full active dialog, including text outside its viewport, or the visible screen
when none is open. `F7` copies the authorization URL and `F8` copies its code; both remain available
after hiding the note. Ctrl+Shift+C/U/Y are equivalent where a terminal reports those chords;
function keys are the fallback where it does not, and they are the keys to reach for when unsure.
A terminal without the enhanced keyboard protocol sends `Ctrl+Shift+U` as `Ctrl+U` and
`Ctrl+Shift+Y` as `Ctrl+Y`, and the interface cannot tell them apart: in the composer those are the
editing keys, so the first cuts the line being written (`Ctrl+Y` puts it back) and the second pastes
the last cut. Nothing is copied and nothing is lost for good, but it is not what was asked for. The
result of a copy is reported on the status line; when a dialog covers that row, it takes the
dialog's top row instead. A masked API key is never copied as plaintext.
`Ctrl+C` retains its selection-only behavior, and `/copy` still copies the newest answer.

These are accessibility improvements, not a WCAG conformance or screen-reader compatibility
claim. The alternate-screen interface and diagram semantics still need live assistive-technology
assessment; there is not yet a separate plain/screen-reader interaction mode.

**Tool calls are paired with their results.** A call renders as `⚙ name · what it is doing`
and its result as `✓ name` or `✗ name`, so a failure is visible at a glance rather than
being buried in output.

**Long tool output is summarised with a count.** A `read` can return thousands of lines;
the transcript shows the first few and says how many were left, because the full text is
in the session log where it belongs.

**Recorded transcripts read exactly like live ones.** They are built from the same event
log by the same renderer — [the replay module](../crates/nanus-tui/src/replay.rs) folds
`SessionEvent`s into transcript entries and nothing invents content — so what you see
browsing is what you saw live.

**A turn that stopped early says so, in words.** When the ending is not a completion the
transcript gets a notice naming the reason — `the turn stopped at its step budget after 32
steps, so the work is unfinished`, or the model's token ceiling, or the failure — instead
of the last thing the model happened to say being offered as its conclusion. The sentence
is written by the interface rather than sent by the agent, because it is the interface's
job to phrase what a reader sees, and every reason gets its own phrasing rather than a
generic one: `max_steps` is a label, not an explanation.

**The answer is drawn once.** It arrives twice on purpose — streamed in deltas as it was
generated, and whole in the frame that ends the turn, so that a client which attached late
or lost a delta still ends up with it. The interface reconciles rather than appends: when
the streaming tail already holds exactly that text it is settled instead of being followed
by a second copy. Appending drew every completed turn's answer twice, once where it was
written and once after everything the turn did afterwards.

**The readings under the composer** are the model's, not the session's:

| | |
|---|---|
| `last 41/23 tok/s` | the last request's two rates: generating, then over its whole active time |
| `avg 150/140 tok/s` | the same pair over the session's totals |
| `ttft 0.8s` | how long the last request waited for its first token |
| `cache hit 96%` | the share of the session's prompt tokens the provider served from its cache |

**Every rate is written as a pair, and the pair is the point.** A request's active time is the
wait for its first token, the generation, and however long the stream took to close — and only
the middle of those is the model generating. So there are two honest answers to "how fast": the
first figure divides generated tokens by the *generation* alone, which is the model's speed,
and the second divides the same tokens by the *whole* request, which is the speed a reader
actually waited at. The gap between them is the wait, and in a coding session the wait
dominates: it is where the prompt is read, and a tool call is a short generation behind a long
one. Reporting only the first would flatter the model on exactly the steps a session is mostly
made of; reporting only the second would blame it for the prompt. Both are shown, so the reader
can see which they are getting — and `ttft` is beside them because it is the one figure anyone
can act on: the generating rate is the provider's and is not theirs to change, while the wait
is what a shorter prompt, or a cached one, buys back.

Wall-clock time is not what either rate is measured against, so a session that sat idle
overnight or spent five minutes inside a tool has the same averages as one that ran its
requests back to back. A rate that includes waiting measures the person waiting. Both count
*generated* tokens rather than the whole request: the prompt is mostly cache hits, so a
prompt-inclusive rate would mostly report how large the context had grown, and the cache share
is already the number for that side.

A request whose generation window the agent could not measure leaves the first figure of the
pair blank rather than restating the second under a different label; `avg` is over the requests
that reported a window, and only those, because a request that reported none would otherwise
contribute its tokens to the numerator and nothing to the denominator.

The line gives up its readings whole, from the end, before it gives up its row, and its row
before the composer gives up one of its own. The order is the order a reader would give them
up in: the rates first, then the wait that explains the gap between them, then the cache share
that usually explains the wait. A reading running off the end (`last 150/1`, with half of it
lopped off) is worse than one reading fewer, so a terminal too narrow for all four loses the
cache share rather than half a rate — and a terminal too short for everything loses the whole
row rather than the row the reader is typing on.

The average is over the session's totals rather than the mean of its per-request rates,
because a mean of rates is only an average when every request took the same time. A request
whose generation window the agent could not measure is left out of both sides of that average,
rather than contributing its tokens to the numerator and nothing to the denominator. The
arithmetic is whole numbers with `checked_*`, for the workspace's reasons, and a number that
has not been measured is drawn as a dash: zero is a measurement — it says the model generated
nothing — and showing it for "no request has finished yet" would be a claim rather than a
blank.

The link carries the request's time as a decomposition rather than as one figure — the wait, how
much of that wait went on reaching the server and being answered at all, the generation, the whole
request, and how much of the generation was thinking — because the parts answer different questions
and only one of them is the model's speed.

**The wait is split at the response head**, which is the one boundary this end of a socket can see.
Everything before it is connecting, uploading, and waiting to be answered at all; everything after
it is the server's own work — its queue, its reading of the prompt, and the first token. The split
is worth having because the two halves have different owners: a wait that is mostly the near half is
a network or an upload problem, and one that is mostly the far half is a prompt problem, and a
single duration cannot tell a reader which they have. `/stats` prints both halves.

It is also what makes the prompt-side figure worth reading. Prompt tokens per second is divided by
the server's *own* work rather than by the whole wait, and the time spent reaching the server cannot
contain prefill — prefill happens on the far side of the split — so charging that time to prefill
reported a rate lower than any the provider could have had. It is still a bound rather than a
measurement, and still a loose one: the server's work also covers its queue and the production of
the first token, and on a shared endpoint prefill is scheduled in chunks beside other requests, so
how long it takes is partly a property of the batch rather than of the prompt. Nothing at this end
separates those, and the report says `a bound, not a measurement` rather than implying an instrument
it does not have.

## The answer is markdown

The model writes markdown, so the interface parses its answer and draws the *rendered*
form: headings are headings rather than `#` lines, emphasis and inline code carry their
style, lists get bullets, and a fenced block is drawn as code. The source scaffolding is
never shown, because it was syntax rather than content.

What is supported is the subset a coding assistant actually emits: ATX headings,
paragraphs with word wrapping, `**bold**` / `*italic*` / `` `inline code` ``, links
(`[label](url)` becomes the label and its destination), fenced code blocks, ordered,
unordered, and task lists, nested blockquotes, horizontal rules, pipe tables, and
whole-line images. A leading `+++`-delimited TOML frontmatter block is stripped. A
construct that never closes — a `**` mid-stream, a fence still open — is drawn as itself,
so a half-arrived answer is readable rather than mangled.

**Only the model's answer is parsed.** Reasoning is still the newest line of itself and
tool output is still drawn verbatim, and that is deliberate: a `read` that returned a
unified diff or a file of `#` comments would otherwise turn into a bulleted list and a
wall of headings. The rule is the role, not the content.

**Mermaid is drawn as text.** A `mermaid` fence is parsed and rendered as a diagram:
flowcharts, sequence diagrams, pie charts, gantt charts, state diagrams, class diagrams,
quadrant charts, and block diagrams. A diagram that cannot be parsed — including one that
is still being streamed — falls back to showing the fence's source, because losing a
diagram is worse than showing it unfinished. Diagrams use the interface's own accents and,
like everything else, obey the column budget, so the scroll arithmetic stays exact.

**An answer costs its length to draw, whatever it says.** The text is a model's, and a model
may have copied it from a file, so the renderer has to stay cheap on text nobody would write
on purpose. Two things did not. Every inline construct is opened by looking ahead for its
closer, and one that never closes was looked for to the end of the paragraph afresh for each
opener: a run of `[` with no `]`, or of unmatched `**`, cost the square of its length, again
for every token while it streamed. The scanner now remembers where each kind of closer was
last looked for and what was found, so a paragraph is looked through once per kind. And a
diagram is laid out from all of its source, some layouts in more than its length — a
left-to-right graph with thousands of edges from one node took seconds — so a `mermaid` fence
of more than 400 lines is drawn as the code it is, the fallback every diagram already has.

Two settings turn the rendering off, both defaulting to on, in the same configuration file:

```toml
markdown = true   # render the model's answers as markdown
mermaid = true    # draw mermaid fences as diagrams
```

`markdown = false` draws every answer exactly as it arrived, and `mermaid = false` shows
the fence as code even when it would parse.

**The renderer does no I/O.** An image is a labelled placeholder, not a file read and not
a URL fetch: the view is a pure function of the transcript and the composer, and a remote
fetch on a model's say-so is a request the reader did not ask for. Control characters are
stripped at the parse boundary, so a model — or a file it read — cannot smuggle a terminal
escape sequence into the screen through a heading or a code fence. A fenced block *is*
highlighted, by a small lexer that lives beside the renderer and reads nothing: Rust,
Python, JavaScript and TypeScript, JSON, TOML, shell, and YAML are recognised, and a
construct that spans lines — a block comment, a docstring — stays itself across them. A
fence whose language the lexer does not know, and every fence when `markdown = false`, is
drawn verbatim in the code style, which is what all of them were before. The classes borrow
the interface's existing role colours — a keyword takes the tool accent, a comment the
reasoning style — so a monochrome terminal keeps the modifiers and loses only the colours.

The markdown styles are derived from the interface's role styles, so the answer keeps the
answer's colour and `NO_COLOR` works without a second palette: `Theme::monochrome` is the
colour theme with the colours removed, and the markdown theme inherits that.

## What a frame costs

A frame is drawn after every keystroke and every burst of streamed tokens, so what one costs
decides whether a long session stays responsive. It used to cost the whole conversation:
every entry was rendered — every answer's markdown parsed and wrapped — to find the scroll
bounds, rendered again to draw, and once more for every token to find the bottom. A frame of a
100-turn session took 7.4 ms and 135,000 allocations, and a token there about 12.6 ms, which
capped a long session at roughly 80 tokens a second however fast the model wrote.

Now a frame costs what is on screen. The view keeps a **layout** between frames
(`crates/nanus-tui/src/layout.rs`): the transcript as the blocks it is drawn in, each with the
display rows of its lines, and the rendered lines of only the blocks last on screen. A frame
compares each block with its entries, re-renders the blocks that changed, and draws the lines
that reach the viewport; the scroll arithmetic is done on the measured rows. A frame of a
10-turn and of a 100-turn session make the same 116 allocations and take about 0.2 ms, and a
token on a 100-turn session — appended, followed, redrawn — about the same, where it took
12.6 ms.

**A streaming answer is cut where its markdown has settled.** An answer arrives a few
characters at a time, and re-rendering all of it per token made a token's cost grow with the
answer. Everything before a blank line outside a fence renders the same however the answer goes
on, so the answer is drawn as a head, a run of settled chunks, and a tail, and a token
re-renders only the tail. The cuts are found by the parser itself, only the text after the
latest is parsed again, and a property test holds the cut rendering to the whole one at every
prefix of a set of awkward answers. Streaming a 4,000-token answer went from 68 million
allocations and 3.9 GiB to about 400,000 and 28 MiB.

A blank line is not the only place. An answer that is one long fence — a model writing a file —
or one long list has none at the top level, and was all tail: every token rendered, and
highlighted, the whole of it. So an answer is also cut **between two list items** and **at a
line of code inside a fence**, each cut carrying how its part joins the one before: after a
blank row, flush against an item, or as more of a fence, with the lexer's state at that line so
a comment that spans the cut is still a comment. A fence is not cut beside an empty line of
code, because a fence's body is read without the blank lines it ends on; a list is not cut
after an item holding a `|`, which a separator row would turn into a table's header; and a
`mermaid` fence drawn as a diagram is not cut, because a diagram is drawn from all of its
source. A carriage return no longer stops the search — it used to, with every other control
character, so an answer written with `\r\n` line ends was never cut. What is still all tail is
a long table and a single long paragraph, whose rows depend on all of their text.

**A burst of frames is followed once.** Each streamed fragment asks the view to follow the
newest output, and finding the bottom lays out the text that just grew. The event loop applies
every frame that is waiting before it draws, so it brackets them (`ViewState::begin_burst`,
`end_burst`) and the view follows once, at the end, to the place each follow would have
reached.

**A burst of keys is one frame too.** The loop used to draw after every terminal event, which
is right for a key pressed and wrong for a hundred of them: a held key, a drag of the mouse, or
a terminal that types its pastes delivers events faster than frames can be seen, and each one
paid for a frame — and for the whole draft to be wrapped again. Thirty-two thousand typed
characters took thirteen seconds to arrive. A wake-up now takes every event that is already
waiting before it draws. Two things end the burst early: 256 events, so a flood still draws,
and an event that opens or closes a dialog, because the keys behind it are for a dialog the
reader has not been shown yet.

The trade is residency for traffic. The view holds about 1.4 KiB per turn of measurements —
146 KiB for a 100-turn session, where it used to hold nothing between frames — and in exchange
no longer builds and holds every rendered line of the conversation, 1.6 MiB at 100 turns, on
every frame. The numbers, and how they are measured, are in [benchmarks](benchmarks.md).

Two rules keep the kept layout honest, and a change to the view has to respect both:

- **Every change to an entry gives it a new stamp.** A block is matched to its entries by
  stamp (`Entry::stamp`), so an entry changed without one would be drawn as it was. The
  entry's fields are private and its only mutators — `push_str`, `settle`, `identified` — take
  a fresh stamp; a new mutator must too. A streaming answer's settled parts are matched by the
  entry's identity (`Entry::id`) instead, which is sound only because an entry's text only
  ever grows at its end.
- **Every input to rendering is in the layout key.** The width, the detail, the markdown and
  diagram settings, the collapse toggles, and the theme decide how an entry is drawn, and
  changing any of them discards the layout (`LayoutKey`). A new setting that changes what a
  line looks like belongs there, or the view will keep drawing the old look. An input that
  belongs to one block rather than to the whole view is part of what the block is drawn *as*
  (`Piece`): how a call ended, which comes from another entry, and whether a question is open
  about it, which comes from the view. A block is compared by its piece, so either changing
  redraws that block and no other.

`a_kept_layout_draws_what_a_fresh_one_does_through_a_whole_turn` is the test that catches a
break of either: it drives a turn — reasoning, calls answered out of order, an answer streamed
seven characters at a time, a settle, a resize, a toggle, scrolling — and after every step
asserts that the view with its kept layout draws exactly the cells a view with none draws.

## Why the interface is testable

The view is a pure function of a `Transcript` and an `InputBuffer`, neither of which knows
what an agent is. That is what lets scrolling, wrapping, key handling, and role rendering be
asserted against ratatui's `TestBackend` in a headless test — including that each role's
colour actually reaches the rendered cells, which is not something reading the theme would
reveal.

The link is tested the same way, with a real socket in a temporary directory and a scripted
model on the other end: a prompt, a streamed answer, a session on disk, a status reply, a
shutdown request, and the negatives — a socket nobody is listening on, a stale socket file,
a peer that says something that is not a frame. What no automated test can do is *take a
terminal*, so raw-mode input and the alternate screen are exercised by hand. That is the
honest limit, and it is why the logic lives in the view layer instead of the loop.
