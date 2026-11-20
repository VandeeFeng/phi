use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use phi_tui::render::text::wrap;
use phi_tui::{
    BlockBody, BlockRole, BlockText, CodingFrame, Cursor, StyledLine, StyledSegment, ThemeColor,
    TrackedBlock, TranscriptBlock, TranscriptRenderRequest, TranscriptTail, render_markdown,
};

const WIDTH: u16 = 120;
const PAINT_ROWS: usize = 128;
const DEFAULT_ITERATIONS: usize = 20;
const WARMUP_ITERATIONS: usize = 3;

#[derive(Clone, Copy)]
enum FrameWork {
    Compose,
    RedundantRefit,
}

#[derive(Clone, Copy)]
enum CommitWork {
    Reuse,
    ForcedReset,
}

fn report(name: &str, source_rows: usize, samples: &mut [u128], output_rows: usize) {
    samples.sort_unstable();
    let median = if samples.len().is_multiple_of(2) {
        (samples[samples.len() / 2 - 1] + samples[samples.len() / 2]) as f64 / 2.0
    } else {
        samples[samples.len() / 2] as f64
    };
    let percentile_index = (samples.len() * 95).div_ceil(100) - 1;
    println!(
        "{name},{source_rows},{output_rows},{},{:.3},{:.3},{:.3}",
        samples.len(),
        median / 1000.0,
        samples[percentile_index] as f64 / 1000.0,
        samples[samples.len() - 1] as f64 / 1000.0,
    );
}

fn measure(
    name: &str,
    source_rows: usize,
    iterations: usize,
    mut operation: impl FnMut() -> usize,
) {
    let mut output_rows = 0;
    for _ in 0..WARMUP_ITERATIONS {
        output_rows = black_box(operation());
    }
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let rows = black_box(operation());
        samples.push(started.elapsed().as_nanos());
        assert_eq!(rows, output_rows);
    }
    report(name, source_rows, &mut samples, output_rows);
}

fn source(rows: usize) -> String {
    (0..rows)
        .map(|row| {
            format!("history line {row}: ordinary retained response content for budget testing.\n")
        })
        .collect()
}

fn compose(lines: &[StyledLine], work: FrameWork) -> phi_tui::Frame {
    let mut transcript = lines.to_vec();
    if matches!(work, FrameWork::RedundantRefit) {
        for line in &mut transcript {
            line.fit_mut(WIDTH);
        }
    }
    CodingFrame {
        transcript,
        status: vec![StyledLine::new("working", ThemeColor::Running)],
        editor: vec![StyledLine::new("draft", ThemeColor::Default)],
        footer: vec![StyledLine::new("local benchmark", ThemeColor::Dim)],
        editor_cursor: Some(Cursor { row: 0, col: 3 }),
        transcript_origin: 42,
        ..Default::default()
    }
    .compose(WIDTH)
}

fn frame_benchmarks(iterations: usize) {
    for count in [128, 512] {
        let lines = (0..count)
            .map(|_| {
                StyledLine::rich_segments([
                    StyledSegment::new("中文历史 e\u{301} 👩‍💻 ".repeat(5), ThemeColor::Default),
                    StyledSegment::new("styled history", ThemeColor::Success).with_bold(true),
                ])
                .fit(WIDTH)
            })
            .collect::<Vec<_>>();
        let fitted = compose(&lines, FrameWork::Compose);
        let refitted = compose(&lines, FrameWork::RedundantRefit);
        assert_eq!(fitted.lines, refitted.lines);
        assert_eq!(fitted.cursor, refitted.cursor);
        assert_eq!(fitted.logical_origin, refitted.logical_origin);
        for (name, work) in [
            ("frame_fitted", FrameWork::Compose),
            ("frame_refit_control", FrameWork::RedundantRefit),
        ] {
            measure(name, count, iterations, || {
                black_box(compose(black_box(&lines), work)).lines.len()
            });
        }
    }
}

fn markdown_benchmarks(iterations: usize) {
    for count in [100, 500, 1000, 2000] {
        let source = source(count);
        // Soft breaks form one paragraph, exercising many styled runs and wrapped rows.
        measure("markdown_paragraph", count, iterations, || {
            black_box(render_markdown(
                black_box(source.trim()),
                WIDTH - 4,
                ThemeColor::Default,
            ))
            .len()
        });
        let paragraph = source.replace('\n', " ");
        measure("wrap_ascii", count, iterations, || {
            black_box(wrap(black_box(&paragraph), (WIDTH - 4) as usize)).len()
        });
    }
    let source = "中文 e\u{301} 👩‍💻 [linked words](https://example.com) **bold**\n".repeat(500);
    measure("markdown_unicode", 500, iterations, || {
        black_box(render_markdown(
            black_box(&source),
            WIDTH - 4,
            ThemeColor::Default,
        ))
        .len()
    });
}

