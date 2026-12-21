use std::borrow::Cow;
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use tokio::sync::oneshot;

use phi_tui::{
    EditorState, RenderContext, SelectItem, SelectMenu, SelectMenuState, StyledLine, Widget,
};

use super::completion::preferred_highlight;
use crate::runtime::attachment::{AgentAttachment, AgentCatalog};
use crate::security::FileProtection;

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

#[derive(Debug)]
pub(crate) struct MentionState {
    pub menu: SelectMenuState,
    directory: Option<PathBuf>,
    paths: Option<Vec<String>>,
    scan: Option<oneshot::Receiver<Vec<String>>>,
    refresh_after_scan: bool,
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
            paths: None,
            scan: None,
            refresh_after_scan: false,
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

    pub(super) fn file_context(&self, input: &str, agents: &AgentCatalog) -> Option<String> {
        let policy = FileProtection::current();
        let references = reference_tokens(input)
            .filter_map(|token| {
                let rest = token.strip_prefix('@')?;
                let path = if let Some(quoted) = rest.strip_prefix('"') {
                    unescape_path(&quoted[..closing_quote(quoted)?])
                } else {
                    if rest.starts_with('@') || agents.get(rest).is_some() {
                        return None;
                    }
                    Cow::Borrowed(rest)
                };
                if path.is_empty() || path.contains(char::is_control) {
                    return None;
                }
                let expanded = phi_sdk::workspace::expand_home_path(path.as_ref());
                let allowed = if expanded.is_absolute() {
                    policy.allows_reference(&expanded)
                } else if let Some(directory) = &self.directory {
                    policy.allows_reference(&directory.join(expanded))
                } else {
                    !policy.is_protected(&expanded)
                };
                allowed.then(|| {
                    let attribute = path
                        .replace('&', "&amp;")
                        .replace('"', "&quot;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;");
                    format!("<file path=\"{attribute}\" />")
                })
            })
            .collect::<Vec<_>>();
        if references.is_empty() {
            return None;
        }
        let references = references.join("\n");
        Some(format!(
            "The user referenced these files. Read them with the read tool if needed:\n<file-references>\n{references}\n</file-references>"
        ))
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

    pub fn refresh(&mut self, before_cursor: &str, agents: &AgentCatalog) {
        self.path_prefix = None;
        let Some(range) = mention_range(before_cursor) else {
            self.close();
            return;
        };
        if self.paths.is_none()
            && let Some(directory) = &self.directory
        {
            self.refresh_after_scan = true;
            if self.scan.is_none() {
                let directory = directory.clone();
                let (sender, receiver) = oneshot::channel();
                self.scan = Some(receiver);
                tokio::task::spawn_blocking(move || {
                    let paths = discover_paths_at(&directory, &sender);
                    let _ = sender.send(paths);
                });
            }
        }

        let mut selected = Vec::new();
        let mut items = Vec::new();
        let agent_matches = if range.quoted {
            Vec::new()
        } else {
            match_agents(agents, &range.query)
        };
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

        for path in match_paths(
            self.paths.as_deref().unwrap_or_default(),
            &range.query,
            MAX_MENTIONS.saturating_sub(items.len()),
        ) {
            selected.push(SelectedMention {
                kind: MentionKind::File,
                value: path.clone(),
            });
            let name = file_name(&path);
            let label = if path.ends_with('/') {
                format!("{name}/")
            } else {
                name.to_string()
            };
            items.push(SelectItem::with_label(format!("file:{path}"), label, path));
        }

        let highlight = preferred_highlight(
            selected.iter().map(|mention| mention.value.as_str()),
            &range.query,
        );
        self.selected = selected;
        self.set_items(items, highlight);
    }

    pub(in crate::interactive) fn poll_paths(
        &mut self,
        before_cursor: &str,
        agents: &AgentCatalog,
    ) -> bool {
        let Some(receiver) = &mut self.scan else {
            return false;
        };
        let paths = match receiver.try_recv() {
            Ok(paths) => paths,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => Vec::new(),
        };
        self.scan = None;
        self.paths = Some(paths);
        if !std::mem::take(&mut self.refresh_after_scan) {
            return false;
        }
        self.refresh(before_cursor, agents);
        self.is_open()
    }

    pub(super) fn awaiting_paths(&self) -> bool {
        self.refresh_after_scan
    }

    pub(super) fn open_paths(&mut self, editor: &phi_tui::EditorState) -> usize {
        let Some((token, kind)) = path_token(editor) else {
            return 0;
        };
        let items = path_items(token, kind);
        let count = items.len();
        if count != 0 {
            let highlight =
                preferred_highlight(items.iter().map(|item| item.value.as_str()), token);
            self.close();
            self.path_prefix = Some(token.to_owned());
            self.set_items(items, highlight);
        }
        count
    }

    pub(super) fn is_path_menu(&self) -> bool {
        self.path_prefix.is_some()
    }

    pub(super) fn apply_path(&mut self, editor: &mut phi_tui::EditorState) {
        let cursor = editor.cursor();
        if let Some(prefix) = self.path_prefix.as_deref()
            && path_token(editor).is_some_and(|(token, _)| token == prefix)
            && let Some(item) = self.menu.selected_item(&self.items)
        {
            editor.replace_range(cursor - prefix.len()..cursor, &item.value);
        }
        self.close();
    }

    fn set_items(&mut self, items: Vec<SelectItem>, highlight: usize) {
        self.items = items;
        if self.items.is_empty() {
            self.menu.close();
        } else {
            self.menu.open();
            self.menu.selected = highlight;
        }
    }

    pub(crate) fn suggest_mode(&mut self, input: &str) {
        self.mode_hint = Some(input.to_string());
    }

    pub(super) fn has_mode_hint(&self, input: &str) -> bool {
        self.mode_hint.as_deref() == Some(input)
    }

    pub fn close(&mut self) {
        self.refresh_after_scan = false;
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

impl SelectedMention {
    pub(super) fn is_directory(&self) -> bool {
        self.kind == MentionKind::File && self.value.ends_with('/')
    }
}

pub(crate) fn complete_mention(editor: &mut EditorState, selected: &SelectedMention) {
    let cursor = editor.cursor();
    let (before, after) = editor.text().split_at(cursor);
    let Some(range) = mention_range(before) else {
        return;
    };
    let quoted = range.quoted
        || (selected.kind == MentionKind::File
            && selected
                .value
                .contains(|ch: char| ch.is_whitespace() || ch == '"'));
    let end = cursor + usize::from(range.quoted && after.starts_with('"'));
    let suffix = if selected.is_directory() || editor.text()[end..].starts_with(char::is_whitespace)
    {
        ""
    } else {
        " "
    };
    let value = if quoted {
        let escaped = selected.value.replace('\\', "\\\\").replace('"', "\\\"");
        format!("@\"{escaped}\"{suffix}")
    } else {
        format!("@{}{suffix}", selected.value)
    };
    editor.replace_range(range.start..end, &value);
    if quoted && selected.is_directory() {
        editor.move_left();
    }
}

struct MentionRange<'a> {
    start: usize,
    query: Cow<'a, str>,
    quoted: bool,
}

fn mention_range(input: &str) -> Option<MentionRange<'_>> {
    if resume_args(input).is_some() {
        return None;
    }
    let line = input.rsplit('\n').next()?;
    let token = reference_tokens(line).last()?;
    if !line.ends_with(token) {
        return None;
    }
    let start = input.len() - token.len();
    let rest = token.strip_prefix('@')?;
    if let Some(path) = rest.strip_prefix('"') {
        return closing_quote(path).is_none().then(|| MentionRange {
            start,
            query: unescape_path(path),
            quoted: true,
        });
    }
    (!rest.starts_with('@')).then_some(MentionRange {
        start,
        query: Cow::Borrowed(rest),
        quoted: false,
    })
}

fn reference_tokens(mut input: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        input = input.trim_start();
        if input.is_empty() {
            return None;
        }
        let end = if let Some(quoted) = input.strip_prefix("@\"") {
            let line = quoted.split('\n').next().unwrap_or_default();
            "@\"".len() + closing_quote(line).map_or(line.len(), |index| index + 1)
        } else {
            input.find(char::is_whitespace).unwrap_or(input.len())
        };
        let (token, rest) = input.split_at(end);
        input = rest;
        Some(token)
    })
}

