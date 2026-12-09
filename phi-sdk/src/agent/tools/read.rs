use rig::tool::Tool;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::agent::tools::{ReadArgs, ToolError, check_perm_path, resolve_tool_path};
use crate::config::ImageResizeLimits;
use crate::core::event::ToolResultDetails;
use crate::permission::runtime::PermissionRuntime;
use crate::tools::ScriptToolResult;
use crate::transcript::ImageSource;
use crate::utils::image::{prepare_read_image, read_image_format};

const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const IMAGE_PROBE_BYTES: u64 = 32;
const TEXT_CHUNK_BYTES: usize = 8 * 1024;
const MAX_READ_LINES: usize = 2000;
const MAX_READ_BYTES: usize = 50 * 1024;

pub struct ReadTool {
    pub permission: Option<PermissionRuntime>,
    working_dir: std::path::PathBuf,
    image_resize: Option<ImageResizeLimits>,
}

impl ReadTool {
    pub fn new(
        permission: Option<PermissionRuntime>,
        working_dir: std::path::PathBuf,
        image_resize: Option<ImageResizeLimits>,
    ) -> Self {
        Self {
            permission,
            working_dir,
            image_resize,
        }
    }

    pub(in crate::agent) fn script_output_schema() -> serde_json::Value {
        serde_json::json!({
            "anyOf": [
                { "type": "string" },
                {
                    "type": "object",
                    "properties": {
                        "type": { "const": "image" },
                        "data": { "type": "string" },
                        "mimeType": { "type": "string" },
                        "note": { "type": "string" }
                    },
                    "required": ["type", "data", "mimeType", "note"]
                }
            ]
        })
    }
}

impl Tool for ReadTool {
    const NAME: &'static str = "Read";

    type Error = ToolError;
    type Args = ReadArgs;
    type Output = String;

