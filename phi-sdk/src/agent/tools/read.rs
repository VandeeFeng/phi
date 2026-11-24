use rig::tool::Tool;
use tokio::io::AsyncReadExt;

use crate::agent::tools::{ReadArgs, ToolError, check_perm_path, resolve_tool_path};
use crate::config::ImageResizeLimits;
use crate::core::event::ToolResultDetails;
use crate::permission::runtime::PermissionRuntime;
use crate::tools::ScriptToolResult;
use crate::transcript::ImageSource;
use crate::utils::image::{prepare_read_image, read_image_format};

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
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

    fn take_limited_lines<'a>(
        lines: impl Iterator<Item = (usize, &'a str)>,
        requested_limit: usize,
    ) -> (Vec<(usize, &'a str)>, bool) {
        let max_lines = requested_limit.min(MAX_READ_LINES);
        let mut bytes = 0;
        let mut selected = Vec::new();
        let mut truncated = false;

        for (line_number, line) in lines.take(requested_limit) {
            if selected.len() >= max_lines {
                truncated = true;
                break;
            }
            let line_bytes = line.len() + usize::from(!selected.is_empty());
            if bytes + line_bytes > MAX_READ_BYTES {
                truncated = true;
                break;
            }
            bytes += line_bytes;
            selected.push((line_number, line));
        }

        (selected, truncated)
    }
}

impl Tool for ReadTool {
    const NAME: &'static str = "Read";

    type Error = ToolError;
    type Args = ReadArgs;
    type Output = String;

    fn description(&self) -> String {
        "Read the contents of a text file or inspect an image (PNG, JPEG, GIF, WebP, or BMP). Text output is limited to 2000 lines or 50KB, whichever is hit first. Use offset/limit for text files only.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the file (relative or absolute)" },
                "offset": { "type": "integer", "description": "Line number to start from (1-indexed)" },
                "limit": { "type": "integer", "description": "Maximum number of lines to read" }
            },
            "required": ["path"]
        })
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

        let file = tokio::fs::File::open(&args.path).await?;
        let file_size = file.metadata().await?.len();
        if file_size > MAX_FILE_BYTES {
            return Err(ToolError::Msg(format!(
                "File too large ({} bytes). Max 10MB.",
                file_size
            )));
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(ToolError::Msg("File too large. Max 10MB.".into()));
        }

        if let Some(format) = read_image_format(&bytes) {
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

        let content = std::str::from_utf8(&bytes)
            .map_err(|_| ToolError::Msg("stream did not contain valid UTF-8".into()))?;
        let total_lines = content.lines().count();

        let offset = args.offset.unwrap_or(1).max(1) - 1;
        if offset >= total_lines && total_lines > 0 {
            return Err(ToolError::Msg(format!(
                "Offset {} is beyond end of file ({} lines total).",
                offset + 1,
                total_lines
            )));
        }
        let requested_limit = args.limit.unwrap_or(MAX_READ_LINES).max(1);
        let (selected, truncated) =
            Self::take_limited_lines(content.lines().enumerate().skip(offset), requested_limit);
        let end = selected.last().map(|(index, _)| index + 1).unwrap_or(0);

        let number_width = end.max(1).to_string().len();
        let mut excerpt = selected
            .iter()
            .map(|(index, line)| format!("{:>width$}  {}", index + 1, line, width = number_width))
            .collect::<Vec<_>>()
            .join("\n");
        if truncated || end < total_lines && args.limit.is_none() {
            let next_offset = end + 1;
            excerpt.push_str(&format!(
                "\n\n[Showing lines {}-{} of {}. Use offset={} to continue.]",
                offset + 1,
                end,
                total_lines,
                next_offset
            ));
        } else if let Some(limit) = args.limit
            && offset + limit < total_lines
        {
            excerpt.push_str(&format!(
                "\n\n[{} more lines in file. Use offset={} to continue.]",
                total_lines - offset - limit,
                offset + limit + 1
            ));
        }
        let info = format!(
            "File: {} ({} lines total, showing lines {}-{})\n\n{}",
            args.path,
            total_lines,
            offset + 1,
            end,
            excerpt
        );
        Ok(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
