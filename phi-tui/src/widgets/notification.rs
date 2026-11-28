use crate::text::wrap;
use crate::{RenderContext, StyledLine, ThemeColor, Widget};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyMessage {
    pub kind: NotifyKind,
    pub message: String,
    show_label: bool,
}

impl NotifyMessage {
    pub fn new(kind: NotifyKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            show_label: true,
        }
    }

    pub fn without_label(mut self) -> Self {
        self.show_label = false;
        self
    }

    pub(super) fn appearance(&self) -> (&'static str, ThemeColor) {
        let (label, color) = match self.kind {
            NotifyKind::Info => ("", ThemeColor::Dim),
            NotifyKind::Success => ("", ThemeColor::Success),
            NotifyKind::Warning => ("Warning:", ThemeColor::Warning),
            NotifyKind::Error => ("Error:", ThemeColor::Error),
        };
        (if self.show_label { label } else { "" }, color)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Notification {
    pub message: Option<NotifyMessage>,
}

impl Widget for Notification {
    type Action = ();

    fn render(&self, context: &RenderContext<'_>) -> Vec<StyledLine> {
        let area = context.area;
        let width = area.width;
        let Some(message) = &self.message else {
            return Vec::new();
        };
        let text = message.message.trim();
        if text.is_empty() {
            return Vec::new();
        }

        let (label, color) = message.appearance();
        let label_width = if label.is_empty() { 0 } else { label.len() + 1 };
        let body_width = (width as usize).saturating_sub(label_width).max(8);
        let mut lines = vec![StyledLine::new(String::new(), ThemeColor::Default).fit(width)];

        for (index, line) in wrap(text, body_width).into_iter().enumerate() {
            let rendered = if label.is_empty() {
                line
            } else if index == 0 {
                format!("{label} {line}")
            } else {
                format!("{}{line}", " ".repeat(label_width))
            };
            lines.push(StyledLine::new(rendered, color).fit(width));
        }

        lines
    }
}
