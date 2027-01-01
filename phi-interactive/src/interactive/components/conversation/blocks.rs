use std::time::{Duration, Instant};

use phi_sdk::agent_instance::{ExecutionProgress, ExecutionStatus};
use phi_sdk::tools::{
    NestedArgumentOmission, NestedCallStatus, NestedToolCall, ToolDisplay, ToolOutputDetails,
    ToolOutputTruncation, ToolResultDetails,
};
use phi_tui::{
    BlockBody, BlockExpansion, BlockRole, BlockStatus, BlockText, DiffView, ImageBlock, InputLink,
    NotifyKind, NotifyMessage, OutputPreview, StyledLine, StyledSegment, ThemeColor,
    TranscriptBlock,
};

use super::super::format::{
    bash_execution_label, codemode_output_body, format_agent_title, format_default_tool_display,
    format_tool_input, subagent_status_marker, tool_diff_view, tool_path_range,
};
use super::{
    BlockId, ConversationView, LiveRunView, TOOL_TIMER_INTERVAL, ToolBlockMeta, ToolDisplaySource,
    ToolTimer, UiBlock,
};

use crate::interactive::state::SubagentStatus;

const BLOCK_DETAIL_PREFIX: &str = "└╴ ";
const WRITE_PREVIEW_LINES: usize = 10;
const TOOL_BODY_INDENT: &str = "   ";
const BYTES_PER_KILOBYTE: f64 = 1024.0;
const MIN_SUMMARY_TOOL_CALLS: u64 = 5;

fn disclosure_summary(hidden_rows: usize, key: Option<&str>) -> StyledSegment {
    let unit = if hidden_rows == 1 { "line" } else { "lines" };
    let hint = key.map_or_else(|| "(expand)".to_owned(), |key| format!("({key} to expand)"));
    StyledSegment::new(format!("+{hidden_rows} {unit} {hint}"), ThemeColor::Dim)
}

fn with_line_disclosure(block: TranscriptBlock) -> TranscriptBlock {
    block
        .with_detail_prefix(BLOCK_DETAIL_PREFIX)
        .with_disclosure_summary(disclosure_summary)
}

fn write_preview(content: Option<&str>) -> (BlockBody, OutputPreview) {
    let text = content.unwrap_or_default().trim_end_matches(['\r', '\n']);
    let collapsed = text
        .match_indices('\n')
        .nth(WRITE_PREVIEW_LINES - 1)
        .map(|(end, _)| {
            let count = text[end + 1..].lines().count();
            let unit = if count == 1 { "line" } else { "lines" };
            (end, format!("… {count} more {unit}"))
        });
    (
        BlockBody::Output(text.into()),
        OutputPreview::Excerpt(collapsed),
    )
}

fn dim_suffix(text: Option<&str>) -> Vec<StyledSegment> {
    text.into_iter()
        .map(|text| StyledSegment::new(text, ThemeColor::Dim))
        .collect()
}

fn bash_output_notice(details: &ToolOutputDetails) -> Option<String> {
    let byte_warning = |retained_lines: usize, limit: usize| {
        format!(
            "Truncated: {retained_lines} lines shown ({:.1}KB limit)",
            limit as f64 / BYTES_PER_KILOBYTE
        )
    };
    let reason = match details.truncation? {
        ToolOutputTruncation::Lines { retained_lines, .. } => format!(
            "Truncated: showing {retained_lines} of {} lines",
            details.total_lines
        ),
        ToolOutputTruncation::Bytes {
            limit,
            retained_lines,
        } => byte_warning(retained_lines, limit),
        ToolOutputTruncation::PartialLine { limit, .. } => byte_warning(1, limit),
    };
    Some(match details.full_output_path.as_deref() {
        Some(path) => format!("[Full output: {}. {reason}]", path.display()),
        None => format!("[{reason}]"),
    })
}

fn elapsed_label(started_at: Instant, now: Instant) -> String {
    format!(
        "Elapsed {:.1}s",
        now.saturating_duration_since(started_at).as_secs_f64()
    )
}

fn default_tool_title(name: &str, display: &ToolDisplay, mcp_name: Option<&str>) -> String {
    match mcp_name {
        Some(mcp_name) => phi_tui::abbreviate_home_paths(&format!("MCP {mcp_name}")),
        None => phi_tui::abbreviate_home_paths(display.title.as_deref().unwrap_or(name)),
    }
}

struct ToolHeader {
    display: ToolDisplay,
    source: ToolDisplaySource,
    title: String,
    input: Option<String>,
    input_link: Option<InputLink>,
}

fn summary_tokens(count: u64) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..1_000_000 => format!("{:.1}k", count as f64 / 1_000.0),
        _ => format!("{:.1}M", count as f64 / 1_000_000.0),
    }
}

impl ConversationView {
    pub(in crate::interactive) fn project_turn_progress(
        &mut self,
        progress: &ExecutionProgress,
    ) -> bool {
        if progress.status == ExecutionStatus::Running {
            return false;
        }
        let Some(turn) = self
            .turn_summary
            .take_if(|turn| turn.id == progress.turn_id)
        else {
            return false;
        };
        let Some(entry_id) = &progress.terminal_leaf_id else {
            return false;
        };
        if progress.tool_uses < MIN_SUMMARY_TOOL_CALLS
            || self.summary_entries.values().any(|id| id == entry_id)
        {
            return false;
        }

        let seconds = progress.duration_ms / 1000;
        let usage = &progress.usage;
        let duration = if seconds < 60 {
            format!("{seconds}s")
        } else {
            format!("{}m {}s", seconds / 60, seconds % 60)
        };
        let mut line = format!("({}) {} cooked for {duration}", turn.provider, turn.model);
        if usage.input_tokens != 0 || usage.output_tokens != 0 {
            line.push_str(&format!(
                " · ↑{} ↓{}",
                summary_tokens(usage.input_tokens),
                summary_tokens(usage.output_tokens),
            ));
        }
        let id = self.push_notify_body(BlockBody::Styled(vec![StyledLine::new(
            line,
            ThemeColor::Dim,
        )]));
        self.summary_entries.insert(id, entry_id.clone());
        true
    }

    pub(in crate::interactive) fn start_live_run(&mut self) {
        self.live_run = Some(LiveRunView::default());
    }

    pub(in crate::interactive) fn clear_live_run(&mut self) {
        if let Some(run) = self.live_run.take() {
            for block_id in run.tool_blocks.into_values() {
                self.stop_bash_timer(block_id);
                self.finish_nested_calls(block_id);
            }
        }
    }

    pub(in crate::interactive) fn live_assistant_block(&self) -> Option<BlockId> {
        self.live_run.as_ref()?.assistant_block
    }

    pub(in crate::interactive) fn append_live_assistant(&mut self, text: &str) -> Option<BlockId> {
        let (block_id, group_id) = {
            let run = self.live_run.as_ref()?;
            (run.assistant_block, run.assistant_group)
        };
        let block_id = match block_id {
            Some(block_id) => block_id,
            None => {
                let block_id = self.push_text_block(BlockRole::Assistant, "");
                if let Some(group_id) = group_id {
                    self.set_block_group(block_id, group_id);
                }
                if let Some(run) = self.live_run.as_mut() {
                    run.assistant_block = Some(block_id);
                    run.assistant_group.get_or_insert(block_id);
                }
                block_id
            }
        };
        self.append_text_block(block_id, text);
        Some(block_id)
    }

    pub(in crate::interactive) fn push_live_assistant_image(
        &mut self,
        image: ImageBlock,
    ) -> Option<BlockId> {
        let run = self.live_run.as_ref()?;
        let group_id = run.assistant_group.or(run.assistant_block);
        let block_id = self.push_image_block(BlockRole::Assistant, image);
        if let Some(group_id) = group_id {
            self.set_block_group(block_id, group_id);
        }
        if let Some(run) = self.live_run.as_mut() {
            run.assistant_group = Some(group_id.unwrap_or(block_id));
            run.assistant_block = None;
        }
        Some(block_id)
    }

    pub(in crate::interactive) fn reset_live_assistant(&mut self) {
        if let Some(run) = self.live_run.as_mut() {
            run.assistant_block = None;
            run.assistant_group = None;
        }
    }

    pub(in crate::interactive) fn set_live_reasoning(&mut self, text: &str) -> Option<BlockId> {
        let block_id = self.live_run.as_ref()?.reasoning_block;
        let block_id = match block_id {
            Some(block_id) => {
                if let Some(block) = self.touch_block(block_id) {
                    block.block.set_body(BlockBody::Thinking(text.into()));
                    block.block.set_status(BlockStatus::Running);
                }
                block_id
            }
            None => {
                let block_id = self.push_thinking_block_with_status(text, BlockStatus::Running, 0);
                if let Some(run) = self.live_run.as_mut() {
                    run.reasoning_block = Some(block_id);
                }
                block_id
            }
        };
        Some(block_id)
    }

    pub(in crate::interactive) fn complete_live_reasoning(&mut self) -> Option<()> {
        let block_id = self.live_run.as_ref()?.reasoning_block?;
        let has_text = self.block(block_id).is_some_and(|block| {
            matches!(&block.block.body, BlockBody::Thinking(text) if !text.trim().is_empty())
        });
        self.complete_thinking_block(block_id);
        has_text.then_some(())
    }

    pub(in crate::interactive) fn reset_live_reasoning(&mut self) {
        if let Some(run) = self.live_run.as_mut() {
            run.reasoning_block = None;
        }
    }

    pub(in crate::interactive) fn live_reasoning_is_visible(&self) -> bool {
        self.live_run
            .as_ref()
            .and_then(|run| run.reasoning_block)
            .is_none_or(|block_id| self.block_is_expanded(block_id))
    }

    pub(in crate::interactive) fn project_tool_call_started(
        &mut self,
        id: &str,
        name: &str,
        args: &str,
        display: impl Into<Option<ToolDisplay>>,
    ) -> BlockId {
        let display = display.into();
        let run = self.live_run.get_or_insert_default();
        if let Some(block_id) = run.tool_blocks.get(id) {
            return *block_id;
        }
        let block_id = self.project_direct_tool_block(name, args, display);
        if let Some(block) = self.touch_block(block_id) {
            block.tool_call_id = Some(id.to_string());
        }
        let run = self.live_run.get_or_insert_default();
        run.tool_blocks.insert(id.to_string(), block_id);
        run.active_tool_block = Some(block_id);
        block_id
    }

