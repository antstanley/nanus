# Vision evidence and embedding verification

The implementation is available. Nine exact models are promoted to Supported on live evidence
from 2026-10-01 and 2026-10-04 (below); every other model, plan and wire stays Unknown and refuses pixels. Native
Windows and macOS execution also pass. The
[proposal](../.specs/changes/2026-09-30-library_embedding_and_multimodal_results.md) remains
Proposed until its acceptance gates pass. CI added here verifies the portable library,
not the Unix CLI/link/service.

| Exact model / protocol | Candidate profile | Captured bytes/order + v2 store reload | Live image answer + call-reference follow-up |
|---|---|---|---|
| `claude-opus-5-5` / Messages | `anthropic-opus55-high-patch28-v1` | Fixture test | Passed live 2026-10-01 (PNG, JPEG, WebP, GIF); Supported |
| `claude-sonnet-5-5` / Messages | `anthropic-sonnet55-high-patch28-v1` | Independent fixture test | Passed live 2026-10-01 (PNG, JPEG, WebP, GIF); Supported |
| `gpt-6-astra` / Responses (`api.openai.com`) | `openai-astra-high-patch32-v1` | Fixture test | Passed live 2026-10-01 (PNG, JPEG, WebP, GIF); Supported |
| `gpt-6.1-sol` / Responses (`api.openai.com`) | `openai-sol61-high-patch32-v1` | Shared OpenAI encoder test | Passed live 2026-10-01 (PNG, JPEG, WebP, GIF); Supported |
| `gpt-6-luna` / Responses (`api.openai.com`) | `openai-luna6-high-patch32-v1` | Shared OpenAI encoder test | Passed live 2026-10-01 (PNG, JPEG, WebP, GIF); Supported |
| `gpt-5.6-sol` / Responses (`api.openai.com`) | `openai-sol56-high-patch32-v1` | Shared OpenAI encoder test | Passed live 2026-10-01 (PNG, JPEG, WebP, GIF); Supported |
| `gpt-5.6-terra` / Responses (`api.openai.com`) | `openai-terra56-high-patch32-v1` | Shared OpenAI encoder test | Passed live 2026-10-01 (PNG, JPEG, WebP, GIF); Supported |
| the six OpenAI models above / Responses (`chatgpt.com/backend-api/codex`, `subscription` plan) | their profiles above | Shared OpenAI encoder test | Each passed live 2026-10-01 on this endpoint (PNG, JPEG, WebP, GIF); Supported |
| `gpt-5.6-luna` / Responses (`api.openai.com`) | `openai-luna56-high-patch32-v1` | Shared OpenAI encoder test | Passed live 2026-10-01 (PNG, JPEG, WebP, GIF); Supported |
| `deepseek-flash` / chat completions (`api.deepseek.com`) | `deepseek-flash-area-v1` | `nanus-adapter-deepseek/tests/multimodal.rs`, with store reload | Passed live 2026-10-04 (PNG, JPEG, WebP, GIF), non-streamed; Supported |

The fictional fixture is a green triangle on white, supplied as PNG and JPEG. Tests compare
complete decoded file bytes, original text order, IDs and error flags after actual store reload.
The fixture sources live in each adapter's `tests/multimodal.rs`; image files live in
`nanus-domain/tests/data`. These are local encoding proofs, not accepted provider transcripts.
Before promotion, record the immutable tested revision, profile version, canonical request
fixture digest, contract retrieval date, exact live model/protocol, and both objective answers.
A profile or contract change invalidates prior evidence. Credentials and authorization headers
must never enter evidence artifacts. An HTTP success by itself is insufficient.

