use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use phi_tui::{RenderContext, SelectItem, SelectMenu, SelectMenuState, StyledLine, Widget};

use crate::runtime::attachment::{AgentAttachment, AgentCatalog};

#[derive(Default)]
pub(in crate::interactive) struct AgentMentions {
    catalog: AgentCatalog,
    registration: Option<(String, Option<phi_sdk::agent_manager::AgentRegistrationId>)>,
    events: Option<tokio::sync::broadcast::Receiver<crate::runtime::attachment::AgentEvent>>,
    pending: Option<
        tokio::task::JoinHandle<Result<AgentCatalog, phi_sdk::agent_instance::AgentInstanceError>>,
    >,
}

impl Drop for AgentMentions {
    fn drop(&mut self) {
        if let Some(task) = self.pending.take() {
            task.abort();
        }
    }
}

impl AgentMentions {
    pub(in crate::interactive) async fn refresh(
        &mut self,
        attachment: &AgentAttachment,
    ) -> anyhow::Result<&AgentCatalog> {
        let registration = (attachment.id().to_string(), attachment.registration_id()?);
        if self.registration.as_ref() != Some(&registration) {
            if let Some(task) = self.pending.take() {
                task.abort();
            }
            self.registration = Some(registration);
            self.catalog = AgentCatalog::default();
            self.events = None;
        }
        let mut refresh = self.events.is_none();
        let events = self.events.get_or_insert_with(|| attachment.subscribe());
        loop {
            use crate::runtime::attachment::AgentEvent;
            use tokio::sync::broadcast::error::TryRecvError;
            match events.try_recv() {
                Ok(
                    AgentEvent::RuntimeReplaced | AgentEvent::PumpFailed | AgentEvent::Lagged(_),
                )
                | Err(TryRecvError::Lagged(_)) => refresh = true,
                Ok(_) => {}
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        if refresh {
            if let Some(task) = self.pending.take() {
                task.abort();
            }
            let attachment = attachment.clone();
            self.pending = Some(tokio::spawn(
                async move { attachment.supported_agents().await },
            ));
        } else if self.pending.as_ref().is_some_and(|task| task.is_finished()) {
            self.catalog = self.pending.take().unwrap().await??;
        }
        Ok(&self.catalog)
    }
}

const MAX_MENTIONS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MentionKind {
    File,
    Agent,
}

#[derive(Debug, Clone)]
pub(crate) struct SelectedMention {
    pub kind: MentionKind,
    pub value: String,
}

#[derive(Debug, Clone)]
pub(crate) struct MentionState {
    pub menu: SelectMenuState,
    directory: Option<PathBuf>,
    files: Vec<String>,
    items: Vec<SelectItem>,
    selected: Vec<SelectedMention>,
    mode_hint: Option<String>,
    path_prefix: Option<String>,
}

impl Default for MentionState {
    fn default() -> Self {
        Self {
            menu: SelectMenuState::closed(),
            directory: None,
            files: Vec::new(),
            items: Vec::new(),
            selected: Vec::new(),
            mode_hint: None,
            path_prefix: None,
        }
    }
}

impl MentionState {
    pub(in crate::interactive) fn for_directory(directory: &Path) -> Self {
        Self {
            directory: directory.is_absolute().then(|| directory.to_path_buf()),
            ..Self::default()
        }
    }

    pub(super) fn render_menu(&self, context: &RenderContext<'_>) -> Vec<StyledLine> {
        SelectMenu {
            title: None,
            items: self.items.clone(),
            selected: self.menu.selected,
            max_visible: 5,
        }
        .render(context)
    }

    pub fn refresh(&mut self, input: &str, agents: &AgentCatalog) {
        self.path_prefix = None;
        let Some(query) = mention_query(input) else {
            self.close();
            return;
        };
        if self.files.is_empty()
            && let Some(directory) = &self.directory
        {
            self.files = discover_files_at(directory);
        }

        let mut selected = Vec::new();
        let mut items = Vec::new();
        let agent_matches = match_agents(agents, query.text);
        for agent in agent_matches {
            selected.push(SelectedMention {
                kind: MentionKind::Agent,
                value: agent.name.clone(),
            });
            items.push(SelectItem::with_label(
                format!("agent:{}", agent.name),
                agent.name.clone(),
                format!("[agent] {}", agent.description),
            ));
        }

        for path in match_files(
            &self.files,
            query.text,
            MAX_MENTIONS.saturating_sub(items.len()),
        ) {
            selected.push(SelectedMention {
                kind: MentionKind::File,
                value: path.clone(),
            });
            let label = file_name(&path).to_string();
            items.push(SelectItem::with_label(format!("file:{path}"), label, path));
        }

        self.selected = selected;
        self.set_items(items);
    }

    pub(super) fn open_paths(&mut self, editor: &phi_tui::EditorState) -> usize {
        let Some(token) = path_token(editor) else {
            return 0;
        };
        let items = path_items(token);
        let count = items.len();
        if count != 0 {
            self.close();
            self.path_prefix = Some(token.to_owned());
            self.set_items(items);
        }
        count
    }

    pub(super) fn is_path_menu(&self) -> bool {
        self.path_prefix.is_some()
    }

    pub(super) fn apply_path(&mut self, editor: &mut phi_tui::EditorState) {
        let cursor = editor.cursor();
        if let Some(prefix) = self.path_prefix.as_deref()
            && path_token(editor) == Some(prefix)
            && let Some(item) = self.menu.selected_item(&self.items)
        {
            editor.replace_range(cursor - prefix.len()..cursor, &item.value);
        }
        self.close();
    }

    fn set_items(&mut self, items: Vec<SelectItem>) {
        self.items = items;
        if self.items.is_empty() {
            self.menu.close();
        } else {
            self.menu.open();
            self.menu.clamp(self.items.len());
        }
    }

    pub(crate) fn suggest_mode(&mut self, input: &str) {
        self.mode_hint = Some(input.to_string());
    }

    pub(super) fn has_mode_hint(&self, input: &str) -> bool {
        self.mode_hint.as_deref() == Some(input)
    }

    pub fn close(&mut self) {
        self.mode_hint = None;
        self.path_prefix = None;
        self.menu.close();
        self.items.clear();
        self.selected.clear();
    }

    pub fn is_open(&self) -> bool {
        self.menu.open && !self.items.is_empty()
    }

    pub fn items(&self) -> &[SelectItem] {
        &self.items
    }

    pub fn selected(&self) -> Option<&SelectedMention> {
        self.selected.get(self.menu.selected)
    }
}

pub(crate) fn complete_mention(input: &mut String, selected: &SelectedMention) {
    let Some(range) = mention_range(input) else {
        return;
    };
    let prefix = match selected.kind {
        MentionKind::File | MentionKind::Agent => "@",
    };
    input.replace_range(range.start.., &format!("{prefix}{} ", selected.value));
}

pub(crate) fn file_mention_context(input: &str, agents: &AgentCatalog) -> Option<String> {
    let paths = mentioned_paths(input, agents);
    if paths.is_empty() {
        return None;
    }

    Some(format_references(&paths))
}

fn format_references(paths: &[String]) -> String {
    let references = paths
        .iter()
        .map(|path| format!("<file path=\"{path}\" />"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "The user referenced these files. Read them with the read tool if needed:\n<file-references>\n{references}\n</file-references>"
    )
}

#[derive(Debug, Clone, Copy)]
struct MentionQuery<'a> {
    text: &'a str,
}

#[derive(Debug, Clone, Copy)]
struct MentionRange<'a> {
    start: usize,
    query: MentionQuery<'a>,
}

fn mention_query(input: &str) -> Option<MentionQuery<'_>> {
    mention_range(input).map(|range| range.query)
}