    pub(in crate::interactive) fn project_tool_call_finished(
        &mut self,
        id: &str,
        output: &str,
        is_error: bool,
        details: Option<&ToolResultDetails>,
    ) -> bool {
        let Some(run) = self.live_run.as_mut() else {
            return false;
        };
        let Some(block_id) = run.tool_blocks.remove(id) else {
            return false;
        };
        if run.active_tool_block == Some(block_id) {
            run.active_tool_block = None;
        }
        self.project_tool_result(block_id, output, is_error, details);
        true
    }

    pub(in crate::interactive) fn project_nested_tool_call(
        &mut self,
        call: &NestedToolCall,
    ) -> bool {
        let Some(parent) = self
            .blocks
            .iter()
            .find(|block| block.tool_call_id.as_deref() == Some(call.parent_tool_call_id.as_str()))
            .map(|block| block.id)
        else {
            return false;
        };
        let id = self
            .nested_tool_block(parent, &call.id)
            .unwrap_or_else(|| self.push_nested_tool_block(parent, call));
        let status = match call.status {
            NestedCallStatus::Running => BlockStatus::Running,
            NestedCallStatus::Ok => BlockStatus::Success,
            NestedCallStatus::Error | NestedCallStatus::Cancelled => BlockStatus::Error,
        };
        self.set_block_status(id, status);
        if matches!(call.status, NestedCallStatus::Running) {
            return true;
        }
        if self.is_bash_block(id) {
            self.stop_bash_timer(id);
            return true;
        }

        let prefix = if matches!(call.status, NestedCallStatus::Cancelled) {
            "Cancelled · Took"
        } else {
            "Took"
        };
        let seconds = Duration::from_millis(call.duration_ms).as_secs_f64();
        self.set_tool_footer(id, Some(format!("{prefix} {seconds:.1}s")));
        true
    }

    fn push_nested_tool_block(&mut self, parent: BlockId, call: &NestedToolCall) -> BlockId {
        let start = self.blocks.len();
        let args = call
            .arguments
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let (mut block, meta) = self.build_tool_block(call.name.clone(), args, None);
        if call.name == "Edit" {
            let missing_path = call
                .arguments
                .as_ref()
                .and_then(|args| args.get("path"))
                .and_then(serde_json::Value::as_str)
                .is_none_or(|path| path.trim().is_empty() || path.chars().any(char::is_control));
            if missing_path {
                block.input = Some("[ ]".into());
                block.input_link = None;
            }

            let limit = match call.argument_omission {
                Some(NestedArgumentOmission::CallLimit { limit_bytes }) => {
                    Some((limit_bytes, "call"))
                }
                Some(NestedArgumentOmission::TotalLimit { limit_bytes }) => {
                    Some((limit_bytes, "script"))
                }
                None => None,
            };
            let notice = match limit {
                Some((bytes, scope)) => {
                    let kib = bytes as f64 / BYTES_PER_KILOBYTE;
                    Some(format!(
                        "Argument preview omitted: exceeds {kib:.0} KiB per {scope}"
                    ))
                }
                None if missing_path => Some("File path not recorded".into()),
                None => None,
            };
            block.output_notice =
                notice.map(|text| (format!("{BLOCK_DETAIL_PREFIX}{text}"), ThemeColor::Dim));
        } else if call.arguments.is_none() {
            block.input = Some("[arguments unavailable]".into());
            block.input_link = None;
        }

        let id = self.push_tool_block(with_line_disclosure(block), meta);
        if let Some(block) = self.touch_block(id) {
            block.tool_call_id = Some(call.id.clone());
        }
        self.nest_agent_blocks(parent, start);
        id
    }

    fn finish_nested_calls(&mut self, parent: BlockId) {
        let pending = self
            .blocks
            .iter()
            .filter(|block| {
                block.parent_id == Some(parent) && block.block.status == BlockStatus::Running
            })
            .map(|block| block.id)
            .collect::<Vec<_>>();
        for id in pending {
            self.set_block_status(id, BlockStatus::Idle);
            if self.is_bash_block(id) {
                self.stop_bash_timer(id);
            } else {
                self.set_tool_footer(id, Some("Status unavailable".into()));
            }
        }
    }

    pub(in crate::interactive) fn live_active_tool_block(&self) -> Option<BlockId> {
        self.live_run.as_ref()?.active_tool_block
    }

    pub(in crate::interactive) fn push_text_block(
        &mut self,
        role: BlockRole,
        text: impl Into<BlockText>,
    ) -> BlockId {
        let block = if role == BlockRole::User {
            with_line_disclosure(TranscriptBlock::collapsible_text(text))
        } else {
            TranscriptBlock::text(text)
        };
        self.push_block(role, block)
    }

    pub(in crate::interactive) fn push_shared_text_block(
        &mut self,
        role: BlockRole,
        text: &phi_sdk::transcript::SharedText,
    ) -> BlockId {
        self.push_text_block(role, BlockText::shared(text.shared()))
    }

    pub(in crate::interactive) fn push_image_block(
        &mut self,
        role: BlockRole,
        image: ImageBlock,
    ) -> BlockId {
        self.push_block(role, TranscriptBlock::image(image))
    }

    pub(in crate::interactive) fn push_prompt_disclosure_block(
        &mut self,
        role: BlockRole,
        title: impl Into<String>,
        text: impl Into<String>,
    ) -> BlockId {
        self.push_block(
            role,
            TranscriptBlock {
                title: title.into(),
                title_suffix: Vec::new(),
                input: None,
                input_link: None,
                detail_prefix: None,
                disclosure_summary: None,
                output_gap: false,
                body: BlockBody::Prompt(text.into()),
                output_notice: None,
                footer: None,
                expansion: BlockExpansion::Collapsed,
                output_preview: OutputPreview::Summary,
                status: BlockStatus::Idle,
                indent: 0,
            },
        )
    }

    pub(super) fn project_failure(&mut self, notice: NotifyMessage) {
        self.push_block(
            BlockRole::Error,
            TranscriptBlock {
                body: BlockBody::Notify(notice),
                ..TranscriptBlock::text("")
            },
        );
    }

    pub(super) fn project_compaction(&mut self, summary: &str, tokens_before: u64) {
        let digits = tokens_before.to_string();
        let mut tokens = String::new();
        for (index, digit) in digits.bytes().enumerate() {
            if index > 0 && (digits.len() - index).is_multiple_of(3) {
                tokens.push(',');
            }
            tokens.push(char::from(digit));
        }
        self.push_prompt_disclosure_block(
            BlockRole::Assistant,
            format!("[compaction] Compacted from {tokens} tokens"),
            summary,
        );
    }

    pub(in crate::interactive) fn notify(&mut self, kind: NotifyKind, message: impl Into<String>) {
        self.push_notify_body(BlockBody::Notify(NotifyMessage::new(kind, message)));
    }

    pub(in crate::interactive) fn notify_operation_interrupted(&mut self) {
        self.push_notify_body(BlockBody::Styled(vec![StyledLine::new(
            "Operation interrupted",
            ThemeColor::Warning,
        )]));
    }

    pub(in crate::interactive) fn show_context(
        &mut self,
        estimate: &phi_sdk::agent_instance::ContextEstimate,
        width: u16,
    ) {
        let lines = super::super::context::render(estimate, width);
        self.push_notify_body(BlockBody::Styled(lines));
    }

    fn push_notify_body(&mut self, body: BlockBody) -> BlockId {
        let id = self.push_block(
            BlockRole::Event,
            TranscriptBlock {
                title: String::new(),
                title_suffix: Vec::new(),
                input: None,
                input_link: None,
                detail_prefix: None,
                disclosure_summary: None,
                output_gap: false,
                body,
                output_notice: None,
                footer: None,
                expansion: BlockExpansion::Fixed,
                output_preview: OutputPreview::Summary,
                status: BlockStatus::Idle,
                indent: 0,
            },
        );
        self.blocks.last_mut().unwrap().view_notice = true;
        id
    }

    pub(in crate::interactive) fn push_thinking_block(
        &mut self,
        text: impl Into<BlockText>,
    ) -> BlockId {
        self.push_thinking_block_with_status(text, BlockStatus::Success, 0)
    }

    pub(in crate::interactive) fn push_shared_thinking_block(
        &mut self,
        text: &phi_sdk::transcript::SharedText,
    ) -> BlockId {
        self.push_thinking_block_with_status(
            BlockText::shared(text.shared()),
            BlockStatus::Success,
            0,
        )
    }

    fn push_thinking_block_with_status(
        &mut self,
        text: impl Into<BlockText>,
        status: BlockStatus,
        indent: usize,
    ) -> BlockId {
        self.push_block(
            BlockRole::Event,
            TranscriptBlock {
                title: String::new(),
                title_suffix: Vec::new(),
                input: None,
                input_link: None,
                detail_prefix: None,
                disclosure_summary: None,
                output_gap: false,
                body: BlockBody::Thinking(text.into()),
                output_notice: None,
                footer: None,
                expansion: BlockExpansion::Collapsed,
                output_preview: OutputPreview::Summary,
                status,
                indent,
            },
        )
    }

    pub(in crate::interactive) fn push_agent_result_block(
        &mut self,
        title: impl Into<String>,
        output: impl Into<String>,
        status: BlockStatus,
    ) -> BlockId {
        let mut block = with_line_disclosure(TranscriptBlock::output(title));
        block.body = BlockBody::Output(BlockText::from(output.into()));
        block.status = status;
        self.push_block(BlockRole::Event, block)
    }

    pub(in crate::interactive) fn subagent_status_target(
        &mut self,
        call_id: Option<&str>,
        name: &str,
    ) -> Option<BlockId> {
        let call_id = call_id?;
        let position = self.blocks.iter().position(|block| {
            block.parent_id.is_none() && block.tool_call_id.as_deref() == Some(call_id)
        })?;
        let parent = self.blocks[position].id;
        if self.is_agent_tool(parent) {
            return Some(parent);
        }
        let id = self.push_agent_result_block(format_agent_title(name), "", BlockStatus::Running);
        if let Some(block) = self.touch_block(id) {
            block.agent_container = true;
            block.block.set_expansion(BlockExpansion::Fixed);
        }
        let row = self.blocks.pop().expect("status row was just appended");
        let mut insertion = position + 1;
        while self
            .blocks
            .get(insertion)
            .is_some_and(|block| block.agent_container || block.parent_id.is_some())
        {
            insertion += 1;
        }
        self.blocks.insert(insertion, row);
        self.reindex_blocks();
        Some(id)
    }

    pub(in crate::interactive) fn is_agent_tool(&self, id: BlockId) -> bool {
        self.tool_block_meta
            .get(&id)
            .is_some_and(|meta| meta.name.eq_ignore_ascii_case("Agent"))
    }

