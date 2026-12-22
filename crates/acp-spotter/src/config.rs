//! The launcher mode's configuration, and every refusal the server makes before it listens
//! ([SPT-3](../../../tickets/SPT-3.md); SPEC R-SPT-26, R-SPT-2).
//!
//! One TOML file, named by `acp-spotter serve --config`. The embedding writes it; the server only
//! reads it. A configuration the server cannot trust stops it before any socket is bound.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

/// The masking list's bounds (SPEC R-SPT-14).
pub const MASK_LITERAL_MIN_BYTES: usize = 8;
pub const MASK_LITERAL_MAX_BYTES: usize = 64 * 1024;
pub const MASK_LITERALS_MAX: usize = 1024;

/// The longest path a Unix socket can be bound to, in bytes (SPEC R-SPT-26): `sun_path`, less the
/// NUL that ends it. 107 on Linux.
pub const SOCKET_PATH_MAX: usize = std::mem::size_of::<nix::libc::sockaddr_un>()
    - std::mem::offset_of!(nix::libc::sockaddr_un, sun_path)
    - 1;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LauncherConfig {
    /// Must be `"launcher"`: the only mode a configuration file selects.
    pub mode: String,
    /// The one mux id this server serves (SPEC R-SPT-31).
    pub mux_id: String,
    /// 32 random bytes, hex: the run's nonce (SPEC R-SPT-18, R-SPT-9's `aud`).
    pub nonce: String,
    /// When the embedding wrote this configuration, in Unix seconds (SPEC R-SPT-9).
    pub issued_at: u64,
    /// Whether the server runs as a user of its own, apart from the agent's (SPEC R-SPT-2).
    pub boundary: bool,
    /// The uid the agent and its launcher run as; the only uid the local socket accepts.
    pub agent_uid: u32,
    /// The uids the operator socket accepts, besides root.
    #[serde(default)]
    pub operator_uids: Vec<u32>,
    /// Where the server's sockets live: `operator.sock` and `local.sock`.
    pub runtime_dir: PathBuf,
    /// Where the journal lives (SPEC §7).
    pub journal_dir: PathBuf,
    /// The HTTP listener, `/acp` and `/healthz` only (SPEC R-SPT-7).
    pub listen: SocketAddr,
    /// Every person is `view` on this mux id, whatever the join says (SPEC R-SPT-10).
    #[serde(default)]
    pub view_only: bool,
    /// How long a permission request waits for an eligible answer (SPEC R-SPT-12).
    #[serde(default = "default_permission_wait_s")]
    pub permission_wait_s: u64,
    /// Join public keys by `kid` (SPEC R-SPT-9; used from SPT-4).
    #[serde(default)]
    pub join_keys: BTreeMap<String, String>,
    #[serde(default)]
    pub masking: MaskingConfig,
    /// The modes and configuration options a `steer` person may set (SPEC R-SPT-32).
    #[serde(default)]
    pub steer_modes: Vec<String>,
    #[serde(default)]
    pub steer_config_options: Vec<String>,
    /// `_`-extension notifications from the agent that may reach clients (SPEC R-SPT-12).
    #[serde(default)]
    pub allowed_extension_notifications: Vec<String>,
    /// The journal's cap, and agent stderr's budget within it (SPEC R-SPT-19).
    #[serde(default = "default_journal_cap")]
    pub journal_cap_bytes: u64,
    #[serde(default = "default_stderr_cap")]
    pub stderr_cap_bytes: u64,
}

fn default_journal_cap() -> u64 {
    crate::journal::DEFAULT_TOTAL_CAP
}

