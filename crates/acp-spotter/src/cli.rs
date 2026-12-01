use std::net::IpAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "acp-spotter",
    version,
    about = "Standards-oriented ACP session multiplexer"
)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Cli {
    /// Launcher mode's commands ([SPT-3](../../../tickets/SPT-3.md)). Without one, acp-spotter
    /// runs acp-mux's spawn mode, for local use, with the flags below.
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Bind address for the HTTP/WS listener.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: IpAddr,

    /// TCP port for the HTTP/WS listener.
    #[arg(long, default_value_t = 8765)]
    pub port: u16,

    /// Command (and args, whitespace-separated) used to spawn an agent
    /// subprocess for each new `?mux=`. The raw escape hatch; mutually
    /// exclusive with `--agent`.
    #[arg(long)]
    pub agent_cmd: Option<String>,

    /// Launch a named agent from the agent config file (see `--config`).
    /// Mutually exclusive with `--agent-cmd`.
    #[arg(long, value_name = "NAME")]
    pub agent: Option<String>,

    /// Path to the agent config file (TOML). Defaults to
    /// `$XDG_CONFIG_HOME/acp-spotter/agents.toml` (or
    /// `~/.config/acp-spotter/agents.toml`).
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// List the agents available in the config file and exit.
    #[arg(long, default_value_t = false)]
    pub list_agents: bool,

    /// Seconds to retain a mux after the last subscriber leaves before
    /// tearing down the subprocess.
    #[arg(long, default_value_t = 60)]
    pub mux_ttl_seconds: u64,

    /// Replay-log policy. "unbounded" (default) keeps the full broadcast
    /// log; N > 0 is currently treated as unbounded with a warning. "0"
    /// disables the log entirely.
    #[arg(long, default_value = "unbounded")]
    pub replay_turns: ReplayTurns,

    /// UNSAFE: raw-broadcast agent-initiated fs/* and terminal/* client-tool
    /// requests to every subscriber. May duplicate local side effects.
    #[arg(long, default_value_t = false)]
    pub unsafe_debug_client_tool_broadcast: bool,

    /// Logging verbosity. Overridden by RUST_LOG when that variable is set.
    #[arg(long, value_enum, default_value_t = LogLevel::Info)]
    pub log_level: LogLevel,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_filter(&self) -> &'static str {
        match self {
            LogLevel::Trace => "trace",
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientToolMode {
    Block,
    UnsafeDebug,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientToolPolicy {
    pub fs: ClientToolMode,
    pub terminal: ClientToolMode,
}

impl ClientToolPolicy {
    pub fn block_by_default() -> Self {
        Self {
            fs: ClientToolMode::Block,
            terminal: ClientToolMode::Block,
        }
    }

    pub fn unsafe_debug_broadcast() -> Self {
        Self {
            fs: ClientToolMode::UnsafeDebug,
            terminal: ClientToolMode::UnsafeDebug,
        }
    }

    pub fn mode_for_method(&self, method: &str) -> Option<ClientToolMode> {
        if method.starts_with("fs/") {
            Some(self.fs)
        } else if method.starts_with("terminal/") {
            Some(self.terminal)
        } else {
            None
        }
    }
}

impl Default for ClientToolPolicy {
    fn default() -> Self {
        Self::block_by_default()
    }
}

impl Cli {
    pub fn client_tool_policy(&self) -> ClientToolPolicy {
        if self.unsafe_debug_client_tool_broadcast {
            ClientToolPolicy::unsafe_debug_broadcast()
        } else {
            ClientToolPolicy::block_by_default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayTurns {
    Disabled,
    Bounded(u32),
    Unbounded,
}

impl std::str::FromStr for ReplayTurns {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("unbounded") {
            return Ok(ReplayTurns::Unbounded);
        }
        let n: u32 = s
            .parse()
            .map_err(|_| format!("expected \"unbounded\" or a non-negative integer, got {s:?}"))?;
        Ok(if n == 0 {
            ReplayTurns::Disabled
        } else {
            ReplayTurns::Bounded(n)
        })
    }
}

/// Split `--agent-cmd` into (program, args). Whitespace-only splitting; no
/// shell quote handling. Returns `None` if the string is empty after trim.
pub fn split_agent_cmd(raw: &str) -> Option<(String, Vec<String>)> {
    let mut it = raw.split_whitespace().map(str::to_string);
    let prog = it.next()?;
    Ok::<_, ()>((prog, it.collect())).ok()
}

/// Launcher mode (SPEC R-SPT-1, R-SPT-4, R-SPT-26).
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Serve one session in launcher mode, configured by a TOML file. The server starts no
    /// process; an agent joins through `acp-spotter launch`.
    Serve {
        /// The configuration file (SPEC R-SPT-26).
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
        /// Logging verbosity. Overridden by RUST_LOG when that variable is set.
        #[arg(long, value_enum, default_value_t = LogLevel::Info)]
        log_level: LogLevel,
    },
    /// Start an agent with the server holding its stdio. Run as the agent's user, in place of
    /// the agent command; prints the first prompt's message text and exits with its status.
    Launch {
        /// The server's local socket (`<runtime_dir>/local.sock`).
        #[arg(long, value_name = "PATH", env = "ACP_SPOTTER_LOCAL_SOCKET")]
        socket: PathBuf,
        /// A file holding the first prompt's text.
        #[arg(long, value_name = "PATH", conflicts_with = "prompt_stdin")]
        prompt_file: Option<PathBuf>,
        /// Read the first prompt's text from stdin.
        #[arg(long)]
        prompt_stdin: bool,
        /// More environment variable names whose values are secret, for the masking list.
        #[arg(long, value_name = "NAME", value_delimiter = ',')]
        mask_env: Vec<String>,
        /// The command is a plain program, not an ACP agent: the server presents it as a session,
        /// the prompt's text on its stdin, its output streamed (SPEC R-SPT-21).
        #[arg(long)]
        plain: bool,
        /// With `--plain`, give the program a pseudo-terminal, for tools that buffer otherwise
        /// (SPEC R-SPT-22): its stdout and stderr arrive merged.
        #[arg(long, requires = "plain")]
        pty: bool,
        /// The agent's command and arguments: an ACP agent speaking on stdio.
        #[arg(last = true, required = true, value_name = "AGENT")]
        argv: Vec<String>,
    },
    /// The desktop bridge: a stdio ACP agent that joins a shared session (SPEC R-SPT-11).
    /// Configure it as a desktop client's agent command.
    Connect {
        /// The session's WebSocket, `wss://<host>/acp?mux=<mux id>`.
        url: String,
        /// A shell command that prints a join on stdout; its output is never logged or stored.
        #[arg(long, value_name = "CMD")]
        token_command: String,
    },
    /// Drain the session: refuse new input, cancel what is pending, end the journal with
    /// `spotter.end`, have the keeper stop the agent, and let the server exit (SPEC R-SPT-23).
    /// Prints the journal's last sequence number.
    Drain {
        /// The server's operator socket (`<runtime_dir>/operator.sock`).
        #[arg(long, value_name = "PATH", env = "ACP_SPOTTER_OPERATOR_SOCKET")]
        socket: PathBuf,
        /// The bound, in seconds (at most 60).
        #[arg(long, value_name = "SECONDS", default_value_t = 5.0)]
        within: f64,
    },
    /// Stream the journal's records from `--from` on to stdout, verifying every one, until
    /// `spotter.end` (SPEC R-SPT-20). Exits non-zero, writing nothing more, on a record that does
    /// not chain, or when the server is gone without `spotter.end`.
    Follow {
        /// The journal directory.
        #[arg(long, value_name = "DIR")]
        dir: PathBuf,
        /// The first record to write (1 for the whole journal).
        #[arg(long, default_value_t = 1)]
        from: u64,
        /// The hash (hex) of record `from - 1`, or of `h_0` when `--from 1`: the history the
        /// follower already holds. Without it, `h_0` comes from the journal's own first record.
        #[arg(long, value_name = "HEX")]
        expect: Option<String>,
    },
    /// Check a journal's whole chain; print its record count and whether it ended.
    JournalVerify {
        #[arg(long, value_name = "DIR")]
        dir: PathBuf,
        /// `h_0` in hex, computed by the reader from the run's mux id and nonce.
        #[arg(long, value_name = "HEX")]
        h0: Option<String>,
    },
}