    pub(in crate::interactive) fn restore_subagent_position(&mut self, id: BlockId) {
        let Some(&position) = self.block_positions.get(&id) else {
            return;
        };
        if !self.blocks[position].agent_container {
            return;
        }
        if let Some(notice) = self.blocks[..position]
            .iter()
            .position(|block| block.view_notice)
        {
            let block = self.blocks.remove(position);
            self.blocks.insert(notice, block);
            self.reindex_blocks();
        }
    }

    pub(in crate::interactive) fn project_subagent_status(
        &mut self,
        parent: BlockId,
        name: &str,
        status: SubagentStatus,
    ) {
        let Some(current) = self.block(parent) else {
            return;
        };
        let (label, block_status) = match status {
            SubagentStatus::Running => ("running", BlockStatus::Running),
            SubagentStatus::Success => ("complete", BlockStatus::Success),
            SubagentStatus::Failed => ("failed", BlockStatus::Error),
            SubagentStatus::Cancelled => ("cancelled", BlockStatus::Error),
            SubagentStatus::Interrupted => ("interrupted", BlockStatus::Error),
        };
        let (suffix, row_title) = if self.is_agent_tool(parent) {
            let (marker, color) = subagent_status_marker(status);
            let mut suffix = dim_suffix(
                self.tool_block_meta[&parent]
                    .display
                    .title_suffix
                    .as_deref(),
            );
            suffix.extend([
                StyledSegment::new(" · ", ThemeColor::Dim),
                StyledSegment::new(marker, color),
                StyledSegment::new(format!(" {name} · {label}"), ThemeColor::Dim),
            ]);
            (suffix, None)
        } else {
            (
                vec![StyledSegment::new(format!(" · {label}"), ThemeColor::Dim)],
                Some(format_agent_title(name)),
            )
        };
        if current.block.title_suffix == suffix
            && row_title.as_ref().is_none_or(|title| {
                current.block.title == *title && current.block.status == block_status
            })
        {
            return;
        }
        if let Some(block) = self.touch_block(parent) {
            if let Some(title) = row_title {
                block.block.set_title(title);
                block.block.set_status(block_status);
            }
            block.block.set_title_suffix(suffix);
        }
    }

    fn nested_tool_block(&self, parent_id: BlockId, call_id: &str) -> Option<BlockId> {
        self.blocks
            .iter()
            .find(|block| {
                block.parent_id == Some(parent_id) && block.tool_call_id.as_deref() == Some(call_id)
            })
            .map(|block| block.id)
    }

    pub(in crate::interactive) fn nest_agent_blocks(&mut self, parent_id: BlockId, start: usize) {
        let Some(position) = self.block_positions.get(&parent_id).copied() else {
            return;
        };
        if start == self.blocks.len() {
            return;
        }
        let mut children = self.blocks.split_off(start);
        for child in &mut children {
            child.parent_id = Some(parent_id);
            child.group_id = parent_id;
            child.block.set_indent(child.block.indent + 2);
        }
        let end = self.blocks[position + 1..]
            .iter()
            .position(|block| block.parent_id != Some(parent_id))
            .map_or(self.blocks.len(), |offset| position + 1 + offset);
        self.blocks.splice(end..end, children);
        self.reindex_blocks();
        self.projection_revision = self.projection_revision.saturating_add(1);
    }

    pub(in crate::interactive) fn reindex_blocks(&mut self) {
        self.block_positions.clear();
        self.block_positions.extend(
            self.blocks
                .iter()
                .enumerate()
                .map(|(position, block)| (block.id, position)),
        );
    }

    pub(in crate::interactive) fn project_tool_block(
        &mut self,
        name: impl Into<String>,
        args: impl Into<String>,
    ) -> BlockId {
        self.project_direct_tool_block(name, args, None)
    }

    pub(in crate::interactive) fn project_shell_block(&mut self, id: &str, command: &str) {
        let args = serde_json::json!({ "command": command }).to_string();
        let mut display = super::super::format::format_tool_display("Bash", &args);
        display.title = Some("!".into());
        let block_id = self.project_direct_tool_block("Bash", args, Some(display));
        if let Some(block) = self.touch_block(block_id) {
            block.tool_call_id = Some(id.into());
            block.view_notice = true;
        }
    }

    pub(in crate::interactive) fn shell_block(&self, id: &str) -> Option<BlockId> {
        self.blocks.iter().rev().find_map(|block| {
            (block.tool_call_id.as_deref() == Some(id) && block.block.title == "!")
                .then_some(block.id)
        })
    }

    pub(in crate::interactive) fn project_shell_handoff(&mut self, id: &str) {
        if let Some(block_id) = self.shell_block(id)
            && self
                .block(block_id)
                .is_some_and(|block| block.block.title_suffix.is_empty())
            && let Some(block) = self.touch_block(block_id)
        {
            block
                .block
                .set_title_suffix(dim_suffix(Some(" · background")));
        }
    }

    fn project_direct_tool_block(
        &mut self,
        name: impl Into<String>,
        args: impl Into<String>,
        display: Option<ToolDisplay>,
    ) -> BlockId {
        let (mut block, meta) = self.build_tool_block(name.into(), args.into(), display);
        if meta.name == "Write" {
            block.output_gap = true;
            (block.body, block.output_preview) = write_preview(meta.display.content.as_deref());
        } else {
            block = with_line_disclosure(block);
        }
        self.push_tool_block(block, meta)
    }

    fn build_tool_block(
        &self,
        name: String,
        args: String,
        display: Option<ToolDisplay>,
    ) -> (TranscriptBlock, ToolBlockMeta) {
        let ToolHeader {
            display,
            source,
            title,
            input,
            input_link,
        } = self.resolve_tool_header(&name, &args, display);
        let title_suffix = dim_suffix(display.title_suffix.as_deref());
        let is_bash = name.eq_ignore_ascii_case("bash");
        let mut block = TranscriptBlock::output(title);
        if is_bash {
            block.output_preview = OutputPreview::Tail;
        }
        block.input = input;
        block.input_link = input_link;
        block.title_suffix = title_suffix;
        block.set_expanded(display.expand || name == "Edit");
        let meta = ToolBlockMeta {
            name,
            args,
            display,
            display_source: source,
            tool_timer: is_bash.then_some(ToolTimer::Pending),
        };
        (block, meta)
    }

    fn push_tool_block(&mut self, block: TranscriptBlock, meta: ToolBlockMeta) -> BlockId {
        let id = self.push_block(BlockRole::Event, block);
        self.tool_block_meta.insert(id, meta);
        id
    }

    fn resolve_tool_header(
        &self,
        name: &str,
        args: &str,
        display: Option<ToolDisplay>,
    ) -> ToolHeader {
        let (display, source, mcp_name) = match display {
            Some(display) => (Some(display), ToolDisplaySource::Live, None),
            None => (
                format_default_tool_display(name, args).ok().flatten(),
                ToolDisplaySource::Default,
                self.tool_display_name_projection
                    .get(name)
                    .map(String::as_str),
            ),
        };
        let input = match &display {
            Some(display) => display.input.as_deref(),
            None => Some(args),
        }
        .map(|input| format_tool_input(name, input));
        let display = display.unwrap_or_default();
        let input_link = tool_path_range(name, args, input.as_deref()).and_then(|(range, path)| {
            let path = self
                .working_dir
                .join(phi_sdk::workspace::expand_home_path(path));
            let uri = url::Url::from_file_path(std::path::absolute(path).ok()?).ok()?;
            // Do not activate network shares as local files.
            uri.host_str().is_none().then(|| InputLink {
                range,
                uri: uri.to_string(),
            })
        });
        ToolHeader {
            title: default_tool_title(name, &display, mcp_name),
            input_link,
            display,
            source,
            input,
        }
    }

    pub(super) fn restore_tool_header(
        &mut self,
        id: BlockId,
        name: &str,
        args: &str,
        display: Option<&ToolDisplay>,
    ) {
        let ToolHeader {
            display,
            source,
            title,
            input,
            input_link,
        } = self.resolve_tool_header(name, args, display.cloned());
        if self.tool_block_meta.get(&id).is_some_and(|meta| {
            meta.display == display && meta.display_source == source && meta.args == args
        }) && self.block(id).is_some_and(|block| {
            block.block.title == title
                && block.block.input == input
                && block.block.input_link == input_link
        }) {
            return;
        }
        let mut suffix = dim_suffix(display.title_suffix.as_deref());
        if self.is_agent_tool(id)
            && let Some(block) = self.block(id)
        {
            let base_segments =
                usize::from(self.tool_block_meta[&id].display.title_suffix.is_some());
            suffix.extend(block.block.title_suffix.iter().skip(base_segments).cloned());
        }
        let write_content = (name == "Write"
            && self
                .tool_block_meta
                .get(&id)
                .is_some_and(|meta| meta.display.content != display.content))
        .then(|| write_preview(display.content.as_deref()));
        if let Some(block) = self.touch_block(id) {
            block.block.set_title(title);
            block.block.set_linked_input(input, input_link);
            block.block.set_title_suffix(suffix);
            if let Some((body, preview)) = write_content {
                block.block.set_body(body);
                block.block.set_output_preview(preview);
            }
        }
        if let Some(meta) = self.tool_block_meta.get_mut(&id) {
            meta.args = args.to_owned();
            meta.display = display;
            meta.display_source = source;
        }
    }

    pub(in crate::interactive) fn refresh_mcp_tool_titles(&mut self) -> bool {
        let mut changed = false;
        for block in &mut self.blocks {
            let Some(view) = self.tool_block_meta.get(&block.id) else {
                continue;
            };
            if view.display_source == ToolDisplaySource::Live {
                continue;
            }
            let name = &view.name;
            let mcp_display_name = self
                .tool_display_name_projection
                .get(name)
                .map(String::as_str);
            let title = default_tool_title(name, &view.display, mcp_display_name);
            if block.block.title != title {
                block.block.set_title(title);
                changed = true;
            }
        }
        if changed {
            self.projection_revision = self.projection_revision.saturating_add(1);
        }
        changed
    }

