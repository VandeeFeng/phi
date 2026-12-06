use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};

use rig::tool::Tool;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::Duration;

use crate::core::event::{ToolOutputDetails, ToolOutputTruncation, ToolResultDetails};
use crate::utils::process::{UTF8_CUT_OVERLAP, split_utf8_char};

const PIPE_BUFFER_BYTES: usize = 8_192;
const EXIT_STDIO_GRACE: Duration = Duration::from_millis(100);
const MAX_COMMAND_OUTPUT_BYTES: u64 = 5_000_000_000;

use crate::agent::tools::{BashArgs, ToolError, check_bash_perm};
use crate::harness::instance::bash::BashExecution;
use crate::permission::runtime::PermissionRuntime;
use crate::sandbox::Sandbox;

pub struct BashTool {
    pub permission: Option<PermissionRuntime>,
    pub sandbox: Sandbox,
    dispatcher:
        Option<tokio::sync::mpsc::UnboundedSender<crate::harness::instance::bash::BashRequest>>,
}

impl BashTool {
    pub fn new(permission: Option<PermissionRuntime>, sandbox: Sandbox) -> Self {
        BashTool {
            permission,
            sandbox,
            dispatcher: None,
        }
    }

    pub(crate) fn with_dispatcher(
        mut self,
        dispatcher: Option<
            tokio::sync::mpsc::UnboundedSender<crate::harness::instance::bash::BashRequest>,
        >,
    ) -> Self {
        self.dispatcher = dispatcher;
        self
    }
}

impl Tool for BashTool {
    const NAME: &'static str = "Bash";

    type Error = ToolError;
    type Args = BashArgs;
    type Output = String;

    fn description(&self) -> String {
        format!(
            "Execute a Bash command in the working directory. Combined stdout and stderr are truncated to the last {MAX_OUTPUT_LINES} lines or {}KB, whichever comes first. If truncated, returns a log path. Do not poll or sleep while waiting for a background result.",
            MAX_OUTPUT_BYTES / 1024
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Bash command to execute" },
                "timeout": { "type": "integer", "description": "Foreground wait in seconds. On expiry, commands move to the background unless the first word is sleep or there is no AgentInstance. With background: true, sets the runtime limit for unattended runs only (default 1800s, max 7200s).", "minimum": 1 },
                "background": { "type": "boolean", "description": "True starts a managed background command and returns its execution ID and completion policy. False (default) waits in the foreground." },
                "completion": { "type": "string", "enum": ["passive", "resume"], "description": "Applies to all background commands, including foreground timeouts that move to the background. Use resume (default) if the task needs to continue after completion, or passive to keep the result without waking the Agent. Both retain the result for later requests. Explicit cancellation never resumes work." }
            },
            "required": ["command"]
        })
    }

    fn map_error(&self, error: ToolError) -> rig::tool::ToolExecutionError {
        if matches!(&error, ToolError::BashSpawn(_)) {
            rig::tool::ToolExecutionError::other(error.to_string()).with_source(error)
        } else {
            rig::tool::ToolExecutionError::from_error(error)
        }
    }

    async fn call(
        &self,
        context: &mut rig::tool::ToolContext,
        args: BashArgs,
    ) -> Result<String, ToolError> {
        check_bash_perm(&self.permission, &args.command).await?;

        let command = self.sandbox.wrap_command(&args.command);
        let (text, output) = if let Some(dispatcher) = &self.dispatcher {
            use crate::harness::instance::bash::{BashLifetime, BashMode, BashReply, BashRequest};
            let mut scope = crate::core::interaction::active_interaction_scope();
            scope.parent_tool_call_id =
                crate::core::interaction::active_tool_call_id().map(Into::into);
            let (reply, result) = tokio::sync::oneshot::channel();
            dispatcher
                .send(BashRequest {
                    command,
                    description: args.command,
                    scope,
                    mode: if args.background.unwrap_or(false) {
                        BashMode::Background
                    } else {
                        BashMode::Foreground
                    },
                    completion: args.completion,
                    timeout: args.timeout.map(Duration::from_secs),
                    lifetime: BashLifetime::Unattended,
                    reply,
                })
                .map_err(|_| ToolError::Msg("Bash dispatcher is unavailable".into()))?;
            let reply = result
                .await
                .map_err(|_| ToolError::Msg("Bash result channel closed".into()))??;
            match reply {
                BashReply::Finished(text, output) => (text, output),
                BashReply::Stopped { reason, output } => return Err(stopped_error(reason, output)),
                BashReply::Background(execution) => return Ok(background_receipt(execution)),
                BashReply::ManualHandoff(execution) => {
                    context
                        .insert_result(crate::tools::ToolTurnEnd)
                        .map_err(|error| ToolError::Msg(error.to_string()))?;
                    return Ok(background_receipt(execution));
                }
            }
        } else {
            if args.background.unwrap_or(false) {
                return Err(ToolError::Msg(
                    "Background Bash requires an AgentInstance".into(),
                ));
            }
            run_command(command, args.timeout).await?
        };
        context
            .insert_result(ToolResultDetails {
                output: Some(output),
                ..Default::default()
            })
            .map_err(|error| ToolError::Msg(error.to_string()))?;
        Ok(text)
    }
}

