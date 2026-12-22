use std::collections::HashMap;

use futures_util::FutureExt;
use phi_sdk::CancellationReason;
use phi_sdk::agent_instance::{
    AgentInstanceId, AgentInstanceStatus, BashCompletion, BashExecution, BashMode, BashStatus,
    ExecutionStatus,
};
use phi_sdk::agent_manager::AgentRegistrationId;
use phi_sdk::agents::SubagentAdmission;
use phi_sdk::tasks::{TaskItemView, TaskListView, TaskStatusView};
use phi_tui::{
    InputContext, InputOutcome, KeyInput, MountOptions, NotifyKind, OverlayOptions, OverlaySize,
    Panel, RenderArea, RenderContext, SelectMenuState, StyledLine, Theme, ThemeColor, Widget,
    WidgetHandle, text,
};

use crate::interactive::agent::SubagentProjection;
use crate::interactive::components::format::{
    COMPLETED_MARKER, FAILED_MARKER, IN_PROGRESS_MARKER, STOPPED_MARKER, bash_execution_label,
    format_agent_title, subagent_status_marker,
};
use crate::interactive::components::input::UiAction;
use crate::interactive::overlays::ActiveOverlay;
use crate::interactive::state::{SubagentStatus, SubagentView, UiState};
use crate::runtime::attachment::{AgentActivities, AgentAttachment, AgentChanges};

const MAX_PROGRESS_ROWS: usize = 5;
const PANEL_MAX_HEIGHT: usize = 24;
const TASK_OWNER_GAP: &str = "   ";
const WORK_PANEL_MAX_WIDTH: u16 = 96;
const WORK_PANEL_MIN_HEIGHT_PERCENT: usize = 50;
const WORK_PANEL_MAX_HEIGHT_PERCENT: u16 = 80;
const BASH_SELECTOR_MAX_WIDTH: u16 = 80;
const BASH_SELECTOR_VISIBLE_ROWS: usize = 6;

pub(in crate::interactive) fn work_panel_options() -> OverlayOptions {
    OverlayOptions {
        width: Some(OverlaySize::Percent(80)),
        max_width: Some(WORK_PANEL_MAX_WIDTH),
        max_height: Some(OverlaySize::Percent(WORK_PANEL_MAX_HEIGHT_PERCENT)),
        ..OverlayOptions::centered_panel()
    }
}

fn work_panel_lines(
    width: u16,
    height: usize,
    heading: StyledLine,
    hint: &str,
    content: Vec<StyledLine>,
) -> Vec<StyledLine> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let minimum_height = height
        .saturating_mul(WORK_PANEL_MIN_HEIGHT_PERCENT)
        .div_ceil(usize::from(WORK_PANEL_MAX_HEIGHT_PERCENT))
        .min(height);
    if width < 4 || height < 5 {
        let mut lines = vec![heading.fit(width)];
        lines.resize(
            minimum_height,
            StyledLine::new("", ThemeColor::Default).fit(width),
        );
        return lines;
    }
    let inner_width = width - 4;
    let horizontal = "─".repeat(usize::from(width - 2));
    let mut lines = vec![StyledLine::new(format!("╭{horizontal}╮"), ThemeColor::Dim)];
    for (index, row) in [heading, StyledLine::new(hint, ThemeColor::Dim)]
        .into_iter()
        .chain(content.into_iter().take(height.saturating_sub(5)))
        .enumerate()
    {
        let background = row.bg;
        let mut line = row.fit(inner_width).prepend_segment("│ ", ThemeColor::Dim);
        line.segments
            .push(phi_tui::StyledSegment::new(" │", ThemeColor::Dim));
        line.text.push_str(" │");
        line.bg = background;
        lines.push(line);
        if index == 1 {
            lines.push(StyledLine::new(format!("├{horizontal}┤"), ThemeColor::Dim));
        }
    }
    while lines.len() + 1 < minimum_height {
        lines.push(StyledLine::segments([
            ("│ ".to_owned(), ThemeColor::Dim),
            (" ".repeat(usize::from(inner_width)), ThemeColor::Default),
            (" │".to_owned(), ThemeColor::Dim),
        ]));
    }
    lines.push(StyledLine::new(format!("╰{horizontal}╯"), ThemeColor::Dim));
    lines
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskRowMode {
    Progress,
    Listed,
    Selected,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::interactive) enum TaskVisibility {
    Visible,
    Hidden,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskRegion {
    Checklist,
    Activities,
}

#[derive(Clone)]
pub(in crate::interactive) struct TasksOverlay {
    checklist: TaskPanel,
    activities: ActivityPanel,
    region: TaskRegion,
    opening_agent: bool,
}

impl TasksOverlay {
    pub(in crate::interactive) fn new(state: &mut UiState) -> Self {
        let resume = state.tasks_resume.take().unwrap_or_default();
        let mut activities =
            ActivityPanel::new(state.activity_agents.clone(), state.bash_views.clone());
        activities.restore_selection(resume.activity.as_ref());
        let tasks = state.tasks.source.reader();
        let region = if tasks.read().items().is_empty() {
            TaskRegion::Activities
        } else {
            TaskRegion::Checklist
        };
        Self {
            checklist: TaskPanel {
                tasks,
                selection: resume.checklist,
            },
            activities,
            region,
            opening_agent: false,
        }
    }

    pub(in crate::interactive) fn into_resume(self) -> TasksOverlayResume {
        TasksOverlayResume {
            checklist: self.checklist.selection,
            activity: self.activities.selection(),
        }
    }

    fn agent_open_selection(&self) -> AgentOpenSelection {
        match self.region {
            TaskRegion::Checklist => AgentOpenSelection::Checklist(
                self.checklist
                    .tasks
                    .read()
                    .items()
                    .get(self.checklist.selection.selected)
                    .map(|task| (task.id.clone(), task.owner.clone())),
            ),
            TaskRegion::Activities => AgentOpenSelection::Activity(self.activities.selection()),
        }
    }

    pub(in crate::interactive) fn handle_key(&mut self, key: KeyInput) -> UiAction {
        match key {
            KeyInput::Ctrl('t') | KeyInput::Ctrl('c') | KeyInput::Esc => {
                UiAction::CloseActiveOverlay
            }
            KeyInput::Tab | KeyInput::Left | KeyInput::Right => {
                self.region = match self.region {
                    TaskRegion::Checklist => TaskRegion::Activities,
                    TaskRegion::Activities => TaskRegion::Checklist,
                };
                UiAction::None
            }
            _ => match self.region {
                TaskRegion::Checklist => self.checklist.handle_key(key),
                TaskRegion::Activities => self.activities.handle_key(key),
            },
        }
    }

    pub(in crate::interactive) fn render_lines(
        &self,
        width: u16,
        height: usize,
    ) -> Vec<StyledLine> {
        let inner_width = width.saturating_sub(4);
        let tabs = [
            (TaskRegion::Checklist, "checklist"),
            (TaskRegion::Activities, "agents & commands"),
        ];
        let mut used = 0;
        let mut segments = Vec::new();
        for (index, (region, label)) in tabs.iter().enumerate() {
            let selected = *region == self.region;
            let label = if selected {
                format!("[{label}]")
            } else {
                (*label).into()
            };
            let center = ((index * 2 + 1) * usize::from(inner_width)) / (tabs.len() * 2);
            let start = center.saturating_sub(text::display_width(&label) / 2);
            let padding = start.saturating_sub(used);
            segments.push((" ".repeat(padding), ThemeColor::Default));
            used += padding + text::display_width(&label);
            segments.push((
                label,
                if selected {
                    ThemeColor::Accent
                } else {
                    ThemeColor::Dim
                },
            ));
        }
        let hint = match self.region {
            _ if self.opening_agent => "Loading agent details… · escape close",
            TaskRegion::Checklist => {
                "tab / ← → switch tab · ↑↓ select · enter agent · ctrl+↑↓ details · escape close"
            }
            TaskRegion::Activities => {
                "tab / ← → switch tab · ↑↓ select · enter details · ctrl+d stop · escape close"
            }
        };
        let panel_height = height.saturating_sub(5);
        let content = match self.region {
            TaskRegion::Checklist => self.checklist.render_lines(inner_width, panel_height),
            TaskRegion::Activities => self.activities.render_lines(inner_width, panel_height),
        };
        work_panel_lines(width, height, StyledLine::segments(segments), hint, content)
    }
}

#[derive(Default)]
struct TaskSnapshot {
    view: Option<TaskListView>,
    owners: HashMap<String, String>,
    loaded: bool,
    error: Option<String>,
}

#[derive(Default)]
pub(in crate::interactive) struct TasksOverlayResume {
    checklist: ChecklistSelection,
    activity: Option<ActivitySelection>,
}

#[derive(Clone, Default)]
struct ChecklistSelection {
    selected: usize,
    detail_offset: usize,
    notice: Option<String>,
}

impl ChecklistSelection {
    fn reconcile(&mut self, previous: &[TaskItemView], items: &[TaskItemView]) {
        self.selected = previous
            .get(self.selected)
            .and_then(|selected| items.iter().position(|task| task.id == selected.id))
            .unwrap_or_else(|| self.selected.min(items.len().saturating_sub(1)));
    }
}

mod task_source {
    use std::cell::{Ref, RefCell, RefMut};
    use std::rc::Rc;

    use super::TaskSnapshot;

    #[derive(Default)]
    pub(super) struct TaskSource(Rc<RefCell<TaskSnapshot>>);

    impl TaskSource {
        pub(super) fn reader(&self) -> TaskReader {
            TaskReader(Rc::clone(&self.0))
        }

        pub(super) fn read(&self) -> Ref<'_, TaskSnapshot> {
            self.0.borrow()
        }

        pub(super) fn write(&mut self) -> RefMut<'_, TaskSnapshot> {
            self.0.borrow_mut()
        }
    }

    #[derive(Clone)]
    pub(super) struct TaskReader(Rc<RefCell<TaskSnapshot>>);

    impl TaskReader {
        pub(super) fn read(&self) -> Ref<'_, TaskSnapshot> {
            self.0.borrow()
        }
    }
}

use task_source::{TaskReader, TaskSource};

#[derive(Clone)]
struct TaskPanel {
    tasks: TaskReader,
    selection: ChecklistSelection,
}

pub(in crate::interactive) struct TaskProgress {
    source: TaskSource,
    pub(in crate::interactive) expanded: bool,
}

impl Default for TaskProgress {
    fn default() -> Self {
        Self {
            source: TaskSource::default(),
            expanded: true,
        }
    }
}

enum TaskChange {
    Unchanged,
    Metadata,
    Owners,
    List(Option<TaskListView>),
}

impl TaskSnapshot {
    fn refresh(
        &mut self,
        read: Option<anyhow::Result<Option<TaskListView>>>,
        agents: &[SubagentView],
    ) -> TaskChange {
        let mut change = TaskChange::Unchanged;
        match read {
            Some(Ok(view)) => {
                if self.error.take().is_some() || !self.loaded {
                    change = TaskChange::Metadata;
                }
                self.loaded = true;
                if self.view != view {
                    change = TaskChange::List(std::mem::replace(&mut self.view, view));
                }
            }
            Some(Err(error)) => {
                let error = format!("Tasks not refreshed: {error}");
                if self.error.as_ref() != Some(&error) {
                    self.error = Some(error);
                    change = TaskChange::Metadata;
                }
            }
            None => {}
        }
        if self.owners.len() != agents.len()
            || agents.iter().any(|agent| {
                self.owners.get(&agent.id) != Some(agent.alias.as_ref().unwrap_or(&agent.id))
            })
        {
            self.owners = agents
                .iter()
                .map(|agent| {
                    (
                        agent.id.clone(),
                        agent.alias.clone().unwrap_or_else(|| agent.id.clone()),
                    )
                })
                .collect();
            if matches!(change, TaskChange::Unchanged) {
                change = TaskChange::Owners;
            }
        }
        change
    }

    fn items(&self) -> &[TaskItemView] {
        self.view.as_ref().map_or(&[], |view| view.tasks.as_slice())
    }
}

impl TaskPanel {
    fn handle_key(&mut self, key: KeyInput) -> UiAction {
        match key {
            KeyInput::Up | KeyInput::Down => {
                let selected = self.selection.selected;
                self.selection.selected = if key == KeyInput::Up {
                    selected.saturating_sub(1)
                } else {
                    (selected + 1).min(self.tasks.read().items().len().saturating_sub(1))
                };
                self.selection.detail_offset = 0;
                self.selection.notice = None;
            }
            KeyInput::CtrlUp => {
                self.selection.detail_offset = self.selection.detail_offset.saturating_sub(1);
            }
            KeyInput::CtrlDown => {
                self.selection.detail_offset = self.selection.detail_offset.saturating_add(1);
            }
            KeyInput::Enter => {
                if let Some(task) = self.tasks.read().items().get(self.selection.selected) {
                    if let Some(owner) = &task.owner {
                        return UiAction::OpenTaskOwner(owner.as_str().to_owned());
                    }
                    self.selection.notice = Some("This task has no assigned agent.".into());
                }
            }
            _ => {}
        }
        UiAction::None
    }
}

