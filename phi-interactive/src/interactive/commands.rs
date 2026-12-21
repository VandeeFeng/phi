use super::state::{MenuKind, PickerKind, PickerState, UiState};
use phi_tui::{BlockStatus, NotifyKind, SelectItem};

use std::process::Stdio;

use phi_sdk::agent_instance::{
    AgentInstanceError, AgentInstanceId, BashExecution, BashMode, BashStatus,
};
use phi_sdk::tools::ToolOutputDetails;
use tokio::task::JoinSet;

use super::{MemoryAdministration, MemoryNotice};
use crate::commands::MemoryCheckOptions;
use crate::config::McpAuthDiagnostics;
use crate::runtime::attachment::AgentAttachment;

type ShellCompletion = (
    AgentInstanceId,
    String,
    Result<(String, ToolOutputDetails), AgentInstanceError>,
);

pub(super) struct ShellCommands {
    executable: std::ffi::OsString,
    completions: JoinSet<ShellCompletion>,
}

pub(super) fn shell_command(input: &str) -> Option<&str> {
    input.trim_start().strip_prefix(['!', '！']).map(str::trim)
}

impl Default for ShellCommands {
    fn default() -> Self {
        Self {
            executable: std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into()),
            completions: JoinSet::new(),
        }
    }
}

impl ShellCommands {
    pub(super) async fn execute(
        &mut self,
        command: &str,
        display: &str,
        state: &mut UiState,
        attachment: &AgentAttachment,
    ) {
        if command.is_empty() {
            state.notify(NotifyKind::Warning, "empty shell command");
            return;
        }
        if state.features.extensions
            && let Ok(Some(reason)) = attachment.extension_before_command(display).await
        {
            state.notify(NotifyKind::Warning, reason);
            let _ = attachment.extension_after_command(display, true).await;
            return;
        }
        match attachment
            .start_shell(self.executable.clone(), command.into())
            .await
        {
            Ok(run) => {
                let owner = attachment.id().clone();
                let id = run.execution.id.clone();
                state.conversation.project_shell_block(&id, command);
                state.shell_foreground = true;
                let display = display.to_owned();
                let attachment = attachment.clone();
                let extensions = state.features.extensions;
                self.completions.spawn(async move {
                    let result = run.wait().await;
                    if extensions {
                        let _ = attachment.extension_after_command(&display, true).await;
                    }
                    (owner, id, result)
                });
            }
            Err(error) => {
                state.notify(NotifyKind::Error, error.to_string());
                if state.features.extensions {
                    let _ = attachment.extension_after_command(display, true).await;
                }
            }
        }
    }

    pub(super) fn poll(&mut self, attachment: &AgentAttachment, state: &mut UiState) -> bool {
        if self.completions.is_empty() {
            state.shell_foreground = false;
            return false;
        }
        let mut changed = false;
        state.shell_foreground = foreground_shell(attachment).is_some();
        while let Some(result) = self.completions.try_join_next() {
            let Ok((owner, id, result)) = result else {
                continue;
            };
            if &owner != attachment.id() {
                continue;
            }
            let Some(block) = state.conversation.shell_block(&id) else {
                continue;
            };
            match result {
                Ok((output, details)) => state.conversation.set_tool_output(
                    block,
                    &output,
                    BlockStatus::Success,
                    Some(&details),
                ),
                Err(error) => state.conversation.set_tool_output(
                    block,
                    &error.to_string(),
                    BlockStatus::Error,
                    None,
                ),
            }
            changed = true;
        }
        changed
    }

    pub(super) async fn stop_foreground(
        &self,
        attachment: &AgentAttachment,
        state: &mut UiState,
    ) -> bool {
        let Some(execution) = foreground_shell(attachment) else {
            return false;
        };
        if let Err(error) = attachment.stop_bash(&execution.id).await {
            state.notify(NotifyKind::Error, error.to_string());
        }
        true
    }
}

