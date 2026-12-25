//! A joining client's replay, read from the journal ([SPT-17](../../../tickets/SPT-17.md); SPEC
//! R-SPT-16): what each record shows a client who was not there, in journal order. The journal
//! is the server's own file and its records are masked already, so a replay trusts nothing a
//! client sent and shows nothing the live session did not.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The frames a record stood for to the clients that were connected: the agent's session
/// updates, the echo of each prompt with its author, and `_spotter/input` and
/// `_spotter/request_resolved` for the other inputs. Pending agent requests are not replayed
/// from here: the server offers those itself, to the clients that may answer them.
pub fn frames_for(record: &Value) -> Vec<Value> {
    let m = &record["m"];
    let by = &record["by"];
    let method = m["method"].as_str().unwrap_or("");
    match record["k"].as_str().unwrap_or("") {
        "acp.out" if method == "session/update" => vec![m.clone()],
        "acp.in" if !by.is_null() => match method {
            "session/prompt" => {
                let session = m["params"]["sessionId"].clone();
                m["params"]["prompt"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|block| {
                        json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                            "sessionId": session,
                            "update": {"sessionUpdate": "user_message_chunk", "content": block,
                                "_meta": {"spotter": {"author": by}}}}})
                    })
                    .collect()
            }
            "session/cancel"
            | "session/set_mode"
            | "session/set_model"
            | "session/set_config_option" => vec![json!({"jsonrpc": "2.0",
                "method": "_spotter/input",
                "params": {"author": by, "method": method, "params": m["params"]}})],
            _ => Vec::new(),
        },
        "perm.resolved" => {
            let mut frames = Vec::new();
            let resolved_by = if by.is_null() {
                json!({"class": "spotter", "reason": m["by"]})
            } else {
                frames.push(
                    json!({"jsonrpc": "2.0", "method": "_spotter/input", "params": {
                    "author": by, "method": "session/request_permission",
                    "id": m["id"], "result": m["result"]}}),
                );
                by.clone()
            };
            frames.push(
                json!({"jsonrpc": "2.0", "method": "_spotter/request_resolved",
                "params": {"id": m["id"], "by": resolved_by, "outcome": m["result"]["outcome"]}}),
            );
            frames
        }
        _ => Vec::new(),
    }
}

/// The frames of a journal's records up to `upto`, read from disk a line at a time (SPEC
/// R-SPT-16), for any transport to send at its client's pace.
pub struct Reader {
    segments: std::collections::VecDeque<PathBuf>,
    lines: Option<tokio::io::Lines<tokio::io::BufReader<tokio::fs::File>>>,
    upto: u64,
    ready: std::collections::VecDeque<Value>,
    done: bool,
    dir: PathBuf,
    /// An ACP v2 client's replay ([SPT-11](../../../tickets/SPT-11.md)).
    v2: Option<crate::replay_v2::Replay>,
}

impl Reader {
    pub fn new(
        dir: &Path,
        upto: u64,
        v2: Option<crate::replay_v2::Wanted>,
    ) -> std::io::Result<Self> {
        Ok(Self {
            segments: segments(dir)?.into(),
            lines: None,
            upto,
            ready: Default::default(),
            done: false,
            dir: dir.to_path_buf(),
            v2: v2.map(crate::replay_v2::Replay::new),
        })
    }

    /// The next frame, or `None` once every record up to `upto` has been read.
    pub async fn next(&mut self) -> std::io::Result<Option<Value>> {
        use tokio::io::AsyncBufReadExt;
        loop {
            if let Some(frame) = self.ready.pop_front() {
                return Ok(Some(frame));
            }
            if self.done {
                let Some(v2) = self.v2.as_mut() else {
                    return Ok(None);
                };
                let (frames, again) = v2.finish();
                self.ready.extend(frames);
                if again {
                    self.segments = segments(&self.dir)?.into();
                    self.lines = None;
                    self.done = false;
                } else {
                    self.v2 = None;
                }
                continue;
            }
            let Some(lines) = self.lines.as_mut() else {
                let Some(seg) = self.segments.pop_front() else {
                    self.done = true;
                    continue;
                };
                let file = tokio::fs::File::open(&seg).await?;
                self.lines = Some(tokio::io::BufReader::new(file).lines());
                continue;
            };
            let Some(line) = lines.next_line().await? else {
                self.lines = None;
                continue;
            };
            let Ok(record) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if record["seq"].as_u64().is_none_or(|seq| seq > self.upto) {
                self.done = true;
                continue;
            }
            self.ready.extend(match self.v2.as_mut() {
                Some(v2) => v2.frames(&record),
                None => frames_for(&record),
            });
        }
    }
}

/// The journal's segments, in order.
pub fn segments(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut segs: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    segs.sort();
    Ok(segs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_record_replays_as_the_live_session_showed_it() {
        let by = json!({"class": "person", "sub": "ann", "conn": "ann#0"});
        let update = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}});
        assert_eq!(
            frames_for(&json!({"k": "acp.out", "by": null, "m": update.clone()})),
            vec![update]
        );
        // A response or an agent request is not replayed.
        assert!(
            frames_for(
                &json!({"k": "acp.out", "by": null, "m": {"jsonrpc":"2.0","id":3,"result":{}}})
            )
            .is_empty()
        );
        let prompt = json!({"k": "acp.in", "by": by, "m": {"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}}});
        let echo = frames_for(&prompt);
        assert_eq!(echo.len(), 2);
        assert_eq!(echo[1]["params"]["update"]["content"]["text"], "b");
        assert_eq!(
            echo[0]["params"]["update"]["_meta"]["spotter"]["author"],
            by
        );
        // The server's own inputs (a cancel it sent at drain) are not shown as anyone's.
        assert!(frames_for(&json!({"k": "acp.in", "by": null, "m": {"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}})).is_empty());
        let answered = frames_for(
            &json!({"k": "perm.resolved", "by": by, "m": {"id": 7, "result": {"outcome": {"outcome": "selected", "optionId": "y"}}}}),
        );
        assert_eq!(answered[0]["method"], "_spotter/input");
        assert_eq!(answered[1]["params"]["by"], by);
        let defaulted = frames_for(
            &json!({"k": "perm.resolved", "by": null, "m": {"id": 7, "by": "unattended", "result": {"outcome": {"outcome": "cancelled"}}}}),
        );
        assert_eq!(defaulted.len(), 1);
        assert_eq!(defaulted[0]["params"]["by"]["reason"], "unattended");
    }
}
