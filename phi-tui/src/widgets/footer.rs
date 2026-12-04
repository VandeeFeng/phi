use crate::text::{display_width, truncate};
use crate::{RenderContext, StyledLine, StyledSegment, ThemeColor, Widget};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FooterAlign {
    Left,
    Right,
}

#[derive(Debug, Clone)]
pub struct FooterSection {
    pub text: StyledLine,
    pub align: FooterAlign,
}

#[derive(Debug, Clone)]
pub struct FooterLine {
    pub sections: Vec<FooterSection>,
}

#[derive(Debug, Clone, Default)]
pub struct Footer {
    pub lines: Vec<FooterLine>,
}

impl Widget for Footer {
    type Action = ();

    fn render(&self, context: &RenderContext<'_>) -> Vec<StyledLine> {
        let width = usize::from(context.area.width);
        self.lines
            .iter()
            .map(|line| render_line(line, width))
            .collect()
    }
}

fn render_line(line: &FooterLine, width: usize) -> StyledLine {
    const MIN_PADDING: usize = 2;
    let left = join_sections(line, FooterAlign::Left);
    let left_width = display_width(&left.text);
    let available_right = width.saturating_sub(left_width + MIN_PADDING);
    if available_right == 0 {
        return left.fit(width as u16);
    }

    let right = join_sections(line, FooterAlign::Right);
    let right_width = display_width(&truncate(&right.text, available_right));
    if right_width == 0 {
        return left.fit(width as u16);
    }

    let padding = width - left_width - right_width;
    let mut segments = left.segments;
    segments.push(StyledSegment::new(" ".repeat(padding), ThemeColor::Dim));
    segments.extend(right.fit(right_width as u16).segments);
    StyledLine::rich_segments(segments).fit(width as u16)
}

fn join_sections(line: &FooterLine, align: FooterAlign) -> StyledLine {
    let mut segments = Vec::new();
    for section in line
        .sections
        .iter()
        .filter(|section| section.align == align && !section.text.text.is_empty())
    {
        if !segments.is_empty() {
            segments.push(StyledSegment::new("  ", ThemeColor::Dim));
        }
        if section.text.segments.is_empty() {
            segments.push(StyledSegment::new(&section.text.text, section.text.fg));
        } else {
            segments.extend(section.text.segments.iter().cloned());
        }
    }
    StyledLine::rich_segments(segments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_right_section_when_space_is_limited() {
        let footer = Footer {
            lines: vec![FooterLine {
                sections: vec![
                    FooterSection {
                        text: StyledLine::new("abcdef", ThemeColor::Dim),
                        align: FooterAlign::Left,
                    },
                    FooterSection {
                        text: StyledLine::new("uvwxyz", ThemeColor::Dim),
                        align: FooterAlign::Right,
                    },
                ],
            }],
        };

        let lines = footer.render(&RenderContext::new(
            crate::RenderArea::width(10),
            &crate::Theme::default(),
        ));

        assert_eq!(lines[0].text, "abcdef  uv");
    }
}