    fn description(&self) -> String {
        format!(
            "Read a file. Images (PNG, JPEG, GIF, WebP, BMP) are returned as attachments. Text output is capped at {MAX_READ_LINES} lines or {} KiB, whichever comes first. Use offset and limit for large files.",
            MAX_READ_BYTES / 1024
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the file to read (relative or absolute)" },
                "offset": { "type": "integer", "description": "Line number to start from (1-indexed)" },
                "limit": { "type": "integer", "description": "Maximum number of lines to read" }
            },
            "required": ["path"]
        })
    }

    fn map_error(&self, error: ToolError) -> rig::tool::ToolExecutionError {
        error.into_file_feedback()
    }

    async fn call(
        &self,
        context: &mut rig::tool::ToolContext,
        mut args: ReadArgs,
    ) -> Result<String, ToolError> {
        args.path = resolve_tool_path(&self.working_dir, Some(&args.path))
            .to_string_lossy()
            .into_owned();
        check_perm_path(&self.permission, "read", &args.path).await?;

        let mut file = tokio::fs::File::open(&args.path)
            .await
            .map_err(|error| ToolError::Msg(format!("Could not open '{}': {error}", args.path)))?;
        let read_error = |error: std::io::Error| {
            ToolError::Msg(format!("Could not read '{}': {error}", args.path))
        };
        let mut bytes = Vec::new();
        (&mut file)
            .take(IMAGE_PROBE_BYTES)
            .read_to_end(&mut bytes)
            .await
            .map_err(read_error)?;
        let probe = match std::str::from_utf8(&bytes) {
            Err(error) if error.error_len().is_none() => &bytes[..error.valid_up_to()],
            _ => &bytes,
        };
        let format = if read_image_format(probe).is_some() {
            (&mut file)
                .take(MAX_IMAGE_BYTES + 1 - bytes.len() as u64)
                .read_to_end(&mut bytes)
                .await
                .map_err(read_error)?;
            if bytes.len() as u64 > MAX_IMAGE_BYTES {
                return Err(ToolError::Msg("Image too large. Max 10 MiB.".into()));
            }
            read_image_format(&bytes)
        } else {
            None
        };

        if let Some(format) = format {
            let resize = self.image_resize;
            let image =
                tokio::task::spawn_blocking(move || prepare_read_image(&bytes, format, resize))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
                    .map_err(|error| ToolError::Msg(format!("Could not prepare image: {error}")))?;
            let (width, height) = image.size;
            let mut info = format!(
                "Image: {} ({}, {width}x{height})",
                args.path, image.mime_type
            );
            if image.original_size != image.size {
                let (original_width, original_height) = image.original_size;
                let scale_x = f64::from(original_width) / f64::from(width);
                let scale_y = f64::from(original_height) / f64::from(height);
                info.push_str(&format!(
                    "\n[Resized from {original_width}x{original_height} to {width}x{height}; multiply coordinates by x={scale_x:.6}, y={scale_y:.6} to map to the original image.]"
                ));
            }
            context
                .insert_result(ScriptToolResult(serde_json::json!({
                    "type": "image",
                    "data": image.data,
                    "mimeType": image.mime_type,
                    "note": info,
                })))
                .map_err(|error| ToolError::Msg(error.to_string()))?;
            context
                .insert_result(ToolResultDetails {
                    images: vec![ImageSource::Base64 {
                        data: image.data.into(),
                        mime_type: image.mime_type.into(),
                    }],
                    ..Default::default()
                })
                .map_err(|error| ToolError::Msg(error.to_string()))?;
            return Ok(info);
        }

        let text = std::io::Cursor::new(bytes).chain(file);
        let offset = args.offset.unwrap_or(1).max(1) - 1;
        let limit = args
            .limit
            .unwrap_or(MAX_READ_LINES)
            .clamp(1, MAX_READ_LINES);
        let page = TextPage::scan(text, offset, limit).await?;
        let total_lines = page.total_lines;
        let start_line = offset + 1;
        if offset >= total_lines && total_lines > 0 {
            return Err(ToolError::Msg(format!(
                "Offset {start_line} is beyond end of file ({total_lines} lines total)."
            )));
        }
        if let Some(bytes) = page.oversized_first_line {
            let preview = shlex::try_quote(&args.path).map_or_else(
                |_| String::new(),
                |path| {
                    format!(" Preview with Bash: `sed -n '{start_line}p;{start_line}q' {path} | head -c {MAX_READ_BYTES}`.")
                },
            );
            let continuation = if start_line < total_lines {
                format!(
                    " Use offset={} to continue after this line.",
                    start_line + 1
                )
            } else {
                String::new()
            };
            return Ok(format!(
                "[Line {start_line} is {bytes} bytes and exceeds the {} KiB page limit. It was not returned.{preview}{continuation}]",
                MAX_READ_BYTES / 1024
            ));
        }
        if page.lines.is_empty() {
            return Ok("[File is empty.]".to_owned());
        }
        let end = offset + page.lines.len();

        let number_width = end.to_string().len();
        let mut excerpt = page
            .lines
            .iter()
            .enumerate()
            .map(|(index, line)| {
                format!(
                    "{:>width$}  {}",
                    start_line + index,
                    line,
                    width = number_width
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        if end < total_lines {
            excerpt.push_str(&format!(
                "\n\n[{} more lines in file. Use offset={} to continue.]",
                total_lines - end,
                end + 1
            ));
        }
        Ok(excerpt)
    }
}

#[derive(Default)]
struct TextPage {
    lines: Vec<String>,
    total_lines: usize,
    oversized_first_line: Option<usize>,
}

impl TextPage {
    async fn scan(
        mut text: impl AsyncRead + Unpin,
        offset: usize,
        limit: usize,
    ) -> Result<Self, ToolError> {
        let mut page = Self::default();
        let mut chunk = [0; TEXT_CHUNK_BYTES];
        let mut pending = 0;
        let mut remaining = MAX_READ_BYTES;
        let mut line = String::new();
        let mut line_bytes = 0;
        let mut ends_with_cr = false;
        let mut collecting = true;
        loop {
            let count = text.read(&mut chunk[pending..]).await?;
            let bytes = &chunk[..pending + count];
            let valid = match std::str::from_utf8(bytes) {
                Ok(valid) => valid,
                Err(error) if count != 0 && error.error_len().is_none() => {
                    std::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap()
                }
                Err(_) => return Err(ToolError::Msg("stream did not contain valid UTF-8".into())),
            };
            for part in valid.split_inclusive('\n') {
                let newline = part.ends_with('\n');
                let part = part.strip_suffix('\n').unwrap_or(part);
                let selected = collecting && page.total_lines >= offset;
                if selected && line_bytes <= remaining {
                    // Keep one extra byte for CRLF split across chunks.
                    let keep = (remaining + 1 - line.len()).min(part.len());
                    line.push_str(&part[..part.floor_char_boundary(keep)]);
                }
                line_bytes += part.len();
                if !part.is_empty() {
                    ends_with_cr = part.ends_with('\r');
                }
                if newline {
                    if selected {
                        let size = line_bytes - usize::from(ends_with_cr);
                        line.truncate(size.min(line.len()));
                        collecting = page.push_line(&mut line, size, &mut remaining, limit);
                    }
                    page.total_lines += 1;
                    line_bytes = 0;
                    ends_with_cr = false;
                }
            }
            if count == 0 {
                if line_bytes != 0 {
                    if collecting && page.total_lines >= offset {
                        page.push_line(&mut line, line_bytes, &mut remaining, limit);
                    }
                    page.total_lines += 1;
                }
                return Ok(page);
            }
            let consumed = valid.len();
            pending = bytes.len() - consumed;
            chunk.copy_within(consumed..consumed + pending, 0);
        }
    }

    fn push_line(
        &mut self,
        line: &mut String,
        bytes: usize,
        remaining: &mut usize,
        limit: usize,
    ) -> bool {
        let separator = usize::from(!self.lines.is_empty());
        if bytes + separator > *remaining {
            if self.lines.is_empty() {
                self.oversized_first_line = Some(bytes);
            }
            return false;
        }
        *remaining -= bytes + separator;
        self.lines.push(std::mem::take(line));
        self.lines.len() < limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_paginates_text_larger_than_the_image_limit() {
        let directory =
            std::path::Path::new("/tmp").join(format!("phi-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let prefix = "x".repeat(IMAGE_PROBE_BYTES as usize + TEXT_CHUNK_BYTES - 1);
        let suffix = "y".repeat(TEXT_CHUNK_BYTES - '界'.len_utf8());
        let first_line = format!("{prefix}界{suffix}");
        let filename = "lines with 'quotes'.txt";
        let path = directory.join(filename);
        std::fs::write(
            &path,
            format!(
                "{first_line}\r\n{}\r\nlast",
                "x".repeat(MAX_IMAGE_BYTES as usize)
            ),
        )
        .unwrap();
        let tool = ReadTool::new(None, directory.clone(), None);
        let preview_path = path.canonicalize().unwrap();
        let mut pages = Vec::new();
        for offset in [None, Some(2), Some(3)] {
            pages.push(
                tool.call(
                    &mut rig::tool::ToolContext::new(),
                    ReadArgs {
                        path: filename.into(),
                        offset,
                        limit: None,
                    },
                )
                .await,
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
        let [first, oversized, last] = pages.try_into().unwrap();
        let (first, oversized, last) = (first.unwrap(), oversized.unwrap(), last.unwrap());
        assert_eq!(
            first,
            format!("1  {first_line}\n\n[2 more lines in file. Use offset=2 to continue.]")
        );
        assert!(
            oversized.contains(&format!("Line 2 is {MAX_IMAGE_BYTES} bytes"))
                && oversized.contains("offset=3"),
            "{oversized}"
        );
        let (_, preview) = oversized.split_once("Preview with Bash: `").unwrap();
        let (sed, tail) = preview.split_once(" | ").unwrap();
        assert_eq!(
            shlex::split(sed).unwrap(),
            ["sed", "-n", "2p;2q", preview_path.to_str().unwrap()]
        );
        assert!(tail.starts_with(&format!("head -c {MAX_READ_BYTES}`.")));
        assert_eq!(last, "3  last");
    }

    #[tokio::test]
    async fn read_reports_invalid_image_as_tool_error() {
        let directory =
            std::path::Path::new("/tmp").join(format!("phi-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("broken.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let tool = ReadTool::new(None, directory.clone(), Some(ImageResizeLimits::default()));
        let result = tool
            .call(
                &mut rig::tool::ToolContext::new(),
                ReadArgs {
                    path: "broken.png".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await;
        std::fs::remove_dir_all(directory).unwrap();
        assert!(
            matches!(result, Err(ToolError::Msg(message)) if message.starts_with("Could not prepare image:"))
        );
    }
}
