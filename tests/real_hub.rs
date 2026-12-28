//! opi-hub status and probe list against in-process hub

mod common;

use std::process::Output;
use std::time::Duration;

use common::hub::{client, dead_wss_url, hub, next_tls, pin, run_folder_key, tls_listener, url_of};
use common::{document, opi};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

/// Run opi-cli off runtime so opi-hub keeps serving
async fn run(args: Vec<String>, env: Vec<(String, String)>) -> Output {
    tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let env: Vec<(&str, &str)> = env.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        opi(&args, &env)
    })
    .await
    .unwrap()
}

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

/// Mask per-run result members
fn normalized(mut document: Value) -> Value {
    if let Some(result) = document.get_mut("result").and_then(Value::as_object_mut) {
        for (member, placeholder) in [
            ("pid", json!(0)),
            ("uptime_ms", json!(0)),
            ("endpoint", json!("<endpoint>")),
            ("discovery_path", json!("<discovery_path>")),
            ("log_dir", json!("<log_dir>")),
        ] {
            if result.contains_key(member) {
                result.insert(member.to_owned(), placeholder);
            }
        }
    }
    document
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_status_and_probe_list_succeed_against_a_real_hub() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);

    let output = run(args(&["--json", "--hub", &url, "hub", "status"]), vec![]).await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let status = document(&output);
    assert_eq!(status["ok"], true);
    assert_eq!(status["result"]["endpoint"], url);
    pin("hub-status-ok", normalized(status));

    let output = run(args(&["--json", "--hub", &url, "probe", "list"]), vec![]).await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let mut listed = document(&output);
    // Rights are checked on Linux only
    let access = &mut listed["result"]["probes"][0]["access"];
    let free = if cfg!(target_os = "linux") {
        "allowed"
    } else {
        "not_checked"
    };
    assert_eq!(access, free);
    *access = json!("<by host>");
    pin("probe-list-ok", normalized(listed));

    // Env URL names opi-hub when flag absent
    let output = run(
        args(&["--json", "probe", "list"]),
        vec![("OPI_HUB_URL".to_owned(), url.clone())],
    )
    .await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    // Human text on stdout, stderr empty
    let output = run(args(&["--hub", &url, "probe", "list"]), vec![]).await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("SELECTOR"), "{text}");
    assert!(text.contains("scripted-probe"), "{text}");
    assert!(output.stderr.is_empty());
    let output = run(args(&["--hub", &url, "hub", "status"]), vec![]).await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains(&format!("at {url}")), "{text}");

    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_probe_discovery_is_the_hubs_error_and_exits_4() {
    let hub = hub(&["discover-fail", "permission denied"]).await;
    let url = url_of(&hub);
    let output = run(args(&["--json", "--hub", &url, "probe", "list"]), vec![]).await;
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let error = document(&output);
    assert_eq!(error["ok"], false);
    assert_eq!(error["error"]["code"], -32010);
    assert!(!output.stderr.is_empty(), "the diagnostic goes to stderr");
    pin("probe-list-hub-error", normalized(error));
    hub.shutdown().await;
}

/// Stub server failing hub status, real hub never fails it
async fn failing_status_server() -> String {
    let (listener, url) = tls_listener().await;
    tokio::spawn(async move {
        loop {
            let stream = next_tls(&listener).await;
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let reply = match request["method"].as_str() {
                        Some("hub.negotiate") => {
                            json!({"jsonrpc": "2.0", "id": request["id"], "result": {
                            "accepted": true, "api_version": "0.1.0", "min_client_api_version": "0.1.0"}})
                        }
                        _ => json!({"jsonrpc": "2.0", "id": request["id"], "error": {
                            "code": -32603, "message": "the status cannot be read",
                            "data": {"code": "internal_error", "action": "stop",
                                "target_state_uncertain": false}}}),
                    };
                    if socket.send(Message::text(reply.to_string())).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    url
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_error_on_hub_status_exits_with_its_code_mapping() {
    let url = failing_status_server().await;
    let output = run(args(&["--json", "--hub", &url, "hub", "status"]), vec![]).await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    pin("hub-status-hub-error", normalized(document(&output)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hub_exits_3_for_both_commands() {
    // No hub to find or start, status never starts one
    for (command, fixture, name) in [
        (["hub", "status"], "hub-status-no-hub", "hub_not_running"),
        (
            ["probe", "list"],
            "probe-list-no-hub",
            "hub_program_not_found",
        ),
    ] {
        let mut words = vec!["--json"];
        words.extend(command);
        let output = run(args(&words), vec![]).await;
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        let error = document(&output);
        assert_eq!(error["error"]["name"], name);
        pin(fixture, normalized(error));
    }

    // Named hub with nothing answering, a run folder key to reach it
    let url = dead_wss_url();
    let data = common::temp_dir();
    let _key = run_folder_key(data.path());
    let data_root = (
        "OPI_HUB_DATA_DIR".to_owned(),
        data.path().to_str().unwrap().to_owned(),
    );
    for command in [["hub", "status"], ["probe", "list"]] {
        let mut words = vec!["--json", "--hub", url.as_str()];
        words.extend(command);
        let output = run(args(&words), vec![data_root.clone()]).await;
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        let error = document(&output);
        assert_eq!(error["ok"], false);
        assert_eq!(error["error"]["name"], "hub_unreachable");
        assert_eq!(error["error"]["code"], Value::Null);
        let message = error["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with(&format!("no opi-hub answers at {url}")),
            "{message}"
        );
    }

    // Human mode, diagnostic on stderr only
    let output = run(args(&["hub", "status"]), vec![]).await;
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("OPI_HUB_URL"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_lists_open_sessions_and_needs_a_yes_without_a_terminal() {
    let hub = hub(&["success"]).await;
    let url = url_of(&hub);
    let client = client(&url, "gdb-user").await;
    let (_session, _) = client
        .attach("scripted-probe", Some("STM32F072RB"), None, true, None)
        .await
        .unwrap();

    // No terminal and no yes flag, session listed and nothing stopped
    let output = run(args(&["--hub", &url, "hub", "stop"]), vec![]).await;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    for text in [
        "1 session(s) are open",
        "STM32F072RB on scripted-probe",
        "controlled by gdb-user",
        "--yes",
    ] {
        assert!(stderr.contains(text), "{stderr}");
    }
    let output = run(args(&["--json", "--hub", &url, "hub", "stop"]), vec![]).await;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "confirmation_needed");
    let output = run(args(&["--hub", &url, "hub", "status"]), vec![]).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "the Hub still runs: {output:?}"
    );

    // Yes flag stops opi-hub and session
    let output = run(
        args(&["--json", "--hub", &url, "hub", "stop", "--yes"]),
        vec![],
    )
    .await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stopped = document(&output);
    assert_eq!(stopped["result"]["sessions_closed"], 1);
    assert_eq!(stopped["result"]["endpoint"], url);
    tokio::time::timeout(Duration::from_secs(10), hub.stop_requested())
        .await
        .expect("the Hub was asked to stop");
    hub.shutdown().await;
}
