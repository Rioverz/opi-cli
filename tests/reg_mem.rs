//! Register and memory commands against in-process opi-hub

mod common;

use common::hub::{
    RAM, STUB_SESSION, TARGET, accepted, client, code, control_granted, controller, fake_hub,
    logging_hub, next_tls, opi_at, stderr, stdout, stub_status, tls_listener, unowned_session,
    url_of,
};
use common::{document, opi, temp_dir};
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reg_write_then_read_gives_the_value_and_list_shows_it() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, true).await;

    let output = opi_at(&url, &["--json", "reg", "write", "pc", "0x08000100"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let written = document(&output);
    assert_eq!(written["result"]["ok"], true, "{written}");
    assert!(written["result"]["operation_id"].is_u64(), "{written}");
    let output = opi_at(&url, &["reg", "write", "sp", "536879104"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(
        stdout(&output).starts_with("reg write sp = 0x20002000: done (operation "),
        "{output:?}"
    );

    let output = opi_at(&url, &["--json", "reg", "read", "pc"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let read = document(&output);
    assert_eq!(read["result"]["name"], "pc", "{read}");
    assert_eq!(read["result"]["value"], 0x0800_0100_u64, "{read}");
    assert_eq!(read["result"]["available"], true, "{read}");
    let output = opi_at(&url, &["reg", "read", "pc"]).await;
    assert_eq!(stdout(&output), "pc = 0x08000100\n");

    let output = opi_at(&url, &["--json", "reg", "list"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let listed = document(&output);
    let registers = listed["result"]["registers"].as_array().unwrap();
    assert!(
        registers
            .iter()
            .any(|register| register["name"] == "pc" && register["value"] == 0x0800_0100_u64),
        "{listed}"
    );
    let output = opi_at(&url, &["reg", "list"]).await;
    let text = stdout(&output);
    assert!(text.starts_with("NAME  VALUE\n"), "{text}");
    assert!(text.contains("pc    0x08000100\n"), "{text}");
    assert!(text.contains("sp    0x20002000\n"), "{text}");

    let observer = client(&url, "observer").await;
    assert_eq!(
        controller(&observer, id).await,
        None,
        "the write released control"
    );
    observer.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mem_write_then_read_gives_the_bytes() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, true).await;

    // Write short block, 16384-byte cap is unit tested
    let output = opi_at(&url, &["--json", "mem", "write", RAM, "11223344"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(document(&output)["result"]["ok"], true);

    // JSON prints block unchanged with data in base64
    let output = opi_at(&url, &["--json", "mem", "read", RAM, "4"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let block = document(&output);
    assert_eq!(block["result"]["address"], 0x2000_0000_u64, "{block}");
    assert_eq!(block["result"]["data"], "ESIzRA==", "{block}");
    assert_eq!(block["result"]["truncated"], false, "{block}");

    let output = opi_at(&url, &["mem", "read", RAM, "0x12"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let text = stdout(&output);
    let mut rows = text.lines();
    let first = rows.next().unwrap();
    assert!(first.starts_with("0x20000000  11 22 33 44 "), "{text}");
    assert!(first.ends_with("|.\"3D............|"), "{text}");
    assert!(rows.next().unwrap().starts_with("0x20000010  "), "{text}");
    assert_eq!(rows.next(), None, "{text}");

    let observer = client(&url, "observer").await;
    assert_eq!(
        controller(&observer, id).await,
        None,
        "the write released control"
    );
    observer.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_length_or_bytes_outside_the_cap_exit_2_and_send_nothing() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;
    let before = std::fs::read_to_string(&log).unwrap();

    for words in [
        &["mem", "read", RAM, "0"][..],
        &["mem", "read", RAM, "16385"][..],
        &["mem", "write", RAM, "123"][..],
        &["mem", "write", RAM, "zz"][..],
        &["reg", "write", "pc", "-1"][..],
        &["reg", "write", "pc", "0x10000000000000000"][..],
    ] {
        let mut args = vec!["--json"];
        args.extend(words);
        let output = opi_at(&url, &args).await;
        assert_eq!(code(&output), Some(2), "{words:?}: {output:?}");
    }
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        before,
        "the worker was sent nothing"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_run_while_another_connection_holds_control() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    let gdb = client(&url, "gdb-user").await;
    let (session, _) = gdb
        .attach("scripted-probe", Some(TARGET), None, true, None)
        .await
        .unwrap();

    for words in [
        &["--json", "mem", "read", RAM, "16"][..],
        &["--json", "reg", "read", "pc"][..],
        &["--json", "reg", "list"][..],
    ] {
        let output = opi_at(&url, words).await;
        assert_eq!(code(&output), Some(0), "{words:?}: {output:?}");
    }
    let output = opi_at(&url, &["--json", "mem", "write", RAM, "00"]).await;
    assert_eq!(code(&output), Some(6), "a write needs control: {output:?}");
    assert_eq!(
        controller(&gdb, session.id()).await.as_deref(),
        Some("gdb-user"),
        "the lease did not move"
    );
    gdb.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hub_exits_3_for_every_reg_and_mem_command() {
    for words in [
        &["reg", "list"][..],
        &["reg", "read", "pc"][..],
        &["reg", "write", "pc", "1"][..],
        &["mem", "read", RAM, "4"][..],
        &["mem", "write", RAM, "00"][..],
    ] {
        let mut args = vec!["--json"];
        args.extend(words);
        let output = tokio::task::spawn_blocking(move || opi(&args, &[]))
            .await
            .unwrap();
        assert_eq!(code(&output), Some(3), "{words:?}: {output:?}");
        // Never start a hub, none means no session
        assert_eq!(
            document(&output)["error"]["name"],
            "hub_not_running",
            "{words:?}"
        );
    }
}

/// Stub answer to reads, 4 truncated bytes
fn truncated_read() -> Vec<(&'static str, Value)> {
    // Bytes de ad be ef in base64
    let block = json!({"address": 0x2000_0000_u64, "data": "3q2+7w==", "truncated": true});
    vec![("debug.read_memory", json!({"result": block}))]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_truncated_block_prints_its_bytes_and_a_note_naming_the_shortfall() {
    let url = fake_hub(accepted(), truncated_read()).await;
    let note = format!("opi: note: the block is truncated: 4 of 8 bytes from {RAM}");

    let output = opi_at(&url, &["mem", "read", RAM, "8"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(stderr(&output).contains(&note), "{output:?}");
    let text = stdout(&output);
    assert!(text.starts_with("0x20000000  de ad be ef "), "{text}");
    assert_eq!(text.lines().count(), 1, "{text}");

    let output = opi_at(&url, &["--json", "mem", "read", RAM, "8"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(stderr(&output).contains(&note), "{output:?}");
    let block = document(&output);
    assert_eq!(block["result"]["truncated"], true, "{block}");
    assert_eq!(block["result"]["data"], "3q2+7w==", "{block}");
}

/// Memory read and write lines from worker log
fn memory_lines(log: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("read_memory ") || line.starts_with("write_memory "))
        .map(str::to_owned)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mem_width_reaches_the_worker_and_the_output_is_unchanged() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;

    let output = opi_at(&url, &["mem", "write", RAM, "a1b2", "--width", "16"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let output = opi_at(&url, &["mem", "read", RAM, "8", "--width", "32"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    // Bytes print as without width in one dump row
    let text = stdout(&output);
    assert!(text.starts_with("0x20000000  a1 b2 "), "{text}");
    assert_eq!(text.lines().count(), 1, "{text}");
    assert_eq!(
        memory_lines(&log),
        ["write_memory 536870912 2 16", "read_memory 536870912 8 32"],
        "{output:?}"
    );

    // No width flag sends no width
    let output = opi_at(&url, &["mem", "write", RAM, "00"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let output = opi_at(&url, &["mem", "read", RAM, "4"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let lines = memory_lines(&log);
    assert_eq!(
        lines[2..],
        [
            "write_memory 536870912 1 none",
            "read_memory 536870912 4 none"
        ],
        "{lines:?}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_misaligned_width_is_the_hubs_refusal_exit_2_and_reaches_no_worker() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;

    for words in [
        &["mem", "read", "0x20000001", "4", "--width", "32"][..],
        &["mem", "write", RAM, "a1b2c3", "--width", "16"][..],
    ] {
        let output = opi_at(&url, words).await;
        assert_eq!(code(&output), Some(2), "{words:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{words:?}: {output:?}");
        assert!(
            stderr(&output).contains("must be multiples of"),
            "{words:?}: {output:?}"
        );
    }
    assert_eq!(memory_lines(&log), Vec::<String>::new());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_width_other_than_8_16_or_32_is_a_usage_error_before_connecting() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;
    let before = std::fs::read_to_string(&log).unwrap_or_default();

    for words in [
        &["mem", "read", RAM, "4", "--width", "12"][..],
        &["mem", "write", RAM, "00", "--width", "12"][..],
    ] {
        let output = opi_at(&url, words).await;
        assert_eq!(code(&output), Some(2), "{words:?}: {output:?}");
        assert!(
            stderr(&output).contains("[possible values: 8, 16, 32]"),
            "{words:?}: {output:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(&log).unwrap_or_default(),
        before,
        "the worker was sent nothing"
    );
    hub.shutdown().await;
}

/// opi-hub error refusing a 16-bit access
fn width_refusal() -> Value {
    json!({"code": -32021, "message": "the access port cannot do 16-bit accesses",
        "data": {"code": "unsupported_access_width", "action": "stop",
            "target_state_uncertain": false}})
}

/// Stub answer refusing width reads as capability unavailable
fn refused_width() -> Vec<(&'static str, Value)> {
    vec![("debug.read_memory", json!({"error": width_refusal()}))]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_width_the_probe_cannot_do_exits_5_with_the_hubs_message() {
    let url = fake_hub(accepted(), refused_width()).await;
    let output = opi_at(&url, &["mem", "read", RAM, "4", "--width", "16"]).await;
    assert_eq!(code(&output), Some(5), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        stderr(&output).contains("the access port cannot do 16-bit accesses"),
        "{output:?}"
    );
    assert!(
        stderr(&output).contains("opi: reason unsupported_access_width, action stop"),
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mem_write_verify_reads_the_span_back_at_each_width_and_releases_control() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, true).await;

    for (width, sent) in [
        (None, "none"),
        (Some("8"), "8"),
        (Some("16"), "16"),
        (Some("32"), "32"),
    ] {
        let before = memory_lines(&log).len();
        let mut args = vec!["--json", "mem", "write", RAM, "11223344", "--verify"];
        args.extend(width.map(|width| ["--width", width]).iter().flatten());
        let output = opi_at(&url, &args).await;
        assert_eq!(code(&output), Some(0), "{width:?}: {output:?}");
        let written = document(&output);
        assert_eq!(written["result"]["ok"], true, "{written}");
        assert!(written["result"]["operation_id"].is_u64(), "{written}");
        assert_eq!(written["result"]["verified"], true, "{written}");
        assert_eq!(
            memory_lines(&log)[before..],
            [
                format!("write_memory 536870912 4 {sent}"),
                format!("read_memory 536870912 4 {sent}")
            ],
            "{width:?}"
        );
    }

    let output = opi_at(&url, &["mem", "write", RAM, "a1b2", "--verify"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(
        stdout(&output)
            .starts_with("mem write 2 bytes at 0x20000000: done and read back (operation "),
        "{output:?}"
    );

    // A later client takes control, so the verified write released it
    let observer = client(&url, "observer").await;
    assert_eq!(controller(&observer, id).await, None, "released");
    observer.close().await;
    let output = opi_at(&url, &["--json", "mem", "write", RAM, "00"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mem_write_without_verify_sends_no_read() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("success", &log).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;

    let output = opi_at(&url, &["--json", "mem", "write", RAM, "11223344"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let written = document(&output);
    assert_eq!(written["result"].get("verified"), None, "{written}");
    assert_eq!(memory_lines(&log), ["write_memory 536870912 4 none"]);
    hub.shutdown().await;
}

/// Operation id in the write Ack of the verify stub
const STUB_OPERATION: u64 = 77;

/// What the verify stub does with the read-back
#[derive(Clone, Copy)]
enum ReadBack {
    /// Bytes 11 22 99 44, third byte differs from written 11 22 33 44
    Differs,
    /// Bytes 11 22, truncated, equal as far as they go
    Short,
    /// opi-hub error, capability unavailable
    HubError,
    /// Connection closed without an answer
    Closed,
}

/// Stub server for mem write --verify, recording each method in order
async fn verify_server(read_back: ReadBack) -> (String, Arc<Mutex<Vec<String>>>) {
    let (listener, url) = tls_listener().await;
    let methods = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&methods);
    let status = stub_status("halted", &Value::Null);
    tokio::spawn(async move {
        loop {
            let stream = next_tls(&listener).await;
            let status = status.clone();
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    seen.lock().unwrap().push(method.clone());
                    let result = match method.as_str() {
                        "hub.negotiate" => accepted(),
                        "session.list" => json!({"sessions": [status]}),
                        "session.acquire_control" => control_granted(),
                        "debug.write_memory" => json!({"ok": true, "operation_id": STUB_OPERATION}),
                        "session.release_control" => json!({"released": true}),
                        "debug.read_memory" => match read_back {
                            ReadBack::Differs => json!({"address": 0x2000_0000_u64,
                                "data": "ESKZRA==", "truncated": false}),
                            ReadBack::Short => json!({"address": 0x2000_0000_u64,
                                "data": "ESI=", "truncated": true}),
                            ReadBack::HubError => {
                                let reply = json!({"jsonrpc": "2.0", "id": request["id"],
                                    "error": width_refusal()});
                                if socket.send(Message::text(reply.to_string())).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            ReadBack::Closed => {
                                socket.close(None).await.ok();
                                break;
                            }
                        },
                        _ => Value::Null,
                    };
                    let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                    if socket.send(Message::text(reply.to_string())).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (url, methods)
}

/// Recorded methods from the acquire on (setup calls dropped)
fn from_acquire(methods: &Mutex<Vec<String>>) -> Vec<String> {
    let methods = methods.lock().unwrap();
    let start = methods
        .iter()
        .position(|method| method == "session.acquire_control")
        .unwrap_or(methods.len());
    methods[start..].to_vec()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_back_that_differs_exits_8_naming_the_first_byte() {
    let (url, methods) = verify_server(ReadBack::Differs).await;
    let output = opi_at(
        &url,
        &["--json", "mem", "write", RAM, "11223344", "--verify"],
    )
    .await;
    assert_eq!(code(&output), Some(8), "{output:?}");
    let error = document(&output);
    assert_eq!(error["ok"], false, "{error}");
    assert_eq!(error["error"]["name"], "verify_failed", "{error}");
    assert_eq!(error["error"]["code"], Value::Null, "{error}");
    let data = &error["error"]["data"];
    assert_eq!(data["address"], 0x2000_0002_u64, "{error}");
    assert_eq!(data["wrote"], 0x33, "{error}");
    assert_eq!(data["read"], 0x99, "{error}");
    assert_eq!(data["operation_id"], STUB_OPERATION, "{error}");
    assert_eq!(
        from_acquire(&methods),
        [
            "session.acquire_control",
            "debug.write_memory",
            "debug.read_memory",
            "session.release_control"
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_read_back_exits_8_at_the_first_byte_not_returned() {
    let (url, _) = verify_server(ReadBack::Short).await;
    let output = opi_at(
        &url,
        &["--json", "mem", "write", RAM, "11223344", "--verify"],
    )
    .await;
    assert_eq!(code(&output), Some(8), "{output:?}");
    let error = document(&output);
    assert_eq!(error["error"]["name"], "verify_failed", "{error}");
    let data = &error["error"]["data"];
    assert_eq!(data["address"], 0x2000_0002_u64, "{error}");
    assert_eq!(data["wrote"], 0x33, "{error}");
    assert_eq!(data["read"], Value::Null, "{error}");
    assert_eq!(data["operation_id"], STUB_OPERATION, "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_back_hub_error_exits_as_mem_read_and_notes_the_write() {
    let (url, _) = verify_server(ReadBack::HubError).await;
    let read = opi_at(&url, &["--json", "mem", "read", RAM, "4"]).await;
    let output = opi_at(
        &url,
        &["--json", "mem", "write", RAM, "11223344", "--verify"],
    )
    .await;
    assert_eq!(code(&output), code(&read), "{output:?} {read:?}");
    assert_ne!(code(&output), Some(0), "{output:?}");
    assert_eq!(
        document(&output)["error"]["name"],
        document(&read)["error"]["name"],
        "{output:?} {read:?}"
    );
    assert!(
        stderr(&output).contains(&format!(
            "opi: note: the write was acknowledged (operation {STUB_OPERATION}), the read-back failed"
        )),
        "{output:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_closed_on_the_read_back_exits_3_and_notes_write_and_release() {
    let (url, _) = verify_server(ReadBack::Closed).await;
    let output = opi_at(
        &url,
        &["--json", "mem", "write", RAM, "11223344", "--verify"],
    )
    .await;
    assert_eq!(code(&output), Some(3), "{output:?}");
    let text = stderr(&output);
    assert!(
        text.contains(&format!(
            "opi: note: the write was acknowledged (operation {STUB_OPERATION}), the read-back failed"
        )),
        "{output:?}"
    );
    assert!(
        text.contains(&format!(
            "opi: note: control of session {STUB_SESSION} was not released"
        )),
        "{output:?}"
    );
}

/// Bytes with a zero, a high bit and hex letters, as `opi mem write` takes them
const MIXED_HEX: &str = "00ff7fa5c35a0910";
/// `MIXED_HEX` bytes in base64
const MIXED_BASE64: &str = "AP9/pcNaCRA=";
/// Second RAM address, for writing the read back
const RAM_AGAIN: &str = "0x20000020";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mem_read_json_hex_is_the_bytes_and_writes_them_back() {
    let dir = temp_dir();
    let hub = logging_hub("success", &dir.path().join("commands.log")).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;

    let output = opi_at(&url, &["--json", "mem", "write", RAM, MIXED_HEX]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");

    // hex and data name the same bytes, in memory order at any width
    let mut hex = String::new();
    for width in [None, Some("8"), Some("32")] {
        let mut args = vec!["--json", "mem", "read", RAM, "8"];
        args.extend(width.iter().flat_map(|w| ["--width", *w]));
        let output = opi_at(&url, &args).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        let block = document(&output);
        assert_eq!(block["result"]["hex"], MIXED_HEX, "{width:?}: {block}");
        assert_eq!(block["result"]["data"], MIXED_BASE64, "{width:?}: {block}");
        hex = block["result"]["hex"].as_str().unwrap().to_owned();
    }

    // The read's hex, given to opi mem write as it is, writes the same bytes
    let output = opi_at(&url, &["--json", "mem", "write", RAM_AGAIN, &hex]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let output = opi_at(&url, &["--json", "mem", "read", RAM_AGAIN, "8"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    let block = document(&output);
    assert_eq!(block["result"]["data"], MIXED_BASE64, "{block}");
    assert_eq!(block["result"]["hex"], MIXED_HEX, "{block}");
    hub.shutdown().await;
}

/// Stub answer to reads: a truncated block of the given base64 bytes
fn truncated_to(data: &str) -> Vec<(&'static str, Value)> {
    let block = json!({"address": 0x2000_0000_u64, "data": data, "truncated": true});
    vec![("debug.read_memory", json!({"result": block}))]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_truncated_block_gives_hex_of_the_bytes_it_holds() {
    // Bytes de ad be ef in base64, then no bytes at all
    for (data, hex) in [("3q2+7w==", "deadbeef"), ("", "")] {
        let url = fake_hub(accepted(), truncated_to(data)).await;
        let output = opi_at(&url, &["--json", "mem", "read", RAM, "8"]).await;
        assert_eq!(code(&output), Some(0), "{output:?}");
        let block = document(&output);
        assert_eq!(block["result"]["truncated"], true, "{block}");
        assert_eq!(block["result"]["data"], data, "{block}");
        assert_eq!(block["result"]["hex"], hex, "{block}");
    }
}
