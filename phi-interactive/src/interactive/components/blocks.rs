use std::time::{Duration, Instant};

use phi_sdk::tools::{
    NestedCallStatus, NestedToolCall, ToolDisplay, ToolDisplayFormatter, ToolResultDetails,
};
use phi_tui::{
    BlockBody, BlockExpansion, BlockRole, BlockStatus, BlockText, DiffView, ImageBlock, NotifyKind,
    NotifyMessage, StyledLine, ThemeColor, TranscriptBlock,
};

use super::conversation::{
    BlockId, ConversationView, LiveRunView, TOOL_TIMER_INTERVAL, ToolBlockMeta, ToolTimer, UiBlock,
};
use super::format::{
    bash_execution_label, codemode_output_body, format_tool_display, format_tool_title,
    read_input_from_output, tool_diff_view,
};

const TOOL_BODY_INDENT: &str = "   ";

fn elapsed_label(started_at: Instant, now: Instant) -> String {
    format!(
        "Elapsed {:.1}s",
        now.saturating_duration_since(started_at).as_secs_f64()
    )
}

fn project_tool_input(name: &str, input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let input = format!("{{{input}}}");
    if name == "Codemode" {
        input
    } else {
        phi_tui::abbreviate_home_paths(&input)
    }
}

fn subagent_header(name: &str, args: &serde_json::Value) -> TranscriptBlock {
    let display = format_tool_display(name, &args.to_string());
    TranscriptBlock {
        title: display.title.unwrap_or_else(|| name.into()),
        input: display
            .input
            .as_deref()
            .map(|input| project_tool_input(name, input)),
        body: BlockBody::Output("".into()),
        status: BlockStatus::Running,
        expansion: BlockExpansion::Fixed,
        ..TranscriptBlock::text("")
    }
}