fn background_receipt(execution: BashExecution) -> String {
    serde_json::json!({
        "status": "background_started",
        "execution_id": execution.id,
        "completion": execution.completion,
    })
    .to_string()
}

async fn run_command(
    command: Command,
    timeout_secs: Option<u64>,
) -> Result<(String, ToolOutputDetails), ToolError> {
    match run_with_output(
        command,
        timeout_secs,
        OutputAccumulator::new(),
        None::<fn()>,
        None,
    )
    .await?
    {
        BashRunEnd::Exited(text, details) => Ok((text, details)),
        BashRunEnd::Stopped { reason, output } => Err(stopped_error(reason, output)),
    }
}

fn stopped_error(reason: String, output: String) -> ToolError {
    if output.is_empty() {
        ToolError::Msg(reason)
    } else {
        ToolError::Msg(format!("{output}\n\n{reason}"))
    }
}

// Keep stops separate from captured output so only foreground tool errors combine them.
#[derive(Debug)]
pub(crate) enum BashRunEnd {
    Exited(String, ToolOutputDetails),
    Stopped { reason: String, output: String },
}

#[derive(Clone, Default)]
pub(crate) struct BashOutputTail(std::sync::Arc<std::sync::Mutex<TailBytes>>);

#[derive(Default)]
struct TailBytes {
    bytes: Vec<u8>,
}

impl TailBytes {
    fn append(&mut self, bytes: &[u8]) {
        if bytes.len() >= TAIL_WINDOW_BYTES {
            self.bytes.clear();
            self.bytes
                .extend_from_slice(&bytes[bytes.len() - TAIL_WINDOW_BYTES..]);
        } else {
            if self.bytes.len() + bytes.len() > MAX_TAIL_BUFFER_BYTES {
                let remove = self.bytes.len() + bytes.len() - TAIL_WINDOW_BYTES;
                self.bytes.drain(..remove);
            }
            self.bytes.extend_from_slice(bytes);
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes[Self::tail_start(&self.bytes)..]).into_owned()
    }

    fn tail_start(bytes: &[u8]) -> usize {
        let start = bytes.len().saturating_sub(MAX_OUTPUT_BYTES);
        split_utf8_char(bytes, start).map_or(start, |character| character.end)
    }
}

impl BashOutputTail {
    pub(crate) fn text(&self) -> String {
        self.0.lock().unwrap().text()
    }
}

pub(crate) async fn read_bash_log_tail(path: &std::path::Path) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let limit = TAIL_WINDOW_BYTES as u64;
    let offset = file.metadata().await?.len().saturating_sub(limit);
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).await?;
    Ok(TailBytes { bytes }.text())
}

pub(crate) struct ManagedBashOutput {
    pub(crate) tail: BashOutputTail,
    pub(crate) changes: tokio::sync::watch::Sender<()>,
    pub(crate) on_spill: Option<Box<dyn FnOnce(PathBuf) + Send>>,
}

pub(crate) async fn run_managed_bash(
    command: Command,
    managed_output: ManagedBashOutput,
    on_spawn: impl FnOnce(),
    cancellation: tokio::sync::watch::Receiver<Option<String>>,
) -> Result<BashRunEnd, ToolError> {
    let mut output = OutputAccumulator::new();
    output.tail = managed_output.tail.clone();
    output.managed = Some(managed_output);
    output.byte_limit = Some(MAX_COMMAND_OUTPUT_BYTES);
    run_with_output(command, None, output, Some(on_spawn), Some(cancellation)).await
}