    pub(in crate::interactive) fn project_tool_result(
        &mut self,
        block_id: BlockId,
        output: &str,
        is_error: bool,
        details: Option<&ToolResultDetails>,
    ) {
        let output_details = details.and_then(|details| details.output.as_ref());
        if !is_error
            && output_details.is_none()
            && let Some(meta) = self.tool_block_meta.get(&block_id)
            && meta.name.eq_ignore_ascii_case("bash")
            && let Ok(args) = serde_json::from_str::<serde_json::Value>(&meta.args)
            && args["background"].as_bool() != Some(true)
            && let Ok(receipt) = serde_json::from_str::<serde_json::Value>(output)
            && receipt["status"] == "background_started"
            && receipt["execution_id"].is_string()
            && let Ok(completion) = serde_json::from_value(receipt["completion"].clone())
        {
            let label =
                bash_execution_label(phi_sdk::agent_instance::BashMode::Background, completion);
            let suffix = format!(
                " · {label}{}",
                meta.display.title_suffix.as_deref().unwrap_or_default()
            );
            if let Some(block) = self.touch_block(block_id) {
                block
                    .block
                    .set_title_suffix(vec![StyledSegment::new(suffix, ThemeColor::Dim)]);
            }
        }
        let status = if is_error {
            BlockStatus::Error
        } else {
            BlockStatus::Success
        };
        if let Some(diff) = details.and_then(|details| details.diff.as_ref()) {
            self.set_tool_diff_view_status(block_id, tool_diff_view(diff), status);
        } else {
            self.set_tool_output(block_id, output, status, output_details);
        }
        if let Some(calls) = details.and_then(|details| details.nested_calls.as_ref()) {
            for call in &calls.calls {
                self.project_nested_tool_call(call);
            }
        }
        self.finish_nested_calls(block_id);
        if !is_error
            && let Some(details) = details.filter(|details| !details.images.is_empty())
            && self
                .tool_block_meta
                .get(&block_id)
                .is_some_and(|meta| meta.name == "Read")
            && let Some(position) = self.block_positions.get(&block_id).copied()
        {
            let start = self.blocks.len();
            for source in &details.images {
                let id = self.push_image_block(BlockRole::Event, super::image_block(source));
                self.set_block_group(id, block_id);
            }
            let images = self.blocks.split_off(start);
            self.blocks.splice(position + 1..position + 1, images);
            self.reindex_blocks();
        }
    }

    pub(in crate::interactive) fn refresh_tool_timing(&mut self, now: Instant) -> bool {
        let updates: Vec<_> = self
            .tool_block_meta
            .iter_mut()
            .filter_map(|(&id, meta)| {
                let Some(ToolTimer::Elapsed {
                    started_at,
                    last_observed_at,
                }) = &mut meta.tool_timer
                else {
                    return None;
                };
                if now.saturating_duration_since(*last_observed_at) < TOOL_TIMER_INTERVAL {
                    return None;
                }
                *last_observed_at = now;
                Some((id, elapsed_label(*started_at, now)))
            })
            .collect();
        let mut changed = false;
        for (id, label) in updates {
            changed |= self.set_tool_footer(id, Some(label));
        }
        changed
    }

    pub(in crate::interactive) fn project_tool_execution_timing(
        &mut self,
        tool_call_id: &str,
        started_at: chrono::DateTime<chrono::Utc>,
        duration_ms: Option<u64>,
    ) -> bool {
        // Terminal events remove live routing, but the displayed block can still receive timing.
        let Some(id) = self.blocks.iter().rev().find_map(|block| {
            (block.tool_call_id.as_deref() == Some(tool_call_id) && self.is_bash_block(block.id))
                .then_some(block.id)
        }) else {
            return false;
        };
        let meta = self
            .tool_block_meta
            .get_mut(&id)
            .expect("Bash block metadata");
        if let Some(duration_ms) = duration_ms {
            meta.tool_timer = Some(ToolTimer::Stopped);
            return self.set_tool_footer(
                id,
                Some(format!(
                    "Took {:.1}s",
                    Duration::from_millis(duration_ms).as_secs_f64()
                )),
            );
        }
        if !matches!(meta.tool_timer, Some(ToolTimer::Pending)) {
            return false;
        }
        let elapsed = chrono::Utc::now()
            .signed_duration_since(started_at)
            .to_std()
            .unwrap_or_default();
        let now = Instant::now();
        let started_at = now.checked_sub(elapsed).unwrap_or(now);
        meta.tool_timer = Some(ToolTimer::Elapsed {
            started_at,
            last_observed_at: now,
        });
        self.set_tool_footer(id, Some(elapsed_label(started_at, now)))
    }

    fn is_bash_block(&self, id: BlockId) -> bool {
        self.tool_block_meta
            .get(&id)
            .is_some_and(|meta| meta.tool_timer.is_some())
    }

    fn stop_bash_timer(&mut self, id: BlockId) {
        let Some(meta) = self.tool_block_meta.get_mut(&id) else {
            return;
        };
        if matches!(
            meta.tool_timer,
            Some(ToolTimer::Pending | ToolTimer::Elapsed { .. })
        ) {
            meta.tool_timer = Some(ToolTimer::Stopped);
            self.set_tool_footer(id, None);
        }
    }

    fn set_tool_footer(&mut self, id: BlockId, label: Option<String>) -> bool {
        let footer = label
            .map(|label| StyledLine::new(format!("{TOOL_BODY_INDENT}{label}"), ThemeColor::Dim));
        if self
            .block(id)
            .is_none_or(|block| block.block.footer == footer)
        {
            return false;
        }
        let Some(block) = self.touch_block(id) else {
            return false;
        };
        block.block.set_footer(footer);
        true
    }

    pub(in crate::interactive) fn set_block_group(&mut self, id: BlockId, group_id: BlockId) {
        if let Some(block) = self.touch_block(id) {
            block.group_id = group_id;
        }
    }

    pub(in crate::interactive) fn set_block_status(&mut self, id: BlockId, status: BlockStatus) {
        if let Some(block) = self.touch_block(id) {
            block.block.set_status(status);
        }
    }

    pub(in crate::interactive) fn set_text_block(
        &mut self,
        id: BlockId,
        text: impl Into<BlockText>,
    ) {
        self.replace_text_block(id, text.into());
    }

    pub(in crate::interactive) fn set_shared_text_block(
        &mut self,
        id: BlockId,
        text: &phi_sdk::transcript::SharedText,
    ) {
        self.set_text_block(id, BlockText::shared(text.shared()));
    }

    fn replace_text_block(&mut self, id: BlockId, text: BlockText) {
        if let Some(block) = self.touch_block(id) {
            block.block.set_body(BlockBody::Text(text));
        }
    }

    fn append_text_block(&mut self, id: BlockId, text: &str) {
        if let Some(block) = self.touch_block(id) {
            block.block.append_text(text);
        }
    }

    pub(in crate::interactive) fn set_tool_output(
        &mut self,
        id: BlockId,
        output: &str,
        status: BlockStatus,
        details: Option<&ToolOutputDetails>,
    ) {
        let view = self.tool_block_meta.get(&id);
        let (notice, replacement) = if view.is_some_and(|view| view.name == "Write") {
            let notice = (status == BlockStatus::Error && !output.is_empty())
                .then(|| (format!("Error: {output}"), ThemeColor::Error));
            (notice, None)
        } else {
            let bash_details =
                details.filter(|_| view.is_some_and(|meta| meta.name.eq_ignore_ascii_case("bash")));
            let notice = bash_details
                .and_then(bash_output_notice)
                .map(|text| (text, ThemeColor::Warning));
            let output = if status == BlockStatus::Success {
                let output = bash_details
                    .and_then(|details| details.strip_truncation_notice(output))
                    .unwrap_or(output);
                view.and_then(|view| view.display.content.as_deref())
                    .map_or_else(
                        || output.to_owned(),
                        |content| format!("{content}\n{output}"),
                    )
            } else {
                output.to_owned()
            };
            let is_codemode = view.is_some_and(|view| view.name == "Codemode");
            let expanded = self.blocks_expanded.unwrap_or_else(|| {
                if is_codemode {
                    self.block_is_expanded(id)
                } else {
                    view.is_some_and(|view| view.display.expand)
                }
            });
            self.stop_bash_timer(id);
            let body = if is_codemode {
                codemode_output_body(&output)
            } else {
                BlockBody::Output(output.into())
            };
            (notice, Some((body, expanded)))
        };
        if let Some(block) = self.touch_block(id) {
            if let Some((body, expanded)) = replacement {
                block.block.set_body(body);
                block.block.set_expanded(expanded);
            }
            block.block.set_output_notice(notice);
            block.block.set_status(status);
        }
    }

    #[cfg(test)]
    fn set_tool_diff(&mut self, id: BlockId, diff: DiffView) {
        self.set_tool_diff_view_status(id, diff, BlockStatus::Success);
    }

    pub(in crate::interactive) fn set_tool_diff_status(
        &mut self,
        id: BlockId,
        diff: impl AsRef<str>,
        status: BlockStatus,
    ) {
        self.set_tool_diff_view_status(id, DiffView::from_prefixed_text(diff.as_ref()), status);
    }

    fn set_tool_diff_view_status(&mut self, id: BlockId, diff: DiffView, status: BlockStatus) {
        self.stop_bash_timer(id);
        if let Some(block) = self.touch_block(id) {
            if !matches!(&block.block.body, BlockBody::Diff(current) if current == &diff) {
                let expanded =
                    !matches!(block.block.body, BlockBody::Diff(_)) || block.block.is_expanded();
                block.block.set_body(BlockBody::Diff(diff));
                block.block.set_output_notice(None);
                block.block.set_expanded(expanded);
            }
            block.block.set_status(status);
        }
    }

    pub(in crate::interactive) fn block_is_expanded(&self, id: BlockId) -> bool {
        self.block(id)
            .is_some_and(|block| block.block.is_expanded())
    }

    pub(in crate::interactive) fn complete_thinking_block(&mut self, id: BlockId) {
        if let Some(block) = self.touch_block(id) {
            block.block.set_status(BlockStatus::Success);
        }
    }

    pub(in crate::interactive) fn set_tool_failed(&mut self, id: BlockId) {
        self.stop_bash_timer(id);
        if let Some(block) = self.touch_block(id) {
            block.block.set_status(BlockStatus::Error);
        }
    }

