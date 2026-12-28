//! Breakpoint and watchpoint commands against in-process opi-hub

mod common;

use std::sync::{Arc, Mutex};

use common::hub::{
    TARGET, accepted, client, code, control_granted, controller, hub, logging_hub, next_tls,
    opi_at, stdout, stub_status, tls_listener, unowned_session, url_of,
};
use common::{document, opi, temp_dir};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

/// Scripted target flash and RAM addresses
const CODE: &str = "0x08000100";
const DATA: &str = "0x20000000";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bp_set_then_clear_succeed_and_a_second_clear_exits_5_breakpoint_not_set() {
    let hub = hub(&["pinned-breakpoints"]).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, true).await;

    let output = opi_at(&url, &["--json", "bp", "set", CODE]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert_eq!(document(&output)["result"]["ok"], true);
    let output = opi_at(&url, &["bp", "clear", CODE]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");
    assert!(
        stdout(&output).starts_with("bp clear 0x8000100: done (operation "),
        "{output:?}"
    );

    let output = opi_at(&url, &["--json", "bp", "clear", CODE]).await;
    assert_eq!(code(&output), Some(5), "{output:?}");
    let refused = document(&output);
    assert_eq!(refused["error"]["code"], -32012, "{refused}");
    assert_eq!(refused["error"]["name"], "invalid_state", "{refused}");
    assert_eq!(
        refused["error"]["data"]["code"], "breakpoint_not_set",
        "{refused}"
    );

    let observer = client(&url, "observer").await;
    assert_eq!(
        controller(&observer, id).await,
        None,
        "every call released control"
    );
    observer.close().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wp_set_and_clear_succeed_for_each_access_kind() {
    let hub = hub(&["pinned-comparators"]).await;
    let url = url_of(&hub);
    let id = unowned_session(&url, TARGET, None, true).await;

    for access in ["read", "write", "access"] {
        let output = opi_at(&url, &["wp", "set", DATA, "--access", access]).await;
        assert_eq!(code(&output), Some(0), "{access}: {output:?}");
        assert!(
            stdout(&output).starts_with(&format!("wp set 0x20000000 ({access}): done (operation ")),
            "{output:?}"
        );
        let output = opi_at(&url, &["--json", "wp", "clear", DATA]).await;
        assert_eq!(code(&output), Some(0), "{access}: {output:?}");
    }
    let output = opi_at(&url, &["--json", "wp", "clear", DATA]).await;
    assert_eq!(code(&output), Some(5), "{output:?}");
    assert_eq!(
        document(&output)["error"]["data"]["code"],
        "watchpoint_not_set"
    );

    let observer = client(&url, "observer").await;
    assert_eq!(
        controller(&observer, id).await,
        None,
        "every call released control"
    );
    observer.close().await;
    hub.shutdown().await;
}

/// Stub server that acks debug calls and records params
async fn recording_server() -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
    let (listener, url) = tls_listener().await;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&calls);
    let status = stub_status("halted", &Value::Null);
    tokio::spawn(async move {
        loop {
            let stream = next_tls(&listener).await;
            let status = status.clone();
            let kept = Arc::clone(&kept);
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    let result = match method.as_str() {
                        "hub.negotiate" => accepted(),
                        "session.list" => json!({"sessions": [status]}),
                        "session.acquire_control" => control_granted(),
                        "session.release_control" => json!({"released": true}),
                        _ if method.starts_with("debug.") => {
                            kept.lock()
                                .unwrap()
                                .push((method.clone(), request["params"].clone()));
                            json!({"ok": true, "operation_id": 1})
                        }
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
    (url, calls)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wp_set_sends_each_access_kind_as_given_and_bp_set_sends_hardware() {
    let (url, calls) = recording_server().await;
    for access in ["read", "write", "access"] {
        let output = opi_at(&url, &["--json", "wp", "set", "4096", "--access", access]).await;
        assert_eq!(code(&output), Some(0), "{access}: {output:?}");
    }
    let output = opi_at(&url, &["--json", "bp", "set", "0x1000"]).await;
    assert_eq!(code(&output), Some(0), "{output:?}");

    let calls = calls.lock().unwrap().clone();
    let sent: Vec<(&str, &Value, &Value, &Value)> = calls
        .iter()
        .map(|(method, params)| {
            (
                method.as_str(),
                &params["address"],
                &params["access"],
                &params["kind"],
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            (
                "debug.set_watchpoint",
                &json!(4096),
                &json!("read"),
                &Value::Null
            ),
            (
                "debug.set_watchpoint",
                &json!(4096),
                &json!("write"),
                &Value::Null
            ),
            (
                "debug.set_watchpoint",
                &json!(4096),
                &json!("access"),
                &Value::Null
            ),
            (
                "debug.set_breakpoint",
                &json!(4096),
                &Value::Null,
                &json!("hardware")
            ),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wp_set_sends_the_length_only_with_len() {
    let (url, calls) = recording_server().await;
    for len in [Some("1"), Some("8"), None] {
        let mut args = vec!["--json", "wp", "set", "4096", "--access", "write"];
        args.extend(len.map(|len| ["--len", len]).into_iter().flatten());
        let output = opi_at(&url, &args).await;
        assert_eq!(code(&output), Some(0), "{len:?}: {output:?}");
    }

    let calls = calls.lock().unwrap().clone();
    let lengths: Vec<Option<&Value>> = calls
        .iter()
        .map(|(_, params)| params.get("length"))
        .collect();
    assert_eq!(lengths, [Some(&json!(1)), Some(&json!(8)), None]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wp_set_reaches_the_worker_with_its_len_and_one_word_without_it() {
    let dir = temp_dir();
    let log = dir.path().join("commands.log");
    let hub = logging_hub("pinned-comparators", &log).await;
    let url = url_of(&hub);
    unowned_session(&url, TARGET, None, true).await;

    for args in [
        &["wp", "set", "0x20000000", "--access", "write", "--len", "1"][..],
        &["wp", "set", "0x20000004", "--access", "write"][..],
    ] {
        let output = opi_at(&url, args).await;
        assert_eq!(code(&output), Some(0), "{args:?}: {output:?}");
    }
    let commands = std::fs::read_to_string(&log).unwrap();
    for line in [
        "watchpoint_set 536870912 write 1",
        "watchpoint_set 536870916 write 4",
    ] {
        assert!(
            commands.lines().any(|logged| logged == line),
            "{line}: {commands}"
        );
    }
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hub_exits_3_for_every_bp_and_wp_command() {
    for words in [
        &["bp", "set", CODE][..],
        &["bp", "clear", CODE][..],
        &["wp", "set", DATA, "--access", "write"][..],
        &["wp", "clear", DATA][..],
    ] {
        let mut args = vec!["--json"];
        args.extend(words);
        let output = tokio::task::spawn_blocking(move || opi(&args, &[]))
            .await
            .unwrap();
        assert_eq!(code(&output), Some(3), "{words:?}: {output:?}");
        assert_eq!(
            document(&output)["error"]["name"],
            "hub_not_running",
            "{words:?}"
        );
    }
}