fn closing_quote(path: &str) -> Option<usize> {
    let mut characters = path.char_indices();
    while let Some((index, ch)) = characters.next() {
        match ch {
            '\\' => {
                characters.next();
            }
            '"' => return Some(index),
            _ => {}
        }
    }
    None
}

fn unescape_path(path: &str) -> Cow<'_, str> {
    if !path.contains('\\') {
        return Cow::Borrowed(path);
    }
    let mut decoded = String::with_capacity(path.len());
    let mut characters = path.chars().peekable();
    while let Some(ch) = characters.next() {
        if ch == '\\'
            && let Some('"' | '\\') = characters.peek()
        {
            decoded.push(characters.next().unwrap());
        } else {
            decoded.push(ch);
        }
    }
    Cow::Owned(decoded)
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
                || super::completion::fuzzy_match(&name, &query).is_some()
        })
        .take(MAX_MENTIONS)
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathKind {
    Any,
    Directory,
}

fn resume_args(input: &str) -> Option<&str> {
    let (crate::commands::RESUME_COMMAND_NAME, args) = crate::commands::split_slash_command(input)?
    else {
        return None;
    };
    Some(args.trim_start())
}

fn path_token(editor: &phi_tui::EditorState) -> Option<(&str, PathKind)> {
    let (before, after) = editor.text().split_at(editor.cursor());
    if let Some(args) = resume_args(editor.text()) {
        return (after.is_empty() && (!args.is_empty() || before.ends_with(char::is_whitespace)))
            .then_some((args, PathKind::Directory));
    }
    if after.starts_with(|ch: char| !ch.is_whitespace()) {
        return None;
    }
    before
        .rsplit(char::is_whitespace)
        .next()
        .filter(|token| !token.is_empty())
        .map(|token| (token, PathKind::Any))
}

