# Shared request execution contract

Native Responses and generic execution consume the same request-scoped inputs
and decisions. The native path retains its Responses stream transport; generic
execution retains protocol conversion and other endpoint transports.

* `GatewayRuntime::for_request` fixes the effective configuration snapshot and
  routing rules before admission. Its clone shares scheduling and live controls
  with the process. A configuration reload affects the next request, including
  when an existing request is waiting for a retry.
* `RequestFacts` contains the normalized model, endpoint, body size, request type,
  reasoning effort and downstream stream intent. `resolve_route` authenticates,
  checks balance, atomically admits global/client/nested rate buckets, filters
  candidates and schedules one `ResolvedRoute` inside `RequestContext`.
* If native preparation selects generic execution, it hands over that context
  and the normalized payload. It does not repeat admission or advance scheduling
  again. An internal moderation receipt prevents repeating moderation.
* Every attempt checks current channel disable rules, channel/key cooldown and
  provider-key rate limits. These facts remain dynamic. An emergency disable
  prevents a later dispatch; it does not cancel an already dispatched request.
  A missing-item protocol repair retains its original key and wire plan, while
  checking these live gates and charging the provider-key rate for its new send.
* When an upstream explicitly rejects `/v1/alpha/search` as unsupported, the
  existing `cooldown_period` applies only to search on that provider and upstream
  model. The skip reason is `provider_endpoint_cooldown`. The rejection leaves
  provider keys, the model circuit and ordinary conversation routes available.
  Shared cooldowns still block search. HTTP 400 retains its request-scoped policy.
* For `/v1/messages`, sub2api's explicit HTTP 403 `permission_error` denying
  Messages dispatch uses its own endpoint cooldown. It leaves Responses,
  Chat, provider keys and the model circuit available. Content filtering is
  request-local. Explicit billing and credential evidence follows the
  [cooldown policy](cooldown.md). Use `exclude_endpoints: ["/v1/messages"]` for
  a group known to disable this interface at import time.
* `ResolvedAttemptPolicy` resolves proxy, HTTP version, timeouts, keepalive and
  Responses commit/normalization limits from the fixed snapshot. Codex OAuth
  refresh uses the same proxy selection. `providers::responses` constructs the
  shared Responses body and headers; Chat conversion keeps its own defaults.
* Reasoning progress in a Responses stream is measured but does not lock the
  channel. Keep its events private to the current attempt until answer text,
  a refusal, tool output or another deliverable result commits the stream.
  On a retryable failure, discard the attempt's prefix and use the existing
  retry budget. On success, forward the winning prefix in order. A validated
  reasoning-only terminal remains deliverable. Buffer and timeout limits
  still apply. Long runs of reasoning deltas share the bounded byte budget.
  Responses to Chat applies `RUST_RESPONSES_MAX_EVENT_BYTES` to individual
  SSE events throughout the stream. Image generation results are emitted once
  as inline Markdown in Chat content. Partial previews stay private.
  Local `responses_precommit_item_limit`, `responses_precommit_byte_limit`,
  `responses_precommit_event_byte_limit` and
  `responses_precommit_resource_limit` failures leave the provider and its
  keys available for other requests. They may trigger one extra attempt under
  the existing retry policy and the process-wide [retry budget](response-buffering.md).
  A committed stream never replays a failed attempt. Response prefixes are
  independent of both request-body spooling and idempotency capture.
* `FinalFacts` distinguishes protocol terminal, semantic status, upstream HTTP
  status, downstream HTTP status and business commit. Missing evidence remains
  unknown. Responses completion requires a validated successful terminal event.
  HTTP 200, EOF, usage and first output do not by themselves prove completion.
* Chat Completions with a required or named tool does not commit on plain text,
  reasoning, or a tool-call placeholder. A normal completion without a
  matching call can use the existing channel retry budget, without cooling the
  model for ordinary requests. Explicit refusals, filtering and output limits
  retain their existing semantics. When the last attempt misses the required
  call, report `required_tool_call_missing` (HTTP 502, or an SSE error if a
  keepalive already sent the HTTP headers).
* `ReplayCapture` bounds capture memory for both paths. A validated complete
  response may be replayed; an incomplete, interrupted or oversized response
  keeps an executed/nonreplayable claim. Body EOF cannot authorize reexecution.
  Generic live streams supply completion through the protocol observer;
  synthetic streams supply it after their terminal payload has been built.

`tests/http/verify_request_contract.py` exercises native and generic routing,
admission, moderation, Responses wire parity, commit policy, completion facts,
idempotency, reload during fallback and live emergency disable using loopback
fixtures. `scripts/verify-http.py` also runs the existing endpoint regressions.

### Chat conversion and model compatibility

#### Claude prompt caching