async fn run_with_output(
    mut command: Command,
    timeout_secs: Option<u64>,
    mut output: OutputAccumulator,
    on_spawn: Option<impl FnOnce()>,
    mut cancellation: Option<tokio::sync::watch::Receiver<Option<String>>>,
) -> Result<BashRunEnd, ToolError> {
    if let Some(reason) = cancellation
        .as_ref()
        .and_then(|receiver| receiver.borrow().clone())
    {
        return Ok(BashRunEnd::Stopped {
            reason,
            output: String::new(),
        });
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn().map_err(ToolError::BashSpawn)?;
    let guard = ProcessGroupGuard::new(child.id());
    let managed = on_spawn.is_some();
    if let Some(on_spawn) = on_spawn {
        on_spawn();
    }
    let stop = async {
        tokio::select! {
            biased;
            reason = async {
                let Some(receiver) = cancellation.as_mut() else {
                    return std::future::pending::<String>().await;
                };
                if receiver.borrow().is_none() { let _ = receiver.changed().await; }
                receiver.borrow().clone().unwrap_or_else(|| "Agent stopped".into())
            } => reason,
            () = async {
                match timeout_secs {
                    Some(secs) => tokio::time::sleep(Duration::from_secs(secs)).await,
                    None => std::future::pending().await,
                }
            } => "Command timed out".into(),
        }
    };
    let result = match collect_output(&mut child, &mut output, stop).await {
        Ok(CaptureEnd::Exited(status)) => {
            let exit_code = status.code().unwrap_or_else(|| {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    128 + status.signal().unwrap_or(0)
                }
                #[cfg(not(unix))]
                {
                    -1
                }
            });
            output
                .finish(exit_code)
                .await
                .map(|(text, details)| BashRunEnd::Exited(text, details))
                .map_err(ToolError::from)
        }
        Ok(CaptureEnd::Stopped(reason)) => {
            drop(guard);
            let _ = child.kill().await;
            let output = match output.finish_capture().await {
                Ok((text, _, _)) => text,
                Err(error) => format!("Could not finalize Bash output: {error}"),
            };
            return Ok(BashRunEnd::Stopped { reason, output });
        }
        Err(error) => {
            drop(guard);
            let _ = child.kill().await;
            return Err(error);
        }
    };
    if result.is_ok() && !managed {
        guard.disarm();
    }
    result
}

enum CaptureEnd {
    Exited(ExitStatus),
    Stopped(String),
}

struct PipeCapture {
    buffer: [u8; PIPE_BUFFER_BYTES],
    pending: Vec<u8>,
    open: bool,
}

impl PipeCapture {
    fn new() -> Self {
        Self {
            buffer: [0; PIPE_BUFFER_BYTES],
            pending: Vec::new(),
            open: true,
        }
    }
}

async fn collect_output(
    child: &mut Child,
    output: &mut OutputAccumulator,
    stop: impl Future<Output = String>,
) -> Result<CaptureEnd, ToolError> {
    enum ProcessEvent<'a> {
        Output(usize, &'a mut PipeCapture),
        Exited(ExitStatus),
        Idle,
    }

    let mut stop = std::pin::pin!(stop);
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("missing stdout pipe"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("missing stderr pipe"))?;
    let mut stdout_capture = PipeCapture::new();
    let mut stderr_capture = PipeCapture::new();
    let mut status = None;
    let idle = tokio::time::sleep(EXIT_STDIO_GRACE);
    tokio::pin!(idle);
    let mut stop_error = None;
    while status.is_none() || stdout_capture.open || stderr_capture.open {
        // Stop between reads so a captured chunk can finish writing to disk.
        let event = tokio::select! {
            biased;
            error = &mut stop => {
                stop_error = Some(error);
                break;
            },
            event = async {
                tokio::select! {
                    count = stdout.read(&mut stdout_capture.buffer), if stdout_capture.open => {
                        count.map(|count| ProcessEvent::Output(count, &mut stdout_capture))
                    },
                    count = stderr.read(&mut stderr_capture.buffer), if stderr_capture.open => {
                        count.map(|count| ProcessEvent::Output(count, &mut stderr_capture))
                    },
                    result = child.wait(), if status.is_none() => result.map(ProcessEvent::Exited),
                    () = &mut idle, if status.is_some() => Ok(ProcessEvent::Idle),
                }
            } => event?,
        };
        let count = match event {
            ProcessEvent::Output(count, capture) => {
                capture.open = count != 0;
                output
                    .append_pipe(&capture.buffer[..count], &mut capture.pending)
                    .await?;
                count
            }
            ProcessEvent::Exited(exit_status) => {
                status = Some(exit_status);
                idle.as_mut()
                    .reset(tokio::time::Instant::now() + EXIT_STDIO_GRACE);
                continue;
            }
            ProcessEvent::Idle => break,
        };
        if status.is_some() && count != 0 {
            idle.as_mut()
                .reset(tokio::time::Instant::now() + EXIT_STDIO_GRACE);
        }
    }
    output.append(&stdout_capture.pending).await?;
    output.append(&stderr_capture.pending).await?;
    if let Some(error) = stop_error {
        return Ok(CaptureEnd::Stopped(error));
    }
    status
        .map(CaptureEnd::Exited)
        .ok_or_else(|| ToolError::Msg("process exited without status".into()))
}

struct ProcessGroupGuard {
    pid: Option<u32>,
}