fn commit_benchmarks(iterations: usize) {
    for count in [100, 500, 1000] {
        let shared: Arc<str> = source(count).into();
        for (name, work) in [
            ("commit_identical", CommitWork::Reuse),
            ("commit_reset_control", CommitWork::ForcedReset),
        ] {
            let mut samples = Vec::with_capacity(iterations);
            let mut output_rows = 0;
            for iteration in 0..iterations + WARMUP_ITERATIONS {
                let mut block = TrackedBlock::from(TranscriptBlock::text(shared.to_string()));
                let mut tail = TranscriptTail::default();
                let request = TranscriptRenderRequest {
                    width: WIDTH,
                    row_budget: PAINT_ROWS,
                    projection_revision: 0,
                    theme_revision: 0,
                    expansion_key_hint: None,
                    text_expansion_row_limit: None,
                };
                let initial = tail.materialize(
                    [block.view(1, BlockRole::Assistant, true)].into_iter(),
                    request,
                );
                let started = Instant::now();
                block.set_body(BlockBody::Text(BlockText::shared(shared.clone())));
                let mut view = block.view(1, BlockRole::Assistant, true);
                if matches!(work, CommitWork::ForcedReset) {
                    view.content_epoch += 1;
                    view.layout_revision += 1;
                }
                let committed = tail.materialize(
                    [view].into_iter(),
                    TranscriptRenderRequest {
                        projection_revision: 1,
                        ..request
                    },
                );
                let elapsed = started.elapsed().as_nanos();
                assert_eq!(initial.lines, committed.lines);
                assert_eq!(initial.logical_origin, committed.logical_origin);
                assert_eq!(initial.history_revision, committed.history_revision);
                output_rows = committed.lines.len();
                black_box(committed);
                if iteration >= WARMUP_ITERATIONS {
                    samples.push(elapsed);
                }
            }
            report(name, count, &mut samples, output_rows);
        }
    }
}

fn append_benchmarks(iterations: usize) {
    const CHUNK_ROWS: usize = 8;
    const INITIAL_CHUNKS: usize = 64;
    for (name, line, separator) in [
        (
            "append_paragraph_ascii",
            "ordinary retained response content with words for wrapping and budget checks.\n",
            "\n",
        ),
        (
            "append_paragraph_unicode",
            "中文历史 e\u{301} 👩‍💻 普通内容继续输出，用来测量复合字符和预算统计。\n",
            "\n",
        ),
        (
            "append_soft_unicode",
            "中文历史 e\u{301} 👩‍💻 普通内容继续输出，用来测量复合字符和预算统计。\n",
            "",
        ),
    ] {
        let chunk = line.repeat(CHUNK_ROWS) + separator;
        let source = chunk.repeat(INITIAL_CHUNKS);
        let mut samples = Vec::with_capacity(iterations);
        let mut output_rows = 0;
        for iteration in 0..iterations + WARMUP_ITERATIONS {
            let mut block = TrackedBlock::from(TranscriptBlock::text(source.clone()));
            let mut tail = TranscriptTail::default();
            let request = TranscriptRenderRequest {
                width: WIDTH,
                row_budget: PAINT_ROWS,
                projection_revision: 0,
                theme_revision: 0,
                expansion_key_hint: None,
                text_expansion_row_limit: None,
            };
            tail.materialize(
                [block.view(1, BlockRole::Assistant, true)].into_iter(),
                request,
            );
            let started = Instant::now();
            block.append_text(&chunk);
            let rendered = tail.materialize(
                [block.view(1, BlockRole::Assistant, true)].into_iter(),
                TranscriptRenderRequest {
                    projection_revision: 1,
                    ..request
                },
            );
            let elapsed = started.elapsed().as_nanos();
            output_rows = rendered.lines.len();
            assert_eq!(rendered.first_block, Some(1));
            assert_eq!(rendered.history_revision, 0);
            black_box(rendered);
            if iteration >= WARMUP_ITERATIONS {
                samples.push(elapsed);
            }
        }
        report(name, CHUNK_ROWS * INITIAL_CHUNKS, &mut samples, output_rows);
    }
}

fn main() {
    let iterations = std::env::var("PHI_BENCH_ITERATIONS")
        .map(|value| {
            value
                .parse::<usize>()
                .expect("PHI_BENCH_ITERATIONS must be an integer")
        })
        .unwrap_or(DEFAULT_ITERATIONS);
    assert!(iterations > 0, "PHI_BENCH_ITERATIONS must be positive");
    eprintln!(
        "debug_assertions={}, width={WIDTH}, warmup={WARMUP_ITERATIONS}, iterations={iterations}",
        cfg!(debug_assertions)
    );
    println!("scenario,source_rows,output_rows,iterations,median_us,p95_us,max_us");
    frame_benchmarks(iterations);
    markdown_benchmarks(iterations);
    commit_benchmarks(iterations);
    append_benchmarks(iterations);
}
