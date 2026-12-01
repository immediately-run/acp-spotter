//! `acp-spotter connect`: the desktop bridge ([SPT-10](../../../tickets/SPT-10.md); SPEC
//! R-SPT-11). A desktop ACP client starts its agent as a local process; configured as that
//! process, the bridge joins a shared session instead. It runs the token command for a join
//! (never logged, never written to disk, never in its own argv), connects, sends the join as its
//! first frame, then relays newline-delimited JSON-RPC between stdin and stdout and the session.
//!
//! It enforces on its own side what the server does: it removes `fs`, `terminal` and
//! `elicitation` from the client's `clientCapabilities`, and answers any request for them from
//! the server `-32601` itself, so a compromised server cannot use it to reach the person's
//! machine.

use anyhow::{Context, Result, bail};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_tungstenite::tungstenite::Message;

/// What the bridge strips from the client's capabilities, and refuses from the server.
const LOCAL_CAPABILITIES: &[&str] = &["fs", "terminal", "elicitation"];

/// The longest line the bridge takes from the client, a client frame's bound (SPEC R-SPT-29).
const LINE_MAX: usize = 1024 * 1024;

pub struct ConnectArgs {
    pub url: String,
    pub token_command: String,
}

/// Run the bridge until the client closes stdin or the session closes; the exit status.
pub async fn run(args: ConnectArgs) -> Result<i32> {
    if !(args.url.starts_with("ws://") || args.url.starts_with("wss://")) {
        bail!("the URL must be ws:// or wss://");
    }
    if args.url.contains("join=") || args.url.contains("token=") {
        bail!("a join goes in the first frame, never in the URL");
    }
    let token = join_from(&args.token_command).await?;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (ws, _) = tokio_tungstenite::connect_async(args.url.as_str())
        .await
        .context("connect to the session")?;
    let (mut sink, mut stream) = ws.split();
    sink.send(Message::Text(
        json!({"_spotter/join": token}).to_string().into(),
    ))
    .await
    .context("send the join")?;
    drop(token);

    // Stdin is read in a task of its own, a line at a time, so a frame from the session never
    // interrupts a line half read.
    let (lines_tx, mut lines) = tokio::sync::mpsc::channel::<Result<Vec<u8>, String>>(16);
    tokio::spawn(async move {
        let mut stdin = BufReader::new(tokio::io::stdin());
        loop {
            let mut line = Vec::new();
            let read = (&mut stdin)
                .take(LINE_MAX as u64 + 1)
                .read_until(b'\n', &mut line)
                .await;
            let item = match read {
                Ok(0) => return,
                Ok(_) if line.len() > LINE_MAX => Err("a line from the client over 1 MiB".into()),
                Ok(_) => Ok(line),
                Err(err) => Err(err.to_string()),
            };
            let stop = item.is_err();
            if lines_tx.send(item).await.is_err() || stop {
                return;
            }
        }
    });
    let mut stdout = tokio::io::stdout();
    loop {
        tokio::select! {
            line = lines.recv() => {
                let line = match line {
                    None => {
                        let _ = sink.send(Message::Close(None)).await;
                        return Ok(0);
                    }
                    Some(Err(why)) => bail!("{why}"),
                    Some(Ok(line)) => line,
                };
                let Ok(mut msg) = serde_json::from_slice::<Value>(&line) else {
                    continue;
                };
                strip_local_capabilities(&mut msg);
                sink.send(Message::Text(msg.to_string().into())).await.context("send to the session")?;
            }
            frame = stream.next() => {
                let text = match frame {
                    Some(Ok(Message::Text(t))) => t.to_string(),
                    Some(Ok(Message::Binary(b))) => String::from_utf8_lossy(&b).into_owned(),
                    Some(Ok(Message::Close(close))) => {
                        let (code, reason) = close
                            .map(|c| (u16::from(c.code), c.reason.to_string()))
                            .unwrap_or((1005, String::new()));
                        eprintln!("acp-spotter connect: the session closed ({code}) {reason}");
                        return Ok(if code == 1000 { 0 } else { 1 });
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(err)) => bail!("the session's connection failed: {err}"),
                    None => return Ok(1),
                };
                let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(answer) = refuse_local_request(&msg) {
                    sink.send(Message::Text(answer.to_string().into())).await?;
                    continue;
                }
                stdout.write_all(msg.to_string().as_bytes()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await?;
            }
        }
    }
}

/// The join, from the token command's stdout: run by `sh -c`, its output held in memory only.
async fn join_from(command: &str) -> Result<String> {
    let out = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .output()
        .await
        .context("run the token command")?;
    if !out.status.success() {
        bail!("the token command failed ({})", out.status);
    }
    let token = String::from_utf8(out.stdout)
        .context("the token command's output is not UTF-8")?
        .trim()
        .to_string();
    if token.is_empty() {
        bail!("the token command printed nothing");
    }
    Ok(token)
}

/// A client's `initialize` loses `fs`, `terminal` and `elicitation` from its capabilities.
pub fn strip_local_capabilities(msg: &mut Value) {
    if msg["method"] != "initialize" {
        return;
    }
    if let Some(caps) = msg
        .get_mut("params")
        .and_then(|p| p.get_mut("clientCapabilities"))
        .and_then(Value::as_object_mut)
    {
        for name in LOCAL_CAPABILITIES {
            caps.remove(*name);
        }
    }
}

/// The bridge's own answer to a request from the server for something on the person's
/// machine: `-32601`, never passed to the client.
pub fn refuse_local_request(msg: &Value) -> Option<Value> {
    let method = msg.get("method")?.as_str()?;
    let id = msg.get("id")?;
    let local = method
        .split('/')
        .next()
        .is_some_and(|ns| LOCAL_CAPABILITIES.contains(&ns))
        || method.contains("elicitation");
    local.then(|| {
        json!({"jsonrpc": "2.0", "id": id,
            "error": {"code": -32601, "message": "not offered through the bridge"}})
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_offers_nothing_local_and_the_server_gets_nothing_local() {
        let mut init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,
            "clientCapabilities":{"fs":{"readTextFile":true},"terminal":true,"elicitation":{},"other":1}}});
        strip_local_capabilities(&mut init);
        assert_eq!(init["params"]["clientCapabilities"], json!({"other": 1}));
        for method in [
            "fs/read_text_file",
            "fs/write_text_file",
            "terminal/create",
            "session/elicitation",
        ] {
            let req = json!({"jsonrpc":"2.0","id":7,"method":method,"params":{}});
            let answer = refuse_local_request(&req).expect(method);
            assert_eq!(answer["error"]["code"], -32601);
            assert_eq!(answer["id"], 7);
        }
        // A permission request, or a notification, passes.
        assert!(
            refuse_local_request(
                &json!({"jsonrpc":"2.0","id":8,"method":"session/request_permission"})
            )
            .is_none()
        );
        assert!(
            refuse_local_request(&json!({"jsonrpc":"2.0","method":"terminal/output"})).is_none()
        );
    }
}