    pub(in crate::interactive) fn retire_transcript_before(&mut self, first_retained: BlockId) {
        let Some(mut drain_end) = self.block_positions.get(&first_retained).copied() else {
            return;
        };
        let retained_group = self.blocks[drain_end].group_id;
        while drain_end > 0 && self.blocks[drain_end - 1].group_id == retained_group {
            drain_end -= 1;
        }
        if let Some(pinned) = self.first_pinned_position(drain_end) {
            drain_end = pinned;
        }
        if drain_end == 0 {
            return;
        }
        self.retired_history_blocks = self.retired_history_blocks.saturating_add(
            self.blocks[..drain_end]
                .iter()
                .filter(|block| !block.view_notice)
                .count(),
        );
        let retired = self
            .blocks
            .drain(..drain_end)
            .map(|block| block.id)
            .collect::<std::collections::HashSet<_>>();
        self.block_positions.clear();
        self.block_positions.extend(
            self.blocks
                .iter()
                .enumerate()
                .map(|(position, block)| (block.id, position)),
        );
        self.tool_block_meta
            .retain(|block_id, _| !retired.contains(block_id));
        self.summary_entries
            .retain(|block_id, _| !retired.contains(block_id));
    }

    fn first_pinned_position(&self, before: usize) -> Option<usize> {
        self.blocks[..before]
            .iter()
            .position(|block| self.block_is_pinned(block.id))
    }

    fn block_is_pinned(&self, id: BlockId) -> bool {
        self.is_live_block(id)
            || self
                .blocks
                .iter()
                .any(|block| block.parent_id == Some(id) && self.is_live_block(block.id))
    }

    fn is_live_block(&self, id: BlockId) -> bool {
        self.focused_block == Some(id)
            || self.block(id).is_some_and(|block| {
                block.view_notice && block.block.status == BlockStatus::Running
            })
            || self.live_run.as_ref().is_some_and(|run| {
                run.assistant_block == Some(id)
                    || run.reasoning_block == Some(id)
                    || run.active_tool_block == Some(id)
                    || run.tool_blocks.values().any(|block_id| *block_id == id)
            })
    }

    pub(in crate::interactive) fn toggle_all_collapsible_blocks(&mut self) -> bool {
        if self.buffer_initialized && self.buffer_first_block.is_none() {
            return false;
        }
        let first = self
            .buffer_first_block
            .and_then(|id| self.block_positions.get(&id))
            .copied()
            .unwrap_or(0);
        let blocks = &mut self.blocks[first..];
        let expanded = self.blocks_expanded.map_or_else(
            || {
                blocks
                    .iter()
                    .any(|block| block.block.is_collapsible() && !block.block.is_expanded())
            },
            |expanded| !expanded,
        );
        let mut changed = false;
        for block in blocks {
            changed |= block.block.set_expanded(expanded);
        }
        if changed {
            self.blocks_expanded = Some(expanded);
            self.projection_revision = self.projection_revision.saturating_add(1);
        }
        changed
    }

    fn push_block(&mut self, role: BlockRole, mut block: TranscriptBlock) -> BlockId {
        if let Some(expanded) = self.blocks_expanded {
            block.set_expanded(expanded);
        }
        let id = self.allocate_block_id();
        let position = self.blocks.len();
        self.blocks.push(UiBlock {
            id,
            group_id: id,
            parent_id: None,
            agent_container: false,
            view_notice: false,
            tool_call_id: None,
            role,
            block: block.into(),
        });
        self.block_positions.insert(id, position);
        self.focused_block = Some(id);
        self.projection_revision = self.projection_revision.saturating_add(1);
        id
    }

    fn block(&self, id: BlockId) -> Option<&UiBlock> {
        self.block_positions
            .get(&id)
            .and_then(|position| self.blocks.get(*position))
    }

    fn touch_block(&mut self, id: BlockId) -> Option<&mut UiBlock> {
        let position = *self.block_positions.get(&id)?;
        self.projection_revision = self.projection_revision.saturating_add(1);
        self.blocks.get_mut(position)
    }

