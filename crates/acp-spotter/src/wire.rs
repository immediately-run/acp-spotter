//! Spotter's own messages on the local and operator sockets: newline-delimited JSON-RPC 2.0,
//! every method `_spotter/*`, since ACP reserves every name without `_`
//! ([SPT-3](../../../tickets/SPT-3.md); SPEC R-SPT-27; `docs/protocol.md`).

use serde_json::{Value, json};

pub const LAUNCH: &str = "_spotter/launch";
pub const HELLO: &str = "_spotter/hello";
pub const BOUND: &str = "_spotter/bound";
pub const REFUSED: &str = "_spotter/refused";
pub const OUTPUT: &str = "_spotter/output";
pub const SETTLED: &str = "_spotter/settled";
pub const FAILED: &str = "_spotter/failed";
pub const STOP: &str = "_spotter/stop";
/// The server to a plain launch: start the program now (SPEC R-SPT-21).
pub const START: &str = "_spotter/start";
/// The server to a plain launch: the prompt was cancelled; interrupt the program.
pub const INTERRUPT: &str = "_spotter/interrupt";
pub const PID: &str = "_spotter/pid";
pub const EXIT: &str = "_spotter/exit";
pub const EXPECT_LAUNCH: &str = "_spotter/expect_launch";
pub const CLOSE_LAUNCH: &str = "_spotter/close_launch";
pub const DRAIN: &str = "_spotter/drain";

/// The two agent streams a launch binds (SPEC R-SPT-4).
pub const STREAM_STDIO: &str = "stdio";
pub const STREAM_STDERR: &str = "stderr";

/// Spotter's JSON-RPC error codes, outside ACP's (SPEC R-SPT-28).
pub const ERR_NOT_PERMITTED: i64 = -33001;
pub const ERR_BUSY: i64 = -33002;
pub const ERR_INVALID_LAUNCH: i64 = -33003;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;

/// The most a first line (a launch, a hello, an operator request) may be.
pub const FIRST_LINE_MAX: usize = 64 * 1024;

/// One notification as a line, without the trailing newline.
pub fn notification(method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string()
}

pub fn request(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

pub fn result(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

pub fn error(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

/// R-SPT-6's exit status for a settled prompt: a plain tool's own exit code first.
pub fn exit_status(stop_reason: &str, tool_exit: Option<i64>) -> i32 {
    if let Some(code) = tool_exit {
        return i32::try_from(code).unwrap_or(1);
    }
    match stop_reason {
        "end_turn" => 0,
        "refusal" => 3,
        "max_tokens" | "max_turn_requests" => 4,
        "cancelled" => 130,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_status_follows_the_spec_table() {
        assert_eq!(exit_status("end_turn", None), 0);
        assert_eq!(exit_status("end_turn", Some(2)), 2);
        assert_eq!(exit_status("refusal", None), 3);
        assert_eq!(exit_status("max_tokens", None), 4);
        assert_eq!(exit_status("max_turn_requests", None), 4);
        assert_eq!(exit_status("cancelled", None), 130);
        assert_eq!(exit_status("error", None), 1);
    }
}
