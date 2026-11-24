use std::io::Cursor;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU32, Ordering},
};

use base64::Engine;
use image::GenericImageView;

const DEFAULT_MAX_WIDTH: u16 = 60;
const DEFAULT_CELL_PIXELS: (f64, f64) = (9.0, 18.0);
const KITTY_CHUNK_SIZE: usize = 4096;
const MAX_IMAGE_DIMENSION: u32 = 16_384;
const MAX_IMAGE_ALLOCATION: u64 = 256 * 1024 * 1024;

static NEXT_IMAGE_ID: AtomicU32 = AtomicU32::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProtocol {
    Kitty,
    Iterm2,
}

#[derive(Debug, Clone)]
pub struct TerminalImage {
    inner: Arc<TerminalImageData>,
    max_width: u16,
    max_height: Option<u16>,
}

impl PartialEq for TerminalImage {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
            && self.max_width == other.max_width
            && self.max_height == other.max_height
    }
}

impl Eq for TerminalImage {}

#[derive(Debug)]
struct TerminalImageData {
    id: u32,
    source_base64: String,
    source_is_png: bool,
    kitty_png: OnceLock<Option<String>>,
    mime_type: String,
    width_px: u32,
    height_px: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageCellSize {
    pub(crate) columns: u16,
    pub(crate) rows: u16,
}

impl TerminalImage {
    pub fn from_base64(data: &str, mime_type: &str) -> anyhow::Result<Self> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|error| anyhow::anyhow!("invalid image Base64: {error}"))?;
        let (width_px, height_px) = decode_image(&bytes)
            .map_err(|error| anyhow::anyhow!("invalid {mime_type} image: {error}"))?
            .dimensions();
        Ok(Self {
            inner: Arc::new(TerminalImageData {
                id: NEXT_IMAGE_ID.fetch_add(1, Ordering::Relaxed).max(1),
                source_base64: data.to_owned(),
                source_is_png: bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                kitty_png: OnceLock::new(),
                mime_type: mime_type.to_string(),
                width_px,
                height_px,
            }),
            max_width: DEFAULT_MAX_WIDTH,
            max_height: None,
        })
    }

    pub fn with_max_size(mut self, width: u16, height: Option<u16>) -> Self {
        self.max_width = width.max(1);
        self.max_height = height.map(|height| height.max(1));
        self
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.inner.width_px, self.inner.height_px)
    }

    pub(crate) fn id(&self) -> u32 {
        self.inner.id
    }

    pub(crate) fn encoded_len(&self) -> usize {
        let cached = self.inner.kitty_png.get().and_then(Option::as_ref);
        self.inner.source_base64.len() + cached.map_or(0, String::len)
    }

    fn kitty_base64(&self) -> Option<&str> {
        if self.inner.source_is_png {
            return Some(&self.inner.source_base64);
        }
        self.inner
            .kitty_png
            .get_or_init(|| {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(&self.inner.source_base64)
                    .ok()?;
                let image = decode_image(&bytes).ok()?;
                let mut png = Cursor::new(Vec::new());
                image.write_to(&mut png, image::ImageFormat::Png).ok()?;
                Some(base64::engine::general_purpose::STANDARD.encode(png.into_inner()))
            })
            .as_deref()
    }

    pub(crate) fn cell_size(
        &self,
        available_width: u16,
        protocol: Option<ImageProtocol>,
        cell_pixels: Option<(f64, f64)>,
    ) -> ImageCellSize {
        calculate_cell_size(
            self.dimensions(),
            available_width.min(self.max_width).max(1),
            self.max_height,
            cell_pixels.unwrap_or(DEFAULT_CELL_PIXELS),
            protocol,
        )
    }

    pub(crate) fn fallback(&self) -> String {
        format!(
            "[Image: {} {}x{}]",
            self.inner.mime_type, self.inner.width_px, self.inner.height_px
        )
    }
}

fn decode_image(bytes: &[u8]) -> image::ImageResult<image::DynamicImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_ALLOCATION);
    reader.limits(limits);
    reader.decode()
}

pub(crate) fn detect_image_protocol() -> Option<ImageProtocol> {
    if std::env::var_os("TMUX").is_some()
        || env_lower("TERM")
            .is_some_and(|term| term.starts_with("tmux") || term.starts_with("screen"))
    {
        return None;
    }
    let term_program = env_lower("TERM_PROGRAM").unwrap_or_default();
    let term = env_lower("TERM").unwrap_or_default();
    if std::env::var_os("KITTY_WINDOW_ID").is_some()
        || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
        || std::env::var_os("WEZTERM_PANE").is_some()
        || std::env::var_os("WARP_SESSION_ID").is_some()
        || std::env::var_os("WARP_TERMINAL_SESSION_UUID").is_some()
        || matches!(
            term_program.as_str(),
            "kitty" | "ghostty" | "wezterm" | "warpterminal"
        )
        || term.contains("ghostty")
    {
        return Some(ImageProtocol::Kitty);
    }
    if std::env::var_os("ITERM_SESSION_ID").is_some() || term_program == "iterm.app" {
        return Some(ImageProtocol::Iterm2);
    }
    None
}

