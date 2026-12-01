use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;

use acp_spotter::agent_config;
use acp_spotter::cli::{self, Command};
use acp_spotter::config::LauncherConfig;
use acp_spotter::join::JoinVerifier;
use acp_spotter::launch;
use acp_spotter::launcher::Launcher;
use acp_spotter::mux::MuxRegistry;
use acp_spotter::server;
use anyhow::{Context, Result};
use clap::Parser;
use tracing_subscriber::EnvFilter;

fn main() -> Result<()> {
    let cli = cli::Cli::parse();
    match cli.command {
        // `launch` forks, so it runs before any async runtime or thread exists.
        Some(Command::Launch {
            socket,
            prompt_file,
            prompt_stdin,
            mask_env,
            argv,
        }) => {
            let prompt = if let Some(path) = prompt_file {
                Some(
                    std::fs::read_to_string(&path)
                        .with_context(|| format!("read {}", path.display()))?,
                )
            } else if prompt_stdin {
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text)?;
                Some(text)
            } else {
                None
            };
            match launch::run(launch::LaunchArgs {
                socket,
                prompt,
                mask_env,
                argv,
            }) {
                Ok(code) => std::process::exit(code),
                Err(err) => {
                    eprintln!("acp-spotter launch: {err:#}");
                    std::process::exit(2);
                }
            }
        }
        Some(Command::Serve { config, log_level }) => {
            init_logging(log_level);
            runtime()?.block_on(serve_launcher(config))
        }
        None => {
            if cli.list_agents {
                print!("{}", agent_config::list_agents_text(cli.config.as_deref())?);
                return Ok(());
            }
            init_logging(cli.log_level);
            runtime()?.block_on(serve_spawn_mode(cli))
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn init_logging(level: cli::LogLevel) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level.as_filter()));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// Launcher mode (SPEC R-SPT-26, R-SPT-2): every refusal before anything listens.
async fn serve_launcher(path: std::path::PathBuf) -> Result<()> {
    let euid = nix::unistd::geteuid().as_raw();
    let config = Arc::new(LauncherConfig::load(&path, euid)?);
    if config.boundary {
        nix::sys::prctl::set_dumpable(false).context("set non-dumpable")?;
    }
    let registry = MuxRegistry::launcher(
        config.mux_id.clone(),
        cli::ClientToolPolicy::block_by_default(),
    );
    let joins = Arc::new(server::PersonJoins {
        verifier: JoinVerifier::new(
            &config.join_keys,
            &config.mux_id,
            &config.nonce,
            config.issued_at,
        )
        .map_err(anyhow::Error::msg)?,
        view_only: config.view_only,
        steer_modes: Arc::new(config.steer_modes.clone()),
        steer_config_options: Arc::new(config.steer_config_options.clone()),
        connections: std::sync::atomic::AtomicU64::new(0),
    });
    if config.join_keys.is_empty() {
        tracing::warn!("no join keys configured: no person can join this session");
    }
    let app = server::launcher_router(server::AppState::launcher(Arc::clone(&registry), joins));
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("bind {}", config.listen))?;
    tracing::info!(addr = %config.listen, mux = %config.mux_id, boundary = config.boundary, "acp-spotter serving in launcher mode");
    let launcher = Launcher::new(Arc::clone(&config), registry);
    tokio::select! {
        r = axum::serve(listener, app) => r.context("http listener")?,
        r = launcher.serve() => r?,
    }
    Ok(())
}

/// acp-mux's spawn mode, for local use.
async fn serve_spawn_mode(cli: cli::Cli) -> Result<()> {
    let agent_cmd = agent_config::resolve_agent_cmd(
        cli.agent.as_deref(),
        cli.agent_cmd.as_deref(),
        cli.config.as_deref(),
    )?;
    if agent_cmd.is_none() {
        tracing::warn!(
            "no agent configured (--agent <name> or --agent-cmd <command>); subscriber attaches will be rejected with close 1011",
        );
    }

    let client_tool_policy = cli.client_tool_policy();
    if cli.unsafe_debug_client_tool_broadcast {
        tracing::warn!(
            "UNSAFE: broadcasting agent-initiated fs/* and terminal/* client-tool requests; side effects may duplicate",
        );
    }

    let registry = MuxRegistry::new(
        agent_cmd,
        cli.replay_turns,
        std::time::Duration::from_secs(cli.mux_ttl_seconds),
        client_tool_policy,
    );
    let app = server::router(server::AppState::new(registry));

    let addr = SocketAddr::new(cli.host, cli.port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind {addr}"))?;
    tracing::info!(%addr, "acp-spotter listening");

    axum::serve(listener, app).await?;
    Ok(())
}
