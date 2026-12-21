# AgentInstance, AgentManager, and application runtime

## Scope and design intent

Phi separates SDK execution and orchestration from application preparation, Session persistence and mode policy. Embedded interactive, print, RPC and Gateway hosting use concrete application capabilities. Gateway clients access hosted Sessions through HTTP.

```text
main: configuration, composition and process finalization
  +-- interactive: serial Session transitions, interaction and projection
  +-- print: one prompt and final response
  +-- rpc: controlled execution stream over stdin/stdout
  `-- gateway: hosted Sessions for local TUI/Web clients
          |
          v
application runtime: SessionActivation and SessionBindings
  `-- SessionManager: Session initialization, recovery and persistence
          |
          v
SDK AgentManager: harness management, relationships and inter-Agent communication
SDK AgentInstance: one Agent's lifecycle, execution and canonical live Transcript
  `-- agentic loop: one model/tool execution through completion
```

There is no universal application facade, arbitrary live-Agent attachment service or multi-root RPC product. The `phi-remote` gateway hosts application Sessions through public SDK APIs. Stdio RPC controls one root; gateway clients address gateway-owned Sessions. Independent foreground processes own separate live instances. [Parallel Agent design](design-parallel-agent.md) owns delegation protocols; [SDK design](../design-sdk.md) owns reusable execution; [application design](../design-interactive.md) owns CLI and UI workflows.

## Ownership and access model

SDK ownership is defined in [harness responsibility boundaries](../design-harnes.md#harness-responsibility-boundaries). Application responsibilities follow:

| Owner | Responsibility | Excludes |
| --- | --- | --- |
| `AgentRuntimeAssembler` | Assemble isolated SDK candidates and matching `SessionRuntime` values | Configuration selection, scheduling or commit |
| `RuntimePreparation` | Resolve configuration, select assembly paths and publish defaults after accepted reload | Universal operation forwarding or execution |
| SessionManager | Session data initialization, saved lookup/open/delete, lock acquisition and checkpoint writes | Live lookup, lifecycle hooks or Agent startup/switch/stop |
| SessionActivation | Resolve new/saved intent, prepare targets and request startup or replacement | SDK scheduling or persistence implementation |
| SessionBindings | Process-local bindings, transitions, lock lifetime, checkpoint triggers/retries and finalization | A second SDK membership authority |
| AgentSession | Session metadata, matching resources, transition/checkpoint gates and persistence obligations | Another live Transcript or execution loop |
| AgentAttachment / SessionAccess | Scoped internal access and coherent observations | Agent lifetime or implicit cancellation on drop |
| Mode adapters | Admission/exit policy, wire conversion or presentation | Canonical execution/history or persistence authority |

Application code can use SDK handles internally. External RPC callers receive only supported messages and safe observations, never providers, permission runtimes, extension VMs, MCP managers or sandboxes. Execution progresses without observers.

## Concepts and terminology

A definition specializes an Agent; an instance is a live execution identity. Session is the durable application envelope, not an execution owner. Session, instance and Transcript IDs stay aligned. `AgentInstance` owns the SDK `AgentRuntime`: the model, tools and resources it executes with. `AgentSession` holds the matching `SessionRuntime` for commands, Prompt expansion and extension interactions. The runtime can be replaced without changing instance identity, history or queues. A RuntimeView observes a matching Session, snapshot and declarations; it is not replacement authority.

Immediate and Follow-up submissions can start turns; Steer can join active work. Submission receipt, turn outcome, message delivery and Session persistence are distinct facts. User intent may span multiple submissions and turns. See [domain terminology](../design.md#intent-submission-prompt-and-turn).

## SDK execution and application recovery

See [SDK Agent Instance runtime](../design-harnes.md#sdk-agent-instance-runtime).

### Snapshot and event recovery

Lightweight snapshot subscriptions expose owned values, never publisher guards that could pin Stop or retirement. A coherent SDK view captures history and execution at one actor boundary. AgentSession wraps it with matching application metadata/declarations while serializing against replacement.

Snapshot status is instance-local, not a drain result. A main Agent can report `Idle` after its own work ends while a descendant continues running. Waiting for quiescence still accounts for pending local work, including idle checks and report delivery, as well as managed descendant execution and pending admissions or messages.

Interactive recovery subscribes before requesting a marked view, installs recovered state, discards only through the matching ViewBoundary and then consumes later events. Lag or a missing marker requires retry or explicit failure, never blind queue clearing. Stopped recovery does not restart execution. Queue chrome reconciles pending submission IDs, not prompt text or reconstructed payloads.

Pending interaction reads are lightweight and side-effect-free. Replies return actual SDK answer status and confirmed AllowAlways deltas; queuing a reply is not approval. Stale or wrongly scoped request IDs fail.

RPC does not expose a generic snapshot/history/recovery service. Its internal ordered observation and quiescence boundaries remain necessary for correct output and drain. See [SDK views](../../phi-sdk/src/harness/instance/handle.rs), [application recovery](../../phi-interactive/src/runtime/session/binding.rs) and [attachments](../../phi-interactive/src/runtime/attachment.rs).

## SDK AgentManager and parallel orchestration boundary

See [Harness orchestration boundary](../design-harnes.md#sdk-agentmanager-and-parallel-orchestration-boundary).

## Application runtime construction

### Candidate assembly and resource isolation

`AgentRuntimeAssembler` takes resolved configuration, target history and initial grants. It prepares or reuses resources, then assembles a `PreparedAgentRuntime` containing an SDK `AgentInstanceCandidate` and its matching `SessionRuntime`. Assembly does not register an Agent or accept a replacement. SDK construction creates fresh permission state, fixed interaction routing and an independent extension VM. `SessionRuntime` retains the candidate's `AgentRuntimeResources` for live grants, extension operations and Session boundaries; assembly defaults are not live state. Sandbox policy matches the target instance/generation. Immutable catalogs and sources may be shared; MCP connections/metadata may be pooled, but grants, elicitation and replies remain scoped. See [construction resources](../design-sdk.md#construction-and-prepared-resources).

Candidates resolve instructions, Skills, extensions, permission roots and sandbox from the target Session working directory. Creation in an explicitly selected directory and reload resolve configuration independently, then share candidate assembly from scoped resources. Both capture extension sources and attach child preparation policy. The SDK builds the candidate VM from captured sources without rereading files; application operations use that same VM. Failed preparation leaves active resources unchanged. Default startup may report an extension-load warning and use an empty runtime; scoped creation and explicit reload/replacement are strict.

See [assembly](../../phi-interactive/src/runtime/assembly.rs) and [preparation](../../phi-interactive/src/runtime/preparation.rs).

### Prompt resources

Each accepted generation retains command declarations, template content, diagnostics and auto-compaction policy. Its application `PromptExpander` expands leading Prompt/Skill commands for Interactive, Print, RPC and SDK sources after `UserPromptSubmit` hooks and before `PromptContext`, contributing content plus `TurnToolPolicy`, never grants. `UserPromptExpansion` hooks may block expansion or add context; the expander, not a hook, performs the operation. Internal/Extension input and reserved `/memory-inject`/Workflow prompts bypass this expansion. Explicit expansion previews use the same committed resources without submission, history changes or permission activation. Skills retain prompt-time reads; builtin symlink setup is process startup policy.

Prompt resources retain a rendered Skill index: usage guidance plus the name, description and path of each model-visible Skill. Skills marked `disable-model-invocation` are omitted from the index, not from explicit Skill commands. A `BuildSystemPrompt` hook appends the index for non-delegated generations without modifying ContextFiles. Delegated runs omit this index and still apply their configured system-prompt hooks. `/context` uses the index from the same accepted resources.

Loaders retain validated Prompt declarations and original file/field/line diagnostics. Expansion never reparses YAML. Candidate MCP contract validation can revalidate frozen sources without file reads, retaining priority and valid resources; fatal candidate failures preserve the active generation. See [resource contracts](../design-interactive.md#prompt-and-agent-tool-settings).

## Runtime preparation and AgentSession

The transition gate serializes replacement and coherent reads; the checkpoint gate serializes writes/finalization. Permission accounting has a separate gate because lifecycle hooks may await permission replies. Association map locks remain short-lived.

### Creation, open and resume

SessionActivation prepares fresh, inherited or saved targets. For local print and TUI process startup, it asks runtime preparation to resolve CLI intent and returns a `LocalStartup` that owns the target Session, resolved selection, any captured context, and any saved Session lock. Main reads the selected provider/model for diagnostics before starting. Starting consumes the same target and assembles its candidate without repeating selection. `LocalStartup` is not an assembled candidate or a registered Agent.

For a local TUI Session without a selected model, the application uses `PhiBuilder::build_model_unselected`; ordinary `build` requires a model. The bound AgentInstance owns its canonical Transcript, lifecycle and model-independent resources, without provider execution state. SDK submission returns `NoModelSelected` before queue or Transcript mutation. Model selection installs a complete candidate on the same AgentInstance and Session without emitting another `SessionStart`. See [local interactive startup](../design-interactive.md#local-interactive-startup-without-a-model).

RPC waits for `initialize` before preparing its single fresh or saved root. Gateway prepares independent roots on client requests, using the requested directory for creation and reusing an already hosted root on resume. These paths call SessionActivation directly rather than using the local CLI startup selection. Independent saved startup opens the journal through SessionManager.

Within a running TUI, replacement can recover an attachable target through SessionBindings or open its journal. A closing target blocks replacement; selecting the current Session on resume is a no-op. `PreparedSession` carries the candidate, lifecycle reason and any acquired lock to startup or replacement.

Startup acquires any required lock before registration. SessionBindings retains the lock for the registered binding through successful finalization, including retries. Local replacement checks target eligibility and reserves a lock when needed before stopping the source, then reuses an attachable target or starts the prepared candidate. New bindings and checkpoint/finalization observers are installed before SessionStart. Registration compensation uses the captured Agent identity.

Fresh and saved startup use `Startup`; inherited creation uses `New`; local resume uses `Resume` when it starts a target. Stopped delegated Session execution remains rejected until validated reconstruction is supported; historical reads and scoped live child views remain available. Durable IDs identify data, not executable caller-authored Sessions.

Interactive can transition serially between roots. RPC initializes one root, fresh or saved-ID, and never accepts another root or arbitrary live attachment. See [Session lifecycle](../../phi-interactive/src/runtime/session/lifecycle.rs) and [runtime preparation](../../phi-interactive/src/runtime/preparation.rs).

## Candidate-first runtime replacement

```text
prepare complete isolated candidate
  -> SDK validates identity, branch and readiness
  -> SDK accepts execution generation
  -> non-fallible matching application resource/metadata swap
  -> capture coherent accepted view under transition guard
  -> checkpoint; report save warnings independently
