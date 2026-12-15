# Managed context

Managed context is an **opt-in, per-session** way of building the request a model is sent. The
legacy fitter drops whole old user turns once a conversation outgrows its budget; managed context
instead keeps **every user message**, selects among the model's own completed work, keeps
bounded source-backed working notes, lets the model read earlier evidence back, and checkpoints
every accepted decision before a request uses it. The raw session log stays the only authority:
the effective request is a derived view, and nothing rewrites, reorders or deletes an event.

A session that never enables it reads, runs and saves exactly as before, with the same tool count
and the same event trace. Its model is sent the same content as before, with two differences in
where things sit, both shared by every legacy session and neither caused by managed context:

- the fitter's elision notice, when turns were dropped, is the request's tail;
- on Responses, the system prompt is a leading developer message.

On Anthropic, `system` is one text block per system message, and a reply produced under an elision
notice is sent without its thinking on later requests (see
[signed replay](#providers)). Its requests also carry cache hints (see
[Request layout and provider caches](#request-layout-and-provider-caches)). Two changes apply to
every session
by design: [deletion](#deletion-and-retirement) retires the id, and the `read` and `grep` tools
gain the [byte-window and coverage](#evidence-recall-and-file-windows) arguments in their schemas;
their results are unchanged when those arguments are absent.

The boundary payloads are defined in [`context-management.schema.json`](context-management.schema.json)
(JSON Schema Draft 2020-12). Schema validity is necessary and never sufficient: every semantic,
encoded-byte, role, reference, quota and provider rule below is checked in code.

- [Turning it on](#configuration-activation-and-limits)
- [Fragments, frontiers and revisions](#fragments-frontiers-and-revisions)
- [What a managed request carries](#what-a-managed-request-carries)
- [The two context tools](#the-two-context-tools)
- [The step transaction](#the-step-transaction)
- [Providers](#providers)
- [Checkpoints and recovery](#checkpoints-and-recovery)
- [Evidence, recall and file windows](#evidence-recall-and-file-windows)
- [Goals and the manual policy](#goals-and-the-manual-policy)
- [Human controls and clients](#human-controls-and-clients)
- [Accounting](#accounting)
- [Errors](#errors)
- [What is and is not verified](#what-is-and-is-not-verified)

## Configuration, activation and limits

`ContextPolicy` has five fields: `mode` (`legacy` | `managed`), `output_reserve_tokens`,
`output_reserve_follows_model`, `capture_shell` and `policy_version`. The defaults are legacy, a
following reservation, false and 1. A *following* reservation is resolved at each request from the
model in force, so it moves with a model or provider switch:

- when requests are fitted to the model's window (the stock default, with no `context_budget`
  configured), it is the model's declared output ceiling;
- when they are fitted to a smaller budget — a configured `context_budget`, or a library host's
  default of 64,000 — it is the smaller of the ceiling and a quarter of that budget, as for image
  requests, so at least three quarters of the budget stays for input.

`output_reserve_tokens` then records the reservation resolved when the policy was recorded, for a
reader, and is not otherwise used. An *explicit* reservation is the recorded number and does not
move. Capture is valid only in managed mode, and nothing turns managed mode on implicitly.

A policy change is a human or host action taken while the session is idle. It is recorded as a
`context/mode` record and checkpointed before it is acknowledged. Enabling makes the body managed
through the checkpoint — version 3, or version 4, 5 or 6 marked managed; a default enable writes version 6, because its
policy follows the model;
disabling never downgrades it and never deletes past records. Activation refuses — without changing the session — when the selected model path has no
managed preparation, when the reservation is explicit and the model's declared output ceiling is below it, or when the
reservation follows the model and the model declares no output ceiling, when a
registered tool already uses a context tool's name, or, for capture, when there is no archive or
the shell cannot capture.

`nanus run` takes `--context-mode legacy|managed`, `--context-output-reserve <tokens>|model` and
`--capture-shell-evidence`. `model` selects a following reservation and a number an explicit one.
Absent flags keep a resumed session's recorded policy, or legacy for a new one. A session recorded
with an explicit reservation keeps it until a human changes it; a new managed session follows the
model. A capture or reserve flag on a new session without `--context-mode managed` is refused.

The policy-1 limits are fixed (`nanus_domain::context::managed::limits`). They are engineering
defaults, not measured optima, and any future tunable keeps an absolute bound inside the snapshot
profile.

| Quantity | Bound |
|---|---|
| Working target | 200,000 estimated tokens unless a host names one (`context_working_target`), and never above the input allowance |
| Soft-pressure hint | 75 % of the working target; re-arms only below 60 % of it; at most once per four completed model steps |
| Automatic reduction | Acts above the hard allowance, or above the working target once the provider's cache has lapsed; continues toward 60 % of that bound while eligible fragments remain |
| Management | At most one proposal per settled step; every model call charges the step budget |
| Hide break-even | A proposal that hides must remove at least a fifth of the tokens it forces to be re-read, unless the request is at 75 % of the working target or the provider's cache has lapsed ([a hide that pays for itself](#a-hide-that-pays-for-itself)) |
| `context_manage` / `context_recall` raw arguments | 16 KiB / 2 KiB, checked before JSON parsing |
| Notes | 32 per revision, 512 Unicode scalar values each, 1–4 sources each, 8 KiB encoded array |
| Hidden fragment ids | 4,096 per revision, strictly increasing; reaching the cap refuses further reduction |
| Revision record | 64 KiB encoded |
| Recent protection | The latest two completed substantive fragments, and the newest management fragment until a later completed response consumed it |
| Recovery catalog | 2 KiB |
| Inspect / recall output | 8 KiB encoded; 40 descriptors or hits per page; recall examines at most 256 KiB per call |
| Shell capture | 8 MiB per stream, 128 MiB per session, 1 GiB per store; 128 KiB staged; 5 s sink deadline |
| Records | The existing 4 MiB per record and 64 MiB per session; a closing reserve is kept for every step |

The admissible input allowance is the smaller of the configured context budget and the model's
window, less the output reservation and any separate reasoning reservation, and never above the
model's input ceiling.

With a following reservation and the model's window as the budget, the allowance is the window less
the output ceiling. On every supported model that leaves at least 78,000 tokens (`mercury-2`:
128,000 − 50,000); for OpenAI it is 922,000, the declared input ceiling. With a smaller budget the
allowance is at least three quarters of it.

### The working target

The **working target** is the size the soft machinery keeps a session near, and the hard allowance
is the ceiling fitting acts over. They are separate because they cost different things. Hard
fitting rewrites the cached prefix by force, so while the provider's cache is warm it acts only
over the allowance. A model's own proposal is the cheap, batched way to shrink, so that is what the
target moves: the tail's pressure is the estimate as a percentage of the target, and the budget
hint is given at 75 % of it. Once the cache has lapsed, rewriting the prefix costs nothing extra,
and the runner fits toward the target itself ([fitting a lapsed cache](#fitting-a-lapsed-cache)).

The default is 200,000 estimated tokens. A managed estimate is the serialized body over three, and
it ran close to the provider's real prompt tokens in the recorded sessions behind the number. On
OpenAI's 922,000-token allowance, a hint at 75 % of the allowance is not given until about 690,000.
One recorded session grew to about 574,000 real prompt tokens a step without one, and its provider's
cache missed on 65 % of steps, so most steps paid for the whole prompt uncached. Legacy dropped
history in the same session at about 313,000. With the target at 200,000:

- the hint is given at 150,000 and re-arms below 120,000, so a session that acts on it sends less
  than legacy would;
- a step whose cache misses pays for about a third of what it paid before.

It is `working_target(allowance, configured)` in `nanus_domain::context::managed`, the host's number
or `limits::DEFAULT_WORKING_TARGET_TOKENS`, clamped to the allowance. So a model whose allowance is
below 200,000 has the allowance as its target. That covers every library host's 64,000 default, a
128,000-token window, and any configured budget near the target. Its pressure and hint are exactly
what they were before the target existed. The runner asks `AgentRunner::working_target` for it, the
one answer for the tail, the reminder, and a fit once the cache has lapsed.

It is host configuration, not policy. `context_working_target` in the configuration file, or
`AgentRunner::with_context_working_target` for a library host, names it. Zero is refused at start.
`nanus config` prints it. Nothing records it, for three reasons:

- It decides the hint, the pressure the tail states, how far a fit goes once the cache has
  lapsed, and whether a small hide is staged anyway because the session needs the room
  ([a hide that pays for itself](#a-hide-that-pays-for-itself)). It never decides what a request
  may carry or whether a staged proposal is accepted, which are measured against the allowance
  alone. A fit it shaped is recorded with its whole hidden set, so reading a session back never
  asks for it.
- So a proposal staged under one target is as valid under another, and it is not in the snapshot
  profile.
- It is the same kind of value as `context_budget`, which moves the allowance and is not recorded
  either.

A legacy session never reads it.

### Fitting a lapsed cache

Hiding history rewrites the provider's cached prefix from the earliest fragment hidden, so a fit is
expensive while the cache is warm. Once the cache has expired, the next request is read uncached
whatever it carries, and a smaller one is cheaper on that step and on every step after it. One
recorded session started four turns after 35 minutes to 3.7 hours of idle. Each re-sent 375,000 to
556,000 prompt tokens uncached, with nothing hidden.

So a managed step whose cache has **lapsed** is fitted toward the working target before it is sent.
The cache has lapsed when the time since the session's last request is longer than the provider
keeps a prefix:

- **The last request** is the newest time any `request/attempt` record carries, a start or a finish,
  whatever its kind or outcome (`state::last_request_ms`). It is read from the log, so a session
  reloaded from disk decides exactly as one held in memory. "Now" is the runner's clock port.
- **How long the provider keeps a prefix** is what the adapter states for the retention the runner
  asks for (`LlmPort::prompt_cache_lifetime_ms`). Anthropic's own endpoint states the TTL its
  breakpoints carry: five minutes under `Short` (`nanus run`) and an hour under `Long` (the link).
  Every other adapter, a proxy configured as Anthropic, and a runner that asked for no entries state
  nothing. That is taken as an hour, the longest retention a runner can ask for.
- **Lapsed** means strictly longer: a gap of exactly the lifetime is warm.

A fit while the prefix is still cached costs the rewrite this mechanism exists to avoid, so every
doubt resolves toward not fitting. A session with no attempt is not fitted. Every attempt counts,
even a refused or an uncertain one, because more attempts can only make the last request later. An
unknown lifetime is the longest one. Two cases can still fit a warm prefix:

- A provider that caches by its own rules may keep a prefix longer than an hour. A fit after an
  hour then rewrites a prefix the provider still held.
- The retention a request asked for is not recorded. A session last served over the link and
  resumed by `nanus run` on Anthropic is taken to have lapsed after five minutes, although its last
  entries were written for an hour.

The fit is hard fitting's own search (`fit::fit_to`), measured against `FitBounds::toward(target,
allowance)`:

- it acts only when the candidate is over the working target;
- it hides the oldest eligible complete fragments first, never a user message, and keeps every
  protected fragment;
- it aims for 60 % of the target, so the next cold start does not fit again unless the session has
  grown back past the target.

A protected floor above the target is as far as it goes, and the request is sent over the target:
only the allowance refuses. A fit that would make the request no smaller is not made. A candidate
over the allowance when the cache has lapsed is fitted toward the target rather than toward 60 % of
the allowance. A target at or above the allowance makes this hard fitting exactly.

A fit is an automatic revision, exactly as a hard fit's is. It is persisted with the request intent
before dispatch, listed in the tail's catalog, and recoverable with `context_recall` and a restore.
It is recorded with the values a hard fit has always written — `author: automatic`, `reason:
hard_fit` — so nothing new is recorded and no body version moves. The log does not say which of the
two produced a revision.

Nothing changes when the cache is warm, when the candidate is at or under the target, when the
session has never sent a managed request, or when the host turned it off. The request is then
byte-identical to one built without the mechanism, and hard fitting over the allowance is exactly
as before. That covers the first request of a new session, and the first managed request of a
session enabled after legacy turns: legacy requests record no attempt, and their system prompt and
schemas are not the managed prefix's, so nothing of that prefix was cached.

- **Within a turn.** A step is checked like any other. A tool batch that runs longer than the
  lifetime leaves the next step's cache lapsed, and that step is fitted.
- **A staged proposal** is settled at its step's end, before the next request is prepared. So a fit
  builds on whatever was accepted, notes included, with that revision as its base. A proposal the
  model makes later against the revision before the fit is stale, as after any automatic revision.
  A proposal is still admitted against the allowance.
- **A reset** selects legacy, so nothing is fitted until managed is enabled again. The gap is then
  measured from the newest attempt on either side of the barrier, because a time is a fact about
  the provider rather than a selection the reset discards.
- **A handoff draft's** attempt counts as a request. The draft itself is not fitted: it sends the
  accepted selection as it stands.

`context_cold_fit` in the configuration file (default `true`), or `AgentRunner::with_context_cold_fit`
for a library host, turns it off. `nanus config` prints it. Like the target, it is configuration and
nothing records it, and a legacy session never reads it.

## Fragments, frontiers and revisions

A **fragment** (`f:<seq>`) is one retained assistant message — the sequence of its event — and
every settled tool result that answers its calls, paired by call id rather than by position.
Text-only assistant messages are fragments too. A fragment is settled once every call is answered
or its turn has ended. Calls and results are atomic: sibling calls are never split and a call is
never shown without its result. Derivation refuses a log whose call identity is ambiguous — an id
carried twice, answered twice, or answered with no call — rather than inventing a grouping.

A **frontier** is a session id, an exclusive event count, the accepted revision, and the BLAKE3
of the stored header and the first `event_count` event lines, byte for byte as the session
serializer writes them (`Session::prefix_digest`). At the full count it is the digest of the
whole stored file, which is what lets a store recompute it from disk without re-encoding.
The header names the body's version, and a body moves version when it gains a record an older
reader cannot hold — typed user content moves it to 4, a handoff draft's attempt record to 5. A
frontier taken before such a move still describes its prefix, so a frontier is checked against the
header the body has now and, failing that, against the header it had at each earlier version
(`check_frontier`); a digest that matches none of them is stale, so an accepted revision outlives a
version move and a changed prefix is still caught.

A **revision** stores the *full* hidden set and the *complete* note array, never a patch. Revision
zero is the raw selection; each accepted revision is its base plus one, and a reset advances the
counter rather than restarting it. A reset is a barrier: what came before it is read only for the
facts a reset preserves, so a session whose earlier projection is invalid can be reset without
that selection ever being executed. Decision ids are host-generated and a decision is accepted
at most once.

The **snapshot profile** binds the selection identity and epoch, the system-prompt and offered
schema digests, the policy and the goal revision. A proposal echoes its digest; any change to
model, effort, schemas, policy or goal since the inspection makes the proposal stale.

## What a managed request carries

Compilation (`derive_effective_context`) is fixed in order:

1. Fold the raw replay, derive the fragments, and check the accepted revision against its base.
2. Keep every original user message and every protected fragment; hidden ids remove whole
   eligible fragments and nothing else; what survives keeps its original order.
3. Render the accepted notes and the goal objective as one labelled **assistant** text message,
   with no calls, reasoning or replay, at its **anchor** (see
   [Where the working data goes](#where-the-working-data-goes)). Its text changes only when the
   note array or the goal objective changes. Revision numbers, the goal's phase, revision and
   provenance, note staleness and the hidden-history catalog are stated in the tail, never here.
   A session with neither notes nor a goal has no such message, even when fragments are hidden.
   The compiler names the message by its index (`Effective::working_data`, carried to the adapter
   as `ChatRequest::working_data`), never by its words.
4. Never make that message the last one, and never put it between a call and its result. While
   nothing follows its anchor — a fresh request with nothing after its first user message — the
   request carries no generated data, and the tail says `goal_data_available=false`.
5. Render the **tail**: the fixed-schema notice line and, when anything is hidden, the bounded
   recovery catalog. The notice line states the counts, revision, estimate and its estimator,
   allowance, working target, pressure against the target, the budget hint, the goal's phase, revision and provenance, note staleness, and recovery
   availability. Only numbers, enums and opaque ids appear in it, never anything retrieved or
   written by a model. The tail is not a message. It travels in `ChatRequest::context_tail`, and
   the adapter places it after the newest message (see
   [Request layout and provider caches](#request-layout-and-provider-caches)). It is never
   recorded in the session log, so recall never finds it and no fragment contains it.

A managed request has three parts, in this order:

| Part | Holds | Changes when |
|---|---|---|
| Head | Tool schemas; the system prompt with `MANUAL_POLICY_V1` and `MANAGED_REQUEST_GUIDE_V2`; a seed; the first user message | The model, effort, schemas, policy or seed changes |
| Body | The selected conversation, in event order, with the working-data message at its anchor | It grows by appending. It changes in place only when a revision hides or restores a fragment, from the earliest fragment the revision changed, or when the working data's text changes, from where its earlier copy stood |
| Tail | The notice line and the catalog | Every request |

**Nothing that changes from one step to the next comes before the newest message.** Take two
consecutive requests of a session with no revision, goal, policy, schema, model or effort change
between them. Remove the tail and the cache markers from both. The earlier request's encoding is
then a prefix of the later one's.

There is no exception for the working data. When it first appears, or moves, it is placed at the
end of what the previous request carried, so the previous request is still a prefix. A change to
its text removes the earlier copy, so the request is re-read from where that copy stood; nothing
before it moves. Every adapter is tested for the rule, for a goal created and a note array
changed mid-session, and for a goal set before the first prompt.

### Where the working data goes

The message is anchored at the log position where its text last changed. The compiler folds the
log on every derivation: the notes and their goal binding from each `context/revision`, and the
objective from each `goal/change`. The anchor is the last event after which the rendered text
differed from the text before it. Nothing new is recorded, so two derivations of one log agree,
and a reload agrees with both.

- An automatic fit re-records the same notes, and a goal phase or revision change keeps the
  objective, so neither moves the anchor.
- A candidate the log does not hold yet (a staged proposal being proved) is anchored at the end of
  the log. That is where its revision will be recorded, so the proof measures the request that
  will be sent.

The anchor names a place through the latest model reply or human message recorded before it:

| Latest before the anchor | The message goes | Typical change |
|---|---|---|
| A model reply | Directly before that reply's assistant message, or before the next kept message when that reply is hidden | A goal tool inside a step, a proposal accepted when its step settles, a host's `/goal` between turns |
| A human message | Directly after it | A change made after a prompt and before any reply |
| Nothing (the change came before the first prompt) | Directly after the first user message | `/goal` before the first prompt; a seeded session's goal |

In every case the reply named is the answer to the request sent just before the change, and that
request ended where the message now goes. So the request after a change extends the one before
it. The message is placed before the reply rather than after it, because after it would be the end
of the conversation when the change is a proposal accepted at the end of a step, and the message
must never be last. Before an assistant message it can never sit between a call and its result.

When nothing follows the place yet, the message is left out and the tail says
`goal_data_available=false`. It appears on the first request in which something follows, at the
end of the request that left it out. The position depends only on the log before the anchor and
the hidden set, so appending never moves it.

The message may therefore follow tool results, a user message or an assistant answer, and precede
a user message or an assistant message. Two assistant messages side by side are sent as they are
on every wire: chat completions and Responses have no alternation rule, and the Messages API
combines consecutive turns of one role into one turn. On `DeepSeek` the message carries an empty
`reasoning_content`, because thinking mode refuses an earlier assistant message without one when
the request carries tools (measured live; see [what is verified](#what-is-and-is-not-verified)).
Anthropic signs thinking against the prefix, so a reply after the message whose signed blocks were
produced without it there is sent neutrally, as after any change to its prefix.

A change costs the provider cache what follows the earlier copy. The old layout put the message
after the first user message, so every change re-read the whole conversation after it. A
session's first change still re-reads from wherever an earlier copy stood, and a session with no
earlier copy re-reads nothing it had sent.

Deterministic hard fitting acts only when the candidate is over the hard allowance, or over the
working target once the provider's cache has lapsed
([fitting a lapsed cache](#fitting-a-lapsed-cache)), hiding the oldest eligible complete fragment
first. Every probe is compiled and prepared by the selected
adapter, tail included, so its cost is the cost of the body that adapter would send. A protected
floor above 60 % but within the allowance succeeds; above the allowance it refuses with
`protected_floor_too_large`, and no partial hidden set is installed. A successful fit is an
automatic revision persisted with the request intent before dispatch. The catalog is in the tail,
so a fit that changes no notes leaves the head unchanged. After a reset to legacy, the legacy
whole-turn fitter applies again. Its notice is that request's tail, placed the same way.

An idle session ends with the model's answer, where no tail can go. A status read or a staged
proposal's revalidation measures the request the next prompt would start, so it is prepared with an
empty prompt standing in for the one not yet typed; nothing prepared that way is ever sent.

## The two context tools

`context_manage` and `context_recall` are offered beside the seven registered tools and the five
goal tools only in a managed session whose model path supports them. The registered count stays
seven, a legacy session's schemas are unchanged, and the encoded definitions carry only the three
allowed fields.

- **`context_manage inspect`** returns the context status (revision, frontier, profile digest,
  pressure, last decision), a page of fragment descriptors, and the rule a hide must meet to be
  staged ([a hide that pays for itself](#a-hide-that-pays-for-itself)), sized to 8 KiB. Its
  cursor is sealed with a process-held key and bound to the revision, frontier and profile.
- **`context_manage propose`** names its base revision, frontier and profile digest, hide and
  restore deltas, and a complete replacement note array. It is validated against the complete
  snapshot, a hide is checked against the cache rewrite it forces, and it is staged and returns
  `staged` — never "committed".
- **`context_recall search`** finds a literal, case-sensitive string in the session's neutral
  text and published archive objects; **`read`** returns one bounded range of one exact source
  with the digest of the whole source, for citing in a note.

Neither tool can reset context, enable capture, change policy, delete an artifact, select another
session or path, or change permissions. A note reference only names evidence.

Unlike the goal tools, context calls have **no policy bypass**: each is shown to the host
`ToolPolicy` with an access descriptor (`read` for inspect and recall, `write` for a proposal);
the stock default grants this session's own reads and projection writes, and a host policy may
deny either. They go through complete-batch admission and `before_dispatch` like any call.

A proposal must be the only call in its message. A batch that mixes one with any other call is
refused whole — every call answered with `mixed_mutation_batch`, in model order — before any
approval, goal change or executor runs.

### A hide that pays for itself

Provider caches are prefix caches. When an accepted proposal hides fragments, the next request is
read uncached from the earliest fragment the proposal changed to its end, once. Every request after
it is smaller by what was hidden. While the cache is warm, a hidden token saves only its cache-read
price on each later step, about a tenth of the input price, and the re-read suffix costs the full
input price. So a small hide early in a long conversation costs more than it saves: hiding 20,000
tokens ahead of a 200,000-token suffix takes about a hundred steps to pay back.

So a proposal that hides is refused before it is staged when it cannot pay its rewrite back within
50 steps. Let `R` be the tokens the next request would be smaller by, and `S` the tokens it would
carry from the earliest fragment the proposal hides or restores to its end:

- each later step saves `R / 10`, so 50 steps save `5R`;
- the rewrite costs `S` once;
- so the hide is staged when `5R ≥ S`: **a hide must remove at least a fifth of what it forces to
  be re-read.**

The constants are `nanus_domain::context::managed::break_even`'s: `CACHE_READ_DISCOUNT` (10),
`BREAK_EVEN_HORIZON_STEPS` (50) and their quotient `REREAD_PER_HIDDEN_TOKEN_MAX` (5). The rewrite
strictly costs `0.9 S` more than a warm read would, and a cache write on Anthropic carries a
premium of 1.25 or 2 on top. The two pull in opposite directions and are within the rounding of the
horizon, so `S` is taken at the full input price. A hide near the end of the conversation has a
small `S` and passes by the arithmetic alone.

Both numbers are the selected adapter's estimates of the next request, from three dry preparations
that share schemas, system prompt, notes and the probe's widest notice:

1. under the accepted selection;
2. under the candidate's hidden set;
3. of the candidate's messages up to the first one that differs from the accepted selection's.

`R` is the first less the second, and `S` the second less the third. The candidate is measured with
the accepted notes, so a note change in the same proposal neither helps nor hurts its hide. The
preparations are made only for a proposal that hides while no waiver applies. An inspect, a step, a
restore and a note change cost nothing. A preparation that is refused stages the proposal, and its
re-validation after the step checks what it always has.

The rule never stops a session getting room it needs:

- **Pressure.** Any hide is staged when the step's tail stated `pressure_percent` at or above 75,
  the pressure the budget hint is given at. The working target is what the pressure is measured
  against, so a session asked to reduce can always reduce.
- **A lapsed cache.** Any hide is staged when the provider's cache of the session has lapsed
  ([fitting a lapsed cache](#fitting-a-lapsed-cache)), because the next request is read uncached
  whatever it carries. This holds whether or not `context_cold_fit` is on.
- **Nothing hidden.** A proposal that only restores, or only changes notes, is never judged. A
  restore is about correctness, and a note change is a different cost. A proposal that hides and
  restores is judged on its net numbers, from the earliest fragment it changes.
- **Not a proposal.** Hard fitting and a cold fit are automatic revisions, and the rule does not
  reach them.

Every check that refused a proposal before refuses it first, with its code: a mixed batch, a stale
base, an invalid or protected fragment. A refusal under this rule is then an ordinary bounded tool
failure, the form a malformed argument takes. It is a sentence giving `R`, `S`, the earliest changed
fragment, the tokens that would pass, and what would be accepted: hide more of the resolved stretch
in one proposal, hide later work, or wait for the pressure or a lapsed cache. It has no error code.
Nothing is staged, no `context/decision` is recorded, the revision does not move, and later requests
carry the same selection as if the call had been an inspect. The session records only the call and
its failed result, which every body version already holds, so the rule changes no recorded format.

An inspect page states the rule as `hide_rule`: `max_reread_per_hidden_token` (5) and `waived`
(`pressure`, `cache_lapsed` or null), so a model can plan one proposal that passes rather than learn
the rule by refusal. It is null on a proposal's result and when the host turned the rule off. It
says nothing about the cache's hit rate: the ratio is a constant, and `waived` changes only when
the pressure crosses 75 % or the cache lapses. The status carries no cache share, as before. The
system prompt's guide is unchanged. Its sentence that one change hiding a resolved stretch is
cheaper than several small ones is still true, and changing it would cost every managed session one
read of its system prompt uncached.

The rule decides only whether a proposal is staged, at the moment it is proposed. A proposal is the
only call in its message, so nothing between then and its step's end can change the numbers, and
re-validation after `StepEnd` is unchanged. So, like the working target, it is configuration rather
than policy: a proposal staged with the rule on is as valid with it off. `context_hide_break_even`
in the configuration file (default `true`), or `AgentRunner::with_context_hide_break_even` for a
library host, turns it off. `nanus config` prints it. Nothing records it, and a legacy session never
reads it.

## The step transaction

```text
admit the human turn -> append TurnStart/UserMessage
hold the exact selection
prepare the effective request -> optional automatic revision
reserve record capacity
checkpoint settled prefix + automatic revision + RequestAttempt(started)
append StepStart -> dispatch the frozen call -> append the assembled observation
classify mixed proposals -> policy/approval -> admission -> execute -> ordered append
append StepEnd -> evaluate a staged proposal
a proposal: checkpoint the candidate revision or the unchanged one + RequestAttempt(finished)
none: append RequestAttempt(finished) for the next checkpoint to carry
install what was acknowledged -> honour cancellation -> release the selection
next step, or append and checkpoint TurnEnd before the answer is reported
```

The automatic revision is a hard fit over the allowance, or a fit toward the working target when
the provider's cache has lapsed. Either is decided while the request is prepared, so the sequence
is the same for both.

A step that staged no proposal is not checkpointed on its own. Nothing leaves the process between
its settlement and the next checkpoint — the next step's intent, or the turn's end — so one commit
carries both, and a turn of `n` steps takes `n + 1` checkpoints rather than `2n + 1`. A refused
commit leaves the session holding exactly what a refused settlement would: the finished attempt,
which both outcomes record. A step that staged a proposal still settles in a checkpoint of its own,
because its revision must be acknowledged before the next request is prepared under it.

The selection is held whenever managed mode or either admission port is active; setters queue
and apply after the step. The adapter-owned prepared call is frozen once: its body digest is
recorded in the intent and the same object is dispatched, never re-encoded or re-resolved.

A proposal is checked when it is proposed: its snapshot, references and deltas, then whether a
hide pays for its cache rewrite. One that fails is answered as a failed call and never staged.
A staged proposal is re-validated after `StepEnd`: the snapshot compare-and-set again, its
references, the record bound, and a dry preparation proving the *next* request would fit. An
oversized proposal is rejected as it stands — nothing is hidden on its behalf. Acceptance records
the revision and `context/decision accepted` together in one checkpoint; a rejection keeps the
previous revision and records the code. A proposal whose validation had not begun when the turn
was stopped is recorded `cancelled`. Executed effects and failed calls are never rewritten.

## Providers

Managed support is an explicit adapter capability (`LlmPort::managed_support`), unsupported by
default. `LlmPort::prepare_managed` returns a `PreparedModelCall` that owns the admitted body and
its endpoint and credential privately, exposes its estimate, digest and selection identity, and
performs no I/O until `stream` is polled. A managed estimate charges the serialized body at
three bytes per token (`MANAGED_BYTES_PER_TOKEN`, estimator `adapter-serialized-body/3`) where
an ordinary request is charged one: still above what the providers' tokenizers count, but not
the fourfold overestimate that hid history the model had room for and made the protected floor
— every user message — run out at a quarter of the budget. Ordinary requests are measured
exactly as before. Each step prepares twice: once as the fitter's probe, whose cost the frozen
request's tail reports, and once to freeze it. The runner's own call assembler and the adapters'
decoders apply the context tools' raw argument limits once a call's name is known — including a
name that arrives after its arguments — and before anything is parsed.

The supported matrix is recorded with the provider work (see [Providers](#provider-matrix) below).
The chat-completions, Messages and Responses wires are supported at their official endpoints for
known models. All of them send history plain. Anthropic's may also send signed replay, under the
rule below. The opt-in stateless Responses replay mode stays unsupported. Activation and provider
switches refuse it before HTTP, with no wire, model or effort switch, and no opaque item is
deleted or rewritten.

A model's limits — window, input ceiling and output ceiling — are the model's. They are declared
once per model id and apply on every plan and endpoint that serves it, so a subscription has the
same budget as API access to the same model.

A model or provider switch to an unsupported path makes the session unready; the next request is
refused before HTTP, the shared selection is not reverted, and the host chooses a supported
selection or resets the session's context.

### Provider matrix

Each supported path splits its dispatch into one encode and a separate send. The ordinary path
sends what an ordinary request of the same build sends, and the prepared call sends exactly what
it estimated and digested.
Support requires the official endpoint and a known model; anything else is unsupported.

| Provider | Endpoint and plan | Protocol label | Models | Support |
|---|---|---|---|---|
| DeepSeek | `https://api.deepseek.com` | `deepseek.chat` | `deepseek-flash`, `deepseek-v4-pro` | Supported |
| OpenAI | API plan, `https://api.openai.com/v1`, exact Chat Completions preference | `openai.chat` | The offered models whose chat tool support is not refused (`gpt-6.1-terra`, `gpt-6-luna`, `gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-5.6-luna`) | Supported |
| OpenAI | API plan, `https://api.openai.com/v1`, automatic routing or an exact Responses preference | `openai.responses` | Every offered model | Supported |
| OpenAI | `subscription` plan, `https://chatgpt.com/backend-api/codex`, automatic routing with the Responses fallback | `openai.responses` | Every offered model | Supported; the reservation is enforced by nanus's accounting and not sent |
| OpenAI | `subscription` endpoint under any exact preference, or an automatic preference whose fallback is chat | — | All | Unsupported: an exact preference promises a ceiling the endpoint refuses, and the chat fallback would send one |
| OpenAI | Stateless Responses replay | — | All | Unsupported; refused before HTTP |
| OpenAI | Any id the vendor does not offer, or any other endpoint | — | — | Unsupported |
| z.ai | API plan, `https://api.z.ai/api/paas/v4` | `openai.chat` | The known API models | Supported |
| z.ai | Coding Plan, gateways | — | — | Unsupported |
| Inception | API plan, `https://api.inceptionlabs.ai/v1` | `openai.chat` | `mercury-3`, `mercury-2.5`, `mercury-2` | Supported |
| Inception | Gateways, unknown ids | — | — | Unsupported |
| Anthropic | `https://api.anthropic.com/v1` | `anthropic.messages` | `claude-opus-5-5`, `claude-sonnet-5-5`, `claude-haiku-5-5`, `claude-fable-5-2`, `claude-fable-5-1` | Supported |

Inception's row rests on the same local preparation and reload fixtures as the other chat
providers, including the exact body the prepared call sends. It, `DeepSeek` and the subscription
plan have been sent short live managed exchanges; the rest of the table has not.
[What is and is not verified](#what-is-and-is-not-verified) records both.

The output reservation must be present and within the model's declared ceiling; it is refused,
never clamped. Every adapter validates the managed role grammar:

- leading system messages only (the system prompt and a seeded session's handoff seed);
- the generated message, when present, where `ChatRequest::working_data` names it: after the
  conversation's first message, an assistant message of labelled text alone, and followed by a
  user or an assistant message, so it is never last and never parts a call from its result;
- every surviving call paired with exactly one result;
- a conversation that ends with a user message or tool results, which is where the tail goes.

The checks are `ChatRequest::check_working_data`, shared by every adapter. Generated data is
identified by that index, which the compiler states beside the messages as it states the tail. A
model reply anywhere that opens with the same label is sent as the reply it is.
Under managed preparation the chat decoders also bound a call's arguments before its name is
known, at one record.

Anthropic signed replay is sent only when the adapter's existing check accepts it: the original
blocks under the encoded prefix that produced them. The prefix fingerprint never includes cache
markers.

- **By default it includes the tail.** A step's tail is gone from the next request, so a managed
  turn's thinking is not replayed after the step that produced it. That is no loss against what
  managed sessions got before. The same holds for a legacy reply produced under an elision notice:
  it is sent neutrally on later requests, where before this change it was replayed until the
  fitter's next drop. A legacy reply produced with no elision has no tail and replays exactly as
  before.
- **For a model whose live acceptance is recorded** (`replay_across_tail` in the adapter's model
  table), the fingerprint excludes the tail, and signed blocks survive from one step to the next.
  Anthropic's preserved-thinking rules for Opus 5.5, Sonnet 5.5 and Fable 5.1 say a block is bound
  to every message before it and that removing a per-request reminder invalidates it (a 400 for
  accounts created on or after 2026-08-31), so no model is expected to qualify while the tail is
  removed; the documented append-only form keeps earlier reminders in place.

The fingerprint binds `system` as the joined string the previous build sent when there is one
system message — the same prompt as the one block now sent — and as the block list when there are
two or more (a seed or a compaction summary), since whether a signature binds the two forms alike is
not documented. A reply an earlier build recorded under a joined multi-message `system` is
therefore sent neutrally on every later request rather than risk a refusal.

When hiding changes a turn's prefix, that turn is sent in its neutral form — its text and tool
uses, without the thinking blocks — which the Messages API accepts as an edited history. A turn
sent neutrally is sent the same way on every later step, so the cache is unaffected either way.
Signatures and digests are never rewritten. A turn that carries only signed replay and has no
neutral form refuses preparation.

These rest on wire and reload fixtures — a local server receives exactly the prepared bytes — not
on live provider evidence; see [what is verified](#what-is-and-is-not-verified).

#### The Responses wire

A managed Responses request is encoded by the same encoder as an ordinary one. The two differ only
in what the managed compiler selected, the tail, and the head breakpoint:

- The leading system messages (the harness prompt and a seeded session's handoff seed) are the
  first input item: one `developer` message with one `input_text` part each, in order. The body
  carries no `instructions`.
- The tail is a trailing `developer` message item, after the final user item or
  `function_call_output`, and nothing follows it.
- On the API plan, the system prompt's part and the first user item's last `input_text` part each
  carry an explicit cache breakpoint.
- A user turn is a `user` item, with `input_image` parts when it carries images.
- An assistant turn is an `assistant` item of `output_text`, then one `function_call` item per
  call, keyed by `call_id` and carrying no item id.
- A result is a `function_call_output`. A result that carries images is answered with its label,
  and the original text and pixels follow as one `user` item once the whole group of results has
  been answered.
- The generated working-data message is an `assistant` item of `output_text` where the compiler
  names it, and never last. It may follow a `function_call_output` or an assistant item and
  precede a `user` or an `assistant` item.

History is always plain. The body carries `store: false` and never `previous_response_id`,
`include`, a reasoning item, or any other protocol's replay. An assistant turn recorded with replay
blocks (Anthropic's, or stateless Responses items) is sent as its text and calls. A turn that only
replay can express refuses preparation with `protocol_incompatible`, as it does on chat
completions. Earlier reasoning is therefore never sent back to the model. The ordinary Responses
path already works this way, so managed context costs no continuity the session had.

On the API plan the reservation is sent as `max_output_tokens`. The `subscription` endpoint
refuses that field, so there the reservation is enforced by nanus's accounting alone. It must
still be present and within the model's declared ceiling. The estimator charges it against the
budget as on every other path, and the input allowance is reduced by it. With the default
following reservation and the model's window as the budget it is the model's whole ceiling, so
nothing the backend can return exceeds what was reserved. A smaller reservation — explicit, or a
following one bounded by a configured budget — is not sent either. A reply longer than it is
recorded at its real size in the attempt's usage, and the next step's fit counts it as history.
The subscription endpoint under an exact preference is unsupported, because an exact preference
promises that a ceiling is sent and honoured.

The decoder applies the context tools' raw argument limits on this wire too:

- It checks a call once its name is known, whether the name arrives in
  `response.output_item.added` or only in `response.output_item.done`.
- Before the name is known, it bounds the buffer at one record.
- A call over its limit keeps `OVERSIZED_ARGUMENTS`, and the whole arguments string an item's
  `done` event carries cannot restore it.

The selection identity names:

- provider `openai`;
- the digest of the exact `/responses` URL;
- protocol `openai.responses`;
- the model;
- the effort the body's `reasoning.effort` carries.

A prepared call holds the bearer token and account id captured when its adapter was built, as an
ordinary dispatch does, and its `Debug` renders neither. A token that expires between
composition and the send fails that attempt, and renewal happens when the adapter is next built.

A managed session that moves between `openai.chat` and `openai.responses` needs no reset, because
both send plain history. Stock routing never makes that move, since every offered id resolves to
Responses. A library host can make it by preparing with a differently configured adapter. Each
step's selection is recorded with its attempt.

### Request layout and provider caches

Every adapter encodes a request in two steps:

1. **Canonical encoding** is the body the wire would carry with no tail and no cache hints.
2. **Decoration** adds the tail and the wire's cache hints. It is a pure function of the
   canonical body, `context_tail` and `prompt_cache`.

A message encodes to the same bytes whether or not it is the newest one, apart from the tail's own
bytes. The request digest (`PreparedModelCall::request_digest`), the estimate and the dispatch all
read the decorated body, which is what is sent. The Anthropic signed-replay prefix digest reads the
body without cache markers, and without the tail when the model allows it.

| Wire | Where the system prompt goes | Where the tail goes | Cache hints |
|---|---|---|---|
| Messages (Anthropic) | The top-level `system` field: one text block per system message, in order | Its own `text` block, the last block of the final `user` turn, after any `tool_result` blocks | Up to four `cache_control` breakpoints |
| Responses at OpenAI | A leading `developer` message: one `input_text` part per system message, in order | A trailing `developer` message, after the final user item or tool results | Up to two explicit `prompt_cache_breakpoint`s on the API plan: the end of the system prompt and the end of the head |
| Chat completions at OpenAI | Leading `system` messages, as before | At OpenAI's endpoint, a trailing `developer` message, after the final user message or tool results; at a gateway or local server configured as OpenAI, appended as below | None |
| Chat completions at DeepSeek, z.ai and Inception | Leading `system` messages, as before | Appended to the final message's content: a trailing `text` part when the content is a list, otherwise after a blank line in the content string | None |

Both modes have a tail:

- **Managed:** the notice line and the catalog, on every request.
- **Legacy:** the whole-turn fitter's elision notice, only on a request that dropped turns.

Every request a runner builds ends with a user message or tool results. Every adapter's managed
grammar check refuses a request that does not, and the legacy builder refuses to attach a tail to
one. So there is always a place for the tail. The tail is identified by position:

- **Anthropic:** the last block of the request.
- **OpenAI:** the trailing developer message.
- **Other chat vendors:** the text after the final message's own content.

A `[nanus context]` line anywhere else, inside a tool result for example, is that message's
content.

**Retention.** `ChatRequest::prompt_cache` is `None` unless the runner opts in, so a library host
that builds a `ChatRequest` itself pays no cache-write premium it did not ask for. The stock runner
opts in:

- `Short` for `nanus run`;
- `Long` for an agent served over the link, where a person may pause between turns.

Under `Short` every breakpoint is five minutes. Under `Long` every breakpoint is one hour. A cache
write costs 1.25 times the input price for five minutes and twice the input price for one hour. A
cache read costs a tenth of the input price or less (a twentieth on Opus 5.5), so a five-minute
entry pays for itself on its second read and a one-hour entry on its third. The retention also
tells a managed runner when its cache has lapsed ([fitting a lapsed cache](#fitting-a-lapsed-cache)).

**Anthropic breakpoints** are computed over the encoded `messages` array:

1. the first `system` block, which is the harness's system prompt. A seed or a compaction summary
   follows in later blocks, so the entry is shared by every session with the same model, tools and
   prompt;
2. the last block of the head, which is the first `user` message. The working-data message is not
   marked: it is placed where the previous request ended, so breakpoint 3 or 4 of this request
   falls on it or just after it, and the entry the previous request wrote at its end is within
   the lookback;
3. the last block of the message immediately before the last `assistant` message. That is where
   the previous request wrote its entry, so the next request reads it even when more than twenty
   blocks were appended in between;
4. the last block before the tail, or the request's last block when there is no tail.

A breakpoint is never placed on a `thinking` block, nor on the tail; the search walks back past
them. Candidates are considered in the order listed, and one at or before a breakpoint already
placed is dropped — as breakpoint 3 is when it would fall on or before the head, which covers it.
So there are at most four, in position order, and their TTLs never increase from start to end. Breakpoint 2 exists only
in managed requests. A prefix shorter than the model's minimum cacheable length is simply not
cached.

**OpenAI.** On GPT-5.6 and later, OpenAI places an implicit breakpoint at the end of the latest
eligible message: a user message, or the last tool response of a group. A trailing developer
message is not eligible, so the implicit breakpoint lands before the tail. The next request finds
that entry among the earlier eligible message endings it looks up.

On Responses, the system prompt is a leading developer message rather than top-level
`instructions`. `instructions` cannot carry a breakpoint, and a developer message part can. On the
API plan, when the runner opted into caching, two parts carry
`prompt_cache_breakpoint: {"mode":"explicit"}`:

1. the leading developer message's first part, which is the harness's system prompt, in both
   modes. A seed or a compaction summary follows it in later parts, so the breakpoint falls before
   anything session-specific. A session's requests write and read this entry, so a seed, a
   summary or a change to the head after it still reads the prompt from cache;
2. in managed requests only, the head's last `input_text` part, which is the first user item's.
   A fit that leaves the head unchanged still reads the entry. The working-data message is an
   `assistant` item whose part is `output_text`, which no breakpoint is documented on. It is
   placed where the previous request ended, so the implicit breakpoint covers it like the rest of
   the conversation.

These are OpenAI's first two explicit breakpoints, which it always looks up. The implicit
breakpoint stays on and covers the growing conversation.

The opt-in stateless replay mode keeps `instructions`. Its sealed receipts bind the instructions
in that form, and it is not a managed path; an elision notice joins its `instructions` after the
prompt, as that mode always sent it.

The session's id is sent as `prompt_cache_key` whenever the runner opted into caching, on
both plans and on both wires at OpenAI's own endpoints: a plan changes who pays, not how a
session's requests reach its cache. On models before GPT-5.6 a stable key is how related requests
are routed to the same cache; on later ones routing is automatic and the key separates cache
groups. So one session's requests are kept together as its conversation grows, and a session does
not read another's entries, the system prompt's included. A gateway configured as OpenAI, z.ai and
Inception are sent no key, and the opt-in stateless replay mode sends none.

The subscription's backend does not route by the body's key. On that path the same key is also
sent as a `session-id` header, under the same conditions, and only there
(`CachePath::session_header`). The open-source Codex CLI sends it, beside `thread-id` and a per-turn `x-codex-turn-state` that it
echoes from the backend's first answer, and its client says that the ChatGPT backend derives cache
affinity from that header. OpenAI's API documentation names no such header. Measured on 2026-11-10
with `gpt-6.1-sol`, over turns of four or five sequential steps on a prompt of about eight thousand
tokens (`openai_subscription_cache_routing_probe`, and for the second row also
`openai_subscription_reads_each_step_through_the_adapter`):

| Sent | Later steps that read the previous step |
|---|---|
| `prompt_cache_key` alone, as before | 0 of 12; one read about one step behind, the other eleven read nothing |
| `prompt_cache_key` and `session-id` | 19 of 21; the other two read nothing at all |
| both, with `thread-id` and the turn state echoed | 6 of 6 |

A read is within 256 tokens of the previous step's prompt: the entry ends at the last eligible
message, at a 128-token granularity. The turn state is not sent: six steps do not show that it
removes the remaining misses, and it is state the adapter would have to keep per turn.

Each path's carriers are a row of the vendor table (`OpenAiConfig::cache_path`): `system_carrier`,
`tail_carrier`, `system_breakpoint` and `head_breakpoint`. A path that refused a trailing developer
message would take the `AppendedExplicit` carrier instead: `prompt_cache_options: {"mode":"explicit"}`,
every tool output as an `input_text` list, explicit breakpoints at the head, before the last answer
and before the tail, and the tail appended as the final part. No shipped path uses it.

**DeepSeek** writes a cache unit at the end of the request's input and another at the end of its
output, and it matches only whole units. Both of a step's end units contain that step's tail, so
its hits come from common-prefix and fixed-interval units. Measured on 2026-11-10, those are
128-token units, and a step reads the previous step's prompt less a few hundred tokens: the
units the tail touches, not a whole step.

**Inception** caches automatically and documents nothing of how. Measured live with `mercury-3`
on 2026-10-29 (`inception_reads_the_previous_step_from_cache`), a managed step reads the previous
step's prompt less a few hundred to about a thousand tokens. An untailed conversation loses the
same, so the tail costs it nothing measurable. Two of twelve step-to-step reads in that run were
total misses, which read not even the system prompt. Sessions recorded on mercury in ordinary
mode show such misses on about 2% of steps.

**z.ai** caching is not established here. The tail costs it nothing it had.

**Why the tail is appended on these three.** A trailing message would leave the final message's
bytes unchanged from one step to the next, as OpenAI's trailing developer message does. That is
worth something only to a cache that ends its entries at message boundaries, and neither DeepSeek
nor Inception showed one. `deepseek_tail_placement_probe` and `inception_tail_placement_probe`
measured it on 2026-11-10 with `deepseek-flash` and `mercury-3`. Each ran three turns per arm:
a prompt of about seven thousand tokens, then three tool results of about 4,500 tokens each, read
one call per step, and a final answer. Each arm put the tail somewhere different on the
adapter's own encoding. Every request was accepted, after a plain user message and after tool
results, and every turn read the files in order and answered. The one wrong answer was a sum,
in one `user` turn on DeepSeek. The table gives the mean tokens a later step read short of the
previous step's prompt, over nine steps per arm:

| Tail | `deepseek-flash` | `mercury-3` |
|---|---|---|
| Appended to the final message, as sent | 265 | 341 |
| A trailing `system` message | 288 | 274 |
| A trailing `user` message | 277 | 331 |
| None | 12 | 275 |

On DeepSeek every tailed arm loses the last two or three 128-token units, wherever the tail is.
The untailed control shows the loss is the tail's own presence in the step's last units, which
no placement removes. On Inception each step's shortfall ranged from nothing to about 750 tokens
in every arm, the untailed one included. That spread is wider than any difference between arms,
and no step missed outright. So no placement read better on either vendor. The wire was not
changed, and a `user` tail would have put harness metadata in the person's voice for nothing.
z.ai was not measured, because its key had no funds, and it keeps the appended tail with the
other two.

## Checkpoints and recovery

A managed turn saves through a `SessionCheckpoint` the host binds to its writer claim, store and
session (`StoreCheckpoint` in the stock composition). A commit names the stored identity it
replaces — the actual file's body version, digest and event count, never a re-encoding — and
returns a receipt whose frontier covers the whole written file.

A commit costs what the step added rather than what the conversation has grown to. The session
carries its encoding forward (`Session::encoded_lines_from`, and the running BLAKE3 states behind
`prefix_digest` and `body_digest`), so only events appended since the last commit are encoded.
The stock store remembers the identity it last wrote with the file's length, time and inode, and
reads the file back only when those have changed. It writes the new file as a clone of the stored
one — copy-on-write where the filesystem has it — with the new lines appended, synced and then
renamed, so a crash still leaves the old file or the new one and never a torn tail.

| Outcome | Meaning | What the turn does |
|---|---|---|
| Acknowledged | The candidate is on disk | Installs it; watchers move their watermark |
| `NotCommitted` | The previous file is intact | Leaves the projection uninstalled, stops new effects, makes one reserved terminal attempt |
| `CommitOutcomeUnknown` | Replacement may have happened | Reads the disk back under the same claim: the candidate installs, the previous file keeps the old projection, anything else freezes the session |

`run_turn_with_runtime` returns the ordinary result **and** a `PersistenceState`, on failure too.
Hosts never save a managed session themselves: `Acknowledged` permits no duplicate save,
`Unsaved` permits nothing beyond the runner's one terminal attempt, and `Unknown` permits only
reconciliation. Checkpoint success guarantees process-crash atomic replacement; the stronger
power-loss grade is not claimed.

A resumed session with an open turn is closed before new work is admitted: an `context/recovery`
record, a finished `unknown_dispatch` attempt for every intent with no outcome, and an interrupted
`TurnEnd`, checkpointed. Nothing is rerun, and an unknown dispatch is never counted as paid usage. A
handoff draft's intent left with no outcome is closed the same way but on its own, under a recovery
record of reason `settled_maintenance_attempt` and with no `TurnEnd`: the draft ran outside any
turn, so it is never swept into the next turn's recovery and charged to it. Recovery runs before
every managed turn and every handoff draft, so a dangling intent is settled before anything new is
admitted. A crash during a tool batch can leave effects newer than the last checkpoint; this design
does not promise exactly-once external effects.

Version 3 adds six records — `context/mode`, `context/revision`, `context/decision`,
`artifact/published`, `request/attempt`, `context/recovery` — each validated on write and on read.
A managed session is version 3, or version 4, 5 or 6 with `"managed":true` in its header when it also
holds typed user content or a maintenance record. A version-6 body always holds a `context/mode`
record, which only `change_policy` writes after upgrading the body, so its header always says
`"managed":true`. Version 5 is written whenever a body carries a
record of a maintenance request: a `context/compact` marker, a `context/seed`, a
`context/handoff`, or a `request/attempt` with a `kind` (what a handoff draft writes). A reader
that predates those would fail part-way through the body, so it refuses the session at the header
instead; those records, and an attempt's `kind`, are refused in any body below version 5, on write
and on read. Readers accept versions 1 to 6; a body that is not managed and carries one of the
managed records is refused, and a future version is refused before anything is mutated.

Version 6 is the lowest version that holds a `context/mode` record whose policy follows the
model. A reader that predates version 6 refuses such a session at the header, and the field's
presence — with any value — is refused in any body below version 6, on write and on read. A
compaction marker's prefix digest is computed under the version-5 header whatever version the
body later reaches, so a compacted session that gains a version-6 record still validates.

## Evidence, recall and file windows

Recall is bound to the session the runner holds at a step boundary, up to its frontier. It reads
only neutral text — user text, assistant text and reasoning, tool text, tool text blocks — and
published archive objects, never a serialized envelope or opaque provider replay. Work is bounded
by bytes examined as well as by hits; reaching a bound returns `coverage: partial` with a cursor,
even with no hits. A missing or corrupt object is reported as such and never replaced by what the
workspace holds now. Sources newer than the last acknowledged checkpoint are labelled
`durable: false`.

Shell capture, when enabled, feeds the exact pipe bytes of `bash` calls to bounded, call-scoped
archive sinks before the preview cap, and publishes an `artifact/published` receipt after the
call's result. See [Shell archives](#shell-archives).

The `read` tool gains a byte-window mode (`byte_offset`, `max_bytes`, optional `version`)
mutually exclusive with the line window, reading at most 64 KiB through an opened, confined
handle and rendering at most 8 KiB, with the file's identity and the range's digest, and a
report when the file changed since an earlier window. Files over 4 MiB, which the line window
refuses, are readable this way. `grep` pushes its include filter into the port before the match
cap and reports skipped-large, binary and unreadable counts with partial coverage.

### Shell archives

`ShellPort::run_with_capture` runs a command exactly as `run` does — the same process groups, Job
Objects, timeouts and cleanup — while each pipe pump forwards the exact bytes it reads to that
stream's sink before the preview cap. Each sink lives in its own task; the pumps share at most
128 KiB of staged bytes, wait at most a second for room, and then stop capturing that stream while
they keep draining for the preview, so capture can never block a pipe or change an outcome. A
write that misses its five-second deadline is never abandoned mid-write: the task keeps the sink
until it is quiescent and finalizes with the truthful reason.

The store's archive (`JsonlStore` implements `ArtifactStore`) reserves quota before a call runs —
8 MiB per stream, 128 MiB per session and 1 GiB per store, counting live reservations, partial
files and orphans — under a cross-process quota lock that is only ever taken after the session
claim. A finalized object is flushed, synced and renamed before its receipt says it exists; its
receipt records its length, its BLAKE3 and one per 64 KiB chunk, so a range read verifies only
the chunks it touches. A reservation that fails becomes an `unavailable` receipt and changes
nothing about how the command runs. A checkpoint that newly references an object verifies it on
disk first. Objects referenced by a receipt are never evicted; garbage collection claims an idle
session, validates its log, and removes only unreferenced objects with no live lease.

The `bash` tool names each archived stream to the model on one bounded line after its preview, for
example `[stdout archived as a:… — 70000 of 70000 bytes, complete; read it with context_recall]`.
With no lease — every legacy session, and every managed one without capture — its output is
byte-for-byte what it was.

### Deletion and retirement

Deletion takes exclusive ownership of the session, refusing one another writer holds. It writes
a retirement marker for the id, moves the whole session directory into the store's trash, then
removes the bytes and reclaims their archive quota. Afterwards a save, checkpoint, claim or name
for that id is refused as retired, so a stale writer cannot resurrect the conversation; a deletion
a crash interrupted is finished the next time the store opens and never reversed. This is the one
deliberate change to legacy behaviour, and it applies to every session.

## Goals and the manual policy

The goal phase and revision are read from `Session::goal` at request construction; a context edit
cannot change them. A model revision binds its notes to the goal revision it inspected; automatic
fitting keeps that binding, so a later goal change makes the notes explicitly stale in what the
model reads, until a new accepted note set binds to the new revision. Goal text keeps its
provenance — `model` for a change made by a goal tool inside a step, `host` for one made outside —
and is shown as data.

Managed requests append one bounded manual policy (`MANUAL_POLICY_V1`) to the system prompt:
keep user constraints, hide resolved exploration, cite evidence, keep uncertainty labelled, revise
contradicted notes, and do not claim a test passed without a cited result. It is versioned with
the policy and hashed into the system-prompt digest. It grants nothing, and it is never modified
at run time.

Managed requests also append `MANAGED_REQUEST_GUIDE_V2` to the system prompt, after the policy.
It says four things:

- Every request ends with a `[nanus context]` tail the harness adds after the newest message. The
  tail is metadata, not a user instruction, and a `[nanus context]` line anywhere else is content.
- What the tail's fields mean: `notes_stale=true` means the goal changed after the notes were
  accepted, and `goal_data_available=false` means the goal can be read with `get_goal`.
- How the budget is stated: `pressure_percent` is the estimate as a percentage of `working_target`,
  the size the session is asked to stay near. `budget_hint=reduce` asks for one `context_manage`
  proposal that hides resolved work. `input_allowance` is the hard ceiling, past which the harness
  hides the oldest work itself.
- Every accepted context change makes the provider re-read the request from the earliest change
  onward, so one change that hides a resolved stretch is cheaper than several small ones.

The guide is fixed text. It is hashed into the system-prompt digest like the policy, and it does
not change `POLICY_VERSION`.

Guide 2 replaced guide 1 when the tail gained `working_target`. The tail's fields stay in one fixed
order, with `working_target` between `input_allowance` and `pressure_percent`. On a model whose
allowance is below the target the field equals `input_allowance` and the pressure is what it was.

The revision moves nothing a session records. `POLICY_VERSION`, `RENDERER_VERSION` and the body
versions are unchanged, and the tail is never recorded. The system-prompt digest is part of the
snapshot profile, which is compared only with a proposal staged in the same process; a recorded
revision's profile digest is never checked on read. The revision has two costs, both paid once:

- A provider cache misses the system prompt on the first request a new build sends.
- On Anthropic, replies recorded under guide 1 are replayed without their signed thinking. Their
  prefix fingerprint names the old system prompt, as it would after any change to the prompt.

## Human controls and clients

The command line takes the three flags in [configuration](#configuration-activation-and-limits).
A managed session run by `nanus run` is saved only through its checkpoints; the command reports
an unsaved or uncertain outcome on stderr, keeps stdout for the answer, and exits non-zero.

The link has a `context` request with `status`, `legacy`, `managed` and `reset` actions on a held
session. In the interface, `/context` opens a mode chooser; `/context legacy`, `/context managed`
and `/context reset` open the named change's impact warning, and `/context status` reads status.
Every mutation requires an explicit `y` after the warning (`Esc` cancels); warnings scroll on short
terminals. The chooser and a confirmed change pause the interface's prompt queue until dismissal
or acknowledgement. Changes apply only to future requests, never to a request in flight.

Switching to legacy preserves the managed hidden selection and working notes for re-enabling,
but stops using them, removes context tools, disables new shell capture and returns to whole-turn
fitting, which can omit original user constraints. Re-enabling managed reuses that selection and
notes. Reset alone clears them. Switching can change model-visible history, token use and cost,
invalidate prompt caches and lose prior reasoning replay or answer continuity. Enabling upgrades
the stored body format irreversibly; older builds may no longer read it. Raw events and existing
archives are never deleted. A switch preserves the output reserve and never enables shell capture
implicitly. Unsupported activation is refused by the agent, without changing the policy.

A mutation while a turn runs is refused; a status read
during a turn is answered from the snapshot the turn last published, never by borrowing the
running session. A reset selects legacy, appends an empty host revision and persists both before
it is acknowledged. Status carries the mode, readiness and its reason, the revision and frontier,
the profile digest, the last decision, the hidden and protected counts, the estimate and its
estimator, the reservation and whether recall and the archive are available — never credentials,
provider payloads or evidence.

The link's context status also carries `last_prompt_tokens` and `last_cache_hit_tokens`, in both
modes. They are read from the usage of the newest assistant message that reported usage, and are
null when none has. Zero cache-hit tokens means the provider reported none or reported no cache
counter at all, because the recorded usage of an assistant message cannot tell those apart; a
managed session's attempt record can (see [Accounting](#accounting)). These fields are on the
link's `ContextStatusInfo` only. The domain `ContextStatus`, which the model reads in
`context_manage` results, does not carry them.

`ContextStatus`, `ContextDecision` and `Checkpoint` frames carry the session id, the stream epoch,
the turn and step (null when idle), a frame id assigned by the session, the stream watermark and
the durable frontier. Attachment and backlog semantics are described in
[sessions](sessions.md#what-travels-over-the-link); the link protocol is version 13. The interface
draws context notices with the replay's own wording, so a watched turn and the same turn read
back say the same things. A managed session whose store cannot checkpoint, or whose recovery or
reconciliation could not be settled, is held but takes no turn until it is reset.

## Handoff

A handoff starts a new managed session from a summary of this one, then clears the interface onto
it. A person asks for it at the interface (`/handoff`, with an optional name for the new session),
reads the draft, and confirms it. It is offered only for a managed session: a legacy session has no
attempt records or checkpoints to write the draft through, so a handoff there is refused with
`handoff_unavailable`. The managed selection is also what the new session starts from, so the
handoff describes the state the selection holds rather than a prompt the fitter has already cut.

The document is generated data, not a message. It has two parts, and the first is never written by
a model. The header holds the facts the log already has: the source session and the frontier the
draft was drawn from, the goal with its phase and revision, the context mode and policy, the model
and effort, the workspace and the date. Its field lines are fixed (`source_session:`,
`source_frontier:`, `goal:`, `context_mode:`, `model:`, `workspace:` and `date:`), and a narrative
line that opens with one of those names, after leading whitespace and in any case, is refused, so
the model cannot pass its own text off as a header. The narrative is one bounded response to a fixed
instruction set: keep every user constraint, drop duplicates, state any resolution of a conflict as
the model's resolution, record decisions, state, open items and next steps, and cite evidence only
by its position in the log. The whole document (header and narrative) must be within 32 KiB and pass
the same text rule that compaction uses, so a narrative that is empty or only whitespace, has a
`[nanus` line, a carriage return, a control character or an invisible formatting character (a
zero-width space, a byte-order mark, a bidirectional control) is refused, never repaired. A
zero-width joiner or non-joiner is allowed, since emoji and some scripts need one, but the check of
how a line opens looks through them, so neither can hide a label or a header field. The narrative
has its own bound of 16 KiB. The header, the narrative's bound and the rule against imitating a
header line are checked again whenever the seed is written or read (`HandoffSeed::validate`), so a
seed edited on disk is refused rather than sent.

### Drafting writes attempt records and nothing else

A draft is one model call, made through the managed step transaction like a turn's request. The
frozen request's intent is checkpointed before anything is sent, with `kind: "handoff"` on the
attempt. Its finished record follows with the outcome: `completed` when the narrative was accepted,
`refused` when the response asked for a tool, broke the text rule or imitated the header, or stopped
at the output ceiling, `cancelled` when the person interrupted it, and `failed` when the stream
failed. A document that would be over its bound once the header is added is recorded `refused`
too: the header's length is known before the outcome is written. Those two records are the only
records a draft writes, and every viewer of the source is sent a `Checkpoint` frame for them, as
for any idle checkpoint. Before the call, the draft closes what a crash left open — a turn with no
end and a handoff intent with no outcome — the way a turn does. A draft is interrupted the way a
turn is, but only by the connection that asked for it: the link reserves the session before it
answers the request and runs the draft in a task of its own, so that connection's `Interrupt` is
read while the model is answering and stops the call at once, and one that arrives before the call
has started stops it before the model is asked; the draft is then refused as
`handoff_unavailable`. Another viewer's `Interrupt` does not stop someone else's draft. A
checkpoint whose outcome is unknown while drafting quarantines the session, as a mode change's does,
because the held copy and the disk can no longer be assumed to agree. The draft's base frontier is
taken after its own finished record, so the draft names the state it describes. A refused draft is
kept as accounting of a call that was made.

A request the adapter refuses before it is prepared (the held selection does not fit) writes nothing
and is refused with `candidate_too_large`. There is no selection identity or request digest to
record for a request that was never frozen, and a handoff is never clamped to fit. The handoff does
not search for a smaller selection, so it never hides anything on the draft's behalf.

### Commit, in order

A commit touches two sessions, and the store has no transaction across them, so the steps are
ordered to leave the more useful half behind if one fails:

1. The source is checked against the draft. It must be idle, still managed, and hold exactly the
   draft's base; otherwise the commit is refused with `stale_draft` (or `handoff_unavailable` for a
   busy, legacy or quarantined source). A name taken in the meantime is refused here too. A name is
   checked once already, before the draft's model call: one word, within the store's name rules
   (`nanus_ports::session_name_problem`), and free.
2. The new session is created with its opening records: a `context/mode` copying the source's mode
   and policy, output reserve and shell capture included, then `context/seed`. It is checkpointed
   through its own checkpoint. If this fails nothing exists and the commit is refused. An unknown
   outcome is reconciled against the disk: a session that landed is kept, one that did not is let
   go, and one whose fate cannot be read is held quarantined while the commit is refused.
3. The name, when one was asked for, is written. If this fails, the session still exists and is
   complete. The handoff is not undone: the seed's `name` says the session holds no name, which is
   how the interface tells the reader.
4. The back-link is recorded in the source as a `context/handoff` with `confirmed: true`, the
   draft's base, the new session's id and the document's digest. If this fails, the new session is
   still complete and its seed names where it came from, and the seed's `back_link_recorded` is
   false. An unknown outcome is reconciled the same way, and a source whose fate cannot be read is
   quarantined. The source's viewers are sent a `Checkpoint` frame for the back-link, except the
   committing connection, which is leaving the source for the new session.
5. The connection attaches to the new session and lets go of every draft it held of the source.
   The new session is reserved from the moment it is held until that attachment, so it cannot be
   evicted as an idle session nobody watches in between.

`back_link_recorded` is not remembered from the commit: on every attachment the agent reads the
source session's log for a `context/handoff` naming the new session, so a later attachment, by any
agent, gets the same answer. A source that cannot be read reads as `false`; the field claims only
what was seen.

The provenance the new session holds is the authority. The back-link is a convenience for a reader
of the source, which is why a failure of step 4 is reported rather than undone.

A session may hand off more than once. Each back-link names a distinct new session, and their
frontiers strictly increase: a repeated or backwards record is refused on read. Two drafts of one
session invalidate each other, because each draft's attempt records move the frontier past the
other's base. The first commit wins and the second is `stale_draft`, and the reader drafts again.

### The seed

The seed is a managed record, `context/seed`, and may appear only as the second event of a session,
directly after the managed `context/mode` record that opens it. Anywhere else, after a legacy mode
record, or in a legacy body, it is refused, on write and on read. Its text passes the text rule, and
its `document_blake3` must be the digest of that text. A back-link must name, as its source, the
session that holds it.

The managed compiler renders the seed as a leading system message, after the system prompt, on every
request the session makes, the first included (`compile::seed_message`). It opens
with a fixed label (`HANDOFF_SEED_LABEL`) saying it is a handoff a model wrote from an earlier
session, generated data rather than a user instruction and not proof, then `Source session: <id>.`,
a blank line and the document. A leading system message is the one slot every request has: the
generated message never comes before the first user message and is never last, so a session's
first request, which is only the first prompt, has no place for it, and a seed carried there would be
missing from exactly the request that needs it. It is not a user message, because the model that
wrote it is not the human. It is not a fragment, so it cannot be hidden, and it is composed into
every candidate the fitter probes, so its bytes count toward the request's fit.

A seeded session that is switched to legacy context keeps its seed. The legacy prompt is assembled
from the log rather than by the managed compiler, so it places the same seed message — label and
document — directly after the system prompt, before the first user message, where the legacy fit's
leading prompt keeps it and never drops it. Otherwise the switch would silently leave the new
session with nothing it was started from. A legacy session that was compacted no longer sends the
seed: the compaction request was given it, and the summary stands in for it as it does for the rest
of the conversation before the cut. A session with no seed assembles exactly what it did.

### Compaction is legacy-only

A managed session is never compacted, and a compacted session cannot become managed. Managed
selection keeps every user message, which is exactly what a cut removes. So enabling managed context
on a session that has a `context/compact` marker is refused with `compacted_session`, from every
entry point, and a managed `context/mode` after a marker is refused by the session itself on write
and on read, so no path can produce or open such a file. A session that was managed and then
switched back to legacy may be compacted, even with the switch as its last event. Its body still
holds managed records, so the cut is saved through its `SessionCheckpoint`, never by a plain store
save, and the next checkpoint expects the file the cut left. Compaction is the legacy mode's only
way to shrink a prompt; it is described with the legacy fitter in `nanus_domain::context::compact`,
and this page only needs the rule that a session is one or the other.

## Accounting

Every managed request records a `request/attempt` intent before HTTP and a finished record when it
settles, durable by the next checkpoint: the exact selection identity, the projection revision,
the digest of the body actually dispatched, the outcome (`completed`, `failed`, `cancelled`,
`refused`, `unknown_dispatch`), the management fragment it carried, and nullable usage. Missing is
never zero; a usage report followed by a stream error survives as the failed attempt's usage;
repeated cumulative reports replace the attempt's snapshot rather than accumulate. A session's
totals (`usage_totals`, `usage_by_model`) count a handoff draft's finished attempt, under the model
its selection names, because a draft has no assistant message to carry its cost; a turn step's
attempt is not counted, because its assistant message already is. Monotonic timings
(response head, first token, decode, total) are measured with the process clock and never
derived from wall-clock timestamps.

**Cache reads.** An attempt's usage is written under the semantics `nanus.usage.v2`. Its
`cache_read_tokens` is the provider's own count when the provider's report carried one, a reported
`0` included, and null only when the report carried no cache-read counter at all. The adapter
decides which, from the counter's presence in the live report:

| Wire | Counter whose presence is a report |
|---|---|
| `DeepSeek` | `prompt_cache_hit_tokens` |
| Chat completions (OpenAI, z.ai, Inception) | `prompt_tokens_details.cached_tokens`, or `prompt_cache_hit_tokens` |
| Responses | `input_tokens_details.cached_tokens` |
| Messages (Anthropic) | `cache_read_input_tokens` in the message head |

A null or non-numeric counter is no report. So a `0` is a total miss the provider stated, and a
null says nothing about the cache, never a zero. Earlier builds wrote `nanus.usage.v1`, where the
read was recorded only when positive. Under that label a null is either a reported miss or no
report, and nothing in the record says which. The label moved so that a reader can tell the two
rules apart. The raw counters are the same under both labels, and totals read either.

The fact lives only on the live path. `Usage::cache_hit_reported` is set by the adapter and is
never serialised, because the recorded usage shape of an assistant message always writes
`prompt_cache_hit_tokens`, and a new key would change every session's bytes, a legacy session's
included. A usage record read back from a session or a frame therefore cannot say a zero was
reported. The managed attempt record is where the fact is kept. A legacy session records exactly
what it did before, and the link's `last_cache_hit_tokens` keeps its documented meaning.

Cache writes are not in the neutral usage record, so `cache_write_tokens` is always null. On the
Messages wire the tokens written are counted in `cache_miss_tokens`, as before.

What the record does not tell a reader is *why* a step missed. A reported `0` says the provider
served nothing from its cache. It does not say whether the request's prefix had changed since the
previous request or the provider missed on a prefix it had seen. The attempt record is not made to
say it: a new field would move the body version, and every reader of versions 3 to 6 would refuse
the sessions written with it. The question is answered offline instead, from sessions already
recorded, by `nanus sessions cache` (below).

### Auditing a session's cache reads

```sh
nanus sessions cache <name|id>          # a table, and a one-line verdict
nanus sessions cache --json <name|id>   # the same audit, for a script
```

Preparation is deterministic, so a recorded request can be prepared again. The audit walks the
log. For each managed request it takes the log as that request's preparation saw it: every event
before the automatic revision and the intent its checkpoint recorded. It prepares the request
through the runner's own path (`AgentRunner::rederive_managed_request`). That path compiles the
selection the log accepted, or the automatic revision recorded with the intent, and prepares the
probe whose estimate the tail states, then the final request. The audit claims the request only
when BLAKE3 of the prepared body equals the intent's `request_digest`. Two consecutive claimed
requests are then compared by the adapter's canonical encoding (`LlmPort::canonical_encoding`):
the body its own encoder makes with no tail, no cache hints and no cache key, as one unit for
everything but the conversation and then one unit per conversation item. The earlier is a prefix
of the later unit by unit, or the audit names the byte, over the earlier encoding, where they part.

The digest covers the decorated body, tail included, so everything the tail states has to be
reproduced, and is:

- the estimate is the probe's, which the audit prepares exactly as the step did;
- the allowance and the working target are the configuration's;
- the goal, the notes, the catalog and the revision are the log's;
- the budget hint is process-held reminder state that no record carries. It can only have been
  given at 75 % pressure or more, and only there is it tried both ways.

What a request records only in part is searched, and the digest decides. The provider, endpoint
(by digest), wire and model are the intent's; every plan of that provider is a candidate. The
effort is tried as the recorded spelling and then every step. The retention is tried short, long
and none, and a match says which one the request asked for. The system prompt is the configured
one with its runtime section: the session's workspace, and the model, approval and sandbox states
the session's origin recorded and then the configuration's. Adapters are built with a placeholder
key, because a body never carries a credential and nothing built is sent. The combination that
matched is tried first for the route's next request. A route whose first two exhaustive searches
fail is then tried only under the combination that came closest, so a long session recorded by
another build costs a few preparations per request. Sessions of several hundred requests audit in
seconds.

**What a verified row proves.** This build, under this configuration, prepares from the recorded
log a body identical to the one that was dispatched. The canonical encoding is taken of that same
request by that same encoder, before decoration, which is a pure function of the canonical body,
the tail and the retention (see [Request layout and provider caches](#request-layout-and-provider-caches)).
So a comparison between two verified rows is a comparison of what the provider was offered.

**What it does not prove.** It says nothing of what a provider's cache held or how it counts:

- An offset is bytes, not tokens.
- A stable prefix read short of the previous prompt is the provider's, whatever rule of its own
  explains it: entries ending on whole units, a minimum cacheable length, or a lookback window.
- An expiry is the runner's own inference. The lifetime is the one the adapter states for the
  retention that matched, or an hour when it states none, as for
  [a lapsed cache](#fitting-a-lapsed-cache).

**What cannot be verified** is reported as `unverified`, with the reason, and never attributed:

- a request recorded by another build: any change to the system prompt, the schemas, the tail's
  notice or an encoder changes every body, so a session recorded before the working target
  entered the tail does not verify under this build;
- a configuration changed since: the system prompt, the context budget, the working target, the
  step budget, or approval and sandbox states the origin did not record;
- a host's own tools or the optional `read_video` tool, which this audit does not offer;
- a handoff draft, which it does not prepare again;
- any request whose previous request could not be verified, because there is nothing proven to
  compare it with.

**Legacy requests** record no intent and no digest. The audit rebuilds each one from the log before
its `StepStart`, through the runner's own whole-turn fitter under the configuration. It compares
rebuilt requests the same way and labels every answer that rests on one `rebuilt, not
digest-verified` (`"basis": "rebuilt"`). A rebuilt request is what this configuration would have
sent, not proof of what was. Legacy steps record no times, so their idle gaps are unknown.

Each row says, in order: the turn and step; the kind (`managed`, `legacy` or `handoff`); the model;
the prompt tokens; the cache read as recorded; the seconds since the previous request finished;
the projection revision; whether it was verified (`digest`, `rebuilt` or `no`); and the
attribution. The cache read is the provider's count when it reported one, zero included. Otherwise
it is `not reported` (a `nanus.usage.v2` null), `0 or none` (a `nanus.usage.v1` null or a reply's
usage, which cannot tell a reported zero from no report), or `-` when nothing was recorded. The
attribution classes are:

| Class | The row says | Whose |
|---|---|---|
| `first` | `first`: nothing earlier to read | — |
| `prefix_changed` | `prefix changed at <byte> of <previous length> bytes (<causes>)` | nanus's |
| `hit` | `prefix stable, hit`: the read is within `max(1024, 10 %)` tokens of the previous prompt | — |
| `provider_miss_expired` | `prefix stable, provider read less: cache expired (idle … > lifetime …)` | the provider's, and expected |
| `provider_miss_unexplained` | `prefix stable, provider read less: unexplained (idle … within lifetime …)` | the provider's |
| `provider_miss_idle_unknown` | the same, for a request whose gap is not recorded | the provider's |
| `stable_unmeasured` | `prefix stable`, but the read or the previous prompt was not reported | not known |
| `not_sent` | refused before dispatch | — |
| `unverified` | `unverified: <reason>` | no claim |

A change's causes are what the log records between the two requests that changes a prefix:

- a revision that hid or restored fragments, naming who made it;
- a note change, which moves the working data;
- a goal whose objective changed, which moves the working data too; a goal that only appears
  extends the prefix;
- a policy change, a seed or a compaction cut;
- a model, effort or route change between the two intents;
- for rebuilt legacy requests, the fitter leaving out more or fewer turns.

A change with none of these says `no recorded cause`. The slack (`HIT_SHORTFALL_TOKENS`,
`HIT_SHORTFALL_PERCENT` in `nanus_bundle::cache_audit`) is the layout working, not a miss. The
tail is the request's last content, and every provider here ends its entries on units before it.

The summary gives the requests, how many were verified, rebuilt or neither, the prompt and
cache-read totals and their share over the requests that reported both, and each class's
requests, prompt, read and unread tokens. Its verdict line puts the question in one line: `ours`
is `prefix_changed`, and `theirs` is every `provider_miss_*`, with its expired and unexplained
counts. `--json` writes the audit itself: `{session, requests, summary}`. Each request has `turn`,
`step`, `kind`, `model`, `prompt_tokens`, `cache_read` (`state`, and `tokens` when reported),
`idle_ms`, `lifetime_ms`, `revision`, `verification` (`basis`, and `retention` and `budget_hint` or
`reason`) and `attribution` (`class` and its fields). The command exits non-zero only when the
session cannot be read: an audit that finds misses has done its job. It writes nothing, takes no
claim, and reads the session as `nanus sessions show` does, so a session an agent is holding is
read as it stood on disk.

## Errors

Refusals carry one of the stable codes `unsupported_mode`, `policy_denied`, `stale_base`,
`invalid_fragment`, `protected_fragment`, `invalid_reference`, `candidate_too_large`,
`protected_floor_too_large`, `protocol_incompatible`, `storage_capacity`,
`checkpoint_not_committed`, `checkpoint_unknown`, `cursor_expired`, `source_unavailable`,
`source_corrupt`, `capture_partial`, `capture_unavailable`, `cancelled` and `mixed_mutation_batch`,
with bounded ids and counts and never source excerpts. The handoff and compaction surface adds
`invalid_compact` (a marker or summary that breaks an invariant, or a response that asks for a tool
or stopped before its own end: at the output ceiling, at a content filter, or for a finish reason
this build does not know), `compact_unavailable` (compaction asked of a managed, busy or
recorded session, of one with nothing after its marker, or with no session attached, and a draft
that was interrupted), `compacted_session` (managed context asked
of a compacted session), `handoff_unavailable` (a handoff asked of a legacy, busy or recorded
session or with none attached, an interrupted draft, a narrative or seed that breaks the text rule,
or a malformed seed or back-link) and `stale_draft` (a commit whose draft base moved, or whose draft
id is not the one held). Over the link a refusal's code travels in `Frame::Refused.code` beside a
sentence that never repeats it. A malformed tool argument is an ordinary bounded tool failure, and
so is a hide refused because it cannot pay for its cache rewrite: it has no code, and records no
decision. A failed context edit never invalidates an earlier result or retries a command.

## What is and is not verified

Verified by deterministic tests against the real runner, store, shell, link, interface and the
three adapter crates' encoders and decoders, including OpenAI's Responses wire, on macOS:

- legacy sessions send the same content, schemas, event trace and save path as before, with the
  elision notice in the tail and, on Responses, the system prompt as a leading developer message.
  Each adapter pins its ordinary body. The differences from the previous build are:
  - Anthropic: the `system` block form and the breakpoints the stock runner opts into;
  - Responses: the developer system message and, on the API plan, its breakpoint;
  - every wire: the placement of the elision tail.

  The runner compares a legacy run through both entry points;
- the working data's anchor: where its text last changed, before the reply that changed it, after
  a user message, deferred while nothing follows, before the next kept message when its reply is
  hidden, unmoved by a fit or a phase change, identical after a reload, and a staged candidate
  placed where its revision will be;
- fragment derivation, protection, compilation, hard fitting, proposal staging and revalidation,
  the reset barrier and the boundary schema (a test checks every payload against
  `context-management.schema.json`);
- the step transaction — intent before HTTP, frozen dispatch, settled checkpoints, refused and
  uncertain commits and their reconciliation, recovery of an open turn without rerunning anything;
- mixed-batch refusal, host-policy denial with no bypass, pre-parse argument limits including a
  late name, admission's original and effective views, and the step budget charging management;
- recall's bounds, cursors, encodings and refusal to substitute; shell capture past the preview
  through the real shell and store, verified at checkpoint and found by recall;
- checkpoint identity, bounds and atomicity in the store, the archive's quotas, chunk verification
  and garbage collection, and deletion's retirement against a stale writer;
- frontier-aware attachment racing checkpoints, protocol-version refusal, and a managed turn over
  the real link and store;
- handoff drafts writing only their attempt records, with `kind: handoff` and the refusal, cancelled
  and prepare-time outcomes; the seed's position, its digest, its bounds and header on write and
  read, and its rendering as a leading system message on every request, the first included; recovery
  of a dangling draft intent on its own; the back-link chain's ordering; and the commit's refusals,
  its name and back-link outcomes (a failed back-link included) over the real store and link;
- compaction's cut rule and marker invariants on write and on read, its prompt fold, its draft,
  preview and commit over the real store, an interrupted draft over the link, a session managed once
  compacted through its checkpoint and then taking a turn, and that a compacted session cannot
  enable managed context, from `nanus run`, the link and the interface;
- each adapter's fixtures for a leading compaction summary in a legacy request and a leading seed in
  a managed one;
- the Responses managed body on the API and subscription plans, sent through the real adapter and
  runner to a local listener. The tests cover the order of the developer system parts, plain
  history with no replay and no `include`, `max_output_tokens` present and equal to the
  reservation on the API plan and absent on the subscription plan, images and image results, exact bytes and the same digest
  after a reload, argument limits including a name that arrives only at `output_item.done`, and a
  following reservation across a model switch;
- a following reservation's arithmetic, its record, and body version 6: the field's serde rules, a
  present `false` refused, the header and its refusal below version 6 on read, and a configured
  budget bounding the reservation a host's enable records;
- the three-part layout. On every adapter and wire:
  - three consecutive steps of a managed turn encode with a stable prefix;
  - a goal set before the first prompt appears at the end of the first request, which stays a
    prefix of the second;
  - a goal a model creates mid-session leaves the previous request a prefix, which the head
    layout failed, and the steps after it stay stable;
  - a note change rewrites only from the earlier copy: the previous request without it is a prefix;
  - the working data, named by index, is refused when last, between a call and its result, first,
    or naming another message, and a reply that opens with its label is sent as a reply;
  - a fit leaves the head unchanged when it changes no notes;
  - the tail is always the last content and is never recorded;
  - a message encodes identically whether or not it is the newest;
- Anthropic breakpoint placement, order and TTLs on managed and ordinary bodies, none without
  opt-in;
- signed replay under both fingerprint rules, and a legacy reply digest recorded by the previous
  build still matching;
- the OpenAI trailing developer tail, the Responses developer system message, both explicit
  breakpoints, and the session's `prompt_cache_key` on both plans at OpenAI's endpoints and on no
  other path; the same key as the `session-id` header on the subscription's Responses path from both
  entry points, exactly when the body carries it, and on no other path, stateless replay included,
  over a local listener;
- the legacy fitter: its elision notice is costed and carried as the tail, never as a message, on
  every wire, and the fitter's choice of turns is the same as before for the same budget;
- the cache read in an attempt's usage. On every adapter's decoder, a reported `0` is a report and
  an absent or null counter is not. The attempt record writes them as `0` and null under
  `nanus.usage.v2`, and reads them back as such. A `nanus.usage.v1` record keeps its totals and is
  never read as a reported zero. The recorded usage shape of an assistant message is byte-identical
  either way;
- the cache audit (`nanus-bundle/tests/cache_audit.rs`, the stock routes' tests in
  `nanus-bundle/src/compose/audit.rs`, and `nanus-cli/tests/cache_audit_cli.rs`). Sessions recorded
  by the real runner and saved through the real store are prepared again to their digests:
  - a stable three-step turn is a hit at every step after the first;
  - an accepted hide parts inside the hidden fragment's first message, naming the revision;
  - a goal that appears extends the prefix, and one whose objective changes moves the working
    data;
  - a reported zero after more than the stated lifetime is an expiry, and at exactly the lifetime
    is unexplained;
  - a reported zero and an unreported read are recorded and attributed apart;
  - a runner configured otherwise, or a tampered digest, is unverified, and so is the request after
    the tampered one;
  - a legacy session's requests are rebuilt and labelled, and enabling managed context is the
    first managed request's cause;
  - the JSON form round-trips.

  Through each stock adapter, with no key, a recorded turn verifies: `DeepSeek`, Inception, z.ai
  and Anthropic through the stock runner with the reply scripted, and `OpenAI`'s Responses wire
  through the real binary against a local listener. The binary's run is unverified when audited
  against another endpoint. Each adapter's canonical encoding is its body without tail, markers or
  key, three steps' encodings extend one another, and an edited history parts past the head;
- the working target. The domain tests check its clamp to the allowance and its default. They also
  check the tail's `working_target` and pressure against it, and the hysteresis against the target
  (75 % to fire, below 60 % to re-arm, four steps apart) where the same estimates against a
  922,000-token allowance would never fire. Through the real runner:
  - a turn over the target and far under the allowance carries the hint once and hides nothing;
  - one under the target carries none;
  - the default nudges a 995,904-token allowance at about 160,000 estimated tokens and not at
    100,000;
  - a small window's requests are byte-identical with and without a target above its allowance;
  - a target far under a small allowance leaves every fit and every request's conversation as it
    was;
- fitting a lapsed cache. The domain tests check `fit_to` toward a bound: oldest first to 60 % of
  it, nothing at or under it, a floor over it fitted as far as it goes and never refused, nothing
  eligible or no room for an id leaving the request alone, and the allowance still refusing a floor
  over it. They also check `last_request_ms` against a clock set back. Anthropic's adapter states
  its TTLs at its own endpoint and nothing at a proxy. Through the real runner, with a scripted
  model and a clock the test moves (`nanus-bundle/tests/managed_cold_fit.rs`):
  - a resume an hour and a millisecond later hides the oldest eligible fragments to under 60 % of
    the target. It records one automatic revision before the intent of the request built from it,
    lists it in the tail, keeps every user message, and fits nothing more on the step after;
  - the same resume after exactly an hour, with no gap, or with the switch off sends identical
    requests and records no revision;
  - a cold resume under the target changes nothing;
  - a resume of the session read back from its JSONL fits exactly as the one held in memory, and
    sends the same requests;
  - a stated lifetime's boundary, to the millisecond, under `Short` and `Long`, and an unstated one,
    or no retention, taken as an hour;
  - a protected floor over the target hides every eligible fragment and is sent;
  - a session enabled after legacy turns is not fitted on its first managed request, and is on its
    next cold start;
  - over the allowance, a warm resume hard-fits identically with the switch on or off, and a cold
    one hides more;
- a hide that pays for itself. The domain tests check the rule at its boundary (20,000 hidden ahead
  of 200,000 re-read is refused, 40,000 passes), a candidate that removes nothing, the waivers, the
  earliest changed fragment, and the inspect payload against the schema. Through the real runner,
  with a scripted model whose estimate is its body's size (`nanus-bundle/tests/managed_hide_break_even.rs`):
  - a small early hide ahead of thousands of tokens is refused with its numbers. Nothing is staged
    or decided, the revision stays 0, and the next request begins with every message of the one
    before it and hides nothing;
  - the same hide is staged and accepted under pressure, once the cache has lapsed (with cold
    fitting on or off, and refused at exactly the lifetime), and with the rule off;
  - a hide of the whole resolved stretch, and a hide of the latest eligible fragment, are staged;
  - a restore of the earliest fragment and a note change alone are staged, and a note does not
    carry a small hide with it;
  - a mixed batch is still refused whole with `mixed_mutation_batch`, and a stale base with
    `stale_base`, rather than with the rule's sentence;
  - inspect states the rule, its pressure waiver, and nothing when it is off;
- live, on 2026-10-28, on the `subscription` plan with `gpt-5.6-sol`: a Responses body with a
  developer system message and no `instructions` is accepted and answers as the system prompt
  directs, and three managed steps with a trailing developer tail after tool output are accepted;
- live, on 2026-11-10, with `deepseek-flash` and `mercury-3`: the adapters' managed encoding,
  with no working-data message, is accepted with the tail appended after a plain user message and
  after tool results, and so are a trailing `system` and a trailing `user` tail. No placement
  reads more from cache than the appended one (the table under
  [Request layout and provider caches](#request-layout-and-provider-caches)). A test without
  network checks that the probe's appended arm is the bytes each adapter sends;
- live, on 2026-11-10, anchored working data (`*_anchored_working_data*` in
  `nanus-bundle/tests/live_cache.rs`). Each case sends three managed requests: one after two tool
  results; then, after an answer and a host's `/goal`, one whose working data follows the tool
  results and precedes that answer and a user message; then one after another tool result. All
  three providers accepted every request, and each model named the goal it was only given there.
  Prompt and cache-read tokens per request:

  | Provider and model | Request 1 | Request 2 | Request 3 |
  |---|---|---|---|
  | `DeepSeek`, `deepseek-flash` | 7,694 / 7,040 | 7,770 / 7,424 | 8,012 / 7,424 |
  | `DeepSeek`, the same with no goal (the control) | 7,694 / 7,552 | 7,718 / 7,424 | 7,960 / 7,424 |
  | Inception, `mercury-3` | 7,511 / 1 | 7,621 / 7,207 | 7,815 / 7,167 |
  | `OpenAI` `subscription`, `gpt-5.6-sol` | 7,270 / 0 | 7,350 / 0 | 7,504 / 7,168 |

  `DeepSeek`'s request 2 read request 1 to its last whole 128-token unit before the tail, as the
  control did. Its first request read a system prompt an earlier probe had written. Inception read
  more than 90 % of each previous request. The subscription read nothing at request 2, as it has
  irregularly before (see below). A second `DeepSeek` run of the same bodies read more, because
  the first run's entries were warm, and its model answered that the goal was in generated data it
  would not treat as an instruction.
- live, on 2026-11-10, with `deepseek-flash` and tools offered: the generated message without
  `reasoning_content` is refused with a 400 (thinking mode requires one on every earlier assistant
  message), with an empty `reasoning_content` it is accepted, and the request without it is
  accepted (`deepseek_requires_reasoning_content_on_the_working_data`). So the adapter sends the
  message `ChatRequest::working_data` names with an empty `reasoning_content`. The head layout sent
  none, so every `DeepSeek` managed request that carried working data was refused.

Not verified, and not claimed:

- **Cache hit rates are not measured by the gates.** The `#[ignore]`d live cases in
  `nanus-bundle/tests/live_cache.rs` check them:
  - that each provider serves a managed step's prefix from cache at the stated thresholds;
  - that OpenAI accepts a trailing developer message after tool results, and a request with a
    developer system message and no `instructions`, on both plans and wires;
  - per Anthropic model, whether signed replay is accepted with an earlier step's tail removed.

  They need credentials, and a pass is evidence for that day and model only. Of these cases, only
  the subscription's, Inception's read and the DeepSeek and Inception tail-placement probes have
  been run. z.ai has been sent nothing, so where its tail goes rests on the other two chat vendors
  and on no measurement of its own.

  Before the `session-id` header, its cache-read case failed on its one run, and of three more
  runs with the session's key in the body, one read the previous step and two read nothing at
  step 2. Recorded sessions with `gpt-6.1-sol` showed the same: 87 of a 133-step session's steps
  read nothing, and steps that did read often read an entry several steps old.

  On 2026-11-10, with the header, the routing probe's numbers are in the table under
  [Request layout and provider caches](#request-layout-and-provider-caches).
  `openai_subscription_reads_each_step_through_the_adapter` read steps 1 and 2 and then nothing at
  step 3. The managed case on `gpt-5.6-sol` read the first step at step 2, and read that entry
  again at step 3 rather than the second step's, so it failed its floor.

  So the header is what routes a session's requests to its cache, and nanus sends it. A step
  still misses outright about one time in ten, and nothing here shows why. The rate is measured
  on prompts of about eight thousand tokens, in turns of five steps or fewer. It is not measured on
  long sessions, across a pause between turns, or in a recorded session since the change. No claim
  is made about the subscription's hit rate beyond these runs.

- **A cache miss is attributed offline, and only where its request verifies.** No record says
  whether a request's canonical prefix had changed, and none is added. `nanus sessions cache`
  prepares each recorded request again and attributes a miss only between two requests whose
  bodies reproduce their recorded digests ([the audit](#auditing-a-sessions-cache-reads)). A
  request recorded by an earlier build, or under a configuration changed since, does not verify
  and is not attributed. Every session recorded before this build's managed tail is such a
  session, and none of those on the development machine verified. Legacy requests are rebuilt and
  labelled, never proven. What a provider's cache did with a stable prefix is the provider's, and
  an expiry is inferred from the lifetime the adapter states or an hour. Which counters each
  provider actually sends on a total miss rests on the decoders' fixtures. Only `DeepSeek`'s
  recorded stream shows a reported `prompt_cache_hit_tokens: 0`.
- **No live provider has been sent a maintenance request.** A handoff or compaction draft is a model
  call built and read the way a managed turn's is. The tests show the request is built and its
  response is read and refused correctly; they do not show that a provider's summary is good, or
  that its cost is what the usage record says.
- **The subscription reservation is not enforced by the provider.** The tests show the reservation
  is charged and that the body omits it. The window the subscription is fitted to is the model's
  declared window, by decision, and has not been measured against the backend.
- **Most of the provider matrix has not been sent a managed request live.** `DeepSeek`, Inception
  and the subscription plan accepted anchored working data (above). The `OpenAI` API plan on
  either wire, z.ai and Anthropic have not been sent it; they rest on wire and reload fixtures. In
  particular nothing proves that the Messages API accepts the generated assistant turn beside an
  original one, which its documentation says it combines into one turn, or that z.ai accepts a
  generated turn without `reasoning_content`. A `DeepSeek` request whose history holds another
  provider's assistant turn with no reasoning would be refused the same way the working data was;
  that is not handled here.
- **The working target's number is arithmetic, not a measured optimum.** It is derived from the
  recorded sessions above. No test shows that a model acts on the hint, or what a session acting on
  it costs.
- **That a lapsed cache is in fact cold is the runner's inference, not a measurement.** It rests on
  Anthropic's documented TTLs and, everywhere else, on an hour being long enough. No live run has
  checked a provider's cache across an idle gap. No recorded session has been replayed to show what
  a cold fit saves.
- **The hide rule's price ratio is a documented figure, not a measured one.** A cache read at a
  tenth of the input price is the providers' published pricing, and the 50-step horizon is a
  judgement of how long a long turn runs. No recorded session has been replayed to show what the
  rule saves or costs, and nothing shows that a live model plans its proposals around the rule
  stated in inspect rather than learning it by refusal. The estimates the rule compares are the
  adapter's, not the provider's tokens, and the suffix is measured once, at the proposal, so a
  session that ends a few steps later never repays a hide the rule accepted under pressure.
- **No quality or cost evaluation has been run.** The held-out exact-retention and coding-task
  suite (acceptance case T34) needs paid, repeated live runs and has not been authorised, so there
  is no claim that managed context improves anything, and the default stays legacy.
- **A final short write is now seen, but not by a test.** Session, checkpoint and archive writes
  flush before they sync, so an error on the last chunk refuses the commit instead of
  acknowledging a truncated file; the review reproduced the earlier failure with a file-size
  limit, and the fix has no automated regression test, because inducing a short write needs a
  process-wide resource limit.
- **Durability is process-crash only.** Power-loss durability needs parent-directory
  synchronization (and `F_FULLFSYNC` on macOS) and is not claimed.
- **Native Windows** was checked by cross-target lint of the local and store adapters, not run.
- **Child-session handoff**, which the contract specifies only for a future subagent feature, is
  not implemented.
