mod cli;
mod commands;
mod config;
mod interactive;
mod logging;
mod resources;
mod rpc;
mod runtime;
mod security;
mod session;

use std::path::PathBuf;
use std::sync::Arc;

use config::settings;
use phi_sdk::extension::mcp::McpClientManager;
use phi_sdk::lifecycle::SessionEndReason;
#[cfg(test)]
use runtime::AgentBuildOptions;

async fn ensure_model_catalog(
    catalog: &phi_sdk::models::ModelCatalog,
    store_path: &std::path::Path,
    store_existed: bool,
) -> anyhow::Result<()> {
    if !catalog.requires_bootstrap() {
        return Ok(());
    }
    if catalog.offline() {
        catalog.bootstrap_default().await?;
        return Ok(());
    }
    if store_existed {
        eprintln!("Rebuilding model catalog because the local cache is incomplete or invalid.");
    } else {
        eprintln!("Initializing model catalog on the first Phi run.");
    }
    eprintln!("This cache powers model selection, capabilities, limits, and cost estimates.");
    eprintln!("Downloading model metadata from OpenAI Codex, models.dev, and OpenRouter...");
    let result = catalog.bootstrap_default().await?;
    let model_count = catalog
        .provider_ids()
        .iter()
        .map(|provider| catalog.model_ids(provider).len())
        .sum::<usize>();
    eprintln!(
        "Created {} with {model_count} models from {}.",
        store_path.display(),
        result.updated.join(" and ")
    );
    Ok(())
}

enum Request<'a> {
    Config {
        local: bool,
    },
    List,
    ManageGateway {
        action: &'a cli::GatewayCommand,
        port: Option<u16>,
    },
    GatewayTui,
    WebClient,
    Local(LocalMode),
}

enum LocalMode {
    Interactive,
    Print,
    Rpc,
    Gateway { port: Option<u16> },
}

impl<'a> From<&'a cli::Cli> for Request<'a> {
    fn from(cli: &'a cli::Cli) -> Self {
        match &cli.command {
            Some(cli::Command::Config { local, .. }) => Self::Config { local: *local },
            Some(cli::Command::List) => Self::List,
            Some(cli::Command::Gateway {
                action: Some(action),
                port,
            }) => Self::ManageGateway {
                action,
                port: *port,
            },
            Some(cli::Command::Gateway { action: None, port }) => {
                Self::Local(LocalMode::Gateway { port: *port })
            }
            None if cli.gateway => Self::GatewayTui,
            None if cli.web => Self::WebClient,
            None if cli.rpc => Self::Local(LocalMode::Rpc),
            None if cli.print => Self::Local(LocalMode::Print),
            None => Self::Local(LocalMode::Interactive),
        }
    }
}

fn main() -> anyhow::Result<()> {
    let cli = cli::parse()?;
    // Share directory overrides between the application and SDK.
    for (key, directory) in [
        ("PHI_CONFIG_DIR", &cli.config_dir),
        ("PHI_SESSION_DIR", &cli.session_dir),
    ] {
        if let Some(directory) = directory {
            let root = resolve_directory(directory)
                .map_err(|error| anyhow::anyhow!("{}: {error}", directory.display()))?;
            // SAFETY: Still single-threaded, before starting Tokio or any services.
            unsafe { std::env::set_var(key, root) };
        }
    }
    run(cli)
}

fn resolve_directory(path: &std::path::Path) -> std::io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    // Resolve through the last `..`, leaving a potentially nonexistent suffix alone.
    let Some(prefix) = absolute
        .ancestors()
        .find(|path| path.components().next_back() == Some(std::path::Component::ParentDir))
    else {
        return Ok(absolute);
    };
    let suffix = absolute.strip_prefix(prefix).expect("path ancestor");
    Ok(prefix.canonicalize()?.join(suffix))
}

#[tokio::main(flavor = "current_thread")]
async fn run(cli: cli::Cli) -> anyhow::Result<()> {
    if matches!(
        cli.command,
        Some(cli::Command::Config {
            keybindings_schema: true,
            ..
        })
    ) {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        serde_json::to_writer_pretty(&mut out, &interactive::keybindings_schema())?;
        writeln!(out)?;
        return Ok(());
    }
    let startup_dir = std::env::current_dir()?;
    if let Some(warning) = cli.thinking_warning() {
        eprintln!("{warning}");
    }
    let log_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,rig=off,rmcp=off"));
    tracing::subscriber::set_global_default(logging::subscriber(
        cli.log_file.as_deref(),
        log_filter,
    )?)?;
    security::initialize(&cli)?;
    match Request::from(&cli) {
        Request::Config { local } => cli::config::run(local),
        Request::List => cli::list::run(&startup_dir),
        Request::ManageGateway { action, port } => {
            anyhow::ensure!(
                port.is_none(),
                "--port applies only when starting the gateway"
            );
            cli::web::manage(action).await
        }
        Request::GatewayTui => interactive::run_gateway(&cli).await,
        Request::WebClient => cli::web::open_client(&startup_dir).await,
        Request::Local(mode) => {
            if matches!(mode, LocalMode::Gateway { .. })
                && let Some(view) = cli::web::existing().await?
            {
                println!("Phi web: {}", view.url());
                return Ok(());
            }
            run_local(cli, startup_dir, mode).await
        }
    }
}

