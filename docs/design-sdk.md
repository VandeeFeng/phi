# phi-sdk Design

`phi-sdk` is the reusable Agent runtime and public domain layer. It owns execution, Transcript semantics, provider/tool integration, permissions, sandboxing, extensions, Memory/Tape, lifecycle and SDK orchestration.

It is independent of `phi-tui` and `phi-interactive`. The [application boundary](#application-and-protocol-boundary) and [global architecture](design.md) define what stays outside the SDK.

## Public API contract

[lib.rs](../phi-sdk/src/lib.rs) is the compatibility boundary. An item is public only when an external consumer needs it to express intent, supply a stable capability, control an SDK domain service or observe a structured result.

Every public item must pass three tests:

1. **Semantic necessity:** it enables a supported external SDK use case.
2. **Ownership safety:** it cannot bypass instance ownership, governance, security, history reduction or validated replacement.
3. **Contract stability:** it describes a domain concept, not a channel, runner, mutable registry, cache or backend implementation.

Official application use is evidence of a required capability, not permission to expose the mechanism behind it. When a use case is missing, add a narrow semantic operation or immutable observation.

### No-wrapper rule

A facade must narrow authority or stabilize semantics: translate intent, validate candidates, preserve ownership/ordering, return domain facts, or hide synchronization/framework details. A forwarding alias or duplicate DTO with identical semantics is not a useful abstraction.

Define contracts once at their owner; do not expose internals to avoid a wrapper or add package/module abstractions without installation, identity, dependency or validation needs.

### Public and private boundaries

| Domain | Public contract | Private mechanism |
| --- | --- | --- |
| Factory and construction | Phi/builder, declarative intent, validated candidates, operation-specific errors | Provider assembly, resolved registries, runtime collaborators |
| Instance and Manager | Identity, scoped semantic control, views, events, assignment/message observations | Actors, reducers, queues, task maps, reply channels |
| Tools, lifecycle and hooks | Portable declarations, metadata/results, lifecycle boundary contracts, focused typed hooks | Execution context, authority, finalizers, Hook registry/storage |
| Providers and resources | Typed protocol/configuration, catalog snapshots, policy and service operations | Concrete Rig clients/models, caches, permission routing |
| Transcript and context | Durable schema, branch/query operations, submitted content | Provider history conversion, compaction execution, prompt assembly |
| Extensions, MCP, Memory | Domain capabilities, immutable declarations/snapshots, typed outcomes | Lua state, connection leases, graph/store/gate internals |

`factory.rs` owns construction/services, `harness/instance/` execution and observation, `harness/manager/` orchestration, `core/` foundational semantics, and `tools/` declarations and governance. The single-execution loop (iteration, reduction and completion gates) lives in `harness/agentic_loop/`.

[SDK exports](../phi-sdk/src/lib.rs) curate one canonical facade path per contract via explicit re-exports, not wholesale subtrees. Crate-root exports cover primary factory/convenience APIs only; `agent`, `instance`, `manager`, `core` and provider implementation modules are not compatibility paths. Runtime services accept intent without exposing mutable execution collaborators.

Claude Agent SDK informs boundary shape, not a feature checklist or a reason to copy its settings, subprocess or Session infrastructure.

## Rig integration boundary

Phi reuses Rig's low-level model/tool mechanisms without adopting its Agent, lifecycle or conversation ownership.

```text
Phi semantic API and execution policy
  -> private Rig model/tool adapters
  -> Rig provider wires / governed tool execution
  -> provider/tool IO
  -> Phi ordered events and canonical Transcript commit
```

| Rig capability | Phi boundary |
| --- | --- |
| Clients, wires, dialects and streams | Phi projects requests and transient protocol items through private adapters that can reference Rig dialect constants and Codex caller identity. Rig encodes, decodes and assembles streams; Phi projects its own content/events. |
| Dynamic tools and canonical tool result values | Phi's `PortableDynamicTool` narrows authoring to context-free callbacks; reuse Rig result values |
| Contextual tool execution and schema adapters | Phi-owned private ToolSet dispatch under registry/governance |
| AgentRun/AgentRunner/hooks/memory ownership | Not Phi's decision core, lifecycle stack or Session authority |
| Retrieval, RMCP and telemetry primitives | Reuse only for concrete Phi policy without competing registries or content logging by default |

Rig types become public only when they are the intended safe authoring contract. Dependency availability alone justifies no Phi abstraction. Version declarations and concrete adapters belong to [Cargo.toml](../phi-sdk/Cargo.toml), [provider implementation](../phi-sdk/src/provider/mod.rs) and [tool subsystem](../phi-sdk/src/tools/mod.rs).

Private `GenerationModel` dispatches between native models erased to Rig's `DynModel<Completion>` and request-authorized Codex execution, not per provider. Phi owns provider/API/model identity, catalog selection, thinking-level resolution, pricing and output ceilings. Rig supplies default model facts and validates provider controls. Model-independent request preparation performs no authorization or provider I/O.

`CompletionStream` has one drain owner. Agent execution consumes `StreamEvent` deltas and calls `finish()` for final response/error evidence; provisional deltas alone do not establish a completed reply. A terminal response carrying `error` or `aborted` is not success: Messages returns incomplete error evidence, Agent execution rejects completion, and compaction rejects the summary. Provider error classification retains status/body/header evidence, recognizes truncated/stalled streams and transient network, capacity, and throttling failures reported in stream error events, and supplies retry-delay facts; Phi's callers own retry policy.

### Agent-loop ownership rule

See [Harness loop ownership](design-harnes.md#agent-loop-ownership-rule).

### Tool value preservation

Keep output, failure and metadata typed through governance and finalization. At reduction, project one model-visible text result to Transcript, provider history and public events; never stringify early and reconstruct status or persist a competing model payload. File tools compute one typed semantic diff for previews, event details and patch data, not a second application diff or terminal-string parsing. [Provider history projection](#provider-history-projection) governs tool-call identity.

## Error contracts

Factory, Instance build/control, submission, query/stream and delegation errors preserve operation and recovery context. Rust results can retain source chains under stable variants; events expose coarse kinds, available provider status and diagnostic text, never backend types. Provider integration classifies failures and context overflow without consuming source errors. Agent and Messages own mapping and recovery; applications decide presentation. The SDK does not turn every failure into a notification or terminal write, and diagnostic text is not control flow.

`SubmissionDisposition` (Started, Queued, Handled) describes admission, not execution. Query can report typed NotStarted if no streamable turn exists. Tool failures remain results; terminal execution failures use serializable `PhiFailure`.

Agent and Messages share provider diagnostics. For structured errors, prefer the provider message, then fall back to a diagnostic with the error code or HTTP status when available. For terminal responses carrying `error` or `aborted`, use nonblank `error` text or a fixed failure or abort message. Transport diagnostics append the deepest available cause from a bounded chain, preserving error codes present in its text without inferring them from the error kind. Premature stream termination has distinct diagnostics for OpenAI Responses and Codex, based on the selected API rather than the provider name. Diagnostics omit raw response bodies and request headers, redact endpoint URLs and recognized sensitive values, and limit provider detail length. Explicit plan exhaustion reported as HTTP 429 is terminal even in plain text; `usage_limit_reached` alone does not distinguish a resettable limit from an exhausted plan.

### Durable execution failures

`TranscriptEntryKind::Failure { turn_id, failure }` records execution failure independently of assistant content, preserving `PhiFailure` kind, message, provider status, retry facts and optional cancellation reason. `retry_attempts` counts admitted transient retries in the failed Agent turn, excluding the initial request, refused backoffs, and compaction recovery. A live failure from backoff cancellation includes `retry_cancelled` and counts the cancelled wait. Its history entry keeps the original provider failure without either retry field. Turn identity is optional. Partial assistant output remains a separate message; failures without assistant output require no synthetic reply. Tool errors remain ToolResult content.

AgentInstance records TurnFailed facts before event publication and queued dispatch, including failures drained during abort. Execution-pump failures record an Internal failure and publish HistoryChanged for checkpoint/recovery. Failure entries are retained in history, not converted into model messages.

`AgentInstanceSnapshot.latest_error: Option<PhiFailure>` is runtime state. Turn start, cancellation and runtime replacement can clear it without deleting history; reopening history does not restore it. See [persistence](agent/design-agent-runtime.md#application-session-and-persistence), [UI projection](design-interactive.md#event-projection-and-persistence) and [Gateway recovery](design-remote.md#observations-and-recovery).

See [factory/query errors](../phi-sdk/src/factory.rs), [Instance build errors](../phi-sdk/src/harness/instance/builder.rs), [submission errors](../phi-sdk/src/harness/instance/execution/submission.rs), [delegation errors](../phi-sdk/src/harness/instance/execution/delegation.rs), [stream errors](../phi-sdk/src/harness/instance/handle.rs) and [public events](../phi-sdk/src/core/event.rs).

## Harness

See [Harness design](design-harnes.md) for factory/Instance boundaries, loop execution, event reduction, interactions and execution feedback.

## Construction and prepared resources

`Phi` is reusable construction intent, not a live Agent. `PhiRuntimeServices` supplies policy, initial grant seeds and shared infrastructure such as catalogs or MCP connections. Its grant methods affect future candidates only; confirmed runtime grants never flow back into these seeds. `isolated_session()` clears initial grants while retaining policy/infrastructure; it is not required to prevent permission-routing collisions.

Ordinary `PhiBuilder::build()` requires an explicit `ModelDescriptor`, including provider identity. `AgentInstanceBuilder::model(...)` can override it for one candidate under the same canonical provider. Preparation validates against the provider backend, not catalog membership; injected catalogs supply lookup for named specialization, discovery and [Messages](design-messages-api.md).

Explicit `build_model_unselected()` retains model-independent resources and lifecycle without a placeholder provider runtime. Model-bound submissions fail before queue or Transcript mutation.

`AgentInstanceBuilder::definition(...)` applies an Agent definition to one candidate’s base prompt, tool availability and turn limit. It does not register the definition or select its model. Use `PhiBuilder::agent(...)` to register a definition for delegation without changing ordinary execution.

Each build creates a fresh permission checker and fixed interaction routing. `AgentInstanceCandidate::resources()` returns the generation-scoped `AgentRuntimeResources` handle used by execution and application boundaries. Retain that handle for generation-local grants, extensions and Session lifecycle; cloning it shares that generation, not a new candidate. It exposes no raw permission channel and does not register, start or implicitly stop an Agent. See [construction and replacement](design-harnes.md#factory-and-agentinstance-boundaries).

## Transcript and durable effects

Transcript owns the canonical entry tree, selected leaf and cumulative usage. Original entries remain intact; `messages` is not independent history.

Assistant content has one canonical Phi representation. `AssistantExecution` records response/request IDs, reported model, configured/provider thinking levels, observed usage and output-estimation facts. Requested model attribution remains separate from the provider-reported model; response IDs remain separate from content item IDs. Block replay metadata retains supported item IDs, phases, signatures and reasoning payloads, not complete Rig messages, Origin or content/context fingerprints.

Branch selection moves only the in-memory leaf: no entry, configuration event or snapshot. Continuation appends there, preserving other branches. Recorded responses, including partial/error/aborted replies, carry actual provider/model, known source API and optional `switch`. The reducer captures accepted Switch name, thinking, mode and effective mode prompt with response provider/model; identical snapshots reuse a Session-wide ID. SDK does not resolve application Switch definitions; entries without `switch` remain valid. Application persistence reopens at the last appended entry even after checkpoint/finalization, not the navigation cursor. `session_tree` notifications do not automatically append history. See [navigation and recovery](agent/design-agent-runtime.md#navigation-and-recovery).

`effective_context()` validates selected-branch ancestry and applies Compaction/Reset markers through `TranscriptEntry.head`. Compaction retains the suffix beginning at its head and supplies a summary; Reset heads itself, excludes prior model context and supplies optional user-role handoff text. Requests, compaction and token estimates share this projection and canonical entry references. Invalid ancestry or boundaries return errors; context estimates remain separate from cumulative usage. `context_token_counts()` pairs the content estimate with a `ContextUsage` state for the selected provider and model. `Known` uses the latest reusable provider usage plus estimated trailing messages, or falls back to content size. `AwaitingPostCompactionUsage` requires a new valid observation; `Unavailable` means effective context could not be resolved. Neither estimate changes the request budget.

Context edits append branch-local `ContextEdit` facts: `{ target_id, replacement }`, where `null` omits the target from model context and `{ content }` replaces only its content. Targets must be earlier editable messages on the selected branch, never system messages. The latest retained edit wins; Compaction/Reset select the retained range before edits apply. Requests, summaries and token estimates share the projection; source IDs, metadata, raw history and cumulative usage remain unchanged. Injected context keeps its canonical association despite omitted siblings. `AgentInstance::edit_context()` admits idle-only edits; handlers propose execution-time edits through [AgentTurnEnd](design-hook.md#boundary-catalog).

For [provider recovery](design-harnes.md#provider-recovery), the reducer maps an assistant settled with `error` or `length` to its committed source entry, or records an empty interruption. The pipeline locates the reply in projected effective context and collects results with matching call IDs up to the next projected assistant. It resolves all target source IDs before appending omission edits. A request that produced no reply needs no edit. An unresolved assistant identity or source stops recovery with an internal failure.

For assistant replacements, context projection derives protocol metadata from canonical source blocks at the same position, never from replacement-supplied metadata. Unchanged payloads retain source metadata. Changed text retains item identity/phase but loses its signature; changed reasoning/tool calls lose opaque replay metadata. Added or retyped blocks cannot inject protocol signatures. Raw history remains unchanged; this is not a persisted hashing or Rig context-binding contract.

Same-Session `reset_context` preserves identity, entries, branches, cumulative usage, configuration and permissions. Instance rejects running/pending work, waiting tasks and unresolved interactions with Busy, without queueing or aborting input. Successful reset appends a marker, publishes a snapshot and `ContextReset`, and returns a coherent view. It starts no turn and replaces no runtime.

Compaction uses entry-ID boundaries that preserve tool exchanges and User/Context groups. The kept suffix starts at the nearest valid cut point at or after the entry that crosses `keep_recent_tokens`: cut points are user turns and assistant replies, never tool results or injected context, so a budget crossing inside a tool batch summarizes that batch instead of retaining it whole. When the suffix starts at an assistant reply, the turn prefix is summarized separately. It summarizes the previous context preamble and newly compacted content, including reasoning, tools, Agent feedback and Context; tool results are limited and images use text placeholders. Main and specialized execution use the same request-boundary compaction path and selected execution model. Only successful, nonempty, nontruncated output commits a Compaction before the next provider request; original entries remain intact.

For a known model context window, the automatic compaction input limit is the window minus the greater of the configured reserve (including any model-specific override) and the resolved request output limit, with a floor of zero. The SDK uses this calculation for request-budget checks and exposes the resolved limit for [interactive context usage](design-interactive.md#context-usage-context).

Setting `compact.enabled` to `false` bypasses estimated request-budget checks used for automatic compaction and disables compaction-based overflow recovery. The request reaches the provider without automatic summarization; actual provider limits still apply. Manual `/compact` remains available.

```text
Preallocate entry ID -> execute -> finalize durable effect against that ID
  -> emit result -> reducer commits result using the same ID
```

Finalization failure becomes the same tool error seen by the model, history and adapters; see [tool value preservation](#tool-value-preservation).

Branch traversal and representation mechanics belong to [Transcript](../phi-sdk/src/transcript/mod.rs), [history conversion](../phi-sdk/src/context.rs) and [Agentic Loop pipeline](../phi-sdk/src/harness/agentic_loop/pipeline.rs).

## Tool registry

See [tool semantics and boundaries](design-tools.md) for the registration, availability, exposure and authorization layers and their internal/external terminology.

One resolved ToolRegistry supplies availability, provider declarations, dynamic guidance, scheduling metadata, authority, dispatch and the finalization entry point. Its private Rig-backed ToolSet supplies execution/schema, not a separate definition list. `tools/declaration.rs` owns Rust declarations and registration conversion; `policy.rs` settings grammar and availability; `catalog.rs` registration, projections and dispatch; `display.rs` structured adapters. `tools/mod.rs` curates public exports. Built-ins live in `agent/tools/`; the loop owns scheduling/lifecycle, Memory owns its durable effects.

`ToolRule`/`ToolRules` are shared setting values, not executable declarations. The curated `tools` facade exposes their grammar from `tools/policy.rs`; parsing loads no resources and grants no permission. `into_names()` discards patterns for whole-tool selection/removal; `into_allowances()` retains pre-approval patterns. Resource loaders own schemas and source diagnostics, ToolRegistry owns availability, and PermissionRuntime owns invocation decisions. [Frontmatter field contracts](design-interactive.md#prompt-and-agent-tool-settings) use this grammar.

Scalar-boundary validation preserves source locations. Immutable `McpToolContracts::validate_tool_rule` rejects candidate MCP tool names, including unprefixed aliases, without exposing schemas or registries. Application Prompt loading, captured Agent headers and Rust Agent settings use the same contracts; `ContextFiles` excludes invalid file definitions without rereading source files and rejects invalid Rust declarations during candidate preparation. SDK Instance preparation validates and builds from frozen MCP declarations. Resnapshotting retains those declarations; live catalog observation still detects replacement needs.

Registration establishes the catalog; [availability](design-tools.md#2-availability-the-execution-scope) filters discovery, declarations, guidance and dispatch without unregistering tools. Global disable, runtime selection/exclusion and mode restrictions cross owners; Agent selection/exclusion governs Phi tools, delegated tools also require owner availability, and outer-turn removals last until scope retirement. Registration and availability grant no invocation permission; denial does not itself change exposure.

MCP uses the registry's `ToolExposure::{Direct, Deferred, Codemode, Hidden}`; see [MCP](#mcp) for discovery and loading.

`AgentInstance::get_all_tools()` returns an owned `tools::ToolInfo` snapshot from the accepted Agent runtime, not the `Phi` factory or a provider request's active tool list. It includes available direct and known deferred or Codemode tools, with names, descriptions, input parameters, optional `outputSchema`, prompt guidelines, namespace, and exposure. It excludes hidden or unavailable tools and returns an empty list for a model-unselected instance. It can read reusable MCP metadata but cannot start connections, load tools for the model, or grant authority. Codemode lookup and ToolSearch share the registry but retain their own discovery and execution projections.

[Pi v1.10.0 `AgentSession.getAllTools()`](https://github.com/earendil-works/pi/blob/v1.10.0/packages/coding-agent/src/core/agent-session.ts) is the reference for including output schemas in the metadata view. Phi exposes an owned Rust DTO on the live instance rather than a general extension registry or a tool activation API.

Rust declarations use context-free portable tool contracts, with optional guidance/scheduling metadata. SDK wraps invocation in governance; authoring does not expose registry, permission runtime, finalizers or mutable Agent context. In-process Rust implementations must be trusted by the embedding application: invocation permission does not sandbox arbitrary Rust code.

### Ownership and governance

Phi-owned tools use Phi policy/security. Delegated extension tools retain scoped owner authority for capability availability and calls; owner admission is distinct from invocation permission. Cross-extension collisions fail; explicit override owns the entire replacement contract. Storage backend replacement semantics do not replace Phi admission rules.

### Tool-call lifecycle

```text
Provider tool call -> validate arguments
  ├─ invalid arguments ──────────────────────────> immediate error result
  └─ concurrent PreToolUse -> ordered merge
       ├─ hook denial ──────────────────────────> immediate error result
       └─ proceed -> resolve tool and govern dispatch of final input
            ├─ success -> finalize outer result if applicable
            │    ├─ success ────────────────────> PostToolUse
            │    └─ finalization failure ───────> PostToolUseFailure
            └─ dispatch failure ────────────────> PostToolUseFailure
  All outer results -> history reduction
```

Each handler receives the same boundary input. Outcomes merge in registration order after handlers complete; denial blocks the tool invocation, not the other handlers. Allow/defer still passes normal authorization and sandbox enforcement. Lua converts dynamic values at its boundary, not inside the public Rust hook contract.

Implementation: [tool declarations](../phi-sdk/src/tools/declaration.rs), [catalog and governed execution](../phi-sdk/src/tools/catalog.rs) and [loop tool execution](../phi-sdk/src/harness/agentic_loop/tools.rs).

## Agent modes

Default and Plan are SDK execution modes, distinct from responsibility roles and AgentDefinition specialization. The active mode applies to subagents and can only narrow Agent tool policy.

Default adds no restrictions. Plan denies canonical Write/Edit in provider visibility and final dispatch. Bash remains subject to permission settings; read-only Bash guidance is a prompt policy, not filesystem isolation.

Mode-prompt override replaces only the mode-specific prompt, never the SDK base prompt. A full Plan override replaces its default guidance without hidden appended guards; the hard guarantee remains its denied edit tools. Settings allowlists cannot restore filtered tools. See [Agent configuration/modes](../phi-sdk/src/config.rs) and [tool availability policy](../phi-sdk/src/tools/policy.rs).

## Permission and sandbox model

The private checker/runtime resolves Allow/Ask/Deny through scoped interactions. Built-ins, Tape and trusted extension processes use the same policy. An interaction answer confirms that the runtime applied the decision; a closed reply or missing application confirmation cannot report an applied grant. Noninteractive Ask follows explicit policy or fails closed, without creating an interaction or an Always grant. Permission approval is independent of [registry filtering](#tool-registry), capability/Manager authority, sandbox and protected-root checks; neither approval nor Yolo restores removed tools.

One resolved yolo/ask/allow/deny mode supplies unmatched-operation policy, without implicit rm/external-directory/manual rules. Yolo bypasses user permission rules only. Otherwise explicit matches use Deny > Ask > Allow; durable grants and outer-turn allowances resolve Ask, never explicit or fallback Deny. Allowances share the generic/path/Bash/typed-command decision core without mutating Session allowlists. Bare-tool allowance covers all inputs, including paths and multiline text; patterned allowances retain original/transformed evidence checks.

Sandbox validates configured paths and must not fall back to unrelated writable directories. A role, Skill, rewritten argument or ordinary Agent message is not permission evidence.

Applications select protected roots; SDK enforces them independently of permission approval. Phi's root/trust policy and trusted Memory write paths follow [application write protection](agent/design-agent-runtime.md#configuration-write-access), not a second SDK exception matrix. These guards do not provide complete filesystem/process isolation; inode aliases and external path races remain limitations.

### Bash analysis

Command analysis conservatively collects visible operations, including composed shell execution, and treats dynamic/unbounded forms as ambiguous rather than fabricating matches. Known wrappers can be peeled without claiming arbitrary scripts are safe.

Original and transformed Bash evidence are both evaluated using the stricter result. Direct extension argv is structural; only explicit shell execution enters shell analysis.

See [permission runtime](../phi-sdk/src/permission/runtime.rs), [shell analysis](../phi-sdk/src/permission/shell.rs), [command requests](../phi-sdk/src/permission/command.rs), and [sandbox](../phi-sdk/src/sandbox.rs).

### Bash output capture

Bash captures stdout and stderr in memory. Capture spills to a temporary file when raw or decoded output exceeds 50 KiB or the line count exceeds 2,000. The file contains all captured bytes. Background handoff uses the same capture. Background startup and handoff receipts carry the execution ID and completion policy. `BashExecution::output_path` identifies the spill file when one exists. The SDK records the path for background-managed executions even if they are still running, so Session recovery can report it without inferring a terminal outcome.

A truncated tool result contains the final complete lines or the UTF-8-safe suffix of an oversized final line. The Bash tool formats a notice with the line range or partial-line sizes and the full-output path. `ToolOutputDetails` carries the structured truncation data and path. A nonzero exit appends its status and marks the tool result as failed.

When Bash stops, the execution layer keeps the reason separate from captured output so that execution records do not duplicate the preview. The foreground Bash tool combines the preview, any spill notice and the reason only when returning a failed tool result. Background feedback keeps the reason in `error` and the preview and any spill notice in `output`; the launch receipt stays unchanged. When an explicit stop takes effect, it records `UserCancelled` (`stop_reason: "user_cancelled"` in background feedback). A late stop request does not reclassify a completed or failed command. A turn-scoped abort retires the runner, then notifies the matching foreground Bash workers of invocation interruption. Background Bash and independent user shells are outside that scope.

Codemode receives structured Bash output and the exit code. `truncated` indicates incomplete script output. The result includes `full_output_path` when script output is incomplete and a spill path is known.

`AgentInstance::read_bash_output` reads the bounded byte tail of a retained execution. A stopped actor requires a recorded spill file for this query.

### Bash execution timing

Managed Bash emits `PhiEvent::ToolExecutionTiming` after successful process spawn, keyed by tool-call ID. `started_at` is a UTC timestamp for live observation and `duration_ms` is initially `None`. The final duration uses a monotonic clock from spawn to foreground execution completion (including cleanup on stop), or to a successful background handoff. Permission and pre-spawn setup are excluded; an unstarted call emits no timing. Background process completion does not revise the handoff duration.

`LiveToolSnapshot.started_at` restores a live display clock. Timing events are transient and are not replayed from the Transcript. The handoff duration is not a full process lifetime.

## Provider protocols and reasoning

### Client construction

Provider identity, adapter and wire protocol are distinct. Custom providers explicitly select a supported protocol through typed configuration, not injected Rig clients/runtimes. Agent preparation, standalone Messages and model discovery share `build_client` with independent HTTP retry budgets; discovery passes zero. Client construction resolves credentials without exposing values in catalog diagnostics or Session metadata. Missing static keys do not by themselves fail construction: Ollama accepts an optional key, and OpenAI-compatible endpoints determine whether a key is required.

Catalog updates validate and replace one source partition at a time, then atomically persist before publishing immutable snapshots. A successful refresh removes entries absent from that source; a failed refresh keeps its last valid models. See [models](../phi-sdk/src/models/) and [provider integration](../phi-sdk/src/provider/mod.rs).

### Telemetry Guard

The SDK checks model requests before dispatch, not tool execution or network traffic. Keywords are case-sensitive literal substrings; blank entries are ignored. The default is `strict` with an empty list.

Scope follows content provenance, not the provider role. Submitted prompts (including user-invoked Skills and custom slash command expansions), their attachments, and Agent feedback are exempt. Injected context, replayed compaction summaries, and tool results are checked even inside user-role messages. Auto and manual compaction check generated history and previous summaries before joining the prompt; submitted text, Agent feedback, and manual focus instructions remain exempt.

- `strict` (alias `on`): block without retry; Agent sessions show an error and record the failure in history.
- `replace`: replace the matched content unit (such as a text reply or tool result) with `[redacted]`, warn locally, and add a model-facing notice without the keywords. Preserve local history and unrelated request content. Block if replacement would break protocol identity.
- `warn`: warn and send unchanged. `log`: log and send unchanged. `off`: skip inspection.

Local `warn` and `replace` notices list matched keywords as `[keyword1 keyword2]`, without including request content. See [application settings precedence](design-interactive.md#settings-ownership).

### HTTP status retries

Agent and standalone Messages share the SDK transport retry loop for streaming OpenAI Responses and Chat Completions, Anthropic Messages, and Codex SSE. Retries default to zero. Agent configuration uses `RuntimeConfig.max_provider_http_retries`; standalone Messages uses `MessagesOptions::with_max_http_retries`. Neither changes the [Agent recovery budget](design-harnes.md#provider-recovery).

Only an unsuccessful HTTP status can admit a replay. Codex SSE admits 429, 500, 502, 503, and 504; the OpenAI and Anthropic paths admit 408, 409, 429, and 5xx. A Codex 429 is eligible at this layer regardless of its error code. Return the first successful response stream or the final error. No retry after delivery, for an error without HTTP status, or for a local response-limit failure. Unary requests and compaction do not use this retry loop.

Prefer a valid `retry-after-ms`, then `retry-after` (seconds or date). A provider wait over 60 seconds returns the original error without replay. Without a valid hint, wait 1 second and double per retry, capped at 60 seconds. These waits belong to transport; they do not emit Agent backoff events or create assistant/Transcript entries.

### Anthropic prompt caching

Agent generation and standalone Messages share the provider-level `promptCache` object in `models.json`. Only `anthropic-messages` supports it, including custom gateways. `mode` defaults to `automatic`; `ttl` defaults to `5m`, can request `1h`, or can be `off` to omit all markers regardless of mode. Compaction remains uncached.

- `automatic`: Rig sends only a top-level `cache_control`; the provider chooses the last cacheable block.
- `explicit`: Rig marks the final active tool and final top-level system block when present. Phi moves the top-level marker to the last block only when the final wire message is `user` or `system` and ends in `text`, `image`, or `tool_result`. It does not search backward or leave a top-level marker.

Rig can keep dynamic system context in the conversation on supported models; otherwise it folds it into the top-level system prompt. A breakpoint cannot preserve a prefix whose content changes. Cache reads and writes still count toward the context window.

If a cache-enabled Anthropic Messages streaming request gets an HTTP 400 that explicitly rejects a request `cache_control` field before any stream item, the shared generation path resends once with Rig retention set to `None`. Unrelated 400s and errors after a stream item do not trigger this fallback. The Agent records an interactive warning; standalone Messages logs it. Both suggest setting `promptCache.ttl` to `off` for that provider. The fallback does not change configuration or consume an Agent retry. The resend outcome follows normal success or failure handling.

#### Planned: stable Anthropic cache prefixes

Two follow-up changes will preserve the request prefix where supported. Neither is implemented yet:

1. **Native tool changes.** Keep the initial top-level `tools` stable and send later additions, redefinitions, and removals as `tool_addition` and `tool_removal` blocks. Put tool-dependent prompt text that changes with exposure in conversation-level `system` updates rather than rewriting the top-level `system`. Derive both from the same resolved `ToolRegistry`; exposure does not grant invocation permission.
2. **Per-turn effort.** Keep top-level `output_config.effort` stable and encode the effective effort for each reply in conversation-level updates. Replay the recorded historical effort, not the current setting. Disabling thinking remains separate from changing effort.

Phi will record tool exposure and effective effort as branch-local Transcript facts, not as Rig messages or wire payloads. Do not reconstruct past tool definitions from the current registry or guess missing historical facts. Rig will own capability checks and wire encoding. Gate each feature independently on model and endpoint support; otherwise keep sending the current tool list and request-level effort for the unsupported feature. Message Threads are out of scope; requests continue to send the full projected history.

### Codex Responses transport

The authorized model owns a WebSocket cache and sticky SSE fallback; neither enters Transcript. Reuse requires the same endpoint and handshake headers, with a five-minute idle expiry and a 45-minute maximum age for reuse. Concurrent requests use temporary sockets when the cached socket is busy. Before sending on a cached socket, a nonblocking check replaces connections already known to be closed or unusable. A replacement starts with full context and does not itself activate SSE fallback.

Phi adapts pi v1.7.0's [socket reuse and busy-cache handling](https://github.com/earendil-works/pi/blob/v1.7.0/packages/ai/src/api/openai-codex-responses.ts#L1173-L1268), [exact-prefix delta requests](https://github.com/earendil-works/pi/blob/v1.7.0/packages/ai/src/api/openai-codex-responses.ts#L1445-L1497), and [separate reconnect allowances, sticky fallback, and SSE compression](https://github.com/earendil-works/pi/blob/v1.7.0/packages/ai/src/api/openai-codex-responses.ts#L313-L403). Phi keeps cache ownership on the authorized model and restricts missing-continuation replay to before substantive output.

Delta requests require unchanged request options and an exact input prefix matching the previous full request plus its replayable assistant output. Otherwise send full context. The transport ignores late `response.done` events for the previous response. Missing continuation gets one reconnect before substantive output; connection-limit rejection gets a separate allowance before the first accepted event. Request JSON and handshake headers are prepared once per connection acquisition, and each reconnect discards the rejected socket. The intended recovery is a fresh socket with full context; a retry from a temporary socket can currently reacquire the primary cache if it becomes available. An exhausted pre-event connection-limit allowance falls back to SSE. These are provider-local recoveries, not HTTP status retries or [Agent retries](design-harnes.md#provider-recovery).

Keep `OpenAI-Beta: responses_websockets=2026-02-06` on the Codex WebSocket upgrade request, including reconnects. This is the Codex handshake header, not an SSE or generic OpenAI Responses setting. See the official Codex [header value](https://github.com/openai/codex/blob/8b2a4a40a9fd10b7371ceaaf4d9b3d2cdcdef4df/codex-rs/core/src/client.rs#L185) and [handshake construction](https://github.com/openai/codex/blob/8b2a4a40a9fd10b7371ceaaf4d9b3d2cdcdef4df/codex-rs/core/src/client.rs#L1725-L1743).

The handshake deadline is 15 seconds; writing `response.create` is bounded to 30 seconds. A failed or timed-out write retires the socket. Delivery is unknown, so transport neither replays that request nor marks the model SSE-only. An eligible connection or read failure before the first event can fall back to SSE for the same request. A read failure after streaming starts propagates without replay and selects SSE for later requests. Protocol errors, budget exhaustion, and other provider rejections do not by themselves trigger fallback. WebSocket event reads and SSE header/body reads have a five-minute idle timeout.

Rig owns request encoding and response decoding. The Codex adapter maps `response.done` to `response.completed` on both transports and sends the full request on SSE, compressed with zstd when smaller. [Messages response budgeting](design-messages-api.md#resource-limits) applies only to explicitly bounded standalone Messages calls.

### Codex authorization

Phi owns a 30×24-hour subscription lease independent of Rig token expiry. Every streaming and non-streaming request (including compaction and specialized Agents) checks persisted authorization before Rig credential maintenance and again before publishing refreshed credentials. Rig owns refresh and account resolution; ordinary requests disable device-flow fallback. Explicit trusted local login starts with an empty candidate to force fresh authentication; only successful publication starts a new lease.

Each provider auth file atomically stores a versioned lease and credentials together. Lease start/deadline survive refresh, runtime reconstruction, reload and reconnect; persisted last-check time rejects clock rollback until the clock recovers or a new local login succeeds. Missing, malformed, legacy or expired authorization fails closed, without migration to a new lease. Already issued requests may finish after expiry.

[OAuth locking](../phi-sdk/src/provider/auth.rs) follows pi's `proper-lockfile` pattern: atomic `mkdir` acquires an empty provider-scoped `.json.lock/` directory, and its owner refreshes the directory mtime every 15 seconds. On acquisition, a directory whose mtime is more than 30 seconds old is rechecked before removal, so orphan locks can be recovered without manual cleanup. The acquisition wait is cancellable and independently bounded to 30 seconds. The heartbeat checks the recorded mtime and, on Unix, directory identity before updating the held directory. A missing or changed lock compromises ownership; transient heartbeat I/O failures retry every second up to the stale threshold.

Both credential writes and lock release check that the lock is still owned and fresh. Rig writes only a private candidate; failure or cancellation discards it, and atomic rename commits complete credentials plus lease. A directory-sync failure after that commit is a durability warning, not a failed-login rollback. Ownership checks and subsequent filesystem operations are separate calls; this protocol does not guarantee protection against filesystem races or assume a trusted wall clock.

### Model capabilities and accounting

Input capability, usage/cost identity and output limit derive from the accepted model descriptor. See [construction and prepared resources](#construction-and-prepared-resources) for Agent model validation. `reasoning` is a model capability flag, not a request setting. Non-reasoning models offer only `off`, which sends no reasoning control. On reasoning models, `thinking_level_map` (`thinkingLevelMap` in `models.json`) maps Phi levels to reasoning controls; `null` hides a level, and overrides merge per level. A nonempty map takes precedence over Rig’s catalog choices: missing entries use their own names for `off` through `high`, while `xhigh` and `max` require explicit mappings. An empty map uses Rig’s listed choices when known, otherwise `off` through `high`. Codex catalog entries derive their maps from the source’s advertised efforts. Subagent model selection repeats validation, not inherited backend guesses.

Provider usage observation preserves Rig's optional counters, distinguishing unknown fields from reported zero. Phi's accounting conventions are: Anthropic input excludes cache tokens, and Gemini output excludes separately reported reasoning tokens; bounded native response fields supplement those conversions. Messages projects these observations without token estimates and reports cost only with sufficient counts and known rates. Agent Transcript accounting retains its numeric defaults and text-based output fallback. Both paths use the existing model cost formula; provider observation never adds token estimates.

Submitted images are first-class prompt content. Local files snapshot before submission; MIME/data/capability and decoded-size validation precede hooks/history mutation. Provider-neutral user and assistant image content persists and replays without dependence on mutable local paths or UI decoding.

Reasoning requests use Rig `GenerationOptions::reasoning` and typed OpenAI Responses extension options. Phi uses one resolver for level availability and request preparation; explicit selection overrides configured OpenAI effort. Direct SDK requests reject unsupported levels rather than adjusting them. Rig encodes the resolved typed controls and retains wire validation. Codex reasoning extension fields serialize from Rig's typed Responses options into `additional_params` because its ChatGPT extension has no setters for them; effort still uses portable options. Configured thinking intent remains separate from provider-reported reasoning effort; missing reported effort stays unknown. Final assistant content retains provider-neutral reasoning identity/metadata; provisional deltas are not history truth.

### Provider history projection

Requests use the canonical Transcript's selected branch after `effective_context()` applies Compaction/Reset boundaries. `convert_history_for_target()` projects it for the accepted provider/API/model, including compaction retries. `ProviderHistoryPolicy` handles provider-specific images afterward. Target-free `convert_history()` remains a generic view, not the request path.

Direct SDK assistant writes require an API argument; missing historical API never counts as a match. Phi maps canonical replay facts to the actual Rig wire identity, including compatible-provider dialects. Rig Origin stays in request/response adaptation; Phi does not recreate Rig fingerprints. Display/event IDs never substitute for missing provider IDs, and Phi tool-call correlation IDs are distinct from provider call/item IDs.

Complete responses with an exact provider/API/model match retain protocol identity and eligible reasoning metadata. Mismatched and `error`/`aborted`/`unknown` responses retain visible content and drop protocol identity and opaque reasoning data. When stripping protocol identity, Anthropic requests omit reasoning instead of rendering it as text; other targets still render nonempty reasoning as text. For a matching complete Anthropic response, only thinking with a nonempty signature or redacted thinking with a nonempty payload is eligible for replay. Partial responses are not discarded. Rig may assign request-local IDs to rebuilt Responses assistant text; these are not persisted provider identity. Phi neither fabricates `msg_` IDs nor infers origin from prefixes.

Request projection correlates tool results with their calls, including recurring IDs. Calls without native provider identity use target-specific ID rules owned by provider conversion; changed IDs use deterministic hash suffixes and request-local collision checks. Calls and results share the mapping. Native replay identities remain unchanged; optional wire IDs omitted by Rig are not fabricated.

Unanswered calls receive request-only `No result provided` results before the next assistant/user message or request end. Intervening system messages follow the completed exchange; orphan or duplicate results are omitted from requests, including after context edits remove calls. These repairs neither mutate Transcript nor execute tools. Gateway history remains a display projection, not replay authority. See [history projection](../phi-sdk/src/context.rs), [provider conversion](../phi-sdk/src/provider/generation.rs), [streaming](../phi-sdk/src/harness/agentic_loop/runner.rs) and [reduction](../phi-sdk/src/core/reducer.rs).

## Lifecycle model

Lifecycle names boundaries reached by execution/application owners, independently of registered hooks. `phi_sdk::lifecycle` exposes their events, reasons and accepted outcomes; `phi_sdk::hooks` exposes typed registrations, callback errors/results, notices and timing. Generic registries, handlers and emitters remain private.

Hooks execute independent extension handlers and return event-specific outcomes; hosts apply them and retain the main execution flow and canonical history ownership. Registrations retain owner/lifetime, event and matcher groups; each handler has its own condition, optional timeout and boolean `once` (default `false`). `once: true` consumes its one execution attempt at invocation start, independent of output acceptance. There is no public frequency/scope policy or generic execution field; readiness and background timing belong to their lifecycle boundaries. Context insertion is an outcome, not a handler type or a second invocation-accounting mechanism. Memory uses ordinary one-shot and repeatable handlers.

See [Hook design](design-hook.md) for architecture, handler contracts, `once` lifetime, boundary catalog, concurrent reduction, input preparation, failure policy, completion gates and Session hook tasks. Application transition policy remains in [Agent runtime design](agent/design-agent-runtime.md#lifecycle-and-adapter-policy).

## Extensions

MCP and Lua are always compiled; runtime configuration controls activation/loading. `RuntimeConfig.extensions` holds typed `ExtensionConfig` (`disabled`, `memory: Option<MemoryConfig>`, `codemode: CodemodeConfig`); each extension owns its fields and defaults.

- `is_enabled` is nonmutating: `disabled` wins; otherwise Memory uses its flag (enabled when absent), Codemode its flag (disabled by default), and MCP is enabled. Enablement alone supplies neither a bound MCP manager nor configured Memory tools or Skills.
- `resolve` applies exclusions idempotently after application/SDK overrides and before resource preparation. It disables Codemode and materializes disabled Memory config as needed without discarding other options. MCP service binding uses the same enablement query. [Application settings](design-interactive.md#settings-ownership) own format, scoped merging and feature-block parsing.

Each candidate creates an independent Lua VM from captured source content and canonical source paths, without rereading files or inheriting another VM's mutable state. Registrations and keybinding identities derive from that candidate VM. One prepared extension generation supplies tools, hooks, commands, keybindings and display handlers. Ordinary extension processes share the permission runtime of built-ins, Tape, MCP, Task and teammate operations; Hook activation and process authority follow the [host policy contract](design-hook.md#workspace-trust-and-process-authority). Application runtime retains the candidate's matching resource for application-boundary operations. Serializing declarations does not expose the VM or executable registry to clients.

Builtin extensions aggregate delegated-tool restrictions through an internal extension policy entry point; execution hosts do not call Memory policy directly. Restrictions remain independent of capability activation. `extension::builtin_skills` returns bundled Skill names and availability from captured runtime configuration, including disabled declarations so applications can retire owned links. Each extension owns its Skill eligibility; applications own discovery, loading, priority, link reconciliation and diagnostics. Undeclared bundled Skills retain default availability, and user-owned resources remain untouched.

Rust consumers compose focused builder methods. Applications inspect immutable adapter declarations and use explicit semantic boundary operations, not a generic lifecycle bus. Failed load/reload preserves active generation and bindings.

### Lua API design: explicit exports of Phi capabilities

Lua extensions use the same Phi capability contracts as the host. Phi owns the operation, policy and lifecycle; the Lua adapter binds the capability, converts arguments and results, and invokes the existing operation.

- **Export is opt-in per member.** A source-level [`lua_export!`](../phi-sdk/src/utils/lua.rs) declaration selects a method, synchronous or asynchronous callback, or constant for exposure in a specific Lua table. The declared Rust identifier supplies the Lua key. Rust visibility alone exposes nothing to Lua.
- **The host chooses where and when an export is available.** Each source file gets `phi.register_*` while it is evaluated to declare tools, hooks, commands, keybindings and presentation. Registrations are stored in the VM's private registry; registration functions expire when that file finishes loading. The host supplies callback capabilities through the handler-specific `ctx`.
- **Export and authorization are separate.** An export defines a Lua entry point. The host binds it to the relevant generation and invocation, and the underlying Phi operation enforces its own preconditions and policy. For example, `ctx.session.id()` uses an exported `ExtensionSessionMetadata` accessor, and `ctx.agent.submit(...)` forwards to the bound `ExtensionPromptSubmitter`.

See the [Lua API reference](../examples/SKILLS/extension-builder/references/api.md) for extension API signatures.

Command invocations can receive a scoped `ExtensionPromptSubmitter`. Lua exposes it as `ctx.agent.submit`: complete text enters ordinary Instance submission with Extension source, preserving input preparation, dispatch, tool governance and canonical User history. Application runtime binds the target and generation; Lua cannot select another instance or retain the capability after the handler exits. Default delivery starts only when idle; explicit Steer/Follow-up reuse existing Instance admission. Extension-generated text is not Tape keyword consent. See [extension authoring](../examples/extensions/README.md#submit-a-message-from-a-command).

Extension process effects require trusted source, declared executable/context, command permission and sandbox policy together. Permission can restrict a capability, never expand it. Capabilities are invocation-scoped; display handlers stay side-effect free. See [extension implementation](../phi-sdk/src/extension/).

### Lua Session access

A host can bind separate metadata and history readers to a Lua generation. Bound commands and tools opting in with `session_metadata = true` receive a metadata snapshot through `ctx.session`: `id()`, `name()`, `file()`, `directory()` and `entry_count()`. Missing names or files return `nil`. AgentInstance counts canonical entries without copying the Transcript. Hooks, keybindings and unbound invocations have no `ctx.session`.

Only command contexts supply `ctx.session.entries()`. It reads live history on demand, and a retained getter stops working when the invocation ends or is cancelled. It returns a copy, not mutable access to the Transcript. Commands and tools share the generation VM, so already-returned Lua data is not isolated. See [extension authoring](../examples/extensions/README.md#read-the-current-session).

## MCP

MCP is an optional registry capability, not an `MCP` model tool. Contracts capture [`exposure`/`toolExposure`](design-tools.md#unified-mcp-policy): Hidden withdraws all Agent access; ToolSearch loads Deferred tools for direct declarations on the selected history branch. [MCP connection policy](design-tools.md#mcp-connection-policy) defines Direct startup, scoped discovery, and load restoration. [Codemode](design-tools.md#tool-composition) starts from known declarations and discovers cold deferred tools only at a scoped lookup or call. Activation, discovery-tool availability, exposure and invocation permission are separate: removing ToolSearch neither stops connections nor withdraws loaded declarations. Delegated capability availability fails closed when matching metadata/settings remove authority.

Connection pooling and reusable metadata stay private behind McpClientManager. Instance-specific permission grants, elicitation and replies cannot cross Session routing. Accepting elicitation answers server-requested input; it grants no invocation permission. Direct and Codemode calls share semantic MCP authorization and remain subject to dedicated capability/transport checks that Yolo cannot bypass. Transient metadata is valid only for its active connection generation. Cancellation closes pending elicitation so the broker can prune requests without a fabricated answer.

Background initialization is idempotent per pool; candidate handles freeze direct and deferred tool contracts, not pooled metadata or invocation authority. Snapshots/events report changes for [application contract acceptance](agent/design-agent-runtime.md#mcp-runtime-contracts).

The shared local metadata cache stores fresh public lists for compatible, eligible configurations. A successful `tools/list` with no usable TTL, including an explicit zero, gets a seven-day public local tool-definition snapshot. A positive TTL retains its effective scope. This fallback does not apply to resource or prompt lists and does not cache protocol responses. Command configurations with explicit environment entries and URL configurations with headers or authentication are excluded from persistence. Serialized per-server writes replace the target entry, prune expired and non-public lists, and preserve reusable entries for other servers. Writers verify the lock file's identity after acquisition and unlink it while still holding the lock. Cache loads make a nonblocking attempt to clean up idle lock files without rewriting the cache.

Command transports use the complete runtime Sandbox; configured cwd does not expand writable mounts. Applications bind before eager startup, SDK Instance construction before tool use; standalone manager operations remain explicit trusted access. Pools require equal execution environments and transport policies. Rebinding creates an independent pool using only TTL-valid persisted metadata, not another connection's private metadata/authority.

SDK enforces an application-selected typed transport policy independently of Sandbox, before network or cached-tool use; it does not infer remote mode. URL-server filesystem effects cannot be contained by the client Sandbox. See [application policy](agent/design-agent-runtime.md#configuration-write-access) and [MCP implementation](../phi-sdk/src/extension/mcp/).

## Memory and Tape

Markdown memories and anchor JSONL are canonical. MemoryService lazily reconciles a deterministic materialized graph; that graph is a rebuildable read model, never a mutation source. Memory is a builtin extension under `extension/memory/`. External consumers use `phi_sdk::extension::memory`, not stores/Git/gate internals.

`MemoryHooks` registers ordinary SessionStart/SessionEnd, UserPromptSubmit and PromptContext handlers. Git synchronization and context injection are separate operations:

| Memory configuration | Default | Execution |
| --- | --- | --- |
| `hooks.sessionStart` | `["pull"]` | SessionStart; in-process New/Resume skips these actions |
| `hooks.sessionEnd` | `[]` | SessionEnd |
| `hooks.userPromptSubmit` | `[]` | Each non-delegated submission, before expansion and PromptContext |

Each list accepts `pull`/`push` in declaration order. Startup actions remain at SessionStart; configuring submission actions does not move or replace them. Hosts choose blocking startup or `background_startup()` readiness, which input preparation awaits. Submission actions may complete even when input is later handled or rejected. Git failures return notices; a UserPromptSubmit callback timeout prevents admission under the ordinary Hook failure policy.

UserPromptSubmit also strips an original `/memory-inject`. PromptContext selects context from transformed/expanded text through one automatic `once: true` handler and a separate repeatable explicit handler. Synchronization-before-retrieval follows host stages, not sibling registration order. Context building and Tape activity precomputation run on the blocking pool on demand, not in an application startup cache. Candidate validation or restored-history painting must not require eager Memory materialization.

Git fetch/clone/push retry recognized transient transport failures up to three total attempts with bounded delays. Classification stays at the raw Git process boundary with deterministic diagnostic locale; unknown errors, authentication/configuration failures, conflicts and local Git operations are not retried. Local parsing, context building and precomputation also run without retries.

Automatic context injection requires `injection: "message-append"`; omitted or `false` disables it without disabling Memory tools or prompt synchronization. Its first eligible handler invocation consumes the one-shot allowance even on empty content, error, timeout, cancellation after start or discarded/rejected contributions. Recovery may warn but never rearms it. Reset, compaction and navigation do not reopen it; reload preserves continuing handler state and a new Instance starts fresh. `/memory-inject [prompt]` independently rebuilds context on each explicit request regardless of automatic settings or prior use; it does not consume the automatic handler's allowance. An omitted prompt provides no selection query. Memory callbacks use shared Hook deadlines. Explicit unavailable/disabled/failed injection rejects preparation. Memory injection never mutates the runtime system prompt. Delegated children receive neither automatic injection, per-submission synchronization nor keyword permission; permitted read-only retrieval remains available. Typed injection notices describe source, item count and explicit intent, not rendered-tag parsing.

Hosts may set `MemoryHooks::context_path_policy` to exclude paths from generated Static and Tape context, including explicit inclusions. The SDK adds no host-specific exclusions by default. This callback does not change Memory tool permissions or storage.

Smart selection combines source-validated graph state with recent file activity as transient evidence and uses one canonical query ordering. Prompt-time precomputation does not persist a frozen candidate list. Retrieval materialization is best-effort; explicit refresh/reset remains strict. Derived paths/scores and activity ranges are not canonical persisted state.

Anchor metadata owns workspace and Git checkpoint identity. See [hooks](../phi-sdk/src/extension/memory/hooks.rs), [Memory service](../phi-sdk/src/extension/memory/service.rs), [graph](../phi-sdk/src/extension/memory/graph/), and [Memory/Tape domain designs](memory/).

### Tape mutation

`TapeMutationGate` owns authorization and staging under configured policy, Session state and PermissionRuntime. Memory's private `runtime.rs` owns the service, Tape state and keyword evidence; Agent options and Instance execution carry only opaque `MemorySession`, `MemorySubmission` and `MemoryDispatch` handles. This contract is local to Memory, not a generic extension lifecycle or the Hook `once` counter.

- **Prepare:** derive candidates from original user-authored input before expansion or rewrites; `PromptContext` contributes instructions.
- **Admit:** only Started/Queued records deduplication signatures; handled, rejected or cancelled preparation leaves retries eligible.
- **Dispatch and finalize:** activate evidence at actual dispatch, scoped to the exact generated anchor for that turn; consume it only after durable finalization. Manual mutation uses ordinary permission; read-only actions remain distinct.

Turn completion/abort clears ephemeral keyword evidence. Model-composed tasks, definitions and role claims cannot create it. Original user-authored `@agent` input follows the master's normal preparation; child generated text does not. Delegated mutation/mixed-write tools remain denied.

Mutations finalize against the real preallocated Transcript entry ID, never Session ID. See [gate](../phi-sdk/src/extension/memory/tape/gate.rs) and [transaction/finalization](../phi-sdk/src/extension/memory/tape/transaction.rs).

## Agent orchestration API

[AgentManager](design-harnes.md#agent-orchestration-api) owns cross-instance membership, admission and coordination; direct SDK consumers and model tool adapters use the same semantic API without sharing authority. Execution and history remain in each registered Instance.

### Subagents

AgentDefinition describes specialization, model intent, generic tool policy and turn limits, not instance authority, Team membership or UI metadata. Rust declarations and Markdown resources share validation, while Markdown loading reports per-file failures and retains valid definitions. Root/path ordering gives deterministic priority; direct declarations cannot silently override duplicates. Environment/model/tool availability validates at runtime, not declaration load.

Markdown field semantics and diagnostics follow [Prompt and Agent tool settings](design-interactive.md#prompt-and-agent-tool-settings); shared parsing and candidate validation follow [Tool registry](#tool-registry).

Each child uses independent instance execution and history. Manager resolves `AgentSpawnRequest.mode` and the caller's accepted `RuntimeConfig.agent_background` into an effective `AgentCreation.mode` at admission; see [delegation mode rules](agent/design-parallel-agent.md#foreground-and-background-delegation). Direct SDK spawn methods return creation facts in either mode; consumers await child completion separately.

`@agent` remains asynchronous: it is a constrained master turn, not an adapter spawn path. Its directed batch contains exactly one Agent call and stops at admission; absent, wrong-name or duplicate delegation fails visibly. Retained assignment, fallback tools, retries or directory downgrades cannot satisfy required named creation. Worktree setup is separate. See [definitions/catalog](../phi-sdk/src/agent/custom.rs) and [directed admission tests](../phi-sdk/src/harness/tests/delegation.rs).

SubagentPreparation returns a complete candidate and staged association, not task identity or startup authority. Association receives the registered idle instance; Manager starts only after it succeeds. Rejection/cancellation/abandonment compensates captured registration and association without removing a reused identity. Application runtime supplies config/resources/persistence, not another scheduler.

The child actor publishes an immutable initial result before queued follow-up execution. Later ordinary subagent answers or errors return automatically to the creator; later teammate answers or errors return to the fixed lead on idle. These reports do not duplicate initial completion or copy the child's full Transcript. Completion retains the instance, and observers cannot author outcomes.

Admission, cancellation and communication rules belong to [parallel Agent design](agent/design-parallel-agent.md). Implementation: [preparation seam](../phi-sdk/src/harness/manager/preparation.rs), [coordinator](../phi-sdk/src/harness/manager/coordinator.rs), and [delegated execution](../phi-sdk/src/harness/instance/execution/delegation.rs).

## Application and protocol boundary

SDK exposes addressable Instance/Manager capabilities and semantic facts, not application transports or mutable runtime access. [Application runtime](agent/design-agent-runtime.md) owns preparation, CLI precedence, Session associations and persistence; main owns process finalization. Terminal UX, mode adapters, RPC wire messages and correlation, and scoped attachment policy stay outside SDK. No universal application facade is required.
