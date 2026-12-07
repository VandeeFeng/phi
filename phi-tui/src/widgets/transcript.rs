use std::{
    ops::{Deref, Range},
    sync::Arc,
};

use super::diff::DiffView;
use crate::{NotifyMessage, StyledLine, StyledSegment, TerminalImage, ThemeColor};

mod render;
mod viewport;

pub use render::{MaterializedTranscript, TranscriptRenderRequest, TranscriptTail};
pub use viewport::{TranscriptHit, TranscriptViewport};

#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub groups: Vec<TranscriptGroup>,
    pub expansion_key_hint: Option<String>,
}

impl Transcript {
    pub fn has_collapsed_blocks(&self) -> bool {
        self.groups
            .iter()
            .flat_map(|group| &group.blocks)
            .any(|block| block.is_collapsible() && !block.is_expanded())
    }

    pub fn set_all_expanded(&mut self, expanded: bool) -> bool {
        let mut changed = false;
        for block in self.groups.iter_mut().flat_map(|group| &mut group.blocks) {
            changed |= block.set_expanded(expanded);
        }
        changed
    }

    pub fn toggle_all_expansions(&mut self) -> bool {
        let expanded = self.has_collapsed_blocks();
        self.set_all_expanded(expanded)
    }
}

#[derive(Debug, Clone)]
pub struct TranscriptGroup {
    pub role: BlockRole,
    pub blocks: Vec<TranscriptBlock>,
}

impl TranscriptGroup {
    pub fn new(role: BlockRole, blocks: Vec<TranscriptBlock>) -> Self {
        Self { role, blocks }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputLink {
    /// Byte range of the link label in the tool input.
    pub range: Range<usize>,
    pub uri: String,
}

#[derive(Debug, Clone)]
pub struct TranscriptBlock {
    pub title: String,
    pub title_suffix: Vec<StyledSegment>,
    pub input: Option<String>,
    pub input_link: Option<InputLink>,
    pub body: BlockBody,
    pub output_notice: Option<(String, ThemeColor)>,
    pub footer: Option<StyledLine>,
    pub expansion: BlockExpansion,
    pub output_preview: OutputPreview,
    /// Caller-supplied prefix for output and disclosure summary rows.
    pub detail_prefix: Option<String>,
    /// Formats the hidden-row count and optional expand key. `None` omits the summary.
    pub disclosure_summary: Option<fn(usize, Option<&str>) -> StyledSegment>,
    pub output_gap: bool,
    pub status: BlockStatus,
    pub indent: usize,
}

impl TranscriptBlock {
    fn with_body(body: BlockBody) -> Self {
        Self {
            title: String::new(),
            title_suffix: Vec::new(),
            input: None,
            input_link: None,
            body,
            output_notice: None,
            footer: None,
            expansion: BlockExpansion::Fixed,
            output_preview: OutputPreview::Summary,
            detail_prefix: None,
            disclosure_summary: None,
            output_gap: false,
            status: BlockStatus::Idle,
            indent: 0,
        }
    }

    pub fn text(text: impl Into<BlockText>) -> Self {
        Self::with_body(BlockBody::Text(text.into()))
    }

    pub fn collapsible_text(text: impl Into<BlockText>) -> Self {
        Self {
            expansion: BlockExpansion::Expanded,
            ..Self::text(text)
        }
    }

    pub fn image(image: ImageBlock) -> Self {
        Self::with_body(BlockBody::Image(image))
    }

    pub fn output(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            expansion: BlockExpansion::Collapsed,
            status: BlockStatus::Running,
            ..Self::with_body(BlockBody::Output(String::new().into()))
        }
    }

    pub fn with_detail_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.detail_prefix = Some(prefix.into());
        self
    }

    pub fn with_disclosure_summary(
        mut self,
        format: fn(usize, Option<&str>) -> StyledSegment,
    ) -> Self {
        self.disclosure_summary = Some(format);
        self
    }

    pub fn is_collapsible(&self) -> bool {
        self.expansion != BlockExpansion::Fixed
    }

    pub fn is_expanded(&self) -> bool {
        self.expansion != BlockExpansion::Collapsed
    }

    pub fn set_expanded(&mut self, expanded: bool) -> bool {
        if !self.is_collapsible() {
            return false;
        }
        let expansion = if expanded {
            BlockExpansion::Expanded
        } else {
            BlockExpansion::Collapsed
        };
        let changed = self.expansion != expansion;
        self.expansion = expansion;
        changed
    }

