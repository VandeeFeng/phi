use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use compact_str::CompactString;
use serde::{Deserialize, Serialize};

use crate::extension::memory::graph::ActivityEntry;
use crate::transcript::{AgentMessage, Transcript, TranscriptEntry, TranscriptEntryKind};
use crate::utils::path::{phi_session_root, session_scope_dir};
use crate::utils::workspace::WorkspaceMeta;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHeader {
    pub id: CompactString,
    #[serde(default)]
    pub name: CompactString,
    pub created_at: CompactString,
    pub updated_at: CompactString,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub total_cost: f64,
    #[serde(default)]
    pub total_cache_read: u64,
    #[serde(default)]
    pub total_cache_write: u64,
    #[serde(default)]
    pub total_estimated_tokens: u64,
    #[serde(default)]
    pub context_window: u64,
    #[serde(default)]
    pub model: CompactString,
    #[serde(default)]
    pub current_switch: CompactString,
    #[serde(default)]
    pub provider: CompactString,
    #[serde(default)]
    pub working_dir: CompactString,
    #[serde(default)]
    pub parent_session_id: Option<CompactString>,
    #[serde(default)]
    pub parent_agent_id: Option<CompactString>,
    #[serde(default)]
    pub leaf_id: Option<CompactString>,
}

#[derive(Debug, Clone)]
pub struct ParsedSessionFile {
    pub header: SessionHeader,
    pub entries: Vec<TranscriptEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionContextMessage {
    pub role: String,
    pub content: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionContextEntry {
    pub id: CompactString,
    #[serde(rename = "type")]
    pub entry_type: String,
    pub timestamp: CompactString,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<SessionContextMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<CompactString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_type: Option<CompactString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default)]
pub struct TapeReader;

impl TapeReader {
    pub fn entries<'a>(&self, transcript: &'a Transcript) -> &'a [TranscriptEntry] {
        &transcript.entries
    }
}

pub fn find_session_file(working_dir: &str, session_id: &str) -> anyhow::Result<Option<PathBuf>> {
    find_session_file_in(jsonl_files(&session_scope_dir(working_dir))?, session_id)
}

pub fn project_session_file_paths(working_dir: &str) -> anyhow::Result<Vec<PathBuf>> {
    let paths = all_session_file_paths()?;
    let workspace = WorkspaceMeta::discover(working_dir, None)?;
    Ok(project_session_paths(
        &workspace.root,
        paths,
        SessionScan::TapeRead,
    ))
}

enum SessionScan<'a> {
    TapeRead,
    Activity { current_session: &'a str },
}

fn project_session_paths(
    project_root: &Path,
    paths: Vec<PathBuf>,
    scan: SessionScan<'_>,
) -> Vec<PathBuf> {
    let project_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let mut project_paths = Vec::new();
    for path in paths {
        let header = match read_session_header(&path) {
            Ok(Some(header)) => header,
            Ok(None) => {
                if path.exists() {
                    tracing::warn!(path = %path.display(), "skipping Session without a header");
                }
                continue;
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "skipping unreadable Session header");
                continue;
            }
        };
        if header.working_dir.is_empty() {
            tracing::warn!(path = %path.display(), "skipping Session without a working directory");
            continue;
        }
        let session_dir = match Path::new(header.working_dir.as_str()).canonicalize() {
            Ok(directory) => directory,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "skipping Session with an unresolved working directory");
                continue;
            }
        };
        if !session_dir.starts_with(&project_root) {
            continue;
        }
        if let SessionScan::Activity { current_session } = scan {
            if header.id == current_session {
                continue;
            }
            match crosses_git_boundary(&session_dir, &project_root) {
                Ok(false) => {}
                Ok(true) => continue,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "skipping Session with an unresolved Git boundary");
                    continue;
                }
            }
        }
        project_paths.push(path);
    }
    project_paths
}