fn default_stderr_cap() -> u64 {
    crate::journal::DEFAULT_STDERR_CAP
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaskingConfig {
    /// Secret values the embedding knows it gave the agent (SPEC R-SPT-14).
    #[serde(default)]
    pub literals: Vec<String>,
    /// Environment variable names whose values are secret, beyond the standard suffixes.
    #[serde(default)]
    pub env_names: Vec<String>,
    /// Bearer-token prefixes, each matched with up to 256 of `[A-Za-z0-9_-]` after it.
    #[serde(default)]
    pub bearer_prefixes: Vec<String>,
}

fn default_permission_wait_s() -> u64 {
    600
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot read the configuration {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the configuration {0} is not valid TOML for acp-spotter: {1}")]
    Parse(PathBuf, toml::de::Error),
    #[error("refusing the configuration: {0}")]
    Refused(String),
}

fn refuse(msg: impl Into<String>) -> ConfigError {
    ConfigError::Refused(msg.into())
}

impl LauncherConfig {
    /// Read, parse and check a configuration file, as the server whose effective uid is `euid`.
    pub fn load(path: &Path, euid: u32) -> Result<Self, ConfigError> {
        let meta = std::fs::symlink_metadata(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(refuse(format!("{} is not a regular file", path.display())));
        }
        if meta.uid() != 0 && meta.uid() != euid {
            return Err(refuse(format!(
                "{} is owned by uid {}, not root or the server's uid {euid}",
                path.display(),
                meta.uid()
            )));
        }
        // It holds the masking list, which is secret: no write but the owner's, and no access
        // by others; the group may read (SPEC R-SPT-26).
        if meta.mode() & 0o037 != 0 {
            return Err(refuse(format!(
                "{} has mode {:o}; at most 0640 (owner read-write, group read)",
                path.display(),
                meta.mode() & 0o777
            )));
        }
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let config: LauncherConfig =
            toml::from_str(&text).map_err(|e| ConfigError::Parse(path.to_path_buf(), e))?;
        config.check(euid)?;
        Ok(config)
    }

    /// Every refusal that does not need the file system, then the directories'.
    pub fn check(&self, euid: u32) -> Result<(), ConfigError> {
        self.check_values(euid)?;
        if self.boundary {
            check_private_dir(&self.runtime_dir, euid)?;
            check_private_dir(&self.journal_dir, euid)?;
        }
        check_journal_empty(&self.journal_dir)?;
        Ok(())
    }

    pub fn check_values(&self, euid: u32) -> Result<(), ConfigError> {
        if self.mode != "launcher" {
            return Err(refuse(format!(
                "mode is {:?}; a configuration file selects \"launcher\"",
                self.mode
            )));
        }
        if self.mux_id.is_empty()
            || self.mux_id.len() > 128
            || !self
                .mux_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(refuse("mux_id must match [A-Za-z0-9_-]{1,128}"));
        }
        if self.nonce.len() != 64 || !self.nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(refuse("nonce must be 32 bytes as 64 hex digits"));
        }
        if self.boundary {
            if self.agent_uid == 0 {
                return Err(refuse("agent_uid is 0: the agent never runs as root"));
            }
            if self.agent_uid == euid {
                return Err(refuse(
                    "agent_uid is the server's own uid: the boundary needs a user of its own",
                ));
            }
            if self.operator_uids.contains(&self.agent_uid) {
                return Err(refuse("agent_uid is also an operator uid"));
            }
        }
        for socket in [self.operator_socket(), self.local_socket()] {
            let len = socket.as_os_str().len();
            if len > SOCKET_PATH_MAX {
                return Err(refuse(format!(
                    "runtime_dir is too long: {} is {len} bytes, and a Unix socket's path is at most {SOCKET_PATH_MAX}",
                    socket.display()
                )));
            }
        }
        for (kid, key) in &self.join_keys {
            crate::join::decode_key(key).map_err(|e| refuse(format!("join key {kid:?}: {e}")))?;
        }
        let literals = &self.masking.literals;
        if literals.len() > MASK_LITERALS_MAX {
            return Err(refuse(format!(
                "{} masking literals; at most {MASK_LITERALS_MAX}",
                literals.len()
            )));
        }
        for (i, literal) in literals.iter().enumerate() {
            if literal.len() < MASK_LITERAL_MIN_BYTES {
                return Err(refuse(format!(
                    "masking literal {i} is under {MASK_LITERAL_MIN_BYTES} bytes: refused, never skipped"
                )));
            }
            if literal.len() > MASK_LITERAL_MAX_BYTES {
                return Err(refuse(format!(
                    "masking literal {i} is over {MASK_LITERAL_MAX_BYTES} bytes"
                )));
            }
        }
        Ok(())
    }

    pub fn operator_socket(&self) -> PathBuf {
        self.runtime_dir.join("operator.sock")
    }

    pub fn local_socket(&self) -> PathBuf {
        self.runtime_dir.join("local.sock")
    }

    /// Whether `uid` may connect to the operator socket (SPEC R-SPT-7).
    pub fn is_operator(&self, uid: u32) -> bool {
        uid == 0 || self.operator_uids.contains(&uid) || (!self.boundary && uid == self.agent_uid)
    }
}

/// A directory the server owns, with no symlink in it or its ancestors, and no ancestor writable
/// by a user other than root or the server (SPEC R-SPT-2).
fn check_private_dir(dir: &Path, euid: u32) -> Result<(), ConfigError> {
    if !dir.is_absolute() {
        return Err(refuse(format!("{} is not an absolute path", dir.display())));
    }
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| refuse(format!("cannot read {}: {e}", dir.display())))?;
    if !meta.is_dir() {
        return Err(refuse(format!(
            "{} is not a directory (or is a symlink)",
            dir.display()
        )));
    }
    if meta.uid() != euid {
        return Err(refuse(format!(
            "{} is owned by uid {}, not the server's uid {euid}",
            dir.display(),
            meta.uid()
        )));
    }
    let mut ancestor = dir.parent();
    while let Some(path) = ancestor {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| refuse(format!("cannot read {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            return Err(refuse(format!("{} is a symlink", path.display())));
        }
        let owner_ok = meta.uid() == 0 || meta.uid() == euid;
        if !owner_ok || meta.mode() & 0o022 != 0 {
            return Err(refuse(format!(
                "{} is writable by a user other than root or the server",
                path.display()
            )));
        }
        ancestor = path.parent();
    }
    Ok(())
}