    pub fn toggle_expansion(&mut self) -> bool {
        if !self.is_collapsible() {
            return false;
        }
        self.set_expanded(!self.is_expanded())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockExpansion {
    Fixed,
    Collapsed,
    Expanded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputPreview {
    Summary,
    Tail,
    Excerpt(Option<(usize, String)>),
}

#[derive(Debug, Clone)]
pub enum BlockBody {
    Text(BlockText),
    Image(ImageBlock),
    Notify(NotifyMessage),
    Styled(Vec<StyledLine>),
    Prompt(String),
    Thinking(BlockText),
    Output(BlockText),
    OutputSections(Vec<OutputSection>),
    Group(BlockText),
    Diff(DiffView),
    Log(String),
}

#[derive(Debug, Clone)]
pub struct OutputSection {
    pub text: BlockText,
    pub preview_chars: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum BlockText {
    Mutable(String),
    Shared(Arc<str>),
}

impl BlockText {
    pub fn shared(text: Arc<str>) -> Self {
        Self::Shared(text)
    }

    pub fn append(&mut self, text: &str) {
        match self {
            Self::Mutable(content) => content.push_str(text),
            Self::Shared(content) => {
                let mut mutable = content.to_string();
                mutable.push_str(text);
                *self = Self::Mutable(mutable);
            }
        }
    }
}

impl Deref for BlockText {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Mutable(text) => text,
            Self::Shared(text) => text,
        }
    }
}

impl PartialEq<str> for BlockText {
    fn eq(&self, other: &str) -> bool {
        &**self == other
    }
}

impl PartialEq<&str> for BlockText {
    fn eq(&self, other: &&str) -> bool {
        &**self == *other
    }
}

impl From<String> for BlockText {
    fn from(text: String) -> Self {
        Self::Mutable(text)
    }
}

impl From<&str> for BlockText {
    fn from(text: &str) -> Self {
        Self::Mutable(text.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct ImageBlock {
    pub image: Option<TerminalImage>,
    pub fallback: String,
}

impl ImageBlock {
    pub fn terminal(image: TerminalImage) -> Self {
        let fallback = image.fallback();
        Self {
            image: Some(image),
            fallback,
        }
    }

    pub fn fallback(text: impl Into<String>) -> Self {
        Self {
            image: None,
            fallback: text.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockRole {
    User,
    Assistant,
    System,
    Event,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockStatus {
    Idle,
    Running,
    Success,
    Error,
}

#[derive(Debug, Clone, Copy)]
pub struct TranscriptBlockView<'a> {
    pub id: u64,
    pub layout_revision: u64,
    /// Changes only when text is replaced; append-only growth keeps the same epoch.
    pub content_epoch: u64,
    pub role: BlockRole,
    pub starts_group: bool,
    pub block: &'a TranscriptBlock,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_toggles_all_collapsible_blocks() {
        let mut transcript = Transcript {
            groups: vec![TranscriptGroup::new(
                BlockRole::User,
                vec![
                    TranscriptBlock::text("hello"),
                    TranscriptBlock::output("tool"),
                ],
            )],
            expansion_key_hint: None,
        };

        assert!(transcript.toggle_all_expansions());
        assert!(
            transcript.groups[0]
                .blocks
                .iter()
                .all(TranscriptBlock::is_expanded)
        );
        assert!(transcript.toggle_all_expansions());
        assert!(transcript.groups[0].blocks[0].is_expanded());
        assert!(!transcript.groups[0].blocks[1].is_expanded());
    }
}

#[cfg(test)]
fn styled_block(text: &str) -> TranscriptBlock {
    TranscriptBlock {
        title: String::new(),
        title_suffix: Vec::new(),
        input: None,
        input_link: None,
        body: BlockBody::Styled(vec![StyledLine::new(text, crate::ThemeColor::Default)]),
        output_notice: None,
        footer: None,
        expansion: BlockExpansion::Fixed,
        output_preview: OutputPreview::Summary,
        detail_prefix: None,
        disclosure_summary: None,
        output_gap: false,
        status: BlockStatus::Idle,
        indent: 0,
    }
}

#[cfg(test)]
fn transcript_items(
    blocks: &[TranscriptBlock],
) -> impl DoubleEndedIterator<Item = TranscriptBlockView<'_>> {
    blocks
        .iter()
        .enumerate()
        .map(|(index, block)| transcript_item(index as u64, block))
}

#[cfg(test)]
fn transcript_item(id: u64, block: &TranscriptBlock) -> TranscriptBlockView<'_> {
    TranscriptBlockView {
        id,
        layout_revision: 0,
        content_epoch: 0,
        role: BlockRole::Event,
        starts_group: true,
        block,
    }
}

#[cfg(test)]
fn line_texts(lines: &[StyledLine]) -> Vec<&str> {
    lines.iter().map(|line| line.text.trim_end()).collect()
}