fn crosses_git_boundary(directory: &Path, root: &Path) -> std::io::Result<bool> {
    // A nested .git directory or linked-worktree file starts a separate workspace.
    for directory in directory.ancestors().take_while(|dir| *dir != root) {
        match directory.join(".git").symlink_metadata() {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

pub(super) fn project_activity_paths(
    project_root: &Path,
    current_session: &str,
) -> anyhow::Result<Vec<PathBuf>> {
    let paths = all_session_file_paths()?;
    ACTIVITY_CACHE.lock().unwrap().prune(&paths);
    Ok(project_session_paths(
        project_root,
        paths,
        SessionScan::Activity { current_session },
    ))
}

pub(super) fn read_project_activity(
    paths: &[PathBuf],
    since: i64,
) -> anyhow::Result<Vec<ActivityEntry>> {
    scan_session_activity(&ACTIVITY_CACHE, paths, since)
}

pub fn find_project_session_file(
    working_dir: &str,
    session_id: &str,
) -> anyhow::Result<Option<PathBuf>> {
    find_session_file_in(project_session_file_paths(working_dir)?, session_id)
}

fn find_session_file_in(paths: Vec<PathBuf>, session_id: &str) -> anyhow::Result<Option<PathBuf>> {
    for path in paths {
        if read_session_header(&path)?.is_some_and(|header| header.id == session_id) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn all_session_file_paths() -> anyhow::Result<Vec<PathBuf>> {
    let root = std::path::absolute(phi_session_root())?;
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for scope in std::fs::read_dir(root)? {
        let scope = scope?;
        if scope.path().is_dir() {
            paths.extend(jsonl_files(&scope.path())?);
        }
    }
    Ok(paths)
}

fn jsonl_files(directory: &Path) -> anyhow::Result<Vec<PathBuf>> {
    if !directory.exists() {
        return Ok(Vec::new());
    }
    Ok(std::fs::read_dir(directory)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect())
}

pub fn parse_session_file(file_path: &Path) -> anyhow::Result<Option<ParsedSessionFile>> {
    let content = match std::fs::read_to_string(file_path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    parse_session_content(&content)
}

const ACTIVITY_CACHE_LIMIT: usize = 5_000;
static ACTIVITY_CACHE: LazyLock<Mutex<ActivityCache>> =
    LazyLock::new(|| Mutex::new(ActivityCache::new(ACTIVITY_CACHE_LIMIT)));

/// Set the process-wide limit for Tape's historical activity cache. Zero disables it.
/// Changing the limit discards existing projections, without changing activity sampling.
pub fn set_activity_cache_limit(limit: usize) {
    let mut cache = ACTIVITY_CACHE.lock().unwrap();
    if cache.limit != limit {
        *cache = ActivityCache::new(limit);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
}

impl FileStamp {
    fn read(path: &Path) -> std::io::Result<Self> {
        let metadata = path.metadata()?;
        Ok(Self {
            size: metadata.len(),
            modified: metadata.modified()?,
        })
    }
}

struct CachedActivity {
    stamp: FileStamp,
    since: i64,
    used: u64,
    entries: Arc<[ActivityEntry]>,
}

struct ActivityCache {
    files: HashMap<PathBuf, CachedActivity>,
    records: usize,
    limit: usize,
    sequence: u64,
}

impl ActivityCache {
    fn new(limit: usize) -> Self {
        Self {
            files: HashMap::new(),
            records: 0,
            limit,
            sequence: 0,
        }
    }

    fn get(&mut self, path: &Path, stamp: FileStamp, since: i64) -> Option<Arc<[ActivityEntry]>> {
        let file = self.files.get_mut(path)?;
        if file.stamp != stamp {
            self.remove(path);
            return None;
        }
        if file.since > since {
            return None;
        }
        self.sequence += 1;
        file.used = self.sequence;
        Some(Arc::clone(&file.entries))
    }

    fn insert(&mut self, path: &Path, stamp: FileStamp, since: i64, entries: &[ActivityEntry]) {
        if self.get(path, stamp, since).is_some() {
            return;
        }
        self.remove(path);
        if entries.len() > self.limit || self.limit == 0 {
            return;
        }
        // Also bound the number of file slots when projections are empty.
        while entries.len() > self.limit - self.records || self.files.len() >= self.limit {
            let oldest = self
                .files
                .iter()
                .min_by_key(|(_, file)| file.used)
                .unwrap()
                .0
                .clone();
            self.remove(&oldest);
        }
        self.sequence += 1;
        self.records += entries.len();
        self.files.insert(
            path.to_path_buf(),
            CachedActivity {
                stamp,
                since,
                used: self.sequence,
                entries: Arc::from(entries),
            },
        );
    }

    fn remove(&mut self, path: &Path) {
        if let Some(file) = self.files.remove(path) {
            self.records -= file.entries.len();
        }
    }

    fn prune(&mut self, paths: &[PathBuf]) {
        if self.files.is_empty() {
            return;
        }
        let paths: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        self.files.retain(|path, file| {
            if paths.contains(path.as_path()) {
                return true;
            }
            self.records -= file.entries.len();
            false
        });
    }
}

fn scan_session_activity(
    cache: &Mutex<ActivityCache>,
    paths: &[PathBuf],
    since: i64,
) -> anyhow::Result<Vec<ActivityEntry>> {
    enum Source {
        Cached(Arc<[ActivityEntry]>),
        Journal(Option<FileStamp>),
        Missing,
    }

    // Capture hits before any refill can evict them, without changing entry order.
    let caching = cache.lock().unwrap().limit != 0;
    let sources: Vec<_> = paths
        .iter()
        .take(if caching { paths.len() } else { 0 })
        .map(|path| match FileStamp::read(path) {
            Ok(stamp) => match cache.lock().unwrap().get(path, stamp, since) {
                Some(entries) => Source::Cached(entries),
                None => Source::Journal(Some(stamp)),
            },
            Err(error) => {
                cache.lock().unwrap().remove(path);
                if error.kind() == std::io::ErrorKind::NotFound {
                    Source::Missing
                } else {
                    Source::Journal(None)
                }
            }
        })
        .collect();

    let mut activity = Vec::new();
    let mut sources = sources.into_iter();
    for path in paths {
        match sources.next().unwrap_or(Source::Journal(None)) {
            Source::Cached(entries) => activity.extend(
                entries
                    .iter()
                    .filter(|entry| entry.timestamp >= since)
                    .cloned(),
            ),
            Source::Missing => continue,
            Source::Journal(stamp) => {
                let start = activity.len();
                read_session_activity(path, since, &mut activity)?;
                // Do not cache a projection if the journal changed since validation.
                if let Some(stamp) = stamp
                    && FileStamp::read(path).is_ok_and(|current| current == stamp)
                {
                    cache
                        .lock()
                        .unwrap()
                        .insert(path, stamp, since, &activity[start..]);
                }
            }
        }
    }
    Ok(activity)
}

#[derive(Deserialize)]
struct ActivityJournalRecord {
    #[serde(rename = "type")]
    kind: CompactString,
    entry: Option<ActivityTimestamp>,
}

#[derive(Deserialize)]
struct ActivityTimestamp {
    timestamp: Option<CompactString>,
}

fn read_session_activity(
    file_path: &Path,
    since: i64,
    activity: &mut Vec<ActivityEntry>,
) -> anyhow::Result<()> {
    let Some((header, mut reader)) = open_session(file_path)? else {
        return Ok(());
    };
    let working_dir = Path::new(header.working_dir.as_str());

    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        if reader.read_until(b'\n', &mut bytes)? == 0 {
            break;
        }
        let unterminated = !bytes.ends_with(b"\n");
        let line = match std::str::from_utf8(&bytes) {
            Ok(line) => line,
            Err(error) if unterminated && error.error_len().is_none() => {
                let prefix = &bytes[..error.valid_up_to()];
                if serde_json::from_slice::<ActivityJournalRecord>(prefix)
                    .is_err_and(|error| error.is_eof())
                {
                    break;
                }
                return Err(error.into());
            }
            Err(error) => return Err(error.into()),
        };
        if line.trim().is_empty() {
            continue;
        }
        let record: ActivityJournalRecord = match serde_json::from_str(line) {
            Ok(record) => record,
            Err(error) if unterminated && error.is_eof() => break,
            Err(error) => return Err(error.into()),
        };
        if record.kind != "entry" {
            continue;
        }
        let Some(timestamp) = record
            .entry
            .and_then(|entry| to_timestamp(entry.timestamp.as_deref()?))
        else {
            continue;
        };
        if timestamp < since {
            continue;
        }
        let record: serde_json::Value = serde_json::from_str(line)?;
        let message = &record["entry"]["message"];
        let calls = message["content"]
            .as_array()
            .filter(|_| message["role"] == "assistant")
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "tool_call")
            .filter_map(|block| Some((block["name"].as_str()?, block["args"]["path"].as_str()?)));
        activity.push(ActivityEntry::new(timestamp, working_dir, calls));
    }
    Ok(())
}

pub fn get_entries_after_timestamp(
    entries: Vec<TranscriptEntry>,
    timestamp: &str,
) -> Vec<TranscriptEntry> {
    let Some(target_time) = to_timestamp(timestamp) else {
        return entries;
    };
    entries
        .into_iter()
        .filter(|entry| to_timestamp(&entry.timestamp).is_some_and(|time| time > target_time))
        .collect()
}

pub fn get_entries_by_ids(entries: Vec<TranscriptEntry>, ids: &[String]) -> Vec<TranscriptEntry> {
    let id_set = ids.iter().collect::<std::collections::HashSet<_>>();
    entries
        .into_iter()
        .filter(|entry| id_set.contains(&entry.id.to_string()))
        .collect()
}

pub fn format_entry_as_context(entry: &TranscriptEntry) -> Option<SessionContextEntry> {
    let common = |entry_type: &str| SessionContextEntry {
        id: entry.id.clone(),
        entry_type: entry_type.to_string(),
        timestamp: entry.timestamp.clone(),
        message: None,
        summary: None,
        custom_type: None,
        data: None,
    };

    match &entry.kind {
        TranscriptEntryKind::ContextEdit {
            target_id,
            replacement,
        } => {
            let mut context = common("context_edit");
            context.data =
                Some(serde_json::json!({ "target_id": target_id, "replacement": replacement }));
            Some(context)
        }
        TranscriptEntryKind::Message { message } => {
            let mut context = common("message");
            context.message = Some(SessionContextMessage {
                role: message_role_name(message).to_string(),
                content: message_content_json(message),
            });
            Some(context)
        }
        TranscriptEntryKind::Compaction { summary, .. } => {
            let mut context = common("compaction");
            context.summary = Some(summary.clone());
            Some(context)
        }
        TranscriptEntryKind::Reset { handoff } => {
            let mut context = common("reset");
            context.message = handoff.as_ref().map(|text| SessionContextMessage {
                role: "user".into(),
                content: serde_json::Value::String(text.to_string()),
            });
            Some(context)
        }
        TranscriptEntryKind::Failure { turn_id, failure } => {
            let mut context = common("failure");
            context.data = Some(serde_json::json!({ "turn_id": turn_id, "failure": failure }));
            Some(context)
        }
        TranscriptEntryKind::Event { name, data } => {
            let mut context = common("custom");
            context.custom_type = Some(name.clone());
            context.data = Some(data.clone());
            Some(context)
        }
    }
}

fn read_session_header(file_path: &Path) -> anyhow::Result<Option<SessionHeader>> {
    Ok(open_session(file_path)?.map(|(header, _)| header))
}

fn open_session(
    file_path: &Path,
) -> anyhow::Result<Option<(SessionHeader, BufReader<std::fs::File>)>> {
    let file = match std::fs::File::open(file_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let raw = serde_json::from_str(&line)?;
    Ok(parse_session_header_value(raw)?.map(|header| (header, reader)))
}

fn parse_session_content(content: &str) -> anyhow::Result<Option<ParsedSessionFile>> {
    let mut header = None;
    let mut entries = Vec::new();

    for line in content.lines().filter(|line| !line.trim().is_empty()) {
        let raw: serde_json::Value = serde_json::from_str(line)?;
        match raw.get("type").and_then(|value| value.as_str()) {
            Some("metadata") => header = parse_session_header_value(raw)?,
            Some("entry") => {
                if let Some(entry_value) = raw.get("entry") {
                    entries.push(serde_json::from_value(entry_value.clone())?);
                }
            }
            _ => {}
        }
    }

    Ok(header.map(|header| ParsedSessionFile { header, entries }))
}

fn parse_session_header_value(raw: serde_json::Value) -> anyhow::Result<Option<SessionHeader>> {
    if raw.get("type").and_then(|value| value.as_str()) != Some("metadata") {
        return Ok(None);
    }
    Ok(Some(SessionHeader {
        id: value_string(&raw, "id"),
        name: value_string(&raw, "name"),
        created_at: value_string(&raw, "created_at"),
        updated_at: value_string(&raw, "updated_at"),
        total_tokens: value_u64(&raw, "total_tokens"),
        total_cost: value_f64(&raw, "total_cost"),
        total_cache_read: value_u64(&raw, "total_cache_read"),
        total_cache_write: value_u64(&raw, "total_cache_write"),
        total_estimated_tokens: value_u64(&raw, "total_estimated_tokens"),
        context_window: value_u64(&raw, "context_window"),
        model: value_string(&raw, "model"),
        current_switch: value_string(&raw, "current_switch"),
        provider: value_string(&raw, "provider"),
        working_dir: value_string(&raw, "working_dir"),
        parent_session_id: value_optional_string(&raw, "parent_session_id"),
        parent_agent_id: value_optional_string(&raw, "parent_agent_id"),
        leaf_id: value_optional_string(&raw, "leaf_id"),
    }))
}

fn message_role_name(message: &AgentMessage) -> &'static str {
    match message {
        AgentMessage::User { .. } => "user",
        AgentMessage::Context { .. } => "context",
        AgentMessage::Agent { .. } => "agent",
        AgentMessage::Assistant { .. } => "assistant",
        AgentMessage::ToolResult { .. } => "tool",
        AgentMessage::System { .. } => "system",
    }
}

fn message_content_json(message: &AgentMessage) -> serde_json::Value {
    match message {
        AgentMessage::User { content } => serde_json::to_value(content).unwrap_or_default(),
        AgentMessage::Context { content, .. }
        | AgentMessage::Agent { content }
        | AgentMessage::Assistant { content, .. }
        | AgentMessage::ToolResult { content, .. } => {
            serde_json::to_value(content).unwrap_or_default()
        }
        AgentMessage::System { content } => serde_json::Value::String(content.to_string()),
    }
}

fn value_string(raw: &serde_json::Value, key: &str) -> CompactString {
    value_optional_string(raw, key).unwrap_or_default()
}

fn value_optional_string(raw: &serde_json::Value, key: &str) -> Option<CompactString> {
    raw.get(key)
        .and_then(|value| value.as_str())
        .map(CompactString::new)
}

fn value_u64(raw: &serde_json::Value, key: &str) -> u64 {
    raw.get(key).and_then(|value| value.as_u64()).unwrap_or(0)
}

fn value_f64(raw: &serde_json::Value, key: &str) -> f64 {
    raw.get(key).and_then(|value| value.as_f64()).unwrap_or(0.0)
}

fn to_timestamp(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, UNIX_EPOCH};

    fn journal_record(second: u32) -> String {
        serde_json::json!({
            "type": "entry",
            "entry": {
                "timestamp": format!("1970-01-01T00:00:{second:02}Z"),
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "not projected"},
                        {"type": "tool_call", "name": "edit", "args": {"path": "one.rs"}},
                        {"type": "tool_call", "name": "read", "args": {"path": "two.rs"}}
                    ]
                }
            }
        })
        .to_string()
    }

    fn write_journal(path: &Path, seconds: &[u32]) {
        let mut file = std::fs::File::create(path).unwrap();
        writeln!(file, r#"{{"type":"metadata","working_dir":"/tmp"}}"#).unwrap();
        for &second in seconds {
            writeln!(file, "{}", journal_record(second)).unwrap();
        }
    }

    fn sample(cache: &Mutex<ActivityCache>, paths: &[PathBuf], since: i64) -> Vec<i64> {
        scan_session_activity(cache, paths, since)
            .unwrap()
            .into_iter()
            .map(|entry| entry.timestamp)
            .collect()
    }

    #[test]
    fn project_discovery_skips_unusable_headers() {
        let root = std::env::temp_dir().join(format!("phi-discovery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let paths = ["broken", "missing", "unknown", "valid"].map(|name| root.join(name));
        std::fs::write(&paths[0], b"{broken json").unwrap();
        std::fs::write(&paths[2], br#"{"type":"metadata","id":"unknown"}"#).unwrap();
        std::fs::write(
            &paths[3],
            serde_json::json!({"type": "metadata", "id": "valid", "working_dir": root}).to_string(),
        )
        .unwrap();
        let matches = [
            SessionScan::TapeRead,
            SessionScan::Activity {
                current_session: "live",
            },
        ]
        .map(|scan| project_session_paths(&root, paths.to_vec(), scan));
        std::fs::remove_dir_all(root).unwrap();
        for result in matches {
            assert_eq!(result, [paths[3].clone()]);
        }
    }

    #[test]
    fn activity_scan_tolerates_only_an_incomplete_tail() {
        let path = Path::new("/tmp").join(format!("phi-activity-{}.jsonl", uuid::Uuid::new_v4()));
        let complete = journal_record(2);
        let cases: &[(&[u8], Option<&[i64]>)] = &[
            (b"{\"type\":\"entry\"", Some(&[1_000])),
            (b"{\"type\":\"entry\",\"text\":\"\xe6\xb1", Some(&[1_000])),
            (complete.as_bytes(), Some(&[1_000, 2_000])),
            (b"{\"type\":\"entry\",\"text\":\"\xe6\xb1\n", None),
            (b"{\"type\":\"entry\",\"text\":\"\xff", None),
            (b"{broken json", None),
        ];
        for &(tail, expected) in cases {
            write_journal(&path, &[1]);
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(tail)
                .unwrap();
            let mut entries = Vec::new();
            let result = read_session_activity(&path, 0, &mut entries);
            let contents = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            assert!(contents.ends_with(tail));
            let timestamps = result.ok().map(|()| {
                entries
                    .into_iter()
                    .map(|entry| entry.timestamp)
                    .collect::<Vec<_>>()
            });
            assert_eq!(timestamps.as_deref(), expected, "tail: {tail:?}");
        }
    }

    #[test]
    fn activity_cache_refreshes_only_stale_or_uncovered_files() {
        let root = Path::new("/tmp").join(format!("phi-activity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let first = root.join("first.jsonl");
        let second = root.join("second.jsonl");
        write_journal(&first, &[1, 2]);
        write_journal(&second, &[2]);
        let cache = Mutex::new(ActivityCache::new(10));

        let first_path = std::slice::from_ref(&first);
        let second_path = std::slice::from_ref(&second);
        assert_eq!(sample(&cache, first_path, 2_000), [2_000]);
        assert_eq!(sample(&cache, second_path, 0), [2_000]);
        let narrow = Arc::clone(&cache.lock().unwrap().files[&first].entries);
        let unchanged = Arc::clone(&cache.lock().unwrap().files[&second].entries);
        assert!(sample(&cache, first_path, 3_000).is_empty());
        assert!(Arc::ptr_eq(
            &narrow,
            &cache.lock().unwrap().files[&first].entries
        ));
        assert_eq!(sample(&cache, first_path, 0), [1_000, 2_000]);

        let modified = UNIX_EPOCH + Duration::from_secs(10);
        let size = first.metadata().unwrap().len();
        write_journal(&first, &[3, 4]);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&first)
            .unwrap();
        file.set_modified(modified).unwrap();
        assert_eq!(first.metadata().unwrap().len(), size);
        assert_eq!(sample(&cache, first_path, 0), [3_000, 4_000]);

        writeln!(file, "{}", journal_record(5)).unwrap();
        file.set_modified(modified).unwrap();
        assert_eq!(sample(&cache, first_path, 0), [3_000, 4_000, 5_000]);
        std::fs::remove_file(&first).unwrap();
        cache.lock().unwrap().prune(second_path);
        assert!(sample(&cache, first_path, 0).is_empty());
        assert_eq!(sample(&cache, second_path, 0), [2_000]);
        let cache = cache.into_inner().unwrap();
        assert_eq!(cache.records, 1);
        assert!(Arc::ptr_eq(&unchanged, &cache.files[&second].entries));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn activity_scan_preserves_samples_across_cache_budgets() {
        let root = Path::new("/tmp").join(format!("phi-activity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let paths = ["first", "second", "third", "fourth"].map(|name| root.join(name));
        for (path, seconds) in paths
            .iter()
            .zip([&[0, 1, 2, 3][..], &[2, 4], &[5, 6], &[7, 8]])
        {
            write_journal(path, seconds);
        }

        for (limit, retained) in [(0, 0), (4, 4), (ACTIVITY_CACHE_LIMIT, 8)] {
            let cache = Mutex::new(ActivityCache::new(limit));
            for expected_hits in [&paths[2..], &paths[..2]] {
                assert_eq!(
                    sample(&cache, &paths, 2_000),
                    [2_000, 3_000, 2_000, 4_000, 5_000, 6_000, 7_000, 8_000]
                );
                let cache = cache.lock().unwrap();
                assert_eq!(cache.records, retained);
                // Under pressure, the second scan must reuse the tail before refilling the head.
                if limit == 4 {
                    assert!(
                        expected_hits
                            .iter()
                            .all(|path| cache.files.contains_key(path))
                    );
                }
            }
        }

        // A hit protects the first journal from eviction; widening it exceeds the budget.
        let cache = Mutex::new(ActivityCache::new(3));
        assert_eq!(sample(&cache, &paths[..1], 3_000), [3_000]);
        assert_eq!(sample(&cache, &paths[1..2], 0), [2_000, 4_000]);
        assert_eq!(sample(&cache, &paths[..1], 3_000), [3_000]);
        assert_eq!(sample(&cache, &paths[2..3], 0), [5_000, 6_000]);
        {
            let cache = cache.lock().unwrap();
            assert_eq!(cache.records, 3);
            assert!(cache.files.contains_key(&paths[0]));
            assert!(!cache.files.contains_key(&paths[1]));
            assert!(cache.files.contains_key(&paths[2]));
        }
        assert_eq!(sample(&cache, &paths[..1], 0), [0, 1_000, 2_000, 3_000]);
        assert!(!cache.lock().unwrap().files.contains_key(&paths[0]));
        assert_eq!(sample(&cache, &paths[1..2], 3_000), [4_000]);
        assert_eq!(cache.into_inner().unwrap().records, 3);
        std::fs::remove_dir_all(root).unwrap();
    }
}
