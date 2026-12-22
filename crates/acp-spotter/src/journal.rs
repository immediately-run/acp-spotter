//! The journal: the server's record of its session, ordered, hash-chained, in create-only
//! segments, which a host follows while the session runs ([SPT-6](../../../tickets/SPT-6.md);
//! SPEC R-SPT-16 to R-SPT-20).
//!
//! A record is one line: the bytes `P` of a JSON object without `h`, then `,"h":"<hex>"}`.
//! `h = sha256(h_prev ‖ P)`, `h_prev` the previous record's 32-byte digest, and
//! `h_0 = sha256("acp-spotter/1" ‖ u32be(len(mux)) ‖ mux ‖ u32be(32) ‖ nonce)`, the nonce's 32
//! raw bytes. The chain is no signature: it lets a reader refuse a history that does not
//! continue the one it holds, and check stored segments.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::mask::MaskList;

pub const SEGMENT_MAX: u64 = 16 * 1024 * 1024;
pub const RECORD_MAX: usize = 1024 * 1024;
pub const LEAF_MAX: usize = 64 * 1024;
const LEAF_KEEP: usize = 32 * 1024;
pub const DEFAULT_TOTAL_CAP: u64 = 512 * 1024 * 1024;
pub const DEFAULT_STDERR_CAP: u64 = 16 * 1024 * 1024;
const LOCK_FILE: &str = ".lock";

/// Which connection an author spoke on, for a record's `from` (SPEC R-SPT-17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A client of the session: an operator, a person, or the launch's own prompt.
    Client,
    /// `acp-spotter launch`, on its control connection; its pid is the kernel's (`SO_PEERCRED`).
    Launcher,
    /// The keeper, reporting on the control connection after the first prompt: claims.
    Keeper,
}

/// Who an input came from, as the journal records it (SPEC R-SPT-17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct By {
    pub class: &'static str,
    pub sub: String,
    pub conn: String,
    pub pid: Option<i32>,
    pub source: Source,
}

impl By {
    /// A client of the session.
    pub fn client(class: &'static str, sub: String, conn: String) -> Self {
        Self {
            class,
            sub,
            conn,
            pid: None,
            source: Source::Client,
        }
    }

    /// `acp-spotter launch`, with the pid the kernel gave for its connection.
    pub fn launcher(pid: Option<i32>) -> Self {
        Self {
            class: "local",
            sub: "launch".to_string(),
            conn: "launch".to_string(),
            pid,
            source: Source::Launcher,
        }
    }