fn mention_range(input: &str) -> Option<MentionRange<'_>> {
    let start = input
        .char_indices()
        .rev()
        .find_map(|(index, c)| c.is_whitespace().then_some(index + c.len_utf8()))
        .unwrap_or(0);
    let token = &input[start..];
    let rest = token.strip_prefix('@')?;
    if rest.starts_with('@') {
        return None;
    }
    Some(MentionRange {
        start,
        query: MentionQuery { text: rest },
    })
}

fn match_agents<'a>(
    agents: &'a AgentCatalog,
    query: &str,
) -> Vec<&'a crate::resources::AgentDefinitionView> {
    let query = query.to_lowercase();
    agents
        .all()
        .iter()
        .filter(|agent| {
            let name = agent.name.to_lowercase();
            query.is_empty()
                || name.contains(&query)
                || crate::interactive::completion::fuzzy_match(&name, &query).is_some()
        })
        .take(MAX_MENTIONS)
        .collect()
}

fn path_token(editor: &phi_tui::EditorState) -> Option<&str> {
    let (before, after) = editor.text().split_at(editor.cursor());
    if after.starts_with(|ch: char| !ch.is_whitespace()) {
        return None;
    }
    before
        .rsplit(char::is_whitespace)
        .next()
        .filter(|token| !token.is_empty())
}

