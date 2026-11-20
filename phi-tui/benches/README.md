# TUI benchmarks

Repeatable performance probes, separate from correctness tests. Rendering measures reusable TUI work; input measures the actual Phi application through a PTY.

## Run

From the workspace root:

```bash
./phi-tui/benches/run.sh rendering
./phi-tui/benches/run.sh input
./phi-tui/benches/run.sh input --scenario history
./phi-tui/benches/run.sh input --scenario streaming
```

Requirements: Rust/Cargo and Bash; input additionally requires Python 3 and Unix PTYs. No Python packages are needed.

Rendering uses Cargo's `dev` profile, matching the debug-build investigation rather than hiding costs with release optimization. Default: 20 samples after 3 warmups. Input builds the current debug Phi unless `--binary` supplies an existing executable.

```bash
PHI_BENCH_ITERATIONS=50 ./phi-tui/benches/run.sh rendering
./phi-tui/benches/run.sh input --binary /tmp/phi-baseline
./phi-tui/benches/run.sh input --followup-rows 1
./phi-tui/benches/run.sh input --mode foreground --children 1
./phi-tui/benches/run.sh input --scenario history --turns 20 --rows 500
./phi-tui/benches/run.sh input --help
```

Run versions sequentially with matching profiles, fixture dimensions and machine load. Repeat runs; a single maximum is not a stable latency bound. `CARGO_BUILD_JOBS` defaults to 4 in the runner.

## Rendering: `rendering.rs`

CSV columns: `scenario,source_rows,output_rows,iterations,median_us,p95_us,max_us`. Times are **microseconds per operation**; source rows and wrapped terminal rows are different quantities.

| Scenario | Work measured | Business meaning |
| --- | --- | --- |
| `frame_fitted` | Compose 128/512 cached rich Unicode rows plus chrome; includes row cloning | Cost of painting an edited draft without relaying out history |
| `frame_refit_control` | Same composition with an extra transcript fitting pass | Detect redundant width/grapheme work on already-fitted history |
| `markdown_paragraph` | Render 100/500/1000/2000 soft-broken source lines as Markdown | CPU pause when a large new assistant response must be laid out; scaling exposes repeated per-row scans |
| `wrap_ascii` | Wrap the equivalent plain paragraph; source preparation excluded | Isolate word separation/line wrapping from Markdown parsing and style projection |
| `markdown_unicode` | Render 500 lines with Chinese, combining marks, emoji, links and bold | Cost of realistic non-ASCII styled output, not an ASCII-only shortcut |
| `commit_identical` | Adopt shared committed text and materialize unchanged history | Avoidable completion pause when streaming text becomes canonical without changing its bytes |
| `commit_reset_control` | Same commit with explicitly advanced source/layout clocks | Cost of discarding a usable layout at completion |
| `append_paragraph_ascii`, `append_paragraph_unicode` | Append an 8-line paragraph after 512 source lines in 64 paragraphs | Reuse finalized stable rows and reservations instead of fitting/measuring the entire block |
| `append_soft_unicode` | Same append without paragraph boundaries | Growing mutable-paragraph work that stable-prefix reuse cannot avoid |

Controls simulate redundant work in the **current** implementation; they are not executions of an old binary. Frame controls assert equal lines/cursor/origin. Commit controls assert equal lines/history origin/revision. Commit timing excludes initial layout and includes storage adoption/materialization; it does not include terminal output. Append timing includes buffer append and materialization, excluding initial layout and terminal output; source rows report the initial 512 lines. These cases are not before/after versions of the implementation. Paint tail: 128 rows; frame width: 120 columns; paragraph body width: 116.

## Input: `input_latency.py`

The probe launches the supplied Phi in an isolated 120×40 PTY. It creates a localhost OpenAI-compatible SSE provider, synthetic offline model catalog, settings and child role. HOME/config/auth/Session/temp paths are isolated under `/tmp/`; inherited credentials are not passed through. Hooks, Memory, MCP and extensions are disabled. Only the Agent tool is enabled for the subagent scenario; children have no tools. No user configuration, credentials or real model APIs are used.

| Scenario | Default workload | Business question |
| --- | --- | --- |
| `subagents` | 500-row seed history; 4 actual children per batch, 2 batches; 500-row parent continuations | Can the main editor echo input while children run and finish? Does completion replay history or queue keys? |
| `history` | 20 turns × 500 source rows; sample turns 1/4/8/12/final | Does ordinary editing slow down or purge scrollback as retained history grows? |
| `streaming` | Emit source lines every 20ms, then release the remaining response | How does editing behave during streaming and the transition to a complete response? |

Paced input sends 20 keys, waiting for each echo with a 15ms gap. Ordinary bursts send 30 keys every 8ms from a separate sender thread. Completion bursts use 100-key rounds until the expected provider responses finish, the final response marker arrives in a synchronized output frame, and a later frame arrives. Background batches expect one parent response per child outcome; foreground batches expect one response after the Agent calls. Missing responses or paint markers fail the fixture rather than ending measurement early.