    /// The keeper; `pid` is the launch's, from the kernel; what the keeper says is its claim.
    pub fn keeper(pid: i32) -> Self {
        Self {
            class: "local",
            sub: "keeper".to_string(),
            conn: "launch".to_string(),
            pid: Some(pid),
            source: Source::Keeper,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut v = json!({"class": self.class, "sub": self.sub, "conn": self.conn});
        if let Some(pid) = self.pid {
            v["pid"] = json!(pid);
        }
        v
    }
}

/// Where a record came from (SPEC R-SPT-17): the server's own reading of the connection a message
/// arrived on, never what the message says of itself. Derived here, so no record goes without it.
fn from_of(kind: &str, by: Option<&By>, launch: Option<&str>, m: &Value) -> Value {
    let m_stream = m["params"]["update"]["_meta"]["spotter"]["stream"].as_str();
    let agent = |stream: &str| {
        let mut v = json!({"source": "agent", "stream": stream});
        if let Some(id) = launch {
            v["launch"] = json!(id);
        }
        v
    };
    match (kind, by.map(|b| (b.source, b.pid))) {
        // A plain program's stderr reaches clients as chunks the server marks with the stream it
        // read them from (SPEC R-SPT-21); the agent cannot write that mark (R-SPT-8).
        (kind::ACP_OUT, _) if m_stream == Some("stderr") => agent("stderr"),
        (kind::ACP_OUT, _) => agent("stdout"),
        (kind::AGENT_STDERR, _) => agent("stderr"),
        (_, Some((Source::Keeper, pid))) => {
            json!({"source": "keeper", "pid": pid, "claimed": true})
        }
        (kind::LAUNCH, Some((Source::Launcher, pid))) => {
            let mut v = json!({"source": "launcher", "pid": pid});
            if let Some(id) = launch {
                v["launch"] = json!(id);
            }
            v
        }
        (_, Some((Source::Client, _))) => json!({"source": "client"}),
        // The server's own records, its notes about a launch included.
        _ => json!({"source": "spotter"}),
    }
}

/// The chain's start for a mux id and a nonce (32 raw bytes).
pub fn h0(mux: &str, nonce: &[u8]) -> [u8; 32] {
    let mut d = Sha256::new();
    d.update(b"acp-spotter/1");
    d.update((mux.len() as u32).to_be_bytes());
    d.update(mux.as_bytes());
    d.update((nonce.len() as u32).to_be_bytes());
    d.update(nonce);
    d.finalize().into()
}

fn chain(prev: &[u8; 32], p: &[u8]) -> [u8; 32] {
    let mut d = Sha256::new();
    d.update(prev);
    d.update(p);
    d.finalize().into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

fn rfc3339_now() -> String {
    let d = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        d.subsec_millis()
    )
}

/// The record kinds (SPEC R-SPT-17).
pub mod kind {
    pub const START: &str = "spotter.start";
    pub const END: &str = "spotter.end";
    pub const LAUNCH: &str = "launch";
    pub const AGENT_STDERR: &str = "agent.stderr";
    pub const AGENT_EOF: &str = "agent.eof";
    pub const AGENT_EXIT: &str = "agent.exit";
    pub const ACP_IN: &str = "acp.in";
    pub const ACP_OUT: &str = "acp.out";
    pub const CONN_OPEN: &str = "conn.open";
    pub const CONN_CLOSE: &str = "conn.close";
    pub const PERM_RESOLVED: &str = "perm.resolved";
    pub const NOTE: &str = "note";
}

struct Writer {
    dir: PathBuf,
    seq: u64,
    h: [u8; 32],
    segment: u32,
    file: Option<File>,
    segment_bytes: u64,
    total_bytes: u64,
    stderr_bytes: u64,
    total_cap: u64,
    stderr_cap: u64,
    failed: Option<String>,
    ended: bool,
    mask: Arc<MaskList>,
    launch: Option<String>,
    _lock: File,
}

/// The journal of one session. Cloned handles share one writer.
#[derive(Clone)]
pub struct Journal {
    inner: Arc<Mutex<Writer>>,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal").field("seq", &self.seq()).finish()
    }
}

impl Journal {
    /// Open a journal in `dir`, which must hold no segment, and lock it for this server's life.
    pub fn create(dir: &Path, mux: &str, nonce: &[u8], mask: Arc<MaskList>) -> Result<Self> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o640)
            .open(dir.join(LOCK_FILE))
            .with_context(|| format!("open {}", dir.join(LOCK_FILE).display()))?;
        nix::fcntl::Flock::lock(
            lock.try_clone()?,
            nix::fcntl::FlockArg::LockExclusiveNonblock,
        )
        .map_err(|(_, e)| anyhow!("the journal directory is locked by another writer: {e}"))
        .map(std::mem::forget)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(Writer {
                dir: dir.to_path_buf(),
                seq: 0,
                h: h0(mux, nonce),
                segment: 0,
                file: None,
                segment_bytes: 0,
                total_bytes: 0,
                stderr_bytes: 0,
                total_cap: DEFAULT_TOTAL_CAP,
                stderr_cap: DEFAULT_STDERR_CAP,
                failed: None,
                ended: false,
                mask,
                launch: None,
                _lock: lock,
            })),
        })
    }

    pub fn set_caps(&self, total: u64, stderr: u64) {
        let mut w = self.inner.lock().expect("journal");
        w.total_cap = total;
        w.stderr_cap = stderr;
    }

    /// The session's masking list, once the launch is known (SPEC R-SPT-14): inputs and notes are
    /// masked with it; `acp.out` arrives masked already.
    pub fn set_mask(&self, mask: Arc<MaskList>) {
        self.inner.lock().expect("journal").mask = mask;
    }

    /// The launch the agent belongs to, once accepted: the agent's records name it in `from`.
    pub fn set_launch(&self, id: &str) {
        self.inner.lock().expect("journal").launch = Some(id.to_string());
    }

    /// Why the journal failed, if it did: the session must stop (SPEC R-SPT-19).
    pub fn failure(&self) -> Option<String> {
        self.inner.lock().expect("journal").failed.clone()
    }

    /// The journal's directory, for a replay read from it (SPEC R-SPT-16).
    pub fn dir(&self) -> PathBuf {
        self.inner.lock().expect("journal").dir.clone()
    }

    /// Whether `spotter.end` has been written.
    pub fn ended(&self) -> bool {
        self.inner.lock().expect("journal").ended
    }

    pub fn seq(&self) -> u64 {
        self.inner.lock().expect("journal").seq
    }

    /// End the journal of a server that is about to exit on a failure: a `note` with the reason,
    /// then `spotter.end` (SPEC R-SPT-19). A journal that has ended is left as it is.
    pub fn end_failed(&self, reason: &str) -> Result<()> {
        let mut w = self.inner.lock().expect("journal");
        if w.ended {
            return Ok(());
        }
        let note = json!({"note": format!("the server failed: {reason}")});
        w.append(kind::NOTE, None, None, note, false)?;
        w.append(
            kind::END,
            None,
            None,
            json!({"reason": "server failed"}),
            true,
        )
    }

    /// Append a record. `masked` says `m` is masked already (the agent's output); otherwise it is
    /// masked here. An error means the journal has failed and the session must fail closed.
    pub fn record(
        &self,
        kind: &str,
        session: Option<&str>,
        by: Option<&By>,
        m: Value,
        masked: bool,
    ) -> Result<()> {
        let mut w = self.inner.lock().expect("journal");
        w.append(kind, session, by, m, masked)
    }
}

