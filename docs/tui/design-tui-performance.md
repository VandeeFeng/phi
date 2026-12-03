# TUI Performance Design

## Scope and intent

Phi's performance design covers input, streaming, projection/layout, frame composition, terminal IO and persistence. Long history is one workload, not the sole concern.

The ownership split remains unchanged: SDK owns canonical execution/history; application owns projection and Session persistence; `phi-tui` owns app-neutral layout/scheduling/painting. See [global architecture](../design.md), [TUI design](design-tui.md), and [application design](../design-interactive.md).

The goal is bounded derived state and responsive changed-state work, not bounded canonical history or a whole-process memory guarantee. Implementation optimizations must not change execution, history, Unicode, image, lifecycle or candidate-first replacement semantics.

## Performance model

| Cost | Required focus |
| --- | --- |
| Input-to-paint latency | Priority scheduling and coalescing |
| Per-frame CPU | Changed-block projection, parsing and layout |
| Retained/transient memory | Early byte bounds and shared immutable content |
| Terminal write volume | Differential output and buffered writes |
| Persistence latency | Journal append and explicit checkpoint boundaries |

These costs are independent: reducing terminal output does not fix full-history parsing; limiting display retention does not fix repeated streaming copies.

Limits apply **before** expensive derived state is materialized. Projecting/parsing/wrapping the whole transcript and truncating only in Renderer is not an acceptable bounding strategy.

```text
Canonical content -> bounded projection/layout -> shared retained chunks
  -> bounded paint tail + chrome -> differential terminal output
```

Steady-state work should track changed blocks and bounded visible state. Restoration, reflow, parser-sensitive changes, candidate preparation and forced replacement are explicit larger-work boundaries—not evidence that every operation is constant-time.

## Goals and non-goals

- Keep editing/focus/overlays responsive during streaming through priority scheduling and coalescing.
- Avoid full Transcript or accumulated-response copies per delta/frame.
- Bound retained projection, layout caches, materialized rows, image resources and renderer differential state.
- Preserve native scrollback for the primary screen and bound fullscreen chat and Transcript Viewer by retained display history.
- Append normal Session growth without reconstructing the entire file.
- Preserve deterministic presentation and canonical content even when display history is evicted.

Neither screen materializes unbounded canonical history. Non-TUI persistence/export can still access full canonical history.

## Ownership model

### Canonical content

AgentInstance is the sole mutable Transcript owner. Large committed payloads use shared immutable storage; canonical identity is entry ID/content index, not pointer/allocation identity. Live text has one mutable buffer per projected stream route; committed shared handles do not create another mutable history owner.

Application checkpointing reads canonical history. Full Session/Transcript representations are permitted at explicit boundaries such as recovery, checkpoint/save evidence, load, branch/candidate construction and shutdown. These copies must not become continuously synchronized per-event UI state. This is a performance boundary, not a claim that current checkpoint reads are zero-copy.

See [Transcript/shared content](../../phi-sdk/src/transcript/types.rs), [application checkpoints](../../phi-interactive/src/runtime/session/lifecycle.rs), and [AgentSession snapshots/writes](../../phi-interactive/src/runtime/session/binding.rs).

### UI projection and display views

