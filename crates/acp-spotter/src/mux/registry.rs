//! Mux registry: maps mux ids to live mux actors.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::{Mutex, oneshot};
use tokio::time::timeout;

use crate::agent::process::AgentProcess;
use crate::cli::{ClientToolPolicy, ReplayTurns};
use crate::extension::{MuxExtension, NoopExtension};
use crate::journal::Journal;
use crate::jsonrpc::{Id, Incoming, JsonRpcError, ParseError};
use crate::mask::MaskList;
use crate::mux::actor::{
    AttachError, MuxHandle, MuxMsg, MuxOptions, MuxSnapshot, spawn_mux_with_extension,
};
use crate::replay_store::ReplayStore;
use crate::subscriber::Subscriber;

const CONTROL_PLANE_AGENT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Default)]
pub struct AgentCmd {
    pub program: String,
    pub args: Vec<String>,
    /// Extra environment variables set on the spawned agent process, on top
    /// of the inherited parent environment. Empty for raw `--agent-cmd`.
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("server has no --agent-cmd configured")]
    AgentCmdMissing,
    #[error("peer_id already attached to this mux")]
    PeerIdInUse,
    #[error("agent spawn failed: {0}")]
    AgentSpawn(#[from] anyhow::Error),
    #[error("mux actor not reachable")]
    ActorUnreachable,
    /// Launcher mode: this server serves one mux id (SPEC R-SPT-31).
    #[error("this server does not serve that mux id")]
    UnknownMux,
    /// Launcher mode: the agent has not been launched yet, or its session has ended.
    #[error("the session is not running")]
    NotReady,
    /// Launcher mode: a launch already holds the session.
    #[error("a launch already holds the session")]
    AlreadyLaunched,
}