fn foreground_shell(attachment: &AgentAttachment) -> Option<BashExecution> {
    attachment
        .snapshot()
        .bash_executions
        .into_iter()
        .rfind(|execution| {
            execution.is_shell()
                && execution.mode == BashMode::Foreground
                && execution.status == BashStatus::Running
        })
}

pub(super) fn handle_mcp_auth_command(
    server: Result<String, crate::commands::CommandUsage>,
    diagnostics: &McpAuthDiagnostics,
    state: &mut UiState,
) {
    let message = match server {
        Ok(name) => diagnostics.diagnostic(&name),
        Err(usage) => format!("Usage: {usage}"),
    };
    state.notify(NotifyKind::Error, message);
}

fn project_memory_notice(state: &mut UiState, notice: MemoryNotice) {
    match notice {
        MemoryNotice::Warning { message } => state.notify(NotifyKind::Warning, message),
        MemoryNotice::Info { message } => state.notify(NotifyKind::Info, message),
    }
}

pub(super) fn handle_memory_check_command(
    options: &MemoryCheckOptions,
    memory: &MemoryAdministration,
    state: &mut UiState,
) {
    for notice in memory.check(options) {
        project_memory_notice(state, notice);
    }
}

pub(super) fn handle_memory_refresh_command(memory: &MemoryAdministration, state: &mut UiState) {
    project_memory_notice(state, memory.refresh());
}

pub(super) fn handle_memory_review_command(
    limit: usize,
    memory: &MemoryAdministration,
    state: &mut UiState,
) {
    match memory.review(limit) {
        Ok(review) => super::overlays::open_memory_review(
            state,
            super::components::panel::memory::MemoryReviewState::new(review),
        ),
        Err(error) => state.notify(NotifyKind::Error, format!("{error:#}")),
    }
}

#[derive(Default)]
pub(super) struct Authentication {
    task: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    prompts: Option<tokio::sync::mpsc::UnboundedReceiver<phi_sdk::providers::LoginPrompt>>,
}

impl Drop for Authentication {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Authentication {
    pub(super) async fn execute(&mut self, provider: &str, state: &mut UiState) {
        if let Err(error) = crate::security::ensure_local_authentication() {
            state.notify(NotifyKind::Error, error.to_string());
            return;
        }
        if self.task.is_some() {
            state.notify(NotifyKind::Warning, "OAuth login is already in progress");
            return;
        }
        if provider.is_empty() {
            state.open_picker(
                MenuKind::Other,
                PickerState::with_kind(
                    PickerKind::Login,
                    "select login provider",
                    vec![
                        SelectItem::with_label("login:openai", "OpenAI", "API key"),
                        SelectItem::with_label(
                            "login:openai-codex",
                            "OpenAI Codex",
                            "Subscription",
                        ),
                    ],
                ),
            );
            state.runtime.request_render();
            return;
        }
        if provider == "openai" {
            state.notify(
                NotifyKind::Info,
                "OpenAI uses API keys; configure OPENAI_API_KEY.",
            );
            return;
        }
        if provider != "openai-codex" {
            state.notify(
                NotifyKind::Warning,
                format!("unsupported login provider: {provider}"),
            );
            return;
        }

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let provider = provider.to_string();
        self.prompts = Some(rx);
        self.task = Some(tokio::spawn(async move {
            phi_sdk::providers::login_chatgpt_browser(&provider, move |prompt| {
                let _ = tx.send(prompt);
            })
            .await
        }));
    }