On `/v1/chat/completions` requests converted to Claude Messages, the adapter
preserves explicit `cache_control` and its TTL on the request, system text
blocks, text and inline image blocks, tool definitions, calls and results.
Bedrock Runtime accepts block markers only. A marked system message stays
block-structured to preserve its breakpoint. A message-level marker goes on
its last converted block, where an existing block marker takes priority.

The global or channel `preferences.claude_chat_auto_cache` setting maps exact
upstream model names to modes. The built-in configuration is

```yaml
preferences:
  claude_chat_auto_cache:
    claude-fable-5-2: keyed
```

* `keyed` requires a nonblank string `prompt_cache_key`.
* `always` also enables automatic caching for clients that omit the key.
* `off` and omitted models disable injection. A channel map replaces the
  global map, so `{}` disables all inferred writes on that channel.

For eligible Chat requests on the `claude` engine, the gateway adds the
[automatic caching](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)
directive `{"cache_control":{"type":"ephemeral"}}` with the default five-minute
TTL. Explicit cache markers or `prompt_cache_options` suppress injection.
The OpenAI routing key stays local. Native Messages, Responses, Bedrock
and Vertex receive no inferred directive. Each attempt checks its resolved
model independently, then applies configured request body overrides.

Cache writes can cost more than uncached input. Reuse depends on shared
prefixes, provider support and cache lifetime. Check the reported
`cache_creation_input_tokens` and `cache_read_input_tokens` to verify actual
writes and hits. The gateway never infers usage from the presence of a key.

#### Other model compatibility

For Gemini, the leading sequence of system and text-only developer messages
becomes ordered parts of `systemInstruction`. A developer message after a
conversation turn stays in that turn's context. `max_completion_tokens` takes
precedence over `max_tokens` for `generationConfig.maxOutputTokens`. Missing
or null limits fall back to the older field, then to the upstream default.

For Messages channels that reject disabled thinking on `claude-opus-5-6`,
set `preferences.omit_opus_56_inferred_disabled_thinking` to `true`.
The default is `false`. This affects only the resolved Opus 5.6 model during
conversion from Chat or Responses. Omitting inferred disabled thinking lets
the model choose its default and may change token usage. Explicit thinking
survives this setting. A group rule can separately remove explicit fields
including those on native Messages requests.

The separate channel setting `preferences.normalize_opus_56_manual_thinking`
defaults to false. On Opus 5.6 Messages, including converted requests, it
changes explicit enabled thinking with an integer budget of at least 1024 to
adaptive thinking. Only the budget is removed. The adapter preserves other
thinking fields and does not infer an effort or raise the output limit.

For `gpt-6.3-astra` Responses generation, including aliases, the public
`persistent` and wire `disabled` effort select the same capability and evidence.
The gateway sends `reasoning.effort=disabled`. Conflicting flat and nested
values are rejected. Compaction is exempt. The optional channel preference
`astra_minimal_to_low` maps minimal to low, which may affect latency and usage.
Rules can exclude either spelling. Each retry uses the original request.
Other transport rules, including Codex field removal, still apply.

Set `preferences.astra_images_via_responses` to true only on Astra channels
verified to support the Responses image generation tool. These channels are
preferred for single-image JSON generations and multipart edits. Edits take
PNG, JPEG or WebP files in order via `image` or `image[]`. The multipart
`group` label stays local. Size, quality, background, output format, output
compression and moderation map to tool options. Streaming to the caller, masks,
URL output, multiple outputs and unmapped fields require a native Images route.
Without one, unsupported requests fail before dispatch. A completed upstream
response must contain a single completed image call with valid base64 and a
supported image signature. The client receives Images JSON with `b64_json`
and the upstream usage when available. Collection failures stop retries.

### Group request body rules

A route group's public `body_overrides` is a single object, scoped to its ID.
Submit it on `set_group_access_programs` with the existing revision, operation ID,
group ID, model and enabled flag. Omitting this field preserves it. Sending `{}`
clears it. Do not put credentials in this public configuration.

The gateway resolves aliases and live default groups per caller, projects rules
onto the request's candidates and applies them to each converted JSON body.
Group merges and removals run first. Channel-wide settings, channel model
overrides and wire requirements follow. Selecting a diagnostic provider bypasses
the group. Rules do not modify shared providers or freeze group membership.

Use `{"__remove__":[{"path":"thinking","where":{"type":"disabled"}}]}`
to remove a matching object. Use `{"__remove__":[{"path":"temperature","where":0}]}`
to remove numeric zero, including 0.0. The string "0" is distinct. Paths are
dot-separated. A bare path removes a field unconditionally. Conditions on
arrays filter matching elements. Use `drop_empty` to remove an emptied array.
Routing and transport fields (`model`, `stream`, `service_tier` and
`translation_options`) remain under their dedicated controls.