#[derive(Debug, Error)]
pub enum ControlPlaneSessionListError {
    #[error("agent command not configured")]
    AgentCmdMissing,
    #[error("agent process failed: {0}")]
    AgentProcess(#[from] anyhow::Error),
    #[error("json encode/decode failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("agent protocol parse failed: {0}")]
    Protocol(#[from] ParseError),
    #[error("agent returned JSON-RPC error {code}: {message}")]
    AgentJsonRpc {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    #[error("agent did not respond to {method} before timeout")]
    AgentTimeout { method: &'static str },
    #[error("agent exited before responding to {method}")]
    AgentEof { method: &'static str },
}

impl From<JsonRpcError> for ControlPlaneSessionListError {
    fn from(err: JsonRpcError) -> Self {
        Self::AgentJsonRpc {
            code: err.code,
            message: err.message,
            data: err.data,
        }
    }
}

pub struct MuxRegistry {
    agent_cmd: Option<AgentCmd>,
    replay_policy: ReplayTurns,
    mux_ttl: Option<Duration>,
    client_tool_policy: ClientToolPolicy,
    replay_store: Option<Arc<ReplayStore>>,
    extension_factory: Arc<dyn Fn() -> Box<dyn MuxExtension> + Send + Sync>,
    muxes: Mutex<HashMap<String, MuxHandle>>,
    /// Launcher mode's one mux id ([SPT-3](../../../../tickets/SPT-3.md); SPEC R-SPT-31): no
    /// other id is served, nothing is spawned on attach, and clients wait for the launch.
    launcher_mux: Option<String>,
    /// What is masked (SPEC R-SPT-14): empty in spawn mode, acp-mux's behaviour; launcher mode's
    /// is set when the agent is launched ([SPT-5](../../../../tickets/SPT-5.md)).
    mask: Arc<MaskList>,
}

/// What a launch brings to the session it installs (SPEC R-SPT-4).
pub struct Launched {
    pub agent: AgentProcess,
    /// The server's own launch client, the session's first subscriber.
    pub subscriber: Subscriber,
    pub agent_cwd: String,
    pub mask: Arc<MaskList>,
    pub journal: Option<Journal>,
    pub permissions: crate::mux::PermissionPolicy,
    pub plain: Option<crate::mux::PlainSpec>,
    /// Whether the session may negotiate ACP v2 (SPEC R-SPT-25).
    pub acp_v2: bool,
}

impl MuxRegistry {
    pub fn new(
        agent_cmd: Option<AgentCmd>,
        replay_policy: ReplayTurns,
        mux_ttl: Duration,
        client_tool_policy: ClientToolPolicy,
    ) -> Arc<Self> {
        Self::with_extension(
            agent_cmd,
            replay_policy,
            mux_ttl,
            client_tool_policy,
            || Box::new(NoopExtension),
        )
    }

    pub fn with_extension<F>(
        agent_cmd: Option<AgentCmd>,
        replay_policy: ReplayTurns,
        mux_ttl: Duration,
        client_tool_policy: ClientToolPolicy,
        extension_factory: F,
    ) -> Arc<Self>
    where
        F: Fn() -> Box<dyn MuxExtension> + Send + Sync + 'static,
    {
        Self::with_extension_and_replay_store(
            agent_cmd,
            replay_policy,
            mux_ttl,
            client_tool_policy,
            None,
            extension_factory,
        )
    }

    pub fn with_extension_and_replay_store<F>(
        agent_cmd: Option<AgentCmd>,
        replay_policy: ReplayTurns,
        mux_ttl: Duration,
        client_tool_policy: ClientToolPolicy,
        replay_store: Option<Arc<ReplayStore>>,
        extension_factory: F,
    ) -> Arc<Self>
    where
        F: Fn() -> Box<dyn MuxExtension> + Send + Sync + 'static,
    {
        Arc::new(Self {
            agent_cmd,
            replay_policy,
            mux_ttl: Some(mux_ttl),
            client_tool_policy,
            replay_store,
            extension_factory: Arc::new(extension_factory),
            launcher_mux: None,
            mask: Arc::new(MaskList::default()),
            muxes: Mutex::new(HashMap::new()),
        })
    }

    pub async fn list_sessions_control_plane(
        &self,
        cwd: Option<String>,
    ) -> Result<Value, ControlPlaneSessionListError> {
        let cmd = self
            .agent_cmd
            .clone()
            .ok_or(ControlPlaneSessionListError::AgentCmdMissing)?;
        let mut agent = AgentProcess::spawn(&cmd.program, &cmd.args, &cmd.env).await?;
        if let Some(mut stderr_rx) = agent.take_stderr_rx() {
            tokio::spawn(async move {
                while let Some(line) = stderr_rx.recv().await {
                    let text = String::from_utf8_lossy(&line);
                    tracing::debug!(target: "agent_stderr", control_plane = true, line = %text);
                }
            });
        }
        let result = query_transient_session_list(&mut agent, cwd).await;
        if let Err(err) = agent.shutdown(CONTROL_PLANE_AGENT_TIMEOUT).await {
            tracing::warn!(error = %err, "transient session/list agent shutdown failed");
        }
        result
    }

    /// A registry for launcher mode: one mux id, served once its agent is launched
    /// ([SPT-3](../../../../tickets/SPT-3.md)).
    pub fn launcher(mux_id: String, client_tool_policy: ClientToolPolicy) -> Arc<Self> {
        Arc::new(Self {
            agent_cmd: None,
            // The replay is the journal's in launcher mode (SPEC R-SPT-16): no copy in memory.
            replay_policy: ReplayTurns::Disabled,
            // A launched session lives until it is drained or its agent ends (SPEC R-SPT-24).
            mux_ttl: None,
            client_tool_policy,
            replay_store: None,
            extension_factory: Arc::new(|| Box::new(NoopExtension) as Box<dyn MuxExtension>),
            muxes: Mutex::new(HashMap::new()),
            launcher_mux: Some(mux_id),
            mask: Arc::new(MaskList::default()),
        })
    }

    pub fn is_launcher(&self) -> bool {
        self.launcher_mux.is_some()
    }

    /// Install the launched agent's mux, with the server's own launch client as its first
    /// subscriber. Refused if this is not launcher mode or a session already ran.
    pub async fn install_launched(
        self: &Arc<Self>,
        launched: Launched,
    ) -> Result<MuxHandle, RegistryError> {
        let Launched {
            agent,
            subscriber,
            agent_cwd,
            mask,
            journal,
            permissions,
            plain,
            acp_v2,
        } = launched;
        let Some(mux_id) = self.launcher_mux.clone() else {
            return Err(RegistryError::UnknownMux);
        };
        let mut muxes = self.muxes.lock().await;
        if muxes.contains_key(&mux_id) {
            return Err(RegistryError::AlreadyLaunched);
        }
        let (handle, _actor) = spawn_mux_with_extension(
            subscriber,
            agent,
            mux_id.clone(),
            MuxOptions {
                plain,
                acp_v2,
                permissions,
                journal,
                mask,
                replay_policy: self.replay_policy,
                mux_ttl: self.mux_ttl,
                client_tool_policy: self.client_tool_policy,
                agent_cwd,
                replay_store: self.replay_store.clone(),
            },
            (self.extension_factory)(),
        );
        muxes.insert(mux_id.clone(), handle.clone());
        tracing::info!(mux = %mux_id, "launched agent's session installed");
        Ok(handle)
    }

    pub async fn attach(
        self: &Arc<Self>,
        mux_id: &str,
        subscriber: Subscriber,
    ) -> Result<MuxHandle, RegistryError> {
        if let Some(only) = &self.launcher_mux {
            if mux_id != only {
                return Err(RegistryError::UnknownMux);
            }
            let handle = self.muxes.lock().await.get(mux_id).cloned();
            let Some(handle) = handle.filter(MuxHandle::is_alive) else {
                return Err(RegistryError::NotReady);
            };
            self.try_join(&handle, subscriber).await?;
            return Ok(handle);
        }
        let existing = {
            let mut muxes = self.muxes.lock().await;
            match muxes.get(mux_id) {
                Some(h) if h.is_alive() => Some(h.clone()),
                Some(_) => {
                    muxes.remove(mux_id);
                    None
                }
                None => None,
            }
        };

        if let Some(handle) = existing {
            self.try_join(&handle, subscriber).await?;
            return Ok(handle);
        }

        let mut muxes = self.muxes.lock().await;
        if let Some(h) = muxes.get(mux_id) {
            if h.is_alive() {
                let handle = h.clone();
                drop(muxes);
                self.try_join(&handle, subscriber).await?;
                return Ok(handle);
            }
            muxes.remove(mux_id);
        }
        self.spawn_locked(&mut muxes, mux_id, subscriber).await
    }

    async fn spawn_locked(
        self: &Arc<Self>,
        muxes: &mut HashMap<String, MuxHandle>,
        mux_id: &str,
        subscriber: Subscriber,
    ) -> Result<MuxHandle, RegistryError> {
        let cmd = self
            .agent_cmd
            .as_ref()
            .ok_or(RegistryError::AgentCmdMissing)?;
        let agent_cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_else(|err| {
                tracing::warn!(error = %err, "failed to read current dir for mux context");
                String::new()
            });
        let agent = AgentProcess::spawn(&cmd.program, &cmd.args, &cmd.env)
            .await
            .map_err(RegistryError::AgentSpawn)?;
        let (handle, _actor) = spawn_mux_with_extension(
            subscriber,
            agent,
            mux_id.to_string(),
            MuxOptions {
                plain: None,
                acp_v2: false,
                permissions: Default::default(),
                journal: None,
                mask: Arc::clone(&self.mask),
                replay_policy: self.replay_policy,
                mux_ttl: self.mux_ttl,
                client_tool_policy: self.client_tool_policy,
                agent_cwd,
                replay_store: self.replay_store.clone(),
            },
            (self.extension_factory)(),
        );
        muxes.insert(mux_id.to_string(), handle.clone());
        tracing::info!(mux = %mux_id, "spawned mux");
        Ok(handle)
    }

    async fn try_join(
        &self,
        handle: &MuxHandle,
        subscriber: Subscriber,
    ) -> Result<(), RegistryError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        handle
            .tx
            .send(MuxMsg::Attach {
                subscriber,
                ack: ack_tx,
            })
            .await
            .map_err(|_| RegistryError::ActorUnreachable)?;
        match ack_rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(AttachError::PeerIdInUse)) => Err(RegistryError::PeerIdInUse),
            Err(_) => Err(RegistryError::ActorUnreachable),
        }
    }

    pub async fn snapshot(&self) -> Vec<MuxSnapshot> {
        let handles: Vec<(String, MuxHandle)> = {
            let muxes = self.muxes.lock().await;
            muxes
                .iter()
                .filter(|(_, h)| h.is_alive())
                .map(|(id, h)| (id.clone(), h.clone()))
                .collect()
        };

        let mut out = Vec::with_capacity(handles.len());
        for (id, handle) in handles {
            let (ack_tx, ack_rx) = oneshot::channel();
            if handle
                .tx
                .send(MuxMsg::Snapshot { ack: ack_tx })
                .await
                .is_err()
            {
                tracing::debug!(mux = %id, "mux unreachable during snapshot");
                continue;
            }
            match tokio::time::timeout(Duration::from_millis(200), ack_rx).await {
                Ok(Ok(snap)) => out.push(snap),
                Ok(Err(_)) => tracing::debug!(mux = %id, "mux actor dropped snapshot ack"),
                Err(_) => tracing::warn!(mux = %id, "snapshot timed out"),
            }
        }
        out
    }

    pub async fn shutdown(&self) {
        let mut muxes = self.muxes.lock().await;
        let count = muxes.len();
        muxes.clear();
        tracing::info!(muxes = count, "registry shutdown");
    }

    pub async fn live_mux_count(&self) -> usize {
        let muxes = self.muxes.lock().await;
        muxes.values().filter(|h| h.is_alive()).count()
    }
}

async fn query_transient_session_list(
    agent: &mut AgentProcess,
    cwd: Option<String>,
) -> Result<Value, ControlPlaneSessionListError> {
    let _initialize = request_transient_agent(
        agent,
        1,
        "initialize",
        Some(json!({ "protocolVersion": 1 })),
    )
    .await?;

    let params = cwd.map(|cwd| json!({ "cwd": cwd }));
    request_transient_agent(agent, 2, "session/list", params).await
}

async fn request_transient_agent(
    agent: &mut AgentProcess,
    id: i64,
    method: &'static str,
    params: Option<Value>,
) -> Result<Value, ControlPlaneSessionListError> {
    let mut request = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
    });
    if let Some(params) = params {
        request["params"] = params;
    }
    let bytes = serde_json::to_vec(&request)?;
    agent.send(&bytes).await?;

    for _ in 0..128 {
        let line = timeout(CONTROL_PLANE_AGENT_TIMEOUT, agent.recv_line())
            .await
            .map_err(|_| ControlPlaneSessionListError::AgentTimeout { method })?
            .ok_or(ControlPlaneSessionListError::AgentEof { method })?;
        let incoming = Incoming::parse(&line)?;
        let Incoming::Response(response) = incoming else {
            continue;
        };
        if response.id != Id::Number(id) {
            continue;
        }
        if let Some(error) = response.error {
            return Err(error.into());
        }
        return Ok(response.result.unwrap_or(Value::Null));
    }

    Err(ControlPlaneSessionListError::AgentTimeout { method })
}