impl Writer {
    fn append(
        &mut self,
        kind: &str,
        session: Option<&str>,
        by: Option<&By>,
        mut m: Value,
        masked: bool,
    ) -> Result<()> {
        if let Some(why) = &self.failed {
            bail!("the journal has failed: {why}");
        }
        if self.ended {
            bail!("the journal has ended");
        }
        if !masked {
            let mut count = 0;
            self.mask.mask_value(&mut m, &mut count);
        }
        // stderr has its own budget; past it, stderr is no longer recorded, and one note says so.
        if kind == kind::AGENT_STDERR {
            let len = m.to_string().len() as u64;
            if self.stderr_bytes >= self.stderr_cap {
                return Ok(());
            }
            self.stderr_bytes += len;
            if self.stderr_bytes >= self.stderr_cap {
                let note =
                    json!({"note": "agent stderr budget reached; no more stderr is recorded"});
                self.write_record(kind::NOTE, None, None, note)?;
            }
        }
        self.write_record(kind, session, by, m)
    }

    fn write_record(
        &mut self,
        kind: &str,
        session: Option<&str>,
        by: Option<&By>,
        m: Value,
    ) -> Result<()> {
        let (m, cuts) = cut_record(m);
        let mut obj = Map::new();
        obj.insert("v".into(), json!(1));
        obj.insert("seq".into(), json!(self.seq + 1));
        obj.insert("t".into(), json!(rfc3339_now()));
        obj.insert("s".into(), json!(session.unwrap_or("-")));
        obj.insert("k".into(), json!(kind));
        obj.insert("by".into(), by.map_or(Value::Null, By::to_value));
        obj.insert("from".into(), from_of(kind, by, self.launch.as_deref(), &m));
        obj.insert("m".into(), m);
        if !cuts.is_empty() {
            obj.insert("cut".into(), Value::Array(cuts));
        }
        let text = Value::Object(obj).to_string();
        // `P` is the object's text without its closing brace.
        let p = &text[..text.len() - 1];
        let h = chain(&self.h, p.as_bytes());
        let line = format!("{p},\"h\":\"{}\"}}\n", hex(&h));
        if self.total_bytes + line.len() as u64 > self.total_cap {
            let why = "the journal's cap is reached".to_string();
            self.failed = Some(why.clone());
            bail!(why);
        }
        if let Err(err) = self.write_line(&line, kind) {
            self.failed = Some(err.to_string());
            return Err(err);
        }
        self.seq += 1;
        self.h = h;
        self.total_bytes += line.len() as u64;
        if kind == kind::END {
            self.ended = true;
        }
        Ok(())
    }