Contracts retrieved on 2026-10-01:
[Anthropic vision](https://platform.claude.com/docs/en/build-with-claude/vision),
[model catalogue](https://platform.claude.com/docs/en/models/overview),
[preserved thinking](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking),
[OpenAI vision](https://developers.openai.com/api/docs/guides/images-vision), and
[GPT-6 Astra](https://developers.openai.com/api/docs/models/gpt-6-astra).

Anthropic candidate images have a 2576-pixel long edge and at most 4784 patches of 28×28;
1920×1080 produces 2691 patches and 2576×1456 produces 4784. OpenAI's candidate bounds
both edges to 1024 with high detail and charges `ceil(6 × patches32 / 5)`. Each profile
reserves `ceil(5 × (base + 32) / 4)` tokens, a library safety policy rather than billed usage.
PNG/JPEG/WebP and still GIF (an animated GIF is refused), 512 KiB per file, four images/32 blocks per result, eight images/4 MiB per
request; no automatic resize or crop. Text/framing/schemas are conservatively charged at
one serialized byte per token after translation. Base64 contributes to bytes, not visual cost.

`with_request_budget(output, separate_reasoning)` names the actual output ceiling and any
reasoning outside that ceiling. Hosts that include reasoning in output use zero separately;
the downstream consumer should reserve at most 8192 total. The metadata and caller ceiling are checked
before HTTP. Unknown capabilities never infer image support from an alias, vendor or plan.
Profiles apply only to their exact recorded vendor, model, Responses/Messages wire and endpoint.
OpenAI Chat and custom gateways remain Unknown and refuse pixels; raw encoding fixtures do not
promote support. Automatic routing and caller-selected Exact routing query the actual chosen wire.
The [exact-protocol review](../.specs/changes/2026-10-02-exact_protocol.review.md) records this local
selection/refusal policy without claiming new live acceptance.

Native Windows and macOS passed both the minimal and explicit-provider downstream
configurations on implementation revision `890888f8519e988dbd19505d7b63c60e11b9ecfb`.
The [native feature-matrix run](https://github.com/antstanley/nanus/actions/runs/36793542070)
completed successfully on 2026-10-01; every job tested the locked fixture and ran the
caller-owned host. This proves the supported library subset, not the Unix CLI/link/service.
## Live evidence, 2026-10-01

`crates/nanus-bundle/tests/live_vision.rs` (`#[ignore]`d; it spends credit) sends the body each
adapter's own `encode` produces for a two-call session: call `alpha` returns the fixture image,
call `beta` returns text. Each model must describe a green triangle, then name `alpha` as the call
that returned the image. A call id is not used because Anthropic never shows it to the model. All
combinations (eight models × PNG, JPEG, WebP, GIF) passed, non-streamed and without tools in the
request. The real agent then ran `nanus run` with `read_image` end to end on Sonnet 5.5 and
`gpt-6-astra`: the tool, the image request and the answer all completed. Every run on this page was
made on the working tree that became commit `479f6de` (parent `b1a1854`); only documentation and
test-count text changed between those runs and the commit.

`gpt-6-astra` is sent to the Responses API (chat completions refuses function tools beside a
reasoning effort), with pixels as `input_image` items after the group of tool results. The
`ChatGPT` subscription backend is a different endpoint and was run separately, model by model
(streamed, as that backend requires, with no output ceiling in the body): all six OpenAI models
passed there, and the real agent ran `read_image` end to end on `gpt-6.1-sol` over it. Fable 5.1
and Haiku 4.5 have no evidence and stay Unknown. A profile belongs to one exact model id, so a later model (`gpt-6.2-sol`,
say) is Unknown until it has a profile and its own live run.

Seven models have a candidate profile and no live run, and so stay Unknown and refuse pixels:
`claude-fable-5-2` (`anthropic-fable52-high-patch28-v1`), `claude-haiku-5-5`
(`anthropic-haiku55-high-patch28-v1`), `gpt-6.3-astra` (`openai-astra63-high-patch32-v1`),
`gpt-6.2-astra` (`openai-astra62-high-patch32-v1`), `gpt-6.2-sol` (`openai-sol62-high-patch32-v1`),
`gpt-6.1-terra` (`openai-terra61-high-patch32-v1`) and `glm-5.4` on z.ai's API endpoint
(`zai-glm54-patch28-v1`). Each has its `#[ignore]`d test in `nanus-bundle/tests/live_vision.rs`,
the four OpenAI models once for each endpoint. A vendor's documentation that a model reads images
is why a profile was written, not evidence that this encoding is accepted. An attempt on
2026-12-15 produced none: the `ChatGPT` backend answered `model_not_found` for all four OpenAI
models on the account it was run with, and there was no usable Anthropic or z.ai credential.
Promotion is the edit that names the model where its adapter decides image support
(`has_live_image_evidence` for OpenAI, the profile match in `AnthropicConfig::capabilities`,
`zai::capabilities`), made with the passing run recorded in the table above.

## `read_video`

`read_video` ([the tool](features.md#read_video-optional)) was run through the real agent on
2026-10-02, over a generated eight-second clip: four colours (red, green, blue, yellow), two seconds
each, carrying one to four white squares. The expected answer is exact — 1040 ms red with one square,
3040 ms green with two, 5040 ms blue with three, 7040 ms yellow with four — and a run counts only when
the model reproduces the colours in order. The agent was `nanus run --approval permitted` with
`read_video = true`, the credentials its own store holds, and an isolated `NANUS_HOME`.

| Conversation model | Plan | Delivery `auto` chose | Result |
|---|---|---|---|
| `claude-opus-5-5`, `claude-sonnet-5-5` | api | frames (pixels to the model) | correct |
| `claude-fable-5-1`, `claude-haiku-4-5-20251001`, `claude-sonnet-5`, `claude-opus-5` | api | analysis by `claude-sonnet-5-5` | correct |
| `gpt-6-astra`, `gpt-6.1-sol`, `gpt-6-luna`, `gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-5.6-luna` | api | frames | correct |
| the same six | subscription | frames | correct |
| `claude-sonnet-5-5`, `gpt-6-luna` with `mode: analyze` | api, and subscription for `gpt-6-luna` | analysis by the same model | correct |
| `claude-haiku-4-5-20251001` with `mode: frames` | api | refused before the file was opened; the model retried `auto` | correct after the retry |

That is 23 runs, every one reproducing the colours and timestamps. Frames are sent to the main
model only where it has the profile above; for every other Anthropic model the analysis request goes
to `claude-sonnet-5-5` on the same account, and the manifest names it. Each of the fourteen OpenAI runs failed its first
call, because OpenAI models fill every optional argument and sent `end_ms: 60000` for an eight-second
clip. The tool now clamps an overshooting `end_ms` to the end of the video and says so in the manifest's
warnings, and nine representative runs from `scripts/live-read-video.sh` afterwards had no failed call.
The persisted manifest on the subscription endpoint carries provider, plan, model, endpoint origin
(`https://chatgpt.com`, no path), protocol, profile version and the usage the backend reported.

Admission was exercised live too: asked for two parallel four-frame reads in one step, `claude-sonnet-5-5` got
the first and was refused the second *before it ran* ("this turn already holds 4 image(s) and 2796208 encoded
bytes, this call may add 4 and up to 2796208 bytes, and a request holds at most 8 images and 4194304 bytes"),
and reported the refusal accurately. The same run before the tool declared its envelope let both calls through,
which is how an edit that silently did not apply was caught.

Not covered by this evidence: z.ai (no model with live image evidence and no stored credential, so no
analysis route), Inception (its offered Mercury chat models are text-only, so it has no analysis
route either), and native Windows and Linux (see [status](status.md#known-limits)). A later model
has no analysis route until it has a profile and its own live run, exactly as above. Reproduce with
`scripts/live-read-video.sh`, which spends credit.

## DeepSeek, 2026-10-04

`deepseek-flash` is promoted to Supported on `api.deepseek.com` chat completions, with the credential
the harness already stores. DeepSeek documents image input for Flash (JPEG, PNG, GIF and WebP as
base64 data URLs, up to 8192 pixels a side) but not what an image costs, so the profile rests on
measurement and on the same live protocol the other models passed.

- **Wire.** The adapter now encodes a tool result that carries pixels as the other chat-completions
  adapter does: a tool message holding only the attachment label, then one user message of ordered
  text and `image_url` data-URL parts after the whole tool group. A conversation without pixels
  encodes exactly as before. `nanus-adapter-deepseek/tests/multimodal.rs` compares the decoded bytes,
  order, labels and error flags, before and after a store reload.
- **Live.** Through the adapter's own `encode`, `deepseek-flash` described a green triangle for PNG,
  JPEG, WebP and a still GIF, and a follow-up naming only the call that produced the picture
  answered `alpha` each time (`deepseek_flash_reads_a_tool_result_image_and_follows_the_call`).
- **Price.** Prompt tokens were measured against a text-only twin with thinking off: 209 for 28×28
  and 256×256, 217 for 640×360, 391 for 1024×576, 677 for 1024×1024 and 1017 for 2000×1000, each
  including about 200 for the attachment framing (`deepseek_flash_image_token_cost_by_size`). The
  profile `deepseek-flash-area-v1` reserves `256 + ceil(pixels / 1024)` tokens per image, about twice
  the measured slope, and a unit test fails if a reservation ever falls under a measured cost. It is a
  safety figure, not a billed count, and DeepSeek may change its pricing without notice.
- **Pro stays refused.** `deepseek-v4-pro` accepted the same request and returned an empty answer
  without describing the picture, so it is Unsupported on evidence rather than assumption
  (`deepseek_v4_pro_is_not_shown_to_read_images`). Other ids, aliases and any other endpoint inherit
  nothing and are refused before HTTP.
- **`read_video`.** Four runs through the real agent reproduced the colours and timestamps:
  `deepseek-flash` received the frames (`auto`); `deepseek-v4-pro` was routed to `deepseek-flash` on the
  same account and the manifest names it; `analyze` on Flash returned its own reading; and `mode:
  frames` on Pro was refused before the file was opened and the model recovered with `auto`.

One behaviour worth knowing: with thinking on, DeepSeek demands the `reasoning_content` of an assistant
turn whose tool results follow it directly, but not when a user message (the pixel attachment)
intervenes. The loop always records and replays that reasoning, so this only matters to a synthetic
session that has none, as the price measurement's twin did.

### The 2026-10-17 checkpoint

On 2026-10-17 DeepSeek began serving `DeepSeek-V4.1-Flash-1017` behind the same `deepseek-flash` id,
at the same calling method and price. The image evidence was re-run against it that day with the
credential the harness stores: all four formats were described and the follow-up named the call that
produced the picture (`deepseek_flash_reads_a_tool_result_image_and_follows_the_call`), and
`deepseek_flash_image_token_cost_by_size` measured exactly the costs above — 209, 209, 217, 391, 677
and 1017 prompt tokens — so `deepseek-flash-area-v1` and its reservation are unchanged. The [models
response](https://api-docs.deepseek.com/api/list-models/) also still lists `image` among Flash's input
modalities, with the same 1,048,576-token context, 393,216-token output ceiling and
`low`/`high`/`max` effort levels.
