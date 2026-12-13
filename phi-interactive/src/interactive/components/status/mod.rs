use phi_tui::{
    RenderContext, StyledLine, StyledSegment, ThemeColor,
    text::{display_width, truncate},
};

use crate::interactive::state::UiState;

mod workflow;

pub(in crate::interactive) use workflow::{WorkflowRefresh, WorkflowStatusView};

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
    if state.compacting {
        lines.push(StyledLine::new("Compacting... (esc to cancel)", ThemeColor::Accent).fit(width));
    }
    lines.push(StyledLine::new(String::new(), ThemeColor::Default).fit(width));
    lines
}

fn render_queued_submissions(state: &UiState, width: u16) -> Vec<StyledLine> {
    use phi_sdk::turn::SubmissionDispatch;

    if state.queued_submissions.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![StyledLine::new(String::new(), ThemeColor::Default).fit(width)];
    for input in state.queued_in_dispatch_order() {
        let label = match input.dispatch {
            SubmissionDispatch::Steer => "steer",
            SubmissionDispatch::FollowUp => "follow-up",
        };
        let display = input
            .display
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(
            StyledLine::new(format!("[{label} queued] {display}"), ThemeColor::Muted).fit(width),
        );
    }
    if state.features.queue_editing
        && let Some(label) = super::super::keybindings::shortcut_hint(
            state.runtime.key_bindings(),
            phi_tui::InputContext::Editor,
            super::input::UiAction::EditQueuedMessages,
        )
    {
        lines.push(
            StyledLine::new(
                format!("↳ {label} to edit all queued messages"),
                ThemeColor::Dim,
            )
            .fit(width),
        );
    }
    lines
}

#[derive(Debug, Clone)]
pub(in crate::interactive) struct RunStatusView {
    pub(in crate::interactive) active: bool,
    pub(in crate::interactive) frame: usize,
    pub(in crate::interactive) label: Option<String>,
    pub(in crate::interactive) compact_label: Option<String>,
}

impl RunStatusView {
    pub(in crate::interactive) fn render(&self, width: u16) -> Vec<StyledLine> {
        let Some(label) = self.label_segments(usize::from(width)) else {
            return Vec::new();
        };
        vec![
            StyledLine::new(String::new(), ThemeColor::Default).fit(width),
            StyledLine::rich_segments(label).fit(width),
        ]
    }

    pub(super) fn label_segments(&self, width: usize) -> Option<[StyledSegment; 2]> {
        if !self.active {
            return None;
        }
        let spinner = SPINNER_FRAMES[self.frame % SPINNER_FRAMES.len()];
        let mut label = self.label.as_deref().unwrap_or("Cooking");
        let room = width.saturating_sub(display_width(spinner) + 1);
        if display_width(label) > room {
            label = self.compact_label.as_deref().unwrap_or(label);
        }
        let label = truncate(label, room);
        let label = if label.is_empty() {
            label
        } else {
            format!(" {label}")
        };
        Some([
            StyledSegment::new(truncate(spinner, width), ThemeColor::Accent),
            StyledSegment::new(label, ThemeColor::Muted),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive::state::QueuedSubmissionView;
    use phi_sdk::turn::SubmissionDispatch;
    use phi_tui::{NotifyKind, Theme};

    #[test]
    fn status_shows_queue_without_run_or_history() {
        let mut state = UiState::default();
        state.features.queue_editing = true;
        state.notify(NotifyKind::Info, "history notice");
        let theme = Theme::default();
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
            assert_eq!(lines.len(), 5);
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
                assert!(!lines.iter().any(|line| line.text.contains("Cooking")));
            }
        }
        assert_eq!(state.queued_submissions.len(), 2);
        assert!(state.conversation.blocks.last().unwrap().view_notice);
        state.queued_submissions.clear();
        let lines = render(&state, &RenderContext::width(80, &theme));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].text.trim().is_empty());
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
    fn queued_multiline_inputs_keep_one_row() {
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
                state.queued_submissions.push_back(QueuedSubmissionView {
                    submission_id: "queued".into(),
                    prompt: display.into(),
                    display: display.into(),
                    editor_prompt: display.into(),
                    dispatch,
                });
                for width in [0, 12, 80] {
                    let lines = render(&state, &RenderContext::width(width, &theme));
                    assert_eq!(lines.len(), 4);
                    assert!(
                        lines
                            .iter()
                            .all(|line| !line.text.chars().any(char::is_control))
                    );
                    if width == 80 {
                        assert!(lines[1].text.contains("first second"));
                    }
                }
                assert_eq!(state.queued_submissions[0].prompt, display);
                assert_eq!(state.queued_submissions[0].editor_prompt, display);
            }
        }
    }
}
