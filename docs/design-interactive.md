# phi-interactive Design

`phi-interactive` owns CLI/configuration resolution, resource preparation, application Sessions, mode adapters and terminal projection. The independent `phi-sdk` owns execution, task protocols and canonical history; `phi-tui` owns reusable terminal mechanics. See [workspace architecture](design.md), [Agent runtime](agent/design-agent-runtime.md) and [SDK design](design-sdk.md).

## Startup and mode selection

`main.rs` is the imperative shell: parse CLI, capture `startup_dir`, initialize security and dispatch to a standalone command, Gateway client or local host mode.

```text
local host -> saved Session selection/open + lock -> target working directory
           -> settings/trust/catalog/resources -> Session + runtime composition
           -> mode-specific preparation -> SDK admission + application binding
```

CLI Resume uses the same picker semantics as in-process Resume, before runtime construction. New embedded startup targets `startup_dir`; saved startup uses `Session.working_dir` without changing process cwd. Settings, Hook trust, sandbox, permissions and extension discovery follow that target and the [workspace scope rules](design.md#path-terminology). Resolve precedence before candidate construction; credentials stay in typed config/runtime paths, never Session metadata.

For embedded interactive and print, `SessionActivation` resolves Switch/provider/model against the actual target, not a temporary Session. `LocalStartup` carries the target Session, resolved selection and any saved lock from diagnostics through startup. RPC and Gateway can launch without a default model but require a resolved model when initializing a Session. Configuration resolution itself does not admit an Agent.

First standalone startup emits `Startup` whether new or restored; in-process `New` and `Resume` use their own reasons. History loading/reconciliation does not choose the lifecycle reason.

### Local interactive startup without a model

Only embedded interactive permits an unselected model; print requires one. Preparation and assembly enforce the same requirement, and unresolved selections remain errors. `StartupSession` distinguishes fresh and restored Sessions; `--models` can seed selection only on fresh startup. With or without a model, `SessionActivation` prepares the Session and `SessionBindings` binds an AgentInstance before mounting the same TUI and attachment.

`/login` and `/model` work without a model. `/new` and `/resume` carry the outgoing effective model selection, including no model; saved history does not choose one. `/reload` uses the same resource preparation path and can resolve a model from refreshed settings. Installing the first model uses ordinary candidate-first replacement on the same AgentInstance and Session, with no input remount or second `SessionStart`. Failure preserves the active runtime. Opening the picker or selecting a Session model does not write defaults.

The local TUI shows an unselected model as a startup warning and routes local commands ahead of the model check. For an ordinary prompt without a model, it shows an error without admitting a turn or recording input history. Text already in the editor stays there. A rejected CLI first turn is neither copied into the editor nor retried, including when it contains attachments. Login and model selection do not submit a draft. With a model selected, [SDK providers own authentication](design-sdk.md#provider-protocols-and-reasoning).

Custom providers declare a supported wire protocol, endpoint and models together, with credential configuration where applicable in the model catalog configuration. Provider/model-specific fields, bootstrap formats and source filters belong to [catalog/config implementation](../phi-sdk/src/models/) and [application settings](../phi-interactive/src/config/settings.rs), not duplicated design contracts.

### CLI input, filters and diagnostics

Interactive and print modes prepare positional `@path` arguments as first-turn attachments, relative to the launch directory, absolute, or home-relative (`~/`). The CLI accepts regular files within a 20 MiB total input budget. UTF-8 text contributes file context. Image formats are detected from file bytes; provider-compatible formats pass through and other supported image formats are converted to PNG at full resolution.

TUI `@file` mentions add path references, not file contents. Relative paths are checked against the Session working directory. A missing ordinary path can still appear as a reference. The [application path policy](../phi-interactive/src/security.rs) applies to CLI attachments, TUI file mentions, and generated Memory/Tape context: it excludes Phi’s auth directory and path components named `.git`, `.env`, or starting with `.env.` (ASCII case-insensitive for those components). It checks existing resolved symlink targets when admitting files. Omitting a TUI reference does not rewrite the user’s prompt or change tool permissions.

- `--agent <name>` starts a new local interactive or print Session as an existing project or user Agent. The Agent prompt replaces the base system prompt, not the Switch mode instructions or project context. Agent tool restrictions and Switch mode restrictions both apply. The Agent model is a startup default for the selected provider; explicit `--model` wins, and later model or Switch changes can select another model. The footer shows `@<name>` after the workspace path and branch. The definition is captured at startup for that Session. `/reload` keeps that captured definition for the active Agent but rereads Agent files to refresh the delegation catalog. `/new` and saved Session recovery do not inherit the captured definition.
- At local interactive and print startup, `--switch <name|alias>` selects a configured Switch. Otherwise use a configured Switch named `default`, or the first configured Switch if `defaultModel` is unset, or merged settings defaults without a Switch. `default` and `plan` are modes, independent of Switch names. Each custom Switch requires a nonblank `name`; an alias alone is not enough. Names take precedence over aliases. Unknown names or aliases stop startup, and the two flags are mutually exclusive. `--no-switch` retains merged settings defaults and does not disable `/switch`. The normal `--model` and `--thinking` overrides still apply.
- Phi’s local resume restores conversation history, not the target Session’s old Switch. At CLI startup, `--continue`, `--resume`, and `--session` load the target workspace and use its current startup Switch and normal CLI overrides, including `--model` and `--thinking`. In a running TUI, `/resume` keeps the outgoing Session’s effective Switch selection and loads the target workspace environment. Neither path selects a Switch from the target journal.
- In the embedded TUI, `/resume` lists saved Sessions for the active working directory. `/resume /absolute/directory` or `/resume ~/project` lists that directory’s saved Sessions instead. Use Tab to complete directories; use `/` inside the picker to search Sessions. Missing paths and non-directories are reported without switching Sessions. CLI startup flags and Gateway saved-session selection are unchanged.
- `--tools Task,ToolSearch` sets an explicit runtime allowlist. Alternatively, a list of only `+Name` and `-Name` entries (for example, `--tools -Write,+Agent`) modifies the merged `defaultTools` selection without setting an allowlist or writing settings. Modifiers match exact names covered by `defaultTools`; mixing them with bare names or patterns is an error. Use `--exclude-tools` to exclude tools regardless of the default selection. `/reload` keeps the startup tool flags and reapplies modifiers to the refreshed defaults.
- Bare `--tools` entries and `--exclude-tools` accept comma-separated names or patterns. Only `*` is special: it matches zero or more characters. Patterns match the full registered name, case-sensitively (`--exclude-tools 'B*'` matches Phi's `Bash`); exact built-in aliases such as `bash` still work. Quote patterns to prevent shell expansion. Unmatched names and patterns are silently ignored, including names in `+Name` and `-Name` modifiers. An allowlist with no matches selects no tools; exclusions win. These flags set SDK [runtime tool availability](design-tools.md#2-availability-the-execution-scope), not invocation permissions.
- `--models` scopes the TUI model picker to matching catalog entries. Comma-separated patterns match model IDs or `provider/model` names case-insensitively. Each pattern tries an exact match, then a glob or plain substring match. Results preserve pattern order, with each provider/model pair listed once. Within a pattern, candidates follow provider priority: the current provider, eligible built-in providers in fixed order, then eligible custom providers by name. Model IDs are ordered by name within each provider. The picker lists providers that have an available credential, are named by `defaultProvider`, or are referenced by a configured Switch; `defaultModel` alone never widens provider scope. Each unmatched nonempty pattern emits `No models match pattern ...` on stderr. An empty scope uses the standard picker and startup selection.
- For a fresh Session with neither `--model` nor an Agent model and with a nonempty scope, startup selects the configured default if it is in scope, or the first scoped match. An explicit `--provider` requires `--model` and does not filter the `--models` scope.
- `--model` accepts a case-insensitive exact ID or a literal substring of a model ID or display name. A match on a recognized `provider/` qualifier takes precedence over a model ID with the same full spelling under another provider. Across unqualified matches, exact IDs take precedence over substrings; substring ranking favors IDs without an eight-digit date suffix, then the lexicographically greatest ID. Configured credentials narrow competing providers within a match tier; `--api-key` does not select a provider. Unresolved ambiguity requires explicit provider selection.
- If the reference does not match, a recognized `:thinking` suffix is tried as a thinking level. A valid `--thinking` flag overrides the suffix. An unknown `--thinking` value warns on stderr and contributes no override. Unknown CLI options are argument errors and stop startup.
- If a CLI model qualified by `--provider` or a recognized `provider/` prefix has no match, application preparation warns and copies the provider's first catalog model by ID, replacing its ID and name. This fallback requires a nonempty model ID and a template; a provider supplied by Session initialization does not authorize the fallback. For a fallback ID, a valid `--thinking` flag preserves any literal suffix; without the flag, a recognized suffix supplies the level. An explicit non-`off` level enables reasoning on the temporary descriptor. A reasoning-enabled fallback defaults to `medium` only when no CLI, Switch, global thinking level, or applicable OpenAI effort is configured. The descriptor is not added to the catalog. See [runtime configuration authority](agent/design-agent-runtime.md#runtime-configuration-authority) for retention.

Application preparation picks the nearest supported Phi thinking level at or above the request, otherwise the nearest below. If the model offers no explicit levels, preparation leaves the level unset and normal SDK defaults apply. The effective Phi level is used for execution, recorded in the Session, and used for shortcut navigation. The footer shows the resolved effort label for effort controls, or the selected Phi label for token budgets; neither is a provider-reported observation. Shortcuts step through supported Phi levels, and stored defaults are not rewritten.

## Settings ownership

```text
Application preparation
  -> SettingsManager (one shared instance per prepared scope)
       +-- Raw global + project settings
       |     -> resource policy -> load Skills/Prompts/extensions --+
       `-- Merged settings                                          |
             -> application configuration/runtime preparation ------+
                                                                    v
                                                              SDK candidate
```

`SettingsManager` alone reads and refreshes settings. Startup creates it; configuration copies and same-scope children share its mutable handle. Different scopes are prepared explicitly. The manager retains raw global/project sources for relative paths and selection precedence, and a merged view for preparation. `settings()` copies the stored merge; `resource_policy_for()` derives policy from the stored sources. Missing or mismatched managers are errors, never permission to reread settings. Resource discovery may still read resource files.

`config::settings` supplies paths, storage and protected persistence. Deliberate read-modify-write transactions through the manager preserve unrelated edits; they are not query-time refreshes or runtime acceptance.

Application parsing resolves [feature-block enablement](../README.md#full-config-example) before SettingsManager stores and merges typed settings. The SDK receives resolved values; it does not interpret block presence. SDK `CodemodeConfig::default()` is disabled.

Project fields generally replace global fields (including the Switch array); omission preserves inheritance. `agent.background`, `agent.team`, and `agent.workflow` merge independently; `extensions` concatenates global and project entries; `hooks.enabled` can override the global value independently of global Hook declarations. `defaultTools` layers over the built-in selection in global-to-project order. A nonempty list of `+Name` and `-Name` entries modifies the inherited list. A list with bare names uses those names as its base and applies any modifiers in order. An empty list supplies an empty selection. Names match exact registered names, without aliases or wildcard expansion. Candidate preparation passes the resolved selection to `RuntimeConfig.default_tools`; [tool availability](design-tools.md#2-availability-the-execution-scope) applies the runtime and Agent policy.

**Settings locks.** Writes atomically create an empty adjacent `settings.json.lock/` (pi's `proper-lockfile` mechanism). Heartbeats verify and update mtime every five seconds; the next acquirer can reclaim a lock after ten seconds. Unchanged ownership can recover after a scheduling delay; transient I/O retries every second until the stale threshold. A missing directory or changed mtime immediately compromises the lock. Check health before replacement; on release, stop the heartbeat and remove only an uncompromised lock. RPC protects both scopes' lock paths even with `trust_remote`. Session locks use a separate protocol. Stop old processes before upgrading from the incompatible global `settings-locks/` protocol; the unused directory can then be removed.

SDK `RuntimeConfig.extensions` contains builtin exclusions and typed Memory/Codemode options. After CLI/runtime overrides, preparation applies `ExtensionConfig::resolve()` before resource preparation; exclusions take precedence over extension flags and overrides. Consumers query effective enablement through `is_enabled()`. MCP configuration defines connections; the bound manager determines runtime availability. In `settings.json`, `extensions` is a resource-selection array, while `memory` and `codemode` are top-level feature blocks. SettingsManager owns their scoped merge rules. See [SDK extension configuration](design-sdk.md#extensions).

| Setting | Scope and effect |
| --- | --- |
| `images.autoResize` | Global; the only image setting. Per-model limits come from the catalog. See [Read images](design-tools.md#read-images). |
| `telemetryGuard` | A project block replaces the whole global block. Omitted fields within the selected block use SDK defaults; keyword lists are not merged. See [Telemetry Guard](design-sdk.md#telemetry-guard). |
| `max_provider_http_retries` | Nonnegative, default `0`; enables [pre-stream HTTP status retries](design-sdk.md#http-status-retries). |
| `max_provider_retry_delay_ms` | Nonnegative, default `60000`; caps provider-requested waits for [Agent recovery](design-harnes.md#provider-recovery). |
| `scrollback-limit` | Global positive integer in estimated bytes, default `8000000`; captured at startup for main/child terminal history. Does not change emulator scrollback or Phi's separate resident/image budgets. |
| `memory.tape.activityCacheMaxEntries` | Global process-wide cache budget, default 5,000 records; zero disables caching. Restart to apply. Normal `memory`/`memory.tape` activation rules still apply; Smart sampling/selection and `tape_read` are unchanged. |

Project values override the two retry fields independently, including explicit zero. Preparation passes them to `RuntimeConfig`; the SDK schedules retries.

**Refresh and selection.** Explicit reload calls `SettingsManager::reload()` once before loading resources. The manager validates both scopes and resource rules before updating memory; failure preserves prior settings. Reload applies persisted definitions/resources and reapplies the current Switch over any temporary model selection. MCP Save persists only; reload applies it. Resume prepares the target scope. Model/Switch selection, same-Session navigation and child preparation retain the accepted environment; selecting a Switch uses accepted definitions without refreshing settings or rediscovering resources.

Local Switch field edits persist immediately, without runtime replacement. Leaving configuration validates and accepts the complete edited definitions; model-selection subpages are part of the edit. Current-Switch changes update runtime parameters; other edits retain the active selection. Failed acceptance preserves the active runtime and the saved edits for correction.

SettingsManager validates and persists Hook workspace trust; startup obtains the local decision, and the assembler passes captured declarations and activation policy into SDK candidate preparation. The local startup prompt renders inline on the primary screen. Dismissal removes the prompt widget and repaints before closing the startup TUI. Modes do not execute hooks independently. Trust rules, mode behavior and process authority are defined in [Hook design](design-hook.md#workspace-trust-and-process-authority), with a [settings example](design-hook.md#registration).

**Acceptance.** Neither persistence nor manager refresh changes an Agent's accepted runtime, generation resources or Session metadata. Replacement requires a complete validated candidate and SDK acceptance; other Agents keep their loaded resources. There is no separate immutable settings-snapshot layer.

Implementation: [manager](../phi-interactive/src/config/manager.rs), [storage](../phi-interactive/src/config/settings.rs), [resource policy](../phi-interactive/src/resources/policy.rs). See [runtime configuration authority](agent/design-agent-runtime.md#runtime-configuration-authority).

## Application modes

| Mode | Process owner | Interface exit |
| --- | --- | --- |
| Interactive `phi` | Foreground application process | Explicit shutdown request before process exit |
| Print `phi -p` | Foreground application process | Stop/checkpoint after one prompt |
| RPC `phi --rpc` | Foreground subprocess | EOF drain or explicit drain/cancel, followed by main-owned finalization |
| Gateway service `phi gateway` | Foreground service process | Service shutdown finalizes hosted Sessions |
| Gateway TUI `phi --gateway` | Running Gateway service | Disconnect without stopping hosted Sessions |
| Web `phi --web` | Running Gateway service | Open the browser or offer frontend setup; hosted Sessions stay active |

Gateway clients do not compose an embedded runtime. Host adapters share the SDK instance and Session binding path through [concrete owning capabilities](agent/design-agent-runtime.md#client-contract-and-deployment-modes), not a universal facade. Attachments provide internal scoped access only. SDK owns execution, membership and delegation. Main finalizes process-owned Sessions on success or error and shuts down startup MCP.

Human submissions, observations, scoped interactions and explicit controls preserve direction/intervention during autonomy without introducing an application planner or universal approval workflow. See [human agency](agent/design-parallel-agent.md#human-agency-and-delegated-autonomy).

## Session data and runtime orchestration

| Owner | Responsibility |
| --- | --- |
| `SessionManager` | Initialize Session data, find/open saved Sessions and write checkpoints from supplied data. |
| `SessionActivation` | Resolve startup/replacement intent and prepare the target. Independent saved startup opens the journal; local replacement can recover an attachable binding. |
| `AgentRuntimeAssembler` | Pair an SDK candidate with a `SessionRuntime`. Startup discovers extension resources; startup/scoped preparation share sandbox, permission, catalog and extension-path defaults. Defaults provide policy and initial grants, not live permissions. |
| `SessionBindings` | Coordinate startup/replacement; associate accepted instances with matching Session metadata and `SessionRuntime`; retain bindings and locks through successful finalization. Trigger/retry checkpoints from SDK events, independently of mode observers. |
| `AgentSession` / `AgentInstance` | The former captures canonical history for writes; the latter owns execution and canonical live history. |

A fresh target starts an instance; local replacement may reuse an attachable target. Same-ID configuration changes replace the generation. Local replacement validates the prepared target before stopping the source; failure after stop does not resurrect it. Application/UI installs accepted state, and post-commit save failures become persistence warnings.

The authoritative chain, generation isolation, recovery and save/lock protocol are in [Agent runtime design](agent/design-agent-runtime.md). Implementation: [Assembly](../phi-interactive/src/runtime/assembly.rs), [preparation](../phi-interactive/src/runtime/preparation.rs), [Session lifecycle](../phi-interactive/src/runtime/session/lifecycle.rs), [SessionManager](../phi-interactive/src/runtime/session/manager.rs) and [AgentSession](../phi-interactive/src/runtime/session/binding.rs).

## Mode adapters

### Print

Main starts the [prepared local Session](agent/design-agent-runtime.md#creation-open-and-resume) and passes its binding to Print. The adapter submits the prepared CLI prompt once and waits for SDK quiescence and the matching ordered event boundary, including delegated continuation. It returns the final root response without running a private Agent loop.

Main cleans up on success or failure, and prints a successful response only after Session persistence and resource cleanup. Print teardown cancels unfinished background hooks for each associated generation before bounded `SessionEnd` handlers; those tasks report `cancelled`, not timeout or success. It does not wait for natural completion. See [hook task ownership](design-hook.md#session-boundaries-and-hook-tasks).

### RPC execution stream

`src/rpc/` is a sibling mode adapter to `interactive/`. Strict version-2 tagged JSONL separates input/admission, execution events/outcomes, control results and permission questions. It is not JSON-RPC or an internal application API. Initialize once with new intent or saved ID; arbitrary roots, live attachments, caller-authored Sessions and old method aliases are rejected.

Bash tool completion events expose truncation as `details.output.truncation`, omitted when output is complete. The object contains `kind`, `limit`, and `retained_lines` for `lines` or `bytes`, or `kind`, `limit`, `retained_bytes`, and `original_bytes` for `partial_line`. `limit` is measured in lines for `lines` and bytes otherwise. Clients should check for this object instead of the former `details.output.truncated` boolean. Background launch receipts include `execution_id` and `completion`, not `output_path`; background outcome feedback reports the spill path when one exists. These changes affect V2 output only; initialization and requests are unchanged.

Controls support runtime info/selection, reload, prompt expansion, interruption, scoped task stop and close. There are no MCP controls, dedicated MCP events or elicitation messages. SDK MCP execution remains subject to process security policy; unsupported blocking interactions explicitly fail and finalize rather than hang or approve.

RPC forwards `ProviderRecovery` as an execution observation; its interrupt control aborts the run, and there is no retry-only control. Bounded asynchronous workers keep answers/interruption responsive. EOF drains admitted work unless a required answer becomes unreachable. Explicit close drains or cancels; drain rejects new input, accepts pending permission answers/cancellation and can escalate. SDK quiescence and ordered event boundaries determine execution completion, not input closure. Output/observation failure triggers cleanup and nonzero exit. Main-owned finalization remains supervised before final closed/flush.

Stdio inherits launcher authority; initialization is not authentication. See [access/lifecycle policy](agent/design-agent-runtime.md#transport-adapters-and-access-boundary), [messages](../phi-interactive/src/rpc/messages.rs) and [I/O](../phi-interactive/src/rpc/io.rs).

### Gateway

Gateway is a service mode, not a builtin/plugin capability. Both client entries require a running service and address service-owned Sessions; disconnecting leaves execution with the service. Gateway TUI shares the embedded interactive loop, but embedded instances execute independently. CLI manages the service, opens the browser and discloses tokens only to the terminal; there is no builtin `/web` command.

`phi-remote` owns transport, Web assets, device authorization and protected Gateway storage. The application supplies the deployment directory explicitly, composes the host, finalizes it in the service process and owns Session, settings and provider-credential persistence. See [Gateway design](design-remote.md), [service startup and client selection](design-remote.md#cli-and-web-entry-semantics) and [commands/setup](../phi-remote/README.md).

### Interactive

The interactive adapter obtains scoped attachment recovery and events. It subscribes before correlated recovery, then discards only through the matching actor boundary so already recovered deltas do not duplicate history. Lag/missing markers leave recovery pending or report failure rather than guessing. Queue chrome reconciles by pending submission identity, not text.

Pending interactions use the canonical lightweight read, shared by routing and display reconciliation. Failed reads preserve existing prompts and report errors. Reply receipts contain actual SDK answer status; queueing a transport response is not approval. See [recovery contract](agent/design-agent-runtime.md#snapshot-and-event-recovery) and [attachment operations](../phi-interactive/src/runtime/attachment.rs).

#### Capability composition

Throughout the interactive adapter, modules define capabilities, behavior and dependencies. `assembly.rs` selects them per component and injects collaborators for the shared input, dispatch, projection and render loop. Local and Gateway are current configurations, not capability categories or execution owners. Session transition and lifetime policy are supplied separately.

##### Component contracts

Module-defined boundaries apply to editor/completion/commands; Model, Switch and thinking selection; Session discovery, new/resume, deletion and branch navigation; conversation history/live display/disclosure; Activities observation/detail/control; permission/MCP prompts; Memory/MCP/auth administration; and extension/shell bindings, commands and results. These are responsibility families, not mandatory bundles, structs, traits, flags or directories.

Compose at the module's boundaries, not in fixed `Local`/`Gateway` or `Management`/`Selection` bundles. Declare capability dependencies explicitly; a data source does not enable administration. Disabled capabilities expose no interaction path and need no placeholder settings, fabricated collaborators or fallback reads. Components own interaction state, emit semantic actions and present results; application/SDK owners retain authorization, execution, acceptance and persistence. Concrete collaborators and constructors/builders suffice; no universal assembly facade or catch-all controller administration bag.

##### Example: ModelPicker

`ModelPicker` separates display/search/selection from optional `CatalogUpdates` (update/discovery tasks, results and notices). Local supplies a catalog and a safe draft shared with the Switch component; Gateway supplies the attachment's runtime catalog without updates. The draft is neither Settings nor accepted runtime configuration. Opening the picker and selecting a candidate do not write settings.

`ModelChoices` pairs the default provider and model from the caller's current `SwitchSettings` (the local draft or the runtime catalog's settings snapshot), not from its initial picker seed. Outside a nonempty `--models` scope, `/model` adds the configured default as a candidate only when both fields are set; it never substitutes the Session provider. Switch model editing adds that default only when its provider matches the provider being edited. RPC `RuntimeInfo` does not add a configured default candidate.

##### Mode policy

These are implemented combinations, not the only valid ones. Collaborator availability and application/transport authorization still constrain assembly.

| Assembly | Local (embedded) | Gateway client |
| --- | --- | --- |
| Application access | In-process attachment | Gateway attachment to service-owned Sessions |
| Shared capabilities | Session/runtime selection, reload and Prompt/Skill expansion using accepted resources; permission and MCP prompt presentation | Same; transport supports MCP elicitation cancellation only |
| Optional capabilities | MCP configuration, Memory administration, authentication, Activities, extension handlers, shell, Agent mentions, Workflow observation and queue editing | Omitted |
| Picker capabilities | Catalog updates, Switch editing and Session deletion are injected separately | Runtime catalog and saved-Session discovery without those operations or placeholder configuration |
| Resume choices | Local saved Session discovery | Service-side saved histories only; unsaved hosted Sessions remain absent after switching away |
| New/resume | SessionActivation prepares the target; SessionBindings stops and finalizes the outgoing root on replacement | Selects another attachment; outgoing Session keeps running |
| Exit | Cleans up owned execution | Disconnects; service retains execution ownership |

The saved-only Gateway Resume list is intentional. Newly hosted Sessions without an accepted first user submission expire after five minutes; see [Gateway lifecycle](design-remote.md#lifecycle-and-process-supervision).

<a id="commands-storage-and-resources"></a>

##### Interaction and acceptance

Both assemblies share editor, parsing, prompts, accepted-result installation, history projection and rendering. Components report their enabled capabilities; `InteractiveFeatures` projects them for discovery, dispatch, shortcuts and declaration filtering, including after recovery or Session selection. It neither defines capabilities nor enables behavior. Module-owned action support and application authorization still apply.

Administrative operations use injected collaborators and return results/notices, not runtime acceptance. Runtime selection emits an intent for the controller to submit to the application and [install only on acceptance](#transactional-transitions). Switch editing saves before selection; on request the controller reopens configuration after the attempt. `SessionSelection` owns sources and transition policy independently of deletion. Scoped attachments carry execution/runtime intents, not UI availability policy.

Implementation: [UI assembly](../phi-interactive/src/interactive/assembly.rs), [shared loop](../phi-interactive/src/interactive/mod.rs), [ModelPicker](../phi-interactive/src/interactive/components/picker/model.rs), [SwitchPicker](../phi-interactive/src/interactive/components/picker/switch.rs), [SessionPicker](../phi-interactive/src/interactive/components/picker/session.rs), [controller](../phi-interactive/src/interactive/controller.rs) and [Session selection policy](../phi-interactive/src/runtime/selection.rs).

### Resource configuration

`phi config` discovers/selects Skills, prompts and optional extensions without starting an Agent or requiring a catalog download. Bundled Skills remain discoverable before their user-directory links are installed; selection rules match only `builtin:skills/<name>/SKILL.md` identities (or their parent directories), never filesystem paths, keeping them distinct from user Skills. Built-in resources share one section with Extensions and Skills subheadings. Skill checkmarks represent persisted selection, independent of builtin availability. Unavailable Skills retain their selection, show the reason and render entirely dimmed; runtime loading still requires SDK-declared availability. Global/project selection and search are transient UI; startup/reload use the same resolved resource policy.

Project definitions take precedence over same-name global definitions with diagnostics. Home has no separate project `.phi` resource scope. Config syntax and exclusions/inclusions belong to [resource loaders](../phi-interactive/src/resources/policy.rs) and [config selector](../phi-interactive/src/cli/config.rs), not a new package/theme system.

### Saved Session listing

`phi list` reads recent saved Sessions locally without starting an Agent or discovering another process. Listing owns no live Agent observation or lifecycle policy. See [list](../phi-interactive/src/cli/list.rs).

### Error presentation

Execution failures display from canonical Transcript Failure entries. User-operation, transport observation and save errors remain view notices; tool errors remain tool results. None writes directly to the terminal. Recoverable control-flow failures remain typed and undisplayed unless they affect the user operation.

Print and pre-adapter fatal errors return to the terminal boundary with original context. RPC operations return structured errors; fatal I/O/observation, unreachable/unsupported interaction, execution or finalization failure produces a failed process result. Presentation depends on operation context, not just Rust error type or diagnostic-text matching.

## App Session and persistence

Session wraps SDK history with application provider/model/switch/mode, directory, permission and linkage metadata. It is a durable envelope, not a live execution owner. Branch-local runtime configuration comes from canonical Transcript entries; context window refresh uses the validated selected descriptor unless explicitly overridden.

TUI retains Session metadata, not a second full history alongside ConversationView. Controller construction performs no Transcript read. Rewind picker and Rewind extension tool-exchange events read history only when consumed and release it after labels/event capture. Accepted navigation captures editor text before replay/release; configure/reload discard unneeded accepted payload. MCP Save produces no accepted runtime payload. Startup/recovery and child detail release source history after projection. Temporary child-identity observations remain consumer-scoped. Metadata synchronization remains separate from save observation.

[SessionManager](../phi-interactive/src/runtime/session/manager.rs) is the application entry point for saved data operations. Below it, storage owns file paths and lock mechanics, discovery owns bounded lookup, and the journal owns JSONL append/recovery. Journals persist canonical Transcript entries, including Compaction/Reset markers and their heads, not duplicate text messages or a second app context-boundary list. Context-token metadata is derived from the SDK effective projection, never an execution authority; TUI retains that display value after releasing history. Legacy text-only message and compaction records are unsupported. Canonical Compaction entries require a valid head; journal loading does not infer or migrate context boundaries. Metadata-only delegated Sessions can require files even without conversation; ordinary empty-root omission is separate policy. Later invocations retain the instance's creation file. See [storage](../phi-interactive/src/session/storage.rs), [discovery](../phi-interactive/src/session/discovery.rs) and [journal](../phi-interactive/src/session/journal.rs).

Journals preserve Failure entries and their structured payloads, including failures without assistant output or turn identity. These entries qualify for saving under the empty-root policy. See [SDK failure semantics](design-sdk.md#durable-execution-failures).

**Storage leases.** Persistent or saved Session associations hold shared storage leases. Independent processes can resume the same disk history; short journal locks serialize reads and branch-preserving appends. Deletion requires exclusive ownership of the Session journal and its ordinary subagent sidechain tree before removing any journal. Teammate journals are independent. Stale-lock cleanup removes only locks proven unheld. Acquisition validates descriptor/path identity, obsolete openers retry, and the final lease release obtains exclusive ownership before removing its lock path. Process death releases OS ownership; residual files are recoverable without manual deletion. Exact file-lock rules and DTO fields belong to [file ownership](../phi-interactive/src/session/file_lock.rs), [storage](../phi-interactive/src/session/storage.rs) and [RPC messages](../phi-interactive/src/rpc/messages.rs).

Runtime checkpoint/finalization policy and retry obligations are defined in [application persistence](agent/design-agent-runtime.md#application-session-and-persistence). UI never writes parent/child files. Saved projections do not restore execution, authority or mailbox replay.

Application delegation, discovery and messaging validate Session associations and use SDK admission, not an application scheduler. Human additions normally enter as Session prompt submissions; the Agent decides whether to execute or delegate. Admission, completion, message delivery and persistence remain distinct. See [parallel Agent design](agent/design-parallel-agent.md) and [application associations](../phi-interactive/src/runtime/session/lifecycle.rs).

## Interactive event loop

The loop multiplexes attachment events/interactions, child observations, MCP/extension/model tasks, terminal input and render scheduling. It updates projection and asks TuiRuntime to paint; it does not advance Agent execution or deliver outcomes.

On owned-Session exit, retain terminal input and raw mode while awaiting root cleanup, polling every 50ms. If any associated generation has in-flight hooks, warn once that another Ctrl+C forces exit and unfinished work may be lost. After that warning, Ctrl+C restores the terminal and exits with code 130 without awaiting remaining finalization. Shutdown frames bypass extension render hooks. Normal completion stops input reporting after the final frame; TerminalGuard restores terminal modes on drop. Remote detach does not stop service-owned Sessions.

### Input readiness and paint ordering

The application owns one Crossterm `EventStream`, constructed after entering `TerminalGuard`. `terminal::next_terminal_event` asynchronously waits until the earliest selected-view clock or render deadline, capped at 50ms for passive observation. Waiting releases the current-thread Tokio executor instead of blocking it in synchronous terminal polling. Events use the shared `KeyInput::from(Event)` normalization; ignored/release events are skipped, deadline expiry returns Idle, and source errors/EOF fail explicitly. Cancelling a deadline wait must not consume later input; zero-duration waits still accept already-ready events for shutdown escalation.

```text
observe Agent and permission state
  -> wait/probe EventStream -> route ready input (if any)
  -> paint a due frame or advance one replay batch -> yield
```

Resize/focus events update runtime state without prematurely dispatching keys. A newly mounted permission or elicitation prompt requests an immediate frame; a key already ready in that round is not routed into the unpainted prompt. Main and selected-child input mutations paint before returning to background observation; Interactive priority has no timer delay. Ordinary background rendering remains coalesced and paced by TuiRuntime. Replay batches do not restart the new-frame deadline. While replay is pending, each round still observes Agents and permissions, probes terminal input without waiting, and paints at most once. Editor updates can repaint the preview without waiting for complete history; only completed output acknowledges the matching conversation's paint receipt and permits history retirement. There is no additional fixed observation throttle, application-owned reader thread or input queue.

Startup Hook trust uses synchronous input before stream construction. Active interaction and shutdown escalation use the same stream, never concurrent poll/read. Normal and forced teardown drop the stream before terminal mode restoration; error paths preserve that RAII ordering.

Ctrl+V requests a background clipboard read without taking ownership of terminal input. It follows Pi v1.6.0's [`InteractiveMode.handleClipboardPaste`](https://github.com/earendil-works/pi/blob/v1.6.0/packages/coding-agent/src/modes/interactive/interactive-mode.ts): prefer copied paths, then a temporary image file path, then text. Phi retains clipboard image files for the interactive run; pasting a path neither attaches an image to the prompt nor grants `Read` access.

### Transcript Viewer

The merged `tuiMode` setting selects the startup mode (`classic` by default). Fullscreen has a fixed input area and a scrollable conversation. `/tui fullscreen` and `/tui classic` switch modes in-process; `/tui` reports the active mode. Switching does not restart the Agent or persist settings.

The event loop owns the active view mode; the shared `TuiRuntime` tracks the current terminal paint target. Both modes use the same runtime. A temporary return to the primary screen for native scrollback or an external editor does not change the active mode. `/new`, `/resume`, and `/rewind` rebuild the session projection and discard session-owned widgets while retaining the terminal runtime and input surface.

In fullscreen, chat and Transcript Viewer share a retained layout for the selected main or child conversation, with separate scroll positions and disclosure overrides. Use the wheel in either view and Page Up/Down in chat. `app:toggleBlocks` (Ctrl+O by default) opens the viewer at the tail with no viewer-specific overrides. In the viewer, `j`/`k` scroll, `g`/`G` jump to the start or tail, and `{`/`}` jump between user prompts, [aligning each target at the top](tui/design-tui.md#clamped-and-exact-anchors) even when it is already visible on the last screen. From the tail, `{` jumps to the latest prompt. The toggle action's global binding, Esc, `q`, or Ctrl+C closes the viewer and discards its overrides; chat keeps its own position, overrides and draft. Permission and MCP prompts also close the viewer. Fullscreen overrides do not change classic disclosure.

In the viewer, `[` leaves the alternate screen, appends expanded retained content to native scrollback, and pauses TUI painting. Esc, `q`, or Ctrl+C returns to fullscreen chat; a permission or MCP prompt can also bring the TUI back. `v` opens the expanded snapshot in a temporary file using the configured editor, temporarily releasing terminal input. Both exports ignore local folds and selection, respect the retained-history cutoff, and neither edits the conversation nor reloads evicted history. The terminal library [owns row layout and screen mechanics](tui/design-tui.md#retained-display-viewports).

#### Fullscreen mouse interaction

Fullscreen captures the mouse; classic leaves selection to the terminal. Fullscreen chat and Transcript Viewer use the same rules for visible block text:

| Target | Left click |
| --- | --- |
| Title text outside a file path, or output text | Toggle disclosure if the block is collapsible, including `Write` and `Edit`. |
| Recognized path in a `Read`, `Write`, `Edit`, `Grep`, or `Glob` title | Open the same `file://` URL with the system handler, without folding. In `Read [file.rs:209-239]`, the range `:209-239` is outside the link and can toggle disclosure. |
| Padding or block separator | No action. |

Only recognized local paths in tool titles become file links; paths printed in tool results are not automatically linked. Relative paths resolve against the displayed Session's working directory. When OSC 8 is enabled, the terminal can open the link using its own gesture. If fullscreen receives the click instead, the application opens the same URL without suspending terminal input, even if OSC 8 is disabled. This does not use the editor configured for `v`.

An application click requires an unmodified left press and release in the same terminal cell without an intervening drag. A drag never folds a block or opens a link, even if it returns to the press cell. Permission and MCP prompts retain input precedence.

Dragging from visible text, including a file path, highlights the selected graphemes across visible rows using ANSI reverse video, not the terminal's native selection colors. Releasing preserves a nonempty selection without copying it. A new press, scroll movement, jump to either end, layout refresh, resize, focus loss, or switch between chat and the viewer clears it. Selection does not change disclosure or conversation content. For native selection and copying, use the terminal's mouse override (often Shift+drag).

### Passive observation

Subagent, Activities/Bash detail and Agent-mention catalog reads own cancellable async requests. Loop turns start needed reads and apply only finished results rather than awaiting unfinished queries. Root/registration replacement and owner drop abort obsolete work; applying child detail or Bash selector/output results rechecks the current target. Catalog refresh follows initial attachment and runtime-replacement/failure/lag observations, not every keystroke.

Observation freshness and repaint intent are separate. Hidden child text cannot invalidate unchanged parent headers; background metadata can update activity/navigation data without changing the parent conversation. Activities observations update the cached list even while the panel is closed, without requesting panel paint. Selected-child detail changes compare actual projection, usage and run state. Permission observation remains active independently of detail visibility.

These boundaries do not make all operations nonblocking: explicit user workflows, extension render hooks, changed-content layout and terminal painting may still await or run synchronously. Cooperative replay yields between batches, but event readiness and zero-delay scheduling cannot preempt layout, an individual write/flush or synchronous replay fallback. Measurement scope and remaining stalls belong to [TUI performance](tui/design-tui-performance.md#latency-evidence-and-limits).

History restoration reconstructs [subagent metadata and status](#main-view-child-projection-only) from parent links and admission history without reading child history. Opening a detail view reads canonical child history through the scoped attachment.

Implementation: [UI loop](../phi-interactive/src/interactive/mod.rs), [main projection](../phi-interactive/src/interactive/agent/events.rs), and [child projection](../phi-interactive/src/interactive/agent/subagent.rs).

## UiState projection

UiState owns TuiRuntime, editor/overlay state, queue originals and installed runtime declarations; active_menu tracks the picker category for Switch-specific exit handling. Its TUI-private ConversationView owns display blocks and indexed mutation, history projection, one optional live route per view, usage/status, view notices and retained/paint state. Display event mapping and live snapshot reconstruction belong to ConversationView; the main adapter retains submission/queue accounting, recovery retries and read-only save observation. Assistant text observation is private view state, not optional text-block presence: image segmentation clears the text route without clearing that observation, and image-only output does not set it. Run-status observation remains independent of both. UiState has no implicit dereference bridge to conversation state. Neither owns canonical history, tool authority or execution state. Application UiBlock retains identity/group/tool correlation and uses the [TrackedBlock display contract](tui/design-tui.md#display-transcript). ConversationView supplies borrowed display views; application projection revision, retained boundaries and pinning remain application-owned.

Main frames compose terminal/editor/menu chrome with the main conversation. Child frames accept only ConversationView + Session; child detail constructs no TuiRuntime/input mount/editor. History replay is display-only, while the main interaction adapter seeds editor history separately. Selected-child refresh validates branch fingerprints, then applies new entries and live changes without replacing block identity, expansion, clocks or the retained/painted history window. Provisional content reconciles in canonical order by content position and tool-call ID; repeated observations do not duplicate content or usage. Non-append history changes, compaction or Session/working-directory changes rebuild the projection; invalid observations preserve it for retry. Passive refresh reads full snapshots through an owned async request, then scans branch fingerprints when applying the result and releases source history after projection. A ready result is applied only if the child still needs that view; data-only changes do not imply parent invalidation.

Startup assembly resolves `hideThinkingBlock` for main and child conversation views (default: `false`). Gateway TUI uses the client's local preference; if local settings fail to load, it warns and hides thinking blocks without blocking attachment. When hidden, live events, snapshot recovery and history projection do not create thinking display blocks, so neither classic disclosure nor Transcript Viewer can reveal them. This preference does not change SDK events, model reasoning or saved history.

Restore/rewind/compaction rebuild selected-branch display; public events incrementally update it. One message can contain ordered text/image blocks under a visual group. Inline image data becomes semantic terminal images; URL/undecodable sources use fallbacks without UI network fetches.

Run cancellation is incremental: SDK completion events finalize existing content before `RunCancelled` ends live routes, tool timers and run status and adds the cancellation notice. It preserves block identity, notification position, expansion intent and the retained history window; cancellation itself never requests history replacement. Queued input restoration happens after preceding commit events and retains the current editor draft. Failed abort requests leave live projection and queued input intact.

Coherent recovery after event loss/failure preserves editor/overlay state, expansion intent and retained view notices while replacing execution/history projection. View notices are not persisted in the Transcript; Session/branch replacement still starts a fresh notification projection. Restoring subagent status is silent. Same-Agent history recovery restores its display while preserving observed links and outcomes, selected detail and descendant attachments; historical links seed missing subagents without overwriting live observations. A parent Agent ID change clears subagent state and selection. A registration change under the same ID cancels pending observation reads and rebuilds subscriptions without clearing status or selected detail. Live observation transitions, not display reconstruction, produce status notifications. Covered deltas are not replayed; later events remain queued. Existing queued chrome retains original editor/paste text for still-pending IDs, while committed/discarded IDs disappear. New attachments do not invent unknown queue payloads.

See [UI state](../phi-interactive/src/interactive/state.rs), [block projection](../phi-interactive/src/interactive/components/conversation/blocks.rs), and [attachment recovery](../phi-interactive/src/runtime/attachment.rs).

## Keybinding design

Phi's keybinding design is inspired by [Claude Code's keyboard shortcut design](https://code.claude.com/docs/en/keybindings): shortcuts use **context + key → action**, and `null` explicitly unbinds a key in that context. Phi defines its own action catalog, defaults, and reserved-key policy.

The application owns shortcut policy; `phi-tui` owns [terminal input normalization and focus routing](tui/design-tui.md#input-routing). The SDK does not interpret keymaps.

[The application keymap](../phi-interactive/src/interactive/keybindings.rs) separates three responsibilities:

| Layer | Responsibility |
| --- | --- |
| Action catalog (`ACTIONS`) | Gives each shortcut action one stable ID, a typed `UiAction`, and the contexts in which it can be bound. The same ID can be used in more than one context. |
| Default bindings (`DEFAULT_BINDINGS`) | Map context and normalized `KeyInput` to typed actions. Default keys are not part of the action's identity. |
| Configuration policy | Checks separately whether a key can be overridden in that context and whether the target action is open to user configuration. Registering an action does not expose it, and exposing it does not release any reserved key. |

`phi config --keybindings-schema` exports JSON Schema to stdout from the same Rust action catalog, defaults, and editable-key policy used by the terminal client. The schema is an optional editor aid; terminal startup and `/reload` do not read or generate it.

The terminal client reads `keybindings.json` from the global Phi configuration directory (`~/.phi` or `$PHI_CONFIG_DIR`). It is client-local, not project or Session configuration. It loads at startup and is reread on a successful `/reload` of resources; Session switches retain the loaded map. A missing file means defaults. An unreadable or malformed file warns and leaves defaults at startup or the previous map on reload. Invalid individual bindings are reported and skipped without discarding valid ones.

User overrides are keyed by `(context, key)`. They replace only that slot; assigning a new key to an action does not remove its other bindings. An omitted slot does not override anything. `null` is an explicit no-op: it still passes key validation and, if accepted, stops lookup instead of falling through to a global binding. Key names are normalized before duplicate detection within a context. Multi-step sequences are not supported. See [configuration and currently exposed actions](../README.md#keyboard-shortcuts).

Defaults and valid overrides are compiled before generation-scoped extension bindings. Extension shortcuts cannot take protected keys or replace an existing resolver match, including a `null` override. Assembly filters out unsupported actions before installing the effective resolver. The focused widget handles input first; an ignored key can reach context lookup, then global fallback. Capturing widgets consume unhandled input rather than leaking it to the background. Global bindings are fallbacks, not hooks that bypass focus. Local text editing and fixed widget controls need not go through the action catalog.

A resolved shortcut dispatches the typed action rather than simulating its default key. The prompt surface still owns decisions such as accepting argument completion before submitting. Where a shortcut is shown dynamically, such as the queued-message edit hint, the hint reflects the effective binding rather than a hardcoded default.

## Input and prompt flow

```text
Editor/command routing -> original TurnPrompt submission
  -> SDK preparation: generation-scoped prompt expansion hook
  -> policy validation/admission -> canonical commit -> projected history
```

The standalone TUI consumes the optional CLI startup turn once, ahead of terminal input. It routes the turn through the interactive submission path without an editor history entry or editor dispatch. Startup input does not trigger [local shell commands](#local-shell-commands).

While a run is active, `chat:submit` requests Steer and `chat:followUp` requests ordinary Follow-up (Enter and Alt+Enter by [default](#keybinding-design)). Idle requests start immediately through SDK dispatch. Queue ownership, safe points and drain policy remain SDK-owned. Commit/discard events correlate queue projection by submission ID, even for identical text; `DispatchFailed` discards restore matching queued originals ahead of the current draft before recovery. Run cancellation also restores queued originals.

When queue editing is enabled, `queue:edit` (Alt+Up by default) in the editor, slash menu or file mentions requests withdrawal of all locally projected queued submissions through the attachment. Only SDK-confirmed withdrawn originals are prepended to the current draft, Steers before Follow-ups and FIFO within each group, separated by blank lines. Multiline originals and whitespace-only drafts are preserved. A successful nonempty withdrawal closes the slash/file-mention menus without stopping the run or rebuilding conversation history; an empty result or failed request leaves queue originals and draft intact. Later `Withdrawn` discard events only retire queue projection, never restore the text again. Unconfirmed inputs are not restored automatically.

Queued status rows use the same dispatch order and collapse display whitespace without modifying stored originals. The edit hint appears only for a nonempty queue with editing enabled and an effective editor binding. Current embedded assembly enables queue editing; Gateway assembly omits its binding, action and hint. See [SDK withdrawal semantics](design-harnes.md#turn-and-agent-loop-model).

Modes submit original input. The SDK runs `UserPromptSubmit` before admission. Recognized Prompt/Skill input passes the `UserPromptExpansion` hook boundary, then expands through the application expander installed with [generation-scoped committed resources](agent/design-agent-runtime.md#prompt-resources). Expansion contributes content and `TurnToolPolicy` together; SDK merges and validates policy before admission/commit. Activation follows the [SDK outer-turn scope](design-harnes.md#turn-and-agent-loop-model), not expansion or a grant-save operation. Permission answers refresh confirmed durable grants from the attachment and show separate [save warnings](agent/design-agent-runtime.md#application-session-and-persistence), without a second grant call.

Startup Agent and Prompt/Skill diagnostics come from coherent recovered capabilities, not client ContextFiles. The interactive adapter prints them to stderr before entering the terminal and waits for Enter when stdin/stderr are terminals; recovery/subscription still has one owner. Warnings remain initial-only. Diagnostics display a category heading, indented path and indented reason: `[Config error]` for fatal config failures; `[Agent conflicts]`, `[Prompt conflicts]` and `[Skill conflicts]` for skipped resources. RPC runtime observations expose `agent_diagnostics` and `prompt_diagnostics`; interactive recovery carries the matching typed declarations. Prompt/Skill diagnostics carry a `resource` category; absent categories default to Prompt. Footer `auto` labels use committed `compactEnabled` facts installed on acceptance/recovery; child views use their own runtime fact. Missing facts in saved-only child history omit the label without client-config fallback. MCP notify/show-status preferences remain startup-captured client presentation choices.

Footer paths come from the displayed Session, never process cwd. Runtime observes Git facts off the render path; Gateway carries host-side observations. `interactive/workspace.rs` follows the actual render target, including the main view shown during permission interactions, and discards pending observations on attachment or displayed-Session changes. Child observations resolve through the owning attachment's validated Session links and support saved-only history without starting an Agent. Main and child footers share directory matching and omit branches from foreign directories. Git facts are transient observations, not Session metadata. File completion binds the selected Session's absolute directory; missing/relative directories never fall back to process cwd. Native Gateway TUI completion remains same-host filesystem access.

Skill discovery exposes name, description and path; full SKILL.md content loads on demand. Loading a Skill adds context, not tool policy; scripts use ordinary governed tools. Skills, templates and file mentions cannot bypass governance. Intent terminology follows [domain definitions](design.md#intent-submission-prompt-and-turn).

In interactive prompt routing, a leading `@name` is directed Agent intent only when `name` exactly matches the current Agent catalog; otherwise it remains a normal file-mention prompt, with or without trailing text. Agent names take precedence over identical file paths, consistently with file-reference extraction. `@agent` passes exact original user text plus typed named-Agent intent to the master, never directly spawns from UI. If the `Agent` tool is unavailable, the SDK rejects the submission and the TUI reports the error. The Agent creates/assigns through scoped Manager protocols; directory preparation is separate. Directed creation cannot be satisfied by retained assignment. See [directed delegation](agent/design-worktree.md#directed-delegation).

All submission modes use [application submission coordination](agent/design-agent-runtime.md#memory-preparation) over SDK-owned Memory hooks and context accounting. UI projects typed submission/readiness notices from scoped attachment observations, never constructs or retrieves execution-side Memory context, and paints restored history without waiting for startup. Successful manual injection uses the same Dim notification as automatic injection, prefixed with `/memory-inject ·`; an omitted prompt creates no User display block. Notifications remain UI-only, outside the canonical Transcript. Retrieval and manual injection follow [SDK Memory](design-sdk.md#memory-and-tape).

### Local shell commands

In the embedded TUI, an editor submission beginning with `!` or `！` after leading whitespace takes the local Shell path before model admission. The editor shows `bash` mode and skips file-mention completion and context injection. Gateway TUI does not run these commands.

The SDK runs the command in the Agent working directory using `$SHELL` (or `/bin/sh`) and reuses [managed Bash capture](design-sdk.md#bash-output-capture). This is a host-authorized action, not a model tool call. The TUI shows one collapsible `!` block and retains it across live history recovery. Neither the command nor the result enters editor history, the Session Transcript, or model context.

Ctrl+b opens the foreground command selector for passive handoff; Ctrl+Shift+b (resume policy) does not apply to local Shell. After handoff, the execution appears in Activities and its result updates the same `!` block without generating model feedback or resuming an Agent turn.

A future version may pass a user-entered Shell command to the model as a user message rather than as a tool call.

### Prompt and Agent tool settings

Prompt templates and Agent definition files configure tool use through YAML frontmatter; their bodies remain prompt content, not tool implementations.

| Resource | Field | Effect |
| --- | --- | --- |
| Prompt command | `allowed-tools` | Outer-turn invocation pre-approval; does not select or add tools |
| Prompt command | `disallowed-tools` | Remove whole tools for that outer turn |
| Agent definition | `tools` | Select Phi-governed tools; no invocation approval |
| Agent definition | `disabled-tools` | Remove whole tools from that selection |
| SKILL.md | None | Context only; every tool-related field is unsupported |

Values use YAML string lists (recommended) or comma-separated strings. Bare names and `Tool(pattern)` use SDK `ToolRules`; only `allowed-tools` retains invocation patterns. All selection/removal fields normalize specifiers to whole tools: `Bash(git push *)` removes/selects Bash, not just matching commands. Empty lists add no entries; Agent `tools: []` selects no Phi-governed tools, while omitted `tools` adds no selection restriction. Duplicates normalize to sets. Agent file removal wins selection overlap; Rust declaration conflicts remain errors. Empty strings/items, non-string entries, maps, malformed specifiers and unsupported tool-field aliases are rejected with file, field and original Markdown line/column diagnostics. Skill headers reject unsupported fields. Resource metadata schemas remain distinct; this is Phi's contract, not a universal Markdown standard.

Agent `tools`/`disabled-tools` select or exclude ToolSearch as a Phi-governed tool. An available ToolSearch loads eligible Deferred and Codemode tools for direct calls independently of Codemode. Agent and Prompt fields reject `MCP`/`mcp`, individual MCP tool names and server/tool patterns; configure MCP exposure through `exposure`/`toolExposure`. Validation uses [candidate MCP contracts](design-sdk.md#tool-registry). Removing ToolSearch does not disable MCP, withdraw loaded declarations or change invocation permission.

Selection/removal and pre-approval remain separate under [SDK tool availability](design-sdk.md#tool-registry) and [authorization](design-sdk.md#permission-and-sandbox-model). See [user examples](../phi-interactive/README.md#prompt-and-agent-tool-settings).

### Tape keyword prompts

Only original user-authored input—including directed master input—can produce trusted keyword-anchor evidence. TUI never creates it, matches keywords independently or authorizes mutation. Generated task/definition text cannot relay that permission to children. Consumption/cleanup remains inside SDK gate/finalization.

## Retained history and Ctrl+O

Main and opened-child views each use a byte-budgeted history window measured against both expanded and collapsed footprints, not terminal height. Child status in the parent view does not read or retain child history. In classic, `app:toggleBlocks` (Ctrl+O by default) toggles collapsible blocks in the selected conversation's retained range; in fullscreen it toggles [Transcript Viewer](#transcript-viewer). Fullscreen clicks change disclosure only in the active viewport. Folding preserves canonical content and does not refill evicted history.

In classic, buffer or expansion changes can require renderer-owned replacement. The application keeps one selected render target through preparation, paint and acknowledgment; a view-source switch requests replacement independently of numeric history revisions. Prepared frames reject another view's paint/ack path. Only successful primary paint acknowledges the selected source and retained boundary or permits retirement of unpinned groups. Fullscreen painting does neither.

See [retention and replacement](tui/design-tui-performance.md), [block rendering](../phi-tui/src/widgets/transcript/render.rs), and [UI projection](../phi-interactive/src/interactive/components/conversation/blocks.rs).

## Event projection and persistence

Public scoped events route started/finished tools by call ID, not latest block. Replay reconstructs the same identity. SDK supplies semantic diffs; the application maps them to TUI primitives without recomputing the patch. The application annotates isolated delete/insert pairs within each hunk for inline emphasis (skipped if either line exceeds 4 KiB). Magit-inspired tokens separate case-based word chunks, ASCII digit runs, and individual punctuation and whitespace graphemes. Leading indentation is not emphasized. Both sides keep their own text; the TUI renders the supplied ranges.

### Turn completion summary

Interactive records the main Agent's outer turn ID and provider/model at `TurnStarted`. Matching [SDK terminal progress](design-harnes.md#outer-turn-settlement) consumes that pending summary once. The TUI shows elapsed time and token usage only if at least five distinct tool calls started and the terminal progress supplies a transcript leaf.

Live projection appends the summary as a view-only notice. Recovery can consume matching progress from the coherent snapshot before rebuilding history. It places retained summaries using `terminal_leaf_id` on the selected transcript branch, after the display block or complete tool group at that boundary. Hidden entries and results that update a tool in place can still anchor to the preceding display block. If the anchor cannot be resolved on the rebuilt branch, drop the notice rather than reuse its old row offset or infer a match from an assistant's inner turn ID.

Summaries are not written to the Session JSONL, included in model context, or reconstructed on resume.

### Tool display projection

Interactive derives tool titles and input summaries from the invocation for live calls, history and child views. Unknown tools show the original invocation. A live `ToolDisplay` from the start event or snapshot replaces the defaults: the tool name is the fallback title, but omitted input, suffix and content stay absent. Replay uses invocation and result facts without an Agent runtime or extension callbacks.

Nonempty inputs are bracketed. Read headers show the requested range; results give the actual range. Grep and Glob show the original argument JSON and link only the value of a valid top-level `path`. Except for Write, any supplied display content is prepended to successful results only.

Interactive supplies the `└╴ ` detail prefix and dim `+N lines` formatter for ordinary tool output and collapsed user text. [TUI layout](tui/design-tui.md#display-transcript) determines the hidden count and wraps the summary.

**Write** uses the supplied content as its body from call start, regardless of confirmation. It trims trailing CR/LF from the display copy. If more than 10 source lines remain, Interactive supplies the cutoff and remaining-line label; expansion reveals the rest of the copy. The block uses a header gap and no detail glyph. Completion keeps the preview and its expansion state: success adds no text; a nonempty failure diagnostic appears below it in error styling. Neither the written bytes nor the result stored in the Transcript and delivered to the model changes.

Bash invocation summaries show the requested timeout. A successful background handoff receipt identifies the effective mode in live and replayed views. Collapsed Bash results show up to five final wrapped rows. Interactive uses the SDK to omit the trailing truncation notice from successful display copies. The full result text, including the exit status and any truncation notice, supplies the preview for nonzero exits. A separate warning below the preview shows the retained line count, the byte limit for byte truncation, and the full-output path when available. The tool result notice reports partial-line sizes.

Codemode displays JavaScript source without abbreviating HOME paths to `~`. When truncated, ` … N more lines` appears inside the square brackets. Input and output share expansion, including before output arrives. Collapsed output retains its original line-count summary; expanded output preserves text-region headings and previews the first 100 characters per region with a Dim ` ...` suffix. Script failure diagnostics use `<script_error>` tags in the tool result. Full-output links and failure diagnostics remain outside region previews and appear only when expanded. Nested calls project into indented tracked blocks from public events and canonical history/result summaries, displaying tool headers, inputs, status and available duration, never output, error bodies or diffs. Nested Bash follows the same timing rules as direct Bash, not the Codemode audit duration. Nested headers remain visible when the script is collapsed; missing terminal observations remain unknown, never inferred successful.

`TurnFailed` and SDK `PumpFailed` request coherent recovery. ConversationView projects Failure entries through the same typed mapping for live recovery, replay and reopen; neither live events nor `snapshot.latest_error` duplicate the provider error. Provider notices preserve usable diagnostics and use kind-specific fallback text for empty or recognized raw errors. Terminal provider unavailability is an error even if no retry was admitted. A recorded retry count appears before the diagnostic. Live `retry_cancelled` adds a transient error notice with the retry count when available; replay shows only the original provider error. Local transport/save notices remain ephemeral.

ConversationView projects `ProviderRecovery` into a transient backoff countdown or context recovery status. On reconnect or event loss, it restores any active backoff from the live snapshot without restarting the countdown.

Esc dismisses the active slash menu, file completion, or argument hint without changing the draft. When the editor has no completion to dismiss, Esc stops the identified foreground user shell without interrupting the Agent, cancels a projected provider backoff, or interrupts the observed Agent turn, in that order. Ctrl+C targets the foreground user shell or observed turn, without cancelling backoff separately. A projected backoff remains the Esc target at zero; if the selected target is no longer eligible, the request has no effect. Background Bash remains available for explicit stop in `/tasks`.

**Open design:** During backoff, Esc cancels the backoff while Ctrl+C interrupts the turn. This distinction may be revised.

Footer usage accumulates per-assistant usage, not cumulative turn usage again. Status, tool timing and notifications are transient. Only the selected view advances display clocks. Bash shows `Elapsed` after SDK reports a successful spawn. On completion or cancellation the UI stops the clock and removes `Elapsed`; only an SDK duration produces `Took`, even if it arrives later. A live snapshot can restore `Elapsed`, but transcript replay does not reconstruct `Took`. See [Bash execution timing](design-sdk.md#bash-execution-timing). Clock updates request Animation rendering, child observations request Background rendering, and input/resize retain higher priorities. Failure presentation branches on typed kind, not text. Exact labels/timer periods belong to UI code.

Streaming does not deep-copy canonical history per delta. The interactive adapter polls association save observations independently of execution events. The attachment save cursor deduplicates association/failure warnings and reports recovery only after matching successful completion with no pending save. Missing/unreadable status never implies success. Finish/cancel event consumption never requests another checkpoint. Metadata changes, transitions, finalization and deferred branch saves retain [application persistence policy](agent/design-agent-runtime.md#application-session-and-persistence).

## Subagent presentation

Instance owns execution/history and child admission/completion observations. Application SubagentProjection owns presentation/navigation only.

Child views validate the parent/child association and wrap coherent live recovery or saved history. Live views include the instance's current history, including later invocations. See [application child views](../phi-interactive/src/runtime/session/lifecycle.rs).

### Main view: child projection only

Foreground delegation, including legacy links without a recorded mode, shows the child outcome on the matching Agent tool title as a colored marker and dim `name · status` text. The marker is `[-]` while running, `[x]` on completion, `[!]` on failure or interruption, and `[ ]` on cancellation. The tool result and child status update independently: interrupting the wait does not stop the child. Other calling tools use a separate status row. Without a matching call in the display, neither a suffix nor a row is added. Resume uses the same projection without generating notifications.

Background delegation uses live notifications rather than a title suffix or status row. Resume restores child metadata, not those notifications.

Child tools, reasoning and messages appear only in child detail. The master's own response remains normal conversation output.

### Child view: detailed TUI

Opening a live child exposes that instance's detailed history, live tools/content and scoped interactions. Classic disclosure and fullscreen browsing use the selected child's retained display history. Historical reads never create a runtime or move files. Only the selected detail view retains child history projection. It releases its source Transcript snapshot after projection.

Activities and Checklist open child details through a separate background read. The requesting panel stays open until a current result is applied; closing it, changing selection or replacing the master Agent or its registration invalidates the request. Opening a detail does not read any other child history.

Authorized descendant observation keeps permission requests actionable even when details are closed. Viewing, closing or returning never starts, cancels, checkpoints or consumes outcomes.

### Keys and notifications

Configurable shortcuts below are shown with their [default keys](#keybinding-design).

| Context/key | Action |
| --- | --- |
| Main Ctrl+T | Toggle Checklist progress expansion in the status area |
| Child Ctrl+T | Toggle the main conversation’s Checklist expansion; the child view does not display progress |
| `/tasks` | Open the Tasks overlay |
| Tasks Tab / Left / Right | Switch Checklist / Activities |
| Activities Up/Down, Enter | Select activity; enter child view or open Bash output |
| Activities Ctrl+D | Cancel selected child's initial invocation, interrupt its later active turn, or stop selected running Bash |
| Main / child Ctrl+b/B | Open a foreground Bash selector; Enter confirms passive/resume respectively |
| Bash selector Up/Down, Enter | Select and background one command |
| Bash selector Escape / Ctrl+C | Dismiss without backgrounding; preserve the editor draft and child view |
| Bash output Ctrl+b/B | Background the selected foreground Bash with passive/resume respectively |
| Tasks overlay Escape / Ctrl+T / Ctrl+C | Dismiss, not cancel |
| Child Escape | Return to main, not stop |
| Permission prompt Escape | Cancel the pending tool call without aborting the turn |
| Main turn interruption | Stop the observed turn and its foreground Bash; accepted children continue |
| Child invocation cancellation | Cancel initial execution, retaining the accepted instance with automatic activation suspended |
| Ctrl+O | Classic: toggle expandable blocks. Fullscreen: open or close Transcript Viewer. |

The resume shortcut requires a terminal that distinguishes Ctrl+Shift+b from Ctrl+b. The selector reads foreground commands from the selected Agent's snapshot. Confirming handoff waits for SDK acceptance, not for an Activities refresh.

For a later child turn, Ctrl+D sends the observed `turn_id` to the SDK. If that turn is no longer active when the instance handles the request, it leaves the current execution untouched.

UI notifications identify the child and completion state without stealing focus; they do not determine [model wakeup or execution feedback](design-harnes.md#execution-feedback). A retained user-cancelled child rejects ordinary Agent messages; automatic results/reports remain passive until a direct non-Internal user/host submission successfully starts execution. Viewing the child, switching attachments or reloading its runtime does not resume it. Permission requests stay child-scoped and cannot be silently approved or hidden by projection. Interaction list/replies use canonical scoped operations; switching/detaching does not close them.

The Tasks overlay separates Checklist (recorded work and progress) from Activities (`agents & commands`). Activities projects ordinary subagents admitted during the current AgentSession, including finished ones, and excludes restored child history. Agent rows use the same colored markers as Agent tool titles (`[-] [agent] name · foreground/background · running`). Everything after the marker uses the default text color. Known delegation modes remain visible after completion; unknown modes are omitted. Unlike the tool title, Activities follows the live child's current or latest turn, falling back to the delegation outcome when turn progress is unavailable.

Commands shows only background-managed Bash from the attached instance and explicitly foreground-delegated children, including terminal executions still retained by the SDK. Background management begins through explicit background startup, Ctrl+b/B handoff or automatic foreground-timeout handoff. A background child's internal Bash does not appear in its parent's Commands. Bash rows use the shared running, completion, failure and stop markers. Activities does not display Bash duration. If displayed, duration must cover spawn through process completion, including time on both sides of a handoff.

`activities.rs` owns Checklist and Activities projection; the SDK retains execution authority. `TaskRefresh` observes changes to the attached instance and child snapshots and reads Activities asynchronously. Opening `/tasks` renders the latest available projection. If a handoff update is pending, Activities incorporates it when observation completes. The status area and Checklist read the same application-owned task snapshot; the floating Checklist has read-only access and holds no version of its own. Refresh updates the snapshot once, without forwarding it to the overlay. Status expansion is independent of Checklist selection and scrolling. `overlays.rs` owns active-panel dispatch, mounting and dismissal; business modules own panel state, input and layout.

Opening and refreshing Bash details use the same scoped read through `AgentAttachment`. The detail shows the SDK-retained output tail and a file path only when the SDK reports a spill. See [Bash output capture](design-sdk.md#bash-output-capture).

Team projection shows instances; TaskList projection shows recorded work. Neither UI nor notifications infer Task completion from execution events. Task completion/deletion is separate from Session/instance lifetime; [Task and Team design](agent/design-agent-task.md) owns those rules.

Canonical authorship stays SDK-owned: directed input is User, delegation records Assistant ToolCall/one admission ToolResult, child feedback is Agent content in the creator, and projection adds no history entry. Provider wire conversion cannot change canonical authorship.

## Commands and application control

Controller intercepts semantic commands before expansion/dispatch. Model/switch selection, new/resume/rewind, reload, login, MCP and Memory views enforce readiness at their owning boundary. Skills/templates remain prompt expansion, not privileged commands.

Model/Switch editors, login, MCP auth instructions and Memory administration are interactive application workflows, not automatic RPC capabilities. MCP operations and Memory injection use scoped application operations, without RPC endpoints. Extension declarations are not suppressed merely for sharing a builtin name. Security and diagnostic-only `/mcp-auth` contracts follow [application policy](agent/design-agent-runtime.md#configuration-write-access) and [lifecycle/adapter policy](agent/design-agent-runtime.md#lifecycle-and-adapter-policy); The UI presents usage and errors for the diagnostic command. Local login prompts and completion are polled without blocking the interaction loop or owning durable lease state. Browser sign-in falls back to a device code when local callback ports are unavailable; dropping the authentication owner aborts its login task.

Rewind omits Failure entries from the picker and search. They remain in the Transcript and conversation view.

Rewind projects canonical history plus optional [process-scoped Tape annotations](agent/design-agent-runtime.md#memory-administration). UI owns target-label mapping, deduplication and tree rendering; canonical Tape tool-result names remain visible even when annotations are unavailable. `interactive/memory.rs` owns the Memory Review panel and retains its opaque process-owned context until the overlay closes. UI owns query/selection/confirmation and installs observations only after successful store effects; failed writes preserve projection without new notices. Opening a Rewind picker is observation, not navigation. Ordinary navigation retains live execution selection/resources and moves only the in-memory leaf; it writes no entry or cursor. Checkpoint/exit cannot persist that position: disk reopen selects the last appended entry. Continuation retains current model/thinking/Switch and loaded resources. Input/response entries establish the new branch without deleting the old one or fabricating configuration changes; responses record actual provider/model and reference the Switch snapshot used for execution. These snapshots describe history; local resume does not use them to select the next runtime. `session_tree` remains an extension notification; summary/label recording requires explicit operations. See [navigation and recovery](agent/design-agent-runtime.md#navigation-and-recovery).

Model/Switch catalog, seed, persistence and selection follow [application contracts](agent/design-agent-runtime.md#wire-surface-and-semantic-scope). UI retains the safe draft, labels/filtering/cycling and automatic/manual presentation. Current/default model inputs are UI-lifetime facts, not saved configuration or runtime acceptance. Failed reads preserve an existing picker/draft without creating overrides or falling back to attaching-client configuration. Policy-denied saves show a warning; I/O failures show an error, but neither gates subsequent selection. Ctrl+Up/Down cycles names from the safe startup-seeded draft.

**Runtime configuration changes do not consume editor input.** Switching presets or models and adjusting the thinking level preserve unsent text and cursor position, whether triggered by a shortcut or a picker and whether the change succeeds or fails. Submitting `/switch` or `/model` consumes the command text through the normal input submission path, not through runtime configuration.

`/model` opens the existing picker; `/model <query>` reuses the slash dropdown and fuzzy argument matching over complete picker choices. Completing the command to `/model ` shows no dropdown until the model query is nonempty. Tab inserts `provider/model`; Enter submits a selected candidate or an already completed value through the existing model-selection transaction. `/model update` remains reserved for catalog refresh. Completion snapshots refresh on catalog updates and accepted runtime/Session changes, without settings reads during typing.

Switch identity/configuration comes from persisted switch definitions and branch-local runtime entries. Mode-prompt override changes only the mode-specific prompt, never SDK base instructions or denied-tool guarantees. Descriptor/context-window validation precedes acceptance.

Catalog first-run bootstrap and local-first refresh are application resource policy; background updates do not block normal picker usage. Offline without a usable store fails directly. Sources, schema, versions, refresh periods and aliases belong to [models](../phi-sdk/src/models/) and [settings](../phi-interactive/src/config/settings.rs). Picker presentation and update-result handling belong to [ModelPicker](../phi-interactive/src/interactive/components/picker/model.rs); accepted runtime selection remains with the [controller](../phi-interactive/src/interactive/controller.rs) and application runtime.

### Context usage (`/context`)

`/context` is a read-only command for the local interactive Session and requires a selected model. Gateway does not expose the breakdown. The SDK estimates input from the selected branch projected for the active model, the system prompt, the rendered Skill index, and provider tool declarations. It uses the prepared system prompt when available; otherwise it estimates from the base prompt and Skill index without running hooks. The command makes no provider or MCP requests and does not publish MCP capabilities. Available direct or branch-loaded MCP declarations count as MCP tools; Codemode descriptions included in the prompt count toward the system prompt.

The `/context` headline sums the estimated input categories. The main footer uses [Transcript context usage](design-sdk.md#transcript-and-durable-effects), which can combine provider-observed usage with estimates for trailing messages, fall back to a content estimate, or remain unknown. Both use the accepted automatic compaction input limit when available; with compaction disabled they use the full model window. An unknown or zero limit produces no percentage. Category percentages and the grid use the full model window, showing the auto-compaction buffer and free space separately.

### Completion and search

Candidate discovery, ranking and default selection are separate UI decisions. None changes command resolution, navigation or execution authority.

- [Shared matching](../phi-interactive/src/interactive/components/completion.rs) provides case-insensitive fuzzy subsequence scoring: exact, contiguous and word-boundary matches score better; gaps and later positions cost more. Slash and argument completion, searchable pickers and `@` mentions reuse the scorer without sharing one ranking policy. The generic picker splits on whitespace and `/` and requires every token to match.
- Completion menus share a case-sensitive default highlight based on the insertion value: exact match, then first prefix match, then the first row. This leaves the ranked order unchanged and does not override manual navigation between refreshes.
- Resume and Rewind share the search interaction: `/` opens the input; `Esc` clears it and restores the list. Each supplies its own filter.

| Surface | Candidate and ranking policy |
| --- | --- |
| Slash commands | Preserve source priority. Within each source, search Skill names without `skill:` first and use the full name as a fallback. Insert the full command name. |
| Arguments and `/model` | Rank declared values and aliases, preferring exact and prefix matches. Model completion displays model and provider separately, inserts `provider/model`, and searches one query rather than using the picker’s token filter. |
| `@` files | Build the Session-scoped path inventory in a background worker and apply it only to the current active mention. Rank exact filename, name prefix, name substring and full-path substring before fuzzy fallback. Prefer directories within a literal match tier, then shallower and shorter paths. Complete at the cursor without changing following text; quote paths with spaces and parse them as one reference on submission. |
| Resume | Filter the existing current-project list (normally the 50 most recent) by case-insensitive literal tokens over the displayed title or preview and Session ID. Keep list order; do not search other projects or index full transcripts. |
| Rewind | Filter selectable tree rows by case-insensitive literal tokens over original text blocks and projected labels, including tool and Tape labels. Keep the active-branch-first tree order. Search keeps the preferred entry selected while visible; `Esc` restores the pre-search entry by ID. The picker shares text storage for its lifetime without retaining a Transcript snapshot. |

## Transactional transitions

The controller sends selection/navigation/reload intent to the owning workflow or scoped attachment and synchronously installs the accepted Session and declarations through a one-shot handoff, not a second resource store. Recovery uses the same path; on failure it preserves the existing view and stays pending. Declaration installation preserves editor/overlay state; Rewind restores the returned editor text. Persistence warnings do not undo acceptance. Preparation, branch resolution, commit and failure semantics belong to [runtime replacement](agent/design-agent-runtime.md#candidate-first-runtime-replacement) and [Session transitions](agent/design-agent-runtime.md#tui-transition-behavior), not UI runtime construction.

## Extensions and MCP application boundary

Attachment exposes serializable extension declarations and semantic requests. TUI compiles supported contexts/keys once per accepted generation; AgentSession validates source/capability/permission and executes effects with the matching active sandbox/extension resource. VM, Phi and runtime collaborators never cross the client boundary.

The same extension generation serves SDK execution hooks/tools and application boundaries. Prepared lifecycle callbacks enter the SDK's ordered Hook registry; application-only boundaries remain explicit `ExtensionRuntime` operations. Explicit lifecycle notifications use matching `AgentRuntimeResources::notify`, not direct extension emission. Memory uses ordinary typed hooks, not an application-specific injection runner.

Application-bound commands can submit complete prompts through the SDK's scoped extension capability, exposed to Lua as `ctx.agent.submit`. AgentSession validates the captured generation against replacement and submits to its own AgentInstance; clients receive ordinary command status and scoped execution events, never a prompt they must execute themselves. TUI projects committed extension input from TurnStarted/UserInputInjected. These interactive extension effects do not imply RPC command endpoints.

AgentSession binds the readers behind [Lua `ctx.session`](design-sdk.md#lua-session-access) to the matching generation. It supplies the Session name and storage paths alongside the canonical live entry count from AgentInstance. Command calls to `ctx.session.entries()` read history under the transition gate and reject closed Sessions or replaced generations. These are in-process extension capabilities, not client or RPC history APIs.

MCP UI owns drafts, dirty baselines, expansion, forms and notifications; subscriptions follow accepted runtime replacements. Direct/Deferred toggles treat configured Codemode tools as Deferred and leave Hidden tools unchanged, including bulk toggles. Re-enabling a Hidden tool sets its draft exposure to Deferred. Enabled reads, reconnects and selections use Session-scoped resources; runtime changes use candidate-first replacement. Elicitation decline/cancel is independent of MCP administration. Catalog-driven acceptance and save/reconnect semantics belong to [application MCP contracts](agent/design-agent-runtime.md#mcp-runtime-contracts); transport restrictions belong to [application security policy](agent/design-agent-runtime.md#configuration-write-access). See [extension projection](../phi-interactive/src/interactive/extensions.rs) and [MCP UI](../phi-interactive/src/interactive/components/panel/mcp.rs).

## TUI integration

Application uses `TuiRuntime<UiAction>` with explicit CodingFrame composition. `interactive/components/input.rs` selects surface/Picker contexts and resolves context names; `interactive/extensions.rs` uses that contract to compile extension bindings. Reusable widget/terminal mechanics follow the [TUI runtime contract](tui/design-tui.md#terminal-ui-runtime); business workflows remain application-owned.

[`components/status/mod.rs`](../phi-interactive/src/interactive/components/status/mod.rs) composes Checklist progress, Workflow status, interaction prompts and queued inputs into the CodingFrame status block. Historical notifications remain in the conversation projection. The main view supplies custom editor borders: run status (including retry and context recovery) on the top left and the Switch name inset on the bottom right. Read-only child views have no editor and show the same run status inline.

Permission and MCP prompts compose reusable Choice/editor/menu mechanics in one input-only Widget, rendered in CodingFrame status chrome using RenderContext geometry. Visible overlays take input priority; Confirm bindings precede local keys, while other global shortcuts are consumed. The application retains the pending request envelope and replies through its owning attachment/request ID; schema conversion, allowlist policy and browser effects stay outside the reusable library.

Startup Resume and resource configuration use the same runtime with mounted Widgets and an explicit root Frame; their event loops and effects remain application-owned. Idle polling does not repaint unchanged screens. Resume storage remains pre-Agent CLI policy; config toggles emit write intent and retain drafts on failure.

Design: [reusable TUI](tui/design-tui.md). Implementation: [UI](../phi-interactive/src/interactive/), [scoped access](../phi-interactive/src/runtime/attachment.rs), and [runtime regressions](../phi-interactive/src/runtime/tests/).