    fn write_line(&mut self, line: &str, kind: &str) -> Result<()> {
        if self.file.is_none() || self.segment_bytes + line.len() as u64 > SEGMENT_MAX {
            if let Some(f) = self.file.take() {
                f.sync_all().context("sync a closed segment")?;
            }
            self.segment += 1;
            let path = self.dir.join(format!("{:06}.jsonl", self.segment));
            let f = OpenOptions::new()
                .create_new(true)
                .append(true)
                .mode(0o640)
                .open(&path)
                .with_context(|| format!("create {}", path.display()))?;
            self.file = Some(f);
            self.segment_bytes = 0;
        }
        let f = self.file.as_mut().expect("open segment");
        f.write_all(line.as_bytes()).context("append a record")?;
        self.segment_bytes += line.len() as u64;
        // Inputs, settled requests and the end reach the disk before anything else happens.
        let durable = matches!(
            kind,
            kind::ACP_IN | kind::PERM_RESOLVED | kind::END | kind::START | kind::LAUNCH
        ) || line.contains("\"stopReason\"");
        if durable {
            f.sync_data().context("sync a record")?;
        }
        Ok(())
    }
}

/// Cut string leaves over `LEAF_MAX` to their head and tail, then, while the record is over
/// `RECORD_MAX`, cut harder; inputs are never cut before outputs because a record is one or the
/// other. Returns the value and the cuts made, each `{path, len, sha256}`.
fn cut_record(mut m: Value) -> (Value, Vec<Value>) {
    let mut cuts = Vec::new();
    for limit in [LEAF_MAX, 4 * 1024, 256] {
        cut_leaves(&mut m, "/m", limit, &mut cuts);
        if m.to_string().len() <= RECORD_MAX {
            return (m, cuts);
        }
    }
    let text = m.to_string();
    cuts.push(
        json!({"path": "/m", "len": text.len(), "sha256": hex(&Sha256::digest(text.as_bytes()))}),
    );
    (json!({"cut": "record over 1 MiB"}), cuts)
}

fn cut_leaves(value: &mut Value, path: &str, limit: usize, cuts: &mut Vec<Value>) {
    match value {
        Value::String(s) if s.len() > limit => {
            let keep = (limit / 2).min(LEAF_KEEP);
            let head = floor(s, keep);
            let tail = ceil(s, s.len() - keep);
            cuts.push(
                json!({"path": path, "len": s.len(), "sha256": hex(&Sha256::digest(s.as_bytes()))}),
            );
            *s = format!("{}…{}", &s[..head], &s[tail..]);
        }
        Value::Array(items) => {
            for (i, v) in items.iter_mut().enumerate() {
                cut_leaves(v, &format!("{path}/{i}"), limit, cuts);
            }
        }
        Value::Object(obj) => {
            for (k, v) in obj.iter_mut() {
                cut_leaves(
                    v,
                    &format!("{path}/{}", k.replace('~', "~0").replace('/', "~1")),
                    limit,
                    cuts,
                );
            }
        }
        _ => {}
    }
}

fn floor(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// One record read back: its `P` and `h`, checked against the chain.
pub struct ReadRecord {
    pub line: String,
    pub seq: u64,
    pub h: [u8; 32],
    pub kind: String,
    pub value: Value,
}

/// Parse a line and check it continues `prev`.
pub fn check_line(line: &str, prev: &[u8; 32], want_seq: u64) -> Result<ReadRecord> {
    let suffix_len = ",\"h\":\"".len() + 64 + "\"}".len();
    if line.len() < suffix_len + 1 {
        bail!("record {want_seq}: too short");
    }
    let (p, suffix) = line.split_at(line.len() - suffix_len);
    let h_hex = suffix
        .strip_prefix(",\"h\":\"")
        .and_then(|r| r.strip_suffix("\"}"))
        .ok_or_else(|| anyhow!("record {want_seq}: no hash at its end"))?;
    let h: [u8; 32] = unhex(h_hex)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| anyhow!("record {want_seq}: a hash that is not 32 hex bytes"))?;
    if chain(prev, p.as_bytes()) != h {
        bail!("record {want_seq}: does not chain from the record before it");
    }
    let value: Value =
        serde_json::from_str(line).with_context(|| format!("record {want_seq}: not JSON"))?;
    let seq = value.get("seq").and_then(Value::as_u64).unwrap_or(0);
    if seq != want_seq {
        bail!("record {want_seq}: has seq {seq}");
    }
    let kind = value
        .get("k")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(ReadRecord {
        line: line.to_string(),
        seq,
        h,
        kind,
        value,
    })
}