fn path_items(token: &str) -> Vec<SelectItem> {
    if !token.starts_with('/') && !token.starts_with("~/") {
        return Vec::new();
    }
    let Some((parent, query)) = token.rsplit_once('/') else {
        return Vec::new();
    };
    let parent = format!("{parent}/");
    let directory = phi_sdk::workspace::expand_home_path(&parent);
    if !directory.is_absolute() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let query = query.to_lowercase();
    let mut items: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let mut name = entry.file_name().into_string().ok()?;
            if !name.to_lowercase().starts_with(&query)
                || (name.starts_with('.') && !query.starts_with('.'))
                || name.contains(char::is_control)
                || is_ignored_path(&name)
            {
                return None;
            }
            if entry.path().is_dir() {
                name.push('/');
            }
            let path = format!("{parent}{name}");
            Some(SelectItem::with_label(path.clone(), name, path))
        })
        .collect();
    items.sort_unstable_by(|a, b| a.value.cmp(&b.value));
    items.truncate(MAX_MENTIONS);
    items
}

fn discover_files_at(root: &Path) -> Vec<String> {
    WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        .require_git(false)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter_map(|entry| relative_path(root, entry.path()))
        .filter(|path| !is_ignored_path(path))
        .collect()
}

fn relative_path(root: &Path, path: &Path) -> Option<String> {
    let path = path.strip_prefix(root).ok()?;
    Some(path.to_string_lossy().trim_start_matches('/').to_string())
}

fn match_files(files: &[String], query: &str, limit: usize) -> Vec<String> {
    let mut matches = files
        .iter()
        .filter_map(|path| {
            crate::interactive::completion::completion_match_key(path, query)
                .map(|(gaps, length)| (gaps, length, path.clone()))
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|(gaps, len, _)| (*gaps, *len));
    matches
        .into_iter()
        .take(limit)
        .map(|(_, _, path)| path)
        .collect()
}

fn file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

fn mentioned_paths(input: &str, agents: &AgentCatalog) -> Vec<String> {
    input
        .split_whitespace()
        .filter_map(|token| token.strip_prefix('@'))
        .filter(|token| !token.starts_with('@'))
        .filter(|path| !path.is_empty() && agents.get(path).is_none() && !is_ignored_path(path))
        .map(ToString::to_string)
        .collect()
}

fn is_ignored_path(path: &str) -> bool {
    path.split('/').any(|part| part == ".git") || is_env_path(path)
}

fn is_env_path(path: &str) -> bool {
    Path::new(path).components().any(|component| {
        matches!(component, std::path::Component::Normal(name)
            if name.to_str().is_some_and(|name| name == ".env" || name.starts_with(".env.")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_is_scoped_to_the_selected_directory() {
        let directory = std::env::temp_dir().join(format!("phi-mentions-{}", uuid::Uuid::new_v4()));
        let first = directory.join("first");
        let second = directory.join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("first.txt"), "first").unwrap();
        std::fs::write(second.join("second.txt"), "second").unwrap();
        let agents = AgentCatalog::default();
        let mut state = MentionState::for_directory(&first);
        state.refresh("@", &agents);
        assert_eq!(state.selected().unwrap().value, "first.txt");
        state = MentionState::for_directory(&second);
        state.refresh("@", &agents);
        assert_eq!(state.selected().unwrap().value, "second.txt");
        state = MentionState::default();
        state.refresh("@", &agents);
        assert!(state.items().is_empty());
        state = MentionState::for_directory(Path::new("."));
        state.refresh("@", &agents);
        assert!(state.items().is_empty());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn mentions_complete_single_at_and_reject_double_at() {
        assert_eq!(mention_query("@probe").unwrap().text, "probe");
        assert!(mention_query("@@probe").is_none());
        let mut input = "@pro".to_string();
        complete_mention(
            &mut input,
            &SelectedMention {
                kind: MentionKind::Agent,
                value: "probe".into(),
            },
        );
        assert_eq!(input, "@probe ");
    }
}