async fn run_local(cli: cli::Cli, startup_dir: PathBuf, mode: LocalMode) -> anyhow::Result<()> {
    let selected_id = if cli.session.is_some() {
        None
    } else if cli.continue_session {
        runtime::SessionManager::recent(&startup_dir, 1)
            .ok()
            .and_then(|sessions| sessions.into_iter().next())
            .map(|summary| summary.id.to_string())
    } else if cli.resume {
        let Some(id) = cli::select_session(&startup_dir)? else {
            eprintln!("No session selected.");
            return Ok(());
        };
        Some(id)
    } else {
        None
    };
    let locator = cli
        .session
        .as_deref()
        .map(runtime::SavedSessionLocator::IdOrPath)
        .or_else(|| selected_id.as_deref().map(runtime::SavedSessionLocator::Id));
    let (saved_session, session_lock) = locator
        .map(runtime::SessionManager::open)
        .transpose()?
        .unzip();
    let working_directory = match &saved_session {
        Some(session) => PathBuf::from(session.working_dir.as_str()),
        None if matches!(mode, LocalMode::Gateway { .. }) => {
            phi_sdk::workspace::expand_home_path("~")
        }
        None => startup_dir.clone(),
    };
    let settings_manager = config::SettingsManager::load_for(&working_directory)?;
    let mut hook_trust = settings_manager.hook_workspace_trust(&working_directory)?;
    if matches!(mode, LocalMode::Interactive) && hook_trust.is_none() {
        let root = phi_sdk::workspace::WorkspaceMeta::discover(&working_directory, None)?
            .root
            .canonicalize()?;
        let decision = interactive::confirm_hook_workspace(&root)?.ok_or_else(|| {
            anyhow::anyhow!("workspace Hook trust cancelled for {}", root.display())
        })?;
        settings_manager.set_hook_workspace_trust(&working_directory, decision)?;
        hook_trust = Some(decision);
    }
    let mut settings = settings_manager.settings();
    security::initialize_file_trust(settings.trust_remote)?;
    if let Some(limit) = settings.activity_cache_limit {
        phi_sdk::extension::memory::set_activity_cache_limit(limit);
    }
    let offline = settings::offline_mode()?;
    let catalog_options = settings::model_catalog_options(offline);
    let store_path = catalog_options.store_path.clone();
    let store_existed = store_path.exists();
    let model_catalog = Arc::new(phi_sdk::models::ModelCatalog::load(catalog_options)?);
    ensure_model_catalog(&model_catalog, &store_path, store_existed).await?;
    let mut startup_warnings: Vec<_> = model_catalog
        .diagnostics()
        .iter()
        .map(|diagnostic| {
            format!(
                "model catalog {}: {}",
                diagnostic.path.display(),
                diagnostic.message
            )
        })
        .collect();
    let (resources, resource_warnings) = runtime::AgentRuntimeAssembler::startup_resources(
        &cli,
        &settings,
        &settings_manager,
        model_catalog.clone(),
        &working_directory,
        hook_trust,
    )
    .await?;
    startup_warnings.extend(resource_warnings);

    let mut session = saved_session.unwrap_or_else(|| {
        runtime::SessionManager::create(
            &cli.resolve_provider(&settings),
            &cli.resolve_model(&settings),
            settings.context_window.unwrap_or(128_000),
            &working_directory,
        )
    });
    if let Some(name) = &cli.name {
        session.name = name.into();
    }

    let mcp_manager = resources.create_mcp_manager(&cli, &settings)?;
    let resources = resources.mcp_manager(mcp_manager.clone());
    let workflows = Arc::new(phi_sdk::workflow::WorkflowRuntime::default());
    let agent_manager = phi_sdk::agent_manager::AgentManager::new();
    let sessions = runtime::SessionBindings::new(agent_manager.clone(), workflows);
    let preparation =
        runtime::RuntimePreparation::new(runtime::AgentRuntimeAssembler::new(resources));
    let cli = Arc::new(cli);
    preparation.enable_subagents(&sessions);
    let models = preparation.initialize(
        &startup_dir,
        cli.clone(),
        settings.clone(),
        settings_manager,
        Vec::new(),
        model_catalog.clone(),
    );
    if matches!(mode, LocalMode::Rpc | LocalMode::Gateway { .. }) {
        for warning in
            runtime::preparation::model_scope_warnings(&cli, &model_catalog, &session.provider)
        {
            eprintln!("{warning}");
        }
        if matches!(mode, LocalMode::Rpc) {
            let session_directory =
                phi_sdk::workspace::session_scope_dir(session.working_dir.as_str());
            session::storage::cleanup_stale_session_locks(&session_directory)?;
        }
        if let Some(manager) = &mcp_manager {
            manager.start().await;
        }
    }

    let prepare_local = |persist, requirement| -> anyhow::Result<_> {
        let activation =
            runtime::session::SessionActivation::new(sessions.clone(), preparation.clone())?;
        let (startup, model_warning) =
            activation.prepare_local_startup(session, persist, session_lock, requirement)?;
        if let Some(warning) = model_warning {
            eprintln!("{warning}");
        }
        let (provider, _) = startup.provider_model();
        for warning in runtime::preparation::model_scope_warnings(&cli, &model_catalog, provider) {
            eprintln!("{warning}");
        }
        Ok((activation, startup))
    };
    match mode {
        LocalMode::Rpc => match rpc::RpcSession::open(sessions.clone(), preparation, models) {
            Ok(mut rpc) => {
                rpc.run().await;
                rpc.finish(finalize_local(&sessions, mcp_manager, Ok(())))
                    .await
            }
            Err(error) => finalize_local(&sessions, mcp_manager, Err(error)).await,
        },
        LocalMode::Print => {
            let (_, startup) = prepare_local(!cli.no_session, runtime::ModelRequirement::Required)?;
            let (provider, model) = startup.provider_model();
            if let Some(warning) = cli.startup_warning(&model_catalog, provider, model) {
                startup_warnings.push(warning);
            }
            if let Some(manager) = &mcp_manager {
                manager.start().await;
            }
            let result = async {
                let startup_turn = cli::prepare_cli_turn(
                    &cli.message,
                    &startup_dir,
                    phi_sdk::lifecycle::UserPromptSubmitSource::Print,
                )?;
                let binding = startup.start().await?;
                cli::print::run_print(&binding, &sessions, startup_turn).await
            }
            .await;
            let result = finalize_local(&sessions, mcp_manager, result).await;
            cli::print::finish_print(&sessions, result)
        }
        LocalMode::Gateway { port } => {
            for warning in &startup_warnings {
                eprintln!("{warning}");
            }
            let gateway = async {
                let activation = runtime::session::SessionActivation::new(
                    sessions.clone(),
                    preparation.clone(),
                )?;
                let host = || {
                    runtime::gateway_host(
                        sessions.clone(),
                        activation.clone(),
                        preparation.clone(),
                        !cli.no_session,
                    )
                };
                cli::web::start_service(agent_manager, host, port).await
            }
            .await;
            match gateway {
                Ok(mut gateway) => {
                    let result = cli::web::run(&mut gateway).await;
                    let result = finalize_local(&sessions, mcp_manager, result).await;
                    merge_cleanup(result, gateway.close().await, "gateway shutdown failed")
                }
                Err(error) => finalize_local(&sessions, mcp_manager, Err(error)).await,
            }
        }
        LocalMode::Interactive => {
            let (activation, startup) =
                prepare_local(true, runtime::ModelRequirement::AllowUnselected)?;
            let result = async {
                let startup_turn = cli::prepare_cli_turn(
                    &cli.message,
                    &startup_dir,
                    phi_sdk::lifecycle::UserPromptSubmitSource::Interactive,
                )?;
                let startup_turn = (!startup_turn.prompt.trim().is_empty()
                    || !startup_turn.images.is_empty()
                    || !startup_turn.injected_context.is_empty())
                .then_some(startup_turn);
                let memory = interactive::MemoryAdministration::new(
                    settings.effective_memory().as_ref(),
                    &startup_dir,
                );
                let mcp_auth = config::McpAuthDiagnostics::new(&settings);
                let binding = startup.start().await?;
                let mut session = binding.session().await;
                let attachment = runtime::attachment::AgentAttachment::new(
                    &binding,
                    sessions.session_access(binding.instance().id()),
                    preparation,
                );
                interactive::run_interactive(
                    sessions.clone(),
                    memory,
                    mcp_auth,
                    activation,
                    models,
                    attachment,
                    &cli,
                    &mut settings,
                    &mut session,
                    startup_turn,
                    (!startup_warnings.is_empty()).then(|| startup_warnings.join("\n")),
                )
                .await
            }
            .await;
            finalize_local(&sessions, mcp_manager, result).await
        }
    }
}