impl TaskSnapshot {
    fn summary(&self) -> String {
        let tasks = self.items();
        let completed = tasks
            .iter()
            .filter(|task| task.status == TaskStatusView::Completed)
            .count();
        let active = tasks
            .iter()
            .filter(|task| task.status == TaskStatusView::InProgress)
            .count();
        let blocked = tasks
            .iter()
            .filter(|task| !task.unresolved.is_empty() && task.status != TaskStatusView::Completed)
            .count();
        format!(
            "Tasks · {completed}/{} completed · {active} in progress · {blocked} blocked",
            tasks.len()
        )
    }

    fn task_row(&self, task: &TaskItemView, mode: TaskRowMode, width: u16) -> StyledLine {
        let (marker, color) = match task.status {
            TaskStatusView::Pending => ("[ ]", ThemeColor::Default),
            TaskStatusView::InProgress => IN_PROGRESS_MARKER,
            TaskStatusView::Completed => COMPLETED_MARKER,
        };
        let prefix = match mode {
            TaskRowMode::Selected => "> ",
            TaskRowMode::Listed | TaskRowMode::Progress => "  ",
        };
        let subject = if task.status == TaskStatusView::InProgress {
            task.active_form.as_deref().unwrap_or(&task.subject)
        } else {
            &task.subject
        };
        let owner = task
            .owner
            .as_ref()
            .map(|owner| {
                self.owners
                    .get(owner.as_str())
                    .map_or(owner.as_str(), String::as_str)
            })
            .unwrap_or("—");
        let owner_width = usize::from(width / 3).min(text::display_width(owner));
        let owner = text::truncate(owner, owner_width);
        let label_width = usize::from(width).saturating_sub(
            text::display_width(prefix) + marker.len() + owner_width + 1 + TASK_OWNER_GAP.len(),
        );
        let label = text::truncate(
            &format!("#{} {}", task.id, single_line(subject)),
            label_width,
        );
        let (prefix_color, label_color) = if mode == TaskRowMode::Progress {
            (ThemeColor::Dim, ThemeColor::Dim)
        } else {
            (ThemeColor::Accent, ThemeColor::Default)
        };
        let line = StyledLine::segments([
            (prefix.to_owned(), prefix_color),
            (marker.to_owned(), color),
            (format!(" {label}{TASK_OWNER_GAP}"), label_color),
            (owner, ThemeColor::Dim),
        ])
        .fit(width);
        if mode == TaskRowMode::Selected {
            line.bg(ThemeColor::SelectedBg)
        } else {
            line
        }
    }
}

impl TaskProgress {
    pub(in crate::interactive) fn progress_lines(&self, width: u16) -> Vec<StyledLine> {
        let snapshot = self.source.read();
        let items = snapshot.items();
        let mut lines = Vec::new();
        if !items.is_empty() {
            lines.push(StyledLine::new("", ThemeColor::Default).fit(width));
            lines.push(
                StyledLine::new(
                    format!("{} · /tasks · ctrl+t", snapshot.summary()),
                    ThemeColor::Dim,
                )
                .fit(width),
            );
            if self.expanded {
                let ordered = [
                    TaskStatusView::InProgress,
                    TaskStatusView::Pending,
                    TaskStatusView::Completed,
                ]
                .into_iter()
                .flat_map(|status| items.iter().rev().filter(move |task| task.status == status));
                for task in ordered.take(MAX_PROGRESS_ROWS) {
                    lines.push(snapshot.task_row(task, TaskRowMode::Progress, width));
                    if !task.unresolved.is_empty() {
                        lines.push(
                            StyledLine::new(
                                format!("    blocked by {}", dependencies(&task.unresolved)),
                                ThemeColor::Dim,
                            )
                            .fit(width),
                        );
                    }
                }
            }
        }
        if let Some(error) = &snapshot.error {
            lines.push(StyledLine::new(single_line(error), ThemeColor::Error).fit(width));
        }
        lines
    }
}

impl TaskPanel {
    fn render_lines(&self, width: u16, height: usize) -> Vec<StyledLine> {
        let height = height.min(PANEL_MAX_HEIGHT);
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let inner = width;
        let mut rows = Vec::new();
        let snapshot = self.tasks.read();
        let items = snapshot.items();
        if !items.is_empty() {
            rows.push(StyledLine::new(snapshot.summary(), ThemeColor::Title));
        }
        if !snapshot.loaded && snapshot.error.is_none() {
            rows.push(StyledLine::new("Loading tasks…", ThemeColor::Dim));
        }
        for error in [snapshot.error.as_ref(), self.selection.notice.as_ref()]
            .into_iter()
            .flatten()
        {
            rows.push(StyledLine::new(single_line(error), ThemeColor::Error));
        }
        if !items.is_empty() {
            rows.push(StyledLine::new("", ThemeColor::Default));
        }
        let budget = height.saturating_sub(rows.len() + 1);
        let list_rows = budget.div_ceil(2).min(items.len());
        let selected = self.selection.selected;
        let start = selected.saturating_sub(list_rows.saturating_sub(1));
        for (index, task) in items.iter().enumerate().skip(start).take(list_rows) {
            let mode = if index == selected {
                TaskRowMode::Selected
            } else {
                TaskRowMode::Listed
            };
            rows.push(snapshot.task_row(task, mode, inner));
        }
        if list_rows > 0 {
            rows.push(StyledLine::new("", ThemeColor::Default));
        }
        let detail_rows = height.saturating_sub(rows.len());
        if let Some(task) = items.get(selected) {
            let detail = format!(
                "Status: {} · Owner: {}\nPrerequisites: {}\nBlocked by: {} · Blocks: {}\n{}",
                match task.status {
                    TaskStatusView::Pending => "pending",
                    TaskStatusView::InProgress => "in_progress",
                    TaskStatusView::Completed => "completed",
                },
                task.owner.as_ref().map_or("—", |owner| owner.as_str()),
                dependencies(&task.blocked_by),
                dependencies(&task.unresolved),
                dependencies(&task.blocks),
                task.description,
            );
            let detail = text::wrap(&detail, usize::from(inner));
            let start = self
                .selection
                .detail_offset
                .min(detail.len().saturating_sub(detail_rows.max(1)));
            rows.extend(
                detail
                    .into_iter()
                    .skip(start)
                    .take(detail_rows)
                    .map(|line| StyledLine::new(line, ThemeColor::Dim)),
            );
        }
        rows.into_iter()
            .take(height)
            .map(|line| line.fit(width))
            .collect()
    }
}

fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn dependencies(ids: &[String]) -> String {
    if ids.is_empty() {
        "—".into()
    } else {
        ids.iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(PartialEq)]
enum AgentOpenSelection {
    Checklist(Option<(String, Option<AgentInstanceId>)>),
    Activity(Option<ActivitySelection>),
}

#[derive(Clone, Copy)]
pub(in crate::interactive) enum AgentOpenSource {
    Activity,
    Checklist,
}

struct AgentDetailRequest {
    master_id: AgentInstanceId,
    registration: Option<AgentRegistrationId>,
    panel: WidgetHandle<ActiveOverlay>,
    selection: AgentOpenSelection,
    source: AgentOpenSource,
    read: tokio::task::JoinHandle<anyhow::Result<crate::runtime::SubagentView>>,
}

impl Drop for AgentDetailRequest {
    fn drop(&mut self) {
        self.read.abort();
    }
}

#[derive(Default)]
pub(in crate::interactive) struct AgentDetailOpener {
    pending: Option<AgentDetailRequest>,
}

impl AgentDetailOpener {
    pub(in crate::interactive) fn start(
        &mut self,
        target: String,
        source: AgentOpenSource,
        attachment: &AgentAttachment,
        subagents: &mut SubagentProjection,
        state: &mut UiState,
    ) {
        self.clear(state);
        if matches!(source, AgentOpenSource::Checklist) && target == attachment.id().as_str() {
            subagents.switch_to_main();
            close_tasks(state);
            return;
        }
        let Some(panel) = state.active_overlay else {
            return;
        };
        let Some(ActiveOverlay::Tasks(tasks)) = state.runtime.widget(panel) else {
            return;
        };
        let selection = tasks.agent_open_selection();
        let registration = match attachment.registration_id() {
            Ok(registration) => registration,
            Err(error) => {
                Self::report_failure(source, Err(error), state);
                return;
            }
        };
        let master_id = attachment.id().clone();
        let attachment = attachment.clone();
        let read = tokio::spawn(async move { attachment.subagent_view(&target).await });
        self.pending = Some(AgentDetailRequest {
            master_id,
            registration,
            panel,
            selection,
            source,
            read,
        });
        Self::set_loading(state, panel, true);
    }

    pub(in crate::interactive) fn poll(
        &mut self,
        attachment: &AgentAttachment,
        subagents: &mut SubagentProjection,
        state: &mut UiState,
    ) -> bool {
        let Some(request) = &mut self.pending else {
            return false;
        };
        if state.active_overlay.map(|panel| panel.id()) != Some(request.panel.id())
            || !matches!(state.runtime.widget(request.panel), Some(ActiveOverlay::Tasks(panel))
                if panel.agent_open_selection() == request.selection)
            || attachment.id() != &request.master_id
            || attachment.registration_id().ok().as_ref() != Some(&request.registration)
        {
            self.clear(state);
            return true;
        }
        if state.interaction.is_some() {
            return false;
        }
        let Some(result) = (&mut request.read).now_or_never() else {
            return false;
        };
        let result = result
            .map_err(anyhow::Error::from)
            .and_then(|view| view)
            .and_then(|view| subagents.install_detail(state, view));
        let source = request.source;
        self.clear(state);
        if matches!(result, Ok(true)) {
            close_tasks(state);
        } else {
            Self::report_failure(source, result, state);
        }
        true
    }

    #[cfg(test)]
    pub(in crate::interactive) async fn settle(
        &mut self,
        attachment: &AgentAttachment,
        subagents: &mut SubagentProjection,
        state: &mut UiState,
    ) {
        if let Some(request) = &self.pending {
            while !request.read.is_finished() {
                tokio::task::yield_now().await;
            }
        }
        self.poll(attachment, subagents, state);
    }

    fn clear(&mut self, state: &mut UiState) {
        if let Some(request) = self.pending.take() {
            Self::set_loading(state, request.panel, false);
        }
    }

    fn set_loading(state: &mut UiState, panel: WidgetHandle<ActiveOverlay>, loading: bool) {
        state.runtime.update_widget(panel, |overlay| {
            if let ActiveOverlay::Tasks(panel) = overlay {
                panel.opening_agent = loading;
            }
        });
    }

    fn report_failure(source: AgentOpenSource, result: anyhow::Result<bool>, state: &mut UiState) {
        match source {
            AgentOpenSource::Activity => {
                let message = match result {
                    Err(error) => format!("failed to open subagent: {error}"),
                    Ok(_) => "subagent session is not available".into(),
                };
                state.notify(NotifyKind::Warning, message);
            }
            AgentOpenSource::Checklist => {
                let message = match result {
                    Err(error) => format!("Cannot open the responsible agent: {error}"),
                    Ok(_) => "The responsible agent's session is unavailable.".into(),
                };
                if let Some(handle) = state.active_overlay {
                    state.runtime.update_widget(handle, |overlay| {
                        if let ActiveOverlay::Tasks(panel) = overlay {
                            panel.checklist.selection.notice = Some(message);
                        }
                    });
                }
            }
        }
    }
}

type TaskRead = tokio::task::JoinHandle<(
    Option<phi_sdk::tasks::TaskSubscription>,
    anyhow::Result<Option<TaskListView>>,
)>;

struct ActivityRead {
    activities: AgentActivities,
    children: Vec<AgentAttachment>,
    selector: Option<(String, Vec<BashExecution>)>,
    detail: Option<(BashView, String)>,
}

#[derive(Default)]
pub(in crate::interactive) struct TaskRefresh {
    registration: Option<AgentRegistrationId>,
    pending: Option<TaskRead>,
    read_requested: bool,
    panel_open: bool,
    task_changes: Option<phi_sdk::tasks::TaskSubscription>,
    changes: Option<AgentChanges>,
    children: Vec<(AgentAttachment, AgentChanges)>,
    activity_read: Option<tokio::task::JoinHandle<anyhow::Result<ActivityRead>>>,
    activity_requested: bool,
}

impl Drop for TaskRefresh {
    fn drop(&mut self) {
        if let Some(task) = self.activity_read.take() {
            task.abort();
        }
        if let Some(task) = self.pending.take() {
            task.abort();
        }
    }
}

impl TaskRefresh {
    pub(in crate::interactive) async fn poll(
        &mut self,
        attachment: &AgentAttachment,
        state: &mut UiState,
        visibility: TaskVisibility,
    ) -> bool {
        let registration = attachment.registration_id().ok().flatten();
        let mut changed = false;
        if self.registration != registration {
            if let Some(task) = self.activity_read.take() {
                task.abort();
            }
            self.activity_requested = true;
            if let Some(task) = self.pending.take() {
                task.abort();
            }
            self.registration = registration;
            self.read_requested = true;
            self.task_changes = None;
            self.changes = None;
            self.children.clear();
            state.close_bash_selector();
            close_tasks(state);
            state.tasks = TaskProgress::default();
            state.bash_views.clear();
            state.activity_agents.clear();
            state.tasks_resume = None;
            changed = true;
        }
        let initial = self.changes.is_none();
        let changes = self
            .changes
            .get_or_insert_with(|| attachment.subscribe_changes());
        let mut activity_changed = initial | changes.changed();
        for (_, changes) in &mut self.children {
            activity_changed |= changes.changed();
        }
        self.activity_requested |= activity_changed;
        if self
            .activity_read
            .as_ref()
            .is_some_and(|task| task.is_finished())
        {
            let result = self.activity_read.take().unwrap().await;
            match result.unwrap_or_else(|error| Err(error.into())) {
                Ok(read) => {
                    self.children.retain(|(owner, _)| {
                        read.children
                            .iter()
                            .any(|current| current.id() == owner.id())
                    });
                    for owner in &read.children {
                        if !self
                            .children
                            .iter()
                            .any(|(current, _)| current.id() == owner.id())
                        {
                            self.children
                                .push((owner.clone(), owner.subscribe_changes()));
                        }
                    }
                    changed |= project_activities(state, read.activities, &read.children);
                    if let Some((owner, commands)) = read.selector {
                        changed |= project_bash_selector(state, &owner, commands);
                    }
                    if let Some((command, output)) = read.detail {
                        changed |= project_bash_detail(state, command, output);
                    }
                }
                Err(error) => {
                    self.activity_requested = true;
                    state.notify(
                        NotifyKind::Warning,
                        format!("Cannot observe Agent activities: {error}"),
                    );
                    changed = true;
                }
            }
        }
        if self.activity_requested && self.activity_read.is_none() {
            self.activity_requested = false;
            let root = attachment.clone();
            let mut children = self
                .children
                .iter()
                .map(|(owner, _)| owner.clone())
                .collect::<Vec<_>>();
            let selector = state
                .bash_selector
                .and_then(|handle| state.runtime.widget(handle))
                .map(|selector| selector.owner.clone());
            let detail = bash_detail_target(state);
            self.activity_read = Some(tokio::spawn(async move {
                let activities = root.activities().await?;
                read_activity_children(&root, &activities, &mut children).await;
                let selector = if let Some(owner) = selector {
                    let commands = match owner_attachment(&root, &owner).await {
                        Ok(attachment) => foreground_commands(&attachment),
                        Err(_) => Vec::new(),
                    };
                    Some((owner, commands))
                } else {
                    None
                };
                let detail = if let Some((owner, id)) = detail {
                    read_bash_detail(&root, &owner, &id).await.ok()
                } else {
                    None
                };
                Ok(ActivityRead {
                    activities,
                    children,
                    selector,
                    detail,
                })
            }));
        }
        if let Some(result) = self
            .task_changes
            .as_mut()
            .and_then(|changes| changes.changed().now_or_never())
        {
            self.read_requested = true;
            if let Err(error) = result {
                self.task_changes = None;
                state.notify(
                    NotifyKind::Warning,
                    format!("Task observation failed: {error}"),
                );
                changed = true;
            }
        }
        let read = if self.pending.as_ref().is_some_and(|task| task.is_finished()) {
            Some(match self.pending.take().unwrap().await {
                Ok((subscription, result)) => {
                    self.task_changes = subscription;
                    result
                }
                Err(error) => Err(anyhow::Error::new(error)),
            })
        } else {
            None
        };
        let updated = refresh_task_snapshot(state, read);
        changed |= updated && (visibility == TaskVisibility::Visible || tasks_open(state));
        let panel_open = tasks_open(state);
        if panel_open && !self.panel_open {
            self.read_requested = true;
        }
        self.panel_open = panel_open;
        if visibility == TaskVisibility::Visible && self.pending.is_none() && self.read_requested {
            self.read_requested = false;
            let attachment = attachment.clone();
            let subscription = self.task_changes.take();
            self.pending = Some(tokio::spawn(async move {
                let subscription = match subscription {
                    Some(subscription) => Some(subscription),
                    None => match attachment.subscribe_tasks().await {
                        Ok(subscription) => subscription,
                        Err(error) => return (None, Err(error)),
                    },
                };
                let view = attachment.observe_tasks().await;
                (subscription, view)
            }));
        }
        changed
    }

    #[cfg(test)]
    pub(in crate::interactive) async fn settle(
        &mut self,
        attachment: &AgentAttachment,
        state: &mut UiState,
        visibility: TaskVisibility,
    ) -> bool {
        let changed = self.poll(attachment, state, visibility).await;
        if let Some(task) = &self.activity_read {
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
        }
        changed | self.poll(attachment, state, visibility).await
    }
}

fn sync_activities(state: &mut UiState) -> bool {
    let Some(handle) = state.active_overlay else {
        return false;
    };
    let Some(ActiveOverlay::Tasks(panel)) = state.runtime.widget(handle) else {
        return false;
    };
    if panel
        .activities
        .matches(&state.activity_agents, &state.bash_views)
    {
        return false;
    }
    let agents = state.activity_agents.clone();
    let commands = state.bash_views.clone();
    state.runtime.update_widget(handle, |overlay| {
        if let ActiveOverlay::Tasks(panel) = overlay {
            panel.activities.sync(agents, commands);
        }
    });
    true
}

pub(in crate::interactive) fn toggle_tasks(state: &mut UiState) {
    state.tasks.expanded = !state.tasks.expanded;
}

fn refresh_task_snapshot(
    state: &mut UiState,
    read: Option<anyhow::Result<Option<TaskListView>>>,
) -> bool {
    let change = state
        .tasks
        .source
        .write()
        .refresh(read, &state.activity_agents);
    let previous = match change {
        TaskChange::Unchanged => return false,
        TaskChange::Metadata => return true,
        TaskChange::Owners => {
            let checklist_open = matches!(
                state.active_overlay.and_then(|handle| state.runtime.widget(handle)),
                Some(ActiveOverlay::Tasks(panel)) if panel.region == TaskRegion::Checklist
            );
            return (state.tasks.expanded || checklist_open)
                && state
                    .tasks
                    .source
                    .read()
                    .items()
                    .iter()
                    .any(|task| task.owner.is_some());
        }
        TaskChange::List(previous) => previous,
    };
    let previous = previous
        .as_ref()
        .map_or(&[][..], |view| view.tasks.as_slice());
    let snapshot = state.tasks.source.read();
    let items = snapshot.items();
    if let Some(handle) = state.active_overlay
        && matches!(state.runtime.widget(handle), Some(ActiveOverlay::Tasks(_)))
    {
        state.runtime.update_widget(handle, |overlay| {
            if let ActiveOverlay::Tasks(panel) = overlay {
                panel.checklist.selection.reconcile(previous, items);
            }
        });
    } else if let Some(resume) = &mut state.tasks_resume {
        resume.checklist.reconcile(previous, items);
    }
    true
}

pub(in crate::interactive) fn close_tasks(state: &mut UiState) {
    if tasks_open(state) {
        crate::interactive::overlays::close_active(state);
    }
}

pub(in crate::interactive) fn tasks_open(state: &UiState) -> bool {
    matches!(
        state
            .active_overlay
            .and_then(|handle| state.runtime.widget(handle)),
        Some(ActiveOverlay::Tasks(_))
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::interactive) struct BashView {
    pub(in crate::interactive) owner: String,
    pub(in crate::interactive) execution: BashExecution,
}

pub(in crate::interactive) const BASH_HANDOFF_KEYS: [(KeyInput, BashCompletion); 2] = [
    (KeyInput::Ctrl('b'), BashCompletion::Passive),
    (KeyInput::Ctrl('B'), BashCompletion::Resume),
];

pub(in crate::interactive) fn bash_handoff_key(key: &KeyInput) -> Option<BashCompletion> {
    BASH_HANDOFF_KEYS
        .iter()
        .find_map(|(binding, completion)| (binding == key).then_some(*completion))
}

pub(in crate::interactive) struct BashSelector {
    completion: BashCompletion,
    owner: String,
    commands: Vec<BashExecution>,
    menu: SelectMenuState,
}

impl Widget for BashSelector {
    type Action = UiAction;

    fn render(&self, context: &RenderContext<'_>) -> Vec<StyledLine> {
        let width = context.area.width;
        if width == 0 || context.area.height == Some(0) {
            return Vec::new();
        }
        let child = context.with_area(RenderArea {
            width: width.saturating_sub(4).min(BASH_SELECTOR_MAX_WIDTH),
            ..context.area
        });
        let policy = match self.completion {
            BashCompletion::Passive => "passive",
            BashCompletion::Resume => "resume",
        };
        let shell_selected = self
            .commands
            .get(self.menu.selected)
            .is_some_and(BashExecution::is_shell);
        let mut lines = vec![if shell_selected {
            StyledLine::new("Background shell", ThemeColor::Title)
        } else {
            StyledLine::segments([
                ("Background Bash".to_owned(), ThemeColor::Title),
                (format!(" · {policy}"), ThemeColor::Dim),
            ])
        }];
        let start = self
            .menu
            .selected
            .saturating_sub(BASH_SELECTOR_VISIBLE_ROWS - 1);
        lines.extend(
            self.commands
                .iter()
                .enumerate()
                .skip(start)
                .take(BASH_SELECTOR_VISIBLE_ROWS)
                .map(|(index, execution)| {
                    StyledLine::segments([
                        (
                            if index == self.menu.selected {
                                "> "
                            } else {
                                "  "
                            }
                            .to_owned(),
                            ThemeColor::Accent,
                        ),
                        (
                            if execution.is_shell() {
                                format!("! {}", single_line(&execution.command))
                            } else {
                                single_line(&execution.command)
                            },
                            ThemeColor::Default,
                        ),
                    ])
                }),
        );
        lines.push(StyledLine::new(
            "↑↓ select · enter confirm · escape cancel",
            ThemeColor::Dim,
        ));
        let max_height = lines.len() + 2;
        Panel {
            title: String::new(),
            lines,
            max_height,
            border_color: ThemeColor::Dim,
        }
        .render(&child)
        .into_iter()
        .take(context.area.height.unwrap_or(usize::MAX))
        .map(|line| line.prepend_segment("   ", ThemeColor::Dim).fit(width))
        .collect()
    }

    fn handle_input(&mut self, key: &KeyInput) -> InputOutcome<UiAction> {
        match key {
            KeyInput::Up => self.menu.move_up(self.commands.len()),
            KeyInput::Down => self.menu.move_down(self.commands.len()),
            KeyInput::Enter => {
                if let Some(execution) = self.commands.get(self.menu.selected) {
                    return InputOutcome::Action(UiAction::BackgroundBash {
                        owner: self.owner.clone(),
                        id: execution.id.clone(),
                        completion: self.completion,
                    });
                }
            }
            KeyInput::Esc | KeyInput::Ctrl('c') => {
                return InputOutcome::Action(UiAction::CloseBashSelector);
            }
            _ => {}
        }
        InputOutcome::Consumed
    }
}

impl UiState {
    pub(in crate::interactive) fn close_bash_selector(&mut self) {
        if let Some(handle) = self.bash_selector.take() {
            self.runtime.remove_widget(handle);
        }
    }

    pub(in crate::interactive) fn bash_selector_lines(
        &self,
        context: &RenderContext<'_>,
    ) -> Option<Vec<StyledLine>> {
        self.bash_selector
            .and_then(|handle| self.runtime.widget(handle))
            .map(|selector| selector.render(context))
    }
}

#[derive(Clone, PartialEq, Eq)]
enum ActivitySelection {
    Agent(String),
    Bash { owner: String, id: String },
}

#[derive(Clone, PartialEq, Eq)]
struct ActivityPanel {
    agents: Vec<SubagentView>,
    commands: Vec<BashView>,
    selected: usize,
}

impl ActivityPanel {
    pub(in crate::interactive) fn new(agents: Vec<SubagentView>, commands: Vec<BashView>) -> Self {
        Self {
            agents,
            commands,
            selected: 0,
        }
    }

    fn selection_at(&self, index: usize) -> Option<ActivitySelection> {
        if let Some(agent) = self.agents.get(index) {
            Some(ActivitySelection::Agent(agent.id.clone()))
        } else {
            self.commands
                .get(index.saturating_sub(self.agents.len()))
                .map(|command| ActivitySelection::Bash {
                    owner: command.owner.clone(),
                    id: command.execution.id.clone(),
                })
        }
    }

    fn selection(&self) -> Option<ActivitySelection> {
        self.selection_at(self.selected)
    }

    pub(in crate::interactive) fn restore_selection(
        &mut self,
        selected: Option<&ActivitySelection>,
    ) {
        let count = self.agents.len() + self.commands.len();
        self.selected = (0..count)
            .find(|index| self.selection_at(*index).as_ref() == selected)
            .unwrap_or_else(|| self.selected.min(count.saturating_sub(1)));
    }

    pub(in crate::interactive) fn matches(
        &self,
        agents: &[SubagentView],
        commands: &[BashView],
    ) -> bool {
        self.agents == agents && self.commands == commands
    }

    pub(in crate::interactive) fn sync(
        &mut self,
        agents: Vec<SubagentView>,
        commands: Vec<BashView>,
    ) {
        let selected = self.selection();
        self.agents = agents;
        self.commands = commands;
        self.restore_selection(selected.as_ref());
    }

    pub(in crate::interactive) fn handle_key(&mut self, key: KeyInput) -> UiAction {
        let count = self.agents.len() + self.commands.len();
        match key {
            KeyInput::Up => self.selected = self.selected.saturating_sub(1),
            KeyInput::Down => self.selected = (self.selected + 1).min(count.saturating_sub(1)),
            KeyInput::Enter => {
                if let Some(agent) = self.agents.get(self.selected) {
                    return UiAction::EnterSubagent(agent.id.clone());
                }
                if let Some(command) = self
                    .commands
                    .get(self.selected.saturating_sub(self.agents.len()))
                {
                    return UiAction::OpenBashOutput {
                        owner: command.owner.clone(),
                        id: command.execution.id.clone(),
                    };
                }
            }
            KeyInput::Ctrl('d') => {
                if let Some(agent) = self.agents.get(self.selected) {
                    if agent.status == SubagentStatus::Running {
                        return UiAction::CancelSubagent(agent.id.clone());
                    }
                } else if let Some(command) = self
                    .commands
                    .get(self.selected.saturating_sub(self.agents.len()))
                    && command.execution.status == BashStatus::Running
                {
                    return UiAction::StopBash {
                        owner: command.owner.clone(),
                        id: command.execution.id.clone(),
                    };
                }
            }
            _ => {}
        }
        UiAction::None
    }

    pub(in crate::interactive) fn render_lines(
        &self,
        width: u16,
        height: usize,
    ) -> Vec<StyledLine> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let mut rows: Vec<StyledLine> = self
            .agents
            .iter()
            .map(|agent| {
                use phi_sdk::agent_manager::DelegationMode;

                let (marker, color) = subagent_status_marker(agent.status);
                let title = format_agent_title(&agent.name);
                let mode = match agent.mode {
                    Some(DelegationMode::Foreground) => " · foreground",
                    Some(DelegationMode::Background) => " · background",
                    None => "",
                };
                let status = match agent.status {
                    SubagentStatus::Running => "running",
                    SubagentStatus::Success => "completed",
                    SubagentStatus::Failed => "failed",
                    SubagentStatus::Cancelled => "cancelled",
                    SubagentStatus::Interrupted => "interrupted",
                };
                StyledLine::segments([
                    (marker.to_owned(), color),
                    (format!(" {title}{mode} · {status}"), ThemeColor::Default),
                ])
            })
            .chain(self.commands.iter().map(|command| {
                let (marker, color) = match command.execution.status {
                    BashStatus::Running => IN_PROGRESS_MARKER,
                    BashStatus::Completed => COMPLETED_MARKER,
                    BashStatus::Failed => FAILED_MARKER,
                    BashStatus::Stopped => STOPPED_MARKER,
                };
                StyledLine::segments([
                    (marker.to_owned(), color),
                    (
                        format!(
                            " [{}] {} · {} · {} · {}",
                            if command.execution.is_shell() {
                                "shell"
                            } else {
                                "bash"
                            },
                            single_line(&command.execution.command),
                            if command.execution.is_shell() {
                                match command.execution.mode {
                                    BashMode::Foreground => "foreground",
                                    BashMode::Background => "background",
                                }
                            } else {
                                bash_execution_label(
                                    command.execution.mode,
                                    command.execution.completion,
                                )
                            },
                            command.owner,
                            status_label(command.execution.status)
                        ),
                        ThemeColor::Default,
                    ),
                ])
            }))
            .collect();
        let budget = height;
        let start = self.selected.saturating_sub(budget.saturating_sub(1));
        rows = rows
            .into_iter()
            .enumerate()
            .skip(start)
            .take(budget)
            .map(|(index, row)| {
                row.prepend_segment(
                    if index == self.selected { "> " } else { "  " },
                    ThemeColor::Accent,
                )
            })
            .collect();
        rows.into_iter().map(|line| line.fit(width)).collect()
    }
}

#[derive(Clone)]
pub(in crate::interactive) struct BashDetails {
    pub(in crate::interactive) command: BashView,
    pub(in crate::interactive) output: String,
    offset: usize,
}

impl BashDetails {
    pub(in crate::interactive) fn new(command: BashView, output: String) -> Self {
        Self {
            command,
            output,
            offset: 0,
        }
    }

    pub(in crate::interactive) fn handle_key(&mut self, key: KeyInput) -> UiAction {
        if is_running_in_foreground(&self.command.execution)
            && let Some(completion) = bash_handoff_key(&key)
            && accepts_handoff_completion(&self.command.execution, completion)
        {
            return UiAction::BackgroundBash {
                owner: self.command.owner.clone(),
                id: self.command.execution.id.clone(),
                completion,
            };
        }
        match key {
            KeyInput::Esc | KeyInput::Ctrl('c') | KeyInput::Ctrl('t') => {
                return UiAction::CloseActiveOverlay;
            }
            KeyInput::Up => self.offset = self.offset.saturating_sub(1),
            KeyInput::Down => self.offset = self.offset.saturating_add(1),
            KeyInput::Ctrl('d') if self.command.execution.status == BashStatus::Running => {
                return UiAction::StopBash {
                    owner: self.command.owner.clone(),
                    id: self.command.execution.id.clone(),
                };
            }
            _ => {}
        }
        UiAction::None
    }

    pub(in crate::interactive) fn render_lines(
        &self,
        width: u16,
        height: usize,
        theme: &Theme,
    ) -> Vec<StyledLine> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let execution = &self.command.execution;
        let mut lines = vec![StyledLine::new(
            format!("{} · {}", status_label(execution.status), execution.command),
            ThemeColor::Title,
        )];
        if let Some(path) = &execution.output_path {
            lines.push(StyledLine::new(path.display().to_string(), ThemeColor::Dim));
        }
        let output = phi_tui::text::wrap(&self.output, usize::from(width.saturating_sub(4)));
        let budget = height.saturating_sub(6);
        let offset = self.offset.min(output.len().saturating_sub(budget));
        lines.extend(
            output
                .into_iter()
                .skip(offset)
                .take(budget)
                .map(|line| StyledLine::new(line, ThemeColor::Default)),
        );
        let controls = if is_running_in_foreground(execution) {
            if accepts_handoff_completion(execution, BashCompletion::Resume) {
                " · ctrl+b/B background · ctrl+d stop"
            } else {
                " · ctrl+b background · ctrl+d stop"
            }
        } else if execution.status == BashStatus::Running {
            " · ctrl+d stop"
        } else {
            ""
        };
        lines.push(StyledLine::new(
            format!("latest 50 KiB · ↑↓ scroll{controls} · escape close"),
            ThemeColor::Dim,
        ));
        Panel {
            title: if execution.is_shell() {
                "Shell output"
            } else {
                "Bash output"
            }
            .into(),
            lines,
            max_height: height,
            border_color: ThemeColor::BorderAccent,
        }
        .render(&RenderContext::width(width, theme))
        .into_iter()
        .take(height)
        .map(|line| line.fit(width))
        .collect()
    }
}

