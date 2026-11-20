use phi_tui::{RenderContext, StyledLine, ThemeColor};

use super::input::render_queued_submissions;
use crate::interactive::state::UiState;

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(in crate::interactive) fn render(
    state: &UiState,
    context: &RenderContext<'_>,
) -> Vec<StyledLine> {
    let width = context.area.width;
    let mut lines = state.tasks.progress_lines(width);
    lines.extend(state.workflows.lines(width));
    if let Some(interaction) = state.interaction_lines(context) {
        lines.extend(interaction);
    } else if let Some(selector) = state.bash_selector_lines(context) {
        lines.extend(selector);
    }
    lines.extend(render_queued_submissions(state, width));
    lines.extend(state.conversation.run_status_view().render(width));
    lines.push(StyledLine::new(String::new(), ThemeColor::Default).fit(width));
    lines
}

#[derive(Debug, Clone)]
pub(in crate::interactive) struct RunStatusView {
    pub(in crate::interactive) active: bool,
    pub(in crate::interactive) frame: usize,
    pub(in crate::interactive) label: Option<String>,
}

impl RunStatusView {
    pub(in crate::interactive) fn render(&self, width: u16) -> Vec<StyledLine> {
        if !self.active {
            return Vec::new();
        }
        vec![
            StyledLine::new(String::new(), ThemeColor::Default).fit(width),
            StyledLine::segments([
                (
                    SPINNER_FRAMES[self.frame % SPINNER_FRAMES.len()],
                    ThemeColor::Accent,
                ),
                (" ", ThemeColor::Default),
                (
                    self.label.as_deref().unwrap_or("Cooking..."),
                    ThemeColor::Muted,
                ),
            ])
            .fit(width),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive::state::QueuedSubmissionView;
    use phi_sdk::turn::SubmissionDispatch;
    use phi_tui::{NotifyKind, Theme, text::display_width};

    #[test]
    fn status_combines_queue_and_run_without_history_notices() {
        let mut state = UiState::default();
        state.features.queue_editing = true;
        state.notify(NotifyKind::Info, "history notice");
        let theme = Theme::default();
        let idle = render(&state, &RenderContext::width(80, &theme));
        assert_eq!(idle.len(), 1);
        assert!(idle[0].text.trim().is_empty());
        state.conversation.project_main_run_started();

        for (id, dispatch) in [
            ("follow-up", SubmissionDispatch::FollowUp),
            ("steer", SubmissionDispatch::Steer),
        ] {
            state.queued_submissions.push_back(QueuedSubmissionView {
                submission_id: id.into(),
                prompt: "accepted prompt".into(),
                display: "queued display".into(),
                editor_prompt: "editor draft".into(),
                dispatch,
            });
        }
        for width in 0..=80 {
            let lines = render(&state, &RenderContext::width(width, &theme));
            assert_eq!(lines.len(), 7);
            assert!(
                lines
                    .iter()
                    .all(|line| display_width(&line.text) <= usize::from(width))
            );
            assert!(
                !lines
                    .iter()
                    .any(|line| line.text.contains("history notice"))
            );
            if width == 80 {
                assert_eq!(lines[1].text.trim_end(), "[steer queued] queued display");
                assert_eq!(
                    lines[2].text.trim_end(),
                    "[follow-up queued] queued display"
                );
                assert_eq!(
                    lines[3].text.trim_end(),
                    "↳ Alt+Up to edit all queued messages"
                );
                assert!(lines[5].text.contains("Cooking..."));
            }
        }
        assert_eq!(state.queued_submissions.len(), 2);
        assert!(state.conversation.blocks.last().unwrap().local_notification);
        state.queued_submissions.clear();
        let lines = render(&state, &RenderContext::width(80, &theme));
        assert_eq!(lines.len(), 3);
        assert!(!lines.iter().any(|line| line.text.contains("Alt+Up")));
        assert!(lines[1].text.contains("Cooking..."));
        state.features = crate::interactive::assembly::InteractiveComponents::gateway().features();
        state.queued_submissions.push_back(QueuedSubmissionView {
            submission_id: "gateway-queued".into(),
            prompt: "remote input".into(),
            display: "remote input".into(),
            editor_prompt: "remote input".into(),
            dispatch: SubmissionDispatch::Steer,
        });
        let lines = render(&state, &RenderContext::width(80, &theme));
        assert!(lines.iter().any(|line| line.text.contains("remote input")));
        assert!(!lines.iter().any(|line| line.text.contains("Alt+Up")));
    }

    #[test]
    fn queued_multiline_inputs_keep_one_row_and_one_spinner() {
        let theme = Theme::default();
        for dispatch in [SubmissionDispatch::Steer, SubmissionDispatch::FollowUp] {
            for display in [
                "first\nsecond",
                "first\r\nsecond",
                "first\rsecond",
                "first\tsecond",
            ] {
                let mut state = UiState::default();
                state.features.queue_editing = true;
                state.conversation.project_main_run_started();
                state.queued_submissions.push_back(QueuedSubmissionView {
                    submission_id: "queued".into(),
                    prompt: display.into(),
                    display: display.into(),
                    editor_prompt: display.into(),
                    dispatch,
                });
                for width in [0, 12, 80] {
                    let lines = render(&state, &RenderContext::width(width, &theme));
                    assert_eq!(lines.len(), 6);
                    assert!(
                        lines
                            .iter()
                            .all(|line| !line.text.chars().any(char::is_control))
                    );
                    if width == 80 {
                        assert!(lines[1].text.contains("first second"));
                        assert_eq!(
                            lines
                                .iter()
                                .filter(|line| line.text.contains("Cooking..."))
                                .count(),
                            1
                        );
                    }
                }
                assert_eq!(state.queued_submissions[0].prompt, display);
                assert_eq!(state.queued_submissions[0].editor_prompt, display);
            }
        }
    }

    #[test]
    fn status_is_hidden_when_idle_and_bounded_when_active() {
        for frame in [0, 1, SPINNER_FRAMES.len(), usize::MAX] {
            for width in 0..=80 {
                let idle = RunStatusView {
                    active: false,
                    frame,
                    label: None,
                };
                assert!(idle.render(width).is_empty());
                let active = RunStatusView {
                    active: true,
                    frame,
                    label: None,
                };
                let lines = active.render(width);
                assert_eq!(lines.len(), 2);
                assert!(
                    lines
                        .iter()
                        .all(|line| display_width(&line.text) <= usize::from(width))
                );
                if width == 80 {
                    assert_eq!(
                        lines[1].text.trim_end(),
                        format!(
                            "{} Cooking...",
                            SPINNER_FRAMES[frame % SPINNER_FRAMES.len()]
                        )
                    );
                }
            }
        }
    }
}