async fn finalize_local<T>(
    sessions: &Arc<runtime::SessionBindings>,
    mcp_manager: Option<McpClientManager>,
    result: anyhow::Result<T>,
) -> anyhow::Result<T> {
    let shutdown = sessions.shutdown(SessionEndReason::Quit).await;
    if let Some(manager) = mcp_manager {
        manager.shutdown().await;
    }
    merge_cleanup(
        result,
        shutdown.map(|_| ()),
        "Session finalization also failed",
    )
}

fn merge_cleanup<T>(
    result: anyhow::Result<T>,
    cleanup: anyhow::Result<()>,
    message: &str,
) -> anyhow::Result<T> {
    match (result, cleanup) {
        (result, Ok(_)) => result,
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => Err(error.context(format!("{message}: {cleanup:#}"))),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn directory_override_resolves_parent() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let root = temp.path().canonicalize().unwrap();
        let nested = root.join("nested/target");
        std::fs::create_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(nested, root.join("link")).unwrap();
        assert_eq!(
            resolve_directory(&root.join("link/../new root")).unwrap(),
            root.join("nested/new root")
        );

        std::fs::write(root.join("file"), "").unwrap();
        assert!(resolve_directory(&root.join("file/../new root")).is_err());
    }

    #[test]
    fn workflow_cli_enables_without_mutating_settings() {
        for configured in [None, Some(false), Some(true)] {
            for enabled in [false, true] {
                for no_tools in [false, true] {
                    let mut arguments = vec!["phi"];
                    if enabled {
                        arguments.push("--workflow");
                    }
                    if no_tools {
                        arguments.push("--no-tools");
                    }
                    let cli = cli::Cli::parse_from(arguments);
                    let mut settings = config::Settings::default();
                    settings.agent.workflow = configured;
                    let options = AgentBuildOptions::from_cli(&cli, &settings);
                    assert_eq!(options.workflow, enabled || configured.unwrap_or(false));
                    assert_eq!(options.no_tools, no_tools);
                    assert_eq!(settings.agent.workflow, configured);
                }
            }
        }
    }

    #[test]
    fn codemode_cli_preserves_config_and_no_tools_precedence() {
        use phi_sdk::config::{CodemodeCache, CodemodeConfig};
        let configurations =
            [None]
                .into_iter()
                .chain([false, true].into_iter().flat_map(|enabled| {
                    [
                        CodemodeCache::Enabled(true),
                        CodemodeCache::Enabled(false),
                        CodemodeCache::Directory("/tmp/phi-cache".into()),
                    ]
                    .map(move |cache| {
                        Some(CodemodeConfig {
                            enabled,
                            inline_budget: 17,
                            cache,
                        })
                    })
                }));
        for configured in configurations {
            for enabled in [false, true] {
                for no_tools in [false, true] {
                    let mut args = vec!["phi"];
                    if enabled {
                        args.push("--codemode");
                    }
                    if no_tools {
                        args.push("--no-tools");
                    }
                    let cli = cli::Cli::parse_from(args);
                    let settings = config::Settings {
                        codemode: configured.clone(),
                        ..Default::default()
                    };
                    let options = AgentBuildOptions::from_cli(&cli, &settings);
                    assert_eq!(options.no_tools, no_tools);
                    assert_eq!(options.codemode.is_some(), enabled);
                    let effective = options.codemode.unwrap_or_else(|| {
                        phi_sdk::config::RuntimeConfig::from(&settings)
                            .extensions
                            .codemode
                    });
                    let expected = configured.clone().unwrap_or_default();
                    assert_eq!(effective.enabled, enabled || expected.enabled);
                    assert_eq!(effective.inline_budget, expected.inline_budget);
                    assert_eq!(effective.cache, expected.cache);
                }
            }
        }
    }

    #[tokio::test]
    async fn mcp_cleanup_preserves_results() {
        for result in [Ok("completed"), Err(anyhow::anyhow!("execution failed"))] {
            let servers = serde_json::from_value(serde_json::json!({
                "probe": {"command": "/usr/bin/false", "args": []}
            }))
            .unwrap();
            let manager =
                McpClientManager::load_with_settings(&servers, Default::default()).unwrap();
            let observer = manager.clone();
            let expected = result.as_ref().cloned().map_err(ToString::to_string);
            let sessions = runtime::SessionBindings::new(
                phi_sdk::agent_manager::AgentManager::new(),
                Arc::default(),
            );
            let actual = finalize_local(&sessions, Some(manager), result).await;
            assert_eq!(actual.map_err(|error| error.to_string()), expected);
            let error = observer.connect("probe").await.unwrap_err();
            assert!(error.to_string().contains("shut down"), "{error:#}");
        }
    }

    #[tokio::test]
    async fn process_finalization_retains_errors_and_allows_retry() {
        let hook = phi_sdk::hooks::Hook::session_end(|_| async {
            Ok(vec![phi_sdk::hooks::HookNotice::Info {
                message: "finalization observed".into(),
            }])
        });
        let (root, policy, test_runtime) =
            runtime::preparation::tests::session_test_runtime_with_hooks(vec![hook]);
        let sessions = test_runtime.sessions.clone();
        let mut session = session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
        session.working_dir = root.to_string_lossy().into();
        let binding = {
            policy.install(&test_runtime.preparation);
            crate::runtime::session::SessionActivation::new(
                test_runtime.sessions.clone(),
                test_runtime.preparation.clone(),
            )
            .unwrap()
        }
        .start_session(session, true)
        .await
        .unwrap();
        binding
            .reset_context(Some("retained history".into()))
            .await
            .unwrap();
        test_runtime
            .sessions
            .session_access(binding.instance().id())
            .checkpoint()
            .await
            .unwrap();
        let path = session::storage::session_path(&binding.session().await);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        drop(policy);
        drop(test_runtime);

        let error = finalize_local::<()>(&sessions, None, Err(anyhow::anyhow!("execution failed")))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Session finalization also failed")
        );
        assert_eq!(error.root_cause().to_string(), "execution failed");
        assert!(sessions.get(binding.instance().id()).is_ok());
        assert!(session::storage::lock_session_path(&path).is_err());
        let notices = sessions.take_notices().unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].agent_id, *binding.instance().id());
        assert!(matches!(notices[0].hook_notices.as_slice(),
            [phi_sdk::hooks::HookNotice::Info { message }] if message == "finalization observed"));

        std::fs::remove_dir(&path).unwrap();
        finalize_local(&sessions, None, Ok(())).await.unwrap();
        assert!(sessions.get(binding.instance().id()).is_err());
        assert!(sessions.take_notices().unwrap().is_empty());
        let saved =
            session::storage::load_session_checkpoint(binding.instance().id().as_str()).unwrap();
        assert_eq!(
            serde_json::to_value(saved.transcript).unwrap(),
            serde_json::to_value(binding.instance().transcript().await.unwrap()).unwrap(),
        );
        drop(session::storage::lock_session_path(&path).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn process_finalizes_sessions_after_success_or_failure() {
        for result in [
            Ok("completed".to_string()),
            Err(anyhow::anyhow!("execution failed")),
        ] {
            let (root, policy, test_runtime) = runtime::preparation::tests::session_test_runtime();
            let sessions = test_runtime.sessions.clone();
            let mut session =
                session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
            session.working_dir = root.to_string_lossy().into();
            let binding = {
                policy.install(&test_runtime.preparation);
                crate::runtime::session::SessionActivation::new(
                    test_runtime.sessions.clone(),
                    test_runtime.preparation.clone(),
                )
                .unwrap()
            }
            .start_session(session, true)
            .await
            .unwrap();
            binding
                .reset_context(Some("retained history".into()))
                .await
                .unwrap();
            let path = session::storage::session_path(&binding.session().await);
            assert!(session::storage::lock_session_path(&path).is_err());
            drop(policy);
            drop(test_runtime);

            let expected = result.as_ref().cloned().map_err(ToString::to_string);
            let actual = finalize_local(&sessions, None, result).await;
            assert_eq!(actual.map_err(|error| error.to_string()), expected);
            assert!(sessions.get(binding.instance().id()).is_err());
            assert_eq!(
                binding.instance().snapshot().status,
                phi_sdk::agent_instance::AgentInstanceStatus::Stopped,
            );
            let saved = session::storage::load_session_checkpoint(binding.instance().id().as_str())
                .unwrap();
            assert_eq!(
                serde_json::to_value(saved.transcript).unwrap(),
                serde_json::to_value(binding.instance().transcript().await.unwrap()).unwrap(),
            );
            drop(session::storage::lock_session_path(&path).unwrap());
            std::fs::remove_dir_all(root).unwrap();
        }
    }
}
