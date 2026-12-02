mod history;
mod image;
mod line;
mod markdown;
mod overlay;
mod renderer;
pub mod text;
mod theme;

pub use history::{HistoryBudget, HistoryFootprint, HistorySnapshot};
pub(crate) use history::{HistoryMeasure, resident_lines_bytes};
pub use image::{ImageProtocol, TerminalImage};
pub use line::{StyledLine, StyledSegment};
pub use markdown::render_markdown;
pub(crate) use markdown::{IncrementalMarkdownState, MarkdownTail, render_markdown_tail};
pub use overlay::{OverlayLayer, render_overlay_layers};
pub(crate) use renderer::{AlternateRenderer, append_scrollback};
pub use renderer::{
    Cursor, Frame, Overlay, OverlayAnchor, OverlayFrame, OverlayMargin, OverlayOptions,
    OverlaySize, RenderProgress, RenderState, TuiRenderer, resolve_overlay_frame,
};
pub use theme::{Theme, ThemeColor};
