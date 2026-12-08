# phi-tui Design

`phi-tui` is a reusable terminal UI runtime for coding and agent applications. It owns widget contracts, mounted-widget lifecycle, focus and input routing, frame composition, render scheduling, styled text, overlays, differential terminal output, and terminal lifecycle.

It must remain application-agnostic. Phi sessions, providers, tools, permissions, MCP, memory, and application configuration do not belong here.

## Semantic model

```text
Application owns business state.
TuiRuntime owns mounted widgets, focus, routing, scheduling, and composition.
Widget owns reusable local UI behavior and emits typed actions.
StyledLine owns structured terminal presentation.
CodingFrame owns fixed coding-screen composition.
TuiRenderer owns clipping, diffing, viewport state, and crossterm painting.
```

`Component` is an application-layer concept, not a `phi-tui` public protocol. The library intentionally avoids a virtual DOM, generic layout tree, public cell buffer, or broad view abstraction until a concrete coding-TUI requirement needs one.

## Widget contract

`Widget` is the single public UI protocol:

```text
render(RenderContext) -> Vec<StyledLine>
handle_input(KeyInput) -> InputOutcome<Action>
cursor(RenderArea) -> Option<CursorPosition>
```

Rendering is immutable and deterministic. Local editing/navigation may mutate widget state and produce a typed action. Widget cursors are local coordinates.

`RenderContext` carries area, theme, and focus. Parent widgets derive child areas with `with_area` so inherited state remains intact.

Widgets own reusable local mechanics only. Persistence, async work, business actions, and event loops stay with the consuming application.

## Terminal UI runtime

`TuiRuntime<A>` owns heterogeneous mounted widget instances behind typed `WidgetHandle<W>` APIs. It is responsible for:

- mount, update, remove, visibility, and ordering;
- focus history and active input context;
- capture-input priority;
- mapping local widget actions into application actions;
- render invalidation, revision coalescing, and priority scheduling;
- after-root and overlay composition;
- cursor translation and renderer invocation.

Applications mutate mounted widgets through TuiRuntime APIs so render scheduling remains runtime-owned.

### Input routing

```text
normalized KeyInput
  -> focused visible widget
  -> context keybinding if ignored
  -> application action
```

A capturing widget converts ignored input into consumed input. Context bindings take precedence over global fallback. Third-party contexts use custom `InputContext` values rather than adding application assumptions to the library.

Mount placement is explicit:

- `AfterRoot` appends visible lines after the application root frame.
- `InputOnly` participates in focus/input without rendering lines.
- `Overlay` renders as a separately positioned layer.

Overlay meaning remains application-owned; TuiRuntime manages only generic visibility, focus, capture, order, and composition.

## Frame and rendering model

`StyledLine` and `StyledSegment` are the presentation primitives, with private segment representation and stable construction/access APIs. Wrapping preserves Unicode width, styles and complete link destinations. Hyperlinks and images remain semantic data; terminal escapes are emitted only by Renderer with supported-capability detection and readable fallback.

Concrete detection/override and protocol behavior: [lines](../../phi-tui/src/render/line.rs), [images](../../phi-tui/src/render/image.rs), and [terminal capabilities](../../phi-tui/src/terminal/capabilities.rs).

The application supplies an explicit root `Frame`. TuiRuntime appends mounted after-root content and carries overlays separately until paint time. Only the focused widget contributes a translated cursor; an input-only widget does not erase the root cursor.

`CodingFrame` is intentionally a fixed coding-TUI layout:

```text
transcript
status
editor
menu
footer
```

Transcript blocks form scrollback-like content, including retained historical notifications. Status combines transient component states. Editor and menu form the input region. Status, editor, menus, footer, dialogs, and overlays are transient chrome. Editor and menu cursors are block-local; CodingFrame translates them after composing preceding regions.

`CodingFrame::compose` requires transcript rows already fitted to the supplied width, as returned by `TranscriptTail`. It fits only chrome and concatenates the transcript without another width/grapheme pass. Block rendering normalizes rows before caching, including narrow-width and expanded Prompt Markdown paths; cache hits and resize obey the same contract.

Overlays resolve terminal-relative geometry, margins, clipping, and cursor visibility before painting. They do not become part of durable transcript content.

## Render scheduling and painting

Render requests coalesce by revision and priority. Interactive and Immediate requests have zero timer delay; Normal uses the configured minimum interval, and Animation/Background use twice that interval. Consumed widget input requests Interactive painting. Failed paint attempts requeue the consumed priority, retaining immediate eligibility. This schedules the next paint; it cannot preempt synchronous layout or output already in progress.

`TuiRenderer` owns:

- synchronized crossterm output;
- terminal viewport tracking;
- line-level differential updates;
- full-render fallback on resize or unsafe shrink;
- overlay composition and clipping;
- hardware cursor movement;
- minimum-width and maximum-line safety limits.

Renderer owns image normalization and reserved-row footprints. It samples terminal cell pixels once per image-capable frame and lays out live rows and replayed history against that snapshot. Diffing and output consume the measured footprints; previous painted rows retain their old footprints. It translates cursors, excludes overlays from image rows, expands differential updates to complete owning footprints and releases replaced image resources. Unsupported/unreliable terminal graphics use text fallback. Widgets never write graphics sequences or manage terminal image IDs. See [image handling](../../phi-tui/src/render/image.rs) and [painting](../../phi-tui/src/render/renderer.rs).

TuiRuntime decides when and what to compose. Renderer decides how to paint it efficiently. Terminal writes do not belong in widgets or application command handlers.

### Paint intent and terminal ownership

```text
history_revision -> invalidate_history -> advisory HistoryChange
  -> Renderer checks geometry, retained origins and changed rows
  -> differential update or history replacement
```

History invalidation requests reconciliation, not clearing. Renderer compares retained prefixes against the last successful shared snapshot. Existing scrollback or a forward jump beyond the previous paint tail alone does not require replacement. Reachable changes use differential painting; large appends can overwrite old chrome and emit only the missing history range plus the current tail/chrome. Unreachable changes or unreconcilable origins fall back to replacement. Geometry, overlays and shrink policy constrain this path; details belong to [append reconciliation](design-tui-performance.md#terminal-renderer-and-acknowledged-replacement). Snapshot and application history revision are acknowledged only after successful paint; failures retain retry intent. Session switches request reconciliation without application-level clearing.

### Scrollback replacement invariant

Incremental painting preserves main-screen terminal scrollback. A forced full redraw is different: it emits the complete retained tail and chrome again, so it is a replacement operation rather than an append operation. Before writing that replacement frame, the renderer must perform these terminal operations in order:

```text
clear viewport -> move cursor home -> purge scrollback -> write retained frame
```

First paint writes retained history without clearing. Later width or height changes replace the frame. `PHI_CLEAR_ON_SHRINK` defaults off; when enabled, content below the maximum rendered row count triggers replacement only without overlays. Safe deletion uses cursor movement and line clearing, not scrolling. Differential paints never purge; replacement purges all native scrollback, including shell output, to prevent stale or duplicate rows.

The history window is byte-budgeted independently of paint-tail height, accounting for both expanded and collapsed layouts. Complete retained prefixes are written on first paint and replacement; differential history advancement writes only the new/changed reachable range. Retirement follows successful paint. Long text-only replacements preview the viewport, then replay cooperatively through a top two-row scrolling region. TuiRuntime exposes pending/completed paint progress; the application resumes batches between input handling without acknowledging partial history. Images, insufficient geometry and oversized atomic output retain synchronous fallback. See [performance contracts](design-tui-performance.md#terminal-renderer-and-acknowledged-replacement) and [Renderer](../../phi-tui/src/render/renderer.rs).

### Retained display viewports

[`TranscriptTail`](../../phi-tui/src/widgets/transcript/tail.rs) owns byte-budgeted retained rows, block and title ranges, separators, and effective disclosure. It can fork a retained layout without copying the primary paint tail or caches, and accepts display-only disclosure overrides without mutating source blocks. An `InputLink` pairs a byte range in the displayed input with a URI. Layout attaches the URI to the corresponding styled segments and preserves it through wrapping and clipping.

[`TranscriptViewport`](../../phi-tui/src/widgets/transcript/viewport.rs) owns scroll position and pointer state over a supplied layout. It follows the tail, starts at the first row, or pins to a display block and row offset (including its following separator). It reports clicks, block hits and highlight changes. A title hit returns the URI of the clicked segment, even when terminal hyperlink output is disabled. Drag selection reverses the graphemes in a copy of the visible row slice, not in retained chunks. The caller owns viewport switching, key bindings, disclosure decisions and actions such as opening files.

TerminalGuard owns alternate-screen and mouse reporting setup and restoration. Before entering the alternate screen, TuiRuntime asks the primary renderer to erase its visible transient rows and park the cursor at column one after the transcript without purging scrollback. The primary renderer records the erased rows so the first frame back can redraw them before resuming replay. TuiRuntime composes fullscreen frames with mounted widgets and overlays independently of the primary renderer. AlternateRenderer diffs rows and tracks the cursor in fixed viewport coordinates. It uses text placeholders for images, discards its cache across screen switches, and does not touch primary scrollback. Native transcript output explicitly leaves alternate mode and appends without clearing scrollback; an external editor also suspends terminal input reporting and raw mode. See [Transcript Viewer](../design-interactive.md#transcript-viewer) for the caller's policy.

#### Clamped and exact anchors

Both anchors identify a display block and a row offset, not an absolute transcript row, so they can resolve again after reflow or disclosure changes. Clamped mode keeps ordinary scrolling from moving the viewport past the top of the last full page. Exact mode puts the target row at the top even if it is already visible or leaves blank rows below it. For example, when two user messages fit on the last screen, the viewer can still put the second message at the top instead of leaving the view unchanged.

`jump_to_row` uses the current viewport top as its search origin, or the end of retained content when following the tail. The caller chooses the target; the viewport does not know what a user prompt is. After an exact jump into a partial last page, row scrolling stays usable there, bounded by the last retained row. See [Transcript Viewer](../design-interactive.md#transcript-viewer) for the prompt navigation bindings.

## Terminal lifecycle

`TerminalGuard` owns terminal mode setup/cleanup through RAII, including partial startup failure. Keyboard protocol changes are balanced and limited to consumed events. Applications choose when to stop input reporting; shutdown may retain input and raw mode for explicit escalation. The interactive application's wait/warn/force-exit policy belongs to its [event loop](../design-interactive.md#interactive-event-loop). Final cleanup discards pending TUI input before restoring raw mode. Platform/protocol details belong to [terminal guard](../../phi-tui/src/terminal/guard.rs).

### Keyboard protocol across screen switches

Ghostty maintains separate Kitty keyboard protocol stacks for the primary and alternate screens. `TerminalGuard` pushes the flags on the primary screen during input setup, then pushes them again **after** entering the alternate screen and pops them **before** leaving it. The primary stack stays intact across switches. Only pop a stack after a successful push on that screen. Leave the alternate screen before stopping primary input reporting.

Without the alternate-screen push, Ghostty can fall back to legacy `modifyOtherKeys` sequences for `Shift+g`, `Shift+[` and `Shift+]` that Crossterm does not decode. To verify the fix, start in classic mode with at least two prompts, run `/tui fullscreen`, then open the Transcript Viewer with `Ctrl+O`. Check that `{` jumps back, `}` jumps forward, and `G` returns to the tail after a jump. Replaying already-correct Kitty key sequences alone does not verify that the terminal was put in the right mode after switching screens.

Crossterm events normalize into the small `KeyInput` vocabulary before runtime or widget routing. `KeyInput::from(Event)` shares the synchronous helpers' normalization. It filters keyboard releases, preserves unmodified left press, release, and drag with cell coordinates, and maps modified left drag or release to `MouseCancel` if reported by the terminal. `TranscriptViewport` recognizes gestures; the caller applies [fullscreen mouse policy](../design-interactive.md#fullscreen-mouse-interaction). `TuiRuntime::accept_event` accepts externally sourced `RuntimeEvent`s: resize requests Immediate painting, focus updates runtime state, and keys remain undispatched until application routing.

Synchronous consumers can use `poll_key_input_with_timeout` and `TuiRuntime::poll_event_with_timeout`; zero is nonblocking, and convenience methods use 50ms. Async consumers own their event source and deadlines; the application uses [Crossterm EventStream](../design-interactive.md#interactive-event-loop) without adding an async runtime to `phi-tui`. Stream and synchronous poll/read consumption must never overlap.

## Reusable state boundaries

### Editor

`EditorState` is authoritative for local text-editing behavior:

- grapheme-aware horizontal movement;
- Unicode display-width visual rows;
- vertical cursor preference;
- paste placeholders and expansion;
- draft restoration;
- bounded local history.

`EditorState::handle_input` reuses direct editing mechanics for character, paste, backspace and horizontal movement. It returns `EditorChange` (unchanged/cursor/text), or `None` for application keys. Newline/vertical-navigation policy, completion, submitted history and prompt/command mapping remain application-owned.

`Editor::render_with_borders` accepts caller-supplied top and bottom `StyledLine` rows and fits them to the render width without changing the text viewport or cursor calculation. Callers own the content, styling and alignment within those rows.

### Display transcript

The TUI `Transcript` contains display `TranscriptBlock`s, not SDK history. Callers project events and own domain identity and presentation policy. The TUI lays out each block's title, input, semantic body, status and expansion state.

- **Header.** Title and input can share a row (`Read [README.md]`). A styled suffix fits on the last header row or wraps below without losing segment styles. Long input previews five visual rows and shares the body's expansion state even before output arrives.
- **Collapsed body.** Text previews five visual rows. Plain output appears inline up to four wrapped rows; five or more use a count summary instead. A tail preview keeps the last five wrapped rows and summarizes the hidden rows above them. An excerpt instead wraps a caller-selected source prefix and appends its label and expand hint below; expansion removes the excerpt limit, not the render row budget.
- **Detail rows.** The optional `detail_prefix` adds a glyph or text after the base indent; without it, only indentation remains. For row-count summaries, the TUI passes the hidden count and optional expand key to the caller’s formatter, then wraps its styled text with the prefix. Without hidden rows or a formatter, it shows no summary. A caller can request a blank row after the header when output or a notice is present. Notices wrap in their supplied color below the output and above the footer.

`TrackedBlock` encapsulates mutable display content with automatic layout revision and source epoch updates. Append-only text preserves its source epoch. Body replacement advances the source epoch and invalidates layout. Byte-identical Text-to-Text replacement adopts the supplied storage and preserves both clocks, allowing reuse of the Markdown layout. Equal-length text changes and body-kind changes invalidate layout; title, input, suffix, status, output preview, notice, footer and indent updates invalidate layout only. Expansion intent is a separate presentation input. Read-only access cannot bypass tracked mutation. It supplies the existing borrowed `TranscriptBlockView` to `TranscriptTail`; it is not a second transcript collection or rendering protocol. Callers retain identity allocation, collection-wide projection invalidation, grouping, domain routing and retirement decisions. Direct `TranscriptBlockView` consumers can provide their own clocks.

Bodies retain distinct semantics for log, tool output, diff, thinking, prompt disclosure, notifications and images. `OutputSections` preserves caller-supplied section text and optional character-preview limits: collapsed summaries use the original source, while expansion previews bounded sections without counting omitted lines. Expansion is presentation, never source deletion or execution state. TranscriptGroup is the message-level visual unit; transcript composition owns outer spacing, while blocks own internal wrapping/indentation. Concrete status, disclosure and group styles belong to [block rendering](../../phi-tui/src/widgets/transcript/render.rs), not SDK history.

Assistant Markdown uses `pulldown-cmark` as the syntax parser. Phi owns only terminal presentation and projection: explicit parser extensions, parser-event-to-`StyledLine` mapping, themes, Unicode wrapping, tables, row budgets, and incremental stable/mutable layout. Stable source boundaries come from the same parser event stream and offsets used for presentation; `phi-tui` must not maintain a second handwritten Markdown grammar.

Code block bodies wrap within the available display columns without changing the source. Each original line wraps independently, preferring ASCII space breaks and splitting at Unicode grapheme boundaries when no space break fits. Layout preserves the code's spaces, including leading indentation and spaces at wrap boundaries, and adds no code-block-specific indent. Leading spaces are valid break points, so an indented word that fits only on its own row can leave an indentation-only display row. Fences do not use code-body wrapping. Native terminal selection can copy visual breaks as newlines.

### Other widgets

`Choice` renders horizontal options within the supplied width. Left/Right/Tab wrap selection; Enter emits its index, Esc/Ctrl+C cancel, and empty choices cannot select. Compose it within a prompt; business mappings remain application-owned.

Pickers, menus, dialogs, autocomplete, panels, footer, notifications, diff, and file completion expose app-neutral state and typed actions. `DiffView` renders supplied diff lines, omission rows, and optional grapheme-aligned highlight ranges. It owns gutters, tab expansion, wrapping, and reverse video, not which spans changed, patch generation, or editor navigation. A child should be mounted independently only when it needs independent focus, visibility, capture, or overlay lifecycle.

## Terminal behavior tests

Test-only `vt100` coverage checks viewport, scrollback, cursor and subsequent frames across terminal sizes, safe updates and history replacements. A tested adapter supplies unsupported ED3 behavior by discarding scrollback while preserving viewport and cursor. Graphics and synchronized-output framing use command-level tests.

## Rendering invariants

Rendering must remain deterministic, Unicode-correct, width-bounded, and theme-driven. Reusable code uses `ThemeColor` tokens rather than hardcoded colors. `ThemeColor::Running` marks execution in progress and inherits the theme's warning palette unless explicitly overridden. Overlay composition preserves uncovered segment styles and slices by display columns. Terminal mode changes and writes remain confined to render/terminal modules.

Implementation boundaries: [Widget contract](../../phi-tui/src/runtime/widget.rs), [TuiRuntime](../../phi-tui/src/runtime/tui.rs), [focus/input routing](../../phi-tui/src/runtime/input.rs), [CodingFrame](../../phi-tui/src/layout.rs), and [public exports](../../phi-tui/src/lib.rs).