/// A journal directory that already holds a segment belongs to another run (SPEC R-SPT-18).
fn check_journal_empty(dir: &Path) -> Result<(), ConfigError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(refuse(format!(
                "journal_dir {} does not exist",
                dir.display()
            )));
        }
        Err(e) => return Err(refuse(format!("cannot read {}: {e}", dir.display()))),
    };
    for entry in entries.flatten() {
        if entry.path().extension().is_some_and(|ext| ext == "jsonl") {
            return Err(refuse(format!(
                "journal_dir {} already holds a segment: a new run needs a new directory",
                dir.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(dir: &Path) -> LauncherConfig {
        LauncherConfig {
            mode: "launcher".into(),
            mux_id: "leg-1".into(),
            nonce: "ab".repeat(32),
            issued_at: 1_764_583_200,
            boundary: true,
            agent_uid: 1001,
            operator_uids: vec![],
            runtime_dir: dir.to_path_buf(),
            journal_dir: dir.to_path_buf(),
            listen: "127.0.0.1:0".parse().unwrap(),
            view_only: false,
            permission_wait_s: 600,
            join_keys: BTreeMap::new(),
            masking: MaskingConfig::default(),
            steer_modes: vec![],
            steer_config_options: vec![],
            allowed_extension_notifications: vec![],
            journal_cap_bytes: crate::journal::DEFAULT_TOTAL_CAP,
            stderr_cap_bytes: crate::journal::DEFAULT_STDERR_CAP,
        }
    }

    fn refused(config: &LauncherConfig, euid: u32, needle: &str) {
        let err = config.check_values(euid).unwrap_err().to_string();
        assert!(err.contains(needle), "{err} does not mention {needle}");
    }

    #[test]
    fn values_are_refused_before_anything_listens() {
        let dir = Path::new("/nonexistent");
        let euid = 999;
        let mut c = base(dir);
        c.mode = "spawn".into();
        refused(&c, euid, "mode");
        let mut c = base(dir);
        c.mux_id = "a/b".into();
        refused(&c, euid, "mux_id");
        let mut c = base(dir);
        c.nonce = "ab".into();
        refused(&c, euid, "nonce");
        let mut c = base(dir);
        c.agent_uid = 0;
        refused(&c, euid, "root");
        let mut c = base(dir);
        c.agent_uid = euid;
        refused(&c, euid, "own uid");
        let mut c = base(dir);
        c.operator_uids = vec![1001];
        refused(&c, euid, "operator");
        let mut c = base(dir);
        c.masking.literals = vec!["short".into()];
        refused(&c, euid, "under 8 bytes");
        assert!(base(dir).check_values(euid).is_ok());
    }

    #[test]
    fn a_runtime_dir_too_long_for_its_sockets_is_refused() {
        // `/operator.sock` is the longer of the two names.
        let longest = SOCKET_PATH_MAX - "/operator.sock".len();
        let mut c = base(Path::new("/nonexistent"));
        c.runtime_dir = PathBuf::from(format!("/{}", "r".repeat(longest - 1)));
        assert_eq!(c.operator_socket().as_os_str().len(), SOCKET_PATH_MAX);
        assert!(c.check_values(999).is_ok());
        // The limit is the one the standard library enforces when it binds.
        assert!(std::os::unix::net::SocketAddr::from_pathname(c.operator_socket()).is_ok());
        c.runtime_dir = PathBuf::from(format!("/{}", "r".repeat(longest)));
        refused(&c, 999, "runtime_dir is too long");
        refused(&c, 999, "operator.sock");
        refused(&c, 999, &format!("at most {SOCKET_PATH_MAX}"));
        assert!(std::os::unix::net::SocketAddr::from_pathname(c.operator_socket()).is_err());
    }

    #[test]
    fn without_the_boundary_one_user_may_run_both() {
        let mut c = base(Path::new("/nonexistent"));
        c.boundary = false;
        c.agent_uid = 0;
        assert!(c.check_values(0).is_ok());
        assert!(c.is_operator(0));
    }

    #[test]
    fn a_configuration_file_is_checked_for_owner_and_mode() {
        let dir = std::env::temp_dir().join(format!("spotter-config-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spotter.toml");
        let euid = nix::unistd::geteuid().as_raw();
        let text = format!(
            "mode = \"launcher\"\nmux_id = \"leg-1\"\nnonce = \"{}\"\nissued_at = 1764583200\nboundary = false\nagent_uid = {euid}\nruntime_dir = \"{}\"\njournal_dir = \"{}\"\nlisten = \"127.0.0.1:0\"\n",
            "ab".repeat(32),
            dir.display(),
            dir.display()
        );
        std::fs::write(&path, &text).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = LauncherConfig::load(&path, euid).unwrap_err().to_string();
        assert!(err.contains("mode 644"), "{err}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let config = LauncherConfig::load(&path, euid).unwrap();
        assert_eq!(config.mux_id, "leg-1");
        std::fs::write(dir.join("000001.jsonl"), "").unwrap();
        let err = LauncherConfig::load(&path, euid).unwrap_err().to_string();
        assert!(err.contains("already holds a segment"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