pub(in crate::interactive) fn status_label(status: BashStatus) -> &'static str {
    match status {
        BashStatus::Running => "running",
        BashStatus::Completed => "completed",
        BashStatus::Failed => "failed",
        BashStatus::Stopped => "stopped",
    }
}

async fn owner_attachment(root: &AgentAttachment, owner: &str) -> anyhow::Result<AgentAttachment> {
    if owner == root.id().as_str() {
        Ok(root.clone())
    } else {
        root.child_attachment(owner).await
    }
}

async fn read_activity_children(
    root: &AgentAttachment,
    activities: &AgentActivities,
    children: &mut Vec<AgentAttachment>,
) {
    children.retain(|owner| {
        owner.snapshot().status != AgentInstanceStatus::Stopped
            && activities
                .agents
                .iter()
                .any(|agent| agent.child_agent_id == owner.id().as_str())
    });
    for agent in &activities.agents {
        if agent.admission == SubagentAdmission::Accepted
            && !children
                .iter()
                .any(|owner| owner.id().as_str() == agent.child_agent_id)
            && let Ok(owner) = root.child_attachment(&agent.child_agent_id).await
        {
            children.push(owner);
        }
    }
}

fn project_agents(
    links: &[crate::session::SubagentChildLink],
    children: &[AgentAttachment],
) -> Vec<SubagentView> {
    links
        .iter()
        .filter(|link| link.admission != SubagentAdmission::Pending)
        .map(|link| {
            let mut view = SubagentView::from(link);
            if let Some(progress) = children
                .iter()
                .find(|owner| owner.id().as_str() == view.id)
                .and_then(|owner| owner.snapshot().progress)
            {
                view.status = match (progress.status, progress.cancellation_reason) {
                    (ExecutionStatus::Running, _) => SubagentStatus::Running,
                    (ExecutionStatus::Completed, _) => SubagentStatus::Success,
                    (ExecutionStatus::Failed, _) => SubagentStatus::Failed,
                    (ExecutionStatus::Cancelled, Some(CancellationReason::UserRequested)) => {
                        SubagentStatus::Cancelled
                    }
                    (ExecutionStatus::Cancelled, _) => SubagentStatus::Interrupted,
                };
            }
            view
        })
        .collect()
}

fn project_activities(
    state: &mut UiState,
    activities: AgentActivities,
    children: &[AgentAttachment],
) -> bool {
    let agents = project_agents(&activities.agents, children);
    let commands = activities
        .bash_executions
        .into_iter()
        .map(|(owner, execution)| BashView {
            owner: owner.to_string(),
            execution,
        })
        .collect();
    let mut changed = false;
    if commands != state.bash_views || agents != state.activity_agents {
        state.bash_views = commands;
        state.activity_agents = agents;
        changed = sync_activities(state);
    }
    changed
}

fn bash_detail_target(state: &UiState) -> Option<(String, String)> {
    state
        .active_overlay
        .and_then(|handle| match state.runtime.widget(handle) {
            Some(ActiveOverlay::BashDetails(panel)) => Some((
                panel.command.owner.clone(),
                panel.command.execution.id.clone(),
            )),
            _ => None,
        })
}

fn project_bash_detail(state: &mut UiState, command: BashView, output: String) -> bool {
    let Some(handle) = state.active_overlay else {
        return false;
    };
    let Some(ActiveOverlay::BashDetails(panel)) = state.runtime.widget(handle) else {
        return false;
    };
    if panel.command.owner != command.owner
        || panel.command.execution.id != command.execution.id
        || panel.command == command && panel.output == output
    {
        return false;
    }
    state.runtime.update_widget(handle, |overlay| {
        if let ActiveOverlay::BashDetails(panel) = overlay {
            panel.command = command;
            panel.output = output;
        }
    });
    true
}

async fn read_bash_detail(
    root: &AgentAttachment,
    owner: &str,
    id: &str,
) -> anyhow::Result<(BashView, String)> {
    let attachment = owner_attachment(root, owner).await?;
    let output = attachment.read_bash_output(id).await?;
    let execution = attachment
        .snapshot()
        .bash_executions
        .into_iter()
        .find(|execution| execution.id == id)
        .ok_or_else(|| anyhow::anyhow!("Bash execution is unavailable"))?;
    Ok((
        BashView {
            owner: owner.into(),
            execution,
        },
        output,
    ))
}

