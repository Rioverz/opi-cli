//! Test fake opi-hub: hang (default), silent, fail, answer, wrong-key

use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use opi_crash::{Durability, Temporary};
use opi_hub::{TestAccess, TlsStandIn};
use opi_protocol::{
    ACCESS_KEY_FILE, DISCOVERY_FILE, ErrorReason, HubBounds, HubNegotiateResult, HubStateReason,
    HubStatusResult, OPERATOR_TOKEN_FILE, RPC_API_VERSION, SessionListResult,
};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

#[path = "../tests/common/publish.rs"]
mod publish;
use publish::publish;

/// Refused stop while a flash runs, action word from the hub
const FLASH_IN_PROGRESS: ErrorReason = ErrorReason::StateRefusal(HubStateReason::FlashInProgress);

fn main() {
    let data = PathBuf::from(std::env::var_os("OPI_HUB_DATA_DIR").expect("OPI_HUB_DATA_DIR"));
    // Owner-only, as a real hub keeps its run folder
    opi_crash::create_private_dir(&data).unwrap();
    let pid = std::process::id();
    std::fs::write(data.join("fake-hub.pid"), pid.to_string()).unwrap();
    match std::env::var("OPI_FAKE_HUB").as_deref() {
        Ok("fail") => {
            // opi-hub that cannot start
            eprintln!("fake-hub: the catalog does not load");
            std::process::exit(1);
        }
        Ok("silent") => loop {
            // opi-hub slow to start, never publishes
            std::thread::sleep(Duration::from_mins(1));
        },
        Ok("answer") => answer(&data, pid, Key::Own),
        // Publishes a key the listener lacks, so it fails the hub check
        Ok("wrong-key") => answer(&data, pid, Key::Other),
        _ => hang(&data, pid),
    }
}

// Recorded start time, OPI_FAKE_HUB_SKEW_MS mimics a reused pid
fn started_at() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let skew: i128 = std::env::var("OPI_FAKE_HUB_SKEW_MS")
        .ok()
        .and_then(|skew| skew.parse().ok())
        .unwrap_or(0);
    u64::try_from(i128::try_from(now).unwrap() + skew).unwrap()
}

// Alive opi-hub never answering handshake
fn hang(data: &Path, pid: u32) {
    let started_at = started_at();
    // A real key, so a dial reaches the handshake that never ends
    let _access = TestAccess::new(Some(data)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("wss://{}", listener.local_addr().unwrap());
    publish(data, pid, started_at, &endpoint);
    // Hold connections unanswered and count them
    let mut held = Vec::new();
    for stream in listener.incoming() {
        held.push(stream);
        std::fs::write(data.join("fake-hub.accepted"), held.len().to_string()).unwrap();
    }
}

/// Key the answering fake leaves in its run folder
#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    /// The key its listener holds
    Own,
    /// Another key, written as a hub writes it
    Other,
}