```

Preparation/admission failure preserves active state. Acceptance retains identity, directory, grants, specialization and original delegation linkage. SDK merges confirmed active grants only at acceptance; preparation never shares or rebinds the active checker/channel. A different Transcript ID requires a different instance. A failed save after SDK acceptance cannot roll back only application state or be presented as replacement rejection.

### Runtime configuration authority

Separate raw settings, startup intent and accepted runtime configuration. The shared application SettingsManager owns settings reads/refresh and retains global/project/merged settings; resource consumers query memory only. Application preparation refreshes explicitly, while missing/mismatched managers fail at resource loading. Manager refresh is not runtime acceptance. See [settings ownership](../design-interactive.md#settings-ownership).

- Raw settings merge global/project configuration and retain defaults and Switch definitions. Never overwrite raw defaults with effective Switch values.
- CLI provider/model select the initial runtime, not permanent overrides. Explicit process options such as `--no-tools` remain effective across selection and Session changes. Derive build options per candidate; never reuse resolved startup options as overrides.
- Explicit Switch selection resolves provider, model, thinking level, mode and prompt from the Agent's accepted Switch definitions and defaults. It applies only those parameters, retaining unrelated runtime configuration and loaded resources/catalog; it never refreshes settings or rediscovers resources. Definition updates require explicit local edit acceptance or reload; resource updates require reload. Unspecified thinking inherits the unmodified `defaultThinkingLevel`. SDK parameters, tools, prompts and footer must reflect the same accepted resolution, not independently reconstructed values.
- `/new` captures Session, source settings and effective configuration from one accepted generation under the transition guard. Preserve actual runtime values, not just the Switch name; do not rederive them from startup defaults or unaccepted file edits. Missing source configuration is an error, not permission to fall back globally.
- Thinking-only selection is an application RuntimeSelection, not a direct SDK state mutation. It clamps the requested standard level to the accepted model descriptor and reuses candidate-first replacement; unchanged levels are no-ops. It preserves actual model, Switch identity, mode, prompt and loaded settings/resources without editing defaults. Subsequent assistant records reference the actual execution SwitchSnapshot; selection alone creates no snapshot.
- Model-only selection preserves effective Switch fields and accepted settings/resources; it records temporary selection without changing saved defaults. Local resume prepares the target-scope environment without restoring the target branch’s execution selection. Validate the outgoing provider/model together when selected; otherwise carry the unselected state.
- Reload accepts refreshed configuration and reapplies the current Switch, intentionally overriding temporary model/thinking selection. Record changed runtime selection so later `/new` cannot restore stale branch values. Background MCP contract rebuild preserves the accepted generation. MCP Save only persists MCP settings; it never refreshes settings/resources, replaces runtime or changes Session history. Saved MCP configuration takes effect on explicit reload.
- Model selection queries the latest catalog. Each prepared generation retains an independent catalog snapshot, including catalog model descriptors and custom provider definitions, and the accepted model descriptor as a separate execution fact. Same-model rebuilds, inherited child preparation, navigation and `/new` use the accepted descriptor without looking up its ID again. Catalog updates cannot invalidate these retained-environment operations.
- Picker seeds/drafts support presentation and settings edits, never runtime acceptance. Local Switch edits pass only candidate Switch definitions to application preparation; it retains unrelated accepted settings/resources, validates a complete candidate and replaces definitions and execution atomically. Changes to the current definition reapply that Switch; other edits retain the actual model/thinking selection. Settings persistence follows acceptance, and write failure warns without rolling it back. Ordinary Switch selection resolves accepted definitions without settings reads or draft submission; leaving a picker does not resubmit edits. This local edit capability is not exposed through transport runtime-selection controls.

Selection alone does not publish new assembly defaults. Reload takes the Session metadata, accepted runtime and expected generation ID from one snapshot under the transition lock. If the generation changes before acceptance, reload rejects the candidate without publishing new defaults. On acceptance, reload emits Reload boundaries and publishes resources for future creation; other instances retain their generations.

### Navigation and recovery

Ordinary tree/rewind navigation resolves canonical entries and validates the target before SDK acceptance. Rewinding a User entry selects its parent and returns the draft to the editor; explicit Entry intent selects that entry. Same-Session navigation retains identity, live model/Switch/thinking/mode and accepted settings/resources. It changes the in-memory cursor only: no entry, configuration snapshot, history deletion, settings refresh or save. Navigation reuses the accepted MCP declarations for both execution and Prompt validation. If that generation changes before acceptance, the candidate is rejected.

Failure entries are valid Entry targets; selection moves the cursor without retrying execution or restoring runtime error state.

Disk reopen selects the last appended canonical entry, not the last navigation position. Journal metadata contains no navigation cursor; historical metadata `leaf_id` is ignored. Unrelated metadata/permission checkpoints and finalization cannot commit a transient cursor. Save observations describe the durable last-entry boundary, not the live navigation leaf. Without an appended entry, exiting after navigation reopens the previous branch.

Continuation starts appending ordinary input/response entries at the selected leaf while retaining the current model, thinking level, Switch and loaded environment. It does not reapply Switch definitions or inherit the historical target's runtime. Assistant records contain actual provider/model, source API when known, and an optional `entry.message.switch` reference in Session JSONL, including recorded partial/error/aborted responses. It points to a Session-wide `type: "switch_snapshot"` record with an `id` and a `switch` object: `name`, `provider`, `model`, `thinking_level`, `mode`, and `prompt`. The snapshot describes the effective Switch, not a full runtime or resource snapshot. Identical snapshots reuse an ID across branches; a distinct snapshot with the same name receives the next ID (for example, `plan-2`). Responses with no Switch reference remain valid. Resume and navigation do not create snapshots by themselves; a later recorded response uses the effective Switch of that execution. Historical provider and protocol data are projected for the next request, not rewritten. See [provider history projection](../design-sdk.md#provider-history-projection).

Phi deliberately separates historical attribution from local resume. Local resume restores the target transcript and loads the target workspace environment but does not select the target journal’s `current_switch` metadata or replay its Switch snapshots. TUI `/resume` carries the outgoing runtime’s effective Switch, provider/model, thinking, mode and prompt. It retains the outgoing OpenAI reasoning effort fallback, even when unset. CLI `--continue`, `--resume` and `--session` have no outgoing runtime, so they use current startup configuration and CLI overrides. This rule is for local resume, not attachment to an already running Session or independent saved-root startup via RPC/Gateway.

```text
historical target: A / default / low  / default
live selection:    B / plan    / high / plan
navigate + reply:  keep live selection; record B + plan
TUI /resume:       keep the outgoing runtime’s effective selection
CLI resume:        use current startup configuration and CLI overrides
/reload:           reapply plan, including its model default
```

Pi retains live model/thinking/environment during navigation and continuation; Phi additionally retains and records Switch identity. A temporary `/model B` may differ from the model declared by `plan`, so neither field substitutes for the other.

`session_tree` is an extension notification, not an automatic history entry. A branch-leaving summary, when explicitly requested, belongs in `branch_summary`; an explicit label belongs in `label`. Plain navigation must not synthesize either. Phi currently exposes neither summary nor label navigation operations; these boundaries do not introduce new commands or journal variants.

Cross-Session anchor jumps prepare Resume before stopping the outgoing root, then navigate separately: accepted Resume plus navigation failure returns the incoming Session and a separate error, not fictitious rollback. Accepted transactions survive waiter loss.

### Same-Session context reset

Scoped reset uses SDK idle-only admission. Busy neither queues nor aborts work. Reset preserves identity/history/usage/configuration/grants, adding a Reset marker and optional handoff to effective context. AgentSession retains transition ownership through SDK reset and coherent capture, then checkpoints. Reset does not rearm one-shot Hook handlers, including automatic Memory injection. Save failure is retryable, not rollback. Reset emits no Session boundary or turn and has no RPC control or TUI slash command.

### MCP runtime contracts

AgentSession observes catalog/readiness and accepts isolated candidates only against the captured generation. Unchanged contracts do not replace runtimes; failed work remains retryable. Shared connections do not imply shared grants or Session mutation.

Interactive panels own drafts/forms/notifications; scoped application operations own reads, reconnect, cancellation, selection and saves. MCP Save validates tool identities against available metadata and persists only changed exposure settings through protected, serialized read-modify-write. Saved exposure may differ from live exposure until explicit reload; live exposure is not the persistence baseline. Save neither prepares a candidate nor checkpoints a Session, and unrelated invalid settings/resources cannot block it. Admitted metadata/reload work survives waiter loss. Subscriptions follow replacement.

RPC exposes no MCP controls, dedicated MCP events or elicitation question/answer messages. SDK MCP tool execution remains available under process security policy. A blocking interaction other than permission fails RPC explicitly and triggers cleanup; it is never silently approved or left waiting indefinitely.

### Configuration-write access

Process security is selected from `--rpc` before startup effects. Global-only boolean `trust_remote` is captured once; changes require restart. It relaxes optional file guards, not permission, sandbox, authentication or RPC capabilities. Global/project settings and auth remain write-protected under RPC regardless of trust or Yolo. Missing settings protect their directory until locally created and re-prepared.

Protected RPC execution permits only sandbox-bound Command MCP. URL servers, including loopback, are blocked before connection or cached-tool use. Ordinary local mode permits URL MCP. Removing RPC MCP controls does not change these execution restrictions. Local users may edit files and request reload; invalid files neither rewrite themselves nor replace active runtime state.

Configuration guards do not replace file-tool isolation, credential policy, Session persistence or model-cache write paths. Untrusted RPC Memory is read-only; trusted execution retains ordinary sandbox/permission rules. Memory Git/Tape effects keep their existing typed paths; this is not complete isolation against trusted helpers, hooks or filesystem aliases. See [security](../../phi-interactive/src/security.rs).

### Local subscription authentication

RPC policy denies login before picker, device-flow or auth-directory effects. Local login is not a wire capability. Credential usage and lease refresh belong to SDK provider policy, not Session persistence.

### Reload semantics

Reload prepares/accepts one selected instance and publishes a new default generation only after acceptance. Other live instances are unchanged. Post-commit warnings do not undo acceptance; failed preparation/admission changes neither active state nor defaults.

## Application Session and persistence

SessionBindings schedules checkpoints from SDK events or explicit requests. AgentSession captures canonical SDK history under the transition gate; SessionManager writes the supplied data to that Session's file. Automatic checkpoints retry once; explicit accepted checkpoints survive waiter loss. Permission and finalization retry obligations remain distinct.

The JSONL metadata requires `version`, validated against the journal's `SESSION_VERSION` during metadata deserialization, including discovery and append-cursor scanning. Unversioned and unsupported formats are rejected without implicit migration. Entries persist Phi-owned content, execution facts and supported replay metadata, not complete Rig assistant messages, Origin or fingerprints. Session format authority remains with the application journal; Rig wire adaptation is transient.

Save observations describe association, attempt, pending operation and completed result without loading history. Unknown/missing observations never mean success. UI polls these read-only observations; RPC reports operation warnings and final cleanup status, not a generic save-observation wire service.

### Save boundaries

Finalization uses the captured SDK registration and canonical final view. Checkpoints cover completion/failure/cancellation, child observations, grants/configuration and finalization, not ordinary navigation. Saves preserve all canonical entries but never commit the transient navigation cursor. Event lag recovers canonical state rather than abandoning persistence.

Checkpoints preserve canonical Failure entries, including failures without assistant output. SDK HistoryChanged also triggers checkpointing for execution-pump failures. Reopen restores failure history, not runtime `latest_error`; local save/transport notices are not persisted. See [SDK failure semantics](../design-sdk.md#durable-execution-failures).

AllowAlways first commits SDK permission state, then application accounting records the confirmed delta and attempts save. Lost waiters do not revoke accepted work. Save failure retains applied grants and retryable metadata. No second UI grant call or wire grant-recording endpoint exists. Prompt tool policy is transient and never durable grants.

Nonpersistent checkpoints update projections without claiming a saved file. Linked/delegated metadata-only Sessions can still require real files. Invocations retain the instance's creation file. Failed writes never rewrite outcomes or redeliver messages.

See [checkpoint orchestration](../../phi-interactive/src/runtime/session/lifecycle.rs), [Session capture](../../phi-interactive/src/runtime/session/binding.rs), [SessionManager](../../phi-interactive/src/runtime/session/manager.rs) and [storage](../../phi-interactive/src/session/storage.rs).

### Stop, finalization and retry

Explicit process policy requests stop; SDK closes the captured creation subtree and publishes reliable registration finalization. Application checkpoints outstanding obligations, emits SessionEnd once, saves final state and releases only the matching association/lock. Stop, lifecycle end, save and release are separate facts.

Cleanup/save failure retains closed associations, canonical evidence and locks for retry. Other peers still receive cleanup attempts. Retry must not repeat SessionEnd. Old callbacks cannot remove a reused identity. Observers request checkpoints from SDK facts; they do not author outcomes or independently stop instances.

`main.rs` owns finalization of process-owned Sessions for embedded interactive, print, RPC and Gateway service modes, including mode errors and startup MCP shutdown. Print output is published only after successful cleanup. Print teardown cancels generation-owned background hooks with outcome `cancelled` before bounded SessionEnd execution and persistence; it does not wait for background completion. Embedded interactive retains input and TerminalGuard while awaiting cleanup, warns once when hooks remain in flight, and permits a subsequent Ctrl+C to force exit. See [interactive shutdown policy](../design-interactive.md#interactive-event-loop). Gateway TUI exit disconnects without finalizing hosted Sessions. RPC keeps input/output supervision active through main-owned finalization and final flush.

## Session identity and multiple terminals

Independent foreground processes have independent SDK Managers and application associations. Shared storage leases prevent deletion of associated Sessions; short journal locks serialize reads and branch-preserving appends. Reopening disk history creates an independent instance, not live attachment. Gateway clients reconnect to a gateway-owned live instance. Scoped internal attachment clones do not own lifetime.

Every persisted Agent has its own Session journal. Root and teammate journals live in their working-directory scope; ordinary subagents inherit the parent's storage association and use `<parent-session-id>/subagents/agent-<child-session-id>.jsonl`, extending the ancestry for nested children. Follow-ups preserve the file and creation linkage. File placement grants no execution authority. See [ordinary sidechains and teammate history](design-agent-task.md#ordinary-sidechains-and-teammate-history).

## Lifecycle and adapter policy

| Boundary | Policy |
| --- | --- |
| First runtime, including RPC saved-ID initialization | Startup |
| Interactive new/resume | New / Resume |
| View switch or attachment clone/drop | No lifecycle boundary |
| Same-ID reload | Reload end/start |
| Explicit stop / process shutdown | Typed end reason once |
| Turn/child completion | Checkpoint as applicable, not implicit SessionEnd |

### Memory administration

Process-local Memory administration freezes its startup configuration and the captured `startup_dir`, even when the initial Session resumes elsewhere. Selected Session changes do not rebase it. Agent-generation Memory preparation instead follows the target Session directory. Review retains an opaque context/service subset until released; UI receives observations, not stores. Rewind annotations filter by canonical Session identity, do not navigate or synchronize Memory, and degrade without inventing anchors. These local workflows have no RPC endpoints.

### Memory preparation

The assembler installs `MemoryHooks` on the SDK candidate; `SessionRuntime` retains matching `AgentRuntimeResources`, not a startup task, precompute cache or injection guard. The Hook subsystem owns readiness, notices and per-handler `once` state. Memory callbacks own Git synchronization and content generation; Instance owns preparation, queueing and Tape authorization, not automatic-insertion accounting. Startup synchronization remains at SessionStart; optional submission actions run at UserPromptSubmit. See [Memory defaults](../design-sdk.md#memory-and-tape) and [Hook integration](../design-hook.md#prompt-preparation-and-memory).

AgentSession awaits readiness before submitting original input and maps typed hook notices for adapters. Retained submission work holds the transition guard through the SDK receipt despite waiter loss. Preparation waits remain cancellable; SDK abort/stop cancels pending preparation without admitting stale input. Automatic injection consumes Once when its handler starts, not on Started/Queued admission; rejection or discarded output does not restore it. Reset, compaction and navigation do not rearm it; replacement preserves continuing registrations. Tape keyword admission accounting remains separate.

Automatic Memory build failure warns and continues with its attempt consumed. Explicit injection is repeatable and rejects unavailable/disabled/failed context; an omitted prompt provides no selection query. These Memory callback policies are shared by application submission paths, not implemented by adapters.

### TUI transition behavior

Local `/new` prepares the target and requests a source checkpoint before replacement. Local `/resume` prepares the target and treats selection of the current identity as a no-op. Replacement finalizes the outgoing root before accepting the target. Preparation failure or failure of the `/new` checkpoint preserves the outgoing root. A target failure after source stop leaves the source stopped. Same-ID reload replaces a generation; Quit explicitly stops before process exit. UI installs only accepted Session/declarations, restoring editor text for rewind. These workflows do not imply independent-root RPC creation.

## Client contract and deployment modes

Modes call concrete capabilities directly: SessionActivation for startup/replacement, RuntimePreparation for candidates, AgentSession/attachments for scoped work and SessionBindings for binding/finalization. No mandatory forwarding chain or transport is imposed on interactive/print. RPC is a mode adapter, not the application's internal API.

### Transport adapters and access boundary

`phi --rpc` uses strict version-2 tagged JSONL, not JSON-RPC method envelopes. Initialization selects fresh or saved-ID intent for one root. Caller-authored Session, Transcript, working-directory overrides and runtime collaborators are rejected. Stdio inherits launcher authority; initialization is not authentication or multi-tenant authorization.

Ordinary inputs and admissions have input/submission identity; SDK outcomes have turn identity; controls/questions have independent correlation. Steer need not create a turn. Bounded workers keep replies and interruption responsive. Observation loss and output failure are fatal, not successful drain. EOF drains admitted work unless a required permission answer is unreachable; explicit close chooses drain or cancel. Drain keeps permission answers and cancellation live, rejects new inputs and can escalate to cancel. Final closed output reflects cleanup and output health; successful flush is not proof the caller consumed bytes.

See [messages](../../phi-interactive/src/rpc/messages.rs), [I/O](../../phi-interactive/src/rpc/io.rs), [lifecycle](../../phi-interactive/src/rpc/mod.rs) and [subprocess tests](../../phi-interactive/tests/rpc_stdio.rs).

### Wire surface and semantic scope

Controls are initialization, interruption, runtime info, model/switch selection, reload, prompt expansion, scoped task stop and close. Questions are permission-only. There is no MCP management/elicitation surface, arbitrary subscriptions, Session/history administration, raw Manager forwarding, terminal navigation, local settings/auth writing or compatibility aliases.

Local model/Switch drafts and persisted definitions remain distinct from accepted runtime state. Safe startup catalog/seed data supports menus without exposing credentials. Configuration writes return typed saved/denied/failed outcomes and cannot gate independent selection. Catalog maintenance, Memory administration and diagnostic-only `/mcp-auth` stay local. Interactive command hooks and extension effects remain scoped application collaboration, not automatic wire endpoints.

## Interactive projection

UI consumes owned snapshots, coherent recovery and bounded events. It never owns execution or durability. Child details are observation/navigation only; opening or returning does not schedule, consume outcomes, stop or checkpoint. Existing child authority and persistence remain governed by [parallel Agent design](design-parallel-agent.md).

## Module layout and implementation index

| Responsibility | Source |
| --- | --- |
| SDK execution and orchestration | [instance/](../../phi-sdk/src/harness/instance/), [manager/](../../phi-sdk/src/harness/manager/) |
| Process composition/finalization | [main.rs](../../phi-interactive/src/main.rs) |
| Runtime configuration and candidate preparation | [preparation.rs](../../phi-interactive/src/runtime/preparation.rs) |
| Candidate construction | [assembly.rs](../../phi-interactive/src/runtime/assembly.rs) |
| Startup and replacement intent, bindings and finalization | [lifecycle.rs](../../phi-interactive/src/runtime/session/lifecycle.rs) |
| Session resources and checkpoints | [binding.rs](../../phi-interactive/src/runtime/session/binding.rs), [manager.rs](../../phi-interactive/src/runtime/session/manager.rs) |
| Scoped access | [attachment.rs](../../phi-interactive/src/runtime/attachment.rs) |
| Descendant preparation | [subagents.rs](../../phi-interactive/src/runtime/subagents.rs) |
| RPC adapter | [rpc/](../../phi-interactive/src/rpc/) |
| Durable envelope/lookup/JSONL | [session/](../../phi-interactive/src/session/) |

## Conformance invariants

One SDK execution and membership authority; no UI-driven progression or universal application facade. Complete candidates precede mutation. Accepted execution/resources remain aligned after save failure. Recovery preserves actor ordering. Finalization uses the captured registration. Failed saves retain retry obligations without outcome/lifecycle replay. Mode exit policy stays explicit.