pub(in crate::interactive) async fn background_bash(
    root: &AgentAttachment,
    owner: &str,
    id: &str,
    completion: BashCompletion,
    state: &mut UiState,
) {
    state.close_bash_selector();
    let result = async {
        owner_attachment(root, owner)
            .await?
            .background_bash(id, completion)
            .await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    match result {
        Ok(()) if owner == root.id().as_str() => {
            state.conversation.project_shell_handoff(id);
        }
        Ok(()) => {}
        Err(error) => state.notify(
            NotifyKind::Warning,
            format!("Cannot background Bash: {error}"),
        ),
    }
}

pub(in crate::interactive) async fn stop_bash(
    root: &AgentAttachment,
    owner: &str,
    id: &str,
    state: &mut UiState,
) {
    let result = async {
        owner_attachment(root, owner).await?.stop_bash(id).await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
        state.notify(NotifyKind::Warning, format!("Cannot stop Bash: {error}"));
    }
}

pub(in crate::interactive) async fn open_bash_output(
    root: &AgentAttachment,
    owner: &str,
    id: &str,
    state: &mut UiState,
) {
    match read_bash_detail(root, owner, id).await {
        Ok((command, output)) => {
            crate::interactive::overlays::open_bash_output(
                state,
                BashDetails::new(command, output),
            );
        }
        Err(error) => state.notify(
            NotifyKind::Warning,
            format!("Cannot read Bash output: {error}"),
        ),
    }
}

pub(in crate::interactive) async fn open_current_bash(
    root: &AgentAttachment,
    owner: &str,
    completion: BashCompletion,
    state: &mut UiState,
) {
    if state.interaction.is_some() {
        return;
    }
    state.close_bash_selector();
    let result = async {
        let attachment = owner_attachment(root, owner).await?;
        let commands: Vec<_> = foreground_commands(&attachment)
            .into_iter()
            .filter(|execution| accepts_handoff_completion(execution, completion))
            .collect();
        if !commands.is_empty() {
            crate::interactive::overlays::close_active(state);
            state.bash_selector = Some(state.runtime.mount_widget(
                BashSelector {
                    owner: owner.to_owned(),
                    completion,
                    commands,
                    menu: SelectMenuState::default(),
                },
                MountOptions::input(InputContext::custom("bash_selector")).focused(),
            ));
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
        state.notify(
            NotifyKind::Warning,
            format!("Cannot open Bash activities: {error}"),
        );
    }
}

fn is_running_in_foreground(execution: &BashExecution) -> bool {
    execution.mode == BashMode::Foreground && execution.status == BashStatus::Running
}

fn accepts_handoff_completion(execution: &BashExecution, completion: BashCompletion) -> bool {
    !execution.is_shell() || completion == BashCompletion::Passive
}

fn foreground_commands(attachment: &AgentAttachment) -> Vec<BashExecution> {
    attachment
        .snapshot()
        .bash_executions
        .into_iter()
        .filter(is_running_in_foreground)
        .collect()
}

fn project_bash_selector(state: &mut UiState, owner: &str, commands: Vec<BashExecution>) -> bool {
    let Some(handle) = state.bash_selector else {
        return false;
    };
    let Some(selector) = state.runtime.widget(handle) else {
        return false;
    };
    if selector.owner != owner {
        return false;
    }
    let selected = selector
        .commands
        .get(selector.menu.selected)
        .map(|execution| execution.id.clone());
    let commands: Vec<_> = commands
        .into_iter()
        .filter(|execution| accepts_handoff_completion(execution, selector.completion))
        .collect();
    let Some(index) = commands
        .iter()
        .position(|execution| Some(&execution.id) == selected.as_ref())
    else {
        state.close_bash_selector();
        return true;
    };
    if selector.commands == commands {
        return false;
    }
    state.runtime.update_widget(handle, |selector| {
        selector.commands = commands;
        selector.menu.selected = index;
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::{
        WORK_PANEL_MAX_HEIGHT_PERCENT as OVERLAY_MAX_HEIGHT_PERCENT,
        WORK_PANEL_MAX_WIDTH as PANEL_MAX_WIDTH,
        WORK_PANEL_MIN_HEIGHT_PERCENT as OVERLAY_MIN_HEIGHT_PERCENT,
    };
    use phi_sdk::agent_instance::AgentInstanceId;
    use phi_tui::InputOutcome;

    fn command(id: &str, mode: BashMode) -> BashView {
        BashView {
            owner: "master".into(),
            execution: BashExecution {
                id: id.into(),
                turn_id: "turn".into(),
                tool_call_id: format!("call-{id}"),
                command: format!("command {id}"),
                mode,
                completion: Default::default(),
                status: BashStatus::Running,
                output_path: None,
                exit_code: None,
                error: None,
            },
        }
    }

    fn mount_selector(state: &mut UiState, commands: Vec<BashExecution>) {
        state.bash_selector = Some(state.runtime.mount_widget(
            BashSelector {
                owner: "master".into(),
                completion: BashCompletion::Passive,
                commands,
                menu: SelectMenuState::default(),
            },
            MountOptions::input(InputContext::custom("bash_selector")).focused(),
        ));
    }

    #[test]
    fn activity_observation_invalidates_only_visible_components() {
        let mut state = UiState::default();
        state.editor.replace_text("retained draft");
        let mut command = command("background", BashMode::Background);
        let activities = |command: &BashView| AgentActivities {
            agents: Vec::new(),
            bash_executions: vec![(
                AgentInstanceId::new(&command.owner),
                command.execution.clone(),
            )],
        };
        let revision = state.runtime.render_revision();
        assert!(!project_activities(&mut state, activities(&command), &[]));
        assert_eq!(state.bash_views, [command.clone()]);
        assert_eq!(state.runtime.render_revision(), revision);
        assert!(!project_activities(&mut state, activities(&command), &[]));

        crate::interactive::overlays::open_tasks(&mut state);
        command.execution.status = BashStatus::Completed;
        assert!(project_activities(&mut state, activities(&command), &[]));
        assert!(!project_activities(&mut state, activities(&command), &[]));
        assert_eq!(state.editor.text(), "retained draft");
    }

    #[test]
    fn stale_bash_reads_do_not_update_a_different_detail_view() {
        let mut state = UiState::default();
        let old = command("old-command", BashMode::Background);
        let current = command("current-command", BashMode::Background);
        crate::interactive::overlays::open_bash_output(
            &mut state,
            BashDetails::new(current.clone(), "current output".into()),
        );
        let revision = state.runtime.render_revision();
        assert!(!project_bash_detail(&mut state, old, "stale output".into()));
        assert_eq!(state.runtime.render_revision(), revision);
        assert!(!project_bash_detail(
            &mut state,
            current.clone(),
            "current output".into()
        ));
        assert!(project_bash_detail(
            &mut state,
            current,
            "new output".into()
        ));
    }

    #[test]
    fn inline_selector_routes_selection_without_touching_drafts_or_child_view() {
        let mut state = UiState::default();
        state.editor.replace_text("retained draft");
        mount_selector(
            &mut state,
            ["first", "second"]
                .map(|id| command(id, BashMode::Foreground).execution)
                .into(),
        );
        assert!(state.active_overlay.is_none());
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Char('x')),
            InputOutcome::Consumed
        );
        state.runtime.dispatch_key(KeyInput::Down);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::BackgroundBash {
                owner: "master".into(),
                id: "second".into(),
                completion: BashCompletion::Passive,
            })
        );
        let theme = Theme::default();
        for width in 0..=100 {
            for height in 0..=12 {
                let lines = state
                    .bash_selector_lines(&RenderContext::new(
                        RenderArea {
                            width,
                            height: Some(height),
                        },
                        &theme,
                    ))
                    .unwrap();
                assert!(lines.len() <= height);
                assert!(
                    lines
                        .iter()
                        .all(|line| text::display_width(&line.text) <= usize::from(width))
                );
            }
        }
        let mut session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
        session.transcript.append_user_message("child transcript");
        let mut conversation =
            crate::interactive::components::conversation::ConversationView::child_from_session(
                &session,
                None,
                Default::default(),
            );
        let built = crate::interactive::render::build_ui_frame(
            &mut crate::interactive::render::RenderTarget::Subagent {
                conversation: &mut conversation,
                session: &session,
                compact_enabled: None,
                terminal: &mut state,
            },
            RenderArea {
                width: 100,
                height: Some(24),
            },
            &theme,
        );
        assert!(
            built
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains("child transcript"))
        );
        assert!(
            built
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains("Background Bash"))
        );
        assert!(
            !built
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains("retained draft"))
        );
        for key in [KeyInput::Esc, KeyInput::Ctrl('c')] {
            assert_eq!(
                state.runtime.dispatch_key(key),
                InputOutcome::Action(UiAction::CloseBashSelector)
            );
        }
        state.close_bash_selector();
        assert!(state.bash_selector.is_none());
        assert_eq!(state.editor.text(), "retained draft");
    }

    #[test]
    fn permission_prompts_preempt_without_replacing_the_inline_selector() {
        use crate::interactive::components::permission::{ConfirmState, InteractionPrompt};
        let mut state = UiState::default();
        mount_selector(
            &mut state,
            vec![command("first", BashMode::Foreground).execution],
        );
        let handle = state.bash_selector.unwrap();
        state.set_interaction(InteractionPrompt::Permission(ConfirmState {
            title: "Permission".into(),
            message: "Run command".into(),
            choice: phi_tui::Choice::new(["once", "always", "deny"]),
            help: "enter confirm".into(),
        }));
        state.activate_interaction();
        let theme = Theme::default();
        let lines = crate::interactive::components::status::render(
            &state,
            &RenderContext::width(100, &theme),
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.text.contains("Background Bash"))
        );
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::Permission(
                crate::interactive::components::input::PermissionChoice::AllowOnce
            ))
        );
        assert_eq!(
            state.bash_selector.map(|handle| handle.id()),
            Some(handle.id())
        );
        state.clear_interaction();
        state.runtime.focus_widget(handle);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::BackgroundBash {
                owner: "master".into(),
                id: "first".into(),
                completion: BashCompletion::Passive,
            })
        );
    }

    #[test]
    fn agent_rows_show_status_and_mode() {
        use phi_sdk::agent_manager::DelegationMode;

        for (mode, label) in [
            (Some(DelegationMode::Foreground), " · foreground"),
            (Some(DelegationMode::Background), " · background"),
            (None, ""),
        ] {
            for (status, text, marker, color) in [
                (
                    SubagentStatus::Running,
                    "running",
                    "[-]",
                    ThemeColor::Warning,
                ),
                (
                    SubagentStatus::Success,
                    "completed",
                    "[x]",
                    ThemeColor::Success,
                ),
                (SubagentStatus::Failed, "failed", "[!]", ThemeColor::Error),
                (
                    SubagentStatus::Cancelled,
                    "cancelled",
                    "[ ]",
                    ThemeColor::Dim,
                ),
                (
                    SubagentStatus::Interrupted,
                    "interrupted",
                    "[!]",
                    ThemeColor::Error,
                ),
            ] {
                let agent = SubagentView {
                    id: "child".into(),
                    name: "reviewer".into(),
                    alias: None,
                    mode,
                    status,
                };
                let panel = ActivityPanel::new(vec![agent], Vec::new());
                let row = panel.render_lines(100, 12).remove(0);
                assert_eq!(
                    row.text.trim_end(),
                    format!("> {marker} [agent] reviewer{label} · {text}")
                );
                assert!(
                    row.segments
                        .iter()
                        .any(|segment| { segment.text() == marker && segment.color() == color })
                );
                assert!(row.segments.iter().any(|segment| {
                    segment.text() == format!(" [agent] reviewer{label} · {text}")
                        && segment.color() == ThemeColor::Default
                }));
            }
        }
    }

    #[test]
    fn bash_rows_use_checklist_status_markers() {
        for (status, marker, color) in [
            (BashStatus::Running, "[-]", ThemeColor::Warning),
            (BashStatus::Completed, "[x]", ThemeColor::Success),
            (BashStatus::Failed, "[!]", ThemeColor::Error),
            (BashStatus::Stopped, "[ ]", ThemeColor::Dim),
        ] {
            let mut bash = command("status", BashMode::Background);
            bash.execution.status = status;
            let panel = ActivityPanel::new(Vec::new(), vec![bash]);
            let lines = panel.render_lines(80, 12);
            let row = lines
                .iter()
                .find(|line| line.text.contains("[bash]"))
                .unwrap();
            assert!(row.text.contains(&format!("{marker} [bash]")));
            assert!(
                row.segments
                    .iter()
                    .any(|segment| segment.text() == marker && segment.color() == color)
            );
        }
    }

    #[test]
    fn bash_detail_controls_follow_execution_state() {
        let theme = Theme::default();
        for mode in [BashMode::Foreground, BashMode::Background] {
            for status in [
                BashStatus::Running,
                BashStatus::Completed,
                BashStatus::Failed,
                BashStatus::Stopped,
            ] {
                let mut bash = command("controls", mode);
                bash.execution.status = status;
                let mut details = BashDetails::new(bash, String::new());
                let running = status == BashStatus::Running;
                let can_background = running && mode == BashMode::Foreground;
                for (key, completion) in [
                    ('b', BashCompletion::Passive),
                    ('B', BashCompletion::Resume),
                ] {
                    assert_eq!(
                        details.handle_key(KeyInput::Ctrl(key)),
                        if can_background {
                            UiAction::BackgroundBash {
                                owner: "master".into(),
                                id: "controls".into(),
                                completion,
                            }
                        } else {
                            UiAction::None
                        }
                    );
                }
                assert_eq!(
                    details.handle_key(KeyInput::Ctrl('d')),
                    if running {
                        UiAction::StopBash {
                            owner: "master".into(),
                            id: "controls".into(),
                        }
                    } else {
                        UiAction::None
                    }
                );
                let lines = details.render_lines(120, 12, &theme);
                assert_eq!(
                    lines.iter().any(|line| line.text.contains("ctrl+b")),
                    can_background
                );
                assert_eq!(
                    lines.iter().any(|line| line.text.contains("ctrl+d")),
                    running
                );
            }
        }
    }

    #[test]
    fn command_selection_survives_reordering() {
        let commands = vec![
            command("first", BashMode::Background),
            command("second", BashMode::Background),
        ];
        let mut panel = ActivityPanel::new(Vec::new(), commands.clone());
        panel.handle_key(KeyInput::Down);
        panel.sync(Vec::new(), vec![commands[1].clone(), commands[0].clone()]);
        assert_eq!(
            panel.handle_key(KeyInput::Enter),
            UiAction::OpenBashOutput {
                owner: "master".into(),
                id: "second".into()
            }
        );
    }

    #[test]
    fn mixed_activity_rows_route_type_specific_details_and_stop() {
        let agent = SubagentView {
            id: "child".into(),
            name: "reviewer".into(),
            alias: None,
            mode: None,
            status: SubagentStatus::Running,
        };
        let mut panel = ActivityPanel::new(
            vec![agent.clone()],
            vec![command("bash", BashMode::Background)],
        );
        assert_eq!(panel.handle_key(KeyInput::Ctrl('b')), UiAction::None);
        assert_eq!(
            panel.handle_key(KeyInput::Enter),
            UiAction::EnterSubagent("child".into())
        );
        assert_eq!(
            panel.handle_key(KeyInput::Ctrl('d')),
            UiAction::CancelSubagent("child".into())
        );
        panel.handle_key(KeyInput::Down);
        assert_eq!(
            panel.handle_key(KeyInput::Enter),
            UiAction::OpenBashOutput {
                owner: "master".into(),
                id: "bash".into()
            }
        );
        assert_eq!(
            panel.handle_key(KeyInput::Ctrl('d')),
            UiAction::StopBash {
                owner: "master".into(),
                id: "bash".into()
            }
        );
        let mut finished = command("bash", BashMode::Background);
        finished.execution.status = BashStatus::Completed;
        panel.sync(Vec::new(), vec![finished]);
        assert_eq!(panel.handle_key(KeyInput::Ctrl('b')), UiAction::None);
        assert_eq!(panel.handle_key(KeyInput::Ctrl('d')), UiAction::None);
        let mut finished_agent = agent;
        finished_agent.status = SubagentStatus::Success;
        panel.sync(vec![finished_agent], Vec::new());
        assert_eq!(panel.handle_key(KeyInput::Ctrl('d')), UiAction::None);
        panel.sync(Vec::new(), Vec::new());
        assert_eq!(panel.handle_key(KeyInput::Enter), UiAction::None);
        panel.sync(Vec::new(), vec![command("bash", BashMode::Background)]);
        let theme = Theme::default();
        let details = BashDetails::new(
            command("bash", BashMode::Background),
            "output 界\n".repeat(20),
        );
        for width in 0..=100 {
            for height in 0..=24 {
                for lines in [
                    panel.render_lines(width, height),
                    details.render_lines(width, height, &theme),
                ] {
                    assert!(lines.len() <= height);
                    assert!(
                        lines
                            .iter()
                            .all(|line| phi_tui::text::display_width(&line.text)
                                <= usize::from(width))
                    );
                }
            }
        }
    }

    #[test]
    fn activity_falls_back_to_known_outcome_without_live_progress() {
        let mut link = crate::session::SubagentChildLink {
            child_session_id: "ordinary".into(),
            child_agent_id: "ordinary".into(),
            child_working_dir: "/tmp".into(),
            definition: Some("probe".into()),
            alias: None,
            parent_tool_call_id: None,
            outcome: crate::session::SubagentOutcome::Interrupted,
            admission: phi_sdk::agents::SubagentAdmission::Accepted,
            mode: None,
        };
        let agents = project_agents(std::slice::from_ref(&link), &[]);
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].status, SubagentStatus::Interrupted);
        link.admission = SubagentAdmission::Pending;
        assert!(project_agents(&[link], &[]).is_empty());
    }

    #[tokio::test]
    async fn activities_respect_agent_execution_boundaries() {
        use std::sync::Arc;
        use std::time::Duration;

        use clap::Parser;
        use phi_sdk::lifecycle::SessionEndReason;
        use phi_sdk::workflow::{WorkflowLimits, WorkflowRequest};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const HTTP_OK: &str = "HTTP/1.1 200 OK";
        const BACKGROUND_COMMAND: &str = "sleep 60";
        const BACKGROUND_CHILD_PROMPT: &str = "ordinary-job";

        tokio::time::timeout(Duration::from_secs(30), async {
            let root = std::path::PathBuf::from("/tmp")
                .join(format!("phi-activity-scope-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join(".phi/agents")).unwrap();
            std::fs::write(root.join(".phi/agents/probe.md"), "---\nname: probe\ndescription: Probe\n---\nFollow the request.").unwrap();
            std::fs::write(root.join(".phi/settings.json"), r#"{"defaultProvider":"local","defaultModel":"test","defaultTools":["+Agent"],"permission":{"mode":"allow"},"extensions":["!*.lua"],"memory":{"enabled":false}}"#).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let models = root.join("models.json");
            std::fs::write(&models, serde_json::json!({"providers":{"local":{
                "api":"openai-completions", "baseUrl":format!("http://{}/v1", listener.local_addr().unwrap()),
                "models":{"test":{"contextWindow":128000}}
            }}}).to_string()).unwrap();
            let provider = tokio::spawn(async move {
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    let (mut connection, _) = listener.accept().await.unwrap();
                    connections.spawn(async move {
                        let mut bytes = Vec::new();
                        let request = loop {
                            let mut buffer = [0; 4096];
                            assert_ne!(connection.read(&mut buffer).await.unwrap(), 0);
                            bytes.extend_from_slice(&buffer);
                            if let Some(start) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                                let headers = String::from_utf8_lossy(&bytes[..start]).to_lowercase();
                                let length: usize = headers.lines().find_map(|line| line.strip_prefix("content-length: ")).unwrap().parse().unwrap();
                                if bytes.len() >= start + 4 + length {
                                    break serde_json::from_slice::<serde_json::Value>(&bytes[start + 4..start + 4 + length]).unwrap();
                                }
                            }
                        };
                        if request["messages"].as_array().unwrap().iter().any(|message| message["role"] == "tool") {
                            std::future::pending::<()>().await;
                        }
                        let mut tool_calls = vec![serde_json::json!({"index":0,"id":"background-bash","type":"function",
                            "function":{"name":"Bash","arguments":serde_json::json!({"command":BACKGROUND_COMMAND,"background":true}).to_string()}})];
                        if request.to_string().contains(BACKGROUND_CHILD_PROMPT) {
                            tool_calls.push(serde_json::json!({"index":1,"id":"foreground-bash","type":"function",
                                "function":{"name":"Bash","arguments":serde_json::json!({"command":BACKGROUND_COMMAND}).to_string()}}));
                        }
                        if request.to_string().contains("root-job") || request.to_string().contains("foreground-job") {
                            for (index, command, mode) in [
                                (1, "printf completed", BashMode::Foreground),
                                (2, "exit 7", BashMode::Foreground),
                                (3, "printf background-completed", BashMode::Background),
                                (4, "exit 8", BashMode::Background),
                            ] {
                                tool_calls.push(serde_json::json!({"index":index,"id":format!("terminal-bash-{index}"),"type":"function",
                                    "function":{"name":"Bash","arguments":serde_json::json!({"command":command,"background":mode == BashMode::Background}).to_string()}}));
                            }
                        }
                        let reply = serde_json::json!({"id":"completion","model":"test","choices":[{
                            "delta":{"tool_calls":tool_calls},
                            "finish_reason":"tool_calls"
                        }]});
                        let body = format!("data: {reply}\n\ndata: [DONE]\n\n");
                        connection.write_all(format!("{HTTP_OK}\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                    });
                }
            });
            let catalog = Arc::new(phi_sdk::models::ModelCatalog::load(phi_sdk::models::ModelCatalogOptions {
                store_path: root.join("catalog.json"), user_paths: vec![models], offline: true,
            }).unwrap());
            let permission = phi_sdk::permission::PermissionConfig::try_from_value(serde_json::json!({"mode":"allow"})).unwrap();
            let resources = crate::runtime::RuntimeResources::new_for(
                phi_sdk::PhiRuntimeServices::new().model_catalog(catalog.clone()).permission_policy(permission, Some(root.clone())),
                Arc::new(phi_sdk::extension::ExtensionRuntime::load_with_paths(Vec::new())), catalog.clone(),
                phi_sdk::sandbox::Sandbox::new(false, root.clone()).unwrap(), &root,
            );
            let runtime = crate::runtime::TestRuntime::new(crate::runtime::AgentRuntimeAssembler::new(resources));
            let cli = Arc::new(crate::cli::Cli::parse_from(["phi"]));
            let mut configuration = crate::config::Settings::default();
            configuration.default_provider = Some("local".into());
            configuration.default_model = Some("test".into());
            configuration.default_tools = Some(vec!["+Agent".into()]);
            configuration.permission = Some(serde_json::json!({"mode":"allow"}));
            configuration.memory = Some(phi_sdk::extension::memory::MemoryConfig { enabled: false, ..Default::default() });
            let policy = crate::runtime::preparation::tests::TestConfiguration::new(
                cli.clone(), configuration, crate::AgentBuildOptions::default(), Vec::new(), catalog.clone(),
            );
            policy.install(&runtime.preparation);
            runtime.preparation.enable_subagents(&runtime.sessions);
            let mut session = crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
            session.working_dir = root.to_string_lossy().into();
            let session_id = session.id.clone();
            let sessions = crate::runtime::session::SessionActivation::new(runtime.sessions.clone(), runtime.preparation.clone()).unwrap();
            let binding = sessions.start_session(session, true).await.unwrap();
            let attachment = AgentAttachment::new(&binding, runtime.sessions.session_access(binding.instance().id()), runtime.preparation.clone());
            let run = binding.launch_workflow(runtime.workflows.clone(), WorkflowRequest::parse(
                "export const meta = {name: 'activity-scope', description: 'worker Bash isolation'}; return await agent('workflow-job', {role: 'probe'});", None,
            ).await.unwrap(), None, WorkflowLimits::new(1, 1, 1, 4096, 4096).unwrap(), None).await.unwrap();
            let ordinary = binding.instance().spawn_subagent(phi_sdk::agent_manager::AgentSpawnRequest::new("probe", BACKGROUND_CHILD_PROMPT)).await.unwrap();
            let foreground = binding.instance().spawn_subagent(
                phi_sdk::agent_manager::AgentSpawnRequest::new("probe", "foreground-job")
                    .mode(phi_sdk::agent_manager::DelegationMode::Foreground),
            ).await.unwrap();
            attachment.submit(phi_sdk::turn::TurnPrompt {
                prompt: "root-job".into(), source: phi_sdk::lifecycle::UserPromptSubmitSource::Sdk,
                images: Vec::new(), injected_context: Vec::new(), tool_policy: Default::default(),
            }).await.unwrap();
            let command_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let worker = loop {
                let snapshot = run.snapshot();
                assert!(tokio::time::Instant::now() < command_deadline,
                    "Bash startup stalled: root {:?}, workflow {:?}, ordinary {:?}",
                    attachment.snapshot(), snapshot, runtime.manager.get(ordinary.instance_id()).map(|instance| instance.snapshot()));
                if let Some(worker) = snapshot.invocations().first().and_then(|item| item.worker())
                    && worker.registration().is_some()
                    && [attachment.id(), ordinary.instance_id(), foreground.instance_id(), worker.instance_id()].iter().all(|id| {
                        runtime.manager.get(id).is_ok_and(|instance| instance.snapshot().bash_executions.iter().any(|execution| {
                            execution.mode == BashMode::Background && execution.status == BashStatus::Running
                        }))
                    })
                    && runtime.manager.get(ordinary.instance_id()).unwrap().snapshot().bash_executions.len() == 2
                    && [attachment.id(), foreground.instance_id()].iter().all(|id| {
                        let executions = runtime.manager.get(id).unwrap().snapshot().bash_executions;
                        [BashMode::Foreground, BashMode::Background].iter().all(|mode| {
                            [BashStatus::Completed, BashStatus::Failed].iter().all(|status| executions.iter().any(|execution| execution.mode == *mode && execution.status == *status))
                        })
                    }) {
                    break worker.clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let mut state = UiState::default();
            let mut task_refresh = TaskRefresh::default();
            task_refresh.settle(&attachment, &mut state, TaskVisibility::Hidden).await;
            let mut agent_ids: Vec<_> = state.activity_agents.iter().map(|agent| agent.id.as_str()).collect();
            agent_ids.sort();
            let mut expected_agents = vec![ordinary.instance_id().as_str(), foreground.instance_id().as_str()];
            expected_agents.sort();
            assert_eq!(agent_ids, expected_agents);
            let mut owners: Vec<_> = state.bash_views.iter().map(|view| view.owner.clone()).collect();
            owners.sort();
            let mut expected: Vec<_> = [attachment.id(), foreground.instance_id()].into_iter()
                .flat_map(|id| std::iter::repeat_n(id.to_string(), 3)).collect();
            expected.sort();
            let mut observed_owners: Vec<_> = attachment.activities().await.unwrap().bash_executions.into_iter().map(|(owner, _)| owner.to_string()).collect();
            observed_owners.sort();
            let worker_commands = runtime.manager.get(worker.instance_id()).unwrap().snapshot().bash_executions;
            let child_attachment = attachment.child_attachment(ordinary.instance_id().as_str()).await.unwrap();
            let child_commands = child_attachment.activities().await.unwrap().bash_executions;
            let child_owned_commands = child_attachment.snapshot().bash_executions;
            let background_link = attachment.activities().await.unwrap().agents.into_iter()
                .find(|agent| agent.child_agent_id == ordinary.instance_id().as_str()).unwrap();
            let history = attachment.subagent_view(worker.instance_id().as_str()).await.unwrap();
            let history = serde_json::to_string(&history.session.transcript).unwrap();
            assert_eq!(state.activity_agents.iter().find(|agent| agent.id == ordinary.instance_id().as_str()).unwrap().status, SubagentStatus::Running);
            open_current_bash(&attachment, ordinary.instance_id().as_str(), BashCompletion::Passive, &mut state).await;
            let scoped_selector = state.active_overlay.is_none() && state.bash_selector.is_some();
            let scoped_handoff = state.runtime.dispatch_key(KeyInput::Enter);
            let foreground_command = child_owned_commands.iter().find(|execution| execution.mode == BashMode::Foreground).unwrap();
            background_bash(&attachment, ordinary.instance_id().as_str(), &foreground_command.id, BashCompletion::Passive, &mut state).await;
            let scoped_backgrounded = state.bash_selector.is_none()
                && child_attachment.activities().await.unwrap().bash_executions.iter().any(|(_, execution)|
                    execution.id == foreground_command.id && execution.mode == BashMode::Background);
            crate::interactive::overlays::close_active(&mut state);
            task_refresh.settle(&attachment, &mut state, TaskVisibility::Hidden).await;
            let mut without_ui_children: Vec<_> = state.bash_views.iter().map(|view| view.owner.clone()).collect();
            without_ui_children.sort();
            let master_command = attachment.snapshot().bash_executions.into_iter().find(|execution| execution.status == BashStatus::Running).unwrap();
            open_bash_output(&attachment, attachment.id().as_str(), &master_command.id, &mut state).await;
            attachment.stop_bash(&master_command.id).await.unwrap();
            let foreground_attachment = attachment.child_attachment(foreground.instance_id().as_str()).await.unwrap();
            let foreground_execution = foreground_attachment.snapshot().bash_executions.into_iter().find(|execution| execution.status == BashStatus::Running).unwrap();
            foreground_attachment.stop_bash(&foreground_execution.id).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while [attachment.clone(), foreground_attachment.clone()].iter().any(|owner| {
                    owner.snapshot().bash_executions.iter().any(|execution| execution.status == BashStatus::Running)
                }) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap();
            task_refresh.settle(&attachment, &mut state, TaskVisibility::Hidden).await;
            let ended_commands = attachment.activities().await.unwrap().bash_executions;
            let ended_views = state.bash_views.clone();
            let stopped_details = state.active_overlay.is_some_and(|handle| {
                matches!(state.runtime.widget(handle), Some(ActiveOverlay::BashDetails(panel))
                    if panel.command.execution.id == master_command.id && panel.command.execution.status == BashStatus::Stopped)
            });
            crate::interactive::overlays::close_active(&mut state);
            run.stop().await.unwrap();
            let outgoing = sessions.replace_with_new(binding.instance().id()).await.unwrap();
            let resumed = sessions.replace_with_saved(outgoing.attachment.id(), crate::runtime::SavedSessionLocator::Id(&session_id)).await.unwrap();
            let mut restored_state = UiState::default();
            let mut projection = crate::interactive::agent::SubagentProjection::default();
            projection.settle(&resumed.attachment, &mut restored_state).await.unwrap();
            task_refresh.settle(&resumed.attachment, &mut restored_state, TaskVisibility::Hidden).await;
            assert!(restored_state.activity_agents.is_empty());
            assert_eq!(resumed.attachment.subagent_view(ordinary.instance_id().as_str()).await.unwrap().session.id.as_str(), ordinary.instance_id().as_str());
            assert!(restored_state.bash_views.is_empty());
            assert!(resumed.attachment.activities().await.unwrap().bash_executions.is_empty());
            assert!(resumed.attachment.workflow_views(resumed.attachment.registration_id().unwrap().unwrap()).unwrap().is_empty());
            runtime.sessions.shutdown(SessionEndReason::Quit).await.unwrap();
            provider.abort();
            let _ = provider.await;
            assert!(runtime.manager.discover().unwrap().is_empty());
            std::fs::remove_dir_all(root).unwrap();
            assert_eq!(owners, expected);
            assert_eq!(observed_owners, expected);
            assert_eq!(without_ui_children, expected);
            assert_eq!(ended_commands.len(), expected.len());
            assert_eq!(ended_views.len(), expected.len());
            for owner in [attachment.id(), foreground.instance_id()] {
                for status in [BashStatus::Completed, BashStatus::Failed, BashStatus::Stopped] {
                    assert!(ended_views.iter().any(|command| command.owner == owner.as_str() && command.execution.mode == BashMode::Background && command.execution.status == status));
                }
            }
            assert!(stopped_details);
            assert_eq!(background_link.mode, Some(phi_sdk::agent_manager::DelegationMode::Background));
            assert_eq!(child_commands.len(), 1);
            assert_eq!(child_owned_commands.len(), 2);
            let (owner, execution) = &child_commands[0];
            assert_eq!(owner, ordinary.instance_id());
            assert_eq!(execution.mode, BashMode::Background);
            assert_eq!(execution.status, BashStatus::Running);
            assert!(scoped_selector);
            assert!(scoped_backgrounded);
            assert_eq!(scoped_handoff, phi_tui::InputOutcome::Action(UiAction::BackgroundBash {
                owner: ordinary.instance_id().to_string(), id: foreground_command.id.clone(), completion: BashCompletion::Passive,
            }));
            assert!(worker_commands.iter().any(|execution| execution.mode == BashMode::Background && execution.status == BashStatus::Running));
            assert!(history.contains(BACKGROUND_COMMAND));
        }).await.expect("activity Bash scope timed out");
    }

    fn list() -> TaskListView {
        TaskListView {
            list_id: "shared".into(),
            tasks: [
                TaskStatusView::Pending,
                TaskStatusView::InProgress,
                TaskStatusView::Completed,
            ]
            .into_iter()
            .enumerate()
            .map(|(index, status)| TaskItemView {
                id: (index + 1).to_string(),
                subject: "Review authentication 安全".into(),
                description: "Acceptance criteria\nInspect permissions and report findings.\n"
                    .repeat(20),
                active_form: Some("Reviewing authentication".into()),
                status,
                owner: (index != 0).then(|| AgentInstanceId::new("captured-instance")),
                blocked_by: if index == 0 { vec!["2".into()] } else { vec![] },
                unresolved: if index == 0 { vec!["2".into()] } else { vec![] },
                blocks: vec![],
                eligible: index == 1,
            })
            .collect(),
        }
    }

    fn checklist_owner() -> SubagentView {
        SubagentView {
            id: "captured-instance".into(),
            name: "reviewer".into(),
            alias: Some("security".into()),
            mode: None,
            status: SubagentStatus::Running,
        }
    }

    #[test]
    fn owner_refresh_only_repaints_visible_task_rows() {
        let mut state = UiState::default();
        state.activity_agents.push(checklist_owner());
        assert!(!refresh_task_snapshot(&mut state, None));

        refresh_task_snapshot(&mut state, Some(Ok(Some(list()))));
        toggle_tasks(&mut state);
        state.activity_agents[0].alias = Some("collapsed-owner".into());
        assert!(!refresh_task_snapshot(&mut state, None));
        toggle_tasks(&mut state);
        assert!(
            state
                .tasks
                .progress_lines(100)
                .iter()
                .any(|line| line.text.contains("collapsed-owner"))
        );

        state.activity_agents[0].alias = Some("expanded-owner".into());
        assert!(refresh_task_snapshot(&mut state, None));

        toggle_tasks(&mut state);
        crate::interactive::overlays::open_tasks(&mut state);
        state.activity_agents[0].alias = Some("checklist-owner".into());
        assert!(refresh_task_snapshot(&mut state, None));
        state.runtime.dispatch_key(KeyInput::Tab);
        state.activity_agents[0].alias = Some("activities-owner".into());
        assert!(!refresh_task_snapshot(&mut state, None));
    }

    #[test]
    fn markers_selection_and_geometry_are_independent() {
        let mut state = UiState::default();
        state.activity_agents.push(checklist_owner());
        refresh_task_snapshot(&mut state, Some(Ok(Some(list()))));
        let mut panel = TaskPanel {
            tasks: state.tasks.source.reader(),
            selection: ChecklistSelection::default(),
        };
        for (index, marker, color) in [
            (0, "[ ]", ThemeColor::Default),
            (1, "[-]", ThemeColor::Warning),
            (2, "[x]", ThemeColor::Success),
        ] {
            panel.selection.selected = index;
            let snapshot = panel.tasks.read();
            let row = snapshot.task_row(&snapshot.items()[index], TaskRowMode::Selected, 80);
            assert!(row.text.starts_with(&format!("> {marker} ")));
            let expected_suffix = if index == 0 {
                "安全   —"
            } else if index == 1 {
                "authentication   security"
            } else {
                "安全   security"
            };
            assert!(row.text.trim_end().ends_with(expected_suffix));
            assert_eq!(row.bg, Some(ThemeColor::SelectedBg));
            assert!(
                row.segments
                    .iter()
                    .any(|segment| segment.text() == marker && segment.color() == color)
            );
            assert!(
                row.segments
                    .iter()
                    .filter(|segment| segment.text() != marker)
                    .all(|segment| !matches!(
                        segment.color(),
                        ThemeColor::Warning | ThemeColor::Success | ThemeColor::Error
                    ))
            );
        }
        panel.selection.selected = 1;
        assert!(
            panel
                .render_lines(80, 24)
                .iter()
                .any(|line| line.bg == Some(ThemeColor::SelectedBg) && line.text.contains("> [-]"))
        );
        let progress = state.tasks.progress_lines(100);
        assert!(
            progress
                .iter()
                .all(|line| line.bg.is_none() && !line.text.starts_with('>'))
        );
        assert!(
            progress
                .iter()
                .any(|line| line.text.contains("Reviewing authentication"))
        );
        assert!(
            progress
                .iter()
                .any(|line| line.text.contains("blocked by #2"))
        );
        assert!(progress[1].text.contains("1/3 completed"));
        let active = &progress[2];
        assert!(active.text.starts_with("  [-] #2 "));
        assert!(
            active.segments.iter().any(|segment| {
                segment.text() == "[-]" && segment.color() == ThemeColor::Warning
            })
        );
        assert!(
            active
                .segments
                .iter()
                .filter(|segment| { segment.text() != "[-]" && !segment.text().trim().is_empty() })
                .all(|segment| segment.color() == ThemeColor::Dim)
        );
        let unowned = &progress[3];
        assert!(unowned.text.starts_with("  [ ] #1 "));
        assert!(unowned.text.trim_end().ends_with("安全   —"));

        let mut view = list();
        for task in &mut view.tasks {
            task.status = TaskStatusView::Completed;
            task.unresolved.clear();
        }
        refresh_task_snapshot(&mut state, Some(Ok(Some(view))));
        let lines = state.tasks.progress_lines(100);
        assert!(lines[1].text.contains("3/3 completed"));
        assert_eq!(lines.len(), 2 + 3);
        for (line, id) in lines[2..].iter().zip([3, 2, 1]) {
            assert!(line.text.starts_with(&format!("  [x] #{id} ")));
        }
    }

    #[test]
    fn progress_reverses_tasks_within_each_status() {
        let mut state = UiState::default();
        let mut view = list();
        let mut extra = view.tasks.clone();
        for (index, task) in extra.iter_mut().enumerate() {
            task.id = (index + 4).to_string();
        }
        view.tasks.extend(extra);
        for task in &mut view.tasks {
            task.unresolved.clear();
        }
        refresh_task_snapshot(&mut state, Some(Ok(Some(view))));

        let lines = state.tasks.progress_lines(100);
        assert!(lines[1].text.contains("2/6 completed · 2 in progress"));
        let expected = ["[-] #5 ", "[-] #2 ", "[ ] #4 ", "[ ] #1 ", "[x] #6 "];
        assert_eq!(lines[2..].len(), expected.len());
        for (line, prefix) in lines[2..].iter().zip(expected) {
            assert!(line.text.trim_start().starts_with(prefix));
        }

        toggle_tasks(&mut state);
        let collapsed = state.tasks.progress_lines(100);
        assert_eq!(collapsed.len(), 2);
        assert_eq!(collapsed[1].text, lines[1].text);
    }

    #[test]
    fn tabs_render_only_the_selected_panel() {
        let mut state = UiState::default();
        refresh_task_snapshot(&mut state, Some(Ok(Some(list()))));
        let mut overlay = TasksOverlay::new(&mut state);
        let lines = overlay.render_lines(80, 24);
        assert!(lines[1].text.contains("[checklist]"));
        assert!(lines.iter().any(|line| line.text.contains("in progress")));
        assert!(
            !lines
                .iter()
                .any(|line| line.text.contains("No agents or commands."))
        );
        overlay.handle_key(KeyInput::Tab);
        let lines = overlay.render_lines(80, 24);
        assert!(lines[1].text.contains("[agents & commands]"));
        assert!(
            !lines
                .iter()
                .any(|line| line.text.contains("No agents or commands."))
        );
        assert!(!lines.iter().any(|line| line.text.contains("in progress")));
        overlay.handle_key(KeyInput::Tab);
        let lines = overlay.render_lines(80, 24);
        assert!(lines[1].text.contains("[checklist]"));
        assert!(!lines[1].text.contains("workflow"));
        overlay.handle_key(KeyInput::Tab);
        overlay.handle_key(KeyInput::Right);
        assert!(overlay.render_lines(80, 24)[1].text.contains("[checklist]"));
        overlay.handle_key(KeyInput::Left);
        assert!(
            overlay.render_lines(80, 24)[1]
                .text
                .contains("[agents & commands]")
        );
        overlay.handle_key(KeyInput::Right);
        for key in [KeyInput::Tab, KeyInput::Tab] {
            overlay.handle_key(key);
            let lines = overlay.render_lines(80, 24);
            assert!(lines[0].text.starts_with('╭'));
            assert!(lines[2].text.contains("switch tab"));
            assert_eq!(
                lines
                    .iter()
                    .filter(|line| line.text.contains("switch tab"))
                    .count(),
                1
            );
            assert!(lines[3].text.starts_with('├'));
            assert!(lines.last().unwrap().text.starts_with('╰'));
            for index in [0, 2, 3, lines.len() - 1] {
                assert_eq!(lines[index].fg, ThemeColor::Dim);
            }
            assert_eq!(
                lines.iter().filter(|line| line.text.contains('╭')).count(),
                1
            );
            assert_eq!(
                lines.iter().filter(|line| line.text.contains('╰')).count(),
                1
            );
            assert!(
                lines
                    .iter()
                    .all(|line| text::display_width(&line.text) == 80)
            );
        }
        for width in 0..=100 {
            for height in 0..=28 {
                let lines = overlay.render_lines(width, height);
                assert!(lines.len() <= height);
                assert!(
                    lines
                        .iter()
                        .all(|line| text::display_width(&line.text) <= usize::from(width))
                );
            }
        }
    }

    #[test]
    fn command_rows_include_background_completion_policy() {
        use phi_sdk::agent_instance::BashCompletion;

        for mode in [BashMode::Foreground, BashMode::Background] {
            for completion in [BashCompletion::Passive, BashCompletion::Resume] {
                let mut command = command("test", mode);
                command.execution.command = "cargo test".into();
                command.execution.completion = completion;
                let panel = ActivityPanel::new(Vec::new(), vec![command]);
                let lines = panel.render_lines(120, 1);
                let expected = match (mode, completion) {
                    (BashMode::Foreground, _) => "foreground",
                    (BashMode::Background, BashCompletion::Passive) => "background-passive",
                    (BashMode::Background, BashCompletion::Resume) => "background-resume",
                };
                assert_eq!(lines.len(), 1);
                assert!(
                    lines[0]
                        .text
                        .contains(&format!("cargo test · {expected} · master · running"))
                );
                assert!(lines[0].text.contains("[-]"));
            }
        }
    }

    #[test]
    fn managed_commands_preserve_selection_and_hints() {
        let mut state = UiState::default();
        refresh_task_snapshot(&mut state, Some(Ok(Some(list()))));
        state.bash_views = ["first", "second"]
            .into_iter()
            .map(|id| command(id, BashMode::Background))
            .collect();
        let selection = ActivitySelection::Bash {
            owner: "master".into(),
            id: "second".into(),
        };
        crate::interactive::overlays::open_tasks(&mut state);
        state.runtime.dispatch_key(KeyInput::Tab);
        state.runtime.dispatch_key(KeyInput::Down);
        let handle = state.active_overlay.unwrap();
        let theme = Theme::default();
        let context = RenderContext::width(120, &theme);
        let lines = state.runtime.widget(handle).unwrap().render(&context);
        assert!(lines[1].text.contains("[agents & commands]"));
        assert!(lines[2].text.contains(
            "tab / ← → switch tab · ↑↓ select · enter details · ctrl+d stop · escape close"
        ));
        assert!(lines.iter().any(|line| line.text.contains("background")));
        state.bash_views[1].execution.status = BashStatus::Completed;
        super::sync_activities(&mut state);
        assert_eq!(
            state.active_overlay.map(|handle| handle.id()),
            Some(handle.id())
        );
        let ActiveOverlay::Tasks(panel) = state.runtime.widget(handle).unwrap() else {
            panic!("expected tasks overlay");
        };
        assert!(panel.activities.selection() == Some(selection));
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Ctrl('b')),
            InputOutcome::Action(UiAction::None)
        );
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Up),
            InputOutcome::Action(UiAction::None)
        );
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Ctrl('d')),
            InputOutcome::Action(UiAction::StopBash {
                owner: "master".into(),
                id: "first".into(),
            })
        );
    }

    #[test]
    fn reopen_preserves_selection() {
        let mut state = UiState::default();
        state.bash_views = ["first", "second"]
            .map(|id| command(id, BashMode::Background))
            .into();
        crate::interactive::overlays::open_tasks(&mut state);
        state.runtime.dispatch_key(KeyInput::Down);
        crate::interactive::overlays::open_tasks(&mut state);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::OpenBashOutput {
                owner: "master".into(),
                id: "second".into(),
            })
        );
    }

    #[test]
    fn both_tabs_handle_dismissal() {
        let mut state = UiState::default();
        refresh_task_snapshot(&mut state, Some(Ok(Some(list()))));
        let mut overlay = TasksOverlay::new(&mut state);
        for _ in 0..2 {
            for key in [KeyInput::Esc, KeyInput::Ctrl('c'), KeyInput::Ctrl('t')] {
                assert_eq!(overlay.handle_key(key), UiAction::CloseActiveOverlay);
            }
            overlay.handle_key(KeyInput::Tab);
        }
    }

    #[test]
    fn mounted_panel_geometry_respects_terminal_size() {
        for tasks in [None, Some(list())] {
            let mut state = UiState::default();
            refresh_task_snapshot(&mut state, Some(Ok(tasks)));
            crate::interactive::overlays::open_tasks(&mut state);
            for _ in 0..2 {
                for width in [40, 80, 160, 240] {
                    for height in [10, 24, 60, 120] {
                        let composed = state.runtime.compose(
                            phi_tui::RenderArea {
                                width,
                                height: Some(height),
                            },
                            &phi_tui::Frame::default(),
                            &Theme::default(),
                        );
                        let lines = &composed.overlays[0].lines;
                        assert!(lines.len() >= height * OVERLAY_MIN_HEIGHT_PERCENT / 100);
                        assert!(
                            lines.len() <= height * usize::from(OVERLAY_MAX_HEIGHT_PERCENT) / 100
                        );
                        assert!(lines.last().unwrap().text.starts_with('╰'));
                        assert!(lines.iter().all(|line| {
                            text::display_width(&line.text)
                                <= usize::from(width.min(PANEL_MAX_WIDTH))
                        }));
                    }
                }
                state.runtime.dispatch_key(KeyInput::Tab);
            }
        }
    }

    #[test]
    fn overlay_refresh_and_navigation_preserve_identity_and_draft() {
        let mut state = UiState::default();
        state.editor.replace_text("retained editor draft");
        refresh_task_snapshot(&mut state, Some(Ok(Some(list()))));
        crate::interactive::overlays::open_tasks(&mut state);
        assert!(matches!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::None)
        ));
        let theme = Theme::default();
        let handle = state.active_overlay.unwrap();
        assert!(
            state
                .runtime
                .widget(handle)
                .unwrap()
                .render(&RenderContext::width(80, &theme))
                .iter()
                .any(|line| line.text.contains("no assigned agent"))
        );
        state.runtime.dispatch_key(KeyInput::Down);
        assert!(
            matches!(state.runtime.dispatch_key(KeyInput::Enter), InputOutcome::Action(UiAction::OpenTaskOwner(id)) if id == "captured-instance")
        );
        assert!(matches!(
            state.runtime.dispatch_key(KeyInput::CtrlDown),
            InputOutcome::Action(UiAction::None)
        ));
        toggle_tasks(&mut state);
        let mut updated = list();
        updated.tasks.remove(0);
        state.activity_agents.push(checklist_owner());
        assert!(refresh_task_snapshot(
            &mut state,
            Some(Ok(Some(updated.clone())))
        ));
        let lines = state
            .runtime
            .widget(handle)
            .unwrap()
            .render(&RenderContext::width(100, &theme));
        assert!(lines.iter().any(|line| line.text.contains("1/2 completed")));
        assert!(lines.iter().any(|line| line.text.contains("security")));
        state.activity_agents[0].alias = Some("review-team".into());
        assert!(refresh_task_snapshot(&mut state, None));
        let theme_context = RenderContext::width(100, &theme);
        assert!(
            state
                .runtime
                .widget(handle)
                .unwrap()
                .render(&theme_context)
                .iter()
                .any(|line| line.text.contains("review-team"))
        );
        toggle_tasks(&mut state);
        assert!(
            state
                .tasks
                .progress_lines(100)
                .iter()
                .any(|line| line.text.contains("review-team"))
        );
        toggle_tasks(&mut state);
        AgentDetailOpener::report_failure(
            AgentOpenSource::Checklist,
            Err(anyhow::anyhow!("History access denied")),
            &mut state,
        );
        crate::interactive::overlays::close_active(&mut state);
        updated.tasks.reverse();
        assert!(refresh_task_snapshot(
            &mut state,
            Some(Ok(Some(updated.clone())))
        ));
        crate::interactive::overlays::open_tasks(&mut state);
        assert_eq!(state.tasks.progress_lines(100).len(), 2);
        let ActiveOverlay::Tasks(panel) =
            state.runtime.widget(state.active_overlay.unwrap()).unwrap()
        else {
            panic!("expected tasks overlay");
        };
        let checklist = &panel.checklist;
        assert_eq!(
            checklist.tasks.read().items()[checklist.selection.selected].id,
            "2"
        );
        assert_eq!(checklist.selection.detail_offset, 1);
        assert!(
            checklist
                .selection
                .notice
                .as_deref()
                .unwrap()
                .contains("History access denied")
        );
        assert_eq!(state.editor.text(), "retained editor draft");
        assert!(!refresh_task_snapshot(&mut state, Some(Ok(Some(updated)))));
    }
}