// opi-hub that answers over TLS WebSocket and never exits on its own
// OPI_FAKE_HUB_BUDGETS=old negotiates without budgets
// OPI_FAKE_HUB_API=other refuses negotiate as a hub of another Hub API
// OPI_FAKE_HUB_SHUTDOWN=refuse refuses hub.stop (flash in progress)
// OPI_FAKE_HUB_SHUTDOWN=not_holder refuses a force with no token
// OPI_FAKE_HUB_TOKEN writes that operator token, checks it on force
// OPI_FAKE_HUB_STOPS=1 removes the record after a stop it accepts
// OPI_FAKE_HUB_SKEW_MS moves its recorded start time
// Each hub.stop params line lands in fake-hub.shutdown
fn answer(data: &Path, pid: u32, key: Key) {
    if let Ok(token) = std::env::var("OPI_FAKE_HUB_TOKEN") {
        // Owner-only, with the writer and arguments of the real hub
        let path = data.join(OPERATOR_TOKEN_FILE);
        opi_crash::write_private_atomic(
            &path,
            token.as_bytes(),
            Temporary::Fixed,
            Durability::Plain,
        )
        .unwrap();
    }
    let started_at = started_at();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = TlsStandIn::bind().await.unwrap();
        // Kept for the process life, its access.key in the run folder
        let _other = match key {
            Key::Own => {
                let access = std::fs::read(&listener.at.key_file).unwrap();
                opi_crash::write_private_atomic(
                    &data.join(ACCESS_KEY_FILE),
                    &access,
                    Temporary::Fixed,
                    Durability::Plain,
                )
                .unwrap();
                None
            }
            Key::Other => Some(TestAccess::new(Some(data)).unwrap()),
        };
        publish(data, pid, started_at, &listener.at.url);
        loop {
            // A client that fails the handshake is skipped
            let Ok(stream) = listener.accept_tls().await else {
                continue;
            };
            let data = data.to_path_buf();
            tokio::spawn(async move {
                let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let reply = reply_to(&data, pid, &request);
                    if socket.send(Message::text(reply.to_string())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
}

// Reply to one request, by method
fn reply_to(data: &Path, pid: u32, request: &Value) -> Value {
    let id = &request["id"];
    let result = match request["method"].as_str() {
        Some("hub.negotiate") if std::env::var("OPI_FAKE_HUB_API").as_deref() == Ok("other") => {
            // The values of tests/common other_version()
            json!({"accepted": false, "api_version": "9.1.0", "min_client_api_version": "9.0.0"})
        }
        Some("hub.negotiate") => {
            let accepted = HubNegotiateResult::for_client(RPC_API_VERSION);
            let accepted = if std::env::var("OPI_FAKE_HUB_BUDGETS").as_deref() == Ok("old") {
                accepted
            } else {
                accepted.with_budgets(&HubBounds::FROZEN.budgets())
            };
            serde_json::to_value(accepted).unwrap()
        }
        Some("hub.status") => serde_json::to_value(HubStatusResult {
            api_version: RPC_API_VERSION.to_owned(),
            hub_version: "fake".to_owned(),
            pid: u64::from(pid),
            uptime_ms: 0,
            endpoint: String::new(),
            discovery_path: data.join(DISCOVERY_FILE).display().to_string(),
            log_dir: data.display().to_string(),
            logging: None,
        })
        .unwrap(),
        Some("session.list") => serde_json::to_value(SessionListResult {
            sessions: Vec::new(),
        })
        .unwrap(),
        Some("hub.stop") => {
            let mut sent = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(data.join("fake-hub.shutdown"))
                .unwrap();
            writeln!(sent, "{}", request.get("params").unwrap_or(&Value::Null)).unwrap();
            if std::env::var("OPI_FAKE_HUB_SHUTDOWN").as_deref() == Ok("refuse") {
                return json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": opi_protocol::ErrorCode::InvalidState.code(),
                    "message": "session sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e: flash in progress",
                    "data": {"code": "flash_in_progress", "sessions": ["sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e"],
                             "cancelled": [], "target_state_uncertain": false,
                             "action": FLASH_IN_PROGRESS.action(), "origin": "hub"}}});
            }
            match shutdown(request.get("params").unwrap_or(&Value::Null)) {
                Ok(result) => {
                    if std::env::var("OPI_FAKE_HUB_STOPS").as_deref() == Ok("1") {
                        let _ = std::fs::remove_file(data.join(DISCOVERY_FILE));
                    }
                    result
                }
                Err(error) => return json!({"jsonrpc": "2.0", "id": id, "error": error}),
            }
        }
        _ => {
            return json!({"jsonrpc": "2.0", "id": id, "error": {
                "code": -32601, "message": "method not found",
                "data": {"code": "method_not_found", "action": "fix_request",
                         "target_state_uncertain": false, "origin": "request"}}});
        }
    };
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

// hub.stop result, or the error a forced call gets
// Right token: two cut flashes (one with progress, one with none)
fn shutdown(params: &Value) -> Result<Value, Value> {
    if params["force"] != true {
        return Ok(json!({"sessions": 0}));
    }
    let session = "sess-7f3b2c9d4e1a4b8c9d0e1f2a3b4c5d6e";
    match params.get("operator_token") {
        Some(sent) if std::env::var("OPI_FAKE_HUB_TOKEN").ok().as_deref() == sent.as_str() => {
            Ok(json!({"sessions": 2, "cutting": [
                {"session_id": session, "probe": {"selector": "stlink:0", "serial": "S1"},
                 "target": "STM32F072RB",
                 "last_progress": {"stage": "program", "bytes_done": 1024, "total_bytes": 4096}},
                {"session_id": "sess-00000000000000000000000000000001",
                 "probe": {"selector": "jlink:0"}}
            ]}))
        }
        Some(_) => Err(json!({"code": -32602,
            "message": "operator_token is not this Hub's operator token",
            "data": {"code": "invalid_params", "action": "fix_request",
                     "target_state_uncertain": false, "origin": "request"}})),
        None if std::env::var("OPI_FAKE_HUB_SHUTDOWN").as_deref() == Ok("not_holder") => {
            Err(json!({
                "code": opi_protocol::ErrorCode::InvalidState.code(),
                "message": format!("session {session}: flash in progress"),
                "data": {"code": "flash_in_progress", "sessions": [session], "cancelled": [],
                         "target_state_uncertain": false, "force_refused": "not_holder",
                         "not_held": [session], "action": FLASH_IN_PROGRESS.action(),
                         "origin": "hub"}}))
        }
        None => Ok(json!({"sessions": 0, "cutting": []})),
    }
}