Between unfinished completion rounds, the probe clears the draft and waits for its output frame, without a fixed sleep. These brief reset intervals are not key-latency samples. The marker/frame boundary observes output arrival, not SDK idle state or graphical presentation. Wrapping samples type 320 characters and observe synchronized output frames; they do not reconstruct every editor cell.

The subagent fixture asserts actual child request/completion counts. `--followup-rows 1` keeps the children and seed history unchanged but reduces the parent's continuation: it separates child-status observation from large new-response layout/output. It does not change the production display policy.

| Metric | Meaning | Interpretation |
| --- | --- | --- |
| `median_ms` | Typical key-to-output arrival | Ordinary editing responsiveness |
| `p95_ms`, `max_ms` | Tail and worst sampled echo delay | Transition stalls hidden by a good median |
| `peak_unpainted` | Sent burst keys whose echoes have not yet been observed | Typewriter-like backlog; paced input has at most one outstanding key |
| `output_bytes` | All terminal bytes received during the sample | Large append/replay versus a small editor diff; not editor bytes alone |
| `purge_count` | Observed ED3 scrollback-purge sequences during the sample | Renderer replacement, not merely repainting; correlate with the scenario before calling it a regression |
| `latencies_ms` | Individual observations in `results.json` | Recompute summaries and inspect burst tails |
| `burst_rounds`, `keys_per_round` | Actual burst workload, including repeated completion rounds | Compare completion windows, not just maxima from unequal samples |

Echo detection scans incoming burst chunks once and carries runs across read boundaries. Do not restore repeated scans of accumulated output: that slowed the PTY reader and inflated measured terminal-write stalls. The fixture avoids repeated echo-marker text in generated responses.

**These are application-output arrival metrics, not graphical-terminal display latency.** The probe does not attribute time to individual observers/layout/write stages. It forcibly cleans up its isolated process group after measurement; it is not a graceful-shutdown benchmark. Layout, individual writes/flushes and synchronous fallback can still delay input; cooperative history replacement allows input painting between batches but does not eliminate replay backlog.

## Ghostty resize and copied text

Ghostty `1.3.1.r1429.g88b4cd0` can display correct rows after resize while copied/exported text gains spaces or merges lines. This also reproduces with ordinary replacement, independently of cooperative replay. Ghostty fixed recycled row metadata in [#14010](https://github.com/ghostty-org/ghostty/pull/14010) (`046a45a5f`); do not work around it by resetting the terminal or increasing Phi's history budget.

After upgrading to stable `1.4.0`, all nine controlled resize cases pass text, logical text, styles, cursor and history-count comparisons. An isolated real GTK window also passes the 2371-row replay/resize export fixture and six current-renderer replay/append/resize export comparisons at 120×40 and 80×8. Eighteen current-renderer native-core comparisons cover pending editor updates, output-failure recovery and resize too. The previous copy defect no longer reproduces in these fixtures; this is not a graphical latency guarantee, and PTY arrival metrics do not test clipboard correctness.

## Artifacts

The runner prints `/tmp/phi-tui-benchmark-*`: build context, build logs and rendering CSV or input log. The input probe separately prints `/tmp/phi-input-benchmark-*`: `results.json`, `terminal-output.bin` and synthetic fixture files. Results include binary path/size/mtime, workload parameters, raw samples, child/parent response counts and acknowledged output markers. Retain comparable binaries and their build flags when comparing revisions; Git HEAD alone does not identify uncommitted code.

Artifacts remain for inspection. Failed startup/provider/echo checks are fixture failures, not performance results. The offline catalog fixture follows schema version 2; catalog changes may require updating that fixture.

## Historical reference points

These are observations from the investigation, **not CI thresholds or a single comparable dataset**. Earlier fixtures and build conditions differ from the permanent probes.

| Isolated observation | Before → after | What it established |
| --- | --- | --- |
| Markdown styled-run cursor, 100/500/1000/2000 source rows | 3.67/24.51/72.67/244.61 → 3.14/12.94/25.47/51.11ms | Removing repeated whole-run scans changed growth toward linear; later wrapping improvements are not included |
| Plain 500-row paragraph wrapping, alternating debug samples | ~6.98 → 4.14ms | Avoiding unnecessary separator mapping/width work reduced wrapping cost |
| Already-fitted 128/512 Chinese-row composition | 4.026/15.796 → 0.027/0.106ms | Re-fitting cached history was avoidable; this used an earlier frame fixture |
| Identical commit, 100/500/1000 source rows | 3.770/15.787/31.409 → 0.075/0.122/0.125ms | Preserving exact-text layout avoids completion-only relayout; first layout/output excluded |
| Corrected-reader four-child completion, two batches | Worst echo 61.65/36.83 → 32.24/28.51ms; outstanding keys 7/5 → 4/4 | Limited sequential baseline/fix comparison; backlog remained |

Older PTY runs used a receiver that repeatedly scanned accumulated output. Do not compare their maxima directly with corrected-reader results or attribute all old write stalls to Phi. Zero completion purges alone does not prove responsive input, and a faster microbenchmark alone does not prove end-to-end improvement.

Correctness coverage remains under `./test.sh`: fitted-row/cursor equivalence, Unicode wrapping, history append/replacement, paint-failure retry and main/child commit identity. Benchmarks add measurements, not timing assertions to those tests.