    pub(super) async fn poll(&mut self, state: &mut UiState) -> bool {
        let mut changed = false;
        if let Some(prompts) = &mut self.prompts {
            while let Ok(prompt) = prompts.try_recv() {
                match prompt {
                    phi_sdk::providers::LoginPrompt::Browser { url, launched } => {
                        let message = if launched {
                            format!("Complete sign-in in your browser.\nIf needed, open: {url}")
                        } else {
                            format!("Browser could not be opened. Open this URL to sign in:\n{url}")
                        };
                        state.notify(NotifyKind::Info, message);
                    }
                    phi_sdk::providers::LoginPrompt::BrowserUnavailable { reason } => {
                        state.notify(
                            NotifyKind::Warning,
                            format!("Browser callback unavailable; using a device code: {reason}"),
                        );
                    }
                    phi_sdk::providers::LoginPrompt::DeviceCode { url, code } => {
                        show_chatgpt_device_code(state, &url, &code).await;
                    }
                }
                changed = true;
            }
        }
        if self.task.as_ref().is_some_and(|task| task.is_finished()) {
            let task = self.task.take().unwrap();
            self.prompts = None;
            report_login_result(state, task.await);
            changed = true;
        }
        changed
    }
}

fn report_login_result(
    state: &mut UiState,
    result: Result<anyhow::Result<()>, tokio::task::JoinError>,
) {
    match result {
        Ok(Ok(())) => state.notify(NotifyKind::Info, "OpenAI Codex authorized for 30 days"),
        Ok(Err(error)) => state.notify(NotifyKind::Error, format!("login failed: {error}")),
        Err(error) => state.notify(NotifyKind::Error, format!("login task failed: {error}")),
    }
}

async fn show_chatgpt_device_code(state: &mut UiState, url: &str, code: &str) {
    state.notify(
        NotifyKind::Info,
        format!("Open this URL: {url}\nEnter code: {code}"),
    );
    if let Err(error) = open_browser(url).await {
        state.notify(
            NotifyKind::Warning,
            format!("failed to open browser: {error}"),
        );
    }
}

async fn open_browser(url: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = tokio::process::Command::new("open");
    #[cfg(target_os = "linux")]
    let mut command = tokio::process::Command::new("xdg-open");
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = tokio::process::Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command
    };