    fn allocate_block_id(&mut self) -> BlockId {
        let id = self.next_block_id;
        self.next_block_id = self.next_block_id.saturating_add(1);
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive::components::format::{
        format_default_tool_display, format_tool_display,
    };

    #[test]
    fn compaction_header_uses_normal_text_and_hides_summary() {
        let mut view = ConversationView::default();
        view.project_compaction("Previous decisions", 123_274);
        let render = |view: &mut ConversationView| {
            view.materialize(phi_tui::TranscriptRenderRequest {
                width: 100,
                row_budget: 128,
                projection_revision: view.projection_revision,
                theme_revision: 0,
                expansion_key_hint: Some("ctrl+o"),
                text_expansion_row_limit: None,
            })
        };
        let collapsed = render(&mut view);
        assert_eq!(collapsed.lines.len(), 1);
        let line = &collapsed.lines[0];
        assert_eq!(
            line.text.trim_end(),
            "[compaction] Compacted from 123,274 tokens (ctrl+o to expand)"
        );
        assert_eq!(
            line.segments
                .iter()
                .find(|segment| segment.text().starts_with("[compaction]"))
                .unwrap()
                .color(),
            ThemeColor::Default
        );

        assert!(view.toggle_all_collapsible_blocks());
        let expanded = render(&mut view);
        assert!(
            expanded
                .lines
                .iter()
                .any(|line| line.text.contains("Previous decisions"))
        );
    }

    #[test]
    fn turn_summary_boundaries() {
        use phi_sdk::{PhiEvent, PhiUsage};

        let session = crate::session::new(
            "test-provider",
            "claude-sonnet-4.6",
            128_000,
            &std::env::temp_dir(),
        );
        let started_at = chrono::Utc::now();
        let anchor = Some("end-entry");
        for (calls, seconds, status, leaf, usage, expected) in [
            (4, 103, ExecutionStatus::Completed, anchor, true, None),
            (5, 103, ExecutionStatus::Completed, None, false, None),
            (5, 4, ExecutionStatus::Completed, anchor, true, Some("4s")),
            (
                5,
                103,
                ExecutionStatus::Cancelled,
                anchor,
                false,
                Some("1m 43s"),
            ),
        ] {
            let mut view = ConversationView::default();
            view.project_main_event(
                PhiEvent::TurnStarted {
                    submission_id: None,
                    prompt: "inspect".into(),
                    source: "interactive".into(),
                },
                Some(("turn", &session)),
            );
            let mut progress = ExecutionProgress {
                turn_id: "turn".into(),
                started_at,
                status: ExecutionStatus::Running,
                duration_ms: seconds * 1000,
                cancellation_reason: None,
                terminal_leaf_id: None,
                usage: if usage {
                    PhiUsage {
                        input_tokens: 24_800,
                        output_tokens: 1_200,
                        cache_read: 10_000,
                        ..Default::default()
                    }
                } else {
                    PhiUsage::default()
                },
                tool_uses: calls,
                current_tools: Vec::new(),
                last_tool: None,
            };
            assert!(!view.project_turn_progress(&progress));
            progress.status = status;
            progress.terminal_leaf_id = leaf.map(str::to_owned);
            progress.turn_id = "other-turn".into();
            assert!(!view.project_turn_progress(&progress));
            view.project_main_run_finished();
            let before_finish = view.blocks.len();
            progress.turn_id = "turn".into();
            assert_eq!(view.project_turn_progress(&progress), expected.is_some());
            assert!(!view.project_turn_progress(&progress));
            let summaries = &view.blocks[before_finish..];
            assert_eq!(summaries.len(), usize::from(expected.is_some()));
            if let Some(duration) = expected {
                let summary = &summaries[0];
                assert_eq!(summary.role, BlockRole::Event);
                let BlockBody::Styled(lines) = &summary.block.body else {
                    panic!("expected a styled summary");
                };
                let [line] = lines.as_slice() else {
                    panic!("expected a single summary line");
                };
                assert_eq!(line.fg, ThemeColor::Dim);
                let tokens = if usage { " · ↑24.8k ↓1.2k" } else { "" };
                assert_eq!(
                    line.text,
                    format!("(test-provider) claude-sonnet-4.6 cooked for {duration}{tokens}"),
                );
            }
        }
    }

    #[test]
    fn codemode_source_is_verbatim_in_tool_headers() {
        let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
        else {
            return;
        };
        let home = home.to_string_lossy();
        if home.is_empty() || home == "/" {
            return;
        }
        let source = format!(
            "return {{path: {}}};",
            serde_json::json!(format!("{home}/file"))
        );
        let args = serde_json::json!({"code": source});
        let mut view = ConversationView::default();
        let direct = view.project_tool_block("Codemode", args.to_string());
        let expected = format!("[{source}]");
        assert_eq!(
            view.block(direct).unwrap().block.input.as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn new_diff_expands_after_codemode_was_collapsed() {
        let mut state = ConversationView::default();
        let parent = state.project_tool_call_started(
            "script",
            "Codemode",
            r#"{"code":"return 1;"}"#,
            ToolDisplay::default(),
        );
        state.touch_block(parent).unwrap().block.set_expanded(true);
        assert!(state.toggle_all_collapsible_blocks());
        assert!(!state.block_is_expanded(parent));
        assert!(state.project_tool_call_finished("script", "1", false, None));

        let edit = state.project_tool_block("Edit", r#"{"path":"README.md"}"#);
        let diff = DiffView::from_prefixed_text("+1 updated document");
        state.set_tool_diff(edit, diff.clone());
        assert!(state.block_is_expanded(edit));
        state.touch_block(edit).unwrap().block.set_expanded(false);
        state.set_tool_diff(edit, diff);
        assert!(!state.block_is_expanded(edit));
        state.set_tool_diff(edit, DiffView::from_prefixed_text("+1 another update"));
        assert!(!state.block_is_expanded(edit));
    }

    #[test]
    fn codemode_completion_preserves_expansion_and_previews_only_text_regions() {
        let source = "const value = 1;\n".repeat(20) + "return value;";
        let args = serde_json::json!({"code": source}).to_string();
        let first = format!("first\n{}hidden-first", "a".repeat(200));
        let second = format!("second\n{}hidden-second", "界".repeat(200));
        let console = format!("console\n{}hidden-console", "c".repeat(200));
        let diagnostic = format!("Script error: {}diagnostic-end", "error ".repeat(30));
        let path = "[Full output: /tmp/phi-codemode-preview.txt]";
        for (include_console, expanded) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let console_output = if include_console {
                format!("<console_output>\n{console}\n</console_output>\n")
            } else {
                String::new()
            };
            let output = format!(
                "Script failed\nOutput:\n==> text 1/2 <==\n{first}\n==> text 2/2 <==\n{second}\n{console_output}<script_error>\n{diagnostic}\nTool effects are not undone.\n</script_error>\n{path}"
            );
            let mut state = ConversationView::default();
            let parent = state.project_tool_call_started(
                "script",
                "Codemode",
                &args,
                format_default_tool_display("Codemode", &args).unwrap(),
            );
            state
                .touch_block(parent)
                .unwrap()
                .block
                .set_expanded(expanded);
            assert_eq!(
                state.block(parent).unwrap().block.input.as_deref(),
                Some(format!("[{source}]").as_str())
            );
            assert!(state.project_tool_call_finished("script", &output, true, None));
            assert_eq!(state.block_is_expanded(parent), expanded);
            assert_eq!(
                state.block(parent).unwrap().block.status,
                BlockStatus::Error
            );
            let rendered = state.materialize(phi_tui::TranscriptRenderRequest {
                width: 100,
                row_budget: 256,
                projection_revision: state.projection_revision,
                theme_revision: 0,
                expansion_key_hint: Some("ctrl+o"),
                text_expansion_row_limit: None,
            });
            let text = rendered
                .lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if expanded {
                assert!(text.contains("==> text 1/2 <=="));
                assert!(text.contains("==> text 2/2 <=="));
                assert_eq!(text.contains("<console_output>"), include_console);
                assert_eq!(text.contains("</console_output>"), include_console);
                assert!(text.contains("<script_error>"));
                assert!(text.contains("</script_error>"));
                let compact = text.split_whitespace().collect::<String>();
                assert_eq!(
                    compact.matches("...").count(),
                    if include_console { 3 } else { 2 }
                );
                for hidden in ["hidden-first", "hidden-second", "hidden-console"] {
                    assert!(!text.contains(hidden));
                }
                assert!(text.contains("diagnostic-end"));
                for segment in rendered.lines.iter().flat_map(|line| &line.segments) {
                    if segment.text().contains("...") {
                        assert_eq!(segment.color(), ThemeColor::Dim);
                    }
                }
                assert!(text.contains(path));
            } else {
                let line_count = if include_console { 17 } else { 13 };
                assert!(text.contains(&format!("+{line_count} lines")));
                assert!(!text.contains(path));
                assert!(!text.contains("<script_error>"));
                assert!(!text.contains("Script error:"));
            }
        }
    }

    #[test]
    fn collapsed_codemode_hides_short_diagnostics() {
        let mut view = ConversationView::default();
        let id = view.project_tool_block("Codemode", r#"{"code":"throw 1"}"#);
        view.project_tool_result(
            id,
            "Script failed\n<script_error>\nboom\n</script_error>",
            true,
            None,
        );
        let rendered = view.materialize(phi_tui::TranscriptRenderRequest {
            width: 100,
            row_budget: 128,
            projection_revision: view.projection_revision,
            theme_revision: 0,
            expansion_key_hint: Some("ctrl+o"),
            text_expansion_row_limit: None,
        });
        assert!(
            rendered
                .lines
                .iter()
                .any(|line| line.text.contains("+4 lines"))
        );
        assert!(!rendered.lines.iter().any(|line| line.text.contains("boom")));
    }

    #[test]
    fn nested_write_renders_header_without_content() {
        let call = NestedToolCall {
            id: "script/1".into(),
            parent_tool_call_id: "script".into(),
            name: "Write".into(),
            status: NestedCallStatus::Running,
            arguments: Some(serde_json::json!({"path": "notes.txt", "content": "file body"})),
            argument_omission: None,
            duration_ms: 0,
            error: None,
            details: None,
        };
        for replay in [false, true] {
            let mut view = ConversationView::default();
            view.project_tool_call_started("script", "Codemode", "{}", None);
            if replay {
                let mut completed = call.clone();
                completed.status = NestedCallStatus::Ok;
                view.project_tool_call_finished(
                    "script",
                    "",
                    false,
                    Some(&ToolResultDetails {
                        nested_calls: Some(phi_sdk::tools::NestedCalls {
                            calls: vec![completed],
                            complete: true,
                        }),
                        ..ToolResultDetails::default()
                    }),
                );
            } else {
                assert!(view.project_nested_tool_call(&call));
            }
            let rendered = view.materialize(phi_tui::TranscriptRenderRequest {
                width: 80,
                row_budget: 128,
                projection_revision: view.projection_revision,
                theme_revision: 0,
                expansion_key_hint: Some("ctrl+o"),
                text_expansion_row_limit: None,
            });
            assert!(
                rendered
                    .lines
                    .iter()
                    .any(|line| line.text.contains("Write [notes.txt]"))
            );
            assert!(
                !rendered
                    .lines
                    .iter()
                    .any(|line| line.text.contains("file body"))
            );
        }
    }

    #[test]
    fn nested_edit_renders_recorded_path_or_dim_notice() {
        for replay in [false, true] {
            let mut view = ConversationView::default();
            view.project_tool_call_started("script", "Codemode", "{}", None);
            let with_path = NestedToolCall {
                id: "script/1".into(),
                parent_tool_call_id: "script".into(),
                name: "Edit".into(),
                status: NestedCallStatus::Ok,
                arguments: Some(serde_json::json!({"path": "README.md"})),
                argument_omission: Some(NestedArgumentOmission::CallLimit {
                    limit_bytes: 8 * 1024,
                }),
                duration_ms: 0,
                error: None,
                details: None,
            };
            let without_path = NestedToolCall {
                id: "script/2".into(),
                arguments: None,
                argument_omission: None,
                ..with_path.clone()
            };
            let calls = vec![with_path, without_path];
            if replay {
                assert!(view.project_tool_call_finished(
                    "script",
                    "",
                    false,
                    Some(&ToolResultDetails {
                        nested_calls: Some(phi_sdk::tools::NestedCalls {
                            calls,
                            complete: false
                        }),
                        ..ToolResultDetails::default()
                    }),
                ));
            } else {
                for call in &calls {
                    assert!(view.project_nested_tool_call(call));
                }
            }
            let with_path = &view.blocks[1].block;
            assert_eq!(with_path.input.as_deref(), Some("[README.md]"));
            assert_eq!(
                with_path.output_notice,
                Some((
                    "└╴ Argument preview omitted: exceeds 8 KiB per call".into(),
                    ThemeColor::Dim,
                ))
            );
            let without_path = &view.blocks[2].block;
            assert_eq!(
                without_path.output_notice,
                Some(("└╴ File path not recorded".into(), ThemeColor::Dim))
            );
            let rendered = view.materialize(phi_tui::TranscriptRenderRequest {
                width: 80,
                row_budget: 128,
                projection_revision: view.projection_revision,
                theme_revision: 0,
                expansion_key_hint: Some("ctrl+o"),
                text_expansion_row_limit: None,
            });
            assert!(rendered.lines.windows(2).any(|rows| {
                rows[0].text.trim_end().ends_with("Edit [ ]")
                    && rows[1].text.contains("└╴ File path not recorded")
            }));
        }
    }

    #[test]
    fn nested_calls_keep_identity_status_and_visibility_under_collapsed_script() {
        let mut state = ConversationView::default();
        let parent = state.project_tool_call_started(
            "script",
            "Codemode",
            r#"{"code":"return 1;"}"#,
            ToolDisplay::default(),
        );
        let mut call = NestedToolCall {
            id: "script/1".into(),
            parent_tool_call_id: "script".into(),
            name: "Read".into(),
            status: NestedCallStatus::Running,
            arguments: Some(serde_json::json!({"path": "README.md"})),
            argument_omission: None,
            duration_ms: 0,
            error: None,
            details: None,
        };
        assert!(state.project_event(phi_sdk::PhiEvent::NestedToolCall { call: call.clone() }));
        let child = state.nested_tool_block(parent, &call.id).unwrap();
        assert_eq!(
            state.block(child).unwrap().block.status,
            BlockStatus::Running
        );
        assert!(!state.block_is_expanded(parent));
        let mut pending = call.clone();
        pending.id = "script/2".into();
        assert!(state.project_nested_tool_call(&pending));
        let pending_id = state.nested_tool_block(parent, &pending.id).unwrap();
        let rendered = state.materialize(phi_tui::TranscriptRenderRequest {
            width: 80,
            row_budget: 128,
            projection_revision: state.projection_revision,
            theme_revision: 0,
            expansion_key_hint: Some("ctrl+o"),
            text_expansion_row_limit: None,
        });
        assert!(
            rendered
                .lines
                .iter()
                .any(|line| line.text.contains("Read [README.md]"))
        );
        call.status = NestedCallStatus::Error;
        call.error = Some("read denied".into());
        call.duration_ms = 1500;
        assert!(state.project_event(phi_sdk::PhiEvent::NestedToolCall { call: call.clone() }));
        let mut completed = pending.clone();
        completed.id = "script/3".into();
        completed.name = "Edit".into();
        completed.status = NestedCallStatus::Ok;
        assert!(state.project_tool_call_finished(
            "script",
            "caught error",
            false,
            Some(&ToolResultDetails {
                nested_calls: Some(phi_sdk::tools::NestedCalls {
                    calls: vec![call, completed.clone()],
                    complete: true
                }),
                ..ToolResultDetails::default()
            })
        ));
        assert_eq!(state.blocks.len(), 4);
        let completed_id = state.nested_tool_block(parent, &completed.id).unwrap();
        let completed_block = &state.block(completed_id).unwrap().block;
        assert_eq!(completed_block.status, BlockStatus::Success);
        assert_eq!(completed_block.input.as_deref(), Some("[README.md]"));
        assert_eq!(
            state.block(pending_id).unwrap().block.status,
            BlockStatus::Idle
        );
        assert!(
            state
                .block(pending_id)
                .unwrap()
                .block
                .footer
                .as_ref()
                .unwrap()
                .text
                .contains("Status unavailable")
        );
        assert_eq!(
            state.block(parent).unwrap().block.status,
            BlockStatus::Success
        );
        let block = &state.block(child).unwrap().block;
        assert_eq!(block.status, BlockStatus::Error);
        assert!(matches!(&block.body, BlockBody::Output(text) if text.is_empty()));
        assert!(block.footer.as_ref().unwrap().text.contains("Took 1.5s"));
        assert!(
            matches!(&state.block(completed_id).unwrap().block.body, BlockBody::Output(text) if text.is_empty())
        );
        assert_eq!(state.blocks_expanded, None);
        let edit = state.project_tool_block("Edit", r#"{"path":"README.md"}"#);
        state.set_tool_diff(edit, DiffView::from_prefixed_text("+1 independent edit"));
        assert!(state.block_is_expanded(edit));
        assert_eq!(state.block(edit).unwrap().parent_id, None);
    }

    #[test]
    fn read_result_image_stays_with_its_tool_block() {
        let mut view = ConversationView::default();
        let read = view.project_tool_block("Read", r#"{"path":"/tmp/image.png"}"#);
        let next = view.project_tool_block("Read", r#"{"path":"/tmp/notes.txt"}"#);
        let details = ToolResultDetails {
            images: vec![phi_sdk::transcript::ImageSource::Base64 {
                data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNgAAIAAAUAAen63NgAAAAASUVORK5CYII=".into(),
                mime_type: "image/png".into(),
            }],
            ..Default::default()
        };
        view.project_tool_result(read, "Image: /tmp/image.png", false, Some(&details));
        assert_eq!(view.blocks[0].id, read);
        assert_eq!(view.blocks[1].group_id, read);
        assert!(matches!(view.blocks[1].block.body, BlockBody::Image(_)));
        assert_eq!(view.blocks[2].id, next);
    }

    #[test]
    fn read_headers_preserve_registered_input() {
        let args = r#"{"path":"notes:1-4","offset":2,"limit":3}"#;
        let range_result = "(100 lines, showing lines 2-3)\ntext";
        for (name, custom, output, is_error, expected) in [
            ("read", None, range_result, false, "[notes:1-4:2-4]"),
            ("Read", None, "read failed", true, "[notes:1-4:2-4]"),
            (
                "Read",
                Some("{custom summary}"),
                range_result,
                false,
                "[{custom summary}]",
            ),
        ] {
            let mut view = ConversationView::default();
            let id = if let Some(input) = custom {
                let display = ToolDisplay {
                    input: Some(input.into()),
                    ..Default::default()
                };
                let id = view.project_tool_call_started("read-live", name, args, display);
                assert!(view.project_tool_call_finished("read-live", output, is_error, None));
                id
            } else {
                let id = view.project_tool_block(name, args);
                view.project_tool_result(id, output, is_error, None);
                id
            };
            let block = &view.block(id).unwrap().block;
            assert_eq!(block.title, "Read");
            assert_eq!(block.input.as_deref(), Some(expected));
            assert!(matches!(&block.body, BlockBody::Output(text) if text == output));
        }
    }

    #[test]
    fn bash_renders_result_and_separate_truncation_notice() {
        let mut view = ConversationView::default();
        let id = view.project_tool_block("Bash", r#"{"command":"example"}"#);
        let path = "/tmp/bash-output.log";
        let output = format!(
            "one\ntwo\nthree\nfour\nfive\n\n[Showing lines 6-10 of 10 (50.0KB limit). Full output: {path}]"
        );
        let mut details = ToolResultDetails {
            output: Some(phi_sdk::tools::ToolOutputDetails {
                total_bytes: 100_000,
                total_lines: 10,
                truncation: Some(ToolOutputTruncation::Bytes {
                    limit: 50 * 1024,
                    retained_lines: 5,
                }),
                full_output_path: Some(path.into()),
                exit_code: 0,
            }),
            ..Default::default()
        };
        view.project_tool_result(id, &output, false, Some(&details));
        let block = &view.block(id).unwrap().block;
        assert!(
            matches!(&block.body, BlockBody::Output(text) if text == "one\ntwo\nthree\nfour\nfive")
        );
        assert!(block.output_notice.is_some());

        let failed_output = format!("{output}\n\nCommand exited with code 1");
        details.output.as_mut().unwrap().exit_code = 1;
        view.project_tool_result(id, &failed_output, true, Some(&details));
        view.set_tool_footer(id, Some("Took 1.2s".into()));
        let rendered = view.materialize(phi_tui::TranscriptRenderRequest {
            width: 120,
            row_budget: 128,
            projection_revision: view.projection_revision,
            theme_revision: 0,
            expansion_key_hint: Some("ctrl+o"),
            text_expansion_row_limit: None,
        });
        let lines = rendered
            .lines
            .iter()
            .map(|line| line.text.trim())
            .collect::<Vec<_>>();
        let result_notice =
            "[Showing lines 6-10 of 10 (50.0KB limit). Full output: /tmp/bash-output.log]";
        let ui_notice =
            "[Full output: /tmp/bash-output.log. Truncated: 5 lines shown (50.0KB limit)]";
        assert_eq!(
            &lines[lines.len() - 5..],
            [
                result_notice,
                "",
                "Command exited with code 1",
                ui_notice,
                "Took 1.2s"
            ]
        );
        let block = &view.block(id).unwrap().block;
        assert!(matches!(&block.body, BlockBody::Output(text) if text == failed_output.as_str()));
        assert!(
            rendered.lines[rendered.lines.len() - 2]
                .segments
                .iter()
                .any(|segment| {
                    segment.text().starts_with("[Full output:")
                        && segment.color() == ThemeColor::Warning
                })
        );

        let partial = details.output.as_mut().unwrap();
        partial.exit_code = 0;
        partial.truncation = Some(ToolOutputTruncation::PartialLine {
            limit: 50 * 1024,
            retained_bytes: 4,
            original_bytes: 80 * 1024,
        });
        let partial_output =
            format!("tail\n\n[Showing last 4B of line 10 (line is 80.0KB). Full output: {path}]");
        view.project_tool_result(id, &partial_output, false, Some(&details));
        let block = &view.block(id).unwrap().block;
        assert!(matches!(&block.body, BlockBody::Output(text) if text == "tail"));
        assert_eq!(
            block.output_notice.as_ref().map(|(text, _)| text.as_str()),
            Some("[Full output: /tmp/bash-output.log. Truncated: 1 lines shown (50.0KB limit)]")
        );

        let complete = details.output.as_mut().unwrap();
        complete.truncation = None;
        view.project_tool_result(id, &output, false, Some(&details));
        let block = &view.block(id).unwrap().block;
        assert!(matches!(&block.body, BlockBody::Output(text) if text == output.as_str()));
        assert!(block.output_notice.is_none());
    }

    #[test]
    fn bash_handoff_projects_effective_mode() {
        let shell_output = ToolResultDetails {
            output: Some(phi_sdk::tools::ToolOutputDetails {
                total_bytes: 100,
                total_lines: 1,
                truncation: None,
                full_output_path: None,
                exit_code: 0,
            }),
            ..Default::default()
        };
        for (completion, details, expected) in [
            ("passive", None, " · background-passive (timeout 20s)"),
            ("resume", None, " · background-resume (timeout 20s)"),
            ("resume", Some(&shell_output), " (timeout 20s)"),
        ] {
            let mut state = ConversationView::default();
            let args = r#"{"command":"printf ready","timeout":20}"#;
            let live = state.project_tool_call_started(
                "bash-live",
                "Bash",
                args,
                format_tool_display("Bash", args),
            );
            let history = state.project_tool_block("Bash", args);
            let receipt = serde_json::json!({
                "status": "background_started",
                "execution_id": "bash-execution",
                "completion": completion,
            })
            .to_string();
            assert!(state.project_tool_call_finished("bash-live", &receipt, false, details));
            state.project_tool_result(history, &receipt, false, details);
            for id in [live, history] {
                assert_eq!(
                    state
                        .block(id)
                        .unwrap()
                        .block
                        .title_suffix
                        .first()
                        .map(StyledSegment::text),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn custom_displays_keep_header_and_result_fields_separate() {
        let args = r#"{"command":"pwd","timeout":20}"#;
        for (title, input, expected_input, suffix) in [
            (None, None, None, None),
            (Some("custom label"), Some(""), Some(""), None),
            (
                Some("custom label"),
                Some("{custom}\nnext line"),
                Some("[{custom}\nnext line]"),
                Some(" (metadata)"),
            ),
        ] {
            let display = ToolDisplay {
                title: title.map(str::to_string),
                input: input.map(str::to_string),
                title_suffix: suffix.map(str::to_string),
                content: Some("result prefix".into()),
                ..ToolDisplay::default()
            };
            for (is_error, status, expected_output) in [
                (false, BlockStatus::Success, "result prefix\nresult"),
                (true, BlockStatus::Error, "result"),
            ] {
                let mut state = ConversationView::default();
                let live = state.project_tool_call_started("live", "Bash", args, display.clone());
                assert!(state.project_tool_call_finished("live", "result", is_error, None));
                let block = &state.block(live).unwrap().block;
                assert_eq!(block.title, title.unwrap_or("Bash"));
                assert_eq!(block.input.as_deref(), expected_input);
                assert_eq!(block.title_suffix.first().map(StyledSegment::text), suffix);
                assert_eq!(block.status, status);
                assert_eq!(block.output_preview, OutputPreview::Tail);
                assert!(matches!(&block.body, BlockBody::Output(text) if text == expected_output));
            }
        }
    }

    #[test]
    fn agent_header_refresh_preserves_child_status_suffix() {
        let mut view = ConversationView::default();
        let display = |suffix: &str| ToolDisplay {
            title_suffix: Some(suffix.into()),
            ..ToolDisplay::default()
        };
        let tool = view.project_tool_call_started("agent-call", "Agent", "{}", display(" old"));
        view.project_subagent_status(tool, "probe", SubagentStatus::Running);
        view.restore_tool_header(tool, "Agent", "{}", Some(&display(" new")));
        let suffix = &view.block(tool).unwrap().block.title_suffix;
        assert_eq!(
            suffix.iter().map(StyledSegment::text).collect::<String>(),
            " new · [-] probe · running"
        );
        assert_eq!(suffix[2].color(), ThemeColor::Warning);
    }

    #[test]
    fn write_preview_refreshes_from_live_display() {
        let mut view = ConversationView::default();
        let args = r#"{"path":"file.rs","content":"old content"}"#;
        let id = view.project_tool_call_started("call", "Write", args, None);
        assert_eq!(
            view.block(id).unwrap().block.output_preview,
            OutputPreview::Excerpt(None)
        );

        let content = "新内容\r\n".repeat(10) + "last\r\n";
        let display = ToolDisplay {
            content: Some(content),
            ..ToolDisplay::default()
        };
        view.restore_tool_header(id, "Write", args, Some(&display));

        let block = &view.block(id).unwrap().block;
        let BlockBody::Output(text) = &block.body else {
            panic!("missing Write output");
        };
        assert_eq!(&**text, "新内容\r\n".repeat(10) + "last");
        assert!(
            matches!(&block.output_preview, OutputPreview::Excerpt(Some((_, label))) if label == "… 1 more line")
        );
    }

    #[test]
    fn mcp_titles_refresh_only_defaults() {
        let mut state = ConversationView::default();
        state.tool_display_name_projection.insert(
            "exa_web_search_exa".to_string(),
            "exa: web_search_exa".to_string(),
        );
        let id = state.project_tool_block("exa_web_search_exa", "{}");
        let name = "exa_web_search_exa";
        let live = state.project_tool_call_started(
            "exa-call",
            name,
            "{}",
            ToolDisplay::title("Search the web"),
        );
        let untitled =
            state.project_tool_call_started("exa-untitled", name, "{}", ToolDisplay::default());
        let invalid = state.project_tool_block(name, "invalid json");
        assert_eq!(
            state.block(id).unwrap().block.title,
            "MCP exa: web_search_exa"
        );
        for (titles, title) in [
            (
                std::collections::HashMap::from([(
                    "exa_web_search_exa".into(),
                    "exa: renamed_search".into(),
                )]),
                "MCP exa: renamed_search",
            ),
            (std::collections::HashMap::new(), "exa_web_search_exa"),
        ] {
            state.install_tool_titles(titles);
            for (id, title, input) in [
                (id, title, Some("[{}]")),
                (invalid, title, Some("[invalid json]")),
                (live, "Search the web", None),
                (untitled, name, None),
            ] {
                let block = &state.block(id).unwrap().block;
                assert_eq!(block.title, title);
                assert_eq!(block.input.as_deref(), input);
            }
        }
    }

    #[test]
    fn bash_timing_uses_sdk_start_and_duration() {
        for timing_first in [true, false] {
            let mut view = live_run_state();
            let bash =
                project_live_tool(&mut view, "Bash", r#"{"command":"sleep 1","timeout":20}"#);
            let read = project_live_tool(&mut view, "Read", r#"{"path":"README.md"}"#);
            assert_eq!(
                view.block(bash)
                    .unwrap()
                    .block
                    .title_suffix
                    .first()
                    .map(StyledSegment::text),
                Some(" (timeout 20s)")
            );
            assert!(view.block(bash).unwrap().block.footer.is_none());

            let started_at = chrono::Utc::now() - chrono::Duration::seconds(30);
            let timing = |duration_ms| phi_sdk::PhiEvent::ToolExecutionTiming {
                id: "Bash-call".into(),
                started_at,
                duration_ms,
            };
            assert!(view.project_event(timing(None)));
            let initial = tool_footer(&view, bash).clone();
            let elapsed = initial
                .text
                .trim()
                .strip_prefix("Elapsed ")
                .unwrap()
                .strip_suffix('s')
                .unwrap()
                .parse::<f64>()
                .unwrap();
            assert!(elapsed >= 30.0);
            assert_eq!(initial.fg, ThemeColor::Dim);
            let later = Instant::now() + Duration::from_secs(2);
            assert!(view.refresh_tool_timing(later));
            assert_ne!(tool_footer(&view, bash), &initial);
            assert!(view.block(read).unwrap().block.footer.is_none());

            if timing_first {
                assert!(view.project_event(timing(Some(1_200))));
            }
            assert!(view.project_tool_call_finished("Bash-call", "done", false, None));
            if !timing_first {
                assert!(view.block(bash).unwrap().block.footer.is_none());
                assert!(!view.project_event(timing(None)));
                assert!(view.project_event(timing(Some(1_200))));
            }
            assert!(!view.refresh_tool_timing(later + Duration::from_secs(60)));
            assert_eq!(tool_footer(&view, bash).text.trim(), "Took 1.2s");
        }
    }

    #[test]
    fn nested_bash_timing_ignores_audit_duration_and_stops_with_parent() {
        let mut view = live_run_state();
        let parent = project_live_tool(&mut view, "Codemode", r#"{"code":"return 1;"}"#);
        let mut call = NestedToolCall {
            id: "Codemode-call/1".into(),
            parent_tool_call_id: "Codemode-call".into(),
            name: "Bash".into(),
            status: NestedCallStatus::Running,
            arguments: None,
            argument_omission: None,
            duration_ms: 0,
            error: None,
            details: None,
        };
        view.project_nested_tool_call(&call);
        let child = view.nested_tool_block(parent, &call.id).unwrap();
        let started_at = chrono::Utc::now();
        assert!(view.project_tool_execution_timing(&call.id, started_at, None));
        call.status = NestedCallStatus::Cancelled;
        call.duration_ms = 42_000;
        view.project_nested_tool_call(&call);
        assert!(view.block(child).unwrap().block.footer.is_none());
        assert!(!view.project_tool_execution_timing(&call.id, started_at, None));
        assert!(view.project_tool_execution_timing(&call.id, started_at, Some(1_200)));
        view.project_nested_tool_call(&call);
        assert_eq!(tool_footer(&view, child).text.trim(), "Took 1.2s");
        assert_eq!(view.block(child).unwrap().block.status, BlockStatus::Error);

        call.id = "Codemode-call/2".into();
        call.status = NestedCallStatus::Running;
        view.project_nested_tool_call(&call);
        let pending = view.nested_tool_block(parent, &call.id).unwrap();
        assert!(view.project_tool_execution_timing(&call.id, started_at, None));
        view.project_run_cancelled();
        assert!(view.block(pending).unwrap().block.footer.is_none());
        assert!(!view.refresh_tool_timing(Instant::now() + Duration::from_secs(60)));
        assert_eq!(tool_footer(&view, child).text.trim(), "Took 1.2s");
    }

    #[test]
    fn live_tool_results_match_their_view_and_call() {
        let mut main_view = ConversationView::default();
        let mut child_view = ConversationView::default();
        let main =
            main_view.project_tool_call_started("same", "Read", "{}", ToolDisplay::default());
        let child =
            child_view.project_tool_call_started("same", "Read", "{}", ToolDisplay::default());
        assert!(main_view.live_run.is_some());
        assert!(!main_view.run_active_projection());
        assert!(!child_view.run_active_projection());
        assert_eq!(
            main_view.project_tool_call_started("same", "Read", "{}", ToolDisplay::default()),
            main
        );
        assert!(!main_view.project_tool_call_finished("missing", "wrong", false, None));
        assert!(child_view.project_tool_call_finished("same", "child result", false, None));
        assert!(matches!(&main_view.block(main).unwrap().block.body,
            BlockBody::Output(text) if text.is_empty()));
        assert!(main_view.project_tool_call_finished("same", "main result", false, None));
        assert!(!main_view.project_tool_call_finished("same", "duplicate", false, None));
        assert!(matches!(&main_view.block(main).unwrap().block.body,
            BlockBody::Output(text) if text == "main result"));
        assert!(matches!(&child_view.block(child).unwrap().block.body,
            BlockBody::Output(text) if text == "child result"));
    }

    #[test]
    fn search_headers_preserve_raw_json() {
        for (name, args, path) in [
            (
                "Grep",
                r#"{"pattern": "SettingsManager|Config", "path": "src\u002frender"}"#,
                Some(r"src\u002frender"),
            ),
            (
                "Glob",
                r#"{"pattern": "**/*.rs", "path": "phi-interactive/src", "limit": 20}"#,
                Some("phi-interactive/src"),
            ),
            ("Glob", r#"{"pattern": "**/*.rs"}"#, None),
            ("Grep", r#"{"pattern": "src", "path": "\u0020"}"#, None),
            ("Grep", r#"{"pattern": "src", "path": "src\u0000"}"#, None),
        ] {
            let mut view = ConversationView::default();
            let id = view.project_tool_block(name, args);
            let block = &view.block(id).unwrap().block;

            assert_eq!(block.title, name);
            let input = block.input.as_deref().unwrap();
            assert_eq!(input, format!("[{args}]"));
            let link = block.input_link.as_ref();
            assert_eq!(link.map(|link| &input[link.range.clone()]), path);
        }
    }

    fn live_run_state() -> ConversationView {
        let mut state = ConversationView::default();
        state.start_live_run();
        state
    }

    fn project_live_tool(state: &mut ConversationView, name: &str, args: &str) -> BlockId {
        state.project_tool_call_started(
            &format!("{name}-call"),
            name,
            args,
            format_default_tool_display(name, args).unwrap(),
        )
    }

    fn tool_footer(state: &ConversationView, id: BlockId) -> &StyledLine {
        state.block(id).unwrap().block.footer.as_ref().unwrap()
    }

    #[test]
    fn expansion_intent_applies_only_to_retained_and_future_blocks() {
        let mut state = ConversationView::default();
        let retired = state.project_tool_block("Read", "{}");
        let retained = state.project_tool_block("Read", "{}");
        state.buffer_first_block = Some(retained);

        assert!(state.toggle_all_collapsible_blocks());
        state.set_tool_output(retained, "result", BlockStatus::Success, None);
        let future = state.project_tool_block("Read", "{}");
        assert!(!state.block_is_expanded(retired));
        assert!(state.block_is_expanded(retained));
        assert!(state.block_is_expanded(future));

        assert!(state.toggle_all_collapsible_blocks());
        state.set_tool_diff(retained, DiffView::from_prefixed_text("+changed"));
        assert!(state.block_is_expanded(retained));
        assert!(!state.block_is_expanded(future));
    }

    #[test]
    fn retires_only_complete_unpinned_groups_before_hot_tail() {
        let mut state = ConversationView::default();
        let ids = (0..7)
            .map(|index| state.push_text_block(BlockRole::Event, index.to_string()))
            .collect::<Vec<_>>();
        state.set_block_group(ids[4], ids[3]);

        state.retire_transcript_before(ids[4]);

        assert_eq!(state.blocks[0].id, ids[3]);
        assert_eq!(state.block_positions.get(&ids[3]), Some(&0));
        assert!(!state.block_positions.contains_key(&ids[2]));
    }

    #[test]
    fn live_route_pins_older_projection() {
        let mut state = ConversationView::default();
        state.start_live_run();
        let live = state.append_live_assistant("running").unwrap();
        let tail = (0..5)
            .map(|index| state.push_text_block(BlockRole::Event, index.to_string()))
            .collect::<Vec<_>>();

        state.retire_transcript_before(tail[3]);

        assert_eq!(state.blocks[0].id, live);
    }

    #[test]
    fn text_projection_shares_committed_text_and_appends_live_text_in_place() {
        let mut state = ConversationView::default();
        let committed = phi_sdk::transcript::SharedText::new("committed");
        let expected = committed.shared();
        let committed_id = state.push_shared_text_block(BlockRole::Assistant, &committed);
        let BlockBody::Text(BlockText::Shared(actual)) =
            &state.block(committed_id).unwrap().block.body
        else {
            panic!("shared text block missing");
        };
        assert!(std::sync::Arc::ptr_eq(&actual, &expected));

        state.start_live_run();
        let live_id = state.append_live_assistant("hello").unwrap();
        state.append_live_assistant(" world");
        assert!(matches!(
            &state.block(live_id).unwrap().block.body,
            BlockBody::Text(text) if text == "hello world"
        ));
    }
}