/// The chain's start from a journal's own `spotter.start` record (its mux id and nonce).
fn h0_from_start(line: &str) -> Result<[u8; 32]> {
    let v: Value = serde_json::from_str(line).context("the first record is not JSON")?;
    if v.get("k").and_then(Value::as_str) != Some(kind::START) {
        bail!("the first record is not spotter.start");
    }
    let mux = v["m"]["mux"]
        .as_str()
        .ok_or_else(|| anyhow!("spotter.start without mux"))?;
    let nonce = v["m"]["nonce"]
        .as_str()
        .and_then(unhex)
        .ok_or_else(|| anyhow!("spotter.start without a hex nonce"))?;
    Ok(h0(mux, &nonce))
}

fn segment_path(dir: &Path, n: u32) -> PathBuf {
    dir.join(format!("{n:06}.jsonl"))
}

/// Whether a writer holds the journal's lock.
fn writer_alive(dir: &Path) -> bool {
    let Ok(f) = File::open(dir.join(LOCK_FILE)) else {
        return false;
    };
    nix::fcntl::Flock::lock(f, nix::fcntl::FlockArg::LockSharedNonblock).is_err()
}

/// `acp-spotter follow`: write records from `from` on to `out`, verifying every one, until
/// `spotter.end` (SPEC R-SPT-20). `expect` is the hash of record `from - 1` (for `from = 1`,
/// `h_0`); without it, `h_0` is computed from the journal's own `spotter.start`.
pub fn follow(dir: &Path, from: u64, expect: Option<[u8; 32]>, out: &mut dyn Write) -> Result<()> {
    let mut prev: Option<[u8; 32]> = if from <= 1 { expect } else { None };
    let mut seq = 1u64;
    let mut segment = 1u32;
    let mut pending = String::new();
    loop {
        let path = segment_path(dir, segment);
        let file = loop {
            match File::open(&path) {
                Ok(f) => break f,
                Err(_) if segment > 1 && !writer_alive(dir) => {
                    bail!("the writer is gone without spotter.end (no segment {segment})");
                }
                Err(_) if segment == 1 && !writer_alive(dir) => {
                    bail!("no journal in {}", dir.display())
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        let mut reader = BufReader::new(file);
        loop {
            let mut buf = String::new();
            let n = reader.read_line(&mut buf)?;
            if n == 0 {
                // At the end of what is written: the next segment, or more of this one.
                if segment_path(dir, segment + 1).exists() && pending.is_empty() {
                    segment += 1;
                    break;
                }
                if !writer_alive(dir) {
                    // One more look, in case the last lines landed before the lock was released.
                    let mut tail = String::new();
                    if reader.read_line(&mut tail)? == 0 {
                        bail!("the writer is gone without spotter.end");
                    }
                    buf = tail;
                } else {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
            pending.push_str(&buf);
            if !pending.ends_with('\n') {
                continue; // a line still being written
            }
            let line = std::mem::take(&mut pending);
            let line = line.trim_end_matches('\n');
            let anchor = match prev {
                Some(h) => h,
                None if seq == 1 => h0_from_start(line)?,
                None => {
                    // Records before `from`: their own hashes chain them; record `from - 1`'s
                    // must equal `expect` when given.
                    unreachable!("prev is set once record 1 is read")
                }
            };
            let record = check_line(line, &anchor, seq)?;
            if seq + 1 == from
                && let Some(want) = expect
                && record.h != want
            {
                bail!("record {seq} does not hash to the expected value: another history");
            }
            if seq >= from {
                out.write_all(record.line.as_bytes())?;
                out.write_all(b"\n")?;
                out.flush()?;
            }
            prev = Some(record.h);
            seq += 1;
            if record.kind == kind::END {
                return Ok(());
            }
        }
    }
}

/// `acp-spotter journal-verify`: check a whole journal's chain; returns its record count and
/// whether it ended.
pub fn verify(dir: &Path, h0_expected: Option<[u8; 32]>) -> Result<(u64, bool)> {
    let mut prev: Option<[u8; 32]> = h0_expected;
    let mut seq = 1u64;
    let mut ended = false;
    let mut segment = 1u32;
    while let Ok(f) = File::open(segment_path(dir, segment)) {
        for line in BufReader::new(f).lines() {
            let line = line?;
            let anchor = match prev {
                Some(h) => h,
                None => h0_from_start(&line)?,
            };
            let record = check_line(&line, &anchor, seq)?;
            ended = record.kind == kind::END;
            prev = Some(record.h);
            seq += 1;
        }
        segment += 1;
    }
    if seq == 1 {
        bail!("no records in {}", dir.display());
    }
    Ok((seq - 1, ended))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("spotter-journal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn nonce() -> Vec<u8> {
        vec![0xab; 32]
    }

    fn start(j: &Journal) {
        j.record(
            kind::START,
            None,
            None,
            json!({"mux": "leg-1", "nonce": hex(&nonce())}),
            true,
        )
        .unwrap();
    }

    #[test]
    fn records_chain_and_verify() {
        let d = dir("chain");
        let j = Journal::create(&d, "leg-1", &nonce(), Arc::new(MaskList::default())).unwrap();
        start(&j);
        let by = By::client("person", "alice".into(), "alice#0".into());
        j.record(
            kind::ACP_IN,
            Some("s1"),
            Some(&by),
            json!({"method": "session/prompt"}),
            false,
        )
        .unwrap();
        j.record(kind::END, None, None, json!({"reason": "done"}), true)
            .unwrap();
        assert_eq!(verify(&d, Some(h0("leg-1", &nonce()))).unwrap(), (3, true));
        // Another history: a different nonce does not verify.
        assert!(verify(&d, Some(h0("leg-1", &[0u8; 32]))).is_err());
        assert!(
            j.record(kind::NOTE, None, None, json!({}), true).is_err(),
            "nothing after the end"
        );
    }

    fn records(d: &Path) -> Vec<Value> {
        std::fs::read_to_string(segment_path(d, 1))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn every_record_names_its_origin_and_time() {
        let d = dir("from");
        let j = Journal::create(&d, "leg-1", &nonce(), Arc::new(MaskList::default())).unwrap();
        start(&j);
        let launch = "ab".repeat(16);
        j.set_launch(&launch);
        let person = By::client("person", "alice".into(), "alice#0".into());
        j.record(
            kind::LAUNCH,
            None,
            Some(&By::launcher(Some(41))),
            json!({}),
            false,
        )
        .unwrap();
        j.record(
            kind::NOTE,
            None,
            Some(&By::launcher(Some(41))),
            json!({}),
            false,
        )
        .unwrap();
        j.record(kind::ACP_IN, Some("s1"), Some(&person), json!({}), false)
            .unwrap();
        j.record(kind::ACP_OUT, Some("s1"), None, json!({}), true)
            .unwrap();
        j.record(
            kind::AGENT_STDERR,
            None,
            None,
            json!({"text": "warn"}),
            false,
        )
        .unwrap();
        j.record(
            kind::AGENT_EXIT,
            None,
            Some(&By::keeper(41)),
            json!({}),
            false,
        )
        .unwrap();
        j.record(kind::AGENT_EOF, None, None, json!({}), true)
            .unwrap();
        let froms: Vec<Value> = records(&d).iter().map(|r| r["from"].clone()).collect();
        assert_eq!(
            froms,
            vec![
                json!({"source": "spotter"}),
                json!({"source": "launcher", "pid": 41, "launch": launch}),
                json!({"source": "spotter"}),
                json!({"source": "client"}),
                json!({"source": "agent", "stream": "stdout", "launch": launch}),
                json!({"source": "agent", "stream": "stderr", "launch": launch}),
                json!({"source": "keeper", "pid": 41, "claimed": true}),
                json!({"source": "spotter"}),
            ]
        );
        for r in records(&d) {
            let t = r["t"].as_str().unwrap();
            // RFC 3339, UTC, to the millisecond: 2026-12-01T09:30:00.123Z
            assert_eq!(t.len(), 24, "{t}");
            assert!(
                t.ends_with('Z') && t.as_bytes()[10] == b'T' && t.as_bytes()[19] == b'.',
                "{t}"
            );
        }
    }

    #[test]
    fn a_rewritten_record_breaks_the_chain() {
        let d = dir("rewrite");
        let j = Journal::create(&d, "leg-1", &nonce(), Arc::new(MaskList::default())).unwrap();
        start(&j);
        j.record(
            kind::ACP_OUT,
            Some("s1"),
            None,
            json!({"text": "honest"}),
            true,
        )
        .unwrap();
        j.record(kind::END, None, None, json!({}), true).unwrap();
        let path = segment_path(&d, 1);
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("honest", "forged");
        std::fs::write(&path, text).unwrap();
        let err = verify(&d, None).unwrap_err().to_string();
        assert!(err.contains("does not chain"), "{err}");
    }

    #[test]
    fn a_second_writer_is_refused_and_a_segment_is_never_reopened() {
        let d = dir("lock");
        let _j = Journal::create(&d, "leg-1", &nonce(), Arc::new(MaskList::default())).unwrap();
        assert!(Journal::create(&d, "leg-1", &nonce(), Arc::new(MaskList::default())).is_err());
    }

    #[test]
    fn inputs_are_masked_and_long_leaves_cut_with_their_digest() {
        let d = dir("cut");
        let secret = "secret-value-0001".to_string();
        let j = Journal::create(
            &d,
            "leg-1",
            &nonce(),
            Arc::new(MaskList::new(std::slice::from_ref(&secret), &[])),
        )
        .unwrap();
        start(&j);
        j.record(
            kind::ACP_IN,
            Some("s1"),
            None,
            json!({"text": format!("x {secret} y")}),
            false,
        )
        .unwrap();
        j.record(
            kind::ACP_OUT,
            Some("s1"),
            None,
            json!({"text": "a".repeat(100_000)}),
            true,
        )
        .unwrap();
        let text = std::fs::read_to_string(segment_path(&d, 1)).unwrap();
        assert!(!text.contains(&secret));
        assert!(text.contains("x *** y"));
        let last: Value = serde_json::from_str(text.lines().nth(2).unwrap()).unwrap();
        assert_eq!(last["cut"][0]["len"], 100_000);
        assert!(last["m"]["text"].as_str().unwrap().len() < 70_000);
    }

    #[test]
    fn the_cap_fails_the_journal_closed() {
        let d = dir("cap");
        let j = Journal::create(&d, "leg-1", &nonce(), Arc::new(MaskList::default())).unwrap();
        j.set_caps(600, 100);
        start(&j);
        let mut failed = false;
        for _ in 0..20 {
            if j.record(
                kind::ACP_OUT,
                Some("s1"),
                None,
                json!({"text": "x".repeat(50)}),
                true,
            )
            .is_err()
            {
                failed = true;
                break;
            }
        }
        assert!(failed);
        assert!(j.failure().is_some());
        assert!(j.record(kind::NOTE, None, None, json!({}), true).is_err());
    }

    #[test]
    fn a_failed_server_ends_its_journal_once() {
        let d = dir("endfailed");
        let j = Journal::create(&d, "leg-1", &nonce(), Arc::new(MaskList::default())).unwrap();
        start(&j);
        j.end_failed("no more files").unwrap();
        assert!(j.ended());
        // Ended already, by a drain or by this: nothing is added.
        j.end_failed("again").unwrap();
        let kinds: Vec<Value> = records(&d).iter().map(|r| r["k"].clone()).collect();
        assert_eq!(kinds, ["spotter.start", "note", "spotter.end"]);
        assert_eq!(verify(&d, None).unwrap(), (3, true));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn follow_streams_and_refuses_another_history() {
        let d = dir("follow");
        let j = Journal::create(&d, "leg-1", &nonce(), Arc::new(MaskList::default())).unwrap();
        start(&j);
        j.record(kind::ACP_OUT, Some("s1"), None, json!({"n": 1}), true)
            .unwrap();
        j.record(kind::END, None, None, json!({}), true).unwrap();
        let mut out = Vec::new();
        follow(&d, 1, Some(h0("leg-1", &nonce())), &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 3);
        // Resuming from record 2 needs record 1's hash; a wrong one is another history.
        let mut out = Vec::new();
        let err = follow(&d, 2, Some([7u8; 32]), &mut out)
            .unwrap_err()
            .to_string();
        assert!(err.contains("another history"), "{err}");
        assert!(out.is_empty());
    }
}