impl ProcessGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }

    fn disarm(mut self) {
        self.pid = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid
            && pid <= i32::MAX as u32
        {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

#[cfg(not(unix))]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {}
}

const MAX_OUTPUT_BYTES: usize = 50 * 1024;
// Keep room for a trailing newline beyond a full-size final line.
const TAIL_WINDOW_BYTES: usize = MAX_OUTPUT_BYTES + UTF8_CUT_OVERLAP + 1;
const MAX_TAIL_BUFFER_BYTES: usize = 2 * MAX_OUTPUT_BYTES;
const MAX_OUTPUT_LINES: usize = 2_000;

fn format_output_size(bytes: u64) -> String {
    const KILOBYTE: u64 = 1024;
    const MEGABYTE: u64 = KILOBYTE * KILOBYTE;
    if bytes < KILOBYTE {
        format!("{bytes}B")
    } else if bytes < MEGABYTE {
        format!("{:.1}KB", bytes as f64 / KILOBYTE as f64)
    } else {
        format!("{:.1}MB", bytes as f64 / MEGABYTE as f64)
    }
}

fn truncation_notice(
    truncation: ToolOutputTruncation,
    total_lines: u64,
    path: &std::path::Path,
) -> String {
    let path = path.display();
    let (retained_lines, limit_label) = match truncation {
        ToolOutputTruncation::Lines { retained_lines, .. } => (retained_lines, String::new()),
        ToolOutputTruncation::Bytes {
            limit,
            retained_lines,
        } => (
            retained_lines,
            format!(" ({} limit)", format_output_size(limit as u64)),
        ),
        ToolOutputTruncation::PartialLine {
            retained_bytes,
            original_bytes,
            ..
        } => {
            let retained = format_output_size(retained_bytes as u64);
            let original = format_output_size(original_bytes);
            return format!(
                "\n\n[Showing last {retained} of line {total_lines} (line is {original}). Full output: {path}]"
            );
        }
    };
    let start = total_lines
        .saturating_sub(retained_lines as u64)
        .saturating_add(1);
    format!(
        "\n\n[Showing lines {start}-{total_lines} of {total_lines}{limit_label}. Full output: {path}]"
    )
}

impl ToolOutputDetails {
    pub(crate) fn bash_exit_suffix(&self) -> Option<String> {
        (self.exit_code != 0).then(|| format!("\n\nCommand exited with code {}", self.exit_code))
    }

    /// Remove a trailing Bash truncation notice from a successful result for display.
    pub fn strip_truncation_notice<'a>(&self, text: &'a str) -> Option<&'a str> {
        if self.exit_code != 0 {
            return None;
        }
        text.strip_suffix(&truncation_notice(
            self.truncation?,
            self.total_lines,
            self.full_output_path.as_deref()?,
        ))
    }
}

struct SpillLog {
    file: tokio::fs::File,
    path: PathBuf,
}

struct PendingSpill(Option<PathBuf>);

impl Drop for PendingSpill {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

struct OutputAccumulator {
    tail: BashOutputTail,
    total_bytes: u64,
    decoded_bytes: usize,
    newlines: u64,
    last_byte: Option<u8>,
    last_line_decoded_bytes: u64,
    spill_log: Option<SpillLog>,
    managed: Option<ManagedBashOutput>,
    byte_limit: Option<u64>,
}

impl OutputAccumulator {
    fn new() -> Self {
        Self {
            tail: BashOutputTail::default(),
            total_bytes: 0,
            decoded_bytes: 0,
            newlines: 0,
            last_byte: None,
            last_line_decoded_bytes: 0,
            spill_log: None,
            managed: None,
            byte_limit: None,
        }
    }

    async fn append_pipe(&mut self, bytes: &[u8], pending: &mut Vec<u8>) -> std::io::Result<()> {
        // Interleaving pipes must not split a UTF-8 code point.
        pending.extend_from_slice(bytes);
        let mut complete = 0;
        while complete < pending.len() {
            match std::str::from_utf8(&pending[complete..]) {
                Ok(_) => {
                    complete = pending.len();
                    break;
                }
                Err(error) => {
                    complete += error.valid_up_to();
                    let Some(length) = error.error_len() else {
                        break;
                    };
                    complete += length;
                }
            }
        }
        self.append(&pending[..complete]).await?;
        pending.drain(..complete);
        Ok(())
    }