    #[cfg(not(target_os = "windows"))]
    command.arg(url);

    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn remote_login_is_rejected_before_picker_or_auth_effects() {
        use clap::Parser;
        const CHILD_FLAG: &str = "PHI_TEST_REMOTE_LOGIN";
        if std::env::var_os(CHILD_FLAG).is_none() {
            let root =
                std::env::temp_dir().join(format!("phi-login-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "interactive::commands::tests::remote_login_is_rejected_before_picker_or_auth_effects",
                    "--nocapture",
                ])
                .env(CHILD_FLAG, "1")
                .env("PHI_CONFIG_DIR", root.join("config"))
                .env("PHI_AUTH_DIR", root.join("auth"))
                .current_dir(&root)
                .output()
                .unwrap();
            std::fs::remove_dir_all(root).unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let cli = crate::cli::Cli::parse_from(["phi", "--rpc"]);
        crate::security::initialize(&cli).unwrap();
        crate::security::initialize_file_trust(true).unwrap();
        let mut state = super::UiState::default();
        let mut authentication = super::Authentication::default();
        authentication.execute("", &mut state).await;
        assert!(
            state.picker.is_none(),
            "remote participation must reject the login picker"
        );
        authentication.execute("openai-codex", &mut state).await;
        assert!(authentication.task.is_none());
        assert!(!crate::config::settings::auth_dir().exists());
        #[cfg(target_os = "linux")]
        assert_remote_auth_state_is_protected().await;
    }

    #[cfg(target_os = "linux")]
    async fn assert_remote_auth_state_is_protected() {
        use clap::Parser;
        let auth_dir = crate::config::settings::auth_dir();
        std::fs::create_dir_all(&auth_dir).unwrap();
        let path = auth_dir.join("openai-codex.json");
        std::fs::write(&path, "canonical-auth-state").unwrap();
        let settings = crate::config::settings::settings_file_path();
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, "{}").unwrap();
        let cli = crate::cli::Cli::parse_from(["phi", "--yolo", "--rpc"]);
        let settings = crate::config::Settings {
            sandbox: Some(crate::config::SandboxConfig {
                enabled: Some(false),
                whitelist: vec![auth_dir],
                ..Default::default()
            }),
            ..Default::default()
        };
        let sandbox =
            crate::security::execution_sandbox(&cli, &settings, &std::env::current_dir().unwrap())
                .unwrap();
        let output = sandbox
            .wrap_program(
                "sh",
                &[
                    "-c".into(),
                    "printf overwritten > \"$1\"".into(),
                    "probe".into(),
                    path.display().to_string(),
                ],
            )
            .output()
            .await
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "canonical-auth-state"
        );
        let output = sandbox
            .wrap_command("printf public > public.txt")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read_to_string("public.txt").unwrap(), "public");
    }

    #[test]
    fn mcp_auth_notice_uses_declared_usage() {
        use crate::commands::{BuiltinCommand, CommandInvocation, CommandRegistry};

        let registry = CommandRegistry::new(&[]);
        let declarations = registry.declarations(Vec::new(), &Default::default());
        let declaration = declarations
            .iter()
            .find(|command| command.name == "mcp-auth")
            .unwrap();
        let Some(CommandInvocation::Builtin {
            command: BuiltinCommand::McpAuth(server),
        }) = registry.resolve("/mcp-auth").unwrap()
        else {
            panic!("expected MCP auth diagnostic");
        };
        assert!(server.is_err());
        let mut state = super::UiState::default();
        let diagnostics = super::McpAuthDiagnostics::new(&Default::default());

        super::handle_mcp_auth_command(server, &diagnostics, &mut state);

        let expected = format!(
            "Usage: /{} {}",
            declaration.name,
            declaration.arguments.as_ref().unwrap().usage
        );
        assert!(matches!(
            &state.conversation.blocks.last().unwrap().block.body,
            phi_tui::BlockBody::Notify(notice) if notice.message == expected
        ));
    }

    #[tokio::test]
    async fn browser_prompts_are_projected_without_waiting_for_login() {
        use phi_sdk::providers::LoginPrompt;

        let mut state = super::UiState::default();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut authentication = super::Authentication {
            task: Some(tokio::spawn(std::future::pending())),
            prompts: Some(receiver),
        };
        for (prompt, expected) in [
            (
                LoginPrompt::Browser {
                    url: "https://example.invalid/sign-in".into(),
                    launched: true,
                },
                "Complete sign-in in your browser.",
            ),
            (
                LoginPrompt::Browser {
                    url: "https://example.invalid/manual".into(),
                    launched: false,
                },
                "Browser could not be opened.",
            ),
            (
                LoginPrompt::BrowserUnavailable {
                    reason: "ports occupied".into(),
                },
                "Browser callback unavailable; using a device code: ports occupied",
            ),
        ] {
            sender.send(prompt).unwrap();
            assert!(authentication.poll(&mut state).await);
            assert!(matches!(
                &state.conversation.blocks.last().unwrap().block.body,
                phi_tui::BlockBody::Notify(notice) if notice.message.contains(expected)
            ));
            assert!(!authentication.task.as_ref().unwrap().is_finished());
        }
        assert!(!authentication.poll(&mut state).await);
    }

    #[tokio::test]
    async fn dropping_authentication_cancels_the_login_task() {
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        let authentication = super::Authentication {
            task: Some(tokio::spawn(async move {
                let _sender = sender;
                std::future::pending().await
            })),
            prompts: None,
        };
        drop(authentication);
        assert!(receiver.await.is_err());
    }

    #[tokio::test]
    async fn login_completion_is_observed_without_blocking_the_ui() {
        let mut state = super::UiState::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut authentication = super::Authentication {
            task: Some(tokio::spawn(async move {
                rx.await?;
                Ok(())
            })),
            prompts: None,
        };
        assert!(!authentication.poll(&mut state).await);
        state = super::UiState::default();
        authentication.execute("", &mut state).await;
        assert!(state.picker.is_none());
        assert!(matches!(
            &state.conversation.blocks.last().unwrap().block.body,
            phi_tui::BlockBody::Notify(notice)
                if notice.message == "OAuth login is already in progress"
        ));
        tx.send(()).unwrap();
        while !authentication.task.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        assert!(authentication.poll(&mut state).await);
        assert!(authentication.task.is_none());
        assert!(!authentication.poll(&mut state).await);
    }
}