impl ConversationView {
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
        display: ToolDisplay,
    ) -> BlockId {
        let run = self.live_run.get_or_insert_default();
        if let Some(block_id) = run.tool_blocks.get(id) {
            return *block_id;
        }
        let block_id = self.project_tool_block_with_display(name, args, display);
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
        let id = if let Some(id) = self.nested_tool_block(parent, &call.id) {
            id
        } else {
            let start = self.blocks.len();
            let args = call
                .arguments
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default();
            let id = self.project_tool_block(&call.name, args, None);
            if let Some(block) = self.touch_block(id) {
                block.tool_call_id = Some(call.id.clone());
                if call.arguments.is_none() {
                    block
                        .block
                        .set_input(Some("[arguments unavailable]".into()));
                }
            }
            self.nest_agent_blocks(parent, start);
            id
        };
        let status = match call.status {
            NestedCallStatus::Running => BlockStatus::Running,
            NestedCallStatus::Ok => BlockStatus::Success,
            NestedCallStatus::Error | NestedCallStatus::Cancelled => BlockStatus::Error,
        };
        self.set_block_status(id, status);
        if !matches!(call.status, NestedCallStatus::Running) {
            if self.is_bash_block(id) {
                self.stop_bash_timer(id);
            } else {
                let prefix = if matches!(call.status, NestedCallStatus::Cancelled) {
                    "Cancelled · Took"
                } else {
                    "Took"
                };
                self.set_tool_footer(
                    id,
                    Some(format!(
                        "{prefix} {:.1}s",
                        Duration::from_millis(call.duration_ms).as_secs_f64()
                    )),
                );
            }
        }
        true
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
            TranscriptBlock::collapsible_text(text)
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
                title_suffix: None,
                input: None,
                body: BlockBody::Prompt(text.into()),
                footer: None,
                expansion: BlockExpansion::Collapsed,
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

    pub(in crate::interactive) fn notify(&mut self, kind: NotifyKind, message: impl Into<String>) {
        self.push_notify_body(BlockBody::Notify(NotifyMessage::new(kind, message)));
    }

    pub(in crate::interactive) fn notify_operation_canceled(&mut self) {
        self.push_notify_body(BlockBody::Styled(vec![StyledLine::new(
            "Operation canceled",
            ThemeColor::Warning,
        )]));
    }

    fn push_notify_body(&mut self, body: BlockBody) {
        self.push_block(
            BlockRole::Event,
            TranscriptBlock {
                title: String::new(),
                title_suffix: None,
                input: None,
                body,
                footer: None,
                expansion: BlockExpansion::Fixed,
                status: BlockStatus::Idle,
                indent: 0,
            },
        );
        self.blocks.last_mut().unwrap().local_notification = true;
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
                title_suffix: None,
                input: None,
                body: BlockBody::Thinking(text.into()),
                footer: None,
                expansion: BlockExpansion::Collapsed,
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
        self.push_block(
            BlockRole::Event,
            TranscriptBlock {
                title: title.into(),
                title_suffix: None,
                input: None,
                body: BlockBody::Output(BlockText::from(output.into())),
                footer: None,
                expansion: BlockExpansion::Collapsed,
                status,
                indent: 0,
            },
        )
    }

    pub(in crate::interactive) fn project_subagent_container(
        &mut self,
        call_id: Option<&str>,
        title: String,
    ) -> BlockId {
        let id = self.push_agent_result_block(title, "", BlockStatus::Running);
        if let Some(block) = self.touch_block(id) {
            block.agent_container = true;
            block.block.set_body(BlockBody::Group("".into()));
        }
        self.place_subagent_container(call_id);
        id
    }

    pub(in crate::interactive) fn restore_subagent_position(&mut self, id: BlockId) {
        let Some(notice) = self
            .blocks
            .iter()
            .position(|block| block.local_notification)
        else {
            return;
        };
        let Some(position) = self.blocks.iter().position(|block| block.id == id) else {
            return;
        };
        if position > notice {
            let block = self.blocks.remove(position);
            self.blocks.insert(notice, block);
            self.reindex_blocks();
        }
    }

    fn place_subagent_container(&mut self, call_id: Option<&str>) {
        let position = call_id.and_then(|id| {
            self.blocks.iter().position(|block| {
                block.tool_call_id.as_deref() == Some(id) && block.parent_id.is_none()
            })
        });
        if let Some(position) = position {
            let block = self
                .blocks
                .pop()
                .expect("subagent container was just appended");
            let mut insertion = position + 1;
            while self
                .blocks
                .get(insertion)
                .is_some_and(|block| block.agent_container || block.parent_id.is_some())
            {
                insertion += 1;
            }
            self.blocks.insert(insertion, block);
            self.reindex_blocks();
        }
    }

    pub(in crate::interactive) fn remove_subagent_trace(&mut self, parent: BlockId) {
        self.blocks.retain(|block| {
            let retained = block.id != parent && block.parent_id != Some(parent);
            if !retained && self.focused_block == Some(block.id) {
                self.focused_block = None;
            }
            retained
        });
        self.reindex_blocks();
        self.projection_revision = self.projection_revision.saturating_add(1);
    }

    pub(in crate::interactive) fn project_subagent_status(
        &mut self,
        parent: BlockId,
        title: impl Into<String>,
        metadata: &str,
        status: BlockStatus,
    ) {
        let title = title.into();
        let output = metadata.to_string();
        if self.block(parent).is_some_and(|block| {
            block.block.title == title
                && block.block.status == status
                && matches!(&block.block.body, BlockBody::Group(text) | BlockBody::Output(text)
                    if &**text == output)
        }) {
            return;
        }
        self.set_output_block(parent, title, output, status);
    }

    pub(in crate::interactive) fn project_subagent_tool_finished(
        &mut self,
        parent_id: BlockId,
        call_id: &str,
        is_error: bool,
    ) -> bool {
        let status = if is_error {
            BlockStatus::Error
        } else {
            BlockStatus::Success
        };
        let Some(id) = self.nested_tool_block(parent_id, call_id) else {
            return false;
        };
        if self
            .block(id)
            .is_some_and(|block| block.block.status == status)
        {
            return false;
        }
        self.set_block_status(id, status);
        true
    }

    pub(in crate::interactive) fn project_subagent_thinking(
        &mut self,
        parent: BlockId,
        thinking: bool,
        observed: bool,
    ) -> bool {
        let status = if thinking {
            BlockStatus::Running
        } else {
            BlockStatus::Success
        };
        let existing = self
            .blocks
            .iter()
            .find(|block| {
                block.parent_id == Some(parent)
                    && matches!(block.block.body, BlockBody::Thinking(_))
            })
            .map(|block| (block.id, block.block.status));
        if let Some((id, previous)) = existing {
            if previous == status {
                return false;
            }
            if thinking {
                self.set_block_status(id, status);
            } else {
                self.complete_thinking_block(id);
            }
        } else if observed {
            let start = self.blocks.len();
            let id = self.push_thinking_block_with_status("", status, 0);
            if let Some(block) = self.touch_block(id) {
                block.block.set_expansion(BlockExpansion::Fixed);
            }
            self.nest_agent_blocks(parent, start);
        } else {
            return false;
        }
        true
    }

    fn nested_tool_block(&self, parent_id: BlockId, call_id: &str) -> Option<BlockId> {
        self.blocks
            .iter()
            .find(|block| {
                block.parent_id == Some(parent_id) && block.tool_call_id.as_deref() == Some(call_id)
            })
            .map(|block| block.id)
    }

    pub(in crate::interactive) fn project_subagent_tool_started(
        &mut self,
        parent_id: BlockId,
        call_id: &str,
        name: &str,
        args: &serde_json::Value,
    ) -> bool {
        if self.nested_tool_block(parent_id, call_id).is_some() {
            return false;
        }
        let start = self.blocks.len();
        let id = self.push_block(BlockRole::Event, subagent_header(name, args));
        if let Some(block) = self.touch_block(id) {
            block.tool_call_id = Some(call_id.into());
        }
        self.nest_agent_blocks(parent_id, start);
        true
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
        tool_display: Option<&dyn ToolDisplayFormatter>,
    ) -> BlockId {
        let name = name.into();
        let args = args.into();
        let display = resolve_tool_display(self, &name, &args, tool_display);
        self.project_tool_block_with_display(name, args, display)
    }

    fn project_tool_block_with_display(
        &mut self,
        name: impl Into<String>,
        args: impl Into<String>,
        mut display: ToolDisplay,
    ) -> BlockId {
        let name = name.into();
        let args = args.into();
        let mcp_display_name = self
            .tool_display_name_projection
            .get(&name)
            .map(String::as_str);
        if display.title.is_none()
            || (name.eq_ignore_ascii_case("bash") && display.title_suffix.is_none())
        {
            let fallback = format_tool_display(&name, &args);
            if display.title.is_none() {
                display.title = fallback.title;
                display.input = display.input.or(fallback.input);
            }
            display.title_suffix = display.title_suffix.or(fallback.title_suffix);
        }
        let title = format_tool_title(display.title.as_deref().unwrap_or(&name), mcp_display_name);
        let input = display
            .input
            .as_deref()
            .map(|input| project_tool_input(&name, input));
        let title_suffix = display.title_suffix.clone();
        let view = ToolBlockMeta {
            name: name.clone(),
            args: args.clone(),
            display,
            tool_timer: name
                .eq_ignore_ascii_case("bash")
                .then_some(ToolTimer::Pending),
        };
        let mut block = TranscriptBlock::output(title);
        block.input = input;
        block.title_suffix = title_suffix;
        block.set_expanded(view.display.expand || name == "Edit");
        let id = self.push_block(BlockRole::Event, block);
        self.tool_block_meta.insert(id, view);
        id
    }

    pub(in crate::interactive) fn refresh_mcp_tool_titles(&mut self) -> bool {
        let mut changed = false;
        for block in &mut self.blocks {
            let Some(view) = self.tool_block_meta.get(&block.id) else {
                continue;
            };
            let name = &view.name;
            let mcp_display_name = self
                .tool_display_name_projection
                .get(name)
                .map(String::as_str);
            let title = format_tool_title(
                view.display.title.as_deref().unwrap_or(name),
                mcp_display_name,
            );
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
        if !is_error
            && details
                .and_then(|details| details.output.as_ref())
                .is_none()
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
                block.block.set_title_suffix(Some(suffix));
            }
        }
        if let Some(diff) = details.and_then(|details| details.diff.as_ref()) {
            self.set_tool_diff(block_id, tool_diff_view(diff));
        } else {
            self.set_tool_output(block_id, output);
        }
        if is_error {
            self.set_tool_failed(block_id);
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
                let id = self
                    .push_image_block(BlockRole::Event, super::conversation::image_block(source));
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

    pub(in crate::interactive) fn set_output_block(
        &mut self,
        id: BlockId,
        title: impl Into<String>,
        output: impl Into<String>,
        status: BlockStatus,
    ) {
        if let Some(block) = self.touch_block(id) {
            block.block.set_title(title.into());
            let output = BlockText::from(output.into());
            let body = if matches!(block.block.body, BlockBody::Group(_)) {
                BlockBody::Group(output)
            } else {
                BlockBody::Output(output)
            };
            block.block.set_body(body);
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
        output: impl Into<String>,
    ) {
        self.stop_bash_timer(id);
        let output = output.into();
        let view = self.tool_block_meta.get(&id);
        let is_codemode = view.is_some_and(|view| view.name == "Codemode");
        let expand = self.blocks_expanded.unwrap_or_else(|| {
            if is_codemode {
                self.block_is_expanded(id)
            } else {
                view.is_some_and(|view| view.display.expand)
            }
        });
        let read_input = view
            .filter(|view| view.name.eq_ignore_ascii_case("read"))
            .and_then(|view| {
                read_input_from_output(&view.args, view.display.input.as_deref()?, &output)
            });
        let content = view.and_then(|view| view.display.content.as_deref());
        let output = content
            .map(|content| format!("{content}\n{output}"))
            .unwrap_or(output);
        if let Some(block) = self.touch_block(id) {
            if let Some(input) = read_input {
                block
                    .block
                    .set_input(Some(project_tool_input("Read", &input)));
            }
            let body = if is_codemode {
                codemode_output_body(&output)
            } else {
                BlockBody::Output(output.into())
            };
            block.block.set_body(body);
            block.block.set_expanded(expand);
            block.block.set_status(BlockStatus::Success);
        }
    }

    pub(in crate::interactive) fn set_tool_diff(&mut self, id: BlockId, diff: DiffView) {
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
                .filter(|block| !block.local_notification)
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
            local_notification: false,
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

fn resolve_tool_display(
    state: &mut ConversationView,
    name: &str,
    args: &str,
    formatter: Option<&dyn ToolDisplayFormatter>,
) -> ToolDisplay {
    formatter
        .and_then(
            |formatter| match formatter.format_tool_display(name, args) {
                Ok(display) => display,
                Err(error) => {
                    state.notify(
                        NotifyKind::Warning,
                        format!("tool display formatter failed for {name}: {error}"),
                    );
                    None
                }
            },
        )
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[test]
    fn subagent_headers_are_ordered_scoped_complete_and_never_expand() {
        let mut state = ConversationView::default();
        let parent = state.project_subagent_container(None, "[agent] probe".into());
        assert_eq!(
            state.block(parent).unwrap().block.status,
            phi_tui::BlockStatus::Running
        );
        let command = format!("{}\npwd", "x".repeat(300));
        assert!(state.project_subagent_tool_started(
            parent,
            "same",
            "Bash",
            &serde_json::json!({"command": command}),
        ));
        assert!(state.project_subagent_tool_started(
            parent,
            "read",
            "Read",
            &serde_json::json!({"path": "AGENTS.md", "offset": 1, "limit": 53}),
        ));
        assert!(!state.project_subagent_tool_started(
            parent,
            "same",
            "Bash",
            &serde_json::json!({"command": "duplicate"}),
        ));
        let other = state.project_subagent_container(None, "[agent] other".into());
        assert!(state.project_subagent_tool_started(
            other,
            "same",
            "Bash",
            &serde_json::json!({"command": "other"}),
        ));
        assert!(state.project_subagent_tool_finished(parent, "same", false));
        let revision = state.projection_revision;
        assert!(!state.project_subagent_tool_finished(parent, "same", false));
        assert!(!state.project_subagent_tool_finished(parent, "missing", true));
        assert!(!state.project_subagent_tool_started(
            parent,
            "same",
            "Bash",
            &serde_json::json!({})
        ));
        assert_eq!(state.projection_revision, revision);
        assert!(state.project_subagent_tool_finished(parent, "read", true));
        let children: Vec<_> = state
            .blocks
            .iter()
            .filter(|block| block.parent_id == Some(parent))
            .collect();
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].block.title, "Bash");
        assert_eq!(
            children[0].block.input.as_deref(),
            Some(format!("{{{command}}}").as_str())
        );
        assert_eq!(children[0].block.status, phi_tui::BlockStatus::Success);
        assert!(children[1].block.title.starts_with("Read"));
        assert_eq!(children[1].block.status, phi_tui::BlockStatus::Error);
        assert!(children.iter().all(
            |block| matches!(&block.block.body, phi_tui::BlockBody::Output(text) if text.is_empty())
        ));
        assert_eq!(
            state
                .block(state.nested_tool_block(other, "same").unwrap())
                .unwrap()
                .block
                .status,
            phi_tui::BlockStatus::Running
        );
        assert!(
            children
                .iter()
                .all(|block| block.block.expansion == phi_tui::BlockExpansion::Fixed)
        );
        assert!(state.toggle_all_collapsible_blocks());
        state.project_subagent_status(
            parent,
            "[agent] probe",
            "taskId: task",
            BlockStatus::Success,
        );
        let revision = state.projection_revision;
        state.project_subagent_status(
            parent,
            "[agent] probe",
            "taskId: task",
            BlockStatus::Success,
        );
        assert_eq!(state.projection_revision, revision);
    }

    use super::super::format::tool_display_formatter;
    use super::*;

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
        let direct = view.project_tool_block("Codemode", args.to_string(), None);
        let parent = view.project_subagent_container(None, "[agent] child".into());
        assert!(view.project_subagent_tool_started(parent, "script", "Codemode", &args));
        let child = view.nested_tool_block(parent, "script").unwrap();
        let expected = format!("{{{source}}}");
        for id in [direct, child] {
            assert_eq!(
                view.block(id).unwrap().block.input.as_deref(),
                Some(expected.as_str())
            );
        }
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

        let edit = state.project_tool_block("Edit", r#"{"path":"README.md"}"#, None);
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
                ToolDisplay::default(),
            );
            state
                .touch_block(parent)
                .unwrap()
                .block
                .set_expanded(expanded);
            assert_eq!(
                state.block(parent).unwrap().block.input.as_deref(),
                Some(format!("{{{source}}}").as_str())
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
                .any(|line| line.text.contains("Read {README.md}"))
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
        assert_eq!(completed_block.input.as_deref(), Some("{README.md}"));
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
        let edit = state.project_tool_block("Edit", r#"{"path":"README.md"}"#, None);
        state.set_tool_diff(edit, DiffView::from_prefixed_text("+1 independent edit"));
        assert!(state.block_is_expanded(edit));
        assert_eq!(state.block(edit).unwrap().parent_id, None);
    }

    #[test]
    fn read_result_image_stays_with_its_tool_block() {
        let mut view = ConversationView::default();
        let read = view.project_tool_block("Read", r#"{"path":"/tmp/image.png"}"#, None);
        let next = view.project_tool_block("Read", r#"{"path":"/tmp/notes.txt"}"#, None);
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
    fn read_headers_show_actual_ranges_without_overwriting_custom_input() {
        let args = r#"{"path":"notes:1-4","offset":2,"limit":3}"#;
        let range_result = "(100 lines, showing lines 2-3)\ntext";
        for (name, custom, output, is_error, before, after) in [
            (
                "read",
                None,
                range_result,
                false,
                "{notes:1-4:2-4}",
                "{notes:1-4:2-3}",
            ),
            (
                "Read",
                None,
                "read failed",
                true,
                "{notes:1-4:2-4}",
                "{notes:1-4:2-4}",
            ),
            (
                "Read",
                Some("{custom summary}"),
                range_result,
                false,
                "{{custom summary}}",
                "{{custom summary}}",
            ),
        ] {
            let mut view = ConversationView::default();
            let mut display = format_tool_display(name, args);
            if let Some(input) = custom {
                display.input = Some(input.into());
            }
            let formatter = |_: &str, _: &str| Ok(Some(display.clone()));
            let history = view.project_tool_block(name, args, Some(&formatter));
            let live = view.project_tool_call_started("read-live", name, args, display.clone());
            for id in [history, live] {
                assert_eq!(view.block(id).unwrap().block.input.as_deref(), Some(before));
            }
            assert!(view.project_tool_call_finished("read-live", output, is_error, None));
            view.project_tool_result(history, output, is_error, None);
            for id in [history, live] {
                let block = &view.block(id).unwrap().block;
                assert_eq!(block.title, "Read");
                assert_eq!(block.input.as_deref(), Some(after));
                assert!(matches!(&block.body, BlockBody::Output(text) if text == output));
            }
        }
    }

    #[test]
    fn sdk_title_suffix_is_projected_in_live_and_history_views() {
        let mut state = ConversationView::default();
        let args = r#"{"command":"sleep 1","timeout":20}"#;
        let mut display = format_tool_display("Bash", args);
        assert_eq!(display.title_suffix.as_deref(), Some(" (timeout 20s)"));
        display.title_suffix = Some(" (custom metadata)".into());
        let formatter = |_: &str, _: &str| Ok(Some(display.clone()));
        let history = state.project_tool_block("Bash", args, Some(&formatter));
        let live = state.project_tool_call_started("bash-live", "Bash", args, display.clone());
        for id in [history, live] {
            assert_eq!(
                state.block(id).unwrap().block.title_suffix.as_deref(),
                Some(" (custom metadata)")
            );
        }
    }

    #[test]
    fn bash_background_receipt_updates_live_and_history_suffixes() {
        let shell_output = ToolResultDetails {
            output: Some(phi_sdk::tools::ToolOutputDetails {
                total_bytes: 100,
                total_lines: 1,
                truncated: false,
                full_output_path: None,
                exit_code: 0,
            }),
            ..Default::default()
        };
        for (completion, details, suffix) in [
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
            let history = state.project_tool_block("Bash", args, None);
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
                    state.block(id).unwrap().block.title_suffix.as_deref(),
                    Some(suffix)
                );
            }
        }
    }

    #[test]
    fn custom_displays_keep_header_and_result_fields_separate() {
        let title = "custom label {not input}";
        for (input, expected) in [
            (None, None),
            (Some(""), Some("")),
            (Some("{custom}\nnext line"), Some("{{custom}\nnext line}")),
        ] {
            let mut state = ConversationView::default();
            let display = ToolDisplay {
                title: Some(title.into()),
                input: input.map(str::to_string),
                title_suffix: Some(" (metadata)".into()),
                content: Some("result prefix".into()),
                ..ToolDisplay::default()
            };
            let formatter = |_: &str, _: &str| Ok(Some(display.clone()));
            let history = state.project_tool_block("custom", "{}", Some(&formatter));
            let live = state.project_tool_call_started("live", "custom", "{}", display.clone());
            assert!(state.project_tool_call_finished("live", "result", false, None));
            state.project_tool_result(history, "result", false, None);
            for id in [history, live] {
                let block = &state.block(id).unwrap().block;
                assert_eq!(block.title, title);
                assert_eq!(block.input.as_deref(), expected);
                assert_eq!(block.title_suffix.as_deref(), Some(" (metadata)"));
                assert!(
                    matches!(&block.body, BlockBody::Output(text) if text == "result prefix\nresult")
                );
            }
        }
    }

    #[test]
    fn mcp_projection_overrides_generic_tool_title() {
        let mut state = ConversationView::default();
        state.tool_display_name_projection.insert(
            "exa_web_search_exa".to_string(),
            "exa: web_search_exa".to_string(),
        );
        let formatter = tool_display_formatter;

        let id = state.project_tool_block("exa_web_search_exa", "{}", Some(&formatter));
        let invalid = state.project_tool_block("exa_web_search_exa", "invalid json", None);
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
            for (id, input) in [(id, "{{}}"), (invalid, "{invalid json}")] {
                let block = &state.block(id).unwrap().block;
                assert_eq!(block.title, title);
                assert_eq!(block.input.as_deref(), Some(input));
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
                view.block(bash).unwrap().block.title_suffix.as_deref(),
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

    fn live_run_state() -> ConversationView {
        let mut state = ConversationView::default();
        state.start_live_run();
        state
    }

    fn project_live_tool(state: &mut ConversationView, name: &str, args: &str) -> BlockId {
        state.project_tool_call_started(&format!("{name}-call"), name, args, ToolDisplay::default())
    }

    fn tool_footer(state: &ConversationView, id: BlockId) -> &StyledLine {
        state.block(id).unwrap().block.footer.as_ref().unwrap()
    }

    #[test]
    fn expansion_intent_applies_only_to_retained_and_future_blocks() {
        let mut state = ConversationView::default();
        let retired = state.project_tool_block("Read", "{}", None);
        let retained = state.project_tool_block("Read", "{}", None);
        state.buffer_first_block = Some(retained);

        assert!(state.toggle_all_collapsible_blocks());
        state.set_tool_output(retained, "result");
        let future = state.project_tool_block("Read", "{}", None);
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
