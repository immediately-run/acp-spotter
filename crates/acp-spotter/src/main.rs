use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;

use acp_spotter::agent_config;
use acp_spotter::cli::{self, Command};
use acp_spotter::config::LauncherConfig;
use acp_spotter::join::JoinVerifier;
use acp_spotter::journal::{self, Journal};
use acp_spotter::launch;
use acp_spotter::launcher::{Launcher, Sockets};
use acp_spotter::mask::MaskList;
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
            plain,
            pty,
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
                plain,
                pty,
                argv,
            }) {
                Ok(code) => std::process::exit(code),
                Err(err) => {
                    eprintln!("acp-spotter launch: {err:#}");
                    std::process::exit(2);
                }
            }
        }
        Some(Command::Connect { url, token_command }) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            match runtime.block_on(acp_spotter::connect::run(
                acp_spotter::connect::ConnectArgs { url, token_command },
            )) {
                Ok(code) => std::process::exit(code),
                Err(err) => {
                    eprintln!("acp-spotter connect: {err:#}");
                    std::process::exit(1);
                }
            }
        }
        Some(Command::Drain { socket, within }) => match launch::drain(&socket, within) {
            Ok(seq) => {
                println!("drained; the journal ends at {seq}");
                Ok(())
            }
            Err(err) => {
                eprintln!("acp-spotter drain: {err:#}");
                std::process::exit(1);
            }
        },
        Some(Command::Follow { dir, from, expect }) => {
            let expect = parse_hash(expect.as_deref())?;
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            match journal::follow(&dir, from, expect, &mut out) {
                Ok(()) => Ok(()),
                Err(err) => {
                    eprintln!("acp-spotter follow: {err:#}");
                    std::process::exit(1);
                }
            }
        }
        Some(Command::JournalVerify { dir, h0 }) => {
            match journal::verify(&dir, parse_hash(h0.as_deref())?) {
                Ok((records, ended)) => {
                    println!(
                        "{records} records, chain intact{}",
                        if ended { ", ended" } else { ", not ended" }
                    );
                    Ok(())
                }
                Err(err) => {
                    eprintln!("acp-spotter journal-verify: {err:#}");
                    std::process::exit(1);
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

fn parse_hash(text: Option<&str>) -> Result<Option<[u8; 32]>> {
    text.map(|t| {
        journal::unhex(t)
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .ok_or_else(|| anyhow::anyhow!("a hash is 64 hex digits"))
    })
    .transpose()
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
        open: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    if config.join_keys.is_empty() {
        tracing::warn!("no join keys configured: no person can join this session");
    }
    let app = server::launcher_router(server::AppState::launcher(Arc::clone(&registry), joins));
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("bind {}", config.listen))?;
    // Everything the server listens on is bound before the journal starts, so a server that
    // cannot listen leaves no journal (SPEC R-SPT-19). The port comes first: when another server
    // holds it, that server's socket files are not replaced.
    let sockets = Sockets::bind(&config)?;
    tracing::info!(addr = %config.listen, mux = %config.mux_id, boundary = config.boundary, "acp-spotter serving in launcher mode");
    // The journal, before anything is served (SPEC §7): its first record says what this run is.
    let nonce = journal::unhex(&config.nonce).context("nonce")?;
    let config_bytes = std::fs::read(&path).context("read the configuration again")?;
    let journal = Journal::create(
        &config.journal_dir,
        &config.mux_id,
        &nonce,
        Arc::new(MaskList::new(
            &config.masking.literals,
            &config.masking.bearer_prefixes,
        )),
    )?;
    journal.set_caps(config.journal_cap_bytes, config.stderr_cap_bytes);
    journal.record(
        journal::kind::START,
        None,
        None,
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "mux": config.mux_id,
            "nonce": config.nonce,
            "configSha256": journal::hex(&<sha2::Sha256 as sha2::Digest>::digest(&config_bytes)),
            "uid": euid,
            "agentUid": config.agent_uid,
            "operatorUids": config.operator_uids,
            "boundary": config.boundary,
        }),
        true,
    )?;
    let launcher = Launcher::new(Arc::clone(&config), registry, journal.clone());
    let served = tokio::select! {
        r = axum::serve(listener, app) => r.context("http listener"),
        r = launcher.serve(sockets) => r,
    };
    // From `spotter.start` on, the server does not exit without `spotter.end` (SPEC R-SPT-19).
    if let Err(err) = &served
        && let Err(journal_err) = journal.end_failed(&format!("{err:#}"))
    {
        tracing::error!(error = %journal_err, "could not end the journal");
    }
    served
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