Display ownership follows [application projection](../design-interactive.md#uistate-projection) and the [TrackedBlock contract](design-tui.md#display-transcript). When canonical resolution is needed they address entry/content coordinates; immediate display may hold a shared payload handle. Ephemeral content covers live partials/notifications not yet canonical.

Indexed block/tool lookup avoids scanning old blocks for every delta. The application supplies semantic display views without cloning complete groups each frame; `phi-tui` does not resolve SDK identity.

After successful primary paint acknowledges the retained boundary, application retires complete unpinned groups and rebuilds lookup indexes. Retirement must not split groups or lose live routes. Pinned routing state outside the display range does not extend fullscreen browsing or classic disclosure. Compaction/rebuild removes unreachable projection/cache identities.

Implementation: [UI state](../../phi-interactive/src/interactive/state.rs), [blocks](../../phi-interactive/src/interactive/components/conversation/blocks.rs), [render composition](../../phi-interactive/src/interactive/render.rs), and [display transcript](../../phi-tui/src/widgets/transcript.rs).

## Default transcript model: bounded history buffer

HistoryBudget independently bounds estimated terminal footprint, resident display storage and image storage; layout caches have their own budget. Default policy uses a pinned Ghostty v1.3.0 reference with headroom, not a query of the user's terminal or a percentage of process RSS. Exact constants/accounting are in [history.rs](../../phi-tui/src/render/history.rs).

The estimate includes cells/rows, styles, multi-codepoint graphemes and allocation allowances; text or ANSI length alone is insufficient. Images reserve terminal rows and charge decoded/encoded storage separately. It is conservative policy, not Ghostty allocator ABI or a guarantee against terminal bugs. [Ghostty's PageList incident](https://mitchellh.com/writing/ghostty-memory-leak-fix) motivates headroom; external calibration is separate validation.

Select complete blocks newest-first. For collapsible blocks, each budget dimension uses the larger of the expanded and collapsed footprints. Retained boundaries follow display order and block identity, never numeric ID ordering; reinserted notifications and nested blocks can have older IDs than preceding blocks. Disclosure can hide or reveal nested rows but cannot refill evicted history. Growth/reflow can advance the boundary; oversized sources are guarded before layout and blocks that do not fit stay outside the retained window.

Batch eviction leaves headroom to amortize replacement. Retained lines are immutable shared chunks; unchanged chunks/measurements survive separate layout-cache eviction. Normal frames flatten only a bounded paint tail. Canonical history is unaffected by display eviction.

Classic Ctrl+O changes disclosure inside the retained range. Fullscreen applies per-viewport click overrides without changing the source blocks.

## Primary scrollback and fullscreen

The primary screen uses native scrollback. Phi replaces its retained range without knowing which native scrollback row the user is viewing. A smaller terminal scrollback can retain fewer rows than the application's display budget. Replacement removes evicted rows from native scrollback.

[Fullscreen](../design-interactive.md#transcript-viewer) forks the selected conversation's primary retained layout, sharing immutable row chunks but not its paint-tail cache. Chat and Transcript Viewer have separate scroll and disclosure state over one fullscreen layout. The active view's disclosure overrides affect only that layout. Fullscreen paint does not advance primary retention or write to primary scrollback.

Row-window lookup uses cumulative chunk ends to find the starting chunk without scanning the retained prefix. Unchanged layout requests reuse the retained layout; painting copies only visible rows and applies selection styling to those copies. An isolated chat scroll or drag update may reuse chrome when the conversation, geometry and render revision still match. Other pending or intervening render requests require a fresh chrome build. Explicit transcript export materializes expanded retained rows separately.

## Bounded transcript materialization

The three history ranges have different purposes and limits:

| Range | Purpose | Limit |
| --- | --- | --- |
| Canonical Transcript | Execution/history truth and persistence | Not capped by UI retention |
| Retained display history | Primary scrollback, fullscreen layout, and disclosure scope | Byte budget covering expanded and collapsed footprints |
| Paint slice | Flattened primary paint tail or fullscreen visible rows | Primary row budget or fullscreen viewport height; not history capacity |

Render intent carries width, row budget, revisions and expansion policy. Output carries tail lines, shared history and footprint/boundary facts. Screen-height overscan cannot define the retained display range.

Changed blocks are measured under source/row guards; unchanged blocks reuse reservations and chunks. Each frame flattens only its paint slice. Defensive Renderer row limits do not discard the retained shared prefix on resize/recovery.

Concrete request/result fields and limits: [TranscriptTail](../../phi-tui/src/widgets/transcript/tail.rs), [application paint-tail policy](../../phi-interactive/src/interactive/render.rs), and [Renderer](../../phi-tui/src/render/renderer.rs).

## Block revisions and cache invalidation

Mutation clocks follow the [TrackedBlock contract](design-tui.md#display-transcript). Role and group-flow inputs belong to the borrowed display view and are included in retained/layout keys, so their changes cannot reuse incompatible rows. Expansion is a separate cache input: toggling it invalidates composition without pretending source text changed. Content epoch distinguishes changed-source replacement from append-only growth so incremental Markdown cannot reuse an unrelated prefix. Exact Text-to-Text byte equality preserves both block clocks while adopting incoming storage; live-to-committed handoff can therefore reuse existing retained chunks. Equal length or allocation identity alone is not sufficient. Changed final display text, including transformed output, still resets layout. Applications still advance collection-wide projection revision when display content/order/presentation changes.

Keys cover identity/revision, width, theme and presentation; incremental parsing uses source epoch rather than unrelated status changes. Width invalidates wrapping, theme invalidates styling, and session/branch/compaction changes retire unreachable IDs. A live delta should invalidate its active block, not unchanged history.

Cache eviction accounts estimated bytes including metadata/empty layouts, not entry count. Cached tails may serve smaller requests; larger requests rematerialize safely. Exact key structures/accounting belong to [display transcript caches](../../phi-tui/src/widgets/transcript/tail.rs).

## Markdown pipeline

`pulldown-cmark` owns syntax. Phi owns configured extensions, event-to-line presentation, Unicode wrapping and row-bounded incremental layout—not another AST or handwritten block grammar.

Append-grown Markdown reuses parser-confirmed stable top-level sections and reparses the mutable trailing section. Unclosed constructs and reference-sensitive content cannot be assumed stable; later reference definitions may require resetting earlier layout. Inline links do not automatically imply the same reset.

Paragraph and table-cell styling use a forward-only `StyledRuns` cursor over monotonically increasing wrapped byte ranges, avoiding a full run scan per row while preserving Unicode, style and link metadata.

Wrapping separates words before forced splitting. Words fitting the row bypass grapheme splitting; overwide words retain grapheme-safe breaks. Sources without ESC use `unicode-linebreak` directly with textwrap-compatible hyphen suppression, trailing-space and final-boundary rules; ANSI-bearing sources retain textwrap's separator. Width/truncation shortcuts preserve the existing semantics: ASCII width excludes carriage-return inputs, and byte length can prove truncation unnecessary; other cases retain Unicode width/grapheme traversal.

Stability comes from the same options/event stream/source offsets used for rendering. Width/theme/source changes reset incompatible checkpoints. If stability cannot be proven, retain mutable source or fall back safely. Derived state leaves with its block; it is not history truth. See [Markdown renderer/parser integration](../../phi-tui/src/render/markdown.rs).

## Frame and line ownership

Bounded materialization flows forward through CodingFrame, TuiRuntime composition and Renderer preprocessing. TranscriptTail supplies width-fitted rows, including cache hits and narrow widths; CodingFrame fits only chrome, not unchanged historical text. Normalization belongs before insertion into the existing layout cache, not in an additional per-frame cache or fitting pass. Consume/borrow owned sections instead of cloning entire line vectors at every layer. Image expansion is limited to admitted frame/image footprint.

Avoid duplicate complete text plus segmented text representations where possible; sharing/fingerprints are optimizations, not canonical identity. Equality remains collision-safe and Unicode/style/link metadata remains intact. See [lines](../../phi-tui/src/render/line.rs), [layout](../../phi-tui/src/layout.rs), and [TuiRuntime](../../phi-tui/src/runtime/tui.rs).

## Scheduling and streaming

TuiRuntime owns render scheduling and paint-failure retries; see the [scheduling contract](design-tui.md#render-scheduling-and-painting). Application history retirement is acknowledged only after successful paint.

Input waits and passive reads follow the [application event-loop contract](../design-interactive.md#interactive-event-loop): stream readiness releases the executor, finished reads are applied without waiting for pending queries, and input mutations paint before the next observation round. Hidden observation changes request painting only when the current presentation changes. Interactive priority bypasses background pacing, not synchronous work already running.

Streaming appends in place to its one live buffer, updates block revision and requests coalesced painting rather than one paint per delta. Materialize only necessary bounded layout; animation/timing changes should not parse unchanged Transcript Markdown. Scheduling rates and render priorities belong to [TUI runtime](../../phi-tui/src/runtime/tui.rs).

## Terminal renderer and acknowledged replacement

Renderer owns synchronized IO, clipping, images, cursors and differential state. It keeps bounded tail/chrome rows and a shared last-successful history snapshot. Prefix comparison skips identical chunk ranges and compares remaining rows without flattening history; different chunk boundaries do not imply different content. Invalidation is advisory. See [redraw boundaries](design-tui.md#paint-intent-and-terminal-ownership).

A large append can advance the logical tail origin beyond the previous bounded row map without changing earlier history. Before treating that advance as discontinuous, Renderer finds the shared history prefix and maps the first new/changed row through the previous logical-to-physical row heights. If reachable in the old viewport, it overwrites old chrome, emits only the missing history range in bounded batches, then writes current tail/chrome and positions the cursor. This preserves native scrollback without retaining a full flattened row map. Image footprints participate in physical-origin accounting.

This reconciliation requires unchanged geometry, no current/previous overlays, a compatible shrink policy and enough new rows to cover the overwritten suffix. Unreachable mutations or unsafe reconciliation retain the conservative fallback; ordinary deletion clears rows without scrolling. State remains a cloned candidate until output flush succeeds.

Forced redraw is a **replacement**, not an append:

```text
Clear viewport -> move home -> purge old scrollback -> replay retained history + chrome
```

Replacement purges all native scrollback to prevent stale or duplicate rows. First paint and differential updates do not purge; existing scrollback or layout-cache eviction alone does not authorize replacement. Geometry changes, unreconciled prefix/origin differences, unreachable updates and [optional shrink](design-tui.md#scrollback-replacement-invariant) can require replacement. Forward tail advancement alone is not such a condition.

Long text-only replacements first flush the current viewport/editor/footer as a synchronized preview. Renderer then inserts retained history through a top two-row scrolling region, restores the borrowed rows and cursor, and returns pending/completed progress after each flushed batch. Batches are bounded by rows and encoded bytes. Compatible editor/viewport updates reuse the continuation; changed geometry or an incompatible emitted prefix restarts replacement. Images, insufficient geometry and oversized atomic output retain synchronous fallback; clipped image continuation rows stay blank until full replay.

On direct Ghostty connections (without tmux), Classic replacements that would emit OSC 8 use synchronous replay without the two-row scrolling region. Ghostty 1.3.1 reproduced row corruption with OSC 8 in captured region replay; links remain enabled. Link-free replacements can still use cooperative replay with footer and status rows.

TuiRuntime tracks pending painting; the application services ready terminal input before continuing another batch and yields between batches. A preview or intermediate flush does not acknowledge history: the final successful flush commits the renderer snapshot, after which the matching application paint receipt acknowledges revision/boundary and permits retirement. Output failure discards partial continuation and retains replacement intent for recovery. Unchanged completed frames must not replace again. Exact guards, batch limits and recovery behavior are in [Renderer and regressions](../../phi-tui/src/render/renderer.rs).

### Bash output: tabs and stale viewport rows

A long-standing Classic rendering bug left stale Task/Workflow status and session footer rows between lines of completed Bash output. Bypassing the two-row replay region did not fix it. Short and long `seq` outputs did not reproduce it. The captured Bash output did: the five visible `git diff --numstat` rows each contained two literal tabs, as in `9\t10\tphi-interactive/src/commands.rs`. Replacing only the tabs with spaces in the same capture made it render correctly, without changing its line or byte count. The original capture also rendered correctly on Ghostty after the fix.

Phi counted a tab as one column when wrapping and padding tool output. On the terminal, a literal tab moves the cursor to the next tab stop; its width depends on the current column, including the tool-output indent. When the terminal advanced farther than the layout expected, trailing padding could cross the right margin and trigger an extra physical line or scroll. The differential painter still addressed rows using the original layout, so it could miss the old status/footer rows when overwriting the viewport. The issue was a mismatch in row geometry, not status/footer content entering the transcript model.

[`render_output`](../../phi-tui/src/widgets/transcript/render.rs#L601) replaces each tab with four spaces **before** wrapping, choosing collapsed preview rows, or padding styled rows. This gives layout and paint the same column widths without depending on terminal tab stops. Replacing tabs only at paint time would still leave the row count and padding wrong. The change is display-only: raw tool output stays intact, and tab-free output is borrowed without copying. The regression compares rendered rows and omitted-row counts against space-expanded input at narrow and wide widths, both collapsed and expanded.

This bug is separate from the Ghostty OSC 8 replay corruption. Footer and status do not require a bypass; the workaround remains only for replacements that would emit OSC 8.

### Latency evidence and limits

Isolated debug-build PTY/local-provider probes reproduced roughly 200–268ms editor echo stalls during four actual child completions followed by large parent continuations. One cause was erroneous full retained-history replay after a large append, even without budget eviction or an application replacement request. Native-terminal regressions now cover that append boundary, old chrome removal, visible/unreachable mutations, overlays, rechunking and repeated frames.

Separate semantic regressions cover fitted cache rows across resize, exact-text commit reuse, Unicode wrapping/style/link equivalence, immediate input retry after paint failure, async input deadlines and hidden observation invalidation. A budget-eviction regression verifies draft growth/wrapping/shrink does not itself change retained membership or request replacement. Synthetic history probes did not reproduce a typing-triggered eviction threshold cliff.

Historical timing samples are not CI thresholds or graphical-terminal guarantees. Early PTY probes repeatedly rescanned accumulated output, adding receiver backpressure; later comparisons used incremental draining. Instrumented/native builds must be isolated and checked for stale timing artifacts. No-op render-hook measurements do not characterize user extensions. Cooperative replacement now permits input painting between history batches; it does not eliminate replay backlog or preempt layout, an individual write/flush, ordinary append painting or synchronous fallback. Earlier completion-backlog observations do not characterize the cooperative path. EventStream, cache reuse and smaller writes alone do not establish responsive replay. Terminal-specific validation limits, including Ghostty resize/copy behavior, are recorded in the [benchmark notes](../../phi-tui/benches/README.md#ghostty-resize-and-copied-text).

### Session replacement latency

Restoring canonical history, preparing resources and painting the current screen are separate costs. Borrowed indexed branch traversal avoids repeated parent scans; indexed application projection avoids repeated block scans. Larger transition work is measured separately from steady streaming.

Memory readiness must not block restored-history paint. Warmup sends synchronous filesystem/graph work to the blocking pool; async spawning alone does not isolate it. Preparation/accounting belongs to [application Memory](../agent/design-agent-runtime.md#memory-preparation), synchronization/retrieval to [SDK Memory](../design-sdk.md#memory-and-tape).

## Persistence

Application runtime owns persistence; journal optimization changes IO mechanics, not save policy. Canonical history can grow while serialization/write buffers remain bounded; a full checkpoint read is distinct from per-event projection.

Ordinary compatible growth appends new records with a persistence cursor. Structural changes needing rewrite stream a checkpoint into a same-directory temporary file and atomically replace the journal. Loading is incremental; discovery reads bounded summaries and fully loads only selected history.

A torn or newline-missing final record is repaired before append, preventing concatenation/corruption. Exact record variants/cursor rules belong to [journal](../../phi-interactive/src/session/journal.rs), [discovery](../../phi-interactive/src/session/discovery.rs) and [storage](../../phi-interactive/src/session/storage.rs), not a second protocol inventory here.

Performance optimization must not bypass application save policy, expose unaccepted candidate state or persist secrets. See [application persistence](../agent/design-agent-runtime.md#application-session-and-persistence).

## Crate responsibilities and acceptance invariants

SDK provides canonical identity/history and shared immutable committed content. Application projects incrementally, supplies bounded render intent and owns checkpoints. TUI bounds materialization/caches and owns scheduling/terminal output without SDK knowledge.

For fixed budgets/width, acceptance checks must verify:

- retained display, layout-cache and renderer differential state remain bounded independently of canonical history length;
- per-frame line copies are paint-tail bounded; unchanged history is shared, not flattened repeatedly;
- deltas do not clone the full response/Transcript and unrelated chrome updates do not reparse history;
- display retirement follows successful primary paint acknowledgment; disclosure changes do not change canonical data;
- replacement purges stale/duplicate scrollback while ordinary painting preserves it;
- journal append avoids rewriting prior history and checkpoint serialization remains buffered;
- performance failures preserve retryable state, Unicode/image semantics, security and replacement ownership.

These are validation targets, not a claim of zero-copy checkpoints, terminal RSS bounds or constant-time restoration. Core regressions live in [transcript layout](../../phi-tui/src/widgets/transcript/tail.rs), [renderer](../../phi-tui/src/render/renderer.rs), [Markdown](../../phi-tui/src/render/markdown.rs), [application render](../../phi-interactive/src/interactive/render.rs) and [journal](../../phi-interactive/src/session/journal.rs).