fn path_items(token: &str, kind: PathKind) -> Vec<SelectItem> {
    if kind == PathKind::Any && !token.starts_with('/') && !token.starts_with("~/") {
        return Vec::new();
    }
    let token = match token {
        "" => std::path::MAIN_SEPARATOR_STR,
        "~" => "~/",
        "$HOME" => "$HOME/",
        token => token,
    };
    let Some(separator) = token.rfind(std::path::is_separator) else {
        return Vec::new();
    };
    let (parent, query) = token.split_at(separator + 1);
    let directory = phi_sdk::workspace::expand_home_path(parent);
    if !directory.is_absolute() {
        return Vec::new();
    }
    let policy = FileProtection::current();
    let Ok(directory) = policy.resolve(&directory) else {
        return Vec::new();
    };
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
                || policy.resolve(&entry.path()).is_err()
            {
                return None;
            }
            if entry.path().is_dir() {
                name.push(std::path::MAIN_SEPARATOR);
            } else if kind == PathKind::Directory {
                return None;
            }
            let path = format!("{parent}{name}");
            Some(SelectItem::with_label(path.clone(), name, path))
        })
        .collect();
    items.sort_unstable_by(|a, b| a.value.cmp(&b.value));
    items.truncate(MAX_MENTIONS);
    items
}

fn discover_paths_at(root: &Path, sender: &oneshot::Sender<Vec<String>>) -> Vec<String> {
    let policy = FileProtection::current();
    let Ok(root) = policy.resolve(root) else {
        return Vec::new();
    };
    WalkBuilder::new(&root)
        .filter_entry(move |entry| !policy.is_protected(entry.path()))
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        .require_git(false)
        .build()
        .take_while(|_| !sender.is_closed())
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let kind = entry.file_type()?;
            let mut path = relative_path(&root, entry.path())?;
            if path.is_empty() || path.contains(char::is_control) {
                return None;
            }
            if kind.is_dir() {
                path.push('/');
            } else if !kind.is_file() {
                return None;
            }
            Some(path)
        })
        .collect()
}

fn relative_path(root: &Path, path: &Path) -> Option<String> {
    let path = path.strip_prefix(root).ok()?;
    Some(path.to_string_lossy().trim_start_matches('/').to_string())
}

