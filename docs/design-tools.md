# Tool semantics and boundaries

Tool design separates four questions:

| Layer | Question |
| --- | --- |
| Registration | Which tool contracts exist in the runtime? |
| Availability | Which tools are usable in the current execution scope? |
| Exposure | How does the model discover and reach those capabilities? |
| Authorization | Is this specific invocation approved? |

Execution follows admission and authorization. These are responsibility layers, not a sequence of persistent tool states. Exposure projects capabilities for model access; final dispatch independently checks availability, entry-point eligibility and invocation authority.

This document defines the shared tool model. The runtime uses `Direct`, `Deferred`, `Codemode` and `Hidden` exposure. MCP configuration uses `exposure` and `toolExposure`. See [SDK tool registry](design-sdk.md#tool-registry), [permission and sandbox](design-sdk.md#permission-and-sandbox-model), and [Prompt and Agent tool settings](design-interactive.md#prompt-and-agent-tool-settings).

## Design principles

- **Existence is not authority.** Registration establishes a contract; it grants neither capability use nor invocation approval.
- **Capability boundaries precede presentation.** Availability constrains every supported call path. Changing how a model discovers a capability cannot enlarge that boundary.
- **Access is entry-point-specific.** Direct model calls and tool-to-tool calls have explicit target sets. They need not present or invoke identical sets.
- **Presentation is not admission.** A declaration or discovery result grants nothing. Execution rechecks current availability, exposure-based reachability and invocation authority. `Hidden` withdraws access; it must never be implemented as declaration omission alone.
- **Composition preserves authority.** Calling through another tool must not widen the caller's Agent/scope capabilities.
- **Conceptual layers do not require parallel machinery.** Reuse resolved contracts and governed execution; do not invent a catalog, policy object or persistent state for every distinction.

## Architecture

```text
Registered contracts / delegated owner contracts
    |
    v
Availability: current Agent / execution-scope capability boundary
    |
    +-- Direct model entry point
    |     +-- Exposure: provider declarations and guidance
    |     `-- Invocation: targets supported by the direct entry point
    |
    `-- Tool-to-tool entry point
          +-- Callable: targets supported by scoped nested invocation
          `-- Exposure: discovery/guidance through Codemode

Invocation through any supported entry point
    -> recheck applicable Availability and entry-point eligibility
    -> Authorization of the concrete operation
    -> execution with independent effect constraints
    -> required finalization and canonical result handling
```

These branches are architectural access paths, not disjoint sets. A capability may be reachable through multiple paths. Exposure and invocation are distinct projections of the same applicable capability boundary; Exposure is not an obligatory stage in dispatch.

**Callable** names the target set of an execution entry point, including tools callable from Codemode. It is an entry-point-specific capability projection, not a fifth layer, another registry, or a permission decision. Registered does not imply Callable, and Callable does not imply approved. Omission from direct declarations does not prohibit a capability supported by an indirect entry point.

The SDK resolves Agent contracts through one ToolRegistry, including captured MCP tools. Cold deferred discovery adds validated contracts to a scoped registry. Phi Agent selection does not replace MCP target governance.

### Ownership and extension boundary

AgentInstance owns execution and the canonical live Transcript. The registry owns resolved Agent tool contracts; delegated owners retain their capability contracts. PermissionRuntime evaluates invocation permission. Entry-point adapters own declarations, discovery and input conversion, not independent execution authority.

Tool-to-tool invocation belongs within SDK-owned execution. Codemode receives a scoped host, not independent Registry/ToolSet authority. Nested calls inherit the caller's Agent identity, turn scope, permission constraints and cancellation/lifetime boundary. Discovery and dispatch use the same eligibility rules, with live admission rechecked for each invocation. This does not expose a general nested-call API to portable Rust tools or extensions.

### Tool display

A tool's schema defines accepted arguments. A `ToolDisplayFormatter` independently maps a tool name and invocation arguments to optional display content, such as a title, input summary, suffix, or result prefix. `ToolDisplayRegistry` is distinct from `ToolRegistry`: it does not select arguments, change calls or results, or grant execution authority.

The runtime registry resolves optional live display values. It returns the first `Some(ToolDisplay)` as-is, skips `None`, and logs errors before trying the next formatter. The extension formatter tries Lua before built-in extension rules. Interactive receives the value, not the registry or its callbacks.

Historical display does not consult the runtime registry or run Lua. The application derives default presentation from the recorded invocation and result. See [Interactive tool display projection](design-interactive.md#tool-display-projection).

## 1. Registration: the capability catalog

Registration establishes the runtime's tool contracts: name, schema, implementation, source, owner, governance, prompt and scheduling metadata, authorization adapter, and durable-finalization metadata. A declared `terminate_on_success` hint affects only the agent loop after successful execution; it neither authorizes a call nor suppresses its ToolResult.

`ToolCatalogBuilder` validates declarations and resolves collisions into one `ToolRegistry`. Explicit overrides replace the whole contract; cross-extension collisions fail. The registry owns Phi's private ToolSet in `tools/catalog.rs`, backed by Rig dynamic tools, and is the source for definitions, guidance, availability and dispatch, not one of several parallel catalogs.

Rust callers author context-free JSON callbacks through `PortableDynamicTool` and register them with `ToolDeclaration::dynamic`. Rig's mutable `ToolContext` and Phi runtime collaborators remain private.

- **Registered** means a contract exists in the resolved catalog.
- **Registration lookup** answers only whether that contract exists.
- Registration grants neither availability nor invocation permission. A withdrawn tool may retain its contract for management and runtime replacement without appearing in Agent discovery.

Rust and extension authoring enter through supported declaration/registration APIs. Clients receive supported descriptions and observations, not mutable registry or ToolSet access.

## 2. Availability: the execution scope

Availability resolves the tools usable in the current execution scope from the catalog and applicable policies:

```text
registered catalog
  + global tool switch
  + runtime selection and exclusion
  + Agent selection and exclusion
  + execution mode restrictions
  + outer-turn removals
  + owner authority
  + shared exposure withdrawal (`Hidden`)
  -> available tools
```

| Term | Meaning |
| --- | --- |
| Selected | Input policy selecting tools |
| Excluded | Input policy explicitly removing tools |
| Available | Resolved result: usable in this execution scope |
| Unavailable | Resolved result: not usable in this execution scope |

Exclusion is one cause of unavailability, not a separate peer state. A tool may remain registered while unavailable. Availability does not guarantee authorization of any input.

Internal availability predicates should use `is_available`, not `is_allowed`. A registration-existence predicate, if needed, must remain distinct. Selection and exclusion names belong here; Allow/Ask/Deny belong to permission decisions.

Policy boundaries:

- `no_tools` disables tools across owners.
- The resolved `RuntimeConfig.default_tools` ([`defaultTools` in settings](design-interactive.md#settings-ownership)) is the availability fallback for `Read`, `Bash`, `Edit`, `Write`, `Grep`, `Glob`, `ToolSearch`, `Agent`, and `Task`. Without configuration, it selects only `Read`, `Bash`, `Edit`, and `Write`. It matches exact registered names and does not change registration or exposure. Same-name overrides retain this selection constraint. An explicit runtime allowlist supersedes the fallback across owners. An explicit Agent allowlist supersedes it only for Phi-governed tools. Both must match where both apply; exclusions, mode, and owner constraints still apply. Unselected tools cannot be declared, discovered, or called.
- Runtime selection and exclusion (`RuntimeConfig.selected_tools` and `excluded_tools`) match exact names or `*` patterns across Phi-governed and delegated tools. Exclusion wins. A tool must also satisfy owner authority, exposure and invocation permission at their respective boundaries. See [CLI filters](design-interactive.md#cli-input-filters-and-diagnostics).
- Plan removes canonical Write/Edit from availability; it is not general filesystem isolation.
- Agent selection/exclusion narrows Phi-governed tools, not delegated MCP tools.
- Outer-turn removals apply until their execution scope retires.
- Delegated tools also require their owner's availability decision.
- MCP targets with `Hidden` exposure are withdrawn from every Agent entry point.
- Manual calls and extension overrides cannot restore unavailable tools.

Agent and Prompt configuration keeps its established fields. Boundary parsing translates those fields into internal availability intent without granting permission. MCP exposure is resolved through the shared tool contract.

## 3. Exposure: model access

Exposure describes supported access paths. Declaration is the concrete schema sent to the model; discovery obtains descriptions through an indirect entry point.

| Exposure | Direct declaration and prompt guidance | Indirect discovery and calls |
| --- | --- | --- |
| `Direct` | Included when available | Supported when available and eligible for that entry point |
| `Deferred` | Omitted from direct declarations until loaded by ToolSearch; Codemode may advertise the namespace, not individual tools | Supported when available and eligible for that entry point |
| `Codemode` | Eligible for inline declarations in the Codemode prompt; omitted from direct declarations until loaded by ToolSearch | Script-callable when eligible; ToolSearch can load it only if its input schema can be declared to the provider |
| `Hidden` | Omitted | Omitted and rejected, even when the caller knows the name |

Ordinary tools default to `Direct`. `Deferred` does not mean disabled or permission-approved. `ToolSearch` searches `Deferred` and `Codemode` tools whose input schemas can be declared to the provider. It loads matches for direct calls from the next model request without changing their exposure. Branch-local Transcript events record loaded names and the originating server namespace for MCP tools. Loads survive compaction and restore from the selected branch; availability and permission still apply. Codemode discovery does not load direct declarations.

Tool discovery ranks positive lexical matches by exact tool name (full name or `__` suffix), distinct query-term coverage, then field-weighted BM25. Name matches weigh more than description and parameter text; the namespace name weighs less. `limit` caps the results rather than setting a relevance threshold. ToolSearch loads every returned match; Codemode uses the same ranking without loading direct declarations.

`Hidden` means withdrawn, not merely visually hidden. Its effective projection is unavailable to Agent execution. It may retain an internal registration or MCP metadata for administration; those facts cannot make it discoverable or callable. Do not maintain a second mutable disabled state alongside the resolved policy.

These values are not a state machine. Keep the distinctions explicit:

- **Registered**: a contract exists.
- **Available**: current capability constraints permit use.
- **Declared**: the current provider request contains its schema.
- **Discoverable**: a supported indirect entry point can describe it.
- **Callable**: a particular entry point can invoke it.
- **Approved**: permission evaluation permits the concrete invocation.

An available deferred tool may be called indirectly, or directly after ToolSearch loading. An available direct tool need not be Codemode-callable: recursion, Tape mutation and durable-finalization restrictions still apply. An unavailable tool is neither discoverable nor callable regardless of exposure. Neither direct declaration nor indirect discovery grants permission.

### Unified MCP policy

MCP tools use the same resolved exposure metadata as other tools. MCP owns server identity, transport, metadata and target availability; it must not own a parallel direct/deferred access model. Build registration, provider declarations, prompt guidance, ToolSearch and Codemode discovery from the captured contract and shared policy.

MCP accepts `direct`, `deferred`, `codemode` and `hidden` in configuration:

```json
{
  "settings": { "exposure": "deferred" },
  "mcpServers": {
    "example": {
      "command": "example-mcp",
      "exposure": "deferred",
      "toolExposure": { "search": "direct", "delete": "hidden" }
    }
  }
}
```

`exposure` is a default for that server's tools, not server activation or connection status. `toolExposure` overrides individual tools by exact original server-tool name, not formatted Agent alias. Wildcards are unsupported; loading does not change exposure configuration.

Resolution precedence is server `toolExposure[name]`, server `exposure`, global `settings.toolExposure[name]`, then global `settings.exposure`. The global MCP configuration defaults to `codemode`, which resolves to `Deferred` at runtime. Ordinary non-MCP tools default to `Direct`. A hidden default may expose a whitelist through per-tool overrides. Once resolved, `Hidden` cannot be bypassed by an invocation path or permission answer.

At registration, MCP normalizes configured `codemode` to `Deferred`. A configured `direct` tool whose input schema cannot be declared to the provider falls back to runtime `Codemode`: scripts can still discover and call it, but ToolSearch cannot load it as a direct tool. Management views retain the configured exposure.

Resolve once for each captured tool contract. There are no separate direct/disabled lists, catalog modes, or Codemode-dependent exposure policies. Configuration changes prepare a replacement contract rather than mutating a second runtime switch.

Required effects:

- A direct MCP tool is declared like any other available direct tool. It also remains reachable through eligible indirect entry points.
- A deferred MCP tool is initially absent from direct declarations and direct-tool guidance. ToolSearch can load it for direct calls; Codemode can advertise its namespace and independently discover and call it.
- A hidden MCP tool is absent from provider declarations, prompt tool lists/guidelines, Codemode's inline catalog, `ALL_TOOLS`, search and descriptions. Direct and nested calls reject it before effects, including calls through aliases or remembered names.
- `Hidden` is capability withdrawal, not a permission `Deny` rule. Approval, Yolo, hooks, discovery and loading cannot restore it.
- Management views may show disabled tools as disabled. They are not Agent-facing discovery.
- Codemode enablement does not change MCP exposure, ToolSearch loading or permission. Never silently promote deferred tools or auto-enable Codemode.
- Agent selection governs Phi-owned tools, including ToolSearch; MCP target policy remains owner-governed. Removing ToolSearch does not disable MCP, withdraw loaded declarations or grant target authority.

There is no `MCP` model tool. Agent and Prompt tool settings reject `MCP`/`mcp` names and individual MCP tool identities. Registry dispatch rechecks current owner availability; a captured or loaded declaration is not permanent authority.

Accepted contracts change through validated runtime-generation replacement, including deferred-only changes. A failed candidate preserves the active generation. Request-local discovery can add validated contracts without mutating accepted declarations. Connection status, metadata freshness and exposure remain distinct.

### MCP connection policy

`Deferred` has the same access meaning for ordinary and MCP tools. Only MCP has a connection lifecycle; exposure itself is not connection state.

- With the default `lazy` lifecycle, startup discovers tools only for servers with Direct exposure and no usable tool metadata. An active metadata snapshot or reusable cached tools list suffices; cached resources and prompts are not required. `eager` and `keep-alive` can connect regardless of exposure. The pool schedules Direct discovery ahead of lifecycle-only work, with up to 10 concurrent startup connections.
- The first model request that prepares MCP tool declarations starts a ten-second wait budget for Direct startup work. The deadline belongs to the pool and carries across runtime replacements that reuse it. Timeout does not cancel discovery; subsequent requests can include completed contracts without renewing the budget.
- Without a `namespace`, ToolSearch searches available metadata from active connections or reusable local cache without connecting. Scoped discovery selects the exact eligible server name or a unique Codemode identifier. It reuses available metadata; when missing, it uses the per-server connection lock rather than waiting for a slot in the background startup queue.
- Request preparation, including after Session resume, uses available metadata to restore missing loaded contracts. If a contract is still missing and its load records a server namespace, restoration can discover it within that namespace. Loads without a namespace never trigger cold discovery.
- Codemode starts with existing declarations and reusable metadata, without waiting for cold MCP servers. Unscoped lookup reads available metadata; explicit namespace lookup and calls or lookups with an unambiguous configured tool prefix can discover only their target. For a cold unprefixed tool, discover its namespace first. Discovery does not load provider declarations; actual invocation still connects as needed.
- Direct discovery and ToolSearch loads project into a request-local registry that inherits availability, permission and outer-turn ToolSet identity. Provider declarations, prompt guidance and dispatch use that projection; accepted runtime-generation contracts remain immutable.

### Reference: pi

[Pi v1.10.0 tool exposure](https://github.com/earendil-works/pi/blob/v1.10.0/packages/coding-agent/docs/extensions.md#tool-exposure) and [v1.10.0 MCP exposure](https://github.com/earendil-works/pi/blob/v1.10.0/packages/coding-agent/docs/mcp.md#control-tool-exposure) separate registered, active and callable tools, and share exposure between ordinary and MCP tools. Its `hidden` value is unreachable, not hidden-but-callable.

Phi adopts shared exposure and withdrawal semantics, not pi's complete enum or active-set machinery. Phi's `Deferred` supports ToolSearch loading and independent Codemode discovery. Unlike [pi v1.10.0 `tool_search`](https://github.com/earendil-works/pi/blob/v1.10.0/packages/coding-agent/src/extensions/tool-search/tool.ts), Phi's unscoped ToolSearch does not wait for MCP startup.

## 4. Authorization: the invocation

Authorization evaluates a concrete operation and its evidence, not merely the existence of a tool name. Tool contracts declare where semantic authorization occurs: generic invocation, resolved path, command evidence, MCP operation, Agent operation, or specialized Memory/Tape operation.

Distinct boundaries remain distinct:

- **Permission** resolves user rules and scoped approval interactions.
- **Owner/capability authority** constrains supported capabilities.
- **Sandbox and protected roots** independently constrain effects.

Permission approval cannot expand availability or bypass capability, sandbox or protected-root checks. Yolo bypasses user permission rules only.

| Term | Meaning |
| --- | --- |
| Allow / Ask / Deny | Permission decisions |
| Preapproval | Invocation approval intent carried by an outer-turn submission |
| Grant | Confirmed, applied authorization, such as a Session AllowAlways grant |

Preapproval parsing activates nothing. Execution activates the intent in its outer-turn scope; permission evaluation uses it only to resolve Ask. It cannot override explicit or fallback Deny, restore removed tools, create registrations, persist Session grants, or authorize child execution. Completion, failure and cancellation retire the scope.

Input transformations retain normal authorization and sandbox enforcement. Bash authorization evaluates original and transformed command evidence using the stricter result.

## Internal and external contracts

| Layer | Internal terminology | External contract |
| --- | --- | --- |
| Registration | Registration, catalog | Supported tool declarations and registration APIs |
| Availability | Selection, exclusion, availability | Established Agent/global tool configuration |
| Exposure | Exposure, declaration, discovery | Provider schemas and supported indirect entry points |
| Authorization | Preapproval, grant, permission decision | Established Prompt YAML, permission settings and approval interactions |
| Execution | Dispatch, execution, finalization | Results and events |

External field names need not match internal names. Convert at the boundary rather than carrying ambiguous configuration vocabulary through every layer.

In particular, Prompt `allowed-tools` remains the established external field for outer-turn preapproval; it does not select tools. Prompt `disallowed-tools` remains whole-tool removal. Agent `tools` and `disabled-tools` remain availability settings. Their grammar is shared, but their effects are not.

Implementation naming distinguishes availability from permission and preapproval from confirmed grants. Registry and owner-authority predicates use `is_available`; the owner's dispatch-time capability check uses `ensure_available`, not invocation authorization. Provider declarations use `provider_declarations`; ToolSearch and Codemode use `discovery_registry`, while shared capability filtering uses availability names. Permission checker adapters use `check_*_with_preapprovals` and match both Session grants and turn preapprovals through `has_matching_approval`.

`TurnToolPolicy.allowances` and `ToolRules::into_allowances()` retain their established SDK names for preapproval intent. These names express preapproval, not a separate authorization concept. Terminology changes must not silently alter serialized fields, public SDK contracts or behavior.

## Edit batches and diffs

`Edit` validates a batch against the original file before writing. Every `old_text` must match exactly once, and the matched ranges must not overlap. Replacements preserve the target line ending. The SDK emits a unified patch and structured changes with file-relative line numbers.

Pi v1.6.0 references: [`edit.ts`](https://github.com/earendil-works/pi/blob/v1.6.0/packages/coding-agent/src/core/tools/edit.ts) for the batch input, and [`edit-diff.ts`](https://github.com/earendil-works/pi/blob/v1.6.0/packages/coding-agent/src/core/tools/edit-diff.ts) for matching against the original, preserving line endings, and limiting diff work to windows around replacements. Phi uses exact matching only, not Pi's fuzzy fallback.

## File tool output

`Write` requires write authorization. It creates or overwrites the file with the supplied content without reading the old file or generating a diff. `Edit` supplies a permission diff preview and a structured result diff. Success receipts use the supplied path: `Wrote to <path>` and `Replaced N block(s) in <path>.` The result diff is separate from the receipt. See [tool display projection](design-interactive.md#tool-display-projection) for the separate Write preview policy.

`Read`, `Grep`, `Glob`, `Edit`, and `Write` publish actionable execution errors as failed tool results. The model, Transcript, and UI receive the same diagnostic, capped at 4 KiB. Other tools retain their own error presentation policy; arbitrary internal errors are not unwrapped globally.

- `Read` returns numbered text without a file header, and `[File is empty.]` for empty files. It scans UTF-8 text in chunks, keeping only the current page while counting lines through EOF. There is no text input size cap. Pages contain at most 2,000 lines or 50 KiB of raw text, excluding line numbers and notices. `offset` is 1-based. Read never splits a line: if the first requested line exceeds the byte budget, it reports the omission, suggests a Bash preview limited to 50 KiB, and gives the following line's offset when one exists.
- `Grep` returns result rows without a count or backend header. It applies the same 50 KiB result-body budget to ripgrep and the built-in backend, in addition to `head_limit`. `head_limit: 0` removes only the row limit. A first row that exceeds the byte budget is clipped at a UTF-8 boundary and marked. A continuation `offset` advances by the number of rows returned, including a clipped row.
- `Glob` returns at most 100 paths or 50 KiB of path text, with no offset. The 100-path cap follows Claude Code's documented Glob behavior; narrow the search when truncated.

Pi v1.6.0 references:

- [`read.ts`](https://github.com/earendil-works/pi/blob/v1.6.0/packages/coding-agent/src/core/tools/read.ts): scan text in chunks and retain only page content. Phi also provides the next line's offset when the first requested line is too large.
- [`grep.ts`](https://github.com/earendil-works/pi/blob/v1.6.0/packages/coding-agent/src/core/tools/grep.ts) and [`truncate.ts`](https://github.com/earendil-works/pi/blob/v1.6.0/packages/coding-agent/src/core/tools/truncate.ts): document and enforce a 50 KiB body budget. Phi keeps its own output modes and offset pagination.
- [`find.ts`](https://github.com/earendil-works/pi/blob/v1.6.0/packages/coding-agent/src/core/tools/find.ts): return paths relative to the search root and cap output by both result count and bytes. Pi defaults to 1,000 results; Phi retains Claude Code's 100-path cap.

## Read images

`Read` prepares images only after resolved-path authorization. The 10 MiB source-file cap and decode limits apply whether or not auto-resize is enabled. The accepted model's `inputLimits.images.resize` overrides SDK defaults per field; `maxBytes` limits the Base64 payload, not the source file. If preparation fails, `Read` returns a tool error rather than a successful text result.

Successful results retain the prepared image and any coordinate mapping to the original. Provider history policy projects that result for the target model without reprocessing the canonical image. Direct prompt attachments and terminal previews have separate policies.

Image preparation follows Pi v1.6.0's [`processImage`](https://github.com/earendil-works/pi/blob/v1.6.0/packages/coding-agent/src/utils/image-process.ts) for normalization before optional resizing and [`resizeImageInProcess`](https://github.com/earendil-works/pi/blob/v1.6.0/packages/coding-agent/src/utils/image-resize-core.ts) for its resize defaults, strict Base64 budget, and PNG/JPEG fallback before further shrinking. Phi uses Rust's `image` crate and reports preparation failures as tool errors.

## Tool composition

Codemode uses the ordinary governed tool pipeline for validation, hooks, permission and scheduling. It cannot call itself or ToolSearch, mutate Tape anchors, or invoke tools requiring durable finalization. These eligibility restrictions apply to discovery as well as dispatch and do not remove direct access to those tools.

Nested calls carry parent-call identity and separate audit records; raw nested results do not become provider ToolResults. Only the parent script's output enters provider tool history. Cancellation stops unfinished calls but cannot undo applied effects. Successful store writes follow the current Transcript branch.

### Discovery and prompt

`api(...)` is the preferred script lookup. In one call it accepts tool names, namespace names, qualified names such as `github.get_me`, and `{ query, namespace?, limit? }` or `{ namespace }`. It returns TypeScript-style signatures with input and result types, or a tool-name index for large namespaces. Signatures show the identifiers to use in `tools`. The legacy `describeTool`, `describeNamespace` and `searchTools` helpers remain supported. `ALL_TOOLS` is a startup snapshot; lookup can see declarations that become available later. See [MCP connection policy](#mcp-connection-policy) for when lookup can connect.

The Codemode declaration follows Pi's wording, with JavaScript supplied in the JSON `code` field. The request-level `<codemode>` section follows Pi's normal mode: list eligible namespaces, omit individual `Deferred` tools, and do not repeat `Direct` tools. Connecting MCP namespaces with no available script-tool metadata get a connecting note. Use `api(...)` to discover tools that are not shown, including those without a namespace. Script-callable provider declarations with structured result schemas get a return-value hint when Codemode is declared; plain text tools do not.

`inlineBudget` limits the estimated tokens spent on full declarations for tools with **runtime `Codemode` exposure**. It defaults to `0`, which disables full inlining without changing discovery or calls. An eligible tool that does not fit is represented by its namespace, or by its name if ungrouped. These listings do not count against the budget. Increasing the budget does not inline `Deferred` tools, including MCP tools configured as `codemode`.

Each declaration costs its rendered title, description and TypeScript signature length in UTF-16 code units, divided by four and rounded up. Each round takes the cheapest remaining declaration per group, starting with ungrouped tools, then namespaces in name order. A group drops out when its next declaration does not fit; other groups continue.

### Upstream implementation references

- [Pi v1.10.0 API discovery and prompt rendering](https://github.com/earendil-works/pi/blob/v1.10.0/packages/codemode/src/discovery.ts) and [Codemode tool projection](https://github.com/earendil-works/pi/blob/v1.10.0/packages/coding-agent/src/extensions/codemode/tool.ts) inform the unified lookup, namespace index, separate prompt section, and structured-result hints. Phi keeps its own tool names, exposure values and request registry.
- [Pi v1.10.0 pending calls and lookups](https://github.com/earendil-works/pi/blob/v1.10.0/packages/coding-agent/src/extensions/codemode/execute.ts) and [MCP namespace readiness](https://github.com/earendil-works/pi/blob/v1.10.0/packages/coding-agent/src/extensions/mcp/index.ts) inform the decision to wait at the call or lookup, not before a script starts. Phi uses cached declarations and the MCP manager's per-server connection path rather than an extension-facing `registerPendingNamespace()` API. The sandbox receives a host dispatch fallback; it does not know about MCP.

A general extension-facing nested-call API, Pi's `model-only` exposure and Codemode `only` mode, and wildcard exposure configuration remain outside scope.

## Execution admission

```text
invocation and transformed input
  -> current registry availability
  -> delegated owner authority, where applicable
  -> exposure reachability and entry-point eligibility
  -> semantic permission authorization
  -> execution with independent effect constraints
  -> durable finalization, where applicable
  -> result and history
```

Different tools enforce semantic permission and effect constraints at their declared adapters; this flow does not require moving every check into registry dispatch. After finalization, the loop ends automatic continuation only if every result in a nonempty tool batch succeeded and has the termination hint. A tool error, an unmarked sibling or accepted Steer preserves the relevant model continuation. The result remains in canonical history; later asynchronous feedback uses its own admission path. See [agent-loop scheduling](design-harnes.md#turn-and-agent-loop-model).

The core invariants are:

- Registered does not imply available.
- Available does not imply permission-approved.
- Declaration omission does not imply unavailability for deferred capabilities.
- `Hidden` withdraws all Agent access; it is not declaration omission alone.
- Exclusion cannot be undone by preapproval or a permission grant.
- Discovery and alternate call entry points cannot bypass invocation governance.

## MCP refactor acceptance

Verify the business boundary across ToolSearch loading, direct model calls and Codemode:

- Exposure retains global inheritance and server default/per-tool overrides; unsupported configuration fields fail validation.
- Disabled targets never appear in Agent-facing projections or execute, including when also selected as direct.
- Deferred targets remain indirectly discoverable and callable; ToolSearch loading declares them on the next request. Cold deferred-only servers do not preconnect under `lazy`; discovery and calls connect as needed.
- Codemode startup, unscoped searches and restoration of loads without a namespace do not initiate cold discovery. Scoped lookup, late dispatch and replay only initiate discovery for their target; unrelated slow connections do not gate script startup or scoped discovery.
- `no_tools`, owner availability, transport restrictions and invocation permissions hold on every path.
- Codemode enabled/disabled, ToolSearch selected/removed, replacement failure and resumed history do not bypass these rules.
- Property tests vary exposure and availability: hiding or excluding a target can only remove reachability; loading cannot expand availability or grant permission.