pub(crate) fn encode_kitty(image: &TerminalImage, size: ImageCellSize) -> Option<String> {
    let params = format!(
        "a=T,f=100,q=2,C=1,c={},r={},i={}",
        size.columns,
        size.rows,
        image.id()
    );
    let payload = image.kitty_base64()?;
    let chunks = payload.as_bytes().chunks(KITTY_CHUNK_SIZE);
    let chunk_count = chunks.len();
    if chunk_count == 1 {
        return Some(format!("\x1b_G{params};{payload}\x1b\\"));
    }
    Some(
        chunks
            .enumerate()
            .map(|(index, chunk)| {
                let more = usize::from(index + 1 < chunk_count);
                let prefix = if index == 0 {
                    format!("\x1b_G{params},m={more};")
                } else {
                    format!("\x1b_Gm={more};")
                };
                format!("{prefix}{}\x1b\\", String::from_utf8_lossy(chunk))
            })
            .collect(),
    )
}

pub(crate) fn encode_iterm2(image: &TerminalImage, size: ImageCellSize) -> String {
    format!(
        "\x1b]1337;File=inline=1;width={};height=auto;preserveAspectRatio=1:{}\x07",
        size.columns, image.inner.source_base64
    )
}

pub(crate) fn delete_kitty_image(id: u32) -> String {
    format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

pub(crate) fn read_cell_pixels() -> (f64, f64) {
    terminal_cell_pixels(crossterm::terminal::window_size().ok())
}

fn terminal_cell_pixels(window: Option<crossterm::terminal::WindowSize>) -> (f64, f64) {
    match window {
        Some(window)
            if ![window.width, window.height, window.columns, window.rows].contains(&0) =>
        {
            (
                f64::from(window.width) / f64::from(window.columns),
                f64::from(window.height) / f64::from(window.rows),
            )
        }
        _ => DEFAULT_CELL_PIXELS,
    }
}

fn calculate_cell_size(
    (width, height): (u32, u32),
    max_width: u16,
    max_height: Option<u16>,
    (cell_width, cell_height): (f64, f64),
    protocol: Option<ImageProtocol>,
) -> ImageCellSize {
    let width = f64::from(width);
    let height = f64::from(height);
    let max_height = max_height
        .unwrap_or_else(|| (f64::from(max_width) * cell_width / cell_height).ceil() as u16);
    let width_scale = f64::from(max_width) * cell_width / width;
    let height_scale = f64::from(max_height) * cell_height / height;
    let scale = width_scale.min(height_scale);
    let mut columns = ((width * scale / cell_width).ceil() as u16).clamp(1, max_width);
    let mut rows = ((height * scale / cell_height).ceil() as u16).clamp(1, max_height);
    if protocol == Some(ImageProtocol::Kitty) {
        if width_scale <= height_scale {
            let ideal_rows = f64::from(columns) * cell_width * height / (width * cell_height);
            rows = less_distorted_count(rows, ideal_rows);
        } else {
            let ideal_cols = f64::from(rows) * cell_height * width / (height * cell_width);
            columns = less_distorted_count(columns, ideal_cols);
        }
    }
    ImageCellSize { columns, rows }
}

fn less_distorted_count(upper: u16, ideal: f64) -> u16 {
    let distortion = |count: u16| {
        let count = f64::from(count);
        (count / ideal).max(ideal / count)
    };
    if upper > 1 && distortion(upper - 1) < distortion(upper) {
        upper - 1
    } else {
        upper
    }
}

fn env_lower(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|value| value.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_image_is_normalized_with_dimensions() {
        let image = TerminalImage::from_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
            "image/png",
        )
        .unwrap();

        assert_eq!(image.dimensions(), (1, 1));
    }

    #[test]
    fn only_kitty_transcodes_jpeg_to_png() {
        let mut jpeg = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(4, 2)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let source = base64::engine::general_purpose::STANDARD.encode(jpeg.into_inner());
        let image = TerminalImage::from_base64(&source, "image/jpeg").unwrap();
        let size = ImageCellSize {
            columns: 4,
            rows: 1,
        };

        let iterm = encode_iterm2(&image, size);
        assert!(iterm.ends_with(&format!(":{source}\x07")));
        assert_eq!(image.encoded_len(), source.len());

        let kitty = encode_kitty(&image, size).unwrap();
        let (_, payload) = kitty
            .strip_suffix("\x1b\\")
            .unwrap()
            .split_once(';')
            .unwrap();
        let png = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .unwrap();
        assert_eq!(image::guess_format(&png).unwrap(), image::ImageFormat::Png);
        assert_eq!(decode_image(&png).unwrap().dimensions(), image.dimensions());
        assert_eq!(image.encoded_len(), source.len() + payload.len());
    }

    #[test]
    fn terminal_pixels_and_kitty_rounding_control_image_footprint() {
        let pixels = terminal_cell_pixels(Some(crossterm::terminal::WindowSize {
            columns: 80,
            rows: 30,
            width: 800,
            height: 600,
        }));
        for (image, max_height, iterm, kitty) in [
            ((100, 21), None, (20, 3), (20, 2)),
            ((21, 100), Some(5), (3, 5), (2, 5)),
            ((100, 100), None, (20, 10), (20, 10)),
        ] {
            for (protocol, expected) in [
                (ImageProtocol::Iterm2, iterm),
                (ImageProtocol::Kitty, kitty),
            ] {
                let size = calculate_cell_size(image, 20, max_height, pixels, Some(protocol));
                assert_eq!((size.columns, size.rows), expected);
            }
        }
        assert_eq!(terminal_cell_pixels(None), DEFAULT_CELL_PIXELS);
        assert_eq!(
            terminal_cell_pixels(Some(crossterm::terminal::WindowSize {
                columns: 80,
                rows: 24,
                width: 0,
                height: 0,
            })),
            DEFAULT_CELL_PIXELS
        );
    }
}
