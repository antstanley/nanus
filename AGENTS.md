# AGENTS.md

Guidance for agents working in this repository. Read this before making changes;
the short version is that this codebase enforces its conventions with the
compiler, so most habits from other Rust projects will fail the build here.

## What this is

`nanus` is a coding-agent harness in safe Rust: a headless CLI and an interactive
TUI over a Rust implementation of the [Cordis](https://github.com/cordiverse/cordis)
meta-framework. The clock, the filesystem, the shell, the session log, the model
adapter, and the tool registry are plugins mounted on a shared kernel context, and the
agent loop is built over the handles they publish. The loop itself is *not* a plugin:
`compose` hands it to the caller rather than registering it, so replacing it means
editing `crates/nanus-bundle/src/compose.rs`.

The front door for humans is [`README.md`](README.md). The docs in
[`docs/`](docs/README.md) explain *why* things are the way they are, and agents
should read the relevant page before changing a subsystem:

| Page | Read it when |
|---|---|
| [`docs/architecture.md`](docs/architecture.md) | Touching crate boundaries or the plugin/kernel model. |
| [`docs/design.md`](docs/design.md) | Changing a deliberate design decision (toolset size, approval, budget). |
| [`docs/testing.md`](docs/testing.md) | Adding tests or wondering what "verified" means here. |
| [`docs/benchmarks.md`](docs/benchmarks.md) | Changing a hot path, or claiming something got faster or leaner. |
| [`docs/status.md`](docs/status.md) | Depending on something; includes known limits. |
| [`docs/features.md`](docs/features.md) | Checking whether a capability exists before relying on it. |
| [`docs/host-tools.md`](docs/host-tools.md) | Writing a tool for an application that embeds `nanus-bundle`. |
| [`docs/roadmap.md`](docs/roadmap.md) | Picking up planned work, or checking whether something is intended. |
| [`docs/style.md`](docs/style.md) | Writing any Rust. |
| [`docs/tui.md`](docs/tui.md) | Changing the interface, or the link between it and the core. |
| [`docs/service.md`](docs/service.md) | Changing how an agent is started, detached, or stopped. |
| [`docs/sessions.md`](docs/sessions.md) | Changing what a session is, how it is named, or who holds it. |
| [`SAFETY.md`](SAFETY.md) | Anything that reads files, runs programs, or handles secrets. |

There is also [`cordis-mechanisms-report.md`](cordis-mechanisms-report.md), a long
reference on the framework the kernel implements. It is background, not
instructions.

## Repository layout

Seventeen crates in a Cargo workspace. Dependencies point **inward**; this is enforced
by the manifests, not by review. `nanus-domain` has no `tokio`, no `reqwest`, and
no filesystem, so agent decisions can be tested without a network.

```
nanus-cli ──▶ nanus-link ◀── nanus-tui
    │                           │
    └─────▶ nanus-bundle ─▶ adapters (deepseek, openai, anthropic, secret,
                    │                 local, store, config)
                    │               │
                    ▼               ▼
              nanus-ports ◀──── nanus-kernel
                    │
                    ▼
              nanus-domain  (pure: no tokio, no HTTP, no I/O)
```

The arrow between `nanus-cli` and `nanus-tui` is a **socket**, not a call, and it is
the one place in this repository where a dependency is deliberately absent: the core
does not link the interface, and `nanus-tui` does not link the agent loop. See
`docs/architecture.md` for why, and `docs/tui.md#the-link` for the protocol.

| Crate | Owns |
|---|---|
| `crates/nanus-kernel` | The Cordis framework: revertible effects, reactive coeffects, service registry, typed events, plugin lifecycle. Depends only on `tokio`; documented as a standalone library. |
| `crates/nanus-domain` | Messages, the tool contract, the append-only session log, prompt assembly, approval policy, the turn machine. Pure. |
| `crates/nanus-ports` | The boundary: port traits (`LlmPort`, `FsPort`, `ShellPort`, `StorePort`, `ClockPort`) and the service keys that let provider and consumer meet without sharing a value. No I/O. |
| `crates/nanus-http3` | Native HTTP/3 over QUIC (`quinn` + `h3` + `rustls`) streaming client and same-origin `Alt-Svc` cache shared by the three HTTP model adapters. |
| `crates/nanus-adapter-deepseek` | Request encoding, SSE decoding, streaming, tool-call reassembly. |
| `crates/nanus-adapter-openai` | OpenAI-compatible transport for OpenAI, z.ai and Inception Labs, with vendor tables and exact endpoint/model admission modules; API evidence does not qualify Coding Plan or gateways. |
| `crates/nanus-adapter-anthropic` | The Messages API: a top-level system field, tool results as user turns, event-typed streaming. |
| `crates/nanus-adapter-secret` | The credential stores: a chain of `SecretBackend`s — the macOS keychain, a `0600` file, the environment — behind `SecretPort`. |
| `crates/nanus-adapter-local` | Rooted filesystem, process-group shell, clamping clock. |
| `crates/nanus-adapter-store` | Atomic JSONL session persistence with time-ordered ids. |
| `crates/nanus-adapter-config` | TOML configuration with a real migration chain. |
| `crates/nanus-tool-video` | The optional `read_video` tool: FFprobe/FFmpeg sampling, and delivery as images or as a same-provider vision model's text. Depends on the domain and ports only; `nanus-bundle` installs it when `read_video = true`. |
| `crates/nanus-bundle` | The toolset, the agent loop, and the **only** place that names concrete adapters. |
| `crates/nanus-link` | The local link: the frame vocabulary, the platform-selected local client, and (behind the `server` feature) the half that serves an agent. This is the only thing the core and the interface share. |
| `crates/nanus-sys-windows` | Narrow safe SID lookup, Job Object ownership, and detached spawning with isolated standard handles. Empty on Unix; no Rust `unsafe` or raw handles are exposed. |
| `crates/nanus-cli` | The `nanus` binary: `run`, `service`, `config`, `sessions`, and the shell-scoped agent behind `tui`. **It does not depend on `nanus-tui`.** |
| `crates/nanus-tui` | The interface, as its own binary (`nanus-tui`) plus a library: view, input buffer, replay, and the event loop. It depends on the link client, the session store, and the configuration file it reads its own display preferences from — and on no toolset, provider adapter, or agent loop. |
| `crates/nanus-bench` | Criterion benchmarks, unpublished: wall time, heap allocations, and bytes allocated on the hot paths. A leaf that depends on what it measures and that nothing depends on; it installs an instrumented global allocator, so it must stay out of every shipped binary. |

## Toolchain and setup

- Stable Rust, pinned in [`rust-toolchain.toml`](rust-toolchain.toml) (1.98),
  with `rustfmt` and `clippy` components.
- Tests are run with [`cargo-nextest`](https://nexte.st). Install it before
  running the suite.
- No `DEEPSEEK_API_KEY` is needed to build, test, lint, or read recorded
  sessions. It is only needed to actually call the model (`nanus run`, live
  `nanus tui`).

## Commands

`default-members` is `nanus-kernel` **only**, so a bare `cargo build` or
`cargo test` does not cover the workspace. Always pass `--workspace` (or `-p
<crate>`) when you mean the whole project.

```sh
# The five quality gates. All must pass and all are expected to be clean.
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features
cargo nextest run --workspace --all-features
cargo test --workspace --doc

# The interface's view layer without its runtime half: no tokio, no link, no store.
# It is a supported configuration rather than a curiosity — it is how the rendering is
# worked on without an agent anywhere near it — so it has to build, lint, and test
# cleanly too, and it is the only thing that catches a view-layer module reaching for a
# runtime-only crate.
cargo clippy -p nanus-tui --no-default-features --all-targets
cargo test -p nanus-tui --no-default-features

# Minimal runner/tool library and standalone downstream host (also native Windows CI).
cargo clippy -p nanus-bundle --no-default-features --all-targets
cargo nextest run -p nanus-bundle --no-default-features
cargo test -p nanus-bundle --no-default-features --doc
cargo test --manifest-path examples/embedded/Cargo.toml --locked
cargo test --manifest-path examples/embedded/Cargo.toml --locked --features providers

# Build both binaries: the core (`nanus`) and the interface (`nanus-tui`).
# `--workspace` is required: `default-members` is the kernel alone, so a bare
# `cargo build --release` produces neither program.
cargo build --release --workspace

# Run a subset while iterating.
cargo nextest run -p nanus-bundle
cargo nextest run -p nanus-bundle end_to_end
```

Benchmarks are not a gate, but a change to a hot path should be measured against a baseline
rather than argued. See [`docs/benchmarks.md`](docs/benchmarks.md):

```sh
cargo bench -p nanus-bench -- --save-baseline before   # on the parent revision
cargo bench -p nanus-bench -- --baseline before        # on the change
scripts/bench-baseline.py before                       # the saved baseline as a table
```

Use the `ci` nextest profile (defined in [`.config/nextest.toml`](.config/nextest.toml))
for retry-and-fail-fast behaviour: `cargo nextest run --profile ci --workspace`.

The current baseline is 1382 tests (plus 14 `#[ignore]`d live ones), 11 doctests, 0 clippy
warnings. If you change that number, note that a few prose files quote it (the README
badge/transcript and `docs/testing.md`); agents should not chase those numbers unless asked.
`a_configuration_without_a_key_still_composes_unconfigured` expects a machine with no provider
credential stored, so it fails on one that has them: that is the environment, not a regression.

### Blaze, when it is installed

[Blaze](https://github.com/indexable-inc/blaze) is a daemon that keeps the workspace compiled
and takes cargo's commands and flags. When `command -v blaze` finds it, use it for the inner
loop and fall back to cargo for whatever it refuses. It is optional: nothing here requires it,
and nothing should be written that only works under it.

```sh
blaze check --workspace --all-targets   # the fast answer to "does it still compile"
blaze test -p nanus-kernel              # where it can build the crate; else cargo nextest
blaze status                            # what the daemon holds, and what fell back
```

What it does not replace, and why:

- **It is not a gate.** Blaze builds with its own pinned nightly and ignores
  `rust-toolchain.toml`, so a clean Blaze run says nothing about Rust 1.98. The gates above
  are run with cargo, as written, before a change is done.
- **`blaze clippy` is not clippy.** It runs a few dozen of clippy's lints ported onto its own
  analysis, and a lint it has not ported is silently not run; this workspace enables `all`,
  `pedantic`, `nursery` and `cargo`. Use `cargo clippy` for anything that counts.
- **It has no nextest** and no `bench`; those stay cargo's.
- **It cannot build most of the workspace's tests or binaries yet.** Blaze refuses to build a
  program that reaches a function it cannot compile, rather than handing it to rustc, and on
  Apple silicon `zune_jpeg`'s NEON colour conversion (reached through image decoding) is one —
  so `blaze build` of `nanus`/`nanus-tui` and `blaze test` of `nanus-domain` and everything
  above it fail with "reaches functions blaze could not compile". That is Blaze's limit, not a
  defect in the change: run the same command with cargo. `blaze check` is unaffected.

## Running the binary

```sh
export DEEPSEEK_API_KEY=...
cargo run -p nanus-cli -- run "Summarise this repository."
cargo run -p nanus-cli -- --verbose run "Find the TODO comments."
cargo run -p nanus-cli -- config       # no key needed
cargo run -p nanus-cli -- sessions     # no key needed
cargo run -p nanus-cli -- tui          # needs a terminal; runs the interface binary
cargo run -p nanus-cli -- service start --foreground   # serves until Ctrl-C
```

`nanus tui` runs `nanus-tui` **from beside the core binary** — under `cargo run`
that is `target/debug/nanus-tui`, which is why a workspace build is enough to try
it. `NANUS_TUI` overrides the path. It is never looked up on `PATH`.

Contract to preserve:

- **stdout is the answer and nothing else.** Reasoning and tool activity go to
  stderr.
- **Exit code is meaningful:** `0` only for a completed turn, a clean interface
  exit, or a service that started; a failed run, an exhausted step budget, a turn cut
  off at the model's token ceiling, a response a content filter stopped or that ended for a
  reason this build does not know, or a `service status` with nothing listening is non-zero.
- A bare `nanus` starts the interface when there is a terminal and prints usage when
  there is not. It never panics on a missing terminal.
- **A `Done` frame means the session is already on disk.** The link server records
  before it answers, exactly as `nanus run` persists before it prints. Do not
  reorder those two.

## Configuration and environment

- Config file: `<platform config dir>/nanus/config.toml` (flat top-level TOML keys plus optional `[providers.<name>]` tables for named `openai-chat-completions` instances, every field defaulted, `config_version` for migrations).
- `NANUS_CONFIG` — override the config file path.
- `tui_detail` — how much of a tool call and a thinking segment the interface draws:
  `compact` (the default) is one line each, `full` is the whole argument block and the whole
  reasoning segment. The interface reads it itself, from the same file the core reads, so
  the setting reaches every way the interface is started. See `docs/tui.md`.
- `tui_theme` / `tui_mouse` — the interface's palette (`terminal`, the default, `light`, `dark`,
  `high_contrast`) and whether it captures the mouse (`true` by default; `false` keeps the
  terminal's own selection and never asks for the mouse at all). Read by the interface itself,
  like `tui_detail`; `NO_COLOR` is applied on top of whichever palette was chosen. See `docs/tui.md`.
- `approved_tools` — tool names the approval gate grants in every session, as if each had already
  answered "always" for them. Empty by default. Checked once the agent has started (after
  `read_video` and host tools), and a name no tool has stops the start. A client adds to the set
  live with an `agent`-scoped `approve`, and every client is sent `ApprovedToolsChanged`; the agent
  never writes the configuration. See `docs/design.md`.
- `read_video` / `ffmpeg_dir` — whether the agent offers the optional `read_video` tool, and where
  `ffmpeg` and `ffprobe` live when they are not on `PATH`. Off by default. See `docs/features.md`.
- `http_version` — outbound HTTP transport policy (`auto`, the default, `http3`, or `http3_only`),
  configurable top-level or per `[providers.<name>]` instance. `auto` uses HTTP/1.1 or HTTP/2 and
  upgrades same-origin `https://` endpoints on `Alt-Svc: h3` with pre-dispatch fallback; `http3`
  prefers HTTP/3 immediately with pre-dispatch fallback; `http3_only` requires HTTP/3 over
  `https://` exclusively. `nanus config` prints the resolved policy. QUIC bypasses a proxy, so
  `auto` ignores an advertisement while `HTTPS_PROXY`/`ALL_PROXY` is set or when the response did
  not come from the origin's own port (`Http3Client::observe_alt_svc`); adapters record
  `Alt-Svc` through that door, never through the cache directly. See `docs/features.md`.
- `markdown` / `mermaid` — whether the interface renders the model's answers as markdown
  and draws `mermaid` fences as text diagrams. Both default to `true`. Only the model's
  *answer* is ever parsed: reasoning and tool output are drawn verbatim, so a diff cannot
  become a bulleted list. The renderer does no I/O — an image is a placeholder and a URL is
  never fetched — and `docs/tui.md` is the whole of it.
- `<PROVIDER>_API_KEY` (`DEEPSEEK_API_KEY`, `ZAI_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `INCEPTION_API_KEY`, or `<NAME>_API_KEY` for a configured `[providers.<name>]` instance) — provider credentials, and the *last* store in the chain (optional for `openai-chat-completions` custom instances). A key is normally stored with `nanus auth set <provider>` (the macOS keychain, then a `0600` file under `<nanus home>/secrets/`). It is **never** stored in `NanusConfig`, serialised, or rendered by `Debug`.
- `NANUS_HOME` — override the session-store home. Sessions live under
  `$NANUS_HOME/sessions/` (default: the platform config dir).
- `home` / `credential_service` — the configuration's own nanus home and keychain service name,
  for an embedding host that keeps its state apart from the terminal's. `home` beats `NANUS_HOME`,
  which beats the platform default; it must be absolute (a relative or empty one is refused), and
  everything under a home follows it: sessions, retired ids and trash, the archive, file-backed
  secrets, the default `selection.toml`, and a service's run directory and log.
  `compose::store_home(config)` is the one answer, and `open_store`, `open_secrets`, the CLI and
  `nanus-tui` all ask it; `nanus tui` hands a `--config` on to the interface as `NANUS_CONFIG`.
  `credential_service` (default `nanus`; lowercase letters, digits, `-`, `_`, `.`, else refused)
  is the service name both the keychain and the file store file under — `nanus` in
  `<home>/secrets/`, any other in `<home>/service-secrets/<service>/` — so a key stored under
  one name is never read under another; `Secrets::new_in(home, service)` builds the chain
  compose uses. `nanus config` prints both.
  See `docs/features.md#a-home-of-its-own`.
- `<nanus home>/selection.toml` — the provider, plan, model, and effort an interface last
  *changed*, written by the agent when a client switches and applied as the default at the
  next start. It is never written on a start, so editing the configuration is not overridden
  by merely opening the interface; deleting it returns the configuration to being the whole
  answer. `selection_file` moves it (a relative path is inside the nanus home) and
  `remember_selection = false` turns it off: nothing is read or written. Both halves ask
  `LastSelection::location` — `compose` for the read, and the link server through
  `ProviderSwitch::selection_file` for the write — so the write never depends on
  `StorePort::home()`. `nanus config` prints the file a run would use. See `docs/features.md`.
- `nanus run --context-mode legacy|managed`, `--context-output-reserve <tokens>`,
  `--capture-shell-evidence` — a session's context policy, recorded in the session before the turn
  that uses it. Absent flags keep a resumed session's policy; a new session is legacy, and capture
  never turns managed mode on by itself. See `docs/context-management.md`.
- `context_working_target` / `context_cold_fit` / `context_hide_break_even` — what a managed
  session's prompt costs on the provider's prefix cache. None is recorded in a session, none reaches
  a legacy one, and `nanus config` prints all three.
  - `context_working_target` (default 200,000 estimated tokens, clamped to the hard allowance; zero
    is refused) is the size a managed session is nudged toward: the tail's pressure and budget hint
    are measured against it. It is soft. Hard fitting and refusal still answer only to the
    allowance.
  - `context_cold_fit` (default `true`) fits a session over that target down toward it before a
    request sent after the provider's cache has lapsed, when the rewrite costs nothing. The fit is
    an ordinary automatic revision.
  - `context_hide_break_even` (default `true`) refuses, at propose time, a model's hide that removes
    less than a fifth of what it forces the provider to re-read, unless the session is under
    pressure or its cache has lapsed.

  See `docs/context-management.md` and `docs/features.md`.
- `NO_COLOR` — when set to anything non-empty, the interface renders with no colour at all
  (keeping bold and italic) rather than letting the backend drop the colours: the command
  that would have carried a colour to a cell collapses into a reset when colour is
  suppressed, and it takes the caret's reversal with it. See `docs/tui.md`.

## Conventions you must follow

This project follows [Tiger Style](https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/TIGER_STYLE.md),
and the important rules are enforced by clippy with `-D warnings`, so violating
them fails the build:

- **`unsafe` is forbidden** in every crate and at the workspace level. There is
  none in the repository and there must never be. Where a syscall-like operation
  is needed (process-group signalling), use safe crates such as `nix`.
- **No `panic!`, `unwrap`, `expect`, `todo!`, `unimplemented!`, or `dbg!` in
  production code.** These are denied by clippy. In tests they are allowed by
  [`clippy.toml`](clippy.toml), because a panic is the assertion mechanism.
- **`assert!` is the sanctioned way to state an invariant.** Assertions stay in
  release builds. Assert preconditions and postconditions, and where a state
  changes, assert on both sides.
- **Arithmetic must be explicit about overflow** — use `checked_*` / `saturating_*`.
  `arithmetic_side_effects` and `integer_division` are denied.
- **Limits:** 70 lines per function, 100 columns per line. `too_many_lines` and
  `cognitive_complexity` warn.
- **No printing from libraries.** `print_stdout` / `print_stderr` are denied
  outside `nanus-cli`, which is the binary and owns its output contract.
- **Errors are `Result`**, one error `enum` per crate, with `From` impls
  translating vendor errors at the boundary. A `reqwest::Error` never reaches the
  domain.
- **`missing_docs` warns.** Every public item needs a doc comment; `# Errors`
  sections are conventional on fallible functions.
- Clippy runs `all`, `pedantic`, `nursery`, and `cargo` groups at warn level, so
  write idiomatic code and prefer the suggested forms.

When a lint cannot be satisfied, the house style is to `allow` it *by name, at
the narrowest site, with a comment saying why* — see the crate-level allows in
`nanus-kernel` and `nanus-bundle` for the pattern.

## Testing conventions

- Tests live in `#[cfg(test)] mod tests` for unit tests, and in each crate's
  `tests/` directory for integration tests.
- **Name tests for the behaviour, not the function** (e.g.
  `a_workspace_that_is_not_a_directory_is_refused`).
- **Test both directions.** Every claim should have the case that works *and* the
  case that fails. A happy-path-only test is treated as incomplete. The suite
  carries deliberate negative cases (path escaping the workspace, an ambiguous
  edit, non-UTF-8 reads, duplicate plugin ids, truncated session tails).
- The two tests that matter most, and the models to imitate when adding an
  end-to-end test:
  - `crates/nanus-bundle/tests/end_to_end.rs` — scripts a model against the real
    tools over a temp workspace and asserts the file on disk changed (not just
    that a tool was called).
  - `crates/nanus-bundle/tests/live_wire.rs` — runs the real DeepSeek adapter
    against a local TCP server replaying real SSE frames.
- [`crates/nanus-bundle/src/tests_support.rs`](crates/nanus-bundle/src/tests_support.rs)
  holds shared test doubles (`UnusedFs`, `UnusedShell`). Prefer extending those
  over inventing new stubs.
- Doctests are part of the gates: `cargo test --workspace --doc` must pass. Public
  API docs often carry runnable examples; keep them compiling.

## Critical gotcha: async/sync composition staging

The kernel drives plugin hooks with its own `block_on`, and **`block_on` panics
when called from inside a runtime** ("cannot start a runtime from within a
runtime"). Composition is therefore split in two phases, and the split is encoded
in types:

1. `compose(&config).await` — builds adapters (opens the store, etc.). Must run
   *inside* the runtime.
2. `Pending::start()` — mounts the kernel. Must run *outside* the runtime,
   synchronously.

This is why `nanus-cli` has `prepare()` (async) and `finish()` (sync), and why
`main` calls `block_on(cli::prepare()).and_then(cli::finish)`. If you add code
that mounts a kernel or calls `block_on`, keep it in the synchronous half.

The second staging rule is about *local* tasks. Serving an agent — to an interface
over the link, or as a service — spawns `!Send` work, because the kernel's state is
`Rc`-shared, so `tokio::spawn` cannot carry it. That work needs `block_on_local`,
which enters a `LocalSet` *and* runs the runtime: `spawn_local` panics outside a
local set, and a set that is merely entered never polls what it spawned. Both
halves have bitten this repository in production, so treat them as rules rather
than advice.

The CLI stops its compositions and drops their handles before calling
`nanus_kernel::runtime::shutdown()`, synchronously, before returning from `main`.
Keep that explicit executor teardown: Windows process exit can terminate worker threads
before TLS destructors run, so leaving the runtime's worker pool there can hang the process.

## Invariants that are enforced by tests

These are load-bearing; changing them means changing the tests and usually the
design docs too.

- **Exactly seven registered tools in the stock set:** `read`, `write`, `edit`, `read_image`, `glob`,
  `grep`, `bash`. There are assertions on this count and on the name list in
  `nanus-bundle`. The count is a design decision (see `docs/design.md`), not an
  accident.
- **`read_video` is an extension, not an eighth stock tool.** `build_toolset` still returns seven.
  `nanus-bundle` registers `read_video` from `nanus-tool-video` only when `read_video = true`, after
  the provider switch exists, and refuses to start when FFmpeg is missing or lacks a mandatory
  component. It declares `Execute` access, and its analysis model is on the **same provider, plan,
  endpoint and credential account** as the conversation (`ProviderSwitch::adapter_for`): only the
  model id differs. A provider with no model that has live image evidence has no analysis route.
- **A host's tool goes in through the checked door, before anything is served.**
  `Pending::with_tools` queues an installer that `Pending::start` runs after the stock seven and
  `read_video`, before the harness is returned, so the tool is in the handshake's count and the
  first request's prefix; a runner built without `stock-compose` uses `host_tools::register`.
  Both refuse a taken name and a name the loop runs itself (the goal and context tools), and a
  failed installer fails the start. `build_toolset` still returns seven.
- **Whether a call can destroy something is the tool's declaration, and undeclared is
  destructive.** `ToolDefinition::with_destructive` takes `Destructive::{Never, ByCommand,
  Always}`, defaulting to `Always`, so `permitted` asks about a host's tool that says nothing.
  The stock filesystem tools and `read_video` declare `Never`; `bash` declares `ByCommand`,
  the only declaration the command classifier in `guard.rs` reads, and the only one the
  temporary-directory exemption applies to. A stock tool added later must declare it;
  `every_stock_tool_declares_whether_it_destroys` checks.
- **Exactly five goal tools, offered beside them and *not* registered:**
  `get_goal`, `create_goal`, `update_goal`, `pause_goal`, `abandon_goal`. Their
  effect is a `goal/change` record in the session log, which a `'static` tool
  executor cannot reach, so `nanus-bundle/src/agent_loop.rs` runs them itself and
  `nanus-bundle/src/goal_tools.rs` holds the pure half. They are offered with the
  registered set and counted with it; the one place the two lists meet is
  `AgentRunner`, which sends the schemas and advertises the count. A test asserts
  no name is in both lists, and another that a goal tool call reaches the session
  log.
- **Wire allowlist:** only a tool's `name`, `description`, and `parameters` may be
  serialised to the model. The executable half of a `ToolDefinition` is not
  `Serialize`, so this is a type-level guarantee; a test asserts the serialised
  key set.
- **Approval is fail-closed by default:** only `AllowedOnce` proceeds, `per_call` is
  the default state and denies when nobody can answer, and the permissive states
  (`permitted`, `all_calls`) are names a human chooses. `all_calls` grants every
  exception; it is not the default and must not become one. A standing approval
  (`approved_tools`, or an `agent`-scoped answer) names one registered tool at a time, is
  consulted only where the answerer would be, and is empty unless something named it.
- **An approval is answered by a deliberate key, not by whatever was being typed.** The
  interface's dialog takes nothing but `Esc` until the keyboard has been quiet for
  `APPROVAL_SETTLE` with the question on screen, asks for that quiet again whenever the question
  changes, rejects every chord, and sits *below* the masked key field in `active_modal` so a
  secret's characters are never read as answers. Time reaches the view as a field the event loop
  sets (`ViewState::now`), never from a clock, so the tests move it by assignment.
- **Retired model ids do not resolve.** `deepseek-chat` and `deepseek-reasoner`
  are gone; the supported ids are `deepseek-flash` and `deepseek-v4-pro`.
- **A credential is not configuration, and its account names what it is for.**
  A key lives in the secret store behind `SecretPort`, is wrapped in a type that
  redacts its own `Debug`, and is read out only by name. The account is the provider's name — or
  the provider and plan joined for a plan that takes a key of its own, `zai:coding` — so a key
  stored for one provider or plan can never be sent to another. A plan this build cannot
  honour is listed and refused with its reason rather than silently absent.
- **Temporal composability:** unloading a plugin reverts its effects in reverse
  order. `nanus-kernel/tests/composition.rs` asserts the revert order, not just
  the end state.
- **A withdrawal waits for the deactivations it causes.** Unloading a provider retires
  its bindings (they stop satisfying requirements but still resolve), sweeps the whole
  cascade, and only then takes them away — so a dependent at *any* depth can hand back
  what it borrowed in its `unmount`. A three-plugin chain is what pins it:
  `a_three_plugin_cascade_hands_every_binding_back_to_its_dependent`. A two-plugin chain
  cannot see this, which is how the defect survived the first review of the kernel.
- **The core does not depend on the interface.** `nanus-cli` has no dependency on
  `nanus-tui`, and `nanus-tui` has none on `nanus-bundle`. The manifests enforce
  it, so adding one is a deliberate architectural change rather than a quick fix.
- **The link's frame vocabulary is the interface's only view of a turn.** A new
  thing an interface must show is a new `Frame` variant, which means a change to
  `nanus-link` and to the server that produces it — not a new field smuggled
  through an existing one. A refusal's stable error code is `Frame::Refused.code`, never
  a prefix of its message: the sentence and the code are separate fields, and an interface
  reads the code rather than parsing the sentence.
- **A Windows pipe peer is proven, not assumed.** A pipe name is global and computable, so both
  ends of the Windows link run the keyed-BLAKE3 handshake in `nanus-link/src/transport/guard.rs` before
  the first frame, keyed by a file the agent writes under the user's local app data *after* it
  owns the name. `Listener::accept` returns an `Accepted` that only `verify` turns into a
  `Stream`, and the server verifies in the connection's task so a silent peer cannot stall
  accepts. A failed accept is logged and retried, never the end of `serve`.
- **A session is the agent's, and a connection is a view of one.** The client sends
  `New` or `Attach` before it can prompt, the server owns the session afterwards,
  and a turn runs in its own task so it outlives the client that asked for it. A
  change that puts a session back inside a connection undoes resuming and watching.
- **A name is an alias for a store key, and one session has one name.** Naming is
  refused rather than moved when the name is held, and the alias lives in the
  session's own directory (`name`), so it cannot be lost with a shared table.
- **A body is written at the lowest version that holds it; readers accept 1 to 6.** Version 6 when a
  `context/mode` record's policy follows the model; version 5 when a
  body carries a record of a maintenance request — `context/compact`, `context/seed`,
  `context/handoff`, or a `request/attempt` with a `kind` — version 4 when a user message carries
  typed content, version 3 when managed context is enabled, version 2 otherwise, so an older build
  can still open what it can read faithfully. A version-5 body is refused at the header by a build
  that predates it, because that build would fail part-way through the body; those records, and an
  attempt's `kind`, are refused in any body below version 5, on write and on read. A version-6 body
  is refused at the header by an older build, and the follows field is refused in any body below
  version 6, on write and on read. Managed and typed
  user content are independent: version 3 implies managed, and a version-4 or version-5 header says
  `"managed":true` when it is. Anything that checks a header — the store's listing included — asks
  `reads_session_version`, never "is it the newest". Typed tool blocks and signed Messages replay
  are bounded. Version 1 cannot smuggle these fields; versions 1 to 3 cannot smuggle typed user
  content. Store saves use `try_to_jsonl`; failed saves must leave the original intact. Image
  capability defaults Unknown until exact profile wire/reload and live-follow-up evidence pass. Do
  not guess support from a model label.
- **For OpenAI, Automatic routing follows the model.** `gpt-5.6` and later (read from the id's version) go
  to the Responses API per request on the API plan; the `subscription` plan is Responses already and
  is sent no `max_output_tokens`, which that backend refuses. A model's window and ceilings are the
  model's on every plan and wire. A managed request on the subscription still carries its reservation
  in accounting: the reservation is checked against the declared ceiling and charged, but never sent.
  An image profile belongs to one exact
  model id and is promoted only on live evidence (`nanus-bundle/tests/live_vision.rs`, `#[ignore]`d).
  Library hosts may choose `ProtocolPreference::Exact`: the chosen wire overrides automatic model
  routing or is refused before HTTP. Capability/image evidence belongs to the actual selected wire,
  exact model and known endpoint; Chat/proxy image and tool support cannot inherit Responses evidence;
  text limits are the model's. Raw `encode`
  is inspection only. Exact endpoint output ceilings cannot be silently dropped.
  `reasoning_effort` in the configuration is optional: absent means the plan's default
  (`subscription`: `high`), then `medium`.
- **Embedding excludes stock adapters by default-feature opt-out.** `stock-compose` gates
  concrete composition/provider/auth/selection together. Keep downstream/minimal gates clean;
  native Windows validates this subset independently. Stock shell/link/service have their own
  Linux/macOS/Windows matrix in `.github/workflows/local-transports.yml`.
- **Managed context is opt-in, and a legacy session must not notice it exists.** A session that
  never records a `context/mode` record keeps its version-2 body, the content its model is sent,
  schemas, tool count and terminal save. Its request bytes differ from the previous build in four
  ways, none of them caused by managed context:
  - the cache hints every runner-built request carries;
  - the elision notice, which is the request's tail;
  - on Responses, the system prompt, which is a leading developer message;
  - on Anthropic, `system` as one text block per system message, sent whatever the retention.

  One difference reaches what the model reads: an Anthropic reply produced under an elision
  notice is sent without its thinking on later requests, because its signature is bound to the
  tail the next request no longer carries.

  Tests pin each adapter's ordinary body and compare a legacy run through both runner entry points. A managed session (version 3, or version 4, 5 or 6 marked managed) is saved only
  through its `SessionCheckpoint`:
  `nanus run` and the link never call `StorePort::save` for one, and act on the returned
  `PersistenceState` (no duplicate save after `Acknowledged`, nothing after `Unsaved`, only
  reconciliation after `Unknown`). Every original user message survives managed selection;
  `context_manage`/`context_recall` go through host policy and admission with no goal-tool bypass;
  a proposal must be alone in its batch; the model never changes policy, capture or permissions.
  A compacted session cannot become managed: managed selection keeps every user message, which a cut
  removes, so enabling managed on a session with a `context/compact` marker is refused with
  `compacted_session` at every entry point and by the session itself on write and read, and a marker
  written under managed mode is refused on read. A session managed once and switched back to legacy
  may be compacted; its body still holds managed records, so the cut is saved through its
  `SessionCheckpoint`, never `StorePort::save`.
  See `docs/context-management.md` and its schema, which `context_schema.rs` checks.
- **A request's prefix is stable.** Nothing that changes from one step to the next comes before
  the newest message.
  - The managed notice and catalog, and the legacy elision notice, are the request's tail
    (`ChatRequest::context_tail`), which the adapter places last and never records.
  - The system prompt is its own cache entry, ahead of a seed or compaction summary: the first
    Anthropic `system` block, or the first part of the Responses developer system message, never
    `instructions`. The stateless replay mode is the exception.
  - The working-data message changes only with the notes or the goal objective, and is anchored
    where its text last changed: before the reply whose step changed it, after a user message, or
    after the first user message for a change before the first prompt, and left out while nothing
    follows. It lands where the previous request ended, so that request stays a prefix; a change
    re-reads only from where the earlier copy stood. It is never last and never between a call and
    its result, and adapters know it by `ChatRequest::working_data`, never by its label.
  - Adapters encode canonically and then decorate. Cache markers never enter a signed-replay
    fingerprint, and the tail enters it unless the model's live evidence says otherwise — which
    Anthropic's preserved-thinking rules say it will not, for a tail that is removed. Two or more
    system messages are fingerprinted in the block form they are sent in.
  - OpenAI's tail is a trailing developer message at OpenAI's endpoint, because an appended tail
    would be inside every implicit cache write; a gateway configured as OpenAI takes it appended.
  - The session's id is the request's `prompt_cache_key` at OpenAI's endpoints, on the API and
    subscription plans alike, whenever caching is asked for; a gateway and the other vendors get
    none. On the subscription's Responses path, and nowhere else, the same key is also its
    `session-id` header, because that backend routes to its cache by the header.
  - Each adapter has a prefix-stability test. A change that puts a per-step value ahead of the
    conversation fails it.
- **Deletion retires the id.** `delete` takes exclusive ownership and refuses a held session; a
  save, checkpoint, claim or name for a retired id is refused, so a stale writer cannot resurrect
  a deleted conversation.
- **A session records what produced it, and "absent" is not "default".** The header
  carries the configuration and each model turn carries the model and effort that
  produced it, both optional: a session recorded before a field existed reports the
  gap rather than a plausible value. `SESSION_FORMAT_VERSION` guards how the *body*
  is read, so adding a header field does not move it — moving it would make every
  existing transcript unreadable, and the log is the only copy there is.
- **Custom `openai-chat-completions` instances are Chat-only, optional-auth, and carry no fabricated capability evidence.** `[providers.<name>]` instances run through `Vendor::Compatible`: `base_url` is required and absolute, `Protocol::Responses` is refused, `max_tokens` and `reasoning_effort` are omitted on the wire unless configured, `stream_options` is omitted when `stream_usage = false`, absent credentials omit the `Authorization` header (while store read errors are surfaced), custom header names cannot include auth/transport headers and header values are never rendered by `Debug` or `nanus config`, and `ModelCapabilities::default()` / `ManagedSupport::Unsupported` hold unconditionally.

## How to make common changes

**Add a tool.** Create `crates/nanus-bundle/src/tools/<name>.rs` following an
existing tool (e.g. `read.rs`), read arguments through
`crate::args::Arguments` so a bad argument is a model-visible `ToolOutcome::Failure`
rather than a panic, export the factory from `tools/mod.rs`, and register it in
`build_toolset` in `nanus-bundle/src/lib.rs`. Declare its access and its destructiveness
(`with_access`, `with_destructive`). You must also update the size-7
array type, the `assert_eq!(registry.len(), 7, ...)` postcondition, and the
name-list test — and you should seriously consider whether the tool meets the bar
in `docs/design.md` (a mechanism the shell cannot do as well, not a convenience).

**Add a host tool (for an embedding application).** Nothing in this repository changes: the
tool lives in the host's own crate, depends on `nanus-domain` (and `nanus-bundle` for
`args::Arguments`), and is registered with `Pending::with_tools` or `host_tools::register`.
[`docs/host-tools.md`](docs/host-tools.md) is the guide and
`examples/embedded/tests/host_tool.rs` the worked example. A change to *how* a host tool is
registered or gated is a change here, and it should keep that example passing.

**Add a model provider.** Implement `nanus_ports::LlmPort` in a new adapter crate. If the provider speaks OpenAI's chat-completions shape, add a `Vendor` entry to `nanus-adapter-openai` and an exact-evidence module beside `zai.rs` instead of a crate of its own (user-configured generic endpoints already use `Vendor::Compatible` via `[providers.<name>]` without code changes). For a compiled-in provider, add a row to `Provider` in `nanus-bundle/src/provider.rs` (name, credential variable, plans, models, output ceiling, whether the effort knob reaches it), and add the arm that builds it in `compose::build_llm`. Nothing under `nanus-domain` or the tools should change — if it does, the seam is being crossed.

**Add a secret store.** Implement `nanus_adapter_secret::SecretBackend` and put it in
the chain `Secrets::new` builds. Nothing above it changes: the port, the
configuration, and the command line all speak account names.

**Add a port.** Define the trait and `Handle` alias plus a `*_key()` function in
`nanus-ports`, implement it in an adapter crate, and publish it as a plugin
(`nanus-ports/src/secret.rs` is the smallest worked example). Port
methods are written as ordinary functions returning `LocalBoxFuture` (not
`async fn`) so the trait stays dyn-compatible; follow the existing pattern
exactly.

**Add a plugin to the kernel graph.** Implement `nanus_kernel::Plugin`; declare
dependencies via `requirements()` instead of ordering mounts. Registrations made
through `MountContext::provide` are recorded as effects and are reverted on
unload. See `nanus-kernel/src/lib.rs` for a worked doctest.

**Write a new adapter.** Keep vendor errors inside the crate: define a crate
error `enum` with `From` impls and expose only port types. No `unsafe`, no
`unwrap` in production paths.

**Change what the interface can show.** Add a variant to `nanus_link::protocol::Frame`,
produce it from the server's `LinkProgress` (or from `serve_connection` for
something outside a turn), and handle it in `nanus_tui::runtime::apply`. The
compiler will point at all three: the enum match in `apply` is exhaustive, so a
new frame cannot be silently ignored. Add a round-trip case to the protocol test
and a case to the `apply` test.

**Add a field to a frame.** The same three places hold, because `apply` names every
field it reads: a new one is a compile error there, in the protocol's own round-trip
test, and at every construction site — which is the point, and it is why the fields are
destructured rather than matched with `..`. Make it `#[serde(default)]` when an older
peer could send a frame without it, and say in the field's doc comment what a reader
should do about its absence. A defaulted field does not change what an older peer
*reads*, so `PROTOCOL_VERSION` does not move for one; it moves when a frame's meaning
changes.

**Change what a session is or how it is named.** `nanus-ports::StorePort` is the
boundary: `resolve` reads a name, `name` records one, `name_of` reads the reverse,
and `SessionSummary` carries the name into a listing. The adapter stores it as a
fixed `name` file inside the session's directory — content, never a path component
— so a name cannot climb out of the store. Do not put a name in the domain's
`Session`: the domain's id is already documented as a store key, and a name is the
same kind of decision.

**Change what the interface draws or scrolls.** The offset convention in
`crates/nanus-tui/src/view.rs` is the trap that produced a real bug: `scroll_offset`
counts rows skipped from the **top**, so `0` is the oldest content, `max_scroll()` is
the newest, and a **positive delta moves toward the newest**. Two doc comments and the
Page-Up mapping all said the opposite, so Page-Up scrolled forward and — from the bottom,
where a live conversation sits — clamped and did nothing. Everything that appends to the
conversation calls `ViewState::follow`, not `scroll_to_bottom`, so a reader who has
scrolled away is not dragged back by the next streamed token.

The view keeps its layout between frames (`crates/nanus-tui/src/layout.rs`), so a frame
renders only the blocks that changed and draws only what is on screen. Two rules keep that
honest: **every change to an `Entry` takes a fresh stamp** (its mutators do; a new one must),
and **every input to how a line is drawn is in `LayoutKey`** (width, detail, markdown,
mermaid, collapse toggles, theme). Break either and the interface draws stale content without
failing; `a_kept_layout_draws_what_a_fresh_one_does_through_a_whole_turn` is the test that
notices. See `docs/tui.md#what-a-frame-costs`.

**Change how a session is opened.** `nanus_link::server::Registry` resolves a
reference — live by name, live by id, then the store — and `Held` is what an agent
holds open. Everything a listing or an attachment shows is cached beside the
session (`Headline`, `name`, `busy`, `viewers`) precisely so that nothing but a
turn ever borrows the session itself.

**Change how an agent is started.** The three modes differ by *lifetime*, not by
agent, and they all end in `nanus_link::server::serve` or `Harness::run_turn`. A
new mode should reuse one of those. If it needs a third, that is a design
decision worth writing down in `docs/design.md` first — the point of the current
shape is that there is one code path that runs a turn for someone to watch.

**Change the interface's transport.** `nanus-link` is the only thing the two
binaries share. Anything that talks to an agent goes through `nanus_link::Client`,
and the server half is behind the `server` feature so the interface never links
it. If a change makes the interface depend on the agent loop, stop: that is the
split being undone.

## Safety

`nanus` lets a model read and write files and run programs as the current user.
Before changing anything around the sandbox, approval, shell execution, or
secrets, read [`SAFETY.md`](SAFETY.md). Key points:

- The sandbox is **reported, not OS-enforced**; a shell command that writes
  outside the workspace root is outside the workspace root.
- On Unix the shell adapter spawns with `process_group(0)` and kills the group, because
  `sh -c` runs the real work in a grandchild that `kill_on_drop` cannot reap.
  On Windows it assigns a suspended child to a kill-on-close Job Object before resuming it.
  Keep the native process-group and Job Object grandchild tests passing.
- A non-zero exit from `bash` is a result, not a harness failure.
- Never log or serialise the API key; never let a secret reach a request body.

## Version control

The checkout has both Git (`.git/`) and Jujutsu (`.jj/`, co-located) state. Check
`git status` / `jj status` before assuming which is authoritative in your
environment. History is small and commit messages are prose: a subject that says
what changed and why, capitalised, no conventional-commit prefixes.

## Working agreement for agents

- Read the relevant `docs/` page and the surrounding code before editing; this
  repository rewards understanding the invariants over pattern-matching.
- Match the surrounding style. Comments here explain *why*, often at length;
  keep that voice and update the comment when you change the behaviour it
  describes.
- Run every gate before considering a change done. Do not leave the baseline
  count or lint status worse.
- Prefer editing files over rewriting them, and keep diffs focused; unrelated
  reformatting obscures review.