    async fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self
            .byte_limit
            .is_some_and(|limit| self.total_bytes + bytes.len() as u64 > limit)
        {
            return Err(std::io::Error::other("Bash output exceeded its disk limit"));
        }
        self.total_bytes += bytes.len() as u64;
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            if self.last_byte == Some(b'\n') {
                self.last_line_decoded_bytes = 0;
            }
            self.last_byte = line.last().copied();
            let ends_line = self.last_byte == Some(b'\n');
            self.newlines += u64::from(ends_line);
            self.last_line_decoded_bytes +=
                String::from_utf8_lossy(line).len() as u64 - u64::from(ends_line);
        }
        if let Some(log) = &mut self.spill_log {
            log.file.write_all(bytes).await?;
            if self.managed.is_some() {
                log.file.flush().await?;
            }
        } else if self.raw_limit_exceeded() || self.decoded_limit_exceeded(bytes) {
            self.start_spill(bytes).await?;
        }
        self.tail.0.lock().unwrap().append(bytes);
        if let Some(managed) = &self.managed {
            managed.changes.send_replace(());
        }
        Ok(())
    }

    fn decoded_limit_exceeded(&mut self, bytes: &[u8]) -> bool {
        self.decoded_bytes += String::from_utf8_lossy(bytes).len();
        if self.decoded_bytes <= MAX_OUTPUT_BYTES {
            return false;
        }
        // Chunks from separate pipes can complete a code point in the merged stream.
        let mut merged = self.tail.0.lock().unwrap().bytes.clone();
        merged.extend_from_slice(bytes);
        self.decoded_bytes = String::from_utf8_lossy(&merged).len();
        self.decoded_bytes > MAX_OUTPUT_BYTES
    }

    async fn start_spill(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let mut initial = self.tail.0.lock().unwrap().bytes.clone();
        initial.extend_from_slice(bytes);
        let (file, mut pending) = tokio::task::spawn_blocking(move || {
            use std::io::Write;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;

            let path = std::env::temp_dir().join(format!("phi-bash-{}.log", uuid::Uuid::new_v4()));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(&path)?;
            let pending = PendingSpill(Some(path));
            file.write_all(&initial)?;
            Ok::<_, std::io::Error>((file, pending))
        })
        .await??;
        let path = pending.0.take().expect("new spill owns its path");
        let file = tokio::fs::File::from_std(file);
        if let Some(notify) = self
            .managed
            .as_mut()
            .and_then(|output| output.on_spill.take())
        {
            notify(path.clone());
        }
        self.spill_log = Some(SpillLog { file, path });
        Ok(())
    }

    fn total_lines(&self) -> u64 {
        self.newlines + u64::from(self.last_byte.is_some_and(|byte| byte != b'\n'))
    }

    fn raw_limit_exceeded(&self) -> bool {
        self.total_bytes > MAX_OUTPUT_BYTES as u64 || self.total_lines() > MAX_OUTPUT_LINES as u64
    }

    fn result_preview(&self) -> (String, Option<ToolOutputTruncation>) {
        let (mut decoded, partial_head) = {
            let tail = self.tail.0.lock().unwrap();
            let bytes = tail.bytes.as_slice();
            if !self.raw_limit_exceeded() {
                let text = String::from_utf8_lossy(bytes);
                if text.len() <= MAX_OUTPUT_BYTES {
                    return (text.into_owned(), None);
                }
            }
            let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
            let start = TailBytes::tail_start(body);
            let partial_head = start > 0 && body[start - 1] != b'\n';
            (
                String::from_utf8_lossy(&body[start..]).into_owned(),
                partial_head,
            )
        };
        let line_start = decoded
            .rmatch_indices('\n')
            .nth(MAX_OUTPUT_LINES - 1)
            .map_or(0, |(index, _)| index + 1);
        let byte_start = decoded.ceil_char_boundary(decoded.len().saturating_sub(MAX_OUTPUT_BYTES));
        let mut start = line_start.max(byte_start);
        let partial_line = if start == 0 {
            partial_head
        } else {
            decoded.as_bytes()[start - 1] != b'\n'
        };
        let next_line = partial_line.then(|| decoded[start..].find('\n')).flatten();
        if let Some(newline) = next_line {
            start += newline + 1;
        }
        decoded.drain(..start);
        let retained_lines = decoded.split('\n').count();
        let truncation = if partial_line && next_line.is_none() {
            ToolOutputTruncation::PartialLine {
                limit: MAX_OUTPUT_BYTES,
                retained_bytes: decoded.len(),
                original_bytes: self.last_line_decoded_bytes,
            }
        } else if retained_lines == MAX_OUTPUT_LINES && self.total_lines() > MAX_OUTPUT_LINES as u64
        {
            ToolOutputTruncation::Lines {
                limit: MAX_OUTPUT_LINES,
                retained_lines,
            }
        } else {
            ToolOutputTruncation::Bytes {
                limit: MAX_OUTPUT_BYTES,
                retained_lines,
            }
        };
        (decoded, Some(truncation))
    }

    async fn finish_capture(
        &mut self,
    ) -> std::io::Result<(String, Option<ToolOutputTruncation>, Option<PathBuf>)> {
        let (mut text, truncation) = self.result_preview();
        if truncation.is_some() && self.spill_log.is_none() {
            self.start_spill(&[]).await?;
        }
        let full_output_path = if let Some(mut log) = self.spill_log.take() {
            log.file.flush().await?;
            Some(log.path)
        } else {
            None
        };
        if let (Some(truncation), Some(path)) = (truncation, &full_output_path) {
            if text.is_empty() {
                text.push_str("(no output)");
            }
            text.push_str(&truncation_notice(truncation, self.total_lines(), path));
        }
        Ok((text, truncation, full_output_path))
    }

    async fn finish(mut self, exit_code: i32) -> std::io::Result<(String, ToolOutputDetails)> {
        let (mut text, truncation, full_output_path) = self.finish_capture().await?;
        if text.is_empty() {
            text.push_str("(no output)");
        }
        let details = ToolOutputDetails {
            total_bytes: self.total_bytes,
            total_lines: self.total_lines(),
            truncation,
            full_output_path,
            exit_code,
        };
        if let Some(suffix) = details.bash_exit_suffix() {
            text.push_str(&suffix);
        }
        Ok((text, details))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::permission::PermissionConfig;
    use crate::permission::checker::PermissionChecker;

    #[test]
    fn bash_arguments_separate_execution_and_completion_policy() {
        use crate::harness::instance::bash::BashCompletion;

        let tool = BashTool::new(None, Sandbox::new(false, "/tmp").unwrap());
        let parameters = tool.parameters();
        assert!(parameters["properties"].get("run_in_background").is_none());
        assert!(parameters["properties"].get("background").is_some());
        assert_eq!(
            parameters["properties"]["completion"]["enum"],
            serde_json::json!(["passive", "resume"])
        );
        let defaults: BashArgs =
            serde_json::from_value(serde_json::json!({"command": "true"})).unwrap();
        assert!(!defaults.background.unwrap_or(false));
        assert_eq!(defaults.completion, BashCompletion::Resume);
        for background in [false, true] {
            for (completion, expected) in [
                ("passive", BashCompletion::Passive),
                ("resume", BashCompletion::Resume),
            ] {
                let args: BashArgs = serde_json::from_value(serde_json::json!({
                    "command": "true", "background": background, "completion": completion,
                }))
                .unwrap();
                assert_eq!(args.background, Some(background));
                assert_eq!(args.completion, expected);
            }
        }
        for invalid in [
            serde_json::json!({"command": "true", "run_in_background": true}),
            serde_json::json!({"command": "true", "completion": "notify"}),
        ] {
            assert!(serde_json::from_value::<BashArgs>(invalid).is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interleaved_pipes_preserve_split_utf8() {
        let sandbox = Sandbox::new(false, "/tmp").unwrap();
        let (text, details) = run_command(
            sandbox.wrap_command(
                "printf '\\347\\225'; sleep 0.1; printf 'stderr\\n' >&2; sleep 0.1; printf '\\214\\n'",
            ),
            Some(5),
        )
        .await
        .unwrap();
        assert!(text.contains('界'), "{text:?}");
        assert!(text.contains("stderr\n"));
        assert!(!text.contains('\u{fffd}'));
        assert_eq!(details.total_bytes, 11);
        assert_eq!(details.total_lines, 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn post_exit_output_drains_until_pipes_are_idle() {
        let sandbox = Sandbox::new(false, "/tmp").unwrap();
        let (text, details) = run_command(
            sandbox.wrap_command(
                "(for ((index=0; index<8; index++)); do printf 'tick\\n'; sleep 0.04; done) &",
            ),
            Some(5),
        )
        .await
        .unwrap();
        assert_eq!(text.lines().count(), 8);
        assert_eq!(details.total_lines, 8);
        let (text, _) = tokio::time::timeout(
            Duration::from_secs(2),
            run_command(sandbox.wrap_command("sleep 10 & printf '%s' \"$!\""), None),
        )
        .await
        .unwrap()
        .unwrap();
        let pid: i32 = text.parse().unwrap();
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_and_timeout_kill_command_descendants() {
        for cancel in [true, false] {
            let root = std::path::Path::new("/tmp")
                .join(format!("phi-bash-cancel-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            let sandbox = Sandbox::new(false, &root).unwrap();
            let task = tokio::spawn(async move {
                run_command(
                    sandbox.wrap_command(
                        "printf ready > ready; (sleep 1.4; printf leaked > leaked) & wait",
                    ),
                    Some(1),
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                while !root.join("ready").exists() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            if cancel {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
                tokio::time::sleep(Duration::from_millis(1_500)).await;
            } else {
                assert!(
                    task.await
                        .unwrap()
                        .unwrap_err()
                        .to_string()
                        .contains("timed out")
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            assert!(!root.join("leaked").exists());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_preserves_pending_spill_bytes() {
        let (changes, mut changed) = tokio::sync::watch::channel(());
        let (spill, spilled) = tokio::sync::oneshot::channel();
        let (cancel, cancelled) = tokio::sync::watch::channel(None);
        let output = ManagedBashOutput {
            tail: BashOutputTail::default(),
            changes,
            on_spill: Some(Box::new(move |path| {
                let _ = spill.send(path);
            })),
        };
        let sandbox = Sandbox::new(false, "/tmp").unwrap();
        let command = sandbox.wrap_command(
            "for ((line=0; line<2001; line++)); do printf 'row\\n'; done; printf 'marker\\347\\225'; sleep 30",
        );
        let tail = output.tail.clone();
        let worker = tokio::spawn(run_managed_bash(command, output, || {}, cancelled));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !tail.text().ends_with("marker") {
                changed.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        cancel.send_replace(Some("test cancellation".into()));
        let BashRunEnd::Stopped { reason, output } = worker.await.unwrap().unwrap() else {
            panic!("expected stopped Bash");
        };
        let path = spilled.await.unwrap();
        let bytes = tokio::fs::read(&path).await.unwrap();
        tokio::fs::remove_file(&path).await.unwrap();
        assert!(bytes.ends_with(b"marker\xe7\x95"));
        assert!(output.contains("marker\u{fffd}"), "{output}");
        assert!(output.contains(path.to_str().unwrap()), "{output}");
        assert_eq!(reason, "test cancellation");
        assert!(!output.contains(&reason));
    }

    #[test]
    fn clipped_tail_keeps_invalid_bytes() {
        let mut tail = TailBytes::default();
        tail.append(&vec![0x80; MAX_OUTPUT_BYTES + 1]);
        assert_eq!(tail.text(), "\u{fffd}".repeat(MAX_OUTPUT_BYTES));
    }

    #[tokio::test]
    async fn permission_checks_original_and_final_commands() {
        let config = PermissionConfig::try_from_value(serde_json::json!({
            "bash": {"git push **": "ask", "echo rewritten": "allow", "echo blocked": "deny"}
        }))
        .unwrap();
        let checker = PermissionChecker::new(&config, None);
        let permission = PermissionRuntime::new(Arc::new(Mutex::new(checker)));
        let tool = BashTool::new(
            Some(permission),
            Sandbox::new(false, std::env::temp_dir()).unwrap(),
        );

        let mut context = rig::tool::ToolContext::new();
        let rewritten = tool.call(
            &mut context,
            BashArgs {
                command: "echo rewritten".to_string(),
                timeout: None,
                background: None,
                completion: Default::default(),
            },
        );
        let error = crate::core::interaction::with_original_bash_command(
            Some("git push main".to_string()),
            rewritten,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("non-interactive"));

        let error = tool
            .call(
                &mut context,
                BashArgs {
                    command: "echo blocked".to_string(),
                    timeout: None,
                    background: None,
                    completion: Default::default(),
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Permission denied"));
    }

    #[tokio::test]
    async fn output_limit_rejects_growth_before_writing_more_bytes() {
        let mut output = OutputAccumulator::new();
        output.byte_limit = Some(4);
        output.append(b"1234").await.unwrap();
        assert!(
            output
                .append(b"5")
                .await
                .unwrap_err()
                .to_string()
                .contains("disk limit")
        );
        assert_eq!(output.total_bytes, 4);
        assert_eq!(output.tail.text(), "1234");
    }

    #[test]
    fn batched_tail_matches_exact_suffix() {
        let text = "界🙂x".repeat(MAX_TAIL_BUFFER_BYTES / 2);
        for chunk_size in [127, 8_192, MAX_OUTPUT_BYTES, text.len()] {
            let mut tail = TailBytes::default();
            let mut received = 0;
            for chunk in text.as_bytes().chunks(chunk_size) {
                tail.append(chunk);
                received += chunk.len();
                let start = text.ceil_char_boundary(received.saturating_sub(MAX_OUTPUT_BYTES));
                let expected = String::from_utf8_lossy(&text.as_bytes()[start..received]);
                assert_eq!(tail.text(), expected);
                assert!(tail.bytes.len() <= MAX_TAIL_BUFFER_BYTES);
            }
        }
    }

    #[tokio::test]
    async fn chunk_boundaries_preserve_utf8_and_exact_spilled_bytes() {
        let text = format!("{}\nend\n", "界🙂".repeat(MAX_OUTPUT_BYTES / 7 + 1));
        for chunk_size in [7, 127, 8_192, text.len()] {
            let mut output = OutputAccumulator::new();
            let mut pending = Vec::new();
            for chunk in text.as_bytes().chunks(chunk_size) {
                output.append_pipe(chunk, &mut pending).await.unwrap();
            }
            output.append(&pending).await.unwrap();
            let (preview, details) = output.finish(0).await.unwrap();
            assert_eq!(details.strip_truncation_notice(&preview), Some("end"));
            assert_eq!(details.total_bytes, text.len() as u64);
            assert_eq!(details.total_lines, 2);
            let path = details.full_output_path.unwrap();
            assert_eq!(tokio::fs::read(&path).await.unwrap(), text.as_bytes());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    tokio::fs::metadata(&path)
                        .await
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
            tokio::fs::remove_file(path).await.unwrap();
        }
    }

    #[tokio::test]
    async fn preview_keeps_maximal_final_line_suffix() {
        let oversized_line = "界".repeat(MAX_OUTPUT_BYTES * 2 / "界".len());
        let exact_line = "x".repeat(MAX_OUTPUT_BYTES);
        for (text, expected, notice) in [
            (
                format!("earlier log\n{oversized_line}\n"),
                &oversized_line
                    [oversized_line.ceil_char_boundary(oversized_line.len() - MAX_OUTPUT_BYTES)..],
                "Showing last 50.0KB of line 2 (line is 100.0KB)",
            ),
            (
                format!("earlier log\n{exact_line}\n"),
                exact_line.as_str(),
                "Showing lines 2-2 of 2 (50.0KB limit)",
            ),
        ] {
            let mut output = OutputAccumulator::new();
            let mut pending = Vec::new();
            for chunk in text.as_bytes().chunks(PIPE_BUFFER_BYTES) {
                output.append_pipe(chunk, &mut pending).await.unwrap();
            }
            let (preview, details) = output.finish(0).await.unwrap();
            tokio::fs::remove_file(details.full_output_path.as_ref().unwrap())
                .await
                .unwrap();
            assert_eq!(details.strip_truncation_notice(&preview), Some(expected));
            assert!(preview.contains(notice), "{}", &preview[expected.len()..]);
        }
    }

    #[tokio::test]
    async fn byte_truncation_reports_original_line_range() {
        let mut output = OutputAccumulator::new();
        let line = "x".repeat(MAX_OUTPUT_BYTES / 10 - "\n".len());
        let text = format!("{line}\n").repeat(27);
        output.append(text.as_bytes()).await.unwrap();
        let (result, details) = output.finish(1).await.unwrap();
        let path = details.full_output_path.as_ref().unwrap();
        tokio::fs::remove_file(path).await.unwrap();
        let notice = format!(
            "[Showing lines 18-27 of 27 (50.0KB limit). Full output: {}]",
            path.display()
        );
        let ending = format!("\n\n{notice}\n\nCommand exited with code 1");
        assert_eq!(result.strip_suffix(&ending).unwrap().lines().count(), 10);
        assert!(details.strip_truncation_notice(&result).is_none());
    }

    #[tokio::test]
    async fn preview_limits_spill_exact_original_bytes() {
        let mut invalid_utf8 = vec![0xff; MAX_OUTPUT_BYTES / 2];
        invalid_utf8.extend_from_slice(&[0xe7, 0x95]);
        let invalid_truncation = Some(ToolOutputTruncation::PartialLine {
            limit: MAX_OUTPUT_BYTES,
            retained_bytes: MAX_OUTPUT_BYTES / '\u{fffd}'.len_utf8() * '\u{fffd}'.len_utf8(),
            original_bytes: ((MAX_OUTPUT_BYTES / 2 + 1) * '\u{fffd}'.len_utf8()) as u64,
        });
        let mut long_first_line = vec![b'x'; MAX_OUTPUT_BYTES];
        long_first_line.resize(MAX_OUTPUT_BYTES + MAX_OUTPUT_LINES + 1, b'\n');
        for (bytes, truncation) in [
            (vec![b'x'; MAX_OUTPUT_BYTES], None),
            (
                vec![b'x'; MAX_OUTPUT_BYTES + 1],
                Some(ToolOutputTruncation::PartialLine {
                    limit: MAX_OUTPUT_BYTES,
                    retained_bytes: MAX_OUTPUT_BYTES,
                    original_bytes: MAX_OUTPUT_BYTES as u64 + 1,
                }),
            ),
            (invalid_utf8, invalid_truncation),
            (vec![b'\n'; MAX_OUTPUT_LINES], None),
            (
                vec![b'\n'; MAX_OUTPUT_LINES + 1],
                Some(ToolOutputTruncation::Lines {
                    limit: MAX_OUTPUT_LINES,
                    retained_lines: MAX_OUTPUT_LINES,
                }),
            ),
            (
                long_first_line,
                Some(ToolOutputTruncation::Lines {
                    limit: MAX_OUTPUT_LINES,
                    retained_lines: MAX_OUTPUT_LINES,
                }),
            ),
        ] {
            let mut output = OutputAccumulator::new();
            let mut pending = Vec::new();
            output.append_pipe(&bytes, &mut pending).await.unwrap();
            assert_eq!(output.spill_log.is_some(), truncation.is_some());
            output.append(&pending).await.unwrap();
            let (preview, details) = output.finish(0).await.unwrap();
            assert_eq!(details.truncation, truncation);
            if truncation.is_some() {
                let path = details.full_output_path.as_ref().unwrap();
                assert!(
                    details.strip_truncation_notice(&preview).unwrap().len() <= MAX_OUTPUT_BYTES
                );
                assert_eq!(tokio::fs::read(path).await.unwrap(), bytes);
                tokio::fs::remove_file(path).await.unwrap();
            } else {
                assert!(details.full_output_path.is_none());
                assert_eq!(preview.as_bytes(), bytes);
            }
        }
    }
}