fn match_paths(paths: &[String], query: &str, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let (parent, query) = query
        .rfind('/')
        .map(|index| query.split_at(index + 1))
        .filter(|(parent, _)| paths.iter().any(|path| path == parent))
        .unwrap_or(("", query));
    let query = query.to_lowercase();
    let mut matches = paths
        .iter()
        .filter_map(|path| {
            let relative = path.strip_prefix(parent)?;
            if relative.is_empty() {
                return None;
            }
            let rank = path_match(relative, &query)?;
            let is_directory = relative.ends_with('/');
            let prefer_directory = !query.is_empty() && is_directory;
            let depth = relative.trim_end_matches('/').split('/').count();
            Some(((rank, !prefer_directory, depth, relative.len()), path))
        })
        .collect::<Vec<_>>();
    matches.sort_unstable_by_key(|(key, path)| (*key, *path));
    matches
        .into_iter()
        .take(limit)
        .map(|(_, path)| path.clone())
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PathMatch {
    ExactName,
    NamePrefix,
    NameSubstring,
    PathSubstring,
    Fuzzy(i64),
}

fn path_match(path: &str, query: &str) -> Option<PathMatch> {
    if query.is_empty() {
        return Some(PathMatch::ExactName);
    }
    let lower_path = path.to_lowercase();
    let name = file_name(&lower_path);
    if name == query {
        Some(PathMatch::ExactName)
    } else if name.starts_with(query) {
        Some(PathMatch::NamePrefix)
    } else if name.contains(query) {
        Some(PathMatch::NameSubstring)
    } else if lower_path.contains(query) {
        Some(PathMatch::PathSubstring)
    } else {
        super::completion::fuzzy_match(&lower_path, query).map(PathMatch::Fuzzy)
    }
}

fn file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn finish_scan(state: &mut MentionState, before_cursor: &str, agents: &AgentCatalog) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.scan.is_some() {
                state.poll_paths(before_cursor, agents);
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn completion_is_scoped_to_the_selected_directory() {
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
        finish_scan(&mut state, "@", &agents).await;
        assert_eq!(state.selected().unwrap().value, "first.txt");
        state = MentionState::for_directory(&second);
        state.refresh("@", &agents);
        state.close();
        finish_scan(&mut state, "@", &agents).await;
        assert!(!state.is_open());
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

    #[tokio::test]
    async fn scanned_directory_mention_submits_one_quoted_path() {
        let directory = std::env::temp_dir().join(format!("phi-mentions-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(directory.join("my docs")).unwrap();
        std::fs::write(directory.join("my docs/a & b.md"), "").unwrap();
        std::fs::write(directory.join("my docs.md"), "").unwrap();

        let mut state = MentionState::for_directory(&directory);
        let agents = AgentCatalog::default();
        let mut editor = EditorState::default();
        state.refresh("review @other", &agents);
        editor.set_text("review @my");
        state.refresh(editor.text(), &agents);
        finish_scan(&mut state, editor.text(), &agents).await;
        complete_mention(&mut editor, state.selected().unwrap());
        assert_eq!(editor.text(), r#"review @"my docs/""#);
        assert_eq!(&editor.text()[editor.cursor()..], "\"");

        state.refresh(&editor.text()[..editor.cursor()], &agents);
        assert_eq!(state.items().len(), 1);
        complete_mention(&mut editor, state.selected().unwrap());
        assert_eq!(editor.text(), "review @\"my docs/a & b.md\" ");
        let context = state.file_context(editor.text(), &agents).unwrap();
        assert_eq!(
            context
                .lines()
                .filter(|line| line.starts_with("<file "))
                .collect::<Vec<_>>(),
            [r#"<file path="my docs/a &amp; b.md" />"#]
        );

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn file_mentions_exclude_protected_paths() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::create_dir(root.path().join(".GIT")).unwrap();
        std::fs::write(root.path().join(".GIT/notes.md"), "").unwrap();
        std::fs::write(root.path().join("notes.md"), "").unwrap();
        let state = MentionState::for_directory(root.path());
        let agents = AgentCatalog::default();
        let context = state
            .file_context("@.GIT/notes.md @notes.md @missing.md @.ENV.local", &agents)
            .unwrap();
        assert!(!context.contains(".GIT"));
        assert!(!context.contains(".ENV.local"));
        assert!(context.contains("<file path=\"notes.md\" />"));
        assert!(context.contains("<file path=\"missing.md\" />"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                root.path().join(".GIT/notes.md"),
                root.path().join("alias.md"),
            )
            .unwrap();
            assert!(state.file_context("@alias.md", &agents).is_none());
        }
    }

    #[test]
    fn mention_highlight_prefers_exact_insertion_without_reordering() {
        let mut state = MentionState {
            paths: Some(["src/foo/", "foo"].map(String::from).to_vec()),
            ..MentionState::default()
        };
        let mut editor = EditorState::default();
        editor.set_text("@foo");
        state.refresh(editor.text(), &AgentCatalog::default());

        assert_eq!(state.items()[0].label, "foo/");
        complete_mention(&mut editor, state.selected().unwrap());
        assert_eq!(editor.text(), "@foo ");
    }

    #[test]
    fn path_mentions_rank_literal_matches_before_fuzzy_matches() {
        let paths = [
            "src/doc.md",
            "docker-guide.md",
            "guide-doc.md",
            "docs/readme.md",
            "d-o-c/",
            "docs/",
            "doc",
        ]
        .map(String::from);

        assert_eq!(
            match_paths(&paths, "DOC", paths.len()),
            [
                "doc",
                "docs/",
                "docker-guide.md",
                "src/doc.md",
                "guide-doc.md",
                "docs/readme.md",
                "d-o-c/",
            ]
        );
    }

    #[test]
    fn empty_path_query_prefers_shallower_entries() {
        let paths = ["src/a", "guide.md", "src/"].map(String::from);

        assert_eq!(match_paths(&paths, "", 3), ["src/", "guide.md", "src/a"]);
    }

    #[test]
    fn mentions_complete_single_at_and_reject_double_at() {
        assert_eq!(mention_range("@probe").unwrap().query, "probe");
        assert!(mention_range("@@probe").is_none());
        let mut editor = EditorState::default();
        editor.set_text("@pro");
        complete_mention(
            &mut editor,
            &SelectedMention {
                kind: MentionKind::Agent,
                value: "probe".into(),
            },
        );
        assert_eq!(editor.text(), "@probe ");
    }
}
